//! Locked verifier for Goal 1 (streaming follow by default, remote exec streaming, --no-follow)
//! and Goal 2 (unified log format: `<RFC3339-local> <LEVEL> <path>:<fn>:<line> <msg>`).
//! DO NOT EDIT once SHA-256 is locked.
mod common;

use std::fs;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use common::*;
use serde_json::{json, Value};

const SECRET: &str = "dt-Stream_Verify_Secret_2026!";

/// Exact equivalent of regex `^\S+ (DEBUG|INFO|WARN|ERROR) [^\s:]+:[^\s:]+:\d+ .+$`
/// plus RFC3339 timestamp with offset check.
fn check_unified_log_line(line: &str) -> Result<(), String> {
    let mut parts = line.splitn(4, ' ');
    let ts = parts.next().ok_or("missing timestamp")?;
    let level = parts.next().ok_or("missing level")?;
    let loc = parts.next().ok_or("missing file:fn:line")?;
    let msg = parts.next().ok_or("missing message")?;

    if ts.is_empty() || ts.chars().any(char::is_whitespace) {
        return Err(format!("invalid timestamp token: {ts:?}"));
    }
    // Validate RFC3339 shape: YYYY-MM-DDTHH:MM:SS(.frac)?(Z|[+-]HH:MM)
    let bytes = ts.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return Err(format!("timestamp is not RFC3339: {ts:?}"));
    }
    let has_tz = ts.ends_with('Z')
        || (bytes.len() >= 25
            && (bytes[bytes.len() - 6] == b'+' || bytes[bytes.len() - 6] == b'-')
            && bytes[bytes.len() - 3] == b':');
    if !has_tz {
        return Err(format!("timestamp missing RFC3339 timezone offset: {ts:?}"));
    }

    if !matches!(level, "DEBUG" | "INFO" | "WARN" | "ERROR") {
        return Err(format!("invalid level: {level:?}"));
    }

    let loc_parts: Vec<&str> = loc.split(':').collect();
    if loc_parts.len() != 3 {
        return Err(format!(
            "location must have exactly 3 colon-separated fields (path:fn:line), got {loc:?}"
        ));
    }
    let (file, func, line_no) = (loc_parts[0], loc_parts[1], loc_parts[2]);
    if file.is_empty() || file.chars().any(char::is_whitespace) {
        return Err(format!("invalid file path field: {file:?}"));
    }
    if func.is_empty() || func.chars().any(char::is_whitespace) {
        return Err(format!("invalid function field: {func:?}"));
    }
    if line_no.is_empty() || !line_no.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid line number field: {line_no:?}"));
    }
    if msg.is_empty() {
        return Err("message must not be empty".to_string());
    }
    Ok(())
}

