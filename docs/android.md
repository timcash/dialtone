# Building and Running Dialtone on Android / Meta Quest (`aarch64-linux-android`)

Dialtone is a Rust single-binary runtime using Iroh 1.5 userspace QUIC over UDP sockets (no TUN device or root privileges required). Official `dialtone-linux-arm64` release binaries are dynamically linked against glibc (`/lib/ld-linux-aarch64.so.1`) and will not execute on Android/Horizon OS, which uses bionic (`/system/bin/linker64`). Cross-compiling for `aarch64-linux-android` with the Android NDK produces a native bionic executable that runs as the unprivileged `adb` `shell` user (`uid=2000`).

Verified on: **Meta Quest 3S** (`panther`, Horizon OS / Android 14 / SDK 34, `arm64-v8a`, Linux 5.10, SELinux `Enforcing`, unrooted `shell` user with `inet` group `3003`).

## Prerequisites

1. **Rust target**:
   ```sh
   rustup target add aarch64-linux-android
   ```
2. **Android NDK** (verified with NDK `27.3.13750724`, API level `34`; API `29`–`34` supported).
3. **`adb`** (Android Platform-Tools) with USB debugging enabled on the device.

## Cross-Compiling

### Why `panic=unwind` is required on Android CLI builds

`Cargo.toml` sets `panic = "abort"` in `[profile.release]` (inherited by `[profile.dist]`). On Android, `iroh` depends on `netdev` and `n0-dns-resolver`, both of which probe `ndk_context::android_context()` inside `std::panic::catch_unwind` so standalone CLI binaries without a JVM/Activity context can fall back gracefully. With `panic = "abort"`, `catch_unwind` cannot catch the panic and the process aborts immediately with `SIGABRT` (`android context was not initialized`).

Always set `CARGO_PROFILE_RELEASE_PANIC=unwind` (and/or `CARGO_PROFILE_DIST_PANIC=unwind`) when compiling for Android. This leaves Windows, Linux, and macOS profiles unchanged.

### Using the helper scripts

The helper scripts locate the NDK from `ANDROID_NDK_HOME`, `ANDROID_NDK_ROOT`, or the newest `ndk/<version>` under `ANDROID_HOME` / `ANDROID_SDK_ROOT` (no hardcoded paths).

**Windows (PowerShell):**
```powershell
$env:ANDROID_NDK_HOME = "C:\path\to\android\ndk\27.3.13750724"
.\scripts\build-android.ps1 -Profile release -ApiLevel 34
# Or smallest binary (opt-level="z", fat LTO):
.\scripts\build-android.ps1 -Profile dist -ApiLevel 34
```

**Linux / macOS (POSIX shell):**
```sh
ANDROID_NDK_HOME=/path/to/android/ndk/27.3.13750724 ./scripts/build-android.sh release 34
# Or smallest binary:
ANDROID_NDK_HOME=/path/to/android/ndk/27.3.13750724 ./scripts/build-android.sh dist 34
```

### Manual `cargo` environment variables

**Windows (PowerShell):**
```powershell
$ndkBin = "$env:ANDROID_NDK_HOME\toolchains\llvm\prebuilt\windows-x86_64\bin"
$env:CC_aarch64_linux_android = "$ndkBin\aarch64-linux-android34-clang.cmd"
$env:AR_aarch64_linux_android = "$ndkBin\llvm-ar.exe"
$env:CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER = "$ndkBin\aarch64-linux-android34-clang.cmd"
$env:CARGO_PROFILE_RELEASE_PANIC = "unwind"
$env:CARGO_PROFILE_DIST_PANIC = "unwind"

cargo build --release --target aarch64-linux-android
# or:
cargo build --profile dist --target aarch64-linux-android
```

**Linux / macOS:**
```sh
NDK_BIN="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin" # or darwin-x86_64
export CC_aarch64_linux_android="$NDK_BIN/aarch64-linux-android34-clang"
export AR_aarch64_linux_android="$NDK_BIN/llvm-ar"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$NDK_BIN/aarch64-linux-android34-clang"
export CARGO_PROFILE_RELEASE_PANIC=unwind
export CARGO_PROFILE_DIST_PANIC=unwind

cargo build --release --target aarch64-linux-android
# or:
cargo build --profile dist --target aarch64-linux-android
```

### Measured binary sizes (`dialtone` 0.6.1, `aarch64-linux-android`, `panic=unwind`)

| Profile | Flags | Size |
| --- | --- | --- |
| `--release` | `opt-level=2`, `strip="symbols"`, `panic=unwind` | 21,635,264 bytes (~20.6 MiB) |
| `--profile dist` | `opt-level="z"`, `lto="fat"`, `codegen-units=1`, `strip="symbols"`, `panic=unwind` | 9,758,864 bytes (~9.3 MiB) |

