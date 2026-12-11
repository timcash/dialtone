//! The signed release manifest: each published binary's SHA-256, BLAKE3 hash and size,
//! signed with the release key. A node verifies a binary against it whether the binary came
//! from GitHub or from a peer (`src/update.rs` holds the public key).
//!
//! `release plugins` also stages the Go plugin binaries the auto-updater installs from that
//! manifest. Their names are the Go `GOOS-GOARCH` form `plugin_asset_candidates` accepts.

use crate::util::{cargo, hex, output, quietly, run, say, R};
use base64::Engine;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const MANIFEST: &str = "dialtone-release.json";

/// Where `release build` stages the binaries and their `.sha256` files.
pub const ASSETS: &str = "target/release-assets";

/// `./dialtone.sh release build [TARGET] | plugins | manifest [DIR] | pubkey`.
pub fn release(args: &[String]) -> R<()> {
    match args.first().map(String::as_str) {
        Some("build") => build(args.get(1).map(String::as_str)),
        Some("plugins") => plugins(),
        Some("manifest") => manifest(args.get(1).map(String::as_str).unwrap_or(ASSETS)),
        Some("pubkey") => pubkey(),
        _ => Err(
            "usage: ./dialtone.sh release build [TARGET] | plugins | manifest [DIR] | pubkey"
                .into(),
        ),
    }
}

/// The published name of the binary for a target: the names nodes look for (`asset_name` in
/// src/update.rs).
fn asset_for(target: &str) -> Option<&'static str> {
    let os = if target.contains("windows") {
        "windows"
    } else if target.contains("apple-darwin") {
        "macos"
    } else if target.contains("linux") {
        "linux"
    } else {
        return None;
    };
    match (os, target.split('-').next()?) {
        ("windows", "x86_64") => Some("dialtone-windows-x86_64.exe"),
        ("macos", "aarch64") => Some("dialtone-macos-arm64"),
        ("linux", "x86_64") => Some("dialtone-linux-x86_64"),
        ("linux", "aarch64") => Some("dialtone-linux-arm64"),
        _ => None,
    }
}

/// This machine's target triple, from `rustc -vV`.
fn host_target() -> R<String> {
    output(Command::new("rustc").arg("-vV"))?
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .map(|h| h.trim().to_string())
        .ok_or_else(|| "rustc -vV printed no host".into())
}

/// `release build [TARGET]`: the size-optimized `dist` build for TARGET (default: this machine),
/// staged as `target/release-assets/<asset>` with its `.sha256` (`sha256sum` format).
fn build(target: Option<&str>) -> R<()> {
    let target = match target {
        Some(t) => t.to_string(),
        None => host_target()?,
    };
    let asset =
        asset_for(&target).ok_or_else(|| format!("no release binary is published for {target}"))?;
    // C code (ring, blake3) builds for musl with musl-gcc.
    if target.ends_with("-musl") && !quietly(Command::new("musl-gcc").arg("--version")) {
        if std::env::var_os("CI").is_none() {
            return Err("building for musl needs musl-gcc: install musl-tools".into());
        }
        say("Install musl-tools");
        run(Command::new("sudo").args(["apt-get", "update", "-qq"]))?;
        run(Command::new("sudo").args(["apt-get", "install", "-y", "-qq", "musl-tools"]))?;
    }
    say(&format!("Release build for {target} (dist profile)"));
    let mut cmd = cargo();
    cmd.args([
        "build",
        "-p",
        "dialtone",
        "--profile",
        "dist",
        "--target",
        &target,
    ]);
    if target == "aarch64-unknown-linux-musl" {
        if std::env::var_os("CC_aarch64_unknown_linux_musl").is_none() {
            cmd.env("CC_aarch64_unknown_linux_musl", "musl-gcc");
        }
        if std::env::var_os("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER").is_none() {
            cmd.env("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER", "musl-gcc");
        }
    }
    run(&mut cmd)?;
    let exe = if target.contains("windows") {
        ".exe"
    } else {
        ""
    };
    let built = format!("target/{target}/dist/dialtone{exe}");
    std::fs::create_dir_all(ASSETS).map_err(|e| format!("{ASSETS}: {e}"))?;
    let staged = Path::new(ASSETS).join(asset);
    std::fs::copy(&built, &staged).map_err(|e| format!("copy {built}: {e}"))?;
    write_asset_sha256(asset)?;
    Ok(())
}

