//! Unified Dialtone log formatter:
//! `<timestamp RFC3339 with local offset> <LEVEL> <code file path>:<parent function name>:<line number> <message>`
//!
//! Example:
//! `2026-12-10T13:05:01-08:00 INFO src/exec.rs:run_local_sync:487 message`

use std::time::{SystemTime, UNIX_EPOCH};

/// Return current local time formatted as RFC3339 with local timezone offset (e.g. `2026-12-10T13:05:01-08:00`).
pub fn local_rfc3339_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_unix_secs_local_rfc3339(secs)
}

/// Format a Unix epoch timestamp (milliseconds) as RFC3339 with local timezone offset.
pub fn format_unix_ms_local_rfc3339(ms: u64) -> String {
    format_unix_secs_local_rfc3339((ms / 1000) as i64)
}

#[cfg(windows)]
pub fn format_unix_secs_local_rfc3339(unix_secs: i64) -> String {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{
        FileTimeToSystemTime, GetTimeZoneInformation, SystemTimeToFileTime,
        SystemTimeToTzSpecificLocalTime, TIME_ZONE_INFORMATION,
    };

    // Windows FILETIME epoch is 1601-01-01 (11644473600 seconds before 1970-01-01).
    const UNIX_TO_FILETIME_SECS: i64 = 11_644_473_600;
    let ticks = (unix_secs.saturating_add(UNIX_TO_FILETIME_SECS)).saturating_mul(10_000_000) as u64;
    let utc_ft = FILETIME {
        dwLowDateTime: (ticks & 0xFFFF_FFFF) as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };

    let mut utc_st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut local_st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut local_ft: FILETIME = unsafe { std::mem::zeroed() };
    let mut tzi: TIME_ZONE_INFORMATION = unsafe { std::mem::zeroed() };

    // SAFETY: All pointers refer to valid stack-allocated Win32 structs.
    let ok = unsafe {
        FileTimeToSystemTime(&utc_ft, &mut utc_st) != 0
            && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc_st, &mut local_st) != 0
            && SystemTimeToFileTime(&local_st, &mut local_ft) != 0
    };
    if !ok {
        let tz_id = unsafe { GetTimeZoneInformation(&mut tzi) };
        let bias_mins = match tz_id {
            1 => tzi.Bias + tzi.StandardBias,
            2 => tzi.Bias + tzi.DaylightBias,
            _ => tzi.Bias,
        };
        return format_utc_fallback(unix_secs, -bias_mins);
    }

    let local_ticks = ((local_ft.dwHighDateTime as u64) << 32) | (local_ft.dwLowDateTime as u64);
    let offset_secs = (local_ticks as i128 - ticks as i128) / 10_000_000;
    let offset_mins = (offset_secs / 60) as i32;
    format_rfc3339_parts(
        local_st.wYear as i32,
        local_st.wMonth as u32,
        local_st.wDay as u32,
        local_st.wHour as u32,
        local_st.wMinute as u32,
        local_st.wSecond as u32,
        offset_mins,
    )
}

#[cfg(unix)]
pub fn format_unix_secs_local_rfc3339(unix_secs: i64) -> String {
    let t = unix_secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: Valid pointers for localtime_r.
    let ptr = unsafe { libc::localtime_r(&t, &mut tm) };
    if ptr.is_null() {
        return format_utc_fallback(unix_secs, 0);
    }
    let offset_mins = (tm.tm_gmtoff / 60) as i32;
    format_rfc3339_parts(
        tm.tm_year + 1900,
        (tm.tm_mon + 1) as u32,
        tm.tm_mday as u32,
        tm.tm_hour as u32,
        tm.tm_min as u32,
        tm.tm_sec as u32,
        offset_mins,
    )
}

fn format_rfc3339_parts(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    min: u32,
    sec: u32,
    offset_mins: i32,
) -> String {
    let sign = if offset_mins < 0 { '-' } else { '+' };
    let abs = offset_mins.unsigned_abs();
    let oh = abs / 60;
    let om = abs % 60;
    format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}{sign}{oh:02}:{om:02}"
    )
}

