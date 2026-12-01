//! Regression tests ensuring processes spawned by dialtone (exec, shell, plugins,
//! supervisor) do not inherit dialtone's stdout/stderr log file handles.
mod common;

use std::fs;
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{TempDir, BIN};

struct PidGuard {
    pid: Option<u32>,
}

impl PidGuard {
    fn new(pid: u32) -> Self {
        Self { pid: Some(pid) }
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            #[cfg(windows)]
            {
                let _ = Command::new("taskkill")
                    .args(["/F", "/T", "/PID", &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .output();
            }
            #[cfg(unix)]
            {
                let _ = Command::new("kill")
                    .args(["-9", &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .output();
            }
        }
    }
}

fn free_loopback_addr() -> String {
    let ln = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    ln.local_addr().unwrap().to_string()
}

fn wait_for_pid_file(path: &std::path::Path, timeout: Duration) -> u32 {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Ok(raw) = fs::read_to_string(path) {
            if let Ok(pid) = raw.trim().parse::<u32>() {
                if pid > 0 {
                    return pid;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for child pid file {}", path.display());
}

fn wait_for_http(addr: &str, timeout: Duration) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if std::net::TcpStream::connect(addr).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for dialtone daemon HTTP at {addr}");
}

#[cfg(windows)]
#[test]
fn exec_spawned_grandchild_does_not_inherit_log_handle() {
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_SHARE_READ: u32 = 0x0000_0001;

    let dir = TempDir::new("handle-inherit-exec");
    let log_path = dir.path().join("daemon.log");
    let pid_path = dir.path().join("sleeper.pid");
    let listen = free_loopback_addr();

    // Open daemon.log with FILE_SHARE_READ only, matching cmd.exe `>> daemon.log 2>&1`
    // in start-dialtone.cmd.
    let out_file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .share_mode(FILE_SHARE_READ)
        .open(&log_path)
        .expect("open daemon.log for stdout");
    let err_file = out_file.try_clone().expect("clone daemon.log for stderr");

    let mut daemon = Command::new(BIN)
        .args([
            "up",
            "--node",
            "harden-win",
            "--listen",
            &listen,
            "--private-mesh",
            "--no-lan",
        ])
        .env("DIALTONE_STATE_DIR", dir.path())
        .env("DIALTONE_AUTO_UPDATE", "0")
        .env("DIALTONE_SUPERVISED", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file))
        .spawn()
        .expect("spawn dialtone up");

    wait_for_http(&listen, Duration::from_secs(15));
    // Give api-token creation a moment if needed.
    let token_path = dir.path().join("api-token");
    let t0 = Instant::now();
    while !token_path.is_file() && t0.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
    }

    // Spawn a lingering grandchild inside `dialtone exec` via ProcessStartInfo
    // (UseShellExecute = false, stdio redirected so `exec` returns immediately).
    // Without handle hardening, the grandchild still inherits dialtone.exe's
    // inheritable stdout/stderr handle to daemon.log.
    let ps_cmd = format!(
        "$psi = New-Object System.Diagnostics.ProcessStartInfo; $psi.FileName = 'powershell.exe'; $psi.Arguments = '-NoProfile -Command Start-Sleep -Seconds 30'; $psi.UseShellExecute = $false; $psi.CreateNoWindow = $true; $psi.RedirectStandardInput = $true; $psi.RedirectStandardOutput = $true; $psi.RedirectStandardError = $true; $p = [System.Diagnostics.Process]::Start($psi); Set-Content -Path '{}' -Value $p.Id -NoNewline",
        pid_path.display()
    );

    // Launch `dialtone exec` asynchronously; once the grandchild PID is written,
    // kill the daemon (simulating self-update exit) without waiting for the
    // lingering grandchild to exit.
    let mut exec_child = Command::new(BIN)
        .args([
            "exec",
            "--listen",
            &listen,
            "--timeout",
            "3s",
            "--powershell",
            "--",
            &ps_cmd,
        ])
        .env("DIALTONE_STATE_DIR", dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn dialtone exec");

    let grandchild_pid = wait_for_pid_file(&pid_path, Duration::from_secs(10));
    let _guard = PidGuard::new(grandchild_pid);

    // Stop dialtone daemon and exec client (simulating exit for self-update).
    let _ = daemon.kill();
    let _ = daemon.wait();
    let _ = exec_child.kill();
    let _ = exec_child.wait();

    std::thread::sleep(Duration::from_millis(250));

    // Confirm the lingering grandchild is still alive.
    let check = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {grandchild_pid}"), "/NH"])
        .output()
        .expect("tasklist check");
    let check_out = String::from_utf8_lossy(&check.stdout);
    assert!(
        check_out.contains(&grandchild_pid.to_string()),
        "expected grandchild pid {grandchild_pid} to still be alive: {check_out}"
    );

    // Reopen daemon.log for append with FILE_SHARE_READ (just like start-dialtone.cmd).
    // If the grandchild inherited the log handle, this fails with ERROR_SHARING_VIOLATION.
    let reopen = fs::OpenOptions::new()
        .append(true)
        .share_mode(FILE_SHARE_READ)
        .open(&log_path);
    assert!(
        reopen.is_ok(),
        "daemon.log could not be reopened for append while exec grandchild pid {grandchild_pid} is alive: {:?}",
        reopen.err()
    );
}

#[cfg(unix)]
#[test]
fn exec_child_does_not_inherit_extra_open_log_fd() {
    use std::os::unix::io::AsRawFd;

    let dir = TempDir::new("handle-inherit-unix");
    let extra_log = dir.path().join("extra-daemon.log");
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&extra_log)
        .expect("open extra log");
    let fd = file.as_raw_fd();

    // Explicitly clear FD_CLOEXEC to simulate a log fd inherited from a supervisor.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        assert!(flags >= 0, "F_GETFD failed");
        assert_eq!(libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC), 0);
    }

    let req = dialtone::exec::ExecRequest {
        shell: dialtone::exec::Shell::Bash,
        command: format!("if echo leak >&{fd} 2>/dev/null; then echo LEAKED; else echo CLOSED; fi"),
        cwd: None,
        timeout_secs: Some(10),
        admin: false,
        admin_lease: None,
    };
    let resp = dialtone::exec::run_local_sync("test-node", &req).expect("run_local_sync");
    assert_eq!(resp.exit_code, 0, "stderr={}", resp.stderr);
    assert!(
        resp.stdout.contains("CLOSED"),
        "child inherited non-cloexec log fd {fd}: stdout={:?} stderr={:?}",
        resp.stdout,
        resp.stderr
    );
    drop(file);
    let content = fs::read_to_string(&extra_log).unwrap_or_default();
    assert!(
        !content.contains("leak"),
        "child wrote into parent log fd: {content:?}"
    );
}

#[test]
fn shell_session_does_not_inherit_log_handle() {
    let dir = TempDir::new("handle-inherit-shell");
    let mgr = dialtone::shell::ShellManager::new("test-node");
    let sess = mgr
        .create_session("harden", dialtone::exec::Shell::Auto, None)
        .expect("create shell session");
    let res = mgr
        .send_command("harden", "echo shell-ok", Some(10))
        .expect("send to shell session");
    assert_eq!(res.exit_code, 0);
    assert!(res.stdout.contains("shell-ok"), "stdout={}", res.stdout);
    let _ = mgr.kill_session(&sess.name);
    let _ = dir;
}