/// Go release platforms whose asset suffix `plugin_asset_candidates` (src/plugin.rs) accepts.
/// Linux arm64 uses the same suffix in both naming styles; the other three use the Go form
/// (`linux-amd64`, `darwin-arm64`, `windows-amd64.exe`), which is the second candidate.
struct PluginPlatform {
    goos: &'static str,
    goarch: &'static str,
    suffix: &'static str,
}

const PLUGIN_PLATFORMS: &[PluginPlatform] = &[
    PluginPlatform {
        goos: "linux",
        goarch: "amd64",
        suffix: "linux-amd64",
    },
    PluginPlatform {
        goos: "linux",
        goarch: "arm64",
        suffix: "linux-arm64",
    },
    PluginPlatform {
        goos: "darwin",
        goarch: "arm64",
        suffix: "darwin-arm64",
    },
    PluginPlatform {
        goos: "windows",
        goarch: "amd64",
        suffix: "windows-amd64.exe",
    },
];

/// One installed plugin the release builds. `shell` is a builtin regenerated from the main
/// binary, so it is not here. `robot` and `video-view` are not installed on the fleet nodes
/// this release is for.
struct PluginSource {
    name: &'static str,
    /// `owner/repo`. None is this checkout (`logs`).
    repo: Option<&'static str>,
    /// Commit to build. None tracks the dialtone checkout.
    rev: Option<&'static str>,
    /// Go module directory relative to the checkout root.
    module_rel: &'static str,
    package: &'static str,
    /// Public plugins fail the release when they cannot be built. Private ones are skipped
    /// when the clone is refused, so a release still ships the plugins CI can read.
    required: bool,
}

const PLUGINS: &[PluginSource] = &[
    PluginSource {
        name: "logs",
        repo: None,
        rev: None,
        module_rel: "cli",
        package: "./cmd/dialtone-logs",
        required: true,
    },
    PluginSource {
        name: "agent",
        repo: Some("timcash/dialtone-agent"),
        // main, with the merged logging work. Not release/v0.3.1 (18905b5).
        rev: Some("64b6c5ee7be2ee9ed951dbcaf93b6ba7d98298a9"),
        module_rel: "",
        package: ".",
        required: true,
    },
    PluginSource {
        name: "autoscreen",
        repo: Some("timcash/dialtone-autoscreen"),
        rev: Some("132004abd51b6fa4c42decf191ec504ab3ffa651"),
        module_rel: "",
        package: ".",
        required: true,
    },
    PluginSource {
        name: "loop",
        repo: Some("timcash/dialtone-loop"),
        rev: Some("22e9cf5710e8a79774b39435eda9699293f9a3ef"),
        module_rel: "",
        package: ".",
        required: true,
    },
    PluginSource {
        name: "template",
        repo: Some("timcash/dialtone-template"),
        rev: Some("14fbb5315c66516c6fbd3c13952de252e3ad55e1"),
        module_rel: "",
        package: ".",
        required: true,
    },
    PluginSource {
        name: "reconstruction",
        repo: Some("timcash/dialtone-reconstruction"),
        rev: Some("fe11695"),
        module_rel: "",
        package: ".",
        required: false,
    },
    PluginSource {
        name: "video",
        repo: Some("timcash/dialtone-video"),
        rev: Some("721786e"),
        module_rel: "",
        package: ".",
        required: false,
    },
];

