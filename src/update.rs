//! Self-update: a node runs the newest signed release, installed A/B, and a build that does not
//! start healthy is rolled back.
//!
//! - **Detect.** Every beat carries the version its node runs. A node checks GitHub for the
//!   latest release now and then, and as soon as a peer's beat shows a newer version.
//! - **Trust.** CI signs `dialtone-release.json` (every binary's SHA-256, BLAKE3 hash and size)
//!   with the release key (`./dialtone.sh release manifest`); its public key is below. A binary is
//!   installed only if the manifest verifies and the binary matches it, so a binary from a peer
//!   is as trusted as one from GitHub.
//! - **Fetch.** From peers that run the release on the same OS and architecture (iroh-blobs, by
//!   BLAKE3 hash), else from GitHub.
//! - **A/B.** The running binary moves aside as `dialtone.prev`, the new one takes its path, and
//!   the node exits with `EXIT_RESTART` so its service (systemd, launchd, the Windows start
//!   loop) starts the new one. A node with no service runs as its own restart loop
//!   (`supervisor::keep_running`), which does the same.
//! - **Trial.** The new binary must become healthy within `TRIAL_DEADLINE`: gossip joined, and a
//!   neighbor if the old one had any, after running `TRIAL_MIN_UP`. If it does not, or it fails
//!   to start `MAX_TRIAL_STARTS` times, `dialtone.prev` takes the path back, the version is
//!   marked bad (never tried again), and the node exits so the old binary runs.
//!
//! Only a binary in `<state dir>/bin` updates itself (the one a service runs), never a
//! development build run from elsewhere; `DIALTONE_AUTO_UPDATE=0` turns it off.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The public key releases are signed with (`./dialtone.sh release pubkey`).
const RELEASE_PUBLIC_KEY: &str = "56a08fa0ae8a8a9601e2725b891af2d9dbba7598e80121b7074613b2a6c5e473";
/// Where releases are published; `DIALTONE_RELEASE_URL` points elsewhere (a mirror, a test).
pub const DEFAULT_RELEASES_URL: &str = "https://dialtone.earth/releases/dialtone";
pub const MANIFEST_NAME: &str = "dialtone-release.json";
pub const MANIFEST_SCHEMA: &str = "dialtone.release.v1";
/// The exit code a node stops with to have its service start the binary now at its path.
pub const EXIT_RESTART: i32 = 75;
/// `1`: something starts this node again when it exits (the services dialtone installs set
/// it, and so does the restart loop a node without one runs). `0`: nothing does.
pub const SUPERVISED_ENV: &str = "DIALTONE_SUPERVISED";
/// The LaunchAgent label `dialtone daemon install` uses on macOS.
pub const LAUNCHD_LABEL: &str = "com.timcash.dialtone";

/// Whether a service starts the node in `state_dir` (process `pid`, environment `var`) again
/// when it exits. Without one, `up` keeps the node running itself (`supervisor::keep_running`)
/// so an update or a crash does not leave it down.
pub fn has_service(state_dir: &Path, pid: u32, var: impl Fn(&str) -> Option<String>) -> bool {
    match var(SUPERVISED_ENV).as_deref().map(str::trim) {
        Some("1") => return true,
        Some("0") => return false,
        _ => {}
    }
    // Services installed before SUPERVISED_ENV existed. systemd names its unit's main process
    // (a shell in a desktop session inherits another unit's variables).
    if let Some(main) = var("SYSTEMD_EXEC_PID") {
        return main.trim() == pid.to_string();
    }
    var("INVOCATION_ID").is_some()
        || var("XPC_SERVICE_NAME").as_deref() == Some(LAUNCHD_LABEL)
        || (cfg!(windows) && state_dir.join("start-dialtone.cmd").exists())
}
/// A trial binary that has started this many times without becoming healthy is rolled back.
pub const MAX_TRIAL_STARTS: u32 = 3;
/// A trial binary must have run this long, healthy, to be kept on WAN/relay routes.
const TRIAL_MIN_UP: Duration = Duration::from_secs(60);
/// Fast-commit trial duration when gossip is ready and at least one direct LAN/QUIC neighbor is healthy.
const TRIAL_LAN_MIN_UP: Duration = Duration::from_secs(15);
/// ... and must get there within this long of starting (or four beat intervals, if longer).
const TRIAL_DEADLINE: Duration = Duration::from_secs(180);

/// Gossip is joined (set by the Mesh actor).
pub static READY: AtomicBool = AtomicBool::new(false);
/// Current gossip neighbors (set by the Mesh actor).
pub static NEIGHBORS: AtomicU64 = AtomicU64::new(0);
/// Current direct-path QUIC neighbors (set by the Paths actor for fast LAN trial commit).
pub static DIRECT_NEIGHBORS: AtomicU64 = AtomicU64::new(0);
/// The beat interval in seconds (set by the Mesh actor).
pub static BEAT_INTERVAL_SECS: AtomicU64 = AtomicU64::new(5);
static RUNNING_VERSION: OnceLock<String> = OnceLock::new();
static RESTART: OnceLock<tokio_util::sync::CancellationToken> = OnceLock::new();
static RESTART_REQUESTED: AtomicBool = AtomicBool::new(false);
static HEALTHY_COMMIT: OnceLock<tokio::sync::Notify> = OnceLock::new();
static STATE_SAVE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Notified immediately after `commit` keeps a healthy trial binary so the update actor
/// runs post-healthy plugin auto-updates without waiting for a poll tick.
pub fn healthy_commit_notify() -> &'static tokio::sync::Notify {
    HEALTHY_COMMIT.get_or_init(tokio::sync::Notify::new)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: String,
    pub version: String,
    pub assets: Vec<Asset>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asset {
    pub name: String,
    pub sha256: String,
    pub blake3: String,
    pub size: u64,
}

impl Manifest {
    pub fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.iter().find(|a| a.name == name)
    }
}

/// A signed manifest as it travels: the exact bytes that were signed, and the signature (hex).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedManifest {
    pub manifest: String,
    pub sig: String,
}

impl SignedManifest {
    /// The manifest, if the release key signed it.
    pub fn verify(&self) -> Result<Manifest, String> {
        verify_manifest(self.manifest.as_bytes(), &self.sig, &release_public_key()?)
    }
}

fn release_public_key() -> Result<iroh::PublicKey, String> {
    // Tests sign releases with their own key; a published build ignores the override.
    let hex_key = match std::env::var("DIALTONE_RELEASE_PUBKEY") {
        Ok(k) if cfg!(debug_assertions) => k,
        _ => RELEASE_PUBLIC_KEY.to_string(),
    };
    let bytes: [u8; 32] = hex::decode(hex_key.trim())
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or("the release public key is not 32 bytes of hex")?;
    iroh::PublicKey::from_bytes(&bytes).map_err(|e| format!("release public key: {e}"))
}

/// Check `bytes` against `sig_hex` with `key` and parse them.
pub fn verify_manifest(
    bytes: &[u8],
    sig_hex: &str,
    key: &iroh::PublicKey,
) -> Result<Manifest, String> {
    let sig: [u8; 64] = hex::decode(sig_hex.trim())
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or("the manifest signature is not 64 bytes of hex")?;
    key.verify(bytes, &iroh::Signature::from_bytes(&sig))
        .map_err(|_| "the manifest is not signed by the release key".to_string())?;
    let manifest: Manifest =
        serde_json::from_slice(bytes).map_err(|e| format!("bad manifest: {e}"))?;
    if manifest.schema != MANIFEST_SCHEMA {
        return Err(format!("unknown manifest schema {}", manifest.schema));
    }
    parse_version(&manifest.version)
        .ok_or_else(|| format!("bad manifest version {}", manifest.version))?;
    Ok(manifest)
}

/// Independent mesh-driven plugin release manifest schema (`plugins/releases/<name>` in channel KV).
pub const PLUGIN_RELEASE_SCHEMA: &str = "dialtone.plugin.release.v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginHealthCheck {
    #[serde(default)]
    pub offline_args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_path: Option<String>,
    #[serde(default = "default_plugin_health_timeout")]
    pub timeout_secs: u64,
}

fn default_plugin_health_timeout() -> u64 {
    10
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginReleaseAsset {
    pub os: String,
    pub arch: String,
    pub sha256: String,
    pub blake3: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_from_sha256: Option<String>,
    #[serde(default)]
    pub seed_nodes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginReleaseManifest {
    pub schema: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub channel: String,
    pub assets: Vec<PluginReleaseAsset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check: Option<PluginHealthCheck>,
}

impl PluginReleaseManifest {
    pub fn asset_for(&self, os: &str, arch: &str) -> Option<&PluginReleaseAsset> {
        self.assets.iter().find(|a| a.os == os && a.arch == arch)
    }

    pub fn own_asset(&self) -> Option<&PluginReleaseAsset> {
        self.asset_for(std::env::consts::OS, std::env::consts::ARCH)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedPluginRelease {
    pub manifest: String,
    pub sig: String,
}

impl SignedPluginRelease {
    pub fn verify(&self) -> Result<PluginReleaseManifest, String> {
        verify_plugin_release(self.manifest.as_bytes(), &self.sig, &release_public_key()?)
    }
}

pub fn verify_plugin_release(
    bytes: &[u8],
    sig_hex: &str,
    key: &iroh::PublicKey,
) -> Result<PluginReleaseManifest, String> {
    let sig: [u8; 64] = hex::decode(sig_hex.trim())
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or("the plugin release signature is not 64 bytes of hex")?;
    key.verify(bytes, &iroh::Signature::from_bytes(&sig))
        .map_err(|_| "the plugin release manifest is not signed by the release key".to_string())?;
    let manifest: PluginReleaseManifest =
        serde_json::from_slice(bytes).map_err(|e| format!("bad plugin release manifest: {e}"))?;
    if manifest.schema != PLUGIN_RELEASE_SCHEMA {
        return Err(format!("unknown plugin release schema {}", manifest.schema));
    }
    crate::plugin::validate_plugin_name(&manifest.name)?;
    parse_version(&manifest.version)
        .ok_or_else(|| format!("bad plugin release version {}", manifest.version))?;
    Ok(manifest)
}

/// The release binary for an OS and architecture (`std::env::consts` names).
pub fn asset_name(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("windows", "x86_64") => Some("dialtone-windows-x86_64.exe"),
        ("macos", "aarch64") => Some("dialtone-macos-arm64"),
        ("linux", "x86_64") => Some("dialtone-linux-x86_64"),
        ("linux", "aarch64") => Some("dialtone-linux-arm64"),
        _ => None,
    }
}

pub fn own_asset() -> Option<&'static str> {
    asset_name(std::env::consts::OS, std::env::consts::ARCH)
}

/// `"0.5.0"` or `"v0.5.0"` -> (0, 5, 0); a pre-release or build suffix is ignored.
pub fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let core = v.trim().trim_start_matches('v');
    let core = core.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    let v = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(v)
}

/// Whether `candidate` is a later version than `current`.
pub fn newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(c), Some(r)) => c > r,
        _ => false,
    }
}

