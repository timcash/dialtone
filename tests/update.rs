//! Self-update from signed releases, on real nodes: a node keeps a release that starts
//! healthy, rolls back one that panics when it starts and one that never gets healthy, and a
//! node that cannot reach the release server updates from a peer that runs the release.
//!
//! A node with no service keeps itself running through the same updates.
//!
//! A local HTTP server stands in for GitHub, the releases are signed with a test key, and a
//! restart loop stands in for the service (as `start-dialtone.cmd` does). A release binary is
//! this build with a marker appended (`update.rs` reads it in debug builds only).
mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, sleep};
use std::time::Duration;

use common::*;
use dialtone::update::{own_asset, sha256_hex, MANIFEST_NAME, MANIFEST_SCHEMA};
use serde_json::{json, Value};

const SECRET: &str = "dt-E2E_Update_Secret_2026!";

/// Releases signed with a test key, laid out like GitHub's download URLs.
struct Releases {
    root: PathBuf,
    key: iroh::SecretKey,
}

impl Releases {
    fn new(root: PathBuf) -> Self {
        fs::create_dir_all(root.join("latest/download")).unwrap();
        Releases {
            root,
            key: iroh::SecretKey::from_bytes(&[42; 32]),
        }
    }

    fn public_key(&self) -> String {
        hex::encode(self.key.public().as_bytes())
    }

    /// Publish this build as release `version` (with `marker` at its end) as the latest
    /// release; returns its SHA-256.
    fn publish(&self, version: &str, marker: &str) -> String {
        self.publish_with_extras(version, marker, &[])
    }

    /// Publish this build plus optional extra signed assets (e.g. plugin binaries) as release
    /// `version`; returns the main binary's SHA-256.
    fn publish_with_extras(&self, version: &str, marker: &str, extras: &[(&str, &[u8])]) -> String {
        let asset = own_asset().expect("a release target");
        let mut bytes = fs::read(BIN).unwrap();
        bytes.extend_from_slice(format!("\ndialtone test release v{version} {marker}").as_bytes());
        let sha = sha256_hex(&bytes);
        let dir = self.root.join(format!("download/v{version}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(asset), &bytes).unwrap();
        let mut assets = vec![json!({
            "name": asset,
            "sha256": sha,
            "blake3": iroh_blobs::Hash::new(&bytes).to_hex(),
            "size": bytes.len(),
        })];
        for (extra_name, extra_bytes) in extras {
            fs::write(dir.join(extra_name), extra_bytes).unwrap();
            assets.push(json!({
                "name": extra_name,
                "sha256": sha256_hex(extra_bytes),
                "blake3": iroh_blobs::Hash::new(extra_bytes).to_hex(),
                "size": extra_bytes.len(),
            }));
        }
        let manifest = json!({
            "schema": MANIFEST_SCHEMA,
            "version": version,
            "assets": assets,
        })
        .to_string();
        let sig = hex::encode(self.key.sign(manifest.as_bytes()).to_bytes());
        for d in [dir, self.root.join("latest/download")] {
            fs::write(d.join(MANIFEST_NAME), &manifest).unwrap();
            fs::write(d.join(format!("{MANIFEST_NAME}.sig")), &sig).unwrap();
        }
        sha
    }
}

/// Serve `root` over HTTP on a free port; returns the base URL.
fn serve(root: PathBuf) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let root = root.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) <= 2 {
                        break;
                    }
                }
                let path = line.split_whitespace().nth(1).unwrap_or("/");
                let file = root.join(path.trim_start_matches('/'));
                let mut stream = stream;
                match fs::read(&file) {
                    Ok(body) => {
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(&body);
                    }
                    Err(_) => {
                        let _ = stream.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                }
            });
        }
    });
    url
}

/// A node run the way its service runs it: started again whenever it exits.
struct Service {
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    thread: Option<thread::JoinHandle<()>>,
    api: u16,
}