/// `release plugins`: static Go plugin binaries for every release platform, staged next to
/// the main binaries so `release manifest` signs them.
///
/// The updater records the signed manifest version (Cargo.toml), not the plugin's own
/// version constant. A node applies the binary only when that version is strictly newer
/// than the version stored in the installed plugin manifest.
fn plugins() -> R<()> {
    let go = go_bin()?;
    std::fs::create_dir_all(ASSETS).map_err(|e| format!("{ASSETS}: {e}"))?;
    let token = std::env::var("DIALTONE_PLUGIN_REPOS_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut built = Vec::new();
    let mut skipped = Vec::new();
    for plugin in PLUGINS {
        let Some(module) = plugin_module(plugin, token.as_deref())? else {
            skipped.push(plugin.name);
            continue;
        };
        for plat in PLUGIN_PLATFORMS {
            let asset = format!("dialtone-{}-{}", plugin.name, plat.suffix);
            say(&format!("Plugin {asset}"));
            // Absolute: `go build -o` is resolved from the module directory, not the repo root.
            let out = std::env::current_dir()
                .map_err(|e| e.to_string())?
                .join(ASSETS)
                .join(&asset);
            let mut cmd = Command::new(&go);
            cmd.current_dir(&module)
                .env("CGO_ENABLED", "0")
                .env("GOOS", plat.goos)
                .env("GOARCH", plat.goarch)
                .env("GOTOOLCHAIN", "local")
                .args(["build", "-trimpath", "-ldflags", "-s -w", "-o"])
                .arg(&out)
                .arg(plugin.package);
            run(&mut cmd)?;
            write_asset_sha256(&asset)?;
            built.push(asset);
        }
    }
    if built.is_empty() {
        return Err("no plugin binaries built".into());
    }
    say(&format!(
        "Staged {} plugin binaries in {ASSETS}; release manifest signs every dialtone-* file there",
        built.len()
    ));
    if !skipped.is_empty() {
        say(&format!("Not included: {}", skipped.join(", ")));
    }
    Ok(())
}

fn go_bin() -> R<PathBuf> {
    let go = std::env::var("GO").unwrap_or_else(|_| "go".into());
    let text = output(Command::new(&go).arg("version"))?;
    let (major, minor) = parse_go_version(&text).ok_or_else(|| {
        format!("cannot parse `{text}` from `go version`; plugin modules need Go 1.24 or newer")
    })?;
    if major < 1 || (major == 1 && minor < 24) {
        return Err(format!(
            "plugin modules need Go 1.24 or newer; `go version` reported {text}"
        ));
    }
    Ok(PathBuf::from(go))
}

fn parse_go_version(text: &str) -> Option<(u64, u64)> {
    for word in text.split_whitespace() {
        let Some(rest) = word.strip_prefix("go") else {
            continue;
        };
        if !rest.starts_with(|c: char| c.is_ascii_digit()) {
            continue;
        }
        let mut parts = rest.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts
            .next()?
            .split(['-', '+'])
            .next()?
            .parse::<u64>()
            .ok()?;
        return Some((major, minor));
    }
    None
}

fn plugin_module(plugin: &PluginSource, token: Option<&str>) -> R<Option<PathBuf>> {
    let Some(repo) = plugin.repo else {
        let dir = PathBuf::from(plugin.module_rel);
        if !dir.join("go.mod").is_file() {
            return Err(format!("{}: no go.mod in {}", plugin.name, dir.display()));
        }
        return Ok(Some(dir));
    };
    let rev = plugin
        .rev
        .ok_or_else(|| format!("{}: no commit pin", plugin.name))?;
    let dest = PathBuf::from("target/plugin-src").join(plugin.name);
    // Anonymous first, so a token scoped to the private repos cannot break the public ones.
    // Retry with DIALTONE_PLUGIN_REPOS_TOKEN only when GitHub refuses the anonymous clone.
    let fetched = match checkout_repo(repo, rev, &dest, None) {
        Ok(()) => Ok(()),
        Err(e) if source_unreachable(&e) && token.is_some() => {
            checkout_repo(repo, rev, &dest, token)
        }
        Err(e) => Err(e),
    };
    if let Err(e) = fetched {
        if !plugin.required && source_unreachable(&e) {
            say(&format!(
                "skip '{}': {repo} @ {rev} is not readable ({e}). Set DIALTONE_PLUGIN_REPOS_TOKEN to a token that can read {repo} to include it",
                plugin.name
            ));
            return Ok(None);
        }
        return Err(format!("{}: {e}", plugin.name));
    }
    let module = if plugin.module_rel.is_empty() {
        dest.clone()
    } else {
        dest.join(plugin.module_rel)
    };
    if !module.join("go.mod").is_file() {
        return Err(format!(
            "{}: {repo} @ {rev} has no go.mod in {}",
            plugin.name,
            module.display()
        ));
    }
    let head = git(&["-C", &dest.to_string_lossy(), "rev-parse", "HEAD"], token)?;
    let head = head.trim();
    if plugin.name == "agent" && head.starts_with("18905b5") {
        return Err("refusing to build dialtone-agent at release/v0.3.1 (18905b5)".into());
    }
    say(&format!(
        "plugin {} from {repo} @ {}",
        plugin.name,
        &head[..head.len().min(12)]
    ));
    Ok(Some(module))
}

fn checkout_repo(repo: &str, rev: &str, dest: &Path, token: Option<&str>) -> R<()> {
    if dest.exists() {
        std::fs::remove_dir_all(dest).map_err(|e| format!("remove {}: {e}", dest.display()))?;
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let url = format!("https://github.com/{repo}.git");
    let dest_s = dest.to_string_lossy().into_owned();
    git(&["clone", "--quiet", &url, &dest_s], token)?;
    git(
        &["-C", &dest_s, "checkout", "--detach", "--quiet", rev],
        token,
    )?;
    let head = git(&["-C", &dest_s, "rev-parse", "HEAD"], token)?;
    let head = head.trim();
    if !head.starts_with(rev) {
        return Err(format!("{repo}: checked out {head}, not {rev}"));
    }
    Ok(())
}

/// GitHub answers an unreadable private repository with "not found", including when the
/// token is missing or does not have access.
fn source_unreachable(err: &str) -> bool {
    let l = err.to_ascii_lowercase();
    [
        "not found",
        "authentication failed",
        "could not read username",
        "invalid username or token",
        "access rights",
    ]
    .iter()
    .any(|s| l.contains(s))
}

fn git(args: &[&str], token: Option<&str>) -> R<String> {
    let cfg = isolated_gitconfig()?;
    let mut cmd = Command::new("git");
    cmd.args(args);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    cmd.env("GIT_CONFIG_GLOBAL", &cfg);
    cmd.env("GIT_CONFIG_SYSTEM", &cfg);
    let mut redactions = Vec::new();
    if let Some(token) = token.map(str::trim).filter(|t| !t.is_empty()) {
        let basic =
            base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"));
        redactions.push(token.to_string());
        redactions.push(basic.clone());
        cmd.env("GIT_CONFIG_COUNT", "1");
        cmd.env("GIT_CONFIG_KEY_0", "http.extraheader");
        cmd.env(
            "GIT_CONFIG_VALUE_0",
            format!("AUTHORIZATION: basic {basic}"),
        );
    }
    let out = cmd
        .output()
        .map_err(|e| format!("git {}: {e}", args.first().copied().unwrap_or("command")))?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.stderr.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&String::from_utf8_lossy(&out.stderr));
    }
    let text = redact(&text, &redactions);
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.first().copied().unwrap_or("command"),
            text.trim()
        ));
    }
    Ok(text)
}