/// The version this node runs: the release it installed, while its binary is still that
/// one, else the version it was built as.
pub fn running_version() -> &'static str {
    RUNNING_VERSION
        .get()
        .map(String::as_str)
        .unwrap_or(env!("CARGO_PKG_VERSION"))
}

/// What a node remembers about its updates, in `<state dir>/update.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateState {
    /// The binary now at the path is on trial.
    #[serde(default)]
    pub trial: Option<Trial>,
    /// The release this node installed last and kept.
    #[serde(default)]
    pub committed: Option<Installed>,
    /// Versions that were rolled back; never tried again.
    #[serde(default)]
    pub bad: Vec<String>,
    /// The digest of the release binary this node keeps in its store for peers.
    #[serde(default)]
    pub shared: Option<String>,
    /// Main release version just verified healthy that is awaiting post-healthy plugin updates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_plugin_update: Option<String>,
    /// Last main release version for which post-healthy plugin auto-update completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugins_updated_for: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trial {
    pub version: String,
    pub sha256: String,
    /// How many times the trial binary has started.
    pub starts: u32,
    /// Whether the old binary had gossip neighbors (the new one must get one).
    pub had_neighbors: bool,
    /// The beat interval then: peers notice a node that restarted after three of them, so the
    /// deadline is at least four.
    #[serde(default)]
    pub beat_interval_secs: u64,
    pub installed_unix: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installed {
    pub version: String,
    pub sha256: String,
}

/// The files a node's updater keeps, all in its state directory.
#[derive(Clone, Debug)]
pub struct Paths {
    pub state_dir: PathBuf,
    /// The running binary (the path its service starts).
    pub exe: PathBuf,
}

impl Paths {
    pub fn new(state_dir: &Path, exe: &Path) -> Self {
        Paths {
            state_dir: state_dir.to_path_buf(),
            exe: exe.to_path_buf(),
        }
    }

    /// This process's paths: the state dir in use and the binary it runs.
    pub fn current() -> Result<Self, String> {
        let exe = std::env::current_exe().map_err(|e| format!("current binary: {e}"))?;
        Ok(Paths::new(&crate::mesh::default_state_dir(), &exe))
    }

    fn sibling(&self, stem: &str) -> PathBuf {
        let ext = self
            .exe
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        self.exe.with_file_name(format!("{stem}{ext}"))
    }

    /// The binary that ran before the one on trial (the B slot).
    pub fn prev(&self) -> PathBuf {
        self.sibling("dialtone.prev")
    }
    fn new_binary(&self) -> PathBuf {
        self.sibling("dialtone.new")
    }
    fn bad(&self) -> PathBuf {
        self.sibling("dialtone.bad")
    }
    fn state_file(&self) -> PathBuf {
        self.state_dir.join("update.json")
    }
    /// The signed manifest of the release this node runs, served to peers.
    pub fn manifest(&self) -> PathBuf {
        self.state_dir.join("update").join(MANIFEST_NAME)
    }
    fn staged_manifest(&self) -> PathBuf {
        self.state_dir
            .join("update")
            .join(format!("{MANIFEST_NAME}.trial"))
    }

    /// Only the binary a service runs from `<state dir>/bin` updates itself.
    pub fn managed(&self) -> bool {
        let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        self.exe.parent().map(canon) == Some(canon(&self.state_dir.join("bin")))
    }

    pub fn load(&self) -> UpdateState {
        std::fs::read(self.state_file())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, state: &UpdateState) -> Result<(), String> {
        let path = self.state_file();
        let seq = STATE_SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
        let body = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, body).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("{}: {e}", path.display())
        })
    }

    /// The signed manifest of the release this node runs, if it runs one.
    pub fn running_manifest(&self) -> Option<SignedManifest> {
        read_signed(&self.manifest())
    }
}

fn read_signed(path: &Path) -> Option<SignedManifest> {
    let manifest = std::fs::read_to_string(path).ok()?;
    let sig = std::fs::read_to_string(path.with_extension(sig_ext(path))).ok()?;
    Some(SignedManifest { manifest, sig })
}

fn sig_ext(path: &Path) -> String {
    format!(
        "{}.sig",
        path.extension()
            .map(|e| e.to_string_lossy())
            .unwrap_or_default()
    )
}

fn write_signed(path: &Path, signed: &SignedManifest) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(path, &signed.manifest).map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::write(path.with_extension(sig_ext(path)), &signed.sig)
        .map_err(|e| format!("{}: {e}", path.display()))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Whether auto-update is on for this process (see the module docs).
pub fn enabled(paths: &Paths) -> bool {
    std::env::var("DIALTONE_AUTO_UPDATE").map_or(true, |v| v.trim() != "0") && paths.managed()
}

/// Whether a robot cell on this host is currently armed and must not undergo a live binary cutover.
pub fn is_robot_armed(state_dir: &Path) -> bool {
    if std::env::var("DIALTONE_ROBOT_ARMED")
        .ok()
        .as_deref()
        .map(str::trim)
        == Some("1")
    {
        return true;
    }
    state_dir.join("robot.armed").exists() || state_dir.join("robot-armed.lock").exists()
}

/// Evaluate whether an active `Trial` must roll back immediately due to repeated restarts
/// (`starts > MAX_TRIAL_STARTS`) or exceeding wall-clock trial age (`DIALTONE_TRIAL_MAX_AGE_SECS`,
/// default 600s).
pub fn check_trial_should_rollback(trial: &Trial, now_unix: u64) -> Option<String> {
    if trial.starts > MAX_TRIAL_STARTS {
        return Some(format!(
            "v{} started {} times without becoming healthy",
            trial.version, MAX_TRIAL_STARTS
        ));
    }
    let max_age_secs = env_secs("DIALTONE_TRIAL_MAX_AGE_SECS", Duration::from_secs(600)).as_secs();
    if trial.installed_unix > 0 && now_unix.saturating_sub(trial.installed_unix) > max_age_secs {
        return Some(format!(
            "v{} trial exceeded wall-clock max age of {}s without becoming healthy",
            trial.version, max_age_secs
        ));
    }
    None
}

fn verify_candidate_binary(path: &Path) -> Result<(), String> {
    let mut child = std::process::Command::new(path)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| {
            format!(
                "candidate binary pre-cutover self-test spawn failed ({}): {e}",
                path.display()
            )
        })?;
    let timeout = Duration::from_secs(5);
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                return Err(format!(
                    "candidate binary pre-cutover self-test failed: {} --version exited with {status}",
                    path.display()
                ));
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "candidate binary pre-cutover self-test timed out after {}s ({})",
                        timeout.as_secs(),
                        path.display()
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "candidate binary pre-cutover self-test wait failed ({}): {e}",
                    path.display()
                ));
            }
        }
    }
}

/// Called first when a node that owns its state dir starts. Sets the running version, and
/// for a binary on trial counts the start, rolls back after too many, or starts the watchdog
/// that keeps or rolls back the binary.
pub fn on_start(paths: &Paths) {
    let mut state = paths.load();
    let Ok(sha) = sha256_file(&paths.exe) else {
        return;
    };
    let mut version = None;
    if let Some(c) = &state.committed {
        if c.sha256 == sha {
            version = Some(c.version.clone());
        }
    }
    if let Some(mut trial) = state.trial.clone() {
        if trial.sha256 != sha {
            // Rolled back, or replaced by hand: nothing is on trial any more.
            state.trial = None;
            let _ = paths.save(&state);
        } else {
            trial.starts += 1;
            state.trial = Some(trial.clone());
            let _ = paths.save(&state);
            if let Some(why) = check_trial_should_rollback(&trial, crate::now_unix()) {
                rollback(paths, &why);
            }
            crate::dt_info!(
                "[update] v{} is on trial (start {} of {MAX_TRIAL_STARTS}); it is kept once it is healthy",
                trial.version, trial.starts
            );
            if test_marker(&paths.exe) == Some(TestMarker::Panic) {
                panic!("test build that panics when it starts");
            }
            version = Some(trial.version.clone());
            let watched = paths.clone();
            std::thread::spawn(move || watch_trial(&watched, &trial));
        }
    }
    if let Some(v) = version {
        let _ = RUNNING_VERSION.set(v);
    }
}

/// Compute the effective healthy hold time before committing a trial binary.
/// Nodes with at least one direct QUIC/LAN neighbor commit in `lan_min` (default 15s)
/// instead of waiting the full `wan_min` (default 60s).
pub fn effective_trial_min_up(
    direct_neighbors: u64,
    lan_min: Duration,
    wan_min: Duration,
) -> Duration {
    if direct_neighbors > 0 {
        lan_min.min(wan_min)
    } else {
        wan_min
    }
}

