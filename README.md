# Dialtone

Dialtone is a single-binary **Iroh 1.5 + Rust** peer-to-peer mesh control plane, local status HUD, content-addressed `iroh-blobs` store, process supervisor, and plugin host, wrapped by a **Go developer CLI** (`cli/` + `dialtone.json`).

Current versions live in [`Cargo.toml`](Cargo.toml) and [`dialtone.json`](dialtone.json) (inspect them with `dialtone --version` or `./dist/dialtone-cli version`).

## Development Principles

1. All prompts and tasks that are part of the business system must be formed in a quantifiable test loop, such as maintaining latency below 40 milliseconds.
2. All code must be testable through a `dialtone <plugin> test` command.
3. All software must be written inside a scaffold similar to `timcash/template`.
4. All code must be accessible and executable through a `dialtone` plugin command.
5. If a needed command does not exist, report back and ask to build it.
6. The overall goal is the minimum set of tests that run as fast as possible while still validating the system's stated goal.

## 1. Install

Install the latest GitHub release via the release install scripts (resolves `releases/latest`, binary only, SHA-256 verified, placed in `~/.local/bin` or `$HOME\.local\bin` on Windows without editing `PATH` or starting a node). Pin a release tag with `--version` / `-Version` or `DIALTONE_VERSION`, or change the target folder with `--install-dir` / `-InstallDir` or `DIALTONE_INSTALL_DIR`. You can also build directly from this repository using the Go CLI in [Section 3](#3-go-developer-cli-cli--dialtonejson).

Linux / macOS ([`install.sh`](install.sh)):

```sh
sh -c 's=$(curl -fsSL https://dialtone.earth/install.sh) && eval "$s"'
```

Windows PowerShell ([`install.ps1`](install.ps1)):

```powershell
$s = curl.exe -fsSL https://dialtone.earth/install.ps1 | Out-String; if ($LASTEXITCODE) { throw 'install.ps1 download failed' }; iex $s
```

See [`docs/install.md`](docs/install.md) for supported platforms, version pinning, manual SHA-256 verification, and source builds.

## 2. Capabilities

Every capability below corresponds directly to code in `src/` and `cli/`:

- **Go developer CLI (`cli/` + `dialtone.json`):** Drives builds, release tagging, tests, local HUD dev, and node doctor/repair via `build`, `tag`, `test`, `dev`, `doctor`, `repair`, `version`, and `help`, staging SHA-256 verified builds in `dist/` and structured run logs in `logs/`.
- **Encrypted Iroh 1.5 QUIC mesh (`src/node.rs`, `src/mesh.rs`, `src/actors.rs`, `src/wire.rs`, `src/fetch.rs`):** Persistent Ed25519 node identity (`~/.dialtone/iroh-secret-key`), Argon2id + XChaCha20-Poly1305 encrypted gossip envelopes, compact postcard beats, on-demand peer detail fetch (`dialtone/fetch/1`), peer allowlist management (`dialtone channel allowlist`), expiring join invites (`dialtone/join/1`, `dialtone invite` / `dialtone join`), LAN-first mDNS (`--lan`), private mesh (`--private-mesh`), relay-only (`--relay-only`), custom relays (`--relay-url`), and optional tailnet addresses (`--allow-tailnet`).
- **Channels & signed channel manifests (`src/channel_manifest.rs`, `docs/api-channels.md`):** Per-channel directories under `~/.dialtone/channels/<channel_id>/` governed by creator-signed Ed25519 policy manifests (`dialtone.channel.manifest.v1`, monotonic `seq`, `allowed_plugins`). Manifests propagate over gossip and are enforced fail-closed across `dialtone plugin install`, call-time plugin dispatch, `ShellHandler`, and daemon-managed plugins, exposed via `dialtone channel create`, `dialtone channel manifest`, `dialtone channel secret`, `dialtone channel allowlist`, `GET /api/channels`, and `GET`/`POST /api/channel/manifest`.
- **Encrypted channel log (`src/channel_log.rs`):** Built-in channel-scoped append-only CRDT log (`dialtone channel log`, `GET`/`POST /api/channel/log`). Entries are signed with the author's Ed25519 key, encrypted with an HKDF-SHA256 channel log key (`dialtone/channel-log/v1`) using XChaCha20-Poly1305, redacted for secrets and tokens before storage, and synced over a dedicated channel log gossip topic.
- **Hot-loadable plugins (`src/plugin.rs`, `src/shell.rs`):** Zero-restart `builtin-protocol` plugins (`shell` over `dialtone/shell/1`, providing persistent cross-OS `bash` and `powershell` sessions that replace SSH + `tmux`) and standalone `blob-binary` plugins (`agent` from `timcash/dialtone-agent`, `logs` from `cli/cmd/dialtone-logs`, and custom plugins following the template in [Section 6](#6-building-plugins--plugin-template)). Call-time CLI dispatch (`dialtone <plugin> [args...]`) verifies SHA-256 digests before exec, strips raw node secrets, and injects per-channel HKDF-SHA256 derived keys (`dialtone/plugin-key/v1/<plugin>`).
- **Channel-scoped blob store & large-file streaming (`src/blob.rs`):** Content-addressed `iroh-blobs` store (`dialtone blob share|pull`) protected by `ChannelBlobsProtocol` membership ACLs, with streamed file import/pull supporting multi-megabyte (>= 8 MB) binaries without JSON buffering limits.
- **Direct QUIC links, remote exec, probes & OS daemon (`src/link.rs`, `src/exec.rs`, `src/devices.rs`, `src/probe.rs`, `src/supervisor.rs`, `src/deploy.rs`, `src/service.rs`):** Direct peer-to-peer UDP/TCP tunnels (`dialtone/link/1`, `dialtone link export|import|list|close`), remote bash/PowerShell command execution (`dialtone/exec/1`, `dialtone exec`), OS hardware inventory API (`/api/devices`), periodic 30s self-testing probes (`MSH`, `NBR`, `BEAT`; `dialtone probe --all` adds `STO`, `PUL`, `PRC`, `SEC`), supervised blob processes, and OS login service registration (`dialtone daemon install|status` for `launchd`, `systemd --user`, and Windows Scheduled Task).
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

Or run it directly with `go -C cli run ./cmd/dialtone <command>` (in the examples below, `./dist/dialtone-cli` invokes repository dev/release commands, and `dialtone <action>` or `./dist/dialtone <action>` invokes the installed Rust mesh runtime):

```text
dialtone CLI (Go dev/release CLI for the dialtone repository)

Usage:
  dialtone [--repo <dir>] <command> [flags]

Commands:
  build      Build host binaries for dialtone, logs, dialtone-agent (or Rust runtime) into dist/
  tag        Tag a release, cross-build all targets + SHA-256 checksums, and upload to GitHub
  test       Run xtask/Rust suite, Python installer tests, and Go CLI tests; log to logs/
  dev        Start the local Rust dialtone node on a loopback port and stop cleanly
  doctor     Diagnose local or remote node health, stuck updates, or tool PATH (doctor path)
  repair     Repair a stuck node self-update (log holders, supervisor restart, app relaunch)
  version    Print CLI, runtime, and protocol versions from dialtone.json
  help       Show this help text
```

| Command | Description |
| --- | --- |
| `./dist/dialtone-cli build [all\|dialtone\|logs\|dialtone-agent\|runtime] [--out <dir>] [--agent-dir <dir>] [--agent-ref <ref>] [--profile release\|debug\|dist] [--json]` | Compiles host-platform (`GOOS`/`GOARCH`) Go binaries for `dialtone` (`dist/dialtone-cli-<goos>-<goarch>`), `logs` (`dist/dialtone-logs-<goos>-<goarch>`), and `dialtone-agent` (`dist/dialtone-agent-<goos>-<goarch>`) with `.sha256` files and `dist/build-manifest.json`. Pass `runtime` (or `--profile`) to build the Rust runtime with `cargo`. |
| `./dist/dialtone-cli tag <version> [--dry-run] [--targets <list>] [--platforms <list>] [--out <dir>] [--github-repo <owner/repo>] [--agent-dir <dir>] [--agent-ref <ref>] [--json]` | Creates (or reuses) the git tag, cross-builds `dialtone`, `logs`, and `dialtone-agent` for `linux/amd64`, `linux/arm64`, `darwin/arm64`, and `darwin/amd64`, writes per-asset `.sha256` files and `checksums.txt`, and uploads all assets to the GitHub Release using `GITHUB_TOKEN` (never printed). Pass `--dry-run` to build and list assets locally without tagging or uploading. |
| `./dist/dialtone-cli test [--only xtask,rust,installers,go,lint] [--json]` | Runs the `xtask` + Rust workspace suite (`cargo test --workspace`), Python installer fixture tests (`tests/installers.py`), and Go CLI tests (`go test ./...`), writing per-step logs and `state.json` under `logs/`. |
| `./dist/dialtone-cli dev [--listen 127.0.0.1:0] [--state-dir <dir>] [--duration <dur>] [--once] [--no-build]` | Starts the Rust `dialtone` runtime locally on a loopback port with an isolated `DIALTONE_STATE_DIR` and live HUD reload (`DIALTONE_HUD_DIR=src/hud`), stopping cleanly on `SIGINT`/`SIGTERM`. |
| `./dist/dialtone-cli doctor [--node <name>] [--json]` | Checks node process, update state, and peer visibility locally or over `dialtone exec`, suggesting `./dist/dialtone-cli repair update` when an update is stuck. |
| `./dist/dialtone-cli doctor path [--fix] [--dry-run] [--json]` | Reports known tool folders that exist on disk but are missing from User PATH and process PATH; on Windows, `--fix` backs up `HKCU\Environment` `Path` and appends missing folders as `REG_EXPAND_SZ` (`--dry-run` previews without changing anything). |
| `./dist/dialtone-cli repair update [--node <name>] [--dry-run] [--json]` | Detects a stuck self-update, finds processes holding the supervisor log, stops only those log holders (protecting active agent processes, browsers, apps not holding the log, and the supervisor), verifies the restarted node and peers, and relaunches long-running apps detached without inherited handles. |
| `./dist/dialtone-cli version [--json]` | Prints CLI, runtime, and protocol versions from `dialtone.json`. |
| `./dist/dialtone-cli help` | Prints Go CLI usage text. |

Typical local build and verification flow:

```sh
./dist/dialtone-cli build
./dist/dialtone-cli build runtime
./dist/dialtone-cli version
./dist/dialtone-cli test
```

### Building and tagging releases (`build` and `tag`)

The Go CLI builds three host or cross-compiled Go targets with `CGO_ENABLED=0` and stages deterministic binaries plus `.sha256` checksums under `dist/`:

- `dialtone` (`cli/cmd/dialtone`) -> `dialtone-cli-<goos>-<goarch>[.exe]` (named `dialtone-cli-*` so it never collides with the Rust runtime `dialtone-*` release assets)
- `logs` (`cli/cmd/dialtone-logs`) -> `dialtone-logs-<goos>-<goarch>[.exe]`
- `dialtone-agent` (`https://github.com/timcash/dialtone-agent.git`) -> `dialtone-agent-<goos>-<goarch>[.exe]`

Because `dialtone-agent` lives in the separate `timcash/dialtone-agent` repository, `build` and `tag` fetch it via `git` into `dist/.cache/dialtone-agent` at a pinned default commit SHA (`64b6c5ee7be2ee9ed951dbcaf93b6ba7d98298a9` on `main`, the merged logging work). Override the source with `--agent-ref` (`DIALTONE_AGENT_REF`), `--agent-repo` (`DIALTONE_AGENT_REPO`), or a local checkout via `--agent-dir` (`DIALTONE_AGENT_DIR`).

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

If a self-update leaves a node stopped (for example, `update.json` has a trial with zero starts or the supervisor log cannot be opened for append because an orphaned child process holds the log handle), inspect the plan first with `--dry-run` and then run the repair via the Go CLI:

```sh
./dist/dialtone-cli doctor --node <name>
./dist/dialtone-cli repair update --node <name> --dry-run
./dist/dialtone-cli repair update --node <name>
```

When `<name>` is a remote peer, the command runs on the target via `dialtone exec`. It uses Windows Restart Manager (`RmGetList`) on Windows and `/proc` or `lsof` on Linux/macOS to stop only the exact log-holding processes (never active agent processes or the supervisor loop), waits for the supervisor or installed service to restart `dialtone`, verifies the version and peer visibility, and relaunches stopped long-running apps detached without handle inheritance while skipping one-shot helpers. Exit codes: `0` healthy or repaired, `1` repair failed, `2` stuck update detected during `--dry-run`.

## 4. Rust Runtime CLI (`dialtone --help`)

Once built with `./dist/dialtone-cli build runtime` (staged at `dist/dialtone`) or installed via `install.sh` / `install.ps1`, the Rust runtime exposes node, mesh, channel, blob, link, exec, probe, daemon, shell, and plugin commands.

```text
usage: dialtone [action] [flags]

Single-binary Iroh 1.5 + Rust mesh control plane, local status HUD, blob store & daemon.
Running `dialtone` with no arguments boots in dependency order and prints the local Web HUD URL.

actions:
  up                       Start the node: HUD -> store -> Iroh QUIC -> mesh
  join <invite>            Join a channel with an invite from any member (dialtone-invite-v2:...),
                           install this binary and start the node at login (--once: only join)
  join <secret>            Unlock (or start) a channel with its secret
  channel create <name> [--allow shell,agent,logs] Create a channel and sign its seq=1 manifest
  channel manifest [init|sign|show|allow <plugin>|deny <plugin>] Manage signed channel policy manifest
  channel secret           Generate a new channel secret (dt-...)
  channel allowlist [list|add|remove] [<node_id>] Manage the peer allowlist in ~/.dialtone/config.json
  channel log [--channel <id>] [--follow] [--json] Read the encrypted channel-scoped log
  blob [share|pull] <arg>  Share a file or text as a blob, or pull a blob by ticket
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
  plugin [list|install <name>|share <name>|remove <name>] Manage and install blob-backed plugins
  shell new <name> [--node <peer>] [--shell auto|bash|powershell] [--cwd <dir>] Start a persistent terminal session
  shell send <name> [--node <peer>] [--timeout 30s] [--] <cmd...> Run a bash/ps1 command in a running session
  shell capture <name> [--node <peer>] [--lines 100] Read scrollback output from a session
  shell ls [--node <peer>] [--json] List running terminal sessions
  shell attach <name> [--node <peer>] Attach interactively to a local or remote session
  shell interrupt <name> [--node <peer>] Interrupt/reset a running session in place (keeps scrollback)
  shell kill <name> [--node <peer>] Stop a running terminal session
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
  --timeout <duration>     Timeout for 'dialtone exec' (optional, no limit by default) / 'dialtone shell send' (default: 30s)
  --ticket <uri>           Blob ticket URI for 'dialtone plugin install <plugin>'
  --repo <owner/repo>      GitHub plugin repo for 'dialtone plugin install <plugin>' (e.g. timcash/dialtone-shell)
  --file <path>            Local blob path for 'dialtone plugin install <plugin>'
  --lines <n>              Number of scrollback lines for 'dialtone shell capture' (default: 100)
  --addr <ip:port>         Direct address for 'dialtone channel allowlist add' (repeatable)
  --force                  Pull over QUIC even if the blob is already in the store
  --udp <ip:port>          'dialtone link': where the source sends (export) or packets go (import)
  --tcp <ip:port>          'dialtone link': the service to connect to (export) or listen on (import)
  --json                   Print JSON ('invite', 'link list', 'exec', 'plugin', 'channel')
  --once                   'up': boot, beat once and exit; 'join': only join, start nothing
  --all                    'dialtone probe': also test the store, pulls, programs and security

transport (the default: relays on, no public DNS or DHT, Tailscale addresses left out):
  --private-mesh           No relays: dial peers only at their direct addresses
  --relay-only             Advertise only the relay, no direct addresses
  --relay-url <url>        Use this Iroh relay instead of the public ones (repeatable)
  --quic-port <port>       Bind the QUIC endpoint to this UDP port
  --lan                    Also find peers on the local network (mDNS)
  --allow-tailnet          Also use Tailscale addresses
  DIALTONE_PROXY_FROM_ENV=1  Opt-in Iroh relay proxy from env + OS CA trust (keeps TLS verification on; requires CONNECT + WebSocket upgrade to /relay)
```

### Quick Start & CLI Examples

Every node starts with a persistent Ed25519 identity (`~/.dialtone/iroh-secret-key`) in an isolated standby topic until it joins an encrypted channel (`Argon2id` key derivation + `XChaCha20-Poly1305` gossip envelopes). Channels can carry a creator-signed policy manifest (`dialtone.channel.manifest.v1`) and an encrypted channel log (`dialtone/channel-log/v1`).

```sh
# 1. Create a channel with a signed seq=1 manifest allowing plugins
dialtone channel create ops --allow shell,agent,logs --json
dialtone channel manifest show --json

# 2. Boot the local node (HUD on http://127.0.0.1:8788, optional read-only gateway on 127.0.0.1:8790)
dialtone up --node node-alpha --gateway-listen 127.0.0.1:8790 --gateway-token '<at-least-16-chars>'

# 3. Create an expiring invite for another node to join
dialtone invite --ttl 24h

# 4. On node-beta, join with the invite and verify mesh health and channel logs
dialtone join 'dialtone-invite-v2:...' --node node-beta
dialtone status
dialtone probe --all
dialtone channel log --json
```

Common mesh operations once peers are joined:

```sh
# Run a one-shot command on a peer over QUIC (dialtone/exec/1)
dialtone exec --node node-beta --shell bash -- 'hostname && uname -a'

# Open and drive a persistent cross-OS terminal session over QUIC (dialtone/shell/1)
dialtone shell new work --node node-beta
dialtone shell send work --node node-beta -- 'pwd && uname -a'
dialtone shell capture work --node node-beta --lines 50
dialtone shell ls --node node-beta --json
dialtone shell kill work --node node-beta

# Share and pull content-addressed blobs inside the channel (ChannelBlobsProtocol)
dialtone blob share ./example.bin
dialtone blob pull 'iroh-blobs://ticket/...'

# Tunnel a local TCP or UDP port directly over QUIC (dialtone/link/1)
dialtone link export dev --tcp 127.0.0.1:8080
dialtone link import node-beta/dev --tcp 127.0.0.1:18080
dialtone link list --json

# Dispatch, monitor, and inject messages into live LLM agents via the agent plugin
dialtone agent claude --prompt "summarize git status" --system-prompt "Be terse." --effort high --dry-run
dialtone agent ps --node all --json
dialtone agent inspect <run-id> --json
dialtone agent inject <run-id> "give me a quick status update"
dialtone agent test --json
dialtone agent doctor --json

# Inventory, pull on demand, query, and store redacted logs as blobs via the logs plugin
dialtone logs inventory
dialtone logs discover --node node-beta
dialtone logs agent --since 20m
dialtone logs store --since 20m --include-os --dry-run --json
dialtone logs capture --apps claude --dry-run
dialtone logs query --since 2h --limit 20 --json
dialtone logs query --node node-beta --app agy --grep timeout -i --since 2h --until 10m
dialtone logs query --run <run-id>
dialtone logs test --json

# Scaffold and audit plugins via template, or run 6-stage RSI optimization via loop
dialtone template new sensor --dir ~/dialtone-sensor --runtime rust
dialtone template check ~/dialtone-sensor
dialtone loop init opt1 --plugin logs --repo ~/dialtone --metric "p95_ms<=200" --dry-run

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

2. Open the printed loopback URL (or `http://127.0.0.1:8788` when running `dialtone up`) in your browser, or inspect the local API directly:

   ```sh
   curl -s http://127.0.0.1:8788/api/boot-status
   curl -s http://127.0.0.1:8788/api/channels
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
./dialtone.sh test --here --only suite -- --test e2e         # Live 3-node mesh, deploy, link, invite, and recovery integration tests
./dialtone.sh test --here --only scale --scale 20 --secs 30  # Live multi-node convergence and traffic budget loop
```

On Windows PowerShell, run `go -C cli run ./cmd/dialtone test` or `.\dialtone.ps1 test --here`.

## 6. Building Plugins & Plugin Template

Dialtone supports two plugin models without restarting the running `dialtone up` daemon (see [`docs/plugins-hot-load.md`](docs/plugins-hot-load.md) and [`src/plugin.rs`](src/plugin.rs)):

1. **Built-in protocol plugins** (`kind: "builtin-protocol"`), compiled into the Rust runtime and gated by verified installation in `~/.dialtone/plugins/<name>/manifest.json` (for example, `shell`).
2. **Standalone executable plugins** (`kind: "blob-binary"`), shipped as content-addressed binaries stored in `~/.dialtone/blobs`, staged under `~/.dialtone/plugins/<name>/`, SHA-256 verified on every call-time CLI dispatch (`dialtone <plugin> [args...]`), and isolated per channel via HKDF-SHA256 derived keys (`dialtone/plugin-key/v1/<plugin>`) and signed channel manifests (`dialtone.channel.manifest.v1`).

All plugin install, list, and channel-dispatch flows below are covered by automated Go CLI tests in [`cli/cmd/dialtone/plugin_examples_test.go`](cli/cmd/dialtone/plugin_examples_test.go) (`./dist/dialtone-cli test --only go`).

### Dialtone Plugin Catalog

Every plugin below conforms to the `dialtone-template` contract (Mode A Go-managed top-level tests in `cli_test.go` + Mode B installed `dialtone <plugin> test --json` and `doctor --json`, except built-in `shell`):

| Plugin | Kind | Runtime | Repository | Purpose & Key Commands |
| --- | --- | --- | --- | --- |
| **`shell`** | `builtin-protocol` | Rust | [`timcash/dialtone`](src/shell.rs) | Persistent cross-OS `bash`/`powershell` sessions over QUIC (`dialtone/shell/1`): `new`, `send`, `capture`, `ls`, `attach`, `interrupt`, `kill` |
| **`agent`** | `blob-binary` | Go | [`timcash/dialtone-agent`](https://github.com/timcash/dialtone-agent) | Launch and supervise `agy`, `claude`, `codex`, and `grok` with `timcash/auth` key wrapping, live task metadata (`prompt`, `system_prompt`, `provider`, `model`, `effort`), live message injection, and synced session logs: `<cli> --prompt ...`, `ps`, `inspect`, `status`, `inject`, `logs`, `test`, `doctor` |
| **`autoscreen`** | `blob-binary` | Go | [`timcash/dialtone-autoscreen`](https://github.com/timcash/dialtone-autoscreen) | Control remote physical desktop monitors and Chrome DevTools over Dialtone with blob-backed screenshot capture and fullscreen viewing: `ensure`, `open`, `reload`, `shot`, `view`, `tabs`, `window`, `fullscreen`, `front`, `eval`, `click`, `type`, `key`, `displays`, `test`, `doctor` |
| **`logs`** | `blob-binary` | Go | [`timcash/dialtone`](cli/cmd/dialtone-logs/main.go) | Read-only OS & AI tool log discovery, dynamic custom-location search, on-demand redacted mesh pulls, and explicit `iroh-blobs` storage: `inventory`, `discover`, `agent`, `store`, `query`, `capture`, `fetch`, `index`, `test`, `doctor` |
| **`template`** | `blob-binary` | Go | [`timcash/dialtone-template`](https://github.com/timcash/dialtone-template) | Canonical "Go CLI, any runtime" plugin scaffold generator and 7-check compliance auditor: `new <name> --dir <path> --runtime <go\|rust\|c\|python\|ts>`, `check <dir>`, `test`, `doctor` |
| **`loop`** | `blob-binary` | Go | [`timcash/dialtone-loop`](https://github.com/timcash/dialtone-loop) | 6-stage recursive self-improvement (RSI) loop with locked Go verifier SHA-256 and Pareto frontier archive: `init`, `check`, `adapt`, `simplify`, `speed`, `research`, `compare`, `archive`, `promote`, `prompt`, `test`, `doctor` |
| **`reconstruction`** | `blob-binary` | Go + Python/Rust | [`timcash/dialtone-reconstruction`](https://github.com/timcash/dialtone-reconstruction) | Multi-view / RGB-D 3D reconstruction (14 algorithms), capture batches, 3D CAD simulation hill-climbing, and 6-DOF orbital scan planning: `health`, `sources`, `run`, `batch`, `hillclimb`, `plan-orbit`, `test`, `doctor` |
| **`robot`** | `blob-binary` | Go + C | [`timcash/dialtone-robot`](https://github.com/timcash/dialtone-robot) | Minimal pure-C deployer and controller embedding standalone ARM64 camera gateway and 250 Hz EtherCAT servo daemons: `deploy`, `status`, `reset`, `stop`, `cmd`, `test`, `doctor` |
| **`video`** | `blob-binary` | Go + Rust | [`timcash/dialtone-video`](https://github.com/timcash/dialtone-video) | Headless multi-camera H.264/MJPEG capture, AprilTag 6-DoF pose tracking, and Iroh QUIC server (`dialtone/video/1`): `devices`, `serve`, `telemetry`, `tags`, `watch`, `test`, `doctor` |
| **`video-view`** | `blob-binary` | Go + Rust | [`timcash/dialtone-video`](https://github.com/timcash/dialtone-video) | Pure-Rust native multi-camera desktop panel viewer with hardware decode and latency debugger: `open <ticket>`, `test`, `doctor` |

### Plugin Template ("Go CLI, any runtime" via `dialtone template`)

Every standalone Dialtone plugin repo (`timcash/dialtone-<name>`) is scaffolded and audited by [`timcash/dialtone-template`](https://github.com/timcash/dialtone-template). A single stdlib-only Go CLI owns metadata (as Go constants in `cli.go`, no `plugin.json` or JSON test configs), local development (`./<name>.sh <verb>`), top-level test orchestration into any wrapped runtime (`runtime/` in Go, Rust, C, Python, or TypeScript), and installed Dialtone dispatch (`dialtone <name> <verb>`):

```text
timcash/dialtone-<name>/
  <name>.sh            # POSIX dev wrapper -> runs Go CLI
  <name>.ps1           # Windows PowerShell dev wrapper -> runs Go CLI
  install.sh           # Standalone release installer (POSIX)
  install.ps1          # Standalone release installer (Windows)
  go.mod               # Stdlib-only Go module (zero third-party deps)
  main.go / cli.go     # Plugin constants + command router + repo dev verbs
  cli_test.go          # Go top-level test inventory (invokes wrapped runtime tests)
  test_runs.go         # Mode A repo test runner (writes logs/<test-id>.{json,log} + state.json)
  selftest.go          # Mode B installed binary self-test (`dialtone <name> test --json`)
  doctor.go            # Host, daemon verification, and env isolation diagnostics
  auth.go              # Provider-neutral non-secret auth status (exit 0/1/2)
  runtime/             # Optional wrapped Rust, C, Python, or TypeScript implementation + tests
  README.md            # Install, help output, CLI examples, and test instructions
```

Generate and audit a new plugin in two commands:

```sh
dialtone template new <name> --dir ~/dialtone-<name> --runtime <go|rust|c|python|ts>
dialtone template check ~/dialtone-<name>
```

#### Required runtime contract for `blob-binary` plugins

1. **Call-time environment & secret isolation (`src/plugin.rs`):** Before `dispatch_plugin` executes a plugin, Dialtone verifies its SHA-256 digest and byte size against `~/.dialtone/plugins/<name>/manifest.json`, checks `allowed_plugins` in the channel's signed manifest, **strips raw node secrets** (`DIALTONE_SECRET`, `DIALTONE_SECRET_KEY`, `DIALTONE_GATEWAY_TOKEN`, `MESH_ORIGIN_TOKEN`), and injects:
   - `DIALTONE_HOME` / `DIALTONE_STATE_DIR`: resolved Dialtone state directory.
   - `DIALTONE_API`: local loopback daemon API URL (default `http://127.0.0.1:8788`).
   - `DIALTONE_NODE`, `DIALTONE_PLUGIN_NAME`, `DIALTONE_PLUGIN_DIR`.
   - `DIALTONE_CHANNEL_ID`: active channel fingerprint (`ch-<12 hex>`).
   - `DIALTONE_CHANNEL_PLUGIN_KEY`: 32-byte hex key derived via HKDF-SHA256 (`dialtone/plugin-key/v1/<name>`).
   - `DIALTONE_CHANNEL_DATA_DIR`: `$DIALTONE_STATE_DIR/channels/<channel_id>/data/<name>`.
2. **Two-mode testing (`test` + `doctor`):**
   - **Mode A (repo dev test):** `./<name>.sh test` runs `go test -json ./...` (and builds/tests any wrapped runtime), recording run logs under `logs/`.
   - **Mode B (installed plugin self-test):** `dialtone <name> test [--json] [--offline]` is compiled directly into the shipped binary so any node can verify the installed plugin with zero repo checkout and zero Go toolchain. It must emit `dialtone.plugin.test.v1` JSON and run fast, hermetic checks:
     1. `01-env-isolation`: verifies `DIALTONE_PLUGIN_NAME` / `DIALTONE_HOME` and confirms zero leaked secret env vars (`DIALTONE_SECRET*`, `DIALTONE_GATEWAY_TOKEN`, `MESH_ORIGIN_TOKEN`).
     2. `02-daemon-verified`: checks loopback `GET $DIALTONE_API/api/plugins` confirms `verified: true` (skipped with `--offline`).
     3. `03-*` / `04-*`: deterministic temp-dir / `--dry-run` fixtures covering the plugin's own core logic without touching production hosts or external services.
   - **Standard exit codes:** `0` all checks passed, `1` check failed, `2` CLI usage error, `3` host precondition missing (for example, local daemon offline or plugin unverified).
   - **`doctor [--json]`:** prints host OS/arch, daemon verification state, leaked-secret count, and plugin-specific prerequisites.

Example `dialtone.plugin.test.v1` report (implemented in [`cli/internal/applogs/selftest.go`](cli/internal/applogs/selftest.go) and `timcash/dialtone-agent/selftest.go`):

```json
{
  "schema": "dialtone.plugin.test.v1",
  "plugin": "logs",
  "version": "<plugin-version>",
  "digest": "sha256:<64-hex>",
  "node": "node-alpha",
  "os": "linux",
  "arch": "arm64",
  "ok": true,
  "duration_ms": 42,
  "summary": { "pass": 4, "fail": 0, "skip": 0 },
  "checks": [
    { "id": "01-env-isolation", "name": "Plugin env and zero leaked secrets", "status": "pass", "duration_ms": 0, "detail": "plugin=logs, 0 secret env vars leaked" },
    { "id": "02-daemon-verified", "name": "Loopback /api/plugins verified=true", "status": "pass", "duration_ms": 38, "detail": "verified=true" },
    { "id": "03-redact-fixture", "name": "Secret redaction filter", "status": "pass", "duration_ms": 0, "detail": "bearer token and api_key redacted cleanly" },
    { "id": "04-domain-fixture", "name": "Temp-dir dry-run capture and index round-trip", "status": "pass", "duration_ms": 4, "detail": "passed in temp dir" }
  ]
}
```

#### Build, allow, hot-install, self-test, and share a plugin

```sh
# 1. Cross-compile a static Go plugin binary
CGO_ENABLED=0 GOOS=linux GOARCH=arm64 go build -trimpath -ldflags="-s -w" -o dist/dialtone-<name>-linux-arm64 .

# 2. Authorize the plugin name in the signed channel manifest (creator admin node)
dialtone channel manifest allow <name> --json

# 3. Hot-install locally (zero daemon restart; imports to ~/.dialtone/blobs + writes manifest.json)
dialtone plugin install <name> --file dist/dialtone-<name>-linux-arm64 --json

# 4. Run the built-in self-test and share to mesh peers over iroh-blobs
dialtone <name> test --json
dialtone plugin share <name>
```

On another peer (same OS/arch), install from the shared ticket and verify immediately:

```sh
dialtone plugin install <name> --ticket 'iroh-blobs://ticket/...'
dialtone <name> test --json
```

### Reference Plugin 1: Built-in protocol plugin (`shell`)

The `shell` plugin provides cross-OS persistent `bash` and `powershell` sessions over Dialtone QUIC (`dialtone/shell/1`), replacing SSH + `tmux`.

- **Repository source:** [`src/shell.rs`](src/shell.rs) (`ALPN = b"dialtone/shell/1"`, `ShellHandler`, `ShellManager`), [`src/plugin.rs`](src/plugin.rs) (`SHELL_PLUGIN_NAME`), and [`tests/plugin_shell.rs`](tests/plugin_shell.rs).
- **Installed state:** `~/.dialtone/plugins/shell/manifest.json` (`dialtone.plugin.v1`, `kind: "builtin-protocol"`).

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

Every inbound `dialtone/shell/1` request is checked fail-closed against (1) channel peer allowlist / membership, (2) verified local `shell` installation (`is_plugin_installed_and_verified`), and (3) `allowed_plugins` in `~/.dialtone/channels/<channel_id>/manifest.json`.

```sh
dialtone channel create ops --allow shell,agent,logs --json
dialtone plugin install shell --json
dialtone plugin list --json
dialtone plugin share shell

dialtone shell new work --node node-beta
dialtone shell send work --node node-beta -- 'pwd && uname -a'
dialtone shell capture work --node node-beta --lines 50
dialtone shell ls --node node-beta --json
dialtone shell interrupt work --node node-beta
dialtone shell attach work --node node-beta
dialtone shell kill work --node node-beta
```

### Reference Plugin 2: Standalone `blob-binary` plugins (`agent` and `logs`)

Both `agent` (`timcash/dialtone-agent`) and `logs` ([`cli/cmd/dialtone-logs`](cli/cmd/dialtone-logs/main.go)) ship as standalone `CGO_ENABLED=0` `blob-binary` plugins following the `dialtone.plugin.v1` manifest and `dialtone.plugin.test.v1` self-test contract:

```json
{
  "schema": "dialtone.plugin.v1",
  "name": "agent",
  "version": "<plugin-version>",
  "kind": "blob-binary",
  "description": "Stateless LLM CLI dispatcher over Dialtone",
  "blob_digest": "sha256:<64-hex>",
  "blake3_hash": "<64-hex>",
  "bytes": 6020066,
  "installed_at_unix": 1796000000
}
```

Install, verify, and run both plugins with zero daemon restarts:

```sh
# Build logs and agent locally with the Go CLI
./dist/dialtone-cli build logs dialtone-agent

# Authorize and install locally
dialtone channel manifest allow agent --json
dialtone channel manifest allow logs --json
dialtone plugin install agent --file dist/dialtone-agent-<goos>-<goarch> --json
dialtone plugin install logs --file dist/dialtone-logs-<goos>-<goarch> --json

# Verify both installed plugins on the node
dialtone agent test --json
dialtone logs test --json

# Inspect plugin diagnostics
dialtone agent doctor --json
dialtone logs doctor --json
```

*(Historical note: the former `dialtone-task` plugin and polling background daemon were deprecated on Dec 6 2026 in favor of stateless `dialtone shell` + `dialtone agent` + `dialtone logs` dispatch.)*

## 7. Architecture & Domain Language

Every concept in Dialtone has **one word** across CLI, code, API, HUD, and docs. `./dist/dialtone-cli test --only lint` (implemented in [`xtask/src/main.rs`](xtask/src/main.rs)) fails closed if banned synonyms appear in `src/` or `src/hud/`:

| Canonical word | Meaning | Avoid (rejected in `src/`) |
| --- | --- | --- |
| **Node** (`node_id`) | One running `dialtone` binary identified by its persistent Ed25519 **Key** (`NodeId`). | `endpoint_id` |
| **Channel** | A named encrypted gossip room unlocked by a **Secret** (`dt-...`) or joined via an expiring **Invite**, optionally governed by a signed policy manifest (`dialtone.channel.manifest.v1`). | `password` (use **Secret**), `invite_ticket` (use **Invite**) |
| **Seed** / **Invite** | Peer address or expiring `dialtone-invite-v2:...` token used to join a channel. | `seed_peer`, `bootstrap` |
| **Mesh** | All **Peers** (other nodes in the channel) permitted by the **Allowlist**. | `fleet`, `swarm` |
| **Beat** | Compact signed status message gossiped periodically (stats, neighbor Rtt, probe checks, release version). | `heartbeat`, `hb` |
| **Stats** | Host CPU, memory, uptime, and network metrics published in a node's **Beat**. | `telemetry`, `host_resource` |
| **Blob** | Immutable bytes named by a `sha256` **Digest** in the local **Store**, shared by **Ticket** and gated by `ChannelBlobsProtocol`. | `artifact` |
| **Store** | Content-addressed `iroh-blobs` directory under `~/.dialtone/blobs`. | `cas`, `blob_cache`, `cache_dir`, `cache_root` |
| **Program** / **Process** | An executable **Blob** staged and run as a supervised **Process** (or rolled out by **Deploy**). | `subprocess`, `managed_process`, `supervised_process`, `worker` |
| **Plugin** | A verified **Blob**-backed extension (`builtin-protocol` or `blob-binary`), installed via `dialtone plugin install` and dispatched via `dialtone <plugin>`. | - |
| **Session** | A persistent cross-OS terminal (`bash` or `powershell`) managed over QUIC (`dialtone/shell/1`) by the `shell` plugin. | - |
| **Link** | A direct QUIC UDP/TCP tunnel exported by one node and imported by another (`dialtone/link/1`). | - |
| **Probe** | A node testing itself and the live mesh (`MSH`, `NBR`, `BEAT`; `--all` adds `STO`, `PUL`, `PRC`, `SEC`). | `e2e`, `test-tick`, `capability-tick` |
| **Daemon** | The OS login service (`launchd`, `systemd --user`, Scheduled Task) that restarts the node on boot or crash and enables signed A/B self-updates. | - |
| **HUD** | The node's local web UI and bearer-authenticated HTTP **API** on `127.0.0.1:8788` (plus optional read-only `--gateway-listen` origin listener). | `dashboard` |

## 8. Docs

- [`docs/install.md`](docs/install.md) - Supported platforms, SHA-256 verification, PATH setup, manual downloads, source builds, and installer tests
- [`docs/guide.md`](docs/guide.md) - User guide, quick start, HUD controls, HTTP API reference, environment variables, and `./dialtone.sh` tasks
- [`docs/plugins.md`](docs/plugins.md) - Blob-backed plugins and cross-OS persistent terminal sessions (`dialtone shell`)
- [`docs/plugins-hot-load.md`](docs/plugins-hot-load.md) - Call-time CLI plugin dispatch, `dialtone.plugin.v1` manifest schema, and zero-restart hot updates
- [`docs/api-channels.md`](docs/api-channels.md) - Channel HTTP API contract (`GET /api/channels`, `/api/channel/manifest`, `/api/channel/log`)
- [`docs/MIGRATION-metal-channel-scope.md`](docs/MIGRATION-metal-channel-scope.md) - Historical channel-scoped plugin migration runbook
