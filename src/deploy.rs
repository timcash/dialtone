use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::update::{LAUNCHD_LABEL, SUPERVISED_ENV};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonInstallReport {
    pub status: String,
    pub os: String,
    pub node: String,
    pub listen: String,
    pub program_path: String,
    pub service_unit_path: String,
    pub survives_restarts: bool,
    pub instructions: String,
}

/// A state directory other than the default one (`DIALTONE_STATE_DIR`: a second node on one
/// machine, or a trial). Such a node is never registered to start at login.
pub fn custom_state_dir() -> bool {
    std::env::var_os("DIALTONE_STATE_DIR").is_some()
}

/// Put this binary at `<state>/bin/dialtone`, unless it already runs from there. A binary that
/// is there already (perhaps running) is renamed aside first, which every OS allows, so a
/// running node keeps going until it is restarted.
pub fn place_binary(state_dir: &Path) -> Result<std::path::PathBuf, String> {
    let bin_dir = state_dir.join("bin");
    fs::create_dir_all(&bin_dir)
        .map_err(|e| format!("create bin dir {}: {e}", bin_dir.display()))?;
    let dest = bin_dir.join(format!("dialtone{}", std::env::consts::EXE_SUFFIX));
    let cur = std::env::current_exe().map_err(|e| format!("this binary's path: {e}"))?;
    let same = |a: &Path, b: &Path| match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if same(&cur, &dest) {
        return Ok(dest);
    }
    let staged = dest.with_extension("new");
    fs::copy(&cur, &staged).map_err(|e| format!("copy to {}: {e}", staged.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod {}: {e}", staged.display()))?;
    }
    if dest.exists() {
        let aside = dest.with_extension("bak");
        let _ = fs::remove_file(&aside);
        fs::rename(&dest, &aside).map_err(|e| format!("move {} aside: {e}", dest.display()))?;
    }
    fs::rename(&staged, &dest).map_err(|e| format!("install {}: {e}", dest.display()))?;
    Ok(dest)
}

/// Start the installed login service now (it restarts a node it already runs).
pub fn start_service() -> Result<(), String> {
    let ok = |cmd: &mut std::process::Command| cmd.output().is_ok_and(|o| o.status.success());
    match std::env::consts::OS {
        "macos" => {
            let uid = std::process::Command::new("id")
                .arg("-u")
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .map_err(|e| format!("id -u: {e}"))?;
            let plist = home_dir()
                .join("Library/LaunchAgents")
                .join(format!("{LAUNCHD_LABEL}.plist"));
            let domain = format!("gui/{uid}");
            // Unload first so a changed plist is read again.
            let _ = std::process::Command::new("launchctl")
                .args(["bootout", &format!("{domain}/{LAUNCHD_LABEL}")])
                .output();
            if ok(std::process::Command::new("launchctl").args([
                "bootstrap", // compat: launchctl's own subcommand
                &domain,
                &plist.to_string_lossy(),
            ])) {
                Ok(())
            } else {
                Err("launchctl could not load the login service".into())
            }
        }
        "windows" => {
            if ok(std::process::Command::new("schtasks").args(["/Run", "/TN", "DialtoneDaemon"])) {
                Ok(())
            } else {
                Err("schtasks /Run DialtoneDaemon failed".into())
            }
        }
        _ => {
            let _ = std::process::Command::new("systemctl")
                .args(["--user", "daemon-reload"])
                .output();
            if ok(std::process::Command::new("systemctl").args([
                "--user",
                "restart",
                "dialtone.service",
            ])) {
                Ok(())
            } else {
                Err("systemctl --user restart dialtone failed (no systemd user session?)".into())
            }
        }
    }
}

/// Start `bin up` in the background, detached from this terminal, logging to `log`. For nodes
/// that are not installed at login: nothing starts them again, so they keep themselves running.
pub fn start_detached(bin: &Path, node: &str, listen: &str, log: &Path) -> Result<u32, String> {
    let out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .map_err(|e| format!("open {}: {e}", log.display()))?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = std::process::Command::new(bin);
    cmd.args(["up", "--node", node, "--listen", listen])
        .env(SUPERVISED_ENV, "0")
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    cmd.spawn()
        .map(|c| c.id())
        .map_err(|e| format!("start {}: {e}", bin.display()))
}

fn home_dir() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// Returns true when a Linux `systemd --user` session is active and usable.
pub fn has_systemd_user_session() -> bool {
    if std::env::consts::OS != "linux" {
        return false;
    }
    std::process::Command::new("systemctl")
        .args(["--user", "show-environment"])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Gracefully stop any existing supervisor recorded in `<state_dir>/supervisor.pid`
/// (verifying via `ps` that it is a `dialtone` process before signalling).
#[cfg(unix)]
pub fn stop_existing_supervisor(state_dir: &Path) -> bool {
    let pid_path = state_dir.join("supervisor.pid");
    let Ok(raw) = fs::read_to_string(&pid_path) else {
        return false;
    };
    let Ok(pid) = raw.trim().parse::<i32>() else {
        let _ = fs::remove_file(&pid_path);
        return false;
    };
    if pid <= 1 || pid == std::process::id() as i32 {
        return false;
    }
    let cmd = std::process::Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    if !cmd.contains("dialtone") {
        let _ = fs::remove_file(&pid_path);
        return false;
    }
    // SAFETY: verified PID belongs to a dialtone process.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    for _ in 0..25 {
        // SAFETY: signal 0 only checks liveness.
        if unsafe { libc::kill(pid, 0) } != 0 {
            let _ = fs::remove_file(&pid_path);
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    true
}

#[cfg(not(unix))]
pub fn stop_existing_supervisor(_state_dir: &Path) -> bool {
    false
}

/// Install a container/tini-friendly single-instance boot/watchdog script (`<state_dir>/start-dialtone.sh`)
/// for Linux hosts without a `systemd --user` session, and register `@reboot` via `crontab` when available.
pub fn install_container_watchdog(
    state_dir: &Path,
    bin: &Path,
    node: &str,
    listen: &str,
    log_path: &Path,
) -> Result<(std::path::PathBuf, bool), String> {
    fs::create_dir_all(state_dir)
        .map_err(|e| format!("create state dir {}: {e}", state_dir.display()))?;
    let script_path = state_dir.join("start-dialtone.sh");
    let lock_path = state_dir.join("supervisor.lock");
    let proxy_line = if std::env::var("DIALTONE_PROXY_FROM_ENV").is_ok_and(|v| v == "1") {
        "export DIALTONE_PROXY_FROM_ENV=1\n"
    } else {
        ""
    };
    let script = format!(
        "#!/bin/sh\n# Dialtone single-instance container/tini watchdog (generated by dialtone daemon install)\nset -eu\n{proxy_line}BIN=\"{}\"\nLOG=\"{}\"\nLOCK=\"{}\"\nif command -v flock >/dev/null 2>&1; then\n  exec flock -n \"$LOCK\" env {SUPERVISED_ENV}=0 \"$BIN\" up --node \"{}\" --listen \"{}\" >> \"$LOG\" 2>&1\nelse\n  exec env {SUPERVISED_ENV}=0 \"$BIN\" up --node \"{}\" --listen \"{}\" >> \"$LOG\" 2>&1\nfi\n",
        bin.display(),
        log_path.display(),
        lock_path.display(),
        node,
        listen,
        node,
        listen
    );
    fs::write(&script_path, script)
        .map_err(|e| format!("write container watchdog {}: {e}", script_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod {}: {e}", script_path.display()))?;
    }

    // Best-effort @reboot crontab registration (works on non-systemd VMs with cron, skipped cleanly if absent).
    let mut cron_registered = false;
    if let Ok(existing) = std::process::Command::new("crontab").arg("-l").output() {
        let cur = if existing.status.success() {
            String::from_utf8_lossy(&existing.stdout).to_string()
        } else {
            String::new()
        };
        let marker = script_path.to_string_lossy().to_string();
        if cur.contains(&marker) {
            cron_registered = true;
        } else {
            let mut next = cur;
            if !next.is_empty() && !next.ends_with('\n') {
                next.push('\n');
            }
            next.push_str(&format!("@reboot \"{marker}\" >/dev/null 2>&1 &\n"));
            if let Ok(mut child) = std::process::Command::new("crontab")
                .arg("-")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                use std::io::Write;
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(next.as_bytes());
                }
                if child.wait().is_ok_and(|s| s.success()) {
                    cron_registered = true;
                }
            }
        }
    }

    Ok((script_path, cron_registered))
}

/// Install `dialtone` into `<state>/bin/` and register an OS login/boot daemon (macOS
/// LaunchAgent, Linux systemd user unit, or Windows HKCU Run + Scheduled Task) so the node
/// starts at login. Refused for a `DIALTONE_STATE_DIR` other than the default: a login service
/// is one per user.
pub fn install_persistent_os_daemon(
    node: &str,
    listen: &str,
    secret_key: Option<&str>,
) -> Result<DaemonInstallReport, String> {
    if custom_state_dir() {
        return Err(
            "DIALTONE_STATE_DIR is set: a node with its own state directory is not installed at login"
                .into(),
        );
    }
    let home = home_dir();
    let state_dir = crate::mesh::default_state_dir();
    let dest_bin = place_binary(&state_dir)?;

    let log_path = state_dir.join("daemon.log");
    let os_kind = std::env::consts::OS;

    if let Some(sec) = secret_key
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && !s.starts_with(crate::mesh::OPEN_INVITE_PREFIX)
                && !s.starts_with(crate::mesh::INVITE_PREFIX)
        })
    {
        let cfg_path = state_dir.join("config.json");
        let mut cfg = crate::mesh::load_mesh_config(&cfg_path);
        cfg.node_name = Some(node.to_string());
        cfg.listen_addr = Some(listen.to_string());
        let ch = cfg.channel.clone();
        cfg.apply_secret(&ch, sec);
        let _ = crate::mesh::save_mesh_config(&cfg_path, &cfg);
    }

    if os_kind == "macos" {
        let agents_dir = home.join("Library").join("LaunchAgents");
        fs::create_dir_all(&agents_dir)
            .map_err(|e| format!("create LaunchAgents dir {}: {e}", agents_dir.display()))?;
        let plist_path = agents_dir.join(format!("{LAUNCHD_LABEL}.plist"));
        let args_xml = format!(
            "    <string>{}</string>\n    <string>up</string>\n    <string>--node</string>\n    <string>{}</string>\n    <string>--listen</string>\n    <string>{}</string>",
            dest_bin.display(),
            node,
            listen
        );
        let plist = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key>\n  <string>{LAUNCHD_LABEL}</string>\n  <key>EnvironmentVariables</key>\n  <dict>\n    <key>{SUPERVISED_ENV}</key>\n    <string>1</string>\n  </dict>\n  <key>ProgramArguments</key>\n  <array>\n{args_xml}\n  </array>\n  <key>RunAtLoad</key>\n  <true/>\n  <key>KeepAlive</key>\n  <true/>\n  <key>StandardOutPath</key>\n  <string>{}</string>\n  <key>StandardErrorPath</key>\n  <string>{}</string>\n</dict>\n</plist>\n",
            log_path.display(),
            log_path.display()
        );
        fs::write(&plist_path, plist)
            .map_err(|e| format!("write LaunchAgent {}: {e}", plist_path.display()))?;
        if std::env::var_os("DIALTONE_STATE_DIR").is_none() {
            let _ = std::process::Command::new("launchctl")
                .args(["load", "-w", &plist_path.to_string_lossy()])
                .output();
        }
        Ok(DaemonInstallReport {
            status: "installed".to_string(),
            os: os_kind.to_string(),
            node: node.to_string(),
            listen: listen.to_string(),
            program_path: dest_bin.to_string_lossy().to_string(),
            service_unit_path: plist_path.to_string_lossy().to_string(),
            survives_restarts: true,
            instructions: format!(
                "macOS LaunchAgent installed at {} (KeepAlive=true, RunAtLoad=true)",
                plist_path.display()
            ),
        })
    } else if os_kind == "windows" {
        let cmd_path = state_dir.join("start-dialtone.cmd");
        let cmd_line = format!(
            "\"{}\" up --node {} --listen {}",
            dest_bin.display(),
            node,
            listen
        );
        let script = format!(
            "@echo off\r\nset {SUPERVISED_ENV}=1\r\n:loop\r\n{cmd_line} >> \"{}\" 2>&1\r\ntimeout /t 2 /nobreak >nul\r\ngoto loop\r\n",
            log_path.display()
        );
        fs::write(&cmd_path, script)
            .map_err(|e| format!("write startup script {}: {e}", cmd_path.display()))?;
        let headless_tr = format!(
            "conhost.exe --headless cmd.exe /c \"{}\"",
            cmd_path.display()
        );
        let _ = std::process::Command::new("reg")
            .args([
                "add",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "DialtoneDaemon",
                "/t",
                "REG_SZ",
                "/d",
                &headless_tr,
                "/f",
            ])
            .output();
        let _ = std::process::Command::new("schtasks")
            .args([
                "/Create",
                "/F",
                "/SC",
                "ONLOGON",
                "/TN",
                "DialtoneDaemon",
                "/TR",
                &headless_tr,
            ])
            .output();
        Ok(DaemonInstallReport {
            status: "installed".to_string(),
            os: os_kind.to_string(),
            node: node.to_string(),
            listen: listen.to_string(),
            program_path: dest_bin.to_string_lossy().to_string(),
            service_unit_path: cmd_path.to_string_lossy().to_string(),
            survives_restarts: true,
            instructions: format!(
                "Windows Startup Registry (HKCU\\...\\Run\\DialtoneDaemon) & Scheduled Task (headless auto-restart loop) registered via {}",
                cmd_path.display()
            ),
        })
    } else if has_systemd_user_session() {
        let systemd_dir = home.join(".config").join("systemd").join("user");
        fs::create_dir_all(&systemd_dir)
            .map_err(|e| format!("create systemd user dir {}: {e}", systemd_dir.display()))?;
        let unit_path = systemd_dir.join("dialtone.service");
        let exec_start = format!(
            "{} up --node {} --listen {}",
            dest_bin.display(),
            node,
            listen
        );
        let unit = format!(
            "[Unit]\nDescription=Dialtone Iroh Mesh Daemon ({node})\nAfter=network-online.target\n\n[Service]\nEnvironmentFile=-/etc/dialtone/daemon.env\nEnvironment={SUPERVISED_ENV}=1\nExecStart={exec_start}\nRestart=always\nRestartSec=2\n\n[Install]\nWantedBy=default.target\n"
        );
        fs::write(&unit_path, unit)
            .map_err(|e| format!("write systemd unit {}: {e}", unit_path.display()))?;
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .output();
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "enable", "dialtone.service"])
            .output();
        Ok(DaemonInstallReport {
            status: "installed".to_string(),
            os: os_kind.to_string(),
            node: node.to_string(),
            listen: listen.to_string(),
            program_path: dest_bin.to_string_lossy().to_string(),
            service_unit_path: unit_path.to_string_lossy().to_string(),
            survives_restarts: true,
            instructions: format!(
                "Linux systemd user service installed at {} (Restart=always)",
                unit_path.display()
            ),
        })
    } else {
        let (script_path, cron_ok) =
            install_container_watchdog(&state_dir, &dest_bin, node, listen, &log_path)?;
        let boot_note = if cron_ok {
            format!(
                "Container/non-systemd watchdog installed at {} (flock-guarded + @reboot crontab registered)",
                script_path.display()
            )
        } else {
            format!(
                "Container/non-systemd watchdog installed at {} (flock-guarded; invoke {} from container entrypoint on reboot)",
                script_path.display(),
                script_path.display()
            )
        };
        Ok(DaemonInstallReport {
            status: "installed_watchdog".to_string(),
            os: os_kind.to_string(),
            node: node.to_string(),
            listen: listen.to_string(),
            program_path: dest_bin.to_string_lossy().to_string(),
            service_unit_path: script_path.to_string_lossy().to_string(),
            survives_restarts: cron_ok,
            instructions: boot_note,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_watchdog_generates_executable_flock_script() {
        let dir = std::env::temp_dir().join(format!("dialtone-watchdog-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin").join("dialtone");
        let log = dir.join("dialtone.log");
        let (script_path, _cron_ok) =
            install_container_watchdog(&dir, &bin, "codex-vm", "127.0.0.1:8788", &log)
                .expect("watchdog script should be written");
        assert!(script_path.exists());
        let contents = fs::read_to_string(&script_path).unwrap();
        assert!(contents.contains("flock -n"), "{contents}");
        assert!(contents.contains("codex-vm"), "{contents}");
        assert!(contents.contains("127.0.0.1:8788"), "{contents}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&script_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "watchdog script must be executable");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