impl Service {
    fn start(
        exe: &Path,
        state: &Path,
        log: &Path,
        api: u16,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let (exe, state, log) = (exe.to_path_buf(), state.to_path_buf(), log.to_path_buf());
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let env: Vec<(String, String)> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let (stop2, child2) = (stop.clone(), child.clone());
        let thread = thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                let out = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log)
                    .unwrap();
                let spawned = Command::new(&exe)
                    .args(&args)
                    .envs(env.iter().map(|(k, v)| (k, v)))
                    .env("DIALTONE_STATE_DIR", &state)
                    .env("DIALTONE_SUPERVISED", "1")
                    .stdin(Stdio::null())
                    .stdout(out.try_clone().unwrap())
                    .stderr(out)
                    .spawn();
                match spawned {
                    Ok(c) => *child2.lock().unwrap() = Some(c),
                    Err(_) => {
                        // The binary is being swapped; try again.
                        sleep(Duration::from_millis(300));
                        continue;
                    }
                }
                loop {
                    sleep(Duration::from_millis(200));
                    let mut guard = child2.lock().unwrap();
                    match guard.as_mut().map(|c| c.try_wait()) {
                        Some(Ok(None)) if !stop2.load(Ordering::Relaxed) => {}
                        _ => break,
                    }
                }
                sleep(Duration::from_millis(500));
            }
        });
        Service {
            stop,
            child,
            thread: Some(thread),
            api,
        }
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(list) = get_json(self.api, "/api/processes") {
            for p in list["processes"].as_array().into_iter().flatten() {
                if let Some(pid) = p["pid"].as_u64() {
                    kill_pid(pid);
                }
            }
        }
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A state dir with this build installed as `<state>/bin/dialtone`, the way a service runs it.
fn install(state: &Path) -> PathBuf {
    fs::create_dir_all(state.join("bin")).unwrap();
    let exe = state
        .join("bin")
        .join(format!("dialtone{}", std::env::consts::EXE_SUFFIX));
    fs::copy(BIN, &exe).unwrap();
    exe
}

fn sha_of(path: &Path) -> String {
    fs::read(path).map(|b| sha256_hex(&b)).unwrap_or_default()
}

