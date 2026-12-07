# Dialtone

Dialtone is a single-binary **Iroh 1.5 + Rust** peer-to-peer mesh control plane, local status HUD, content-addressed `iroh-blobs` store, process supervisor, and plugin host, wrapped by a **Go developer CLI** (`cli/` + `dialtone.json`).

Current versions live in [`Cargo.toml`](Cargo.toml) and [`dialtone.json`](dialtone.json) (inspect them with `dialtone --version` or `./dist/dialtone-cli version`).

## 1. Install

Install the latest GitHub release via the release bootstrap scripts (resolves `releases/latest`, binary only, SHA-256 verified, placed in `~/.local/bin` or `$HOME\.local\bin` on Windows without editing `PATH` or starting a node; pin a specific tag with `--version` / `-Version` or `DIALTONE_VERSION`), or build directly from this repository using the Go CLI in [Section 3](#3-go-developer-cli-cli--dialtonejson).

Linux / macOS:

```sh
sh -c 's=$(curl -fsSL https://raw.githubusercontent.com/timcash/dialtone/main/install.sh) && eval "$s"'
```

Windows (PowerShell):

```powershell
$s = curl.exe -fsSL https://raw.githubusercontent.com/timcash/dialtone/main/install.ps1 | Out-String; if ($LASTEXITCODE) { throw 'install.ps1 download failed' }; iex $s
```

See [`docs/install.md`](docs/install.md) for supported platforms, version pinning (`--version` / `-Version`), manual SHA-256 verification, and source builds.

## 2. Capabilities

Every capability below corresponds directly to code in `src/` and `cli/`:

- **Go developer CLI (`cli/` + `dialtone.json`):** Wraps the Rust runtime, `xtask`, and Python installer fixture tests via `build`, `tag`, `test`, `dev`, `serve`, `deploy` (dry-run only), `auth`, `code`, `git`, `api`, `doctor`, `repair`, `logs`, `runtime`, `version`, and `help`, staging SHA-256 verified builds in `dist/` and structured run logs in `logs/`.
- **Encrypted Iroh 1.5 QUIC mesh (`src/node.rs`, `src/mesh.rs`, `src/actors.rs`, `src/wire.rs`, `src/fetch.rs`):** Persistent Ed25519 node identity (`~/.dialtone/iroh-secret-key`), Argon2id + XChaCha20-Poly1305 encrypted gossip envelopes, compact postcard beats, on-demand peer detail fetch (`dialtone/fetch/1`), allowlist management (`dialtone allowlist`), expiring join invites (`dialtone/join/1`, `dialtone invite` / `dialtone join`), LAN-first mDNS (`--lan`), private mesh (`--private-mesh`), relay-only (`--relay-only`), custom relays (`--relay-url`), and optional tailnet addresses (`--allow-tailnet`).
- **Channels & signed channel manifests (`src/channel_manifest.rs`, `docs/api-channels.md`):** Per-channel directories under `~/.dialtone/channels/<channel_id>/` governed by creator-signed Ed25519 policy manifests (`dialtone.channel.manifest.v1`, monotonic `seq`, `allowed_plugins`). Manifests propagate over gossip and are enforced fail-closed across `dialtone install`, call-time plugin dispatch, `ShellHandler`, and daemon-managed plugins, exposed via `dialtone channel create`, `dialtone channel manifest`, `GET /api/channels`, and `GET`/`POST /api/channel/manifest`.
- **Encrypted channel log (`src/channel_log.rs`):** Built-in channel-scoped append-only CRDT log (`dialtone log`, `GET`/`POST /api/channel/log`). Entries are signed with the author's Ed25519 key, encrypted with an HKDF-SHA256 channel log key (`dialtone/channel-log/v1`) using XChaCha20-Poly1305, redacted for secrets and tokens before storage, and synced over a dedicated channel log gossip topic.
- **Plugins (`src/plugin.rs`, `src/shell.rs`):** Zero-restart `builtin-protocol` plugins (`shell` over `dialtone/shell/1`, providing persistent cross-OS `bash` and `powershell` sessions that replace SSH + `tmux`) and standalone `blob-binary` plugins (such as `logs` and `agent`; the former `task` / `dialtone-task` plugin over `dialtone/task/1` was deprecated and disabled on all nodes on Dec 6 2026). Call-time CLI dispatch (`dialtone <plugin> [args...]`) verifies SHA-256 digests before exec, strips raw node secrets, injects per-channel HKDF-SHA256 derived keys (`dialtone/plugin-key/v1/<plugin>`), and supports optional per-channel daemon supervision via `managed_plugins` in `~/.dialtone/config.json`.
- **Channel-scoped blob store & large-file streaming (`src/blob.rs`):** Content-addressed `iroh-blobs` store (`dialtone blob share|pull`) protected by `ChannelBlobsProtocol` membership ACLs, with streamed file import/pull supporting multi-megabyte (>= 8 MB) binaries without JSON buffering limits.
- **Direct QUIC links, remote exec, hardware devices, probes & OS daemon (`src/link.rs`, `src/exec.rs`, `src/devices.rs`, `src/probe.rs`, `src/supervisor.rs`, `src/deploy.rs`, `src/service.rs`):** Direct peer-to-peer UDP/TCP tunnels (`dialtone/link/1`, `dialtone link export|import|list|close`), remote bash/PowerShell command execution (`dialtone/exec/1`, `dialtone exec`), OS hardware inventory (`dialtone devices`), periodic 30s self-testing probes (`MSH`, `NBR`, `BEAT`; `dialtone probe --all` adds `STO`, `PUL`, `PRC`, `SEC`), supervised blob processes, and OS login service registration (`dialtone daemon install|status` for `launchd`, `systemd --user`, and Windows Scheduled Task).
- **Local HUD, HTTP API & read-only gateway listener (`src/api.rs`, `src/hud.rs`, `src/hud/`):** Minimal zero-dependency local status HUD and HTTP API on `--listen` (default `127.0.0.1:8788`), requiring Bearer auth (`~/.dialtone/api-token` or `--api-token`) on all mutating `POST` routes. The optional `--gateway-listen` origin listener (authenticated with `--gateway-token` / `DIALTONE_GATEWAY_TOKEN` / `MESH_ORIGIN_TOKEN`, minimum 16 characters) serves read-only `GET`/`HEAD` requests across a fixed 10-route allowlist (`/api/mesh`, `/api/state`, `/api/details`, `/api/plugins`, `/api/shell/sessions`, `/api/blob`, `/api/processes`, `/api/probe`, `/api/net`, `/api/links`) with a sanitized `/api/state` projection that strips `mesh_config`.
- **Signed self-update with A/B rollback (`src/update.rs`):** Managed nodes (`~/.dialtone/bin`) detect newer releases from peer beats or GitHub releases, verify `dialtone-release.json` (`dialtone.release.v1`) against `dialtone-release.json.sig` with the embedded Ed25519 release public key, fetch matching binaries peer-first over `iroh-blobs` or over HTTPS from GitHub, swap atomically while preserving `dialtone.prev`, and roll back automatically if the startup health trial fails. Unmanaged binaries outside `<state_dir>/bin` never self-update, and `DIALTONE_AUTO_UPDATE=0` disables auto-update on managed nodes.

## 3. Go Developer CLI (`cli/` + `dialtone.json`)

The Go CLI in [`cli/cmd/dialtone`](cli/cmd/dialtone/main.go) wraps the Rust mesh runtime in [`src/`](src/main.rs), `xtask`, and the Python installer fixture tests. The root [`dialtone.json`](dialtone.json) manifest defines the repo name, runtime language (`rust`), runtime path (`.`), CLI and runtime versions, and protocol version.

Build the Go CLI binary from the repository root:

```sh
go -C cli build -o ../dist/dialtone-cli ./cmd/dialtone
./dist/dialtone-cli --help
./dist/dialtone-cli version
```

Or run it directly with `go -C cli run ./cmd/dialtone <command>` (in the examples below, `./dist/dialtone-cli` invokes developer CLI commands, and `./dist/dialtone-cli runtime -- <action>` or an installed `dialtone` binary invokes mesh runtime commands):

```text
dialtone CLI (Go wrapper for the Rust dialtone runtime)

Usage:
  dialtone [--repo <dir>] <command> [flags]

Commands:
  build      Build host binaries for dialtone, logs, dialtone-agent (or Rust runtime) into dist/
  tag        Tag a release, cross-build all targets + SHA-256 checksums, and upload to GitHub
  test       Run xtask/Rust suite, Python installer tests, and Go CLI tests; log to logs/
  dev        Start the local Rust dialtone node on a loopback port and stop cleanly
  serve      Alias for dev
  deploy     Dry-run only deployment plan (makes no remote or hosted changes)
  auth       Check toolchains and ready a fresh local environment (no gh or uv)
  code       Package or serve the repository source tree for /code
  git        Read-only repository git status, branch, and recent commits
  api        Query a local loopback dialtone node HTTP API
  doctor     Diagnose local or remote node health, stuck updates, or tool PATH (doctor path)
  repair     Repair a stuck node self-update (log holders, supervisor restart, app relaunch)
  logs       Read redacted recent logs of desktop apps and CLI agents locally or via --node
  runtime    Invoke the built Rust dialtone binary directly
  version    Print CLI, runtime, and protocol versions from dialtone.json
  help       Show this help text
```

| Command | Description |
| --- | --- |
| `dialtone auth [--strict] [--json]` | Checks required toolchains (`go`, `cargo`, `rustc`, `git`, and optional `python3` via `PATH`, `~/.cargo/bin`, `%USERPROFILE%\.cargo\bin`, and `/usr/local/go/bin`), validates `dialtone.json`, and readies `dist/` and `logs/` without using `gh` or `uv`. |
| `dialtone build [all\|dialtone\|logs\|dialtone-agent\|runtime] [--out <dir>] [--agent-dir <dir>] [--agent-ref <ref>] [--profile release\|debug\|dist] [--json]` | Compiles host-platform (`GOOS`/`GOARCH`) Go binaries for `dialtone` (`dist/dialtone-cli-<goos>-<goarch>`), `logs` (`dist/dialtone-logs-<goos>-<goarch>`), and `dialtone-agent` (`dist/dialtone-agent-<goos>-<goarch>`) with `.sha256` files and `dist/build-manifest.json`. Pass `runtime` (or `--profile`) to build the Rust runtime with `cargo`. |
| `dialtone tag <version> [--dry-run] [--targets <list>] [--platforms <list>] [--out <dir>] [--github-repo <owner/repo>] [--agent-dir <dir>] [--agent-ref <ref>] [--json]` | Creates (or reuses) the git tag, cross-builds `dialtone`, `logs`, and `dialtone-agent` for `linux/amd64`, `linux/arm64`, `darwin/arm64`, and `darwin/amd64`, writes per-asset `.sha256` files and `checksums.txt`, and uploads all assets to the GitHub Release using `GITHUB_TOKEN` (never printed). Pass `--dry-run` to build and list assets locally without tagging or uploading. |
| `dialtone test [--only xtask,rust,installers,go,lint] [--json]` | Runs the `xtask` + Rust workspace suite (`cargo test --workspace`), Python installer fixture tests (`tests/installers.py`), and Go CLI tests (`go test ./...`), writing per-step logs and `state.json` under `logs/`. |
| `dialtone dev [--listen 127.0.0.1:0] [--state-dir <dir>] [--duration <dur>] [--once] [--no-build]` | Starts the Rust `dialtone` runtime locally on a loopback port with an isolated `DIALTONE_STATE_DIR` and live HUD reload (`DIALTONE_HUD_DIR=src/hud`), stopping cleanly on `SIGINT`/`SIGTERM`. |
| `dialtone serve [flags]` | Alias for `dialtone dev`. |
| `dialtone deploy [--json] [--dry-run]` | Dry-run only deployment planner. Verifies local `dist/` binaries and `.sha256` checksums and prints the plan without modifying any remote host, release, or hosted route. |
| `dialtone code [package\|serve] [--json] [--out <path>] [--listen <addr>] [--duration <dur>]` | Packages tracked source files into `dist/code.tar.gz` + `.sha256`, or serves `/code` and `/code/<file>` read-only on loopback HTTP. |
| `dialtone git [status\|branch\|log\|diff]` | Read-only repository git inspection. |
| `dialtone api [--addr http://127.0.0.1:8788] [--path /api/boot-status] [--timeout 5s]` | Queries a local loopback Dialtone node HTTP API. |
| `dialtone doctor [--node <name>] [--json]` | Checks node process, update state, and peer visibility locally or over `dialtone exec`, suggesting `dialtone repair update` when an update is stuck. |
| `dialtone doctor path [--fix] [--dry-run] [--json]` | Reports known tool folders that exist on disk but are missing from User PATH and process PATH; on Windows, `--fix` backs up `HKCU\Environment` `Path` and appends missing folders as `REG_EXPAND_SZ` (`--dry-run` previews without changing anything). |
| `dialtone repair update [--node <name>] [--dry-run] [--json]` | Detects a stuck self-update, finds processes holding the supervisor log, stops only those log holders (protecting legacy `dialtone-task`, `dialtone-agent`, browsers, apps not holding the log, and the supervisor), verifies the restarted node and peers, and relaunches long-running apps detached without inherited handles. |
| `dialtone logs <app> [-n 50] [--follow] [--file <name>] [--node <name>]` | Reads recent redacted logs for desktop apps (`claude`, `antigravity`, `chatgpt`/`codex`, `grok-bot`), CLI/device tools (`claude-code`, `codex-cli`, `agy`, `gemini-cli`, `dialtone-agent`, `dialtone-node`, `adb`/`logcat`, `sim-serve`, `metaquest-robot`), and historical logs for deprecated `dialtone-task`, or lists resolved paths with `--list`. Built as the standalone `dialtone-logs` plugin (`cli/cmd/dialtone-logs`). |
| `dialtone runtime -- <args...>` | Invokes the built Rust `dialtone` runtime binary directly (from `dist/` or `target/`). |
| `dialtone version [--json]` | Prints CLI, runtime, and protocol versions from `dialtone.json`. |
| `dialtone help` | Prints Go CLI usage text. |

Typical local build and verification flow:

```sh
./dist/dialtone-cli auth
./dist/dialtone-cli build
./dist/dialtone-cli build runtime
./dist/dialtone-cli version
./dist/dialtone-cli deploy
./dist/dialtone-cli test
```

### Building and tagging releases (`build` and `tag`)

The Go CLI builds three host or cross-compiled Go targets with `CGO_ENABLED=0` and stages deterministic binaries plus `.sha256` checksums under `dist/`:

- `dialtone` (`cli/cmd/dialtone`) -> `dialtone-cli-<goos>-<goarch>[.exe]` (named `dialtone-cli-*` so it never collides with the Rust runtime `dialtone-*` release assets)
- `logs` (`cli/cmd/dialtone-logs`) -> `dialtone-logs-<goos>-<goarch>[.exe]`
- `dialtone-agent` (`https://github.com/timcash/dialtone-agent.git`) -> `dialtone-agent-<goos>-<goarch>[.exe]`

Because `dialtone-agent` lives in the separate `timcash/dialtone-agent` repository, `build` and `tag` fetch it via `git` into `dist/.cache/dialtone-agent` at a pinned default commit SHA (`149d7dc7fb06c8a43d2172a0eabd67ecd0f5c8cc` on `main`). Override the source with `--agent-ref` (`DIALTONE_AGENT_REF`), `--agent-repo` (`DIALTONE_AGENT_REPO`), or a local checkout via `--agent-dir` (`DIALTONE_AGENT_DIR`).

```sh
# Build all three Go targets for the current host platform into dist/
./dist/dialtone-cli build

# Build a single named target (dialtone, logs, or dialtone-agent)
./dist/dialtone-cli build logs
./dist/dialtone-cli build dialtone-agent --agent-ref main

# Build the Rust mesh runtime into dist/dialtone
./dist/dialtone-cli build runtime --profile release

# Preview a full cross-platform release build without tagging or uploading
./dist/dialtone-cli tag vX.Y.Z --dry-run

# Tag, cross-build (linux/amd64, linux/arm64, darwin/arm64, darwin/amd64),
# generate SHA-256 checksums, and upload all assets to the GitHub Release
GITHUB_TOKEN=... ./dist/dialtone-cli tag vX.Y.Z
```

### Repairing a stuck update

If a self-update leaves a node stopped (for example, `update.json` has a trial with zero starts or the supervisor log cannot be opened for append because an orphaned child process holds the log handle), inspect the plan first with `--dry-run` and then run the repair:

```sh
dialtone doctor --node <name>
dialtone repair update --node <name> --dry-run
dialtone repair update --node <name>
```

When `<name>` is a remote peer, the command runs on the target via `dialtone exec`. It uses Windows Restart Manager (`RmGetList`) on Windows and `/proc` or `lsof` on Linux/macOS to stop only the exact log-holding processes (never legacy `dialtone-task`, `dialtone-agent`, or the supervisor loop), waits for the supervisor or installed service to restart `dialtone`, verifies the version and peer visibility, and relaunches stopped long-running apps detached without handle inheritance while skipping one-shot helpers. Exit codes: `0` healthy or repaired, `1` repair failed, `2` stuck update detected during `--dry-run`.

## 4. Rust Runtime CLI (`dialtone runtime -- --help`)

Once built with `./dist/dialtone-cli build` (staged at `dist/dialtone`) or installed via `install.sh` / `install.ps1`, the Rust runtime exposes node, mesh, channel, log, blob, link, exec, probe, device, daemon, and plugin commands. Invoke it directly as `dialtone <action>` or through the Go CLI as `./dist/dialtone-cli runtime -- <action>`.

```text
usage: dialtone [action] [flags]

Single-binary Iroh 1.5 + Rust mesh control plane, local status HUD, blob store & daemon.
Running `dialtone` with no arguments boots in dependency order and prints the local Web HUD URL.

actions:
  up                       Start the node: HUD -> store -> Iroh QUIC -> mesh
  join <invite>            Join a channel with an invite from any member (dialtone-invite-v2:...),
                           install this binary and start the node at login (--once: only join)
  join <secret>            Unlock (or start) a channel with its secret
  channel create <name> [--allow task,shell,agent] Create a channel and sign its seq=1 manifest
  channel manifest [init|sign|show|allow <plugin>|deny <plugin>] Manage signed channel policy manifest
  secret                   Generate a new channel secret (dt-...)
  allowlist [list|add|remove] [<node_id>] Manage the allowlist in ~/.dialtone/config.json
  blob [share|pull] <arg>  Share a file or text as a blob, or pull a blob by ticket
  log [--channel <id>] [--follow] [--json] Read the encrypted channel-scoped log
  link export <name> --udp|--tcp <ip:port>    Offer a local source to peers over a direct link
  link import <node>/<name> --udp|--tcp <ip:port>  Open a peer's source and deliver it here
  link [list|close <id>]   Show links (path direct or relay, Rtt, packets), or close one
  invite [--ttl 24h]       Make an invite any node can join with until it expires (max 30d)
  daemon [install|status]  install: put this binary in ~/.dialtone/bin, register the login
                           service and start the node (a running one restarts into it)
  probe [--all]            Run one probe now: the gossip checks (MSH, NBR, BEAT; nodes run them
                           every 30s), and with --all the store, pulls, programs and security
                           (STO, PUL, PRC, SEC)
  exec [--node <peer>] [--shell auto|bash|powershell] [--] <cmd...>  Run a bash or PowerShell command on a node
  install <plugin> [--repo <owner/repo>] [--ticket <ticket>] [--file <path>] Install a blob-backed plugin
  plugin [list|share <name>|remove <name>] Manage installed plugins
  shell new <name> [--node <peer>] [--shell auto|bash|powershell] [--cwd <dir>] Start a persistent terminal session
  shell send <name> [--node <peer>] [--timeout 30s] [--] <cmd...> Run a bash/ps1 command in a running session
  shell capture <name> [--node <peer>] [--lines 100] Read scrollback output from a session
  shell ls [--node <peer>] [--json] List running terminal sessions
  shell attach <name> [--node <peer>] Attach interactively to a local or remote session
  shell interrupt <name> [--node <peer>] Interrupt/reset a running session in place (keeps scrollback)
  shell kill <name> [--node <peer>] Stop a running terminal session
  devices [--json]         List the devices connected to this machine (cameras, mics, keyboards, ...)
  status                   Print this node's NodeId and transport report
  <plugin> [args...]       Run an installed plugin binary from ~/.dialtone/plugins/<plugin>/
  version                  Print this binary's version (--version / -V)
  help                     Show this help

flags:
  --node <name>            Node name (default: saved config or hostname)
  --listen <addr>          HUD and API listen address (default: 127.0.0.1:8788)
  --api-token <token>      Explicit API bearer token for POST routes (default: ~/.dialtone/api-token)
  --gateway-listen <addr>  Optional read-only Bearer-authenticated origin listener (e.g. 127.0.0.1:8790)
  --gateway-token <token>  Bearer token (>= 16 chars) for --gateway-listen (or DIALTONE_GATEWAY_TOKEN / MESH_ORIGIN_TOKEN)
  --channel <name>         Channel name (default: dialtone)
  --secret <secret>        Channel secret (or set DIALTONE_SECRET)
  --ttl <duration>         TTL for 'dialtone invite' (e.g. 15m, 1h, 7d; default: 24h)
  --shell <shell>          Shell for 'dialtone exec' (auto, bash, powershell; aliases --bash, --powershell)
  --cwd <dir>              Working directory for 'dialtone exec'
  --timeout <duration>     Timeout for 'dialtone exec' / 'dialtone shell send' (e.g. 30s, 2m; default: 30s)
  --ticket <uri>           Blob ticket URI for 'dialtone install <plugin>'
  --repo <owner/repo>      GitHub plugin repo for 'dialtone install <plugin>' (e.g. timcash/dialtone-shell)
  --file <path>            Local blob path for 'dialtone install <plugin>'
  --lines <n>              Number of scrollback lines for 'dialtone shell capture' (default: 100)
  --addr <ip:port>         Direct address for 'dialtone allowlist add' (repeatable)
  --force                  Pull over QUIC even if the blob is already in the store
  --udp <ip:port>          'dialtone link': where the source sends (export) or packets go (import)
  --tcp <ip:port>          'dialtone link': the service to connect to (export) or listen on (import)
  --json                   Print JSON ('devices', 'invite', 'link list', 'exec')
  --once                   'up': boot, beat once and exit; 'join': only join, start nothing
  --all                    'dialtone probe': also test the store, pulls, programs and security

transport (the default: relays on, no public DNS or DHT, Tailscale addresses left out):
  --private-mesh           No relays: dial peers only at their direct addresses
  --relay-only             Advertise only the relay, no direct addresses
  --relay-url <url>        Use this Iroh relay instead of the public ones (repeatable)
  --quic-port <port>       Bind the QUIC endpoint to this UDP port
  --lan                    Also find peers on the local network (mDNS)
  --allow-tailnet          Also use Tailscale addresses
```

### Quick Start: Channels, Manifests, Logs, Gateway, and Mesh

Every node starts with a persistent Ed25519 identity (`~/.dialtone/iroh-secret-key`) in an isolated standby topic until it joins an encrypted channel (`Argon2id` key derivation + `XChaCha20-Poly1305` gossip envelopes). Channels can carry a creator-signed policy manifest (`dialtone.channel.manifest.v1`) and an encrypted channel log (`dialtone/channel-log/v1`).

```sh
# 1. Create a channel with a signed seq=1 manifest allowing plugins
dialtone channel create ops --allow shell,agent --json
dialtone channel manifest show --json

# 2. Boot the local node (HUD on http://127.0.0.1:8788, optional read-only gateway on 127.0.0.1:8790)
dialtone up --node node-alpha --gateway-listen 127.0.0.1:8790 --gateway-token '<at-least-16-chars>'

# 3. Create an expiring invite for another node to join
dialtone invite --ttl 24h

# 4. On node-beta, join with the invite and verify mesh health, logs, and hardware
dialtone join 'dialtone-invite-v2:...' --node node-beta
dialtone status
dialtone probe --all
dialtone log --json
dialtone devices --json
```

Common mesh operations once peers are joined:

```sh
# Run a one-shot command on a peer over QUIC (dialtone/exec/1)
dialtone exec --node node-beta --shell bash -- 'hostname && uname -a'

# Share and pull content-addressed blobs inside the channel (ChannelBlobsProtocol)
dialtone blob share ./example.bin
dialtone blob pull 'iroh-blobs://ticket/...'

# Tunnel a local TCP or UDP port directly over QUIC (dialtone/link/1)
dialtone link export dev --tcp 127.0.0.1:8080
dialtone link import node-beta/dev --tcp 127.0.0.1:18080
dialtone link list --json

# Register the OS login daemon (enables signed A/B self-updates inside ~/.dialtone/bin)
dialtone daemon install
dialtone daemon status
```

## 5. Test & Live Test Loop

Dialtone has two test loops: the **self-testing mesh loop** visible in the local HUD, and the **repository verification loop** driven by the Go CLI and `xtask`.

### Watch the live mesh test loop (HUD + Probes)

1. Start an isolated local node with live HUD reload:

   ```sh
   ./dist/dialtone-cli dev
   ```

2. Open the printed loopback URL (or `http://127.0.0.1:8788` when running `dialtone up`) in your browser, or inspect the local API through the Go CLI:

   ```sh
   ./dist/dialtone-cli api --path /api/boot-status
   ./dist/dialtone-cli api --path /api/channels
   ```

3. Every running node automatically runs a **Probe** every 30s (`MSH` mesh membership, `NBR` gossip neighbors, `BEAT` two-way beats) and publishes the result in its **Beat**. Trigger a full probe on demand (adding `STO`, `PUL`, `PRC`, and `SEC`):

   ```sh
   dialtone probe --all
   ```

### Run the automated repository test loop

```sh
./dist/dialtone-cli test                                     # Full local loop: xtask + cargo test, Python installer fixtures, Go CLI tests, logs/
./dist/dialtone-cli test --only lint                         # Leak gate, domain language check, rustfmt, clippy
./dist/dialtone-cli test --only go                           # Go CLI unit, README, and plugin example integration tests
./dist/dialtone-cli test --only installers                   # Offline install.sh / install.ps1 fixture tests (Python 3.10+)
./dialtone.sh test --here                                    # CI verify gate: lint, fmt, clippy, cargo test --workspace, release build
./dialtone.sh test --here --only suite -- --test e2e         # Live 3-node mesh, deploy, link, invite, and recovery suite
./dialtone.sh test --here --only scale --scale 20 --secs 30  # Live multi-node convergence and traffic budget loop
```

On Windows PowerShell, run `go -C cli run ./cmd/dialtone test` or `.\dialtone.ps1 test --here`.

## 6. Building plugins

Dialtone supports two plugin models without restarting the running `dialtone up` daemon (see [`docs/plugins-hot-load.md`](docs/plugins-hot-load.md) and [`src/plugin.rs`](src/plugin.rs)):

1. **Built-in protocol plugins** (`kind: "builtin-protocol"`), compiled into the Rust runtime and gated by verified installation in `~/.dialtone/plugins/<name>/manifest.json` (for example, `shell`).
2. **Standalone executable plugins** (`kind: "blob-binary"`), shipped as content-addressed binaries stored in `~/.dialtone/blobs`, staged under `~/.dialtone/plugins/<name>/`, SHA-256 verified on every call-time CLI dispatch (`dialtone <plugin> [args...]`), and isolated per channel via HKDF-SHA256 derived keys (`dialtone/plugin-key/v1/<plugin>`) and signed channel manifests (`dialtone.channel.manifest.v1`).

All plugin install, list, and channel-dispatch flows below are covered by automated Go CLI tests in [`cli/cmd/dialtone/plugin_examples_test.go`](cli/cmd/dialtone/plugin_examples_test.go) (`./dist/dialtone-cli test --only go`).

### Example 1: Built-in protocol plugin (`shell`)

The `shell` plugin provides cross-OS persistent `bash` and `powershell` sessions over Dialtone QUIC (`dialtone/shell/1`), replacing SSH + `tmux`.

**Directory layout**

- Repository source:
  - [`src/shell.rs`](src/shell.rs): QUIC protocol handler (`ALPN = b"dialtone/shell/1"`), `ShellHandler`, `ShellManager`, and `ShellRequest`/`ShellResponse`.
  - [`src/plugin.rs`](src/plugin.rs): `SHELL_PLUGIN_NAME = "shell"`, `builtin_plugin_bundle`, `install_builtin_plugin`, and `stage_plugin_binary`.
  - [`tests/plugin_shell.rs`](tests/plugin_shell.rs): local and two-node QUIC session integration tests.
- Installed state under `$DIALTONE_STATE_DIR` (default `~/.dialtone`):
  - `~/.dialtone/blobs/`: `iroh-blobs` content-addressed store holding the verified plugin bundle (or standalone binary from `timcash/dialtone-shell`).
  - `~/.dialtone/plugins/shell/manifest.json`: `dialtone.plugin.v1` manifest.

**Manifest and registration**

`dialtone install shell` stores the bundle in `~/.dialtone/blobs` and atomically writes `~/.dialtone/plugins/shell/manifest.json`:

```json
{
  "schema": "dialtone.plugin.v1",
  "name": "shell",
  "version": "<runtime-version>",
  "kind": "builtin-protocol",
  "description": "Cross-OS persistent terminal session manager over Dialtone QUIC (replaces SSH + tmux)",
  "protocols": ["dialtone/shell/1"],
  "blob_digest": "sha256:<64-hex>",
  "blake3_hash": "<64-hex>",
  "bytes": 412,
  "installed_at_unix": 1796000000
}
```

**Build and install through the `dialtone` CLI**

```sh
# 1. Build the Go CLI and Rust runtime (compiles src/shell.rs and src/plugin.rs into dist/dialtone)
go -C cli build -o ../dist/dialtone-cli ./cmd/dialtone
./dist/dialtone-cli build

# 2. Authorize the plugin in a channel manifest and install it
./dist/dialtone-cli runtime -- channel create ops --allow shell,agent --json
./dist/dialtone-cli runtime -- install shell --json
./dist/dialtone-cli runtime -- plugin list --json

# Or install a standalone shell binary from its repo or peer blob ticket:
# ./dist/dialtone-cli runtime -- install shell --repo timcash/dialtone-shell
# ./dist/dialtone-cli runtime -- install shell --ticket 'iroh-blobs://ticket/...'

# 3. Share the installed plugin to peers over iroh-blobs
./dist/dialtone-cli runtime -- plugin share shell
```

**How `shell` joins a channel and protocol on the mesh**

- The running node registers `ALPN = b"dialtone/shell/1"` on its Iroh QUIC `Router` (`src/main.rs`, `src/shell.rs`).
- Every inbound `dialtone/shell/1` request is checked against three gates: (1) channel peer allowlist / membership, (2) verified local `shell` installation (`is_plugin_installed_and_verified`), and (3) fail-closed channel policy enforcement from `~/.dialtone/channels/<channel_id>/manifest.json` (`allowed_plugins` must contain `"shell"`, managed via `dialtone channel manifest allow shell` or `dialtone channel manifest deny shell`).
- Once installed on a peer, open and drive persistent sessions over QUIC:

```sh
./dist/dialtone-cli runtime -- shell new work --node node-beta
./dist/dialtone-cli runtime -- shell send work --node node-beta -- 'pwd && uname -a'
./dist/dialtone-cli runtime -- shell capture work --node node-beta --lines 50
./dist/dialtone-cli runtime -- shell ls --node node-beta --json
./dist/dialtone-cli runtime -- shell interrupt work --node node-beta
./dist/dialtone-cli runtime -- shell attach work --node node-beta
./dist/dialtone-cli runtime -- shell kill work --node node-beta
```

### Example 2: Standalone executable plugin (`task`, deprecated Dec 6 2026)

> **Deprecated (Dec 6 2026):** The `dialtone-task` plugin (`timcash/dialtone-task`, protocol `dialtone/task/1`) and old task-runner workflow were deprecated and disabled on all nodes on Dec 6 2026. The layout and manifest format below are retained as a historical reference for standalone `blob-binary` plugins (active standalone plugins include `dialtone-logs` and `dialtone-agent`).

Standalone `blob-binary` plugins compile to their own executable binary (`dialtone-<name>` / `dialtone-<name>.exe`) and plug into Dialtone via call-time CLI dispatch, SHA-256 verification, and per-channel derived keys. Historically, `task` (`timcash/dialtone-task`, protocol `dialtone/task/1`) used the following layout:

**Directory layout**

- Core host integration in this repository:
  - [`src/plugin.rs`](src/plugin.rs): `install_plugin_from_file_with_repo`, `stage_plugin_binary`, `resolve_plugin_binary`, `build_plugin_command`, and `dispatch_plugin`.
  - [`src/channel_manifest.rs`](src/channel_manifest.rs): `dialtone.channel.manifest.v1` signing and fail-closed `check_plugin_allowed`.
  - [`tests/plugin_dispatch.rs`](tests/plugin_dispatch.rs) and [`tests/channel_manifest.rs`](tests/channel_manifest.rs): call-time dispatch, tamper refusal, secret scrubbing, and channel policy enforcement tests.
- Installed state under `$DIALTONE_STATE_DIR` (default `~/.dialtone`):
  - `~/.dialtone/plugins/task/manifest.json`: `dialtone.plugin.v1` manifest.
  - `~/.dialtone/plugins/task/bin/dialtone-task-<short12>` (staged automatically by `dialtone install task --file <path>`) or `~/.dialtone/plugins/task/dialtone-task` (referenced by `entrypoint`).
  - `~/.dialtone/channels/<channel_id>/data/task/`: channel-scoped plugin data directory (`state.redb`, `config.json`, `blobs/`).

**Manifest and registration**

You can register a standalone binary in two ways:

1. **Via `dialtone install`** (recommended for local builds, repos, and peer tickets): imports the binary into `~/.dialtone/blobs`, writes `manifest.json`, and stages the verified executable into `~/.dialtone/plugins/<name>/bin/dialtone-<name>-<short12>`.
2. **Via the plugin's `write-manifest` subcommand** (used when replacing a fixed-path binary such as `~/.dialtone/plugins/task/dialtone-task` in place): computes SHA-256, BLAKE3, and byte length and writes `manifest.json` atomically:

```sh
~/.dialtone/plugins/task/dialtone-task write-manifest --binary ~/.dialtone/plugins/task/dialtone-task
```

Example `dialtone.plugin.v1` manifest for `task` (see [`docs/plugins-hot-load.md`](docs/plugins-hot-load.md)):

```json
{
  "schema": "dialtone.plugin.v1",
  "name": "task",
  "version": "<plugin-version>",
  "kind": "blob-binary",
  "description": "Shared CRDT task tracker over Dialtone mesh",
  "protocols": ["dialtone/task/1"],
  "blob_digest": "sha256:<64-hex>",
  "blake3_hash": "<64-hex>",
  "bytes": 13919056,
  "entrypoint": "dialtone-task",
  "installed_at_unix": 1796000000
}
```

**Build and install through the `dialtone` CLI**

```sh
# 1. Build the Dialtone runtime
./dist/dialtone-cli build

# 2. Authorize `task` in the active channel manifest (creator admin node)
./dist/dialtone-cli runtime -- channel manifest allow task --json

# 3. Install a locally built plugin binary (or use --repo timcash/dialtone-task / --ticket <uri>)
./dist/dialtone-cli runtime -- install task --file /path/to/dialtone-task --json
./dist/dialtone-cli runtime -- plugin list --json

# 4. Run the plugin through call-time CLI dispatch (SHA-256 verified before exec)
./dist/dialtone-cli runtime -- task status
```

**How `task` joins a channel and mesh protocol**

- Before executing the binary, `dispatch_plugin` (`src/plugin.rs`) verifies the binary's SHA-256 digest and byte size against `manifest.json`, checks `allowed_plugins` in the channel's signed `manifest.json`, strips raw node secrets (`DIALTONE_SECRET`, `DIALTONE_SECRET_KEY`, `DIALTONE_GATEWAY_TOKEN`, `MESH_ORIGIN_TOKEN`), and injects safe context variables:
  - `DIALTONE_HOME` / `DIALTONE_STATE_DIR`: resolved Dialtone state directory.
  - `DIALTONE_API`: local loopback daemon API URL (default `http://127.0.0.1:8788`).
  - `DIALTONE_NODE`, `DIALTONE_PLUGIN_NAME`, `DIALTONE_PLUGIN_DIR`.
  - `DIALTONE_CHANNEL_ID`: active channel fingerprint (`ch-<12 hex>`).
  - `DIALTONE_CHANNEL_PLUGIN_KEY`: 32-byte hex key derived via HKDF-SHA256 with label `dialtone/plugin-key/v1/task`. `dialtone-task` derives its `dialtone/task/1` CRDT gossip topic from this key via `blake3::derive_key("dialtone-task/mesh/v1", plugin_key)`.
  - `DIALTONE_CHANNEL_DATA_DIR`: `$DIALTONE_STATE_DIR/channels/<channel_id>/data/task`.
- The plugin discovers live mesh peers from `GET $DIALTONE_API/api/mesh` and `GET $DIALTONE_API/api/channels`, and appends signed audit entries via `POST $DIALTONE_API/api/channel/log` using the bearer token in `$DIALTONE_HOME/api-token` (readable with `dialtone log --channel <channel_id>`).

### Example 3: Daemon-managed worker plugin (`agent`)

Plugins that run as long-lived background workers, such as `agent` (`timcash/dialtone-agent`), follow the same `blob-binary` packaging and channel policy rules, and can also be supervised per channel by the Dialtone daemon.

**Directory layout**

- `~/.dialtone/plugins/agent/manifest.json`: `dialtone.plugin.v1` manifest (`kind: "blob-binary"`).
- `~/.dialtone/plugins/agent/dialtone-agent` (or staged `bin/dialtone-agent-<short12>`).
- `~/.dialtone/channels/<channel_id>/data/agent/`: per-channel state and isolated task workspaces (`DIALTONE_CHANNEL_DATA_DIR`).

**Manifest, build, and install through the `dialtone` CLI**

```sh
# 1. Build the Dialtone runtime and allow `agent` in the channel manifest
./dist/dialtone-cli build
./dist/dialtone-cli runtime -- channel manifest allow agent --json

# 2. Install the plugin binary via local build, repo, or peer ticket
./dist/dialtone-cli runtime -- install agent --file /path/to/dialtone-agent --json
./dist/dialtone-cli runtime -- plugin list --json

# If updating a fixed-path binary directly on disk, refresh its manifest:
~/.dialtone/plugins/agent/dialtone-agent write-manifest --binary ~/.dialtone/plugins/agent/dialtone-agent

# 3. Invoke via call-time dispatch
./dist/dialtone-cli runtime -- agent status
```

**How `agent` joins a channel and coordinates with the daemon**

- `dialtone` injects `DIALTONE_CHANNEL_ID`, `DIALTONE_CHANNEL_PLUGIN_KEY` (derived via HKDF-SHA256 `dialtone/plugin-key/v1/agent`), and `DIALTONE_CHANNEL_DATA_DIR`.
- The plugin queries `GET $DIALTONE_API/api/channels` (see [`docs/api-channels.md`](docs/api-channels.md)) to inspect joined channels and verify `manifest.signature_valid` (historically also reading `plugins.task.rpc_addr` before `dialtone-task` was deprecated on Dec 6 2026).
- To have the `dialtone up` daemon supervise plugins per joined channel automatically, add `"managed_plugins": ["agent"]` to `~/.dialtone/config.json` (`task` was deprecated and disabled on all nodes on Dec 6 2026). Start and supervision are enforced fail-closed against `manifest.json`: if a higher-`seq` signed manifest denies `agent`, the daemon stops it immediately.

## 7. Architecture & Domain Language

Every concept in Dialtone has **one word** across CLI, code, API, HUD, and docs (`./dist/dialtone-cli test --only lint` rejects banned synonyms in `src/`):

| Word | Meaning |
| --- | --- |
| **Node** | One running `dialtone` binary identified by its persistent Ed25519 **Key** (`NodeId`). |
| **Channel** | A named encrypted gossip room unlocked by a **Secret** (`dt-...`) or joined via an expiring **Invite**, optionally governed by a signed policy manifest (`dialtone.channel.manifest.v1`). |
| **Mesh** | All **Peers** (other nodes in the channel) permitted by the **Allowlist**. |
| **Beat** | Compact signed status message gossiped periodically (stats, neighbor Rtt, probe checks, release version). |
| **Blob** | Immutable bytes named by a `sha256` **Digest** in the local **Store**, shared by **Ticket** and gated by `ChannelBlobsProtocol`. |
| **Program** | An executable **Blob** staged and run as a supervised **Process** (or rolled out by **Deploy**). |
| **Plugin** | A verified **Blob**-backed extension (`builtin-protocol` or `blob-binary`), installed via `dialtone install` and dispatched via `dialtone <plugin>`. |
| **Session** | A persistent cross-OS terminal (`bash` or `powershell`) managed over QUIC (`dialtone/shell/1`) by the `shell` plugin. |
| **Link** | A direct QUIC UDP/TCP tunnel exported by one node and imported by another (`dialtone/link/1`). |
| **Probe** | A node testing itself and the live mesh (`MSH`, `NBR`, `BEAT`; `--all` adds `STO`, `PUL`, `PRC`, `SEC`). |
| **Daemon** | The OS login service (`launchd`, `systemd --user`, Scheduled Task) that restarts the node on boot or crash and enables signed A/B self-updates. |
| **HUD** | The node's local web UI and bearer-authenticated HTTP **API** on `127.0.0.1:8788` (plus optional read-only `--gateway-listen` origin listener). |

## 8. Docs

- [`docs/install.md`](docs/install.md) - Supported platforms, SHA-256 verification, PATH setup, manual downloads, source builds, and installer tests
- [`docs/guide.md`](docs/guide.md) - User guide, quick start, HUD controls, HTTP API reference, environment variables, and `./dialtone.sh` tasks
- [`docs/plugins.md`](docs/plugins.md) - Blob-backed plugins and cross-OS persistent terminal sessions (`dialtone shell`)
- [`docs/plugins-hot-load.md`](docs/plugins-hot-load.md) - Call-time CLI plugin dispatch, `dialtone.plugin.v1` manifest schema, and zero-restart hot updates
- [`docs/api-channels.md`](docs/api-channels.md) - Channel HTTP API contract (`GET /api/channels`, `/api/channel/manifest`, `/api/channel/log`, `managed_plugins`)
- [`docs/MIGRATION-metal-channel-scope.md`](docs/MIGRATION-metal-channel-scope.md) - Historical channel-scoped plugin migration runbook (pre-dates the Dec 6 2026 deprecation of `dialtone-task`)
