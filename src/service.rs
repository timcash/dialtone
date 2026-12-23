use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Service {
    pub name: String,
    pub kind: String,
    pub protocol: String,
    pub url: String,
    pub listen: String,
    pub status: String,
    pub advertised_by: String,
    pub role: String,
    #[serde(default)]
    pub mesh: String,
    #[serde(default)]
    pub subjects: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledProgram {
    pub name: String,
    pub path: String,
    pub digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessSpec {
    pub name: String,
    pub path: String,
    pub digest: String,
    pub desired_state: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub startup_grace_secs: Option<u64>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub restart_count: u32,
    #[serde(default)]
    pub service_unit: Option<String>,
    /// Ticket for this process's program when it is offered for mesh deploy (set in beats).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy_ticket: Option<String>,
    /// NodeId of the peer this process was deployed from. Such a copy is never offered to
    /// the mesh again, and it is removed when that peer stops offering the program.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployed_from: Option<String>,
}

// ---------------------------------------------------------------------------
// Cross-platform local plugin/process service supervisor (`dialtone service`)
// ---------------------------------------------------------------------------

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedServiceState {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    pub binary: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub log_path: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub started_at_unix: u64,
    #[serde(default)]
    pub restart_count: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedServiceStatus {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    pub alive: bool,
    #[serde(default)]
    pub pid: Option<u32>,
    pub binary: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub log_path: String,
    pub started_at_unix: u64,
    pub uptime_secs: u64,
    pub restart_count: u32,
}

pub fn sanitize_service_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("service name cannot be empty".to_string());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "invalid service name {trimmed:?}: use only letters, digits, '-', or '_'"
        ));
    }
    Ok(trimmed.to_string())
}

pub fn services_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("services")
}

pub fn service_state_path(state_dir: &Path, name: &str) -> PathBuf {
    services_dir(state_dir).join(format!("{name}.json"))
}

pub fn service_log_path(state_dir: &Path, name: &str) -> PathBuf {
    services_dir(state_dir).join(format!("{name}.log"))
}

pub fn load_managed_service(state_dir: &Path, name: &str) -> Result<ManagedServiceState, String> {
    let clean = sanitize_service_name(name)?;
    let path = service_state_path(state_dir, &clean);
    let raw = fs::read_to_string(&path)
        .map_err(|e| format!("service '{clean}' not found ({}): {e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("decode service '{clean}': {e}"))
}

fn save_managed_service(state_dir: &Path, st: &ManagedServiceState) -> Result<(), String> {
    let dir = services_dir(state_dir);
    fs::create_dir_all(&dir).map_err(|e| format!("create services dir {}: {e}", dir.display()))?;
    let path = service_state_path(state_dir, &st.name);
    let raw = serde_json::to_string_pretty(st)
        .map_err(|e| format!("encode service '{}': {e}", st.name))?;
    fs::write(&path, raw).map_err(|e| format!("write service '{}': {e}", path.display()))
}

pub fn is_service_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // Reap if it happens to be an exited direct child of this process.
        unsafe {
            let mut status: libc::c_int = 0;
            let _ = libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG);
        }
        // SAFETY: libc::kill with signal 0 only checks whether the process exists.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EPERM) {
                return false;
            }
        }
        #[cfg(target_os = "linux")]
        {
            if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
                if let Some(after_comm) = stat.rfind(')') {
                    if let Some(state_ch) = stat[after_comm + 1..].trim_start().chars().next() {
                        if state_ch == 'Z' || state_ch == 'X' {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: Win32 OpenProcess + GetExitCodeProcess handle lifecycle check.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return false;
            }
            let mut exit_code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut exit_code);
            let _ = CloseHandle(handle);
            ok != 0 && exit_code == STILL_ACTIVE as u32
        }
    }
}