The resulting binary is ELF64 AArch64 (`e_machine = 0xB7`) with interpreter `/system/bin/linker64`.

## Running on a Meta Quest / Android Device via `adb`

The `adb` `shell` user (`uid=2000`) has `HOME=/` (read-only), so you **must** set `DIALTONE_STATE_DIR` and `HOME` to writable directories under `/data/local/tmp` on every invocation.

Always pass `-s <serial>` when multiple `adb` devices (e.g. USB + Wi-Fi adb) are attached:

```sh
adb -s <SERIAL> shell 'mkdir -p /data/local/tmp/dialtone/home /data/local/tmp/dialtone/state'
adb -s <SERIAL> push target/aarch64-linux-android/dist/dialtone /data/local/tmp/dialtone/dialtone
adb -s <SERIAL> shell 'chmod 755 /data/local/tmp/dialtone/dialtone'
```

Verify basic CLI commands and QUIC endpoint diagnostics:

```sh
adb -s <SERIAL> shell '
  export HOME=/data/local/tmp/dialtone/home
  export DIALTONE_STATE_DIR=/data/local/tmp/dialtone/state
  /data/local/tmp/dialtone/dialtone --version
  /data/local/tmp/dialtone/dialtone devices --json
  /data/local/tmp/dialtone/dialtone status
'
```

Run an isolated one-shot node (loopback HUD only, no relays, no mDNS/DNS/DHT):

```sh
adb -s <SERIAL> shell '
  export HOME=/data/local/tmp/dialtone/home
  export DIALTONE_STATE_DIR=/data/local/tmp/dialtone/state
  /data/local/tmp/dialtone/dialtone up --once --private-mesh --listen 127.0.0.1:18788
'
```

## What Works

- **Native CLI & core runtime (`version`, `help`, `devices --json`, `status`, `up --once --private-mesh`)**: runs cleanly under SELinux `Enforcing` as `uid=2000(shell)`.
- **Iroh 1.5 QUIC UDP endpoint**: binds the Quest's Wi-Fi interface (`wlan0`) on a UDP socket with persistent Ed25519 identity (`iroh-secret-key`), no TUN device, no root.
- **Content-addressed blob store (`iroh-blobs` / `redb`)**: uses a `cfg(target_os = "android")` `libc::flock(LOCK_EX | LOCK_NB)` helper in `src/blob.rs` because Rust's `File::try_lock()` returns `Unsupported` on Android.
- **Local Web HUD server**: binds on `127.0.0.1:<port>`.
- **Host telemetry (`/proc` + `df -Pk`)**: CPU cores/usage, RAM, disk usage, and `wlan0` network counters sample cleanly as `shell` user.
- **TLS roots for Iroh relays & `update::http_client()`**: Android lacks `/etc/ssl/certs`, but `iroh` (`CaTlsConfig::default()`, `platform-verifier` off) embeds Mozilla's CA bundle via `webpki-roots` + `ring`, and native P2P QUIC uses raw Ed25519 keys.
- **Shell fallback**: `exec` and `shell` include `/system/bin/sh` alongside `sh`/`/bin/sh` (Android has no `bash`).
- **Detached background shell process**: a `nohup setsid` shell loop survived `adb shell` exit for >10 minutes while the headset was USB-connected and awake (`mCharging=true`, `mWakefulness=Awake`).

## What Does Not Work / Caveats

- **`dialtone daemon install`**: Android has no `systemd`, `launchd`, or Windows Task Scheduler. Processes started from `adb shell` do not survive a device reboot without a separate Android app/service wrapper.
- **Unplugged / Deep Doze persistence**: `dumpsys deviceidle` reports `mDeepEnabled=true` on Quest 3S; long-running background persistence when unplugged and asleep (Doze) is not verified and may throttle or suspend background shell processes.
- **Official `dialtone-linux-arm64` release asset**: glibc-linked; fails on Android with `No such file or directory` (exit 126) because `/lib/ld-linux-aarch64.so.1` is absent.
- **Auto-update (`update.rs`)**: `asset_name("android", "aarch64")` returns `None`; no official Android release asset is published yet.
- **`plugin.rs` HTTPS downloads**: `src/plugin.rs` constructs a plain `reqwest::Client::builder()` instead of `update::http_client()`, which on Android routes through `rustls-platform-verifier-android` (expects an initialized JVM/JNI context) and has not been tested on Quest.
- **`devices --json`**: returns `[]` as `shell` user on Quest 3S (Linux `/proc/bus/input/devices` and `/proc/asound/cards` are restricted or empty under Android SELinux).
- **Live mesh / relay / mDNS peer connectivity**: only isolated `--private-mesh` and local `status` endpoint binding have been verified on Quest; live multi-node mesh joins and relay transport over the internet have not been tested on Android.