#[test]
fn verifier_daemon_logs_and_remote_exec_and_channel_log() {
    let root = TempDir::new("stream-verify");
    let names = ["sv-a", "sv-b"];
    let quic_ports = [19611u16, 19612u16];
    let api_ports = [18961u16, 18962u16];
    let dirs: Vec<_> = names.iter().map(|n| root.join(n)).collect();

    let mut ids = Vec::new();
    let mut ip = "127.0.0.1".to_string();
    for (i, name) in names.iter().enumerate() {
        fs::create_dir_all(&dirs[i]).unwrap();
        let status: Value = serde_json::from_str(&run_ok(
            Some(&dirs[i]),
            &["status", "--node", name, "--private-mesh"],
        ))
        .unwrap();
        ids.push(
            status["diagnostics"]["node_id"]
                .as_str()
                .unwrap()
                .to_string(),
        );
        ip = status["diagnostics"]["bound_non_tailnet_ipv4"]
            .as_str()
            .unwrap_or("127.0.0.1")
            .to_string();
    }
    for (i, dir) in dirs.iter().enumerate() {
        let j = 1 - i;
        let addr = format!("{ip}:{}", quic_ports[j]);
        run_ok(
            Some(dir),
            &["channel", "allowlist", "add", &ids[j], "--addr", &addr],
        );
    }

    let log_a = root.join("sv-a.log");
    let log_b = root.join("sv-b.log");
    let mut node_a = Node::start(
        &dirs[0],
        &log_a,
        api_ports[0],
        &[
            "up",
            "--node",
            names[0],
            "--listen",
            &format!("127.0.0.1:{}", api_ports[0]),
            "--private-mesh",
            "--quic-port",
            &quic_ports[0].to_string(),
            "--secret",
            SECRET,
        ],
    );
    let mut node_b = Node::start(
        &dirs[1],
        &log_b,
        api_ports[1],
        &[
            "up",
            "--node",
            names[1],
            "--listen",
            &format!("127.0.0.1:{}", api_ports[1]),
            "--private-mesh",
            "--quic-port",
            &quic_ports[1].to_string(),
            "--secret",
            SECRET,
        ],
    );

    until_ok(90, "sv-a sees sv-b", || {
        get_json(api_ports[0], "/api/mesh")
            .is_some_and(|m| m["nodes"].as_array().map(Vec::len) == Some(2))
    });
    until_ok(90, "sv-b sees sv-a", || {
        get_json(api_ports[1], "/api/mesh")
            .is_some_and(|m| m["nodes"].as_array().map(Vec::len) == Some(2))
    });

    // 1. Check 100% of daemon log lines in sv-a.log and sv-b.log match unified format.
    for (label, path) in [("sv-a.log", &log_a), ("sv-b.log", &log_b)] {
        let text = fs::read_to_string(path).unwrap_or_default();
        let mut count = 0usize;
        for (idx, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            count += 1;
            if let Err(err) = check_unified_log_line(line) {
                panic!(
                    "{label} line {} failed unified format ({err}): {line:?}",
                    idx + 1
                );
            }
        }
        assert!(count > 0, "{label} had no log lines");
        println!("METRIC daemon_log_lines_{label}={count}");
    }

    // 2. Remote `dialtone exec` MUST stream stdout BEFORE remote process exits (< 1s to first byte).
    let listen_a = format!("127.0.0.1:{}", api_ports[0]);
    let remote_cmd = if cfg!(windows) {
        "Write-Output FIRST_STREAM_BYTE; [Console]::Out.Flush(); Start-Sleep -Seconds 2; Write-Output SECOND_STREAM_BYTE"
    } else {
        "echo FIRST_STREAM_BYTE; sleep 2; echo SECOND_STREAM_BYTE"
    };
    let shell_flag = if cfg!(windows) {
        "--powershell"
    } else {
        "--bash"
    };
    let started = Instant::now();
    let mut child = Command::new(BIN)
        .args([
            "exec", "--node", "sv-b", "--listen", &listen_a, shell_flag, "--", remote_cmd,
        ])
        .env("DIALTONE_STATE_DIR", &dirs[0])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn dialtone exec");

    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel::<(Instant, String)>();
    let reader_handle = thread::spawn(move || {
        let mut br = BufReader::new(stdout);
        let mut line = String::new();
        while br.read_line(&mut line).unwrap_or(0) > 0 {
            let _ = tx.send((Instant::now(), line.clone()));
            line.clear();
        }
    });

    let mut first_at: Option<Instant> = None;
    let mut second_at: Option<Instant> = None;
    let mut all_lines = Vec::new();
    while let Ok((at, line)) = rx.recv_timeout(Duration::from_secs(10)) {
        if line.contains("FIRST_STREAM_BYTE") && first_at.is_none() {
            first_at = Some(at);
        }
        if line.contains("SECOND_STREAM_BYTE") && second_at.is_none() {
            second_at = Some(at);
        }
        all_lines.push(line);
    }
    let status = child.wait().expect("wait exec");
    let _ = reader_handle.join();
    assert!(status.success(), "remote exec failed: {all_lines:?}");

    let t1 = first_at.expect("missing FIRST_STREAM_BYTE");
    let t2 = second_at.expect("missing SECOND_STREAM_BYTE");
    let ttfb_ms = t1.duration_since(started).as_millis();
    let gap_ms = t2.duration_since(t1).as_millis();
    println!("METRIC remote_exec_ttfb_ms={ttfb_ms} gap_ms={gap_ms}");
    assert!(
        ttfb_ms < 1000,
        "remote dialtone exec first streamed byte took {ttfb_ms}ms (>= 1000ms); buffered until exit?"
    );
    assert!(
        gap_ms >= 1000,
        "remote dialtone exec gap between first and second line was only {gap_ms}ms (expected >= 1000ms live streaming)"
    );

    // 2b. Remote `dialtone exec --json` stays finite JSON snapshot.
    let (ok_j, out_j, err_j) = run_full(
        Some(&dirs[0]),
        &[
            "exec",
            "--node",
            "sv-b",
            "--listen",
            &listen_a,
            "--json",
            shell_flag,
            "--",
            "echo JSON_OK",
        ],
    );
    assert!(ok_j, "exec --json failed: {out_j}{err_j}");
    let parsed_j: Value = serde_json::from_str(&out_j).expect("exec --json valid JSON");
    assert_eq!(parsed_j["exit_code"].as_i64(), Some(0));

    // 3. `dialtone channel log` defaults to follow mode, supports --no-follow, --json finite, and unified format.
    let tok_a = api_token(&dirs[0]);
    let body = post_json(
        api_ports[0],
        "/api/channel/log",
        &tok_a,
        &json!({"source": "verify", "kind": "test", "level": "info", "message": "CHLOG_FIRST"})
            .to_string(),
    );
    assert!(body.is_some(), "post channel log failed");

    // 3a. --no-follow exits immediately and matches unified format.
    let (ok_nf, out_nf, err_nf) = run_full(
        Some(&dirs[0]),
        &["channel", "log", "--listen", &listen_a, "--no-follow"],
    );
    assert!(ok_nf, "channel log --no-follow failed: {out_nf}{err_nf}");
    assert!(
        out_nf.contains("CHLOG_FIRST"),
        "missing CHLOG_FIRST: {out_nf}"
    );
    for (idx, line) in out_nf.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        if let Err(err) = check_unified_log_line(line) {
            panic!(
                "channel log line {} failed unified format ({err}): {line:?}",
                idx + 1
            );
        }
    }

    // 3b. --json stays finite snapshot.
    let (ok_cj, out_cj, err_cj) = run_full(
        Some(&dirs[0]),
        &["channel", "log", "--listen", &listen_a, "--json"],
    );
    assert!(ok_cj, "channel log --json failed: {out_cj}{err_cj}");
    let cj: Value = serde_json::from_str(&out_cj).expect("channel log --json valid JSON");
    assert!(cj["entries"].is_array());

    // 3c. Default `dialtone channel log` (no --follow) streams live entries within < 1s.
    let cl_started = Instant::now();
    let mut cl_child = Command::new(BIN)
        .args(["channel", "log", "--listen", &listen_a])
        .env("DIALTONE_STATE_DIR", &dirs[0])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn channel log");
    let cl_out = cl_child.stdout.take().unwrap();
    let (cl_tx, cl_rx) = mpsc::channel::<(Instant, String)>();
    thread::spawn(move || {
        let mut br = BufReader::new(cl_out);
        let mut line = String::new();
        while br.read_line(&mut line).unwrap_or(0) > 0 {
            let _ = cl_tx.send((Instant::now(), line.clone()));
            line.clear();
        }
    });

    let (t_cl1, first_cl_line) = cl_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("channel log default follow produced no initial line");
    let cl_ttfb = t_cl1.duration_since(cl_started).as_millis();
    println!("METRIC channel_log_ttfb_ms={cl_ttfb}");
    assert!(cl_ttfb < 1000, "channel log first byte took {cl_ttfb}ms");
    check_unified_log_line(first_cl_line.trim_end()).expect("channel log first line format");

    // Post a second entry while default follow is running and confirm it arrives live within 1s.
    let post_t = Instant::now();
    let body2 = post_json(
        api_ports[0],
        "/api/channel/log",
        &tok_a,
        &json!({"source": "verify", "kind": "test", "level": "info", "message": "CHLOG_LIVE_SECOND"}).to_string(),
    );
    assert!(body2.is_some(), "post second channel log failed");

    let mut saw_second = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        if let Ok((at, line)) = cl_rx.recv_timeout(rem) {
            check_unified_log_line(line.trim_end()).expect("channel log live line format");
            if line.contains("CHLOG_LIVE_SECOND") {
                let live_ms = at.duration_since(post_t).as_millis();
                println!("METRIC channel_log_live_ms={live_ms}");
                assert!(live_ms < 1000, "channel log live entry took {live_ms}ms");
                saw_second = true;
                break;
            }
        }
    }
    let _ = cl_child.kill();
    let _ = cl_child.wait();
    assert!(
        saw_second,
        "default channel log did not stream CHLOG_LIVE_SECOND in follow mode"
    );

    node_a.stop();
    node_b.stop();
}