fn format_utc_fallback(unix_secs: i64, offset_mins: i32) -> String {
    let shifted = unix_secs + (offset_mins as i64) * 60;
    let days = shifted.div_euclid(86_400);
    let rem = shifted.rem_euclid(86_400) as u32;
    let (year, month, day) = civil_from_days(days);
    format_rfc3339_parts(
        year,
        month,
        day,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60,
        offset_mins,
    )
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

/// Normalize a source file path from `file!()` into a colon-free, space-free forward-slash path.
pub fn normalize_file_path(raw: &str) -> String {
    let slash = raw.replace('\\', "/");
    let rel = if let Some(idx) = slash.rfind("/src/") {
        &slash[idx + 1..]
    } else if let Some(idx) = slash.rfind("/tests/") {
        &slash[idx + 1..]
    } else if let Some(idx) = slash.rfind("/xtask/") {
        &slash[idx + 1..]
    } else if slash.len() >= 3 && slash.as_bytes()[1] == b':' && slash.as_bytes()[2] == b'/' {
        &slash[3..]
    } else {
        slash.as_str()
    };
    let clean: String = rel
        .chars()
        .map(|c| {
            if c.is_whitespace() || c == ':' {
                '_'
            } else {
                c
            }
        })
        .collect();
    if clean.is_empty() {
        "unknown".to_string()
    } else {
        clean
    }
}

/// Extract a clean, colon-free parent function name from `std::any::type_name_of_val(&marker_fn)`.
pub fn extract_parent_fn_name(type_name: &str) -> String {
    let trimmed = type_name.strip_suffix("::f").unwrap_or(type_name);
    for seg in trimmed.rsplit("::") {
        let s = seg.trim();
        if s.is_empty() || s.starts_with("{{") || s == "f" {
            continue;
        }
        let clean: String = s
            .chars()
            .filter(|c| !c.is_whitespace() && *c != ':')
            .collect();
        if !clean.is_empty() {
            return clean;
        }
    }
    "unknown".to_string()
}

/// Normalize level string to one of `DEBUG`, `INFO`, `WARN`, `ERROR`.
pub fn normalize_level(level: &str) -> &'static str {
    match level.trim().to_ascii_uppercase().as_str() {
        "DEBUG" | "TRACE" => "DEBUG",
        "WARN" | "WARNING" => "WARN",
        "ERROR" | "ERR" | "FATAL" => "ERROR",
        _ => "INFO",
    }
}

/// Format a single unified Dialtone log line.
pub fn format_log_line(level: &str, file: &str, func: &str, line: u32, msg: &str) -> String {
    format_log_line_at(&local_rfc3339_now(), level, file, func, line, msg)
}

/// Format a single unified Dialtone log line with an explicit RFC3339 timestamp.
pub fn format_log_line_at(
    ts: &str,
    level: &str,
    file: &str,
    func: &str,
    line: u32,
    msg: &str,
) -> String {
    let lvl = normalize_level(level);
    let path = normalize_file_path(file);
    let fn_name = extract_parent_fn_name(func);
    let single_line: String = msg
        .replace("\r\n", " ")
        .replace(['\n', '\r'], " ")
        .trim()
        .to_string();
    let final_msg = if single_line.is_empty() {
        "-"
    } else {
        single_line.as_str()
    };
    format!("{ts} {lvl} {path}:{fn_name}:{line} {final_msg}")
}

/// Emit a formatted log line at the given level to stdout (`DEBUG`/`INFO`) or stderr (`WARN`/`ERROR`).
#[macro_export]
macro_rules! dt_log {
    ($level:expr, $($arg:tt)+) => {{
        fn f() {}
        let __msg = format!($($arg)+);
        let __line = $crate::logfmt::format_log_line(
            $level,
            file!(),
            std::any::type_name_of_val(&f),
            line!(),
            &__msg,
        );
        match $crate::logfmt::normalize_level($level) {
            "WARN" | "ERROR" => eprintln!("{__line}"),
            _ => println!("{__line}"),
        }
    }};
}

#[macro_export]
macro_rules! dt_debug {
    ($($arg:tt)+) => { $crate::dt_log!("DEBUG", $($arg)+) };
}

#[macro_export]
macro_rules! dt_info {
    ($($arg:tt)+) => { $crate::dt_log!("INFO", $($arg)+) };
}

#[macro_export]
macro_rules! dt_warn {
    ($($arg:tt)+) => { $crate::dt_log!("WARN", $($arg)+) };
}

#[macro_export]
macro_rules! dt_error {
    ($($arg:tt)+) => { $crate::dt_log!("ERROR", $($arg)+) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_format_produces_valid_rfc3339_and_location() {
        fn sample_parent_fn() -> String {
            fn f() {}
            format_log_line(
                "info",
                r"C:\Users\demo\dialtone\src\exec.rs",
                std::any::type_name_of_val(&f),
                487,
                "hello\nworld",
            )
        }
        let line = sample_parent_fn();
        let parts: Vec<&str> = line.splitn(4, ' ').collect();
        assert_eq!(parts.len(), 4, "line={line:?}");
        assert_eq!(parts[1], "INFO");
        assert_eq!(parts[2], "src/exec.rs:sample_parent_fn:487");
        assert_eq!(parts[3], "hello world");

        let ts = parts[0];
        assert!(ts.len() >= 25, "expected RFC3339 with offset, got {ts:?}");
        let offset_sign = ts.as_bytes()[ts.len() - 6];
        assert!(offset_sign == b'+' || offset_sign == b'-', "ts={ts:?}");
        assert_eq!(ts.as_bytes()[ts.len() - 3], b':', "ts={ts:?}");
    }

    #[test]
    fn extract_parent_fn_handles_async_and_closures() {
        assert_eq!(
            extract_parent_fn_name("dialtone::actors::MeshActor::run::{{closure}}::f"),
            "run"
        );
        assert_eq!(
            extract_parent_fn_name("dialtone::exec::run_local_sync::f"),
            "run_local_sync"
        );
        assert_eq!(
            normalize_file_path(r"src\exec.rs"),
            "src/exec.rs"
        );
    }
}