pub fn stop_service_pid(pid: u32) -> Result<(), String> {
    if pid == 0 || !is_service_pid_alive(pid) {
        return Ok(());
    }
    #[cfg(unix)]
    {
        // Terminate the detached process group first, then the PID directly.
        unsafe {
            let _ = libc::kill(-(pid as libc::pid_t), libc::SIGTERM);
            let _ = libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
        for _ in 0..25 {
            if !is_service_pid_alive(pid) {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(80));
        }
        unsafe {
            let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            let _ = libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
        for _ in 0..10 {
            if !is_service_pid_alive(pid) {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        for _ in 0..20 {
            if !is_service_pid_alive(pid) {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(80));
        }
        Ok(())
    }
}

fn spawn_detached(
    binary: &str,
    args: &[String],
    cwd: Option<&str>,
    log_path: &Path,
) -> Result<u32, String> {
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create log dir {}: {e}", parent.display()))?;
    }
    let stdout_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map_err(|e| format!("open service log {}: {e}", log_path.display()))?;
    let stderr_file = stdout_file
        .try_clone()
        .map_err(|e| format!("clone log file handle: {e}"))?;

    let mut cmd = Command::new(binary);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    if let Some(dir) = cwd.filter(|s| !s.trim().is_empty()) {
        cmd.current_dir(dir);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS | CREATE_NO_WINDOW
        cmd.creation_flags(0x0000_0200 | 0x0000_0008 | 0x0800_0000);
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("spawn detached service binary {binary:?}: {e}"))?;
    Ok(child.id())
}

fn state_to_status(st: &ManagedServiceState) -> ManagedServiceStatus {
    let alive = st.pid.map(is_service_pid_alive).unwrap_or(false);
    let now = crate::now_unix();
    let uptime_secs = if alive && st.started_at_unix > 0 && now >= st.started_at_unix {
        now - st.started_at_unix
    } else {
        0
    };
    ManagedServiceStatus {
        name: st.name.clone(),
        plugin: st.plugin.clone(),
        alive,
        pid: if alive { st.pid } else { None },
        binary: st.binary.clone(),
        args: st.args.clone(),
        log_path: st.log_path.clone(),
        started_at_unix: st.started_at_unix,
        uptime_secs,
        restart_count: st.restart_count,
    }
}

pub fn start_managed_service(
    state_dir: &Path,
    name: &str,
    plugin: Option<String>,
    binary: String,
    args: Vec<String>,
    cwd: Option<String>,
    force_restart: bool,
) -> Result<ManagedServiceStatus, String> {
    let clean = sanitize_service_name(name)?;
    let existing = load_managed_service(state_dir, &clean).ok();
    if let Some(ref prev) = existing {
        if let Some(pid) = prev.pid {
            if is_service_pid_alive(pid) {
                if !force_restart {
                    return Ok(state_to_status(prev));
                }
                stop_service_pid(pid)?;
            }
        }
    }
    let log_path = service_log_path(state_dir, &clean);
    let pid = spawn_detached(&binary, &args, cwd.as_deref(), &log_path)?;
    let restart_count = existing
        .map(|prev| {
            if force_restart {
                prev.restart_count.saturating_add(1)
            } else {
                prev.restart_count
            }
        })
        .unwrap_or(0);
    let st = ManagedServiceState {
        name: clean,
        plugin,
        binary,
        args,
        cwd,
        log_path: log_path.to_string_lossy().to_string(),
        pid: Some(pid),
        started_at_unix: crate::now_unix(),
        restart_count,
    };
    save_managed_service(state_dir, &st)?;
    Ok(state_to_status(&st))
}

pub fn stop_managed_service(state_dir: &Path, name: &str) -> Result<ManagedServiceStatus, String> {
    let clean = sanitize_service_name(name)?;
    let mut st = load_managed_service(state_dir, &clean)?;
    if let Some(pid) = st.pid {
        stop_service_pid(pid)?;
    }
    st.pid = None;
    save_managed_service(state_dir, &st)?;
    Ok(state_to_status(&st))
}

pub fn managed_service_status(
    state_dir: &Path,
    name: &str,
) -> Result<ManagedServiceStatus, String> {
    let st = load_managed_service(state_dir, name)?;
    Ok(state_to_status(&st))
}

pub fn list_managed_services(state_dir: &Path) -> Vec<ManagedServiceStatus> {
    let dir = services_dir(state_dir);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&p) {
            if let Ok(st) = serde_json::from_str::<ManagedServiceState>(&raw) {
                out.push(state_to_status(&st));
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub fn read_managed_service_logs(
    state_dir: &Path,
    name: &str,
    lines: usize,
) -> Result<String, String> {
    let clean = sanitize_service_name(name)?;
    let log_path = service_log_path(state_dir, &clean);
    let raw = fs::read_to_string(&log_path)
        .map_err(|e| format!("read log {}: {e}", log_path.display()))?;
    if lines == 0 {
        return Ok(String::new());
    }
    let all: Vec<&str> = raw.lines().collect();
    let start = all.len().saturating_sub(lines);
    Ok(all[start..].join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_service_name_rejects_traversal() {
        assert!(sanitize_service_name("video").is_ok());
        assert!(sanitize_service_name("robot-chat_1").is_ok());
        assert!(sanitize_service_name("").is_err());
        assert!(sanitize_service_name("../evil").is_err());
        assert!(sanitize_service_name("a/b").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn managed_service_start_status_logs_restart_stop() {
        let tmp = std::env::temp_dir().join(format!(
            "dialtone-svc-test-{}-{}",
            std::process::id(),
            crate::now_unix()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let st = start_managed_service(
            &tmp,
            "sleeper",
            None,
            "/bin/sh".to_string(),
            vec!["-c".to_string(), "echo svc-boot-ok; sleep 30".to_string()],
            None,
            false,
        )
        .expect("start service");
        assert!(st.alive);
        let pid1 = st.pid.expect("pid1");
        assert_eq!(st.restart_count, 0);

        // Idempotent start keeps same PID
        let st_again = start_managed_service(
            &tmp,
            "sleeper",
            None,
            "/bin/sh".to_string(),
            vec!["-c".to_string(), "echo svc-boot-ok; sleep 30".to_string()],
            None,
            false,
        )
        .expect("idempotent start");
        assert_eq!(st_again.pid, Some(pid1));

        // Wait briefly for log line to flush
        thread::sleep(Duration::from_millis(120));
        let logs = read_managed_service_logs(&tmp, "sleeper", 20).expect("read logs");
        assert!(logs.contains("svc-boot-ok"), "unexpected logs: {logs}");

        // Restart swaps PID and increments restart_count
        let st2 = start_managed_service(
            &tmp,
            "sleeper",
            None,
            "/bin/sh".to_string(),
            vec!["-c".to_string(), "echo svc-restarted; sleep 30".to_string()],
            None,
            true,
        )
        .expect("restart service");
        assert!(st2.alive);
        let pid2 = st2.pid.expect("pid2");
        assert_ne!(pid1, pid2);
        assert_eq!(st2.restart_count, 1);

        // List includes sleeper
        let listed = list_managed_services(&tmp);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "sleeper");
        assert!(listed[0].alive);

        // Stop cleans up process
        let stopped = stop_managed_service(&tmp, "sleeper").expect("stop service");
        assert!(!stopped.alive);
        assert_eq!(stopped.pid, None);
        assert!(!is_service_pid_alive(pid2));

        let _ = fs::remove_dir_all(&tmp);
    }
}