/// Keep the binary on trial once it is healthy, or roll it back at the deadline.
fn watch_trial(paths: &Paths, trial: &Trial) {
    let started = Instant::now();
    let wan_min_up = env_secs("DIALTONE_TRIAL_MIN_SECS", TRIAL_MIN_UP);
    let lan_min_up = env_secs("DIALTONE_TRIAL_LAN_MIN_SECS", TRIAL_LAN_MIN_UP);
    let deadline = env_secs("DIALTONE_TRIAL_DEADLINE_SECS", TRIAL_DEADLINE)
        .max(Duration::from_secs(4 * trial.beat_interval_secs));
    let hangs = test_marker(&paths.exe) == Some(TestMarker::Hang);
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let direct = DIRECT_NEIGHBORS.load(Ordering::Relaxed);
        let min_up = effective_trial_min_up(direct, lan_min_up, wan_min_up);
        let healthy = !hangs
            && READY.load(Ordering::Relaxed)
            && (!trial.had_neighbors || NEIGHBORS.load(Ordering::Relaxed) > 0);
        if healthy && started.elapsed() >= min_up {
            match commit(paths, trial) {
                Ok(()) => crate::dt_info!(
                    "[update] kept v{}: it started healthy (elapsed={}s, direct_neighbors={})",
                    trial.version,
                    started.elapsed().as_secs(),
                    direct
                ),
                Err(e) => {
                    crate::dt_error!("[update] could not record v{} as kept: {e}", trial.version)
                }
            }
            return;
        }
        if started.elapsed() >= deadline {
            let why = if !READY.load(Ordering::Relaxed) || hangs {
                "did not join gossip"
            } else {
                "found no gossip neighbor"
            };
            rollback(
                paths,
                &format!("v{} {why} within {}s", trial.version, deadline.as_secs()),
            );
        }
    }
}

fn env_secs(name: &str, default: Duration) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(default)
}

fn commit(paths: &Paths, trial: &Trial) -> Result<(), String> {
    let mut state = paths.load();
    state.trial = None;
    state.bad.retain(|v| v != &trial.version);
    state.committed = Some(Installed {
        version: trial.version.clone(),
        sha256: trial.sha256.clone(),
    });
    state.pending_plugin_update = Some(trial.version.clone());
    // Write the signed manifest first so once update.json exposes pending_plugin_update,
    // the update actor can immediately verify and consume dialtone-release.json.
    if let Some(signed) = read_signed(&paths.staged_manifest()) {
        write_signed(&paths.manifest(), &signed)?;
    }
    paths.save(&state)?;
    healthy_commit_notify().notify_one();
    Ok(())
}

/// Put the previous binary back at the path, mark the trial version bad, and exit so the
/// service starts the previous binary. Returns only when there is nothing to roll back to.
fn rollback(paths: &Paths, why: &str) {
    let mut state = paths.load();
    let version = state.trial.as_ref().map(|t| t.version.clone());
    let prev = paths.prev();
    if !prev.exists() {
        crate::dt_warn!(
            "[update] {why}, but there is no previous binary to go back to; keeping it"
        );
        state.trial = None;
        state.pending_plugin_update = None;
        let _ = paths.save(&state);
        return;
    }
    crate::dt_warn!("[update] rolling back: {why}");
    let _ = std::fs::remove_file(paths.bad());
    // A running binary can be renamed (also on Windows), not overwritten.
    if let Err(e) = std::fs::rename(&paths.exe, paths.bad()) {
        crate::dt_error!("[update] rollback failed: {e}");
        return;
    }
    if let Err(e) = std::fs::rename(&prev, &paths.exe) {
        crate::dt_error!("[update] rollback failed: {e}; restoring the trial binary");
        let _ = std::fs::rename(paths.bad(), &paths.exe);
        return;
    }
    if let Some(v) = version {
        if !state.bad.contains(&v) {
            state.bad.push(v);
        }
    }
    state.trial = None;
    state.pending_plugin_update = None;
    let _ = paths.save(&state);
    crate::dt_warn!("[update] the previous binary is back; exiting so the service starts it");
    std::process::exit(EXIT_RESTART);
}

/// Install `bytes` (checked against `manifest`) as the binary at the path, keeping the running
/// one as `dialtone.prev`, and put it on trial. The caller then restarts the node.
pub fn install(
    paths: &Paths,
    signed: &SignedManifest,
    manifest: &Manifest,
    asset: &Asset,
    bytes: &[u8],
) -> Result<(), String> {
    if is_robot_armed(&paths.state_dir) {
        return Err("refusing core update cutover: robot cell is currently armed".to_string());
    }
    let sha = sha256_hex(bytes);
    if sha != asset.sha256 || bytes.len() as u64 != asset.size {
        return Err(format!("{} does not match the signed manifest", asset.name));
    }
    let new = paths.new_binary();
    std::fs::write(&new, bytes).map_err(|e| format!("{}: {e}", new.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }
    if test_marker(&new).is_none() {
        if let Err(err) = verify_candidate_binary(&new) {
            let _ = std::fs::remove_file(&new);
            return Err(err);
        }
    }
    write_signed(&paths.staged_manifest(), signed)?;
    let prev = paths.prev();
    let _ = std::fs::remove_file(&prev);
    std::fs::rename(&paths.exe, &prev)
        .map_err(|e| format!("move the running binary aside: {e}"))?;
    if let Err(e) = std::fs::rename(&new, &paths.exe) {
        let _ = std::fs::rename(&prev, &paths.exe);
        return Err(format!("put the new binary in place: {e}"));
    }
    let mut state = paths.load();
    state.pending_plugin_update = None;
    state.trial = Some(Trial {
        version: manifest.version.clone(),
        sha256: sha,
        starts: 0,
        had_neighbors: NEIGHBORS.load(Ordering::Relaxed) > 0,
        beat_interval_secs: BEAT_INTERVAL_SECS.load(Ordering::Relaxed),
        installed_unix: crate::now_unix(),
    });
    paths.save(&state)
}

/// Ask the node to shut down so its service starts the binary now at its path.
pub fn request_restart() {
    RESTART_REQUESTED.store(true, Ordering::Relaxed);
    restart_token().cancel();
}

pub fn restart_token() -> &'static tokio_util::sync::CancellationToken {
    RESTART.get_or_init(tokio_util::sync::CancellationToken::new)
}

pub fn restart_requested() -> bool {
    RESTART_REQUESTED.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TestMarker {
    Panic,
    Hang,
}

/// Tests append a marker to a copy of the binary to make it a release that panics when it
/// starts, or never becomes healthy. Only debug builds look.
fn test_marker(exe: &Path) -> Option<TestMarker> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let mut file = std::fs::File::open(exe).ok()?;
    file.seek(SeekFrom::End(-32)).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    let tail = String::from_utf8_lossy(&tail);
    if tail.contains("DIALTONE-TEST-PANIC") {
        Some(TestMarker::Panic)
    } else if tail.contains("DIALTONE-TEST-HANG") {
        Some(TestMarker::Hang)
    } else {
        None
    }
}

/// Install the process-wide `rustls` ring crypto provider once so no `reqwest` or `rustls`
/// call path (including `dialtone plugin install`) can ever panic with
/// "No rustls crypto provider is configured".
pub fn ensure_rustls_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// An HTTPS client with the same TLS setup as iroh (webpki roots, ring).
pub fn http_client() -> Result<reqwest::Client, String> {
    ensure_rustls_crypto_provider();
    let tls = iroh::tls::CaTlsConfig::default()
        .client_config(iroh::tls::default_provider())
        .map_err(|e| format!("tls: {e}"))?;
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .user_agent(concat!("dialtone/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| format!("http client: {e}"))
}

pub fn releases_url() -> String {
    if let Ok(explicit) = std::env::var("DIALTONE_RELEASE_URL") {
        let trimmed = explicit.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(channel) = std::env::var("DIALTONE_UPDATE_CHANNEL") {
        let ch = channel.trim().to_ascii_lowercase();
        if !ch.is_empty()
            && ch != "latest"
            && ch.len() <= 32
            && ch
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return format!("{DEFAULT_RELEASES_URL}/channel/{ch}");
        }
    }
    DEFAULT_RELEASES_URL.to_string()
}

async fn get_bytes(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let resp = client
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("GET {url}: {}", resp.status()));
    }
    Ok(resp
        .bytes()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?
        .to_vec())
}

/// The latest release's signed manifest, from GitHub (or `DIALTONE_RELEASE_URL`).
pub async fn latest_manifest(client: &reqwest::Client) -> Result<SignedManifest, String> {
    let base = format!("{}/latest/download/{MANIFEST_NAME}", releases_url());
    let manifest = get_bytes(client, &base, Duration::from_secs(30)).await?;
    let sig = get_bytes(client, &format!("{base}.sig"), Duration::from_secs(30)).await?;
    Ok(SignedManifest {
        manifest: String::from_utf8(manifest).map_err(|_| "manifest is not UTF-8")?,
        sig: String::from_utf8_lossy(&sig).trim().to_string(),
    })
}

/// A release binary from GitHub (or `DIALTONE_RELEASE_URL`), checked against its manifest.
pub async fn download_asset(
    client: &reqwest::Client,
    manifest: &Manifest,
    asset: &Asset,
) -> Result<Vec<u8>, String> {
    download_asset_from(client, &releases_url(), manifest, asset).await
}