fn update_state(state: &Path) -> Value {
    fs::read(state.join("update.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}

fn is_bad(state: &Path, version: &str) -> bool {
    update_state(state)["bad"]
        .as_array()
        .is_some_and(|b| b.iter().any(|v| v == version))
}

fn committed(state: &Path) -> String {
    update_state(state)["committed"]["version"]
        .as_str()
        .unwrap_or("")
        .to_string()
}

fn plugins_updated_for(state: &Path) -> String {
    update_state(state)["plugins_updated_for"]
        .as_str()
        .unwrap_or("")
        .to_string()
}

/// The version `name` runs, as `port`'s node sees it.
fn version_seen(port: u16, name: &str) -> String {
    get_json(port, "/api/mesh")
        .and_then(|m| {
            m["nodes"]
                .as_array()?
                .iter()
                .find(|n| n["node"] == name)
                .and_then(|n| n["version"].as_str().map(str::to_string))
        })
        .unwrap_or_default()
}

/// `until_ok`, but on timeout the panic shows the end of each node's log.
fn wait(secs: u64, what: &str, logs: &[&Path], mut f: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(secs) {
        if f() {
            return;
        }
        sleep(Duration::from_millis(500));
    }
    let tails: Vec<String> = logs
        .iter()
        .map(|l| {
            let text = fs::read_to_string(l).unwrap_or_default();
            let lines: Vec<&str> = text.lines().filter(|l| !l.starts_with("[probe]")).collect();
            format!(
                "--- {}
{}",
                l.display(),
                lines[lines.len().saturating_sub(40)..].join(
                    "
"
                )
            )
        })
        .collect();
    panic!(
        "{what} (gave up after {secs}s)
{}",
        tails.join(
            "
"
        )
    );
}

fn node_env<'a>(url: &'a str, key: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("DIALTONE_RELEASE_URL", url),
        ("DIALTONE_RELEASE_PUBKEY", key),
        ("DIALTONE_UPDATE_CHECK_SECS", "3"),
        ("DIALTONE_TRIAL_MIN_SECS", "3"),
        // Debug builds start slowly on a busy CI runner.
        ("DIALTONE_TRIAL_DEADLINE_SECS", "45"),
    ]
}

// Appending to a signed Mach-O binary breaks its signature, so the test releases do not run
// on macOS.
#[test]
#[cfg_attr(target_os = "macos", ignore = "test releases are unsigned copies")]
fn update_keeps_a_healthy_release_and_rolls_back_bad_ones() {
    let t = TempDir::new("update");
    let releases = Releases::new(t.join("releases"));
    let url = serve(releases.root.clone());
    let key = releases.public_key();
    let state = t.join("u-a");
    let exe = install(&state);
    let original = sha_of(&exe);
    let log = t.join("u-a.log");
    let _a = Service::start(
        &exe,
        &state,
        &log,
        18931,
        &[
            "up",
            "--node",
            "u-a",
            "--listen",
            "127.0.0.1:18931",
            "--private-mesh",
            "--quic-port",
            "19531",
            "--secret",
            SECRET,
        ],
        &node_env(&url, &key),
    );
    until_ok(60, "u-a API up", || get_json(18931, "/api/mesh").is_some());
    let back_on_original = || sha_of(&exe) == original && get_json(18931, "/api/mesh").is_some();

    releases.publish("90.0.0", "DIALTONE-TEST-HANG");
    wait(
        240,
        "a release that never gets healthy is rolled back",
        &[&log],
        || is_bad(&state, "90.0.0"),
    );
    wait(
        120,
        "the previous binary runs again",
        &[&log],
        back_on_original,
    );
    println!("    1. A release that never got healthy was rolled back at its deadline");

    releases.publish("91.0.0", "DIALTONE-TEST-PANIC");
    wait(
        240,
        "a release that panics when it starts is rolled back",
        &[&log],
        || is_bad(&state, "91.0.0"),
    );
    wait(
        120,
        "the previous binary runs again",
        &[&log],
        back_on_original,
    );
    println!("    2. A release that panicked at start was rolled back after 3 starts");

    let good = releases.publish("92.0.0", "");
    wait(240, "a healthy release is kept", &[&log], || {
        committed(&state) == "92.0.0"
    });
    assert_eq!(
        sha_of(&exe),
        good,
        "the kept release is not the binary at the path"
    );
    let prev = exe.with_file_name(format!("dialtone.prev{}", std::env::consts::EXE_SUFFIX));
    assert_eq!(
        sha_of(&prev),
        original,
        "the previous binary is not kept as dialtone.prev"
    );
    wait(60, "u-a reports v92.0.0", &[&log], || {
        version_seen(18931, "u-a") == "92.0.0"
    });
    assert!(is_bad(&state, "90.0.0") && is_bad(&state, "91.0.0"));
    println!("    3. A healthy release was kept; bad ones stay marked and are not retried");
}

#[test]
#[cfg_attr(target_os = "macos", ignore = "test releases are unsigned copies")]
fn a_node_updates_from_a_peer_that_runs_the_release() {
    let t = TempDir::new("update-peer");
    let releases = Releases::new(t.join("releases"));
    let url = serve(releases.root.clone());
    let key = releases.public_key();
    let (sa, sb) = (t.join("p-a"), t.join("p-b"));
    let (exe_a, exe_b) = (install(&sa), install(&sb));
    let (la, lb) = (t.join("p-a.log"), t.join("p-b.log"));
    let _a = Service::start(
        &exe_a,
        &sa,
        &la,
        18932,
        &[
            "up",
            "--node",
            "p-a",
            "--listen",
            "127.0.0.1:18932",
            "--private-mesh",
            "--quic-port",
            "19532",
            "--secret",
            SECRET,
        ],
        &node_env(&url, &key),
    );
    until_ok(60, "p-a API up", || get_json(18932, "/api/mesh").is_some());
    let invite = run_ok(
        Some(&sa),
        &["invite", "--listen", "127.0.0.1:18932", "--ttl", "10m"],
    )
    .trim()
    .to_string();
    run_ok(
        Some(&sb),
        &[
            "join",
            &invite,
            "--node",
            "p-b",
            "--listen",
            "127.0.0.1:18933",
            "--private-mesh",
            "--once",
        ],
    );
    // p-b cannot reach the release server: only p-a can give it the release.
    let _b = Service::start(
        &exe_b,
        &sb,
        &lb,
        18933,
        &[
            "up",
            "--node",
            "p-b",
            "--listen",
            "127.0.0.1:18933",
            "--private-mesh",
            "--quic-port",
            "19533",
        ],
        &node_env("http://127.0.0.1:9", &key),
    );
    wait(120, "p-a and p-b see each other", &[&la, &lb], || {
        !version_seen(18932, "p-b").is_empty() && !version_seen(18933, "p-a").is_empty()
    });

    let good = releases.publish("93.0.0", "");
    wait(
        300,
        "p-a keeps the release from the server",
        &[&la, &lb],
        || committed(&sa) == "93.0.0",
    );
    wait(300, "p-b keeps the release from p-a", &[&la, &lb], || {
        committed(&sb) == "93.0.0"
    });
    assert_eq!(sha_of(&exe_b), good);
    let log = fs::read_to_string(&lb).unwrap_or_default();
    assert!(
        log.contains("from peers"),
        "p-b did not get the binary from p-a:\n{log}"
    );
    println!("    4. A node that cannot reach the release server updated from a peer");
}

/// The node started in a directory: when dropped, every process running a binary under it is
/// killed, since a node that keeps itself running hands over to a new process (on Windows a
/// new PID) at each update.
struct KillUnder(PathBuf, Child);

impl Drop for KillUnder {
    fn drop(&mut self) {
        let dir = self.0.to_string_lossy().to_string();
        #[cfg(unix)]
        let _ = Command::new("pkill").args(["-9", "-f", &dir]).status();
        #[cfg(windows)]
        let _ = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "Get-CimInstance Win32_Process | Where-Object {{ $_.ExecutablePath -like '{dir}*' }} | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}"
                ),
            ])
            .status();
        let _ = self.1.wait();
        sleep(Duration::from_millis(500));
    }
}