fn isolated_gitconfig() -> R<PathBuf> {
    let dir = Path::new("target/plugin-src");
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join("empty-gitconfig");
    if !path.is_file() {
        std::fs::write(&path, b"").map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(path)
}

fn redact(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if secret.len() >= 8 {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    out
}

fn write_asset_sha256(asset: &str) -> R<()> {
    let staged = Path::new(ASSETS).join(asset);
    let bytes = std::fs::read(&staged).map_err(|e| format!("{asset}: {e}"))?;
    let sha256 = hex(&<sha2::Sha256 as sha2::Digest>::digest(&bytes));
    std::fs::write(
        Path::new(ASSETS).join(format!("{asset}.sha256")),
        format!("{sha256}  {asset}\n"),
    )
    .map_err(|e| e.to_string())?;
    println!(
        "    {}  {sha256}  ({} bytes)",
        staged.display(),
        bytes.len()
    );
    Ok(())
}

/// The release key from DIALTONE_RELEASE_KEY: 32 bytes as 64 hex characters.
fn key() -> R<SigningKey> {
    let raw = std::env::var("DIALTONE_RELEASE_KEY")
        .map_err(|_| "DIALTONE_RELEASE_KEY is not set (64 hex characters)")?;
    let raw = raw.trim();
    let bytes: Vec<u8> = (0..raw.len())
        .step_by(2)
        .map(|i| {
            raw.get(i..i + 2)
                .and_then(|b| u8::from_str_radix(b, 16).ok())
        })
        .collect::<Option<_>>()
        .ok_or("DIALTONE_RELEASE_KEY is not hex")?;
    let seed: [u8; 32] = bytes
        .try_into()
        .map_err(|_| "DIALTONE_RELEASE_KEY is not 32 bytes")?;
    Ok(SigningKey::from_bytes(&seed))
}

/// `release pubkey`: the public key nodes verify releases with.
fn pubkey() -> R<()> {
    println!("{}", hex(key()?.verifying_key().as_bytes()));
    Ok(())
}

/// `dialtone-*` files in `dir` that `release manifest` signs. Checksums and the manifest
/// itself are not binaries.
fn release_binary_names(dir: &Path) -> R<Vec<String>> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| {
            n.starts_with("dialtone-") && !n.ends_with(".sha256") && !n.starts_with(MANIFEST)
        })
        .collect();
    names.sort();
    Ok(names)
}