async fn download_asset_from(
    client: &reqwest::Client,
    base_url: &str,
    manifest: &Manifest,
    asset: &Asset,
) -> Result<Vec<u8>, String> {
    let url = format!(
        "{}/download/v{}/{}",
        base_url.trim_end_matches('/'),
        manifest.version,
        asset.name
    );
    let bytes = get_bytes_with_github_auth(client, &url, Duration::from_secs(900)).await?;
    if sha256_hex(&bytes) != asset.sha256 || bytes.len() as u64 != asset.size {
        return Err(format!("{url} does not match the signed manifest"));
    }
    if !asset.blake3.trim().is_empty() {
        let observed_b3 = iroh_blobs::Hash::new(&bytes).to_hex().to_string();
        if observed_b3 != asset.blake3.trim().to_ascii_lowercase() {
            return Err(format!(
                "{url} BLAKE3 hash does not match the signed manifest"
            ));
        }
    }
    Ok(bytes)
}

async fn get_bytes_with_github_auth(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let mut req = client.get(url).timeout(timeout);
    if url.starts_with("https://github.com/") {
        if let Some(tok) = std::env::var("GH_TOKEN")
            .or_else(|_| std::env::var("GITHUB_TOKEN"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            req = req.bearer_auth(tok);
        }
    }
    let resp = req.send().await.map_err(|e| format!("GET {url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("GET {url}: {}", resp.status()));
    }
    Ok(resp
        .bytes()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?
        .to_vec())
}

/// Outcome of checking/updating one installed plugin after a healthy main binary update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginUpdateOutcome {
    Updated {
        name: String,
        from_version: String,
        to_version: String,
        source: String,
    },
    SkippedNotAllowed {
        name: String,
    },
    SkippedUpToDate {
        name: String,
        version: String,
    },
    SkippedNoSource {
        name: String,
        version: String,
        target_version: String,
    },
    FailedRolledBack {
        name: String,
        from_version: String,
        target_version: String,
        error: String,
    },
}

/// Summary returned by [`auto_update_plugins_after_healthy_main`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginUpdateReport {
    pub target_version: String,
    pub outcomes: Vec<PluginUpdateOutcome>,
}

struct FetchedPlugin {
    version: String,
    bytes: Vec<u8>,
    expected_sha256: Option<String>,
    expected_blake3: Option<String>,
    expected_size: Option<u64>,
    source: String,
    source_repo: Option<String>,
}

fn plugin_repo_releases_url(repo: &str) -> String {
    if cfg!(debug_assertions) {
        if let Ok(base) = std::env::var("DIALTONE_PLUGIN_REPO_URL") {
            let trimmed = base.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                return format!("{trimmed}/{repo}/releases");
            }
        }
    }
    let slug = crate::plugin::plugin_repo_slug(repo);
    format!("https://dialtone.earth/releases/{slug}")
}

/// Parse a `sha256sum`-format file (`<64-hex>  <filename>` or bare `<64-hex>`) for `asset_name`.
pub fn parse_sha256_checksum(text: &str, asset_name: &str) -> Result<String, String> {
    let mut fallback: Option<String> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash_part) = parts.next() else {
            continue;
        };
        let Ok(norm) = crate::blob::normalize_digest(hash_part) else {
            continue;
        };
        match parts.next() {
            Some(file_part) => {
                let clean_file = file_part.trim_start_matches('*');
                if clean_file == asset_name
                    || clean_file.ends_with(&format!("/{asset_name}"))
                    || clean_file.ends_with(&format!("\\{asset_name}"))
                {
                    return Ok(norm);
                }
                if fallback.is_none() {
                    fallback = Some(norm);
                }
            }
            None => return Ok(norm),
        }
    }
    fallback.ok_or_else(|| format!("no valid SHA-256 checksum found for {asset_name}"))
}

async fn fetch_plugin_from_recorded_repo(
    client: &reqwest::Client,
    plugin_name: &str,
    repo: &str,
    pinned_digest: Option<&str>,
    target_version: &str,
    release_key: Option<&iroh::PublicKey>,
) -> Result<FetchedPlugin, String> {
    let validated_repo = crate::plugin::validate_plugin_repo(repo)?;
    let base = plugin_repo_releases_url(&validated_repo);
    let candidates = crate::plugin::plugin_asset_candidates(plugin_name)?;

    // 1. Prefer a release-key-signed dialtone-release.json from the plugin repo if present.
    let manifest_url = format!("{base}/latest/download/{MANIFEST_NAME}");
    let sig_url = format!("{manifest_url}.sig");
    if let (Ok(m_bytes), Ok(s_bytes)) = (
        get_bytes_with_github_auth(client, &manifest_url, Duration::from_secs(30)).await,
        get_bytes_with_github_auth(client, &sig_url, Duration::from_secs(30)).await,
    ) {
        let signed = SignedManifest {
            manifest: String::from_utf8(m_bytes)
                .map_err(|_| format!("{validated_repo}: manifest is not UTF-8"))?,
            sig: String::from_utf8_lossy(&s_bytes).trim().to_string(),
        };
        let manifest = match release_key {
            Some(key) => verify_manifest(signed.manifest.as_bytes(), &signed.sig, key),
            None => signed.verify(),
        }
        .map_err(|e| format!("{validated_repo}: {e}"))?;
        let asset = candidates
            .iter()
            .find_map(|c| manifest.asset(c))
            .cloned()
            .ok_or_else(|| {
                format!(
                    "{validated_repo} v{} has no platform asset for plugin '{plugin_name}'",
                    manifest.version
                )
            })?;
        let bytes = download_asset_from(client, &base, &manifest, &asset).await?;
        return Ok(FetchedPlugin {
            version: manifest.version,
            bytes,
            expected_sha256: Some(asset.sha256),
            expected_blake3: Some(asset.blake3),
            expected_size: Some(asset.size),
            source: format!("signed repo release {validated_repo}"),
            source_repo: Some(validated_repo),
        });
    }

    // 2. Otherwise require a verified SHA-256 proof (<asset>.sha256 or channel-signed digest pin).
    let mut last_err = format!("no verified release asset found in {validated_repo}");
    for asset_name in &candidates {
        let asset_url = format!("{base}/latest/download/{asset_name}");
        let sha_url = format!("{asset_url}.sha256");
        let sha_expected =
            match get_bytes_with_github_auth(client, &sha_url, Duration::from_secs(30)).await {
                Ok(raw) => {
                    let text = String::from_utf8_lossy(&raw);
                    Some(parse_sha256_checksum(&text, asset_name)?)
                }
                Err(_) => pinned_digest.map(str::to_string),
            };
        let Some(expected_digest) = sha_expected else {
            last_err = format!(
                "{validated_repo}: refusing unverified asset '{asset_name}' (missing .sha256 checksum and no channel manifest digest pin)"
            );
            continue;
        };
        match get_bytes_with_github_auth(client, &asset_url, Duration::from_secs(300)).await {
            Ok(bytes) => {
                return Ok(FetchedPlugin {
                    version: target_version.to_string(),
                    bytes,
                    expected_sha256: Some(expected_digest),
                    expected_blake3: None,
                    expected_size: None,
                    source: format!("checksum-verified repo {validated_repo} ({asset_name})"),
                    source_repo: Some(validated_repo),
                });
            }
            Err(e) => {
                last_err = format!("{validated_repo}: {e}");
            }
        }
    }
    Err(last_err)
}