/// A node started once with nothing to start it again, as `dialtone join` starts one on a host
/// without a service manager (a container without systemd): it restarts itself into an update,
/// and through a release that panics at start until that release is rolled back.
#[test]
#[cfg_attr(target_os = "macos", ignore = "test releases are unsigned copies")]
fn a_node_without_a_service_restarts_itself() {
    let t = TempDir::new("update-alone");
    let releases = Releases::new(t.join("releases"));
    let url = serve(releases.root.clone());
    let key = releases.public_key();
    let state = t.join("n-a");
    let exe = install(&state);
    let original = sha_of(&exe);
    let log = t.join("n-a.log");
    let out = fs::File::create(&log).unwrap();
    let node = Command::new(&exe)
        .args([
            "up",
            "--node",
            "n-a",
            "--listen",
            "127.0.0.1:18934",
            "--private-mesh",
            "--quic-port",
            "19534",
            "--secret",
            SECRET,
        ])
        .envs(node_env(&url, &key))
        .env("DIALTONE_STATE_DIR", &state)
        .env("DIALTONE_SUPERVISED", "0")
        .stdin(Stdio::null())
        .stdout(out.try_clone().unwrap())
        .stderr(out)
        .spawn()
        .unwrap();
    let _kill = KillUnder(state.clone(), node);
    until_ok(60, "n-a API up", || get_json(18934, "/api/mesh").is_some());

    releases.publish("94.0.0", "DIALTONE-TEST-PANIC");
    wait(
        300,
        "a release that panics when it starts is rolled back",
        &[&log],
        || is_bad(&state, "94.0.0"),
    );
    wait(120, "the previous binary runs again", &[&log], || {
        sha_of(&exe) == original && get_json(18934, "/api/mesh").is_some()
    });
    println!("    5. With no service, a release that panicked at start was rolled back");

    releases.publish("95.0.0", "");
    wait(240, "a healthy release is kept", &[&log], || {
        committed(&state) == "95.0.0"
    });
    wait(60, "n-a reports v95.0.0", &[&log], || {
        version_seen(18934, "n-a") == "95.0.0"
    });
    let text = fs::read_to_string(&log).unwrap_or_default();
    assert!(
        text.contains("[supervisor] the node exited to restart"),
        "n-a did not restart itself:\n{text}"
    );
    println!("    6. With no service, the node restarted itself into a healthy release");
}

fn fake_plugin_binary(tag: &str) -> Vec<u8> {
    let mut bytes = if cfg!(windows) {
        b"MZ\x90\x00\x03\x00\x00\x00".to_vec()
    } else {
        b"\x7fELF\x02\x01\x01\x00".to_vec()
    };
    bytes.extend_from_slice(tag.as_bytes());
    bytes
}