/// `release manifest [DIR]`: write `dialtone-release.json` and its `.sig` into DIR (default
/// target/release-assets), covering every `dialtone-*` binary there, as the version in
/// Cargo.toml. On a tag in CI the tag must be that version.
fn manifest(dir: &str) -> R<()> {
    let version = package_version()?;
    let version = version.as_str();
    if let Ok(tag) = std::env::var("GITHUB_REF_NAME") {
        if std::env::var("GITHUB_REF_TYPE").as_deref() == Ok("tag")
            && tag.trim_start_matches('v') != version
        {
            return Err(format!(
                "tag {tag} is not the version in Cargo.toml ({version})"
            ));
        }
    }
    let key = key()?;
    // Nodes verify with the public key in src/update.rs: a release signed with another key
    // would be refused by every node.
    let public = hex(key.verifying_key().as_bytes());
    let embedded = std::fs::read_to_string("src/update.rs").map_err(|e| e.to_string())?;
    if !embedded.contains(&format!("RELEASE_PUBLIC_KEY: &str = \"{public}\"")) {
        return Err(format!(
            "DIALTONE_RELEASE_KEY (public key {public}) is not the key in src/update.rs"
        ));
    }
    let dir = Path::new(dir);
    let names = release_binary_names(dir)?;
    let mut assets = Vec::new();
    for name in &names {
        let bytes = std::fs::read(dir.join(name)).map_err(|e| format!("{name}: {e}"))?;
        let sha256 = hex(&<sha2::Sha256 as sha2::Digest>::digest(&bytes));
        assets.push(json!({
            "name": name,
            "sha256": sha256,
            "blake3": blake3::hash(&bytes).to_hex().to_string(),
            "size": bytes.len(),
        }));
        println!("    {name} {} ({} bytes)", &sha256[..16], bytes.len());
    }
    if assets.is_empty() {
        return Err(format!("no dialtone-* binaries in {}", dir.display()));
    }
    let body = serde_json::to_vec_pretty(&json!({
        "schema": "dialtone.release.v1",
        "version": version,
        "assets": assets,
    }))
    .map_err(|e| e.to_string())?;
    let sig = key.sign(&body);
    std::fs::write(dir.join(MANIFEST), &body).map_err(|e| e.to_string())?;
    std::fs::write(dir.join(format!("{MANIFEST}.sig")), hex(&sig.to_bytes()))
        .map_err(|e| e.to_string())?;
    say(&format!(
        "Signed {MANIFEST} for v{version} ({} binaries) with key {}",
        names.len(),
        &hex(key.verifying_key().as_bytes())[..16]
    ));
    Ok(())
}