/// Update every already-installed plugin that is allowed by at least one subscribed channel's
/// verified manifest and behind `target_version`, strictly after the main binary has been kept
/// healthy (refuses to run while `state.trial` is still active).
///
/// Trust & source order per installed plugin:
/// 1. `builtin-protocol` plugins (e.g. `shell`): regenerated from this healthy main binary.
/// 2. Signed release assets listed in the node's verified `dialtone-release.json` (fetched via
///    `fetch_asset`, typically peer-first over `iroh-blobs` with HTTPS fallback).
/// 3. Recorded `source_repo` fallback (requires either a release-key-signed `dialtone-release.json`
///    or a verified `.sha256` / channel-manifest pinned digest).
///
/// Every decision is logged in the unified log format. Any per-plugin failure rolls back that
/// plugin to its previous version and never breaks the main process or other plugins.
#[allow(clippy::too_many_arguments)]
pub async fn auto_update_plugins_after_healthy_main<F, Fut>(
    paths: &Paths,
    blobs: &crate::blob::Blobs,
    plugins_dir: &Path,
    active_channel_id: Option<&str>,
    target_version: &str,
    fetch_asset: F,
    client: Option<&reqwest::Client>,
    verify_hook: Option<crate::plugin::PluginVerifyHook<'_>>,
) -> PluginUpdateReport
where
    F: Fn(Manifest, Asset) -> Fut,
    Fut: std::future::Future<Output = Result<(Vec<u8>, String), String>>,
{
    let key = release_public_key().ok();
    auto_update_plugins_with_key(
        paths,
        blobs,
        plugins_dir,
        active_channel_id,
        target_version,
        fetch_asset,
        client,
        verify_hook,
        key.as_ref(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn auto_update_plugins_with_key<F, Fut>(
    paths: &Paths,
    blobs: &crate::blob::Blobs,
    plugins_dir: &Path,
    active_channel_id: Option<&str>,
    target_version: &str,
    fetch_asset: F,
    client: Option<&reqwest::Client>,
    verify_hook: Option<crate::plugin::PluginVerifyHook<'_>>,
    release_key: Option<&iroh::PublicKey>,
) -> PluginUpdateReport
where
    F: Fn(Manifest, Asset) -> Fut,
    Fut: std::future::Future<Output = Result<(Vec<u8>, String), String>>,
{
    let mut outcomes = Vec::new();
    let state = paths.load();
    if state.trial.is_some() {
        crate::dt_warn!(
            "[plugin-update] refusing to update plugins: main binary is still on trial"
        );
        return PluginUpdateReport {
            target_version: target_version.to_string(),
            outcomes,
        };
    }

    let installed_names = crate::plugin::list_plugin_names(plugins_dir);
    if installed_names.is_empty() {
        crate::dt_info!(
            "[plugin-update] no installed plugins to check after healthy main update v{target_version}"
        );
        return PluginUpdateReport {
            target_version: target_version.to_string(),
            outcomes,
        };
    }

    let policies = crate::channel_manifest::load_subscribed_channel_policies(
        &paths.state_dir,
        active_channel_id,
    );
    for (cid, reason) in &policies.skipped_channels {
        crate::dt_warn!(
            "[plugin-update] skipping channel '{cid}' policy for auto-update: {reason}"
        );
    }

    let verified_release: Option<Manifest> = match (paths.running_manifest(), release_key) {
        (Some(signed), Some(key)) => {
            match verify_manifest(signed.manifest.as_bytes(), &signed.sig, key) {
                Ok(m) => Some(m),
                Err(e) => {
                    crate::dt_warn!(
                    "[plugin-update] running release manifest failed signature verification: {e}"
                );
                    None
                }
            }
        }
        (Some(_), None) => {
            crate::dt_warn!("[plugin-update] release public key unavailable");
            None
        }
        (None, _) => None,
    };

    crate::dt_info!(
        "[plugin-update] checking {} installed plugin(s) after healthy main update to v{target_version} ({} subscribed channel(s))",
        installed_names.len(),
        policies.subscribed_channels.len()
    );

    for name in installed_names {
        let current = match crate::plugin::load_plugin_manifest(plugins_dir, &name) {
            Ok(m) => m,
            Err(e) => {
                crate::dt_warn!("[plugin-update] skip '{name}': cannot load manifest: {e}");
                continue;
            }
        };

        if !policies.allows_plugin(&name) {
            crate::dt_info!(
                "[plugin-update] skip '{name}': not in allowed_plugins of any subscribed channel"
            );
            outcomes.push(PluginUpdateOutcome::SkippedNotAllowed { name });
            continue;
        }

        let has_independent_repo =
            current.kind != "builtin-protocol" && current.source_repo.is_some();
        if !has_independent_repo && !newer(target_version, &current.version) {
            crate::dt_info!(
                "[plugin-update] skip '{name}': already up to date (v{} >= v{target_version})",
                current.version
            );
            outcomes.push(PluginUpdateOutcome::SkippedUpToDate {
                name,
                version: current.version,
            });
            continue;
        }

        // Resolve candidate build from the highest-trust available source.
        let fetched_opt: Result<Option<FetchedPlugin>, String> = if current.kind
            == "builtin-protocol"
        {
            match crate::plugin::builtin_plugin_bundle_for_version(&name, target_version) {
                Ok((_, _, _, bytes)) => {
                    let sha = sha256_hex(&bytes);
                    let b3 = iroh_blobs::Hash::new(&bytes).to_hex().to_string();
                    let size = bytes.len() as u64;
                    Ok(Some(FetchedPlugin {
                        version: target_version.to_string(),
                        bytes,
                        expected_sha256: Some(sha),
                        expected_blake3: Some(b3),
                        expected_size: Some(size),
                        source: format!("builtin v{target_version}"),
                        source_repo: None,
                    }))
                }
                Err(e) => Err(e),
            }
        } else if let Some(ref rel) = verified_release {
            let candidates = crate::plugin::plugin_asset_candidates(&name).unwrap_or_default();
            let core_asset = candidates.iter().find_map(|c| rel.asset(c)).cloned();
            if let Some(asset) = core_asset
                .filter(|_| !has_independent_repo || newer(&rel.version, &current.version))
            {
                match fetch_asset(rel.clone(), asset.clone()).await {
                    Ok((bytes, source)) => Ok(Some(FetchedPlugin {
                        version: rel.version.clone(),
                        bytes,
                        expected_sha256: Some(asset.sha256),
                        expected_blake3: Some(asset.blake3),
                        expected_size: Some(asset.size),
                        source,
                        source_repo: current.source_repo.clone(),
                    })),
                    Err(e) => Err(e),
                }
            } else if let (Some(repo), Some(http_client)) = (current.source_repo.as_deref(), client)
            {
                fetch_plugin_from_recorded_repo(
                    http_client,
                    &name,
                    repo,
                    policies.pinned_digest(&name).as_deref(),
                    target_version,
                    release_key,
                )
                .await
                .map(Some)
            } else {
                Ok(None)
            }
        } else if let (Some(repo), Some(http_client)) = (current.source_repo.as_deref(), client) {
            fetch_plugin_from_recorded_repo(
                http_client,
                &name,
                repo,
                policies.pinned_digest(&name).as_deref(),
                target_version,
                release_key,
            )
            .await
            .map(Some)
        } else {
            Ok(None)
        };

        let fetched = match fetched_opt {
            Ok(Some(f)) => f,
            Ok(None) => {
                crate::dt_info!(
                    "[plugin-update] skip '{name}': v{} is behind v{target_version} but no signed release asset or source_repo is available",
                    current.version
                );
                outcomes.push(PluginUpdateOutcome::SkippedNoSource {
                    name,
                    version: current.version,
                    target_version: target_version.to_string(),
                });
                continue;
            }
            Err(err) => {
                crate::dt_error!(
                    "[plugin-update] failed to fetch '{name}' v{} -> v{target_version}: {err}; keeping v{}",
                    current.version,
                    current.version
                );
                outcomes.push(PluginUpdateOutcome::FailedRolledBack {
                    name,
                    from_version: current.version,
                    target_version: target_version.to_string(),
                    error: err,
                });
                continue;
            }
        };

        if !newer(&fetched.version, &current.version) {
            crate::dt_info!(
                "[plugin-update] skip '{name}': candidate v{} is not newer than installed v{}",
                fetched.version,
                current.version
            );
            outcomes.push(PluginUpdateOutcome::SkippedUpToDate {
                name,
                version: current.version,
            });
            continue;
        }

        let candidate_digest = crate::blob::digest_of(&fetched.bytes);
        if let Err(err) =
            policies.check_constraints(&name, Some(&fetched.version), Some(&candidate_digest))
        {
            crate::dt_error!(
                "[plugin-update] refused '{name}' v{} -> v{}: {err}; keeping v{}",
                current.version,
                fetched.version,
                current.version
            );
            outcomes.push(PluginUpdateOutcome::FailedRolledBack {
                name,
                from_version: current.version,
                target_version: fetched.version,
                error: err,
            });
            continue;
        }

        let payload = crate::plugin::PluginUpdatePayload {
            target_version: &fetched.version,
            bytes: &fetched.bytes,
            expected_sha256: fetched.expected_sha256.as_deref(),
            expected_blake3: fetched.expected_blake3.as_deref(),
            expected_size: fetched.expected_size,
            source_repo: fetched.source_repo.clone(),
        };

        match crate::plugin::update_installed_plugin_from_bytes(
            blobs,
            plugins_dir,
            &current,
            &payload,
            verify_hook,
        ) {
            Ok(updated) => {
                let channels = policies.allowing_channels(&name).join(",");
                crate::dt_info!(
                    "[plugin-update] updated '{name}' v{} -> v{} from {} (channels=[{channels}], digest={}, previous kept)",
                    current.version,
                    updated.version,
                    fetched.source,
                    updated.blob_digest
                );
                outcomes.push(PluginUpdateOutcome::Updated {
                    name,
                    from_version: current.version,
                    to_version: updated.version,
                    source: fetched.source,
                });
            }
            Err(err) => {
                crate::dt_error!(
                    "[plugin-update] failed to update '{name}' v{} -> v{}: {err}; rolled back to v{}",
                    current.version,
                    fetched.version,
                    current.version
                );
                outcomes.push(PluginUpdateOutcome::FailedRolledBack {
                    name,
                    from_version: current.version,
                    target_version: fetched.version,
                    error: err,
                });
            }
        }
    }

    PluginUpdateReport {
        target_version: target_version.to_string(),
        outcomes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signed(key: &iroh::SecretKey, version: &str) -> SignedManifest {
        let manifest = serde_json::to_string(&serde_json::json!({
            "schema": MANIFEST_SCHEMA,
            "version": version,
            "assets": [{ "name": "dialtone-linux-x86_64", "sha256": "ab", "blake3": "cd", "size": 2 }],
        }))
        .unwrap();
        let sig = hex::encode(key.sign(manifest.as_bytes()).to_bytes());
        SignedManifest { manifest, sig }
    }

    /// A manifest verifies only with the key that signed it, and only unaltered.
    #[test]
    fn manifests_verify_only_signed_and_unaltered() {
        let key = iroh::SecretKey::from_bytes(&[7; 32]);
        let other = iroh::SecretKey::from_bytes(&[8; 32]);
        let s = signed(&key, "0.5.0");
        let m = verify_manifest(s.manifest.as_bytes(), &s.sig, &key.public()).unwrap();
        assert_eq!(m.version, "0.5.0");
        assert!(m.asset("dialtone-linux-x86_64").is_some());
        assert!(verify_manifest(s.manifest.as_bytes(), &s.sig, &other.public()).is_err());
        let altered = s.manifest.replace("0.5.0", "9.5.0");
        assert!(verify_manifest(altered.as_bytes(), &s.sig, &key.public()).is_err());
        assert!(verify_manifest(s.manifest.as_bytes(), "zz", &key.public()).is_err());
    }

    /// A node knows whether a service starts it again: from the variable dialtone's services
    /// set, else from what systemd, launchd or the Windows login loop leave behind.
    #[test]
    fn a_node_knows_whether_a_service_restarts_it() {
        let dir = std::env::temp_dir().join("dialtone-no-such-state-dir");
        let has = |vars: &[(&str, &str)]| {
            let vars: Vec<(String, String)> = vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            has_service(&dir, 42, move |name| {
                vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
            })
        };
        assert!(!has(&[]), "a bare `nohup dialtone up &`");
        assert!(has(&[(SUPERVISED_ENV, "1")]));
        assert!(!has(&[(SUPERVISED_ENV, "0"), ("INVOCATION_ID", "x")]));
        assert!(has(&[("SYSTEMD_EXEC_PID", "42"), ("INVOCATION_ID", "x")]));
        assert!(
            !has(&[("SYSTEMD_EXEC_PID", "7"), ("INVOCATION_ID", "x")]),
            "a shell that inherited another unit's variables"
        );
        assert!(has(&[("INVOCATION_ID", "x")]), "systemd before v248");
        assert!(has(&[("XPC_SERVICE_NAME", LAUNCHD_LABEL)]));
        assert!(!has(&[("XPC_SERVICE_NAME", "0")]), "a macOS terminal");
    }

    #[test]
    fn versions_compare_numerically() {
        assert_eq!(parse_version("v0.10.2"), Some((0, 10, 2)));
        assert_eq!(parse_version("1.2.3-rc1"), Some((1, 2, 3)));
        assert_eq!(parse_version("1.2"), None);
        assert!(newer("0.10.0", "0.9.9"));
        assert!(!newer("0.4.2", "0.4.2"));
        assert!(!newer("junk", "0.1.0"));
    }

    #[test]
    fn every_release_target_has_an_asset() {
        assert_eq!(
            asset_name("windows", "x86_64"),
            Some("dialtone-windows-x86_64.exe")
        );
        assert_eq!(asset_name("macos", "aarch64"), Some("dialtone-macos-arm64"));
        assert_eq!(asset_name("linux", "aarch64"), Some("dialtone-linux-arm64"));
        assert_eq!(asset_name("freebsd", "x86_64"), None);
    }

    fn runnable_stub(tag: &str) -> Vec<u8> {
        if cfg!(windows) {
            format!("@echo off\r\necho {tag}\r\nexit /b 0\r\n").into_bytes()
        } else {
            format!("#!/bin/sh\necho \"{tag}\"\nexit 0\n").into_bytes()
        }
    }

    /// install moves the running binary to the B slot and puts the new one on trial; the
    /// A/B files and state are what `on_start` and `rollback` work from.
    #[test]
    fn install_keeps_the_previous_binary_and_starts_a_trial() {
        let dir = std::env::temp_dir().join(format!("dialtone-update-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let exe = dir.join("bin").join("dialtone");
        std::fs::write(&exe, b"old").unwrap();
        let paths = Paths::new(&dir, &exe);
        assert!(paths.managed());
        let new_bytes = runnable_stub("dialtone 0.9.0");
        let manifest = Manifest {
            schema: MANIFEST_SCHEMA.into(),
            version: "0.9.0".into(),
            assets: vec![Asset {
                name: "x".into(),
                sha256: sha256_hex(&new_bytes),
                blake3: String::new(),
                size: new_bytes.len() as u64,
            }],
        };
        let signed = SignedManifest {
            manifest: "{}".into(),
            sig: "00".into(),
        };
        let wrong = Asset {
            sha256: sha256_hex(b"other"),
            ..manifest.assets[0].clone()
        };
        assert!(install(&paths, &signed, &manifest, &wrong, &new_bytes).is_err());
        install(&paths, &signed, &manifest, &manifest.assets[0], &new_bytes).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), new_bytes);
        assert_eq!(std::fs::read(paths.prev()).unwrap(), b"old");
        let trial = paths.load().trial.unwrap();
        assert_eq!((trial.version.as_str(), trial.starts), ("0.9.0", 0));
        assert_eq!(trial.sha256, sha256_hex(&new_bytes));
        commit(&paths, &trial).unwrap();
        let state = paths.load();
        assert!(state.trial.is_none());
        assert_eq!(state.committed.unwrap().version, "0.9.0");
        assert_eq!(state.pending_plugin_update.as_deref(), Some("0.9.0"));
        assert!(paths.running_manifest().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fake_executable(tag: &str) -> Vec<u8> {
        let mut bytes = if cfg!(windows) {
            b"MZ\x90\x00\x03\x00\x00\x00".to_vec()
        } else {
            b"\x7fELF\x02\x01\x01\x00".to_vec()
        };
        bytes.extend_from_slice(tag.as_bytes());
        bytes
    }

    fn temp_plugin_update_env(tag: &str) -> (PathBuf, Paths, crate::blob::Blobs, PathBuf) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "dialtone-plugin-autoupdate-test-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let exe = root
            .join("bin")
            .join(format!("dialtone{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&exe, b"old-main-bin").unwrap();
        let paths = Paths::new(&root, &exe);
        let store_dir = root.join("blobs");
        let plugins_dir = root.join("plugins");
        let blobs = crate::blob::Blobs::open_blocking(&store_dir).unwrap();
        (root, paths, blobs, plugins_dir)
    }

    fn install_test_binary_plugin(
        blobs: &crate::blob::Blobs,
        plugins_dir: &Path,
        name: &str,
        version: &str,
        bytes: &[u8],
        source_repo: Option<&str>,
    ) -> crate::plugin::PluginManifest {
        let tmp = plugins_dir.join(format!(".seed-{name}.bin"));
        std::fs::create_dir_all(plugins_dir).unwrap();
        std::fs::write(&tmp, bytes).unwrap();
        let mut m = crate::plugin::install_plugin_from_file_with_repo(
            blobs,
            plugins_dir,
            name,
            &tmp,
            source_repo,
        )
        .unwrap();
        let _ = std::fs::remove_file(&tmp);
        m.version = version.to_string();
        std::fs::write(
            plugins_dir.join(name).join("manifest.json"),
            serde_json::to_vec_pretty(&m).unwrap(),
        )
        .unwrap();
        m
    }

    fn sign_release_with_assets(
        key: &iroh::SecretKey,
        version: &str,
        assets: Vec<Asset>,
    ) -> (SignedManifest, Manifest) {
        let manifest = Manifest {
            schema: MANIFEST_SCHEMA.into(),
            version: version.into(),
            assets,
        };
        let manifest_json = serde_json::to_string(&manifest).unwrap();
        let sig = hex::encode(key.sign(manifest_json.as_bytes()).to_bytes());
        (
            SignedManifest {
                manifest: manifest_json,
                sig,
            },
            manifest,
        )
    }

    fn asset_for_bytes(name: &str, bytes: &[u8]) -> Asset {
        Asset {
            name: name.to_string(),
            sha256: sha256_hex(bytes),
            blake3: iroh_blobs::Hash::new(bytes).to_hex().to_string(),
            size: bytes.len() as u64,
        }
    }

    #[test]
    fn plugins_update_only_after_main_is_healthy_and_never_during_trial() {
        let (root, paths, blobs, plugins_dir) = temp_plugin_update_env("healthy-only");
        let rel_key = iroh::SecretKey::from_bytes(&[11; 32]);
        let admin_key = iroh::SecretKey::generate();
        let cid = "ch-aaaaaaaaaaaa";
        let cm = crate::channel_manifest::ChannelManifest::new_signed(
            cid,
            "metal",
            &["logs".into(), "shell".into()],
            &admin_key,
        )
        .unwrap();
        crate::channel_manifest::save_channel_manifest(&root, &cm).unwrap();

        // Pre-install outdated shell (0.5.5) and logs (0.6.4).
        let mut shell_m =
            crate::plugin::install_builtin_plugin(&blobs, &plugins_dir, "shell").unwrap();
        shell_m.version = "0.5.5".into();
        std::fs::write(
            plugins_dir.join("shell").join("manifest.json"),
            serde_json::to_vec_pretty(&shell_m).unwrap(),
        )
        .unwrap();
        let logs_old = fake_executable("logs-v0.6.4");
        let logs_m =
            install_test_binary_plugin(&blobs, &plugins_dir, "logs", "0.6.4", &logs_old, None);

        let main_new = runnable_stub("new-main-v0.9.0");
        let logs_new = fake_executable("logs-v0.9.0");
        let main_asset = asset_for_bytes("dialtone-test", &main_new);
        let logs_asset_name = crate::plugin::plugin_asset_name("logs").unwrap();
        let logs_asset = asset_for_bytes(&logs_asset_name, &logs_new);
        let (signed, manifest) = sign_release_with_assets(
            &rel_key,
            "0.9.0",
            vec![main_asset.clone(), logs_asset.clone()],
        );

        // Install main binary onto trial (NOT yet healthy).
        install(&paths, &signed, &manifest, &main_asset, &main_new).unwrap();
        assert!(paths.load().trial.is_some());
        assert!(paths.load().pending_plugin_update.is_none());

        let rt = tokio::runtime::Runtime::new().unwrap();
        let logs_new_clone = logs_new.clone();
        let during_trial = rt.block_on(auto_update_plugins_with_key(
            &paths,
            &blobs,
            &plugins_dir,
            Some(cid),
            "0.9.0",
            |_m, _a| {
                let bytes = logs_new_clone.clone();
                async move { Ok((bytes, "test-release".to_string())) }
            },
            None,
            None,
            Some(&rel_key.public()),
        ));
        assert!(
            during_trial.outcomes.is_empty(),
            "must not update plugins while main is on trial"
        );
        assert_eq!(
            crate::plugin::load_plugin_manifest(&plugins_dir, "shell")
                .unwrap()
                .version,
            "0.5.5"
        );
        assert_eq!(
            crate::plugin::load_plugin_manifest(&plugins_dir, "logs")
                .unwrap()
                .version,
            "0.6.4"
        );
        assert!(!crate::plugin::prev_manifest_path(&plugins_dir, "logs").exists());

        // Now mark main healthy via commit(): pending_plugin_update becomes Some("0.9.0").
        let trial = paths.load().trial.unwrap();
        commit(&paths, &trial).unwrap();
        assert!(paths.load().trial.is_none());
        assert_eq!(paths.load().pending_plugin_update.as_deref(), Some("0.9.0"));

        let logs_new_clone = logs_new.clone();
        let after_healthy = rt.block_on(auto_update_plugins_with_key(
            &paths,
            &blobs,
            &plugins_dir,
            Some(cid),
            "0.9.0",
            |_m, a| {
                let bytes = logs_new_clone.clone();
                async move { Ok((bytes, format!("signed release ({})", a.name))) }
            },
            None,
            None,
            Some(&rel_key.public()),
        ));
        assert_eq!(after_healthy.outcomes.len(), 2);
        assert!(after_healthy
            .outcomes
            .iter()
            .all(|o| matches!(o, PluginUpdateOutcome::Updated { .. })));

        let shell_after =
            crate::plugin::verify_installed_plugin(&blobs, &plugins_dir, "shell").unwrap();
        assert_eq!(shell_after.version, "0.9.0");
        assert!(crate::plugin::prev_manifest_path(&plugins_dir, "shell").is_file());

        let logs_after =
            crate::plugin::verify_installed_plugin(&blobs, &plugins_dir, "logs").unwrap();
        assert_eq!(logs_after.version, "0.9.0");
        assert_eq!(logs_after.blob_digest, crate::blob::digest_of(&logs_new));
        assert_ne!(logs_after.blob_digest, logs_m.blob_digest);
        assert!(crate::plugin::prev_manifest_path(&plugins_dir, "logs").is_file());
        let resolved = crate::plugin::resolve_plugin_binary(&plugins_dir, "logs").unwrap();
        assert_eq!(resolved.manifest.version, "0.9.0");

        blobs.close_blocking();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plugins_not_allowed_by_subscribed_channels_are_skipped_and_up_to_date_left_alone() {
        let (root, paths, blobs, plugins_dir) = temp_plugin_update_env("allow-and-uptodate");
        let rel_key = iroh::SecretKey::from_bytes(&[12; 32]);
        let admin_a = iroh::SecretKey::generate();
        let admin_b = iroh::SecretKey::generate();
        let cid_a = "ch-111122223333";
        let cid_b = "ch-444455556666";

        // Channel A allows logs, loop, and uninstalled-plugin; Channel B allows agent.
        let ma = crate::channel_manifest::ChannelManifest::new_signed(
            cid_a,
            "alpha",
            &["logs".into(), "loop".into(), "uninstalled-plugin".into()],
            &admin_a,
        )
        .unwrap();
        let mb = crate::channel_manifest::ChannelManifest::new_signed(
            cid_b,
            "beta",
            &["agent".into()],
            &admin_b,
        )
        .unwrap();
        crate::channel_manifest::save_channel_manifest(&root, &ma).unwrap();
        crate::channel_manifest::save_channel_manifest(&root, &mb).unwrap();

        // Install:
        // - logs (0.6.4, behind -> should update)
        // - agent (0.6.3, allowed via second subscribed channel B -> should update)
        // - loop (0.9.0, already up-to-date -> must be left completely alone)
        // - rogue (0.1.0, NOT in any subscribed channel -> must be skipped)
        let logs_old = fake_executable("logs-old");
        let agent_old = fake_executable("agent-old");
        let loop_cur = fake_executable("loop-current");
        let rogue_old = fake_executable("rogue-old");
        install_test_binary_plugin(&blobs, &plugins_dir, "logs", "0.6.4", &logs_old, None);
        install_test_binary_plugin(&blobs, &plugins_dir, "agent", "0.6.3", &agent_old, None);
        let loop_before =
            install_test_binary_plugin(&blobs, &plugins_dir, "loop", "0.9.0", &loop_cur, None);
        let rogue_before =
            install_test_binary_plugin(&blobs, &plugins_dir, "rogue", "0.1.0", &rogue_old, None);

        let logs_new = fake_executable("logs-v0.9.0");
        let agent_new = fake_executable("agent-v0.9.0");
        let loop_new = fake_executable("loop-v0.9.0-should-not-fetch");
        let rogue_new = fake_executable("rogue-v0.9.0-should-not-fetch");
        let uninst_new = fake_executable("uninstalled-v0.9.0-should-not-install");

        let logs_name = crate::plugin::plugin_asset_name("logs").unwrap();
        let agent_name = crate::plugin::plugin_asset_candidates("agent")
            .unwrap()
            .last()
            .unwrap()
            .clone(); // exercise Go-style asset naming too!
        let loop_name = crate::plugin::plugin_asset_name("loop").unwrap();
        let rogue_name = crate::plugin::plugin_asset_name("rogue").unwrap();
        let uninst_name = crate::plugin::plugin_asset_name("uninstalled-plugin").unwrap();

        let (signed, _) = sign_release_with_assets(
            &rel_key,
            "0.9.0",
            vec![
                asset_for_bytes(&logs_name, &logs_new),
                asset_for_bytes(&agent_name, &agent_new),
                asset_for_bytes(&loop_name, &loop_new),
                asset_for_bytes(&rogue_name, &rogue_new),
                asset_for_bytes(&uninst_name, &uninst_new),
            ],
        );
        write_signed(&paths.manifest(), &signed).unwrap();

        let fetched_assets = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let fetched_ref = fetched_assets.clone();
        let map: std::collections::HashMap<String, Vec<u8>> = [
            (logs_name.clone(), logs_new.clone()),
            (agent_name.clone(), agent_new.clone()),
            (loop_name, loop_new),
            (rogue_name, rogue_new),
            (uninst_name, uninst_new),
        ]
        .into_iter()
        .collect();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let report = rt.block_on(auto_update_plugins_with_key(
            &paths,
            &blobs,
            &plugins_dir,
            Some(cid_a),
            "0.9.0",
            |_m, a| {
                fetched_ref.lock().unwrap().push(a.name.clone());
                let payload = map.get(&a.name).cloned();
                async move {
                    payload
                        .map(|b| (b, format!("signed release ({})", a.name)))
                        .ok_or_else(|| "missing".to_string())
                }
            },
            None,
            None,
            Some(&rel_key.public()),
        ));

        assert!(report
            .outcomes
            .iter()
            .any(|o| matches!(o, PluginUpdateOutcome::Updated { name, .. } if name == "logs")));
        assert!(report
            .outcomes
            .iter()
            .any(|o| matches!(o, PluginUpdateOutcome::Updated { name, .. } if name == "agent")));
        assert!(report.outcomes.iter().any(
            |o| matches!(o, PluginUpdateOutcome::SkippedUpToDate { name, .. } if name == "loop")
        ));
        assert!(report.outcomes.iter().any(
            |o| matches!(o, PluginUpdateOutcome::SkippedNotAllowed { name } if name == "rogue")
        ));

        // Up-to-date plugin and disallowed plugin must never be fetched or modified.
        let fetched = fetched_assets.lock().unwrap().clone();
        assert_eq!(
            fetched.len(),
            2,
            "only behind+allowed plugins should be fetched: {fetched:?}"
        );
        assert_eq!(
            crate::plugin::load_plugin_manifest(&plugins_dir, "loop").unwrap(),
            loop_before
        );
        assert!(!crate::plugin::prev_manifest_path(&plugins_dir, "loop").exists());
        assert_eq!(
            crate::plugin::load_plugin_manifest(&plugins_dir, "rogue").unwrap(),
            rogue_before
        );
        assert!(!crate::plugin::prev_manifest_path(&plugins_dir, "rogue").exists());
        // Allowed plugin that was NOT installed must never be newly installed.
        assert!(crate::plugin::load_plugin_manifest(&plugins_dir, "uninstalled-plugin").is_err());

        blobs.close_blocking();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_plugin_update_rolls_back_without_breaking_other_plugins() {
        let (root, paths, blobs, plugins_dir) = temp_plugin_update_env("rollback-plugin");
        let rel_key = iroh::SecretKey::from_bytes(&[13; 32]);
        let admin_key = iroh::SecretKey::generate();
        let cid = "ch-777788889999";

        let cm = crate::channel_manifest::ChannelManifest::new_signed(
            cid,
            "metal",
            &[
                "alpha-good".into(),
                "beta-bad-hash".into(),
                "gamma-post-fail".into(),
                "delta-not-exe".into(),
            ],
            &admin_key,
        )
        .unwrap();
        crate::channel_manifest::save_channel_manifest(&root, &cm).unwrap();

        let alpha_old = fake_executable("alpha-v0.6.0");
        let beta_old = fake_executable("beta-v0.6.0");
        let gamma_old = fake_executable("gamma-v0.6.0");
        let delta_old = fake_executable("delta-v0.6.0");
        let alpha_before = install_test_binary_plugin(
            &blobs,
            &plugins_dir,
            "alpha-good",
            "0.6.0",
            &alpha_old,
            None,
        );
        let beta_before = install_test_binary_plugin(
            &blobs,
            &plugins_dir,
            "beta-bad-hash",
            "0.6.0",
            &beta_old,
            None,
        );
        let gamma_before = install_test_binary_plugin(
            &blobs,
            &plugins_dir,
            "gamma-post-fail",
            "0.6.0",
            &gamma_old,
            None,
        );
        let delta_before = install_test_binary_plugin(
            &blobs,
            &plugins_dir,
            "delta-not-exe",
            "0.6.0",
            &delta_old,
            None,
        );

        let alpha_new = fake_executable("alpha-v0.9.0");
        let beta_expected = fake_executable("beta-v0.9.0-expected");
        let beta_tampered = fake_executable("beta-v0.9.0-TAMPERED");
        let gamma_new = fake_executable("gamma-v0.9.0-will-fail-verify");
        let delta_not_exe = b"<html>502 bad gateway</html>".to_vec();

        let a_name = crate::plugin::plugin_asset_name("alpha-good").unwrap();
        let b_name = crate::plugin::plugin_asset_name("beta-bad-hash").unwrap();
        let g_name = crate::plugin::plugin_asset_name("gamma-post-fail").unwrap();
        let d_name = crate::plugin::plugin_asset_name("delta-not-exe").unwrap();

        let (signed, _) = sign_release_with_assets(
            &rel_key,
            "0.9.0",
            vec![
                asset_for_bytes(&a_name, &alpha_new),
                asset_for_bytes(&b_name, &beta_expected),
                asset_for_bytes(&g_name, &gamma_new),
                asset_for_bytes(&d_name, &delta_not_exe),
            ],
        );
        write_signed(&paths.manifest(), &signed).unwrap();

        let payloads: std::collections::HashMap<String, Vec<u8>> = [
            (a_name.clone(), alpha_new.clone()),
            (b_name.clone(), beta_tampered),
            (g_name.clone(), gamma_new.clone()),
            (d_name.clone(), delta_not_exe),
        ]
        .into_iter()
        .collect();

        // Post-install verify hook fails specifically for gamma-post-fail AFTER manifest.json
        // and the new binary have been written to disk, forcing a true rollback.
        let hook =
            |m: &crate::plugin::PluginManifest, _staged: Option<&Path>| -> Result<(), String> {
                if m.name == "gamma-post-fail" {
                    return Err("simulated post-install health check failure".to_string());
                }
                Ok(())
            };

        let rt = tokio::runtime::Runtime::new().unwrap();
        let report = rt.block_on(auto_update_plugins_with_key(
            &paths,
            &blobs,
            &plugins_dir,
            Some(cid),
            "0.9.0",
            |_m, a| {
                let bytes = payloads.get(&a.name).cloned().unwrap();
                async move { Ok((bytes, format!("test ({})", a.name))) }
            },
            None,
            Some(&hook),
            Some(&rel_key.public()),
        ));

        assert!(report.outcomes.iter().any(
            |o| matches!(o, PluginUpdateOutcome::Updated { name, .. } if name == "alpha-good")
        ));
        assert!(report.outcomes.iter().any(|o| matches!(o, PluginUpdateOutcome::FailedRolledBack { name, .. } if name == "beta-bad-hash")));
        assert!(report.outcomes.iter().any(|o| matches!(o, PluginUpdateOutcome::FailedRolledBack { name, .. } if name == "gamma-post-fail")));
        assert!(report.outcomes.iter().any(|o| matches!(o, PluginUpdateOutcome::FailedRolledBack { name, .. } if name == "delta-not-exe")));

        // Healthy plugin updated cleanly despite sibling failures.
        let alpha_after =
            crate::plugin::verify_installed_plugin(&blobs, &plugins_dir, "alpha-good").unwrap();
        assert_eq!(alpha_after.version, "0.9.0");
        assert_ne!(alpha_after.blob_digest, alpha_before.blob_digest);

        // Every failed plugin is still at v0.6.0, intact and verifiable on disk!
        for (name, before) in [
            ("beta-bad-hash", &beta_before),
            ("gamma-post-fail", &gamma_before),
            ("delta-not-exe", &delta_before),
        ] {
            let after = crate::plugin::verify_installed_plugin(&blobs, &plugins_dir, name).unwrap();
            assert_eq!(after.version, "0.6.0", "{name} should remain at 0.6.0");
            assert_eq!(
                after.blob_digest, before.blob_digest,
                "{name} digest should match previous"
            );
            let resolved = crate::plugin::resolve_plugin_binary(&plugins_dir, name).unwrap();
            assert_eq!(resolved.manifest.blob_digest, before.blob_digest);
        }

        // The failed new staged binary for gamma-post-fail was cleaned up on rollback.
        let gamma_new_short = &sha256_hex(&gamma_new)[..12];
        let ext = if cfg!(windows) { ".exe" } else { "" };
        let failed_staged = plugins_dir
            .join("gamma-post-fail")
            .join("bin")
            .join(format!("dialtone-gamma-post-fail-{gamma_new_short}{ext}"));
        assert!(
            !failed_staged.exists(),
            "failed staged binary should be removed on rollback"
        );

        blobs.close_blocking();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_sha256_checksum_handles_sha256sum_and_bare_hex() {
        let h = "a".repeat(64);
        let b = "b".repeat(64);
        let multi = format!("{b}  other-file\n{h}  dialtone-logs-linux-x86_64\n");
        assert_eq!(
            parse_sha256_checksum(&multi, "dialtone-logs-linux-x86_64").unwrap(),
            format!("sha256:{h}")
        );
        assert_eq!(
            parse_sha256_checksum(&format!("{h}\n"), "anything").unwrap(),
            format!("sha256:{h}")
        );
        assert!(parse_sha256_checksum("not-a-hash  foo\n", "foo").is_err());
    }

    #[test]
    fn channel_constraint_pin_mismatch_refuses_plugin_update_and_preserves_old() {
        let (root, paths, blobs, plugins_dir) = temp_plugin_update_env("constraint-pin");
        let rel_key = iroh::SecretKey::from_bytes(&[14; 32]);
        let admin_key = iroh::SecretKey::generate();
        let cid = "ch-1234567890ab";

        let mut cm = crate::channel_manifest::ChannelManifest::new_signed(
            cid,
            "metal",
            &["logs".into()],
            &admin_key,
        )
        .unwrap();
        let pinned_other = crate::blob::digest_of(b"some-other-pinned-binary");
        cm.allow_plugin(
            "logs",
            Some(crate::channel_manifest::PluginConstraint {
                min_version: None,
                blob_digest: Some(pinned_other),
                blob_digests: std::collections::BTreeMap::new(),
            }),
            &admin_key,
        )
        .unwrap();
        crate::channel_manifest::save_channel_manifest(&root, &cm).unwrap();

        let logs_old = fake_executable("logs-v0.6.4");
        let before =
            install_test_binary_plugin(&blobs, &plugins_dir, "logs", "0.6.4", &logs_old, None);
        let logs_new = fake_executable("logs-v0.9.0-unpinned");
        let logs_name = crate::plugin::plugin_asset_name("logs").unwrap();
        let (signed, _) = sign_release_with_assets(
            &rel_key,
            "0.9.0",
            vec![asset_for_bytes(&logs_name, &logs_new)],
        );
        write_signed(&paths.manifest(), &signed).unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let logs_new_clone = logs_new.clone();
        let report = rt.block_on(auto_update_plugins_with_key(
            &paths,
            &blobs,
            &plugins_dir,
            Some(cid),
            "0.9.0",
            |_m, a| {
                let b = logs_new_clone.clone();
                async move { Ok((b, format!("signed release ({})", a.name))) }
            },
            None,
            None,
            Some(&rel_key.public()),
        ));

        assert!(matches!(
            report.outcomes.as_slice(),
            [PluginUpdateOutcome::FailedRolledBack { name, error, .. }]
                if name == "logs" && error.contains("pinned digest")
        ));
        let after = crate::plugin::verify_installed_plugin(&blobs, &plugins_dir, "logs").unwrap();
        assert_eq!(after.version, "0.6.4");
        assert_eq!(after.blob_digest, before.blob_digest);

        blobs.close_blocking();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn effective_trial_min_up_fast_commits_on_direct_lan_neighbors() {
        let lan = Duration::from_secs(15);
        let wan = Duration::from_secs(60);
        assert_eq!(effective_trial_min_up(0, lan, wan), wan);
        assert_eq!(effective_trial_min_up(1, lan, wan), lan);
        assert_eq!(effective_trial_min_up(5, lan, wan), lan);
        // Never exceeds WAN hold time even if env overrides lan > wan.
        assert_eq!(
            effective_trial_min_up(2, Duration::from_secs(90), Duration::from_secs(30)),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn verify_plugin_release_checks_signature_schema_name_and_asset_selection() {
        let key = iroh::SecretKey::from_bytes(&[42; 32]);
        let other = iroh::SecretKey::from_bytes(&[99; 32]);
        let manifest = PluginReleaseManifest {
            schema: PLUGIN_RELEASE_SCHEMA.to_string(),
            name: "robot-chat".to_string(),
            version: "0.8.71".to_string(),
            channel: "metal".to_string(),
            assets: vec![
                PluginReleaseAsset {
                    os: "windows".to_string(),
                    arch: "x86_64".to_string(),
                    sha256: "a".repeat(64),
                    blake3: "b".repeat(64),
                    size: 14_000_000,
                    delta_from_sha256: None,
                    seed_nodes: vec!["build-1".to_string()],
                },
                PluginReleaseAsset {
                    os: "linux".to_string(),
                    arch: "aarch64".to_string(),
                    sha256: "c".repeat(64),
                    blake3: "d".repeat(64),
                    size: 13_500_000,
                    delta_from_sha256: Some("e".repeat(64)),
                    seed_nodes: vec!["build-1".to_string()],
                },
            ],
            health_check: Some(PluginHealthCheck {
                offline_args: vec![
                    "test".to_string(),
                    "--offline".to_string(),
                    "--json".to_string(),
                ],
                http_path: Some("/api/health".to_string()),
                timeout_secs: 10,
            }),
        };
        let bytes = serde_json::to_vec(&manifest).unwrap();
        let sig = hex::encode(key.sign(&bytes).to_bytes());
        let verified = verify_plugin_release(&bytes, &sig, &key.public()).unwrap();
        assert_eq!(verified.name, "robot-chat");
        assert_eq!(verified.version, "0.8.71");
        assert_eq!(
            verified
                .asset_for("linux", "aarch64")
                .unwrap()
                .seed_nodes
                .as_slice(),
            &["build-1".to_string()]
        );
        assert!(verify_plugin_release(&bytes, &sig, &other.public()).is_err());

        let mut bad_schema = manifest.clone();
        bad_schema.schema = "wrong.schema.v0".to_string();
        let bad_bytes = serde_json::to_vec(&bad_schema).unwrap();
        let bad_sig = hex::encode(key.sign(&bad_bytes).to_bytes());
        assert!(verify_plugin_release(&bad_bytes, &bad_sig, &key.public()).is_err());
    }
}