fn seed_plugin_binary(
    blobs: &dialtone::blob::Blobs,
    plugins_dir: &Path,
    name: &str,
    version: &str,
    bytes: &[u8],
) -> dialtone::plugin::PluginManifest {
    fs::create_dir_all(plugins_dir).unwrap();
    let tmp = plugins_dir.join(format!(".seed-{name}.bin"));
    fs::write(&tmp, bytes).unwrap();
    let mut manifest =
        dialtone::plugin::install_plugin_from_file(blobs, plugins_dir, name, &tmp).unwrap();
    let _ = fs::remove_file(&tmp);
    manifest.version = version.to_string();
    fs::write(
        plugins_dir.join(name).join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    manifest
}

#[test]
#[cfg_attr(target_os = "macos", ignore = "test releases are unsigned copies")]
fn plugin_autoupdate_runs_only_after_healthy_main_and_not_after_rollback() {
    let t = TempDir::new("update-plugins");
    let releases = Releases::new(t.join("releases"));
    let url = serve(releases.root.clone());
    let key = releases.public_key();
    let state = t.join("u-p");
    let exe = install(&state);
    let original = sha_of(&exe);
    let log = t.join("u-p.log");

    // Configure subscribed channel "metal" with a signed manifest allowing logs, loop, shell,
    // and uninstalled-agent (but NOT rogue).
    let channel_keys = dialtone::mesh::derive_channel_keys_v2("metal", SECRET);
    let cid = channel_keys.fingerprint();
    let admin_key = iroh::SecretKey::generate();
    let cm = dialtone::channel_manifest::ChannelManifest::new_signed(
        &cid,
        "metal",
        &[
            "logs".to_string(),
            "loop".to_string(),
            "shell".to_string(),
            "uninstalled-agent".to_string(),
        ],
        &admin_key,
    )
    .unwrap();
    dialtone::channel_manifest::save_channel_manifest(&state, &cm).unwrap();

    // Seed installed plugins in the node's store before starting the daemon.
    let store_dir = state.join("blobs");
    let plugins_dir = state.join("plugins");
    let blobs = dialtone::blob::Blobs::open_blocking(&store_dir).unwrap();
    let mut shell_before =
        dialtone::plugin::install_builtin_plugin(&blobs, &plugins_dir, "shell").unwrap();
    shell_before.version = "0.5.5".to_string();
    fs::write(
        plugins_dir.join("shell").join("manifest.json"),
        serde_json::to_vec_pretty(&shell_before).unwrap(),
    )
    .unwrap();
    let logs_old = fake_plugin_binary("logs-v0.6.4");
    let loop_cur = fake_plugin_binary("loop-v96.0.0-current");
    let rogue_old = fake_plugin_binary("rogue-v0.1.0");
    let logs_before = seed_plugin_binary(&blobs, &plugins_dir, "logs", "0.6.4", &logs_old);
    let loop_before = seed_plugin_binary(&blobs, &plugins_dir, "loop", "96.0.0", &loop_cur);
    let rogue_before = seed_plugin_binary(&blobs, &plugins_dir, "rogue", "0.1.0", &rogue_old);
    blobs.close_blocking();

    let _node = Service::start(
        &exe,
        &state,
        &log,
        18935,
        &[
            "up",
            "--node",
            "u-p",
            "--listen",
            "127.0.0.1:18935",
            "--private-mesh",
            "--quic-port",
            "19535",
            "--channel",
            "metal",
            "--secret",
            SECRET,
        ],
        &node_env(&url, &key),
    );
    until_ok(60, "u-p API up", || get_json(18935, "/api/mesh").is_some());
    let back_on_original = || sha_of(&exe) == original && get_json(18935, "/api/mesh").is_some();

    let logs_asset = dialtone::plugin::plugin_asset_name("logs").unwrap();
    let loop_asset = dialtone::plugin::plugin_asset_name("loop").unwrap();
    let rogue_asset = dialtone::plugin::plugin_asset_name("rogue").unwrap();
    let uninst_asset = dialtone::plugin::plugin_asset_name("uninstalled-agent").unwrap();

    // 1. A bad main release that rolls back must NEVER update any plugin.
    let logs_v95 = fake_plugin_binary("logs-v95.0.0-bad-main");
    let rogue_v95 = fake_plugin_binary("rogue-v95.0.0-bad-main");
    releases.publish_with_extras(
        "95.0.0",
        "DIALTONE-TEST-PANIC",
        &[(&logs_asset, &logs_v95), (&rogue_asset, &rogue_v95)],
    );
    wait(240, "bad release v95.0.0 rolls back", &[&log], || {
        is_bad(&state, "95.0.0")
    });
    wait(120, "original binary runs again", &[&log], back_on_original);
    assert_eq!(plugins_updated_for(&state), "");
    assert_eq!(
        dialtone::plugin::load_plugin_manifest(&plugins_dir, "shell")
            .unwrap()
            .version,
        "0.5.5"
    );
    assert_eq!(
        dialtone::plugin::load_plugin_manifest(&plugins_dir, "logs").unwrap(),
        logs_before
    );
    assert!(!dialtone::plugin::prev_manifest_path(&plugins_dir, "logs").exists());
    assert!(!dialtone::plugin::prev_manifest_path(&plugins_dir, "shell").exists());

    // 2. A healthy main release updates allowed behind plugins after commit, leaves up-to-date
    //    and disallowed plugins untouched, and never installs uninstalled plugins.
    let logs_v96 = fake_plugin_binary("logs-v96.0.0-healthy");
    let loop_v96 = fake_plugin_binary("loop-v96.0.0-should-not-replace");
    let rogue_v96 = fake_plugin_binary("rogue-v96.0.0-disallowed");
    let uninst_v96 = fake_plugin_binary("uninstalled-agent-v96.0.0");
    let good_main = releases.publish_with_extras(
        "96.0.0",
        "",
        &[
            (&logs_asset, &logs_v96),
            (&loop_asset, &loop_v96),
            (&rogue_asset, &rogue_v96),
            (&uninst_asset, &uninst_v96),
        ],
    );
    wait(240, "healthy main v96.0.0 is kept", &[&log], || {
        committed(&state) == "96.0.0"
    });
    assert_eq!(sha_of(&exe), good_main);
    wait(
        120,
        "post-healthy plugin auto-update completes for v96.0.0",
        &[&log],
        || plugins_updated_for(&state) == "96.0.0",
    );

    // shell (builtin-protocol) updated 0.5.5 -> 96.0.0 with previous manifest kept.
    let shell_after = dialtone::plugin::load_plugin_manifest(&plugins_dir, "shell").unwrap();
    assert_eq!(shell_after.version, "96.0.0");
    assert!(dialtone::plugin::prev_manifest_path(&plugins_dir, "shell").is_file());

    // logs (blob-binary) updated 0.6.4 -> 96.0.0, verified on disk, previous manifest kept.
    let logs_after = dialtone::plugin::load_plugin_manifest(&plugins_dir, "logs").unwrap();
    assert_eq!(logs_after.version, "96.0.0");
    assert_eq!(logs_after.blob_digest, dialtone::blob::digest_of(&logs_v96));
    assert!(dialtone::plugin::prev_manifest_path(&plugins_dir, "logs").is_file());
    let resolved_logs = dialtone::plugin::resolve_plugin_binary(&plugins_dir, "logs").unwrap();
    assert_eq!(resolved_logs.manifest.version, "96.0.0");

    // loop (already 96.0.0) left completely untouched.
    assert_eq!(
        dialtone::plugin::load_plugin_manifest(&plugins_dir, "loop").unwrap(),
        loop_before
    );
    assert!(!dialtone::plugin::prev_manifest_path(&plugins_dir, "loop").exists());

    // rogue (not in allowed_plugins) skipped and left untouched.
    assert_eq!(
        dialtone::plugin::load_plugin_manifest(&plugins_dir, "rogue").unwrap(),
        rogue_before
    );
    assert!(!dialtone::plugin::prev_manifest_path(&plugins_dir, "rogue").exists());

    // uninstalled-agent (allowed, not installed) never installed.
    assert!(dialtone::plugin::load_plugin_manifest(&plugins_dir, "uninstalled-agent").is_err());

    // Verify unified log format lines for plugin auto-update decisions.
    let log_text = fs::read_to_string(&log).unwrap_or_default();
    let plugin_lines: Vec<&str> = log_text
        .lines()
        .filter(|l| l.contains("[plugin-update]"))
        .collect();
    assert!(
        !plugin_lines.is_empty(),
        "expected [plugin-update] lines in log:\n{log_text}"
    );
    for line in &plugin_lines {
        let parts: Vec<&str> = line.splitn(4, ' ').collect();
        assert_eq!(parts.len(), 4, "bad unified log format: {line:?}");
        assert!(
            matches!(parts[1], "DEBUG" | "INFO" | "WARN" | "ERROR"),
            "bad level in {line:?}"
        );
        assert_eq!(
            parts[2].split(':').count(),
            3,
            "expected file:func:line in {line:?}"
        );
    }
}

/// Compile a tiny standalone native executable with `rustc` that prints its own plugin name,
/// version, and CLI arguments so E2E verification tests real plugin execution through `dialtone`.
fn compile_runnable_plugin(dir: &Path, name: &str, version: &str) -> Vec<u8> {
    fs::create_dir_all(dir).unwrap();
    let safe_ver = version.replace('.', "_");
    let src_path = dir.join(format!("{name}_{safe_ver}.rs"));
    let out_path = dir.join(format!("{name}_{safe_ver}{}", std::env::consts::EXE_SUFFIX));
    let src = format!(
        "fn main() {{\n\
         \tlet args: Vec<String> = std::env::args().skip(1).collect();\n\
         \tprintln!(\"plugin={name} version={version} args={{}}\", args.join(\" \"));\n\
         }}\n"
    );
    fs::write(&src_path, src).unwrap();
    let out = Command::new("rustc")
        .args(["-C", "opt-level=0", "-o"])
        .arg(&out_path)
        .arg(&src_path)
        .output()
        .expect("invoke rustc to build test plugin executable");
    assert!(
        out.status.success(),
        "rustc failed building test plugin {name} v{version}:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    fs::read(&out_path).unwrap()
}

/// End-to-end verification in an isolated temp directory with its own dialtone home:
/// installs the built `dialtone` binary, self-updates to a signed healthy release, and verifies
/// through each plugin's own executed CLI output and the node's unified logs that:
/// - the main binary is confirmed healthy before any plugin update runs,
/// - an allowed out-of-date plugin updates automatically (verified by `dialtone allowed-tool --version`),
/// - a plugin not allowed by any subscribed channel is left untouched (verified by executing its
///   resolved binary and checking channel policy refusal).
#[test]
#[cfg_attr(target_os = "macos", ignore = "test releases are unsigned copies")]
fn e2e_verified_plugin_behavior_after_healthy_main_update() {
    let t = TempDir::new("update-plugin-behavior");
    let releases = Releases::new(t.join("releases"));
    let url = serve(releases.root.clone());
    let key = releases.public_key();
    let state = t.join("dialtone-home");
    let exe = install(&state);
    let log = t.join("node.log");
    let build_dir = t.join("plugin-builds");

    // Compile real native plugin executables for old (0.6.3) and new (97.0.0) versions.
    let allowed_old = compile_runnable_plugin(&build_dir, "allowed-tool", "0.6.3");
    let allowed_new = compile_runnable_plugin(&build_dir, "allowed-tool", "97.0.0");
    let denied_old = compile_runnable_plugin(&build_dir, "denied-tool", "0.6.3");
    let denied_new = compile_runnable_plugin(&build_dir, "denied-tool", "97.0.0");

    // Configure subscribed channel "metal" with a signed manifest allowing only
    // `allowed-tool` and `shell` (explicitly NOT `denied-tool`).
    let channel_keys = dialtone::mesh::derive_channel_keys_v2("metal", SECRET);
    let cid = channel_keys.fingerprint();
    let admin_key = iroh::SecretKey::generate();
    let cm = dialtone::channel_manifest::ChannelManifest::new_signed(
        &cid,
        "metal",
        &["allowed-tool".to_string(), "shell".to_string()],
        &admin_key,
    )
    .unwrap();
    dialtone::channel_manifest::save_channel_manifest(&state, &cm).unwrap();

    // Seed plugins into the isolated dialtone home before starting the node.
    let store_dir = state.join("blobs");
    let plugins_dir = state.join("plugins");
    let blobs = dialtone::blob::Blobs::open_blocking(&store_dir).unwrap();
    let mut shell_before =
        dialtone::plugin::install_builtin_plugin(&blobs, &plugins_dir, "shell").unwrap();
    shell_before.version = "0.5.5".to_string();
    fs::write(
        plugins_dir.join("shell").join("manifest.json"),
        serde_json::to_vec_pretty(&shell_before).unwrap(),
    )
    .unwrap();
    let allowed_before =
        seed_plugin_binary(&blobs, &plugins_dir, "allowed-tool", "0.6.3", &allowed_old);
    let denied_before =
        seed_plugin_binary(&blobs, &plugins_dir, "denied-tool", "0.6.3", &denied_old);
    blobs.close_blocking();

    // Verify BEFORE update: `dialtone allowed-tool --version` runs the 0.6.3 binary.
    let run_cli = |args: &[&str]| {
        Command::new(&exe)
            .args(args)
            .env("DIALTONE_STATE_DIR", &state)
            .env("DIALTONE_HOME", &state)
            .output()
            .expect("run isolated dialtone CLI")
    };
    let before_allowed_out = run_cli(&["allowed-tool", "--version"]);
    assert!(
        before_allowed_out.status.success(),
        "allowed-tool before update failed: {}",
        String::from_utf8_lossy(&before_allowed_out.stderr)
    );
    let before_allowed_stdout = String::from_utf8_lossy(&before_allowed_out.stdout)
        .trim()
        .to_string();
    assert_eq!(
        before_allowed_stdout,
        "plugin=allowed-tool version=0.6.3 args=--version"
    );

    let resolved_denied_before =
        dialtone::plugin::resolve_plugin_binary(&plugins_dir, "denied-tool").unwrap();
    let denied_before_out = Command::new(&resolved_denied_before.binary_path)
        .arg("--version")
        .output()
        .expect("run denied-tool binary before update");
    let before_denied_stdout = String::from_utf8_lossy(&denied_before_out.stdout)
        .trim()
        .to_string();
    assert_eq!(
        before_denied_stdout,
        "plugin=denied-tool version=0.6.3 args=--version"
    );

    // Start the isolated node running our installed main binary.
    let _node = Service::start(
        &exe,
        &state,
        &log,
        18936,
        &[
            "up",
            "--node",
            "u-behav",
            "--listen",
            "127.0.0.1:18936",
            "--private-mesh",
            "--quic-port",
            "19536",
            "--channel",
            "metal",
            "--secret",
            SECRET,
        ],
        &node_env(&url, &key),
    );
    until_ok(60, "u-behav API up", || {
        get_json(18936, "/api/mesh").is_some()
    });

    // Publish healthy signed release 97.0.0 carrying both plugin binaries.
    let allowed_asset = dialtone::plugin::plugin_asset_name("allowed-tool").unwrap();
    let denied_asset = dialtone::plugin::plugin_asset_name("denied-tool").unwrap();
    releases.publish_with_extras(
        "97.0.0",
        "",
        &[(&allowed_asset, &allowed_new), (&denied_asset, &denied_new)],
    );

    wait(240, "healthy main v97.0.0 is kept", &[&log], || {
        committed(&state) == "97.0.0"
    });
    wait(60, "u-behav reports v97.0.0", &[&log], || {
        version_seen(18936, "u-behav") == "97.0.0"
    });
    wait(
        120,
        "post-healthy plugin auto-update completes for v97.0.0",
        &[&log],
        || plugins_updated_for(&state) == "97.0.0",
    );

    // Verify AFTER healthy main update via real plugin execution through `dialtone`:
    let after_allowed_out = run_cli(&["allowed-tool", "--version"]);
    assert!(
        after_allowed_out.status.success(),
        "allowed-tool after update failed: {}",
        String::from_utf8_lossy(&after_allowed_out.stderr)
    );
    let after_allowed_stdout = String::from_utf8_lossy(&after_allowed_out.stdout)
        .trim()
        .to_string();
    assert_eq!(
        after_allowed_stdout,
        "plugin=allowed-tool version=97.0.0 args=--version"
    );

    // Disallowed plugin must NOT have been updated: its binary still reports 0.6.3, its manifest
    // is unchanged, no prev backup was written, and CLI dispatch still refuses it fail-closed.
    assert_eq!(
        dialtone::plugin::load_plugin_manifest(&plugins_dir, "denied-tool").unwrap(),
        denied_before
    );
    assert!(!dialtone::plugin::prev_manifest_path(&plugins_dir, "denied-tool").exists());
    let resolved_denied_after =
        dialtone::plugin::resolve_plugin_binary(&plugins_dir, "denied-tool").unwrap();
    let denied_after_out = Command::new(&resolved_denied_after.binary_path)
        .arg("--version")
        .output()
        .expect("run denied-tool binary after update");
    let after_denied_stdout = String::from_utf8_lossy(&denied_after_out.stdout)
        .trim()
        .to_string();
    assert_eq!(
        after_denied_stdout,
        "plugin=denied-tool version=0.6.3 args=--version"
    );
    let denied_cli_out = run_cli(&["denied-tool", "--version"]);
    assert!(
        !denied_cli_out.status.success(),
        "expected denied-tool CLI dispatch to remain refused by channel manifest"
    );

    // Allowed plugin kept its previous manifest for rollback and updated its digest.
    let allowed_after =
        dialtone::plugin::load_plugin_manifest(&plugins_dir, "allowed-tool").unwrap();
    assert_eq!(allowed_after.version, "97.0.0");
    assert_ne!(allowed_after.blob_digest, allowed_before.blob_digest);
    assert!(dialtone::plugin::prev_manifest_path(&plugins_dir, "allowed-tool").is_file());
    assert_eq!(
        dialtone::plugin::load_plugin_manifest(&plugins_dir, "shell")
            .unwrap()
            .version,
        "97.0.0"
    );

    // Verify chronological ordering in the node's unified logs: main healthy commit FIRST,
    // then plugin auto-update decisions.
    let log_text = fs::read_to_string(&log).unwrap_or_default();
    let kept_pos = log_text
        .find("[update] kept v97.0.0: it started healthy")
        .expect("missing healthy commit log line");
    let updated_pos = log_text
        .find("[plugin-update] updated 'allowed-tool' v0.6.3 -> v97.0.0")
        .expect("missing allowed-tool update log line");
    let skipped_pos = log_text
        .find(
            "[plugin-update] skip 'denied-tool': not in allowed_plugins of any subscribed channel",
        )
        .expect("missing denied-tool skip log line");
    assert!(
        kept_pos < updated_pos && kept_pos < skipped_pos,
        "plugin auto-update logged before main binary healthy commit:\n{log_text}"
    );

    println!("EVIDENCE_BEFORE_ALLOWED: {before_allowed_stdout}");
    println!("EVIDENCE_AFTER_ALLOWED:  {after_allowed_stdout}");
    println!("EVIDENCE_BEFORE_DENIED:  {before_denied_stdout}");
    println!("EVIDENCE_AFTER_DENIED:   {after_denied_stdout}");
    for line in log_text
        .lines()
        .filter(|l| l.contains("[update] kept v97.0.0") || l.contains("[plugin-update]"))
    {
        println!("EVIDENCE_LOG: {line}");
    }
}