/// The root package's version, from `cargo metadata`.
fn package_version() -> R<String> {
    let meta =
        output(crate::util::cargo().args(["metadata", "--no-deps", "--format-version", "1"]))?;
    let meta: serde_json::Value = serde_json::from_str(&meta).map_err(|e| e.to_string())?;
    meta["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["name"] == "dialtone")
        .and_then(|p| p["version"].as_str())
        .map(str::to_string)
        .ok_or_else(|| "no dialtone package in cargo metadata".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_version_parser_reads_the_go_version_word() {
        assert_eq!(
            parse_go_version("go version go1.24.5 linux/amd64"),
            Some((1, 24))
        );
        assert_eq!(
            parse_go_version("go version go1.27.5 linux/amd64"),
            Some((1, 27))
        );
        assert_eq!(
            parse_go_version("go version go1.22.2 linux/amd64"),
            Some((1, 22))
        );
        assert_eq!(parse_go_version("nope"), None);
    }

    #[test]
    fn plugin_release_names_match_the_updater_go_candidates() {
        let names: Vec<String> = PLUGIN_PLATFORMS
            .iter()
            .map(|p| format!("dialtone-logs-{}", p.suffix))
            .collect();
        assert_eq!(
            names,
            vec![
                "dialtone-logs-linux-amd64".to_string(),
                "dialtone-logs-linux-arm64".to_string(),
                "dialtone-logs-darwin-arm64".to_string(),
                "dialtone-logs-windows-amd64.exe".to_string(),
            ]
        );
    }

    #[test]
    fn agent_pin_is_the_merged_logging_commit() {
        let agent = PLUGINS.iter().find(|p| p.name == "agent").unwrap();
        let rev = agent.rev.unwrap();
        assert!(rev.starts_with("64b6c5e"), "{rev}");
        assert!(!rev.starts_with("18905b5"), "{rev}");
    }

    #[test]
    fn other_plugin_pins_match_the_fleet_sources() {
        let want = [
            ("loop", "22e9cf5", true),
            ("template", "14fbb53", true),
            ("autoscreen", "132004a", true),
            ("reconstruction", "fe11695", false),
            ("video", "721786e", false),
        ];
        for (name, prefix, required) in want {
            let plugin = PLUGINS.iter().find(|p| p.name == name).unwrap();
            assert!(
                plugin.rev.unwrap().starts_with(prefix),
                "{name} {}",
                plugin.rev.unwrap()
            );
            assert_eq!(plugin.required, required, "{name}");
        }
        assert!(PLUGINS.iter().any(|p| p.name == "logs" && p.repo.is_none()));
        assert!(PLUGINS
            .iter()
            .all(|p| p.name != "robot" && p.name != "video-view"));
    }

    /// When `release plugins` has staged this checkout, the manifest collector must see
    /// every reachable plugin on every release platform.
    #[test]
    fn staged_plugin_assets_are_manifest_binaries() {
        let Ok(names) = release_binary_names(Path::new(ASSETS)) else {
            return;
        };
        let mut expected = Vec::new();
        for plugin in PLUGINS.iter().filter(|p| p.required) {
            for plat in PLUGIN_PLATFORMS {
                expected.push(format!("dialtone-{}-{}", plugin.name, plat.suffix));
            }
        }
        if names.len() < expected.len() {
            return;
        }
        for name in &expected {
            assert!(
                names.iter().any(|n| n == name),
                "manifest would not include {name}; have {names:?}"
            );
        }
    }

    #[test]
    fn manifest_lists_plugin_binaries_and_skips_checksums() {
        let dir = std::env::temp_dir().join(format!("dialtone-rel-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "dialtone-linux-x86_64",
            "dialtone-logs-linux-amd64",
            "dialtone-agent-windows-amd64.exe",
            "dialtone-logs-linux-amd64.sha256",
            "dialtone-release.json",
            "dialtone-release.json.sig",
            "notes.txt",
        ] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        std::fs::create_dir_all(dir.join("dialtone-not-a-binary")).unwrap();
        let names = release_binary_names(&dir).unwrap();
        assert_eq!(
            names,
            vec![
                "dialtone-agent-windows-amd64.exe".to_string(),
                "dialtone-linux-x86_64".to_string(),
                "dialtone-logs-linux-amd64".to_string(),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn redaction_removes_token_text() {
        let secret = "github_pat_example_value".to_string();
        let text =
            format!("failed https://x-access-token:{secret}@github.com/timcash/dialtone-video");
        let cleaned = redact(&text, &[secret]);
        assert!(!cleaned.contains("github_pat_example_value"));
        assert!(cleaned.contains("[REDACTED]"));
    }

    #[test]
    fn private_repo_refusal_is_unreachable() {
        assert!(source_unreachable(
            "git clone failed: remote: Repository not found."
        ));
        assert!(source_unreachable(
            "Authentication failed for https://github.com/x"
        ));
        assert!(!source_unreachable("go build failed: undefined: Foo"));
    }
}
