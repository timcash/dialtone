//! Locked verifier for task-dialtone-updater-allowlist-fixes:
//! verify_hook_wired==1 && independent_plugin_version_update==1 && fail_closed_no_manifest==1 && early_crash_rollback_and_armed_guard==1

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use dialtone::blob::Blobs;
use dialtone::channel_manifest::{
    check_plugin_allowed, save_channel_manifest, ChannelManifest, PluginPolicyDecision,
};
use dialtone::plugin::{
    install_plugin_from_file_with_repo, verify_installed_plugin, verify_staged_plugin_binary,
    PluginManifest, PluginUpdatePayload,
};
use dialtone::update::{
    auto_update_plugins_with_key, check_trial_should_rollback, install, is_robot_armed, sha256_hex,
    Asset, Manifest, Paths, PluginUpdateOutcome, SignedManifest, Trial, MANIFEST_SCHEMA,
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!(
        "dialtone-updater-fix-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn sign_manifest(key: &iroh::SecretKey, manifest: &Manifest) -> SignedManifest {
    let raw = serde_json::to_string(manifest).unwrap();
    let sig = hex::encode(key.sign(raw.as_bytes()).to_bytes());
    SignedManifest { manifest: raw, sig }
}

fn install_test_plugin(
    blobs: &Blobs,
    plugins_dir: &Path,
    name: &str,
    version: &str,
    bytes: &[u8],
    source_repo: Option<&str>,
) -> PluginManifest {
    fs::create_dir_all(plugins_dir).unwrap();
    let tmp = plugins_dir.join(format!(".seed-{name}.bin"));
    fs::write(&tmp, bytes).unwrap();
    let mut m =
        install_plugin_from_file_with_repo(blobs, plugins_dir, name, &tmp, source_repo).unwrap();
    let _ = fs::remove_file(&tmp);
    m.version = version.to_string();
    fs::write(
        plugins_dir.join(name).join("manifest.json"),
        serde_json::to_vec_pretty(&m).unwrap(),
    )
    .unwrap();
    m
}

fn make_exec_script(exit_code: i32, tag: &str) -> Vec<u8> {
    if cfg!(windows) {
        format!("@echo off\r\necho {tag}\r\nexit /b {exit_code}\r\n").into_bytes()
    } else {
        format!("#!/bin/sh\necho \"{tag}\"\nexit {exit_code}\n").into_bytes()
    }
}

#[test]
fn verify_hook_wired_in_production_and_rolls_back_failing_plugin() {
    // 1. Production call site in src/actors.rs must wire verify_staged_plugin_binary (not None).
    let actors_src = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("actors.rs"),
    )
    .expect("read src/actors.rs");
    let call_idx = actors_src
        .find("auto_update_plugins_after_healthy_main(")
        .expect("find auto_update_plugins_after_healthy_main call site");
    let call_slice = &actors_src[call_idx..(call_idx + 450).min(actors_src.len())];
    assert!(
        call_slice.contains("verify_staged_plugin_binary"),
        "Production actors.rs call site must pass verify_staged_plugin_binary, got:\n{call_slice}"
    );
    assert!(
        !call_slice.contains("\n        None,\n"),
        "Production actors.rs call site must not pass None for verify_hook:\n{call_slice}"
    );

    // 2. Dynamic rollback proof: a working plugin passes verify_staged_plugin_binary,
    // while a crashing replacement binary fails verify_staged_plugin_binary and rolls back.
    let root = temp_dir("verify-hook");
    let blobs = Blobs::open_blocking(&root.join("blobs")).unwrap();
    let plugins_dir = root.join("plugins");

    let good_v1 = make_exec_script(0, "demo 1.0.0");
    let installed = install_test_plugin(&blobs, &plugins_dir, "demo", "1.0.0", &good_v1, None);

    let resolved_v1 = dialtone::plugin::resolve_plugin_binary(&plugins_dir, "demo").unwrap();
    verify_staged_plugin_binary(&installed, Some(&resolved_v1.binary_path))
        .expect("healthy plugin binary must pass verify_staged_plugin_binary");

    let bad_v2 = make_exec_script(1, "broken v2");
    let bad_sha = sha256_hex(&bad_v2);
    let payload = PluginUpdatePayload {
        target_version: "1.1.0",
        bytes: &bad_v2,
        expected_sha256: Some(&bad_sha),
        expected_blake3: None,
        expected_size: Some(bad_v2.len() as u64),
        source_repo: None,
    };
    let err = dialtone::plugin::update_installed_plugin_from_bytes(
        &blobs,
        &plugins_dir,
        &installed,
        &payload,
        Some(&verify_staged_plugin_binary),
    )
    .expect_err("crashing replacement binary must fail verify_staged_plugin_binary and roll back");
    assert!(
        err.to_lowercase().contains("verify")
            || err.to_lowercase().contains("self-test")
            || err.to_lowercase().contains("exit"),
        "unexpected error: {err}"
    );

    let after = verify_installed_plugin(&blobs, &plugins_dir, "demo").unwrap();
    assert_eq!(after.version, "1.0.0");
    assert_eq!(after.blob_digest, installed.blob_digest);

    blobs.close_blocking();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn independent_plugin_version_updates_above_core_version() {
    let root = temp_dir("independent-ver");
    let bin_dir = root.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let exe = bin_dir.join(if cfg!(windows) {
        "dialtone.exe"
    } else {
        "dialtone"
    });
    fs::write(&exe, b"core-0.6.16").unwrap();
    let paths = Paths::new(&root, &exe);
    let blobs = Blobs::open_blocking(&root.join("blobs")).unwrap();
    let plugins_dir = root.join("plugins");

    // Channel manifest allowing `assembler`
    let cid = "ch-independent01";
    let admin_key = iroh::SecretKey::generate();
    let ch_manifest =
        ChannelManifest::new_signed(cid, "metal", &["assembler".into()], &admin_key).unwrap();
    save_channel_manifest(&root, &ch_manifest).unwrap();

    // Installed plugin is ALREADY at v0.9.17 (higher than core v0.6.16!)
    let v0917 = make_exec_script(0, "assembler 0.9.17");
    let before = install_test_plugin(
        &blobs,
        &plugins_dir,
        "assembler",
        "0.9.17",
        &v0917,
        Some("timcash/assembler"),
    );

    // Local mock release server serving timcash/assembler v0.9.18 signed by rel_key
    let rel_key = iroh::SecretKey::generate();
    let v0918 = make_exec_script(0, "assembler 0.9.18");
    let asset_name = dialtone::plugin::plugin_asset_candidates("assembler").unwrap()[0].clone();
    let rel_manifest = Manifest {
        schema: MANIFEST_SCHEMA.to_string(),
        version: "0.9.18".to_string(),
        assets: vec![Asset {
            name: asset_name.clone(),
            sha256: sha256_hex(&v0918),
            blake3: iroh_blobs::Hash::new(&v0918).to_hex().to_string(),
            size: v0918.len() as u64,
        }],
    };
    let signed = sign_manifest(&rel_key, &rel_manifest);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let m_body = signed.manifest.clone();
    let s_body = signed.sig.clone();
    let a_body = v0918.clone();
    let a_name = asset_name.clone();
    thread::spawn(move || {
        for stream in listener.incoming().take(6).flatten() {
            let mut stream = stream;
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            let (status, body): (&str, &[u8]) = if path.ends_with("/dialtone-release.json") {
                ("200 OK", m_body.as_bytes())
            } else if path.ends_with("/dialtone-release.json.sig") {
                ("200 OK", s_body.as_bytes())
            } else if path.ends_with(&format!("/v0.9.18/{a_name}")) {
                ("200 OK", &a_body)
            } else {
                ("404 Not Found", b"not found")
            };
            let hdr = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(body);
        }
    });

    std::env::set_var("DIALTONE_PLUGIN_REPO_URL", format!("http://{addr}"));
    let client = dialtone::update::http_client().unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let report = rt.block_on(auto_update_plugins_with_key(
        &paths,
        &blobs,
        &plugins_dir,
        Some(cid),
        "0.6.16", // Core version is LOWER than installed plugin 0.9.17!
        |_m, _a| async move { Err("not in core release".to_string()) },
        Some(&client),
        Some(&verify_staged_plugin_binary),
        Some(&rel_key.public()),
    ));
    std::env::remove_var("DIALTONE_PLUGIN_REPO_URL");

    assert!(
        report.outcomes.iter().any(|o| matches!(
            o,
            PluginUpdateOutcome::Updated { name, from_version, to_version, .. }
                if name == "assembler" && from_version == "0.9.17" && to_version == "0.9.18"
        )),
        "expected assembler 0.9.17 -> 0.9.18 update despite core v0.6.16, got: {:?}",
        report.outcomes
    );

    let after = verify_installed_plugin(&blobs, &plugins_dir, "assembler").unwrap();
    assert_eq!(after.version, "0.9.18");
    assert_ne!(after.blob_digest, before.blob_digest);

    blobs.close_blocking();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn channel_allowlist_fails_closed_when_manifest_missing() {
    let root = temp_dir("no-manifest");
    let cid = "ch-nomani998877";
    std::env::remove_var("DIALTONE_ALLOW_LEGACY_NO_MANIFEST");

    let err = check_plugin_allowed(&root, Some(cid), "task", None, None)
        .expect_err("configured channel with no signed manifest must fail closed by default");
    assert!(
        err.to_lowercase().contains("no signed manifest"),
        "expected clear no-signed-manifest refusal, got: {err}"
    );

    // Once a signed manifest is installed, allowed plugins succeed and unlisted fail closed.
    let admin_key = iroh::SecretKey::generate();
    let manifest = ChannelManifest::new_signed(cid, "metal", &["task".into()], &admin_key).unwrap();
    save_channel_manifest(&root, &manifest).unwrap();
    assert!(matches!(
        check_plugin_allowed(&root, Some(cid), "task", None, None).unwrap(),
        PluginPolicyDecision::AllowedByManifest { seq: 1, .. }
    ));
    assert!(check_plugin_allowed(&root, Some(cid), "rogue", None, None).is_err());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn early_crash_pre_cutover_rejects_bad_binary_and_respects_robot_armed_guard() {
    let root = temp_dir("early-crash-armed");
    let bin_dir = root.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let exe = bin_dir.join(if cfg!(windows) {
        "dialtone.exe"
    } else {
        "dialtone"
    });
    let orig_bytes = make_exec_script(0, "dialtone 0.6.15");
    fs::write(&exe, &orig_bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let paths = Paths::new(&root, &exe);
    let key = iroh::SecretKey::generate();

    // 1. Crashing candidate binary fails pre-cutover --version self-test BEFORE swapping exe!
    let crash_bytes = make_exec_script(42, "crash before main");
    let crash_asset = Asset {
        name: "dialtone-linux-x86_64".to_string(),
        sha256: sha256_hex(&crash_bytes),
        blake3: iroh_blobs::Hash::new(&crash_bytes).to_hex().to_string(),
        size: crash_bytes.len() as u64,
    };
    let crash_manifest = Manifest {
        schema: MANIFEST_SCHEMA.to_string(),
        version: "0.6.16".to_string(),
        assets: vec![crash_asset.clone()],
    };
    let crash_signed = sign_manifest(&key, &crash_manifest);
    let err = install(
        &paths,
        &crash_signed,
        &crash_manifest,
        &crash_asset,
        &crash_bytes,
    )
    .expect_err("crashing candidate binary must be rejected pre-cutover");
    assert!(
        err.to_lowercase().contains("self-test") || err.to_lowercase().contains("exit"),
        "expected pre-cutover self-test refusal, got: {err}"
    );
    assert_eq!(
        fs::read(&exe).unwrap(),
        orig_bytes,
        "running binary must remain untouched after failed pre-cutover self-test"
    );

    // 2. Healthy candidate binary is blocked while robot.armed sentinel exists.
    let good_bytes = make_exec_script(0, "dialtone 0.6.16");
    let good_asset = Asset {
        name: "dialtone-linux-x86_64".to_string(),
        sha256: sha256_hex(&good_bytes),
        blake3: iroh_blobs::Hash::new(&good_bytes).to_hex().to_string(),
        size: good_bytes.len() as u64,
    };
    let good_manifest = Manifest {
        schema: MANIFEST_SCHEMA.to_string(),
        version: "0.6.16".to_string(),
        assets: vec![good_asset.clone()],
    };
    let good_signed = sign_manifest(&key, &good_manifest);

    let armed_file = root.join("robot.armed");
    fs::write(&armed_file, b"cell001:armed\n").unwrap();
    assert!(is_robot_armed(&root));
    let armed_err = install(
        &paths,
        &good_signed,
        &good_manifest,
        &good_asset,
        &good_bytes,
    )
    .expect_err("core update install must refuse cutover while robot is armed");
    assert!(
        armed_err.to_lowercase().contains("armed"),
        "expected armed refusal, got: {armed_err}"
    );
    assert_eq!(fs::read(&exe).unwrap(), orig_bytes);

    // Once disarmed, healthy binary passes pre-cutover self-test and installs cleanly.
    fs::remove_file(&armed_file).unwrap();
    assert!(!is_robot_armed(&root));
    install(
        &paths,
        &good_signed,
        &good_manifest,
        &good_asset,
        &good_bytes,
    )
    .expect("healthy binary should install once disarmed");
    assert_eq!(fs::read(&exe).unwrap(), good_bytes);

    // 3. Trial rollback guard triggers both on start count overflow AND wall-clock expiry.
    let trial = Trial {
        version: "0.6.16".to_string(),
        sha256: good_asset.sha256,
        starts: 4,
        had_neighbors: false,
        beat_interval_secs: 2,
        installed_unix: 1_700_000_000,
    };
    assert!(check_trial_should_rollback(&trial, 1_700_000_010).is_some());
    let expired_trial = Trial { starts: 1, ..trial };
    assert!(check_trial_should_rollback(&expired_trial, 1_700_001_000).is_some());
    assert!(check_trial_should_rollback(&expired_trial, 1_700_000_010).is_none());

    let _ = fs::remove_dir_all(&root);
}
