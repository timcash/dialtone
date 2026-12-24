pub mod admin_lease;
pub mod api;
pub mod blob;
pub mod channel_kv;
pub mod channel_log;
pub mod channel_manifest;
pub mod deploy;
pub mod devices;
pub mod exec;
pub mod fetch;
pub mod hud;
pub mod join;
pub mod lease;
pub mod link;
pub mod logfmt;
pub mod mesh;
pub mod node;
pub mod plugin;
pub mod probe;
pub mod record;
pub mod service;
pub mod shell;
pub mod stats;
pub mod supervisor;
pub mod update;
pub mod wire;

use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn run_cmd(prog: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(prog).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Clear `HANDLE_FLAG_INHERIT` on this process's own standard handles on Windows so children
/// spawned with redirected stdio never inherit the daemon's `daemon.log` handle.
#[cfg(windows)]
pub fn disable_stdio_inheritance() {
    use windows_sys::Win32::Foundation::{
        SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    for std_id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: Win32 handle query and flag update on our own process standard handles.
        unsafe {
            let handle = GetStdHandle(std_id);
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                let _ = SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

#[cfg(not(windows))]
pub fn disable_stdio_inheritance() {}

/// Windows process creation flag preventing console child processes from flashing a window.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Combine `CREATE_NO_WINDOW` with any existing Windows process creation flags.
#[cfg(windows)]
pub const fn no_window_flags(existing: u32) -> u32 {
    existing | CREATE_NO_WINDOW
}

/// Apply `CREATE_NO_WINDOW` to a child `Command` on Windows so spawned console processes do not
/// flash a visible window. No-op on non-Windows targets.
pub fn apply_no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(no_window_flags(0));
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

/// Harden a child `Command` so spawned processes (exec, shell, plugins, supervisor) cannot
/// inherit dialtone's log handles:
/// - Windows: clears `HANDLE_FLAG_INHERIT` on dialtone's own standard handles before spawn.
/// - Unix: sets `FD_CLOEXEC` on all open file descriptors >= 3 in `pre_exec`.
pub fn harden_child_stdio(cmd: &mut Command) {
    #[cfg(windows)]
    {
        let _ = cmd;
        disable_stdio_inheritance();
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: only async-signal-safe POSIX calls (getrlimit, fcntl) run in pre_exec.
        unsafe {
            cmd.pre_exec(|| {
                let mut lim = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                let max_fd = if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 {
                    (lim.rlim_cur as i32).clamp(3, 4096)
                } else {
                    1024
                };
                for fd in 3..max_fd {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags >= 0 && (flags & libc::FD_CLOEXEC) == 0 {
                        let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                    }
                }
                Ok(())
            });
        }
    }
}

pub fn hex_encode(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

pub fn hex_decode(raw: &str) -> Result<Vec<u8>, String> {
    hex::decode(raw.trim()).map_err(|e| format!("invalid hex: {e}"))
}

/// Standard alphabet, any padding, no trailing-bit check: decodes whatever peers and older
/// builds produced (standard or URL-safe after normalisation, padded or not).
const BASE64_LENIENT: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    base64::engine::GeneralPurposeConfig::new()
        .with_encode_padding(true)
        .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

pub fn base64_encode(bytes: &[u8]) -> String {
    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
}

pub fn base64url_encode(bytes: &[u8]) -> String {
    base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, bytes)
}

/// Decode standard or URL-safe base64, with or without padding; whitespace is ignored.
pub fn base64_decode(raw: &str) -> Result<Vec<u8>, String> {
    let normalised: String = raw
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != '=')
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    base64::Engine::decode(&BASE64_LENIENT, normalised).map_err(|e| format!("invalid base64: {e}"))
}

use crate::node::{
    advertised_endpoint_addr_online, build_diagnostics, build_endpoint_builder,
    default_secret_key_path, load_or_create_secret_key_at, IrohTransportConfig,
    IrohTransportDiagnostics,
};

pub async fn collect_node_diagnostics(
    config: &IrohTransportConfig,
) -> Result<IrohTransportDiagnostics, String> {
    let key_path = default_secret_key_path();
    let secret_key = load_or_create_secret_key_at(&key_path)?;
    let endpoint = build_endpoint_builder(config)?
        .secret_key(secret_key)
        .bind()
        .await
        .map_err(|e| format!("bind iroh endpoint: {e}"))?;
    let node_id = endpoint.id().to_string();
    let advertised =
        advertised_endpoint_addr_online(&endpoint, config, std::time::Duration::from_secs(3)).await;
    let diagnostics = build_diagnostics(config, &advertised, Some(&key_path), &node_id);
    endpoint.close().await;
    Ok(diagnostics)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The encoders replaced hand-written code; these vectors are what that code produced and
    /// accepted (beat envelopes and API payloads from older builds must still decode).
    #[test]
    fn hex_and_base64_match_the_previous_hand_written_codecs() {
        assert_eq!(hex_encode(&[0x0a, 0xff, 0x10]), "0aff10");
        assert_eq!(hex_decode(" 0AfF10 ").unwrap(), vec![0x0a, 0xff, 0x10]);
        assert!(hex_decode("abc").is_err());

        assert_eq!(base64_encode(b"dialtone"), "ZGlhbHRvbmU=");
        assert_eq!(base64url_encode(b"dialtone"), "ZGlhbHRvbmU");
        assert_eq!(base64_encode(&[0xfb, 0xff]), "+/8=");
        assert_eq!(base64url_encode(&[0xfb, 0xff]), "-_8");
        for form in ["ZGlhbHRvbmU=", "ZGlhbHRvbmU", "ZGlh bHRv\nbmU="] {
            assert_eq!(base64_decode(form).unwrap(), b"dialtone", "{form}");
        }
        for form in ["+/8=", "+/8", "-_8", "-_8="] {
            assert_eq!(base64_decode(form).unwrap(), vec![0xfb, 0xff], "{form}");
        }
        assert!(base64_decode("@@@@").is_err());
    }
}
