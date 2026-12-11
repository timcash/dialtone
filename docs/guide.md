# Dialtone User Guide

`dialtone` is a single-binary Rust + **Iroh 1.5** peer-to-peer mesh control plane, zero-dependency local status HUD, content-addressed blob store (`iroh-blobs`), and process supervisor. It runs without SSH, Git, or Tailscale/VPN runtime dependencies (the 3D H3 globe and multi-panel workspace live in `timcash/dialtone-earth`).

This guide uses the project's domain language: one word per concept (Node, NodeId, Peer, Mesh, Channel, Secret, Allowlist, Invite, Seed, Message, Beat, Inventory, Stats, Blob, Digest, Store, Ticket, Program, Process, Probe, HUD, API).

```text
$ dialtone --help
usage: dialtone [action] [flags]

Single-binary Iroh 1.3 + Rust mesh control plane, 3D tactical HUD, blob store & daemon.
Running `dialtone` with no arguments boots in dependency order and prints the local Web HUD URL.

actions:
  up                       Start the node: HUD -> store -> Iroh QUIC -> mesh
  join <invite>            Join a channel with an invite from any member (dialtone-invite-v2:...),
                           install this binary and start the node at login (--once: only join)
  join <secret>            Unlock (or start) a channel with its secret
  secret                   Generate a new channel secret (dt-...)
  allowlist [list|add|remove] [<node_id>] Manage the allowlist in ~/.dialtone/config.json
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
  devices [--json]         List the devices connected to this machine (cameras, mics, keyboards, ...)
  status                   Print this node's NodeId and transport report
  help                     Show this help

flags:
  --node <name>            Node name (default: saved config or hostname)
  --listen <addr>          HUD and API listen address (default: 127.0.0.1:8788)
  --api-token <token>      Explicit API bearer token for POST routes (default: ~/.dialtone/api-token)
  --channel <name>         Channel name (default: dialtone)
  --secret <secret>        Channel secret (or set DIALTONE_SECRET)
  --ttl <duration>         TTL for 'dialtone invite' (e.g. 15m, 1h, 7d; default: 24h)
  --addr <ip:port>         Direct address for 'dialtone allowlist add' (repeatable)
  --force                  Pull over QUIC even if the blob is already in the store
  --udp <ip:port>          'dialtone link': where the source sends (export) or packets go (import)
  --tcp <ip:port>          'dialtone link': the service to connect to (export) or listen on (import)
  --json                   Print JSON ('devices', 'invite', 'link list')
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

HUD keys (at http://127.0.0.1:8788):

```text
  Up / Down Arrow                          Zoom camera in/out across Layers 1..5 (GLOBE -> PROCESS)
  Left / Right Arrow                       Step backward/forward through the 5-step tour (MSH BLB PRC NET DEV) and nodes
  Double-Click Node / Row                  Zoom into focused node symbol (resets to L1 GLOBE after L5)
  Click [1 MSH] .. [5 DEV] in Bottom CC    Jump directly to any capability step in the live Closed Captions
```

---

## Quick Start (60 Seconds)

### 1. Install the Single Binary

Use the [verified installer](install.md), or [build from source](install.md#build-from-source). Run the following commands from the installed binary directory, or replace `./dialtone` with `dialtone` after adding it to PATH.

### 2. Boot a Node & Open the 3D Tactical HUD

```bash
./dialtone up --node node-alpha
```

Open **`http://127.0.0.1:8788`** in your browser to view the live 3D mesh topology and terminal `top` stats table.

### 3. Join Other Computers with an Invite

On the first node, start a channel and make an invite (valid 24h by default, up to `--ttl 30d`):

```bash
./dialtone join "$(./dialtone secret)" --node node-alpha --once   # a new channel (keep the secret if you want it)
./dialtone up --node node-alpha                                    # leave it running
./dialtone invite --ttl 7d                                         # prints dialtone-invite-v2:...
```

Any other computer joins with the invite alone: [install the binary](install.md), then explicitly join:

```bash
./dialtone join 'dialtone-invite-v2:...'
```

On Windows, use `.\dialtone.exe join 'dialtone-invite-v2:...'`.

`dialtone join <invite>` joins the channel, copies itself to `~/.dialtone/bin`, installs the node as a login service (launchd, systemd `--user`, or a Windows logon task) and starts it, so the downloaded file can be deleted. Where no login service can run (a container without systemd, say) the node starts now and keeps itself running: it restarts after updates and crashes, but not after a reboot. Run it again with a newer binary and the running node restarts into it. Options: `--node <name>` (default: the hostname), `--listen <addr>`. With `DIALTONE_STATE_DIR` set (a second node on one machine, or a trial) everything stays in that folder and the node starts now but not at login. Each release also has a `.sha256` next to every binary, and once installed a node only ever updates to binaries the release key signed. `dialtone join <invite> --once` only records the channel.

### 4. Optional: Install as a Background Login Service & Check the Mesh

```bash
# Install this binary as a user-level OS service (launchd / systemd --user / Windows logon task) and start it
./dialtone daemon install

# Check the running node: mesh, beats, store, pulls from peers, programs and security
./dialtone probe --all
```

---

## 1. Installation & Boot Pipeline

### Pre-Compiled Release Assets

Every GitHub Release publishes standalone, size-optimized single-file executables with all runtime assets and the Web UI compiled directly into the binary:

| Platform | Release Asset |
| :--- | :--- |
| **macOS (Apple Silicon)** | `dialtone-macos-arm64` |
| **Linux (x86_64, static musl)** | `dialtone-linux-x86_64` |
| **Linux (ARM64, GNU/glibc)** | `dialtone-linux-arm64` |
| **Windows (x86_64)** | `dialtone-windows-x86_64.exe` |

### 5-Stage Boot Sequence

Running `./dialtone` (with no arguments, or `./dialtone up`) boots 5 subsystems in strict dependency order and starts the local Web HUD immediately:

```text
[BOOT 1/5] Local Runtime & Stdout Logger ................. [READY] (node=node-alpha, os=macos/aarch64)
[BOOT 2/5] Local Web HUD & Config Server ................. [READY] http://127.0.0.1:8788
[BOOT 3/5] Content-Addressed Blob Store (iroh-blobs) ..... [READY] ~/.dialtone/blobs
[BOOT 4/5] Iroh 1.3 QUIC Endpoint (No-Tailnet NIC) ....... [READY] id=a67ff536b0f9.. ip=192.168.1.40
[BOOT 5/5] Gossip Mesh & Channel Secret ................ [READY] channel=ch-7981c39da07e peers=2
```

- **Port Auto-Fallback**: Defaults to `127.0.0.1:8788` (override with `--listen <ip:port>`). If `8788` is in use and `--listen` was not explicitly forced, `dialtone` automatically scans `127.0.0.1:8788..=8799` (falling back to an OS-assigned port).
- **One-shot run**: `./dialtone up --once` boots, prints one beat and exits. Next to a running node it uses a private store and leaves the config alone.

---

## 2. Local Web HUD, Terminal `top` UI & Stats

Open **`http://127.0.0.1:8788`** to access the embedded tactical HUD:

- **Terminal `top` table**: mesh-wide rows (`MSH`, `NET`, `PRB`, `CPU`, `MEM`, `DSK`), where `PRB` counts each probe check passing across nodes (`MSH` `NBR` `BEAT` `PUL` `PRC`), then one row per node (`NODE`, `ARCH`, `CPU`, `MEM`, `DSK`, `IP/PATH`, `RX/TX`, `LNK`, `RTT`, `JIT`, `PROC`, `PRB`), then the focused node's devices.
- **Threshold colours**: values stay greyscale when nominal, turn amber at the warning level and red at the error level (CPU 75% / 92%, memory 78% / 92%, disk 82% / 94%).
- **Tour**: visits every node and steps through `MSH` (mesh), `BLB` (store and blob pulls), `PRC` (probe program), `NET` (beats and Rtt) and `DEV` (devices); the closed captions narrate that node's latest probe.
- **Interactive 3D Mesh Topology**: Drag to orbit, scroll to zoom, or click any peer node to inspect its live QUIC links and metadata.
- **Menu** (bottom-right button): tour and camera controls, zoom layers, display toggles, and — under
  *05 // Mesh setup (CLI)* — the commands for creating a mesh, inviting and allowing nodes. The page holds no API
  token, so mesh changes are made with the CLI.
- **Endpoints the HUD uses**: `GET /` (the page), `GET /hud/...` (its static files) and `GET /api/mesh` (polled
  every 1.5s).

---

## 3. Starting a Gossip Mesh from Scratch

Because `dialtone` ships with **zero hardcoded mesh peers** and enforces a **deny-by-default peer allowlist** + **Argon2id / XChaCha20-Poly1305 encrypted channel**, a brand-new node boots into an isolated `dialtone:locked-standby` topic until you configure a channel secret and authorize your peers.

Below are the two ways to seed a new multi-node mesh from scratch (using generic example nodes `node-alpha` and `node-beta`).

### Option A: An Open Channel with Invites (Simplest)

A channel whose nodes have an **empty allowlist** is open: any node holding the channel keys is a member, and nobody lists anybody's NodeId. Members hand the keys out for **invites**.

1. On `node-alpha`, start the channel and the node, then make an invite:

   ```bash
   ./dialtone join "$(./dialtone secret)" --node node-alpha --once
   ./dialtone up --node node-alpha
   ./dialtone invite --ttl 24h
   ```

2. On any other host, join with the invite (or use the install script above):

   ```bash
   ./dialtone join "dialtone-invite-v2:..." --node node-beta
   ```

**How an invite works.** `dialtone invite` asks the running node for one (`POST /api/invites`). It names the channel, an expiry and up to four members to present it to (that node, then its seeds; each with its NodeId, home relay and direct addresses), under a MAC with the channel's `auth_key`; it carries **no keys**. `dialtone join <invite>` opens one QUIC stream to the first named member that answers (ALPN `dialtone/join/1`) and presents it; the member checks the MAC and the expiry and answers with the channel keys and the same list of seeds. So an invite works while any one of its members is up. The QUIC handshake proves the answer comes from the NodeId the invite names. The joining node saves the keys (`config.json`, `0600`), clears any allowlist and starts.

- An invite works for any number of nodes until it expires, then for none. Make a new one with `dialtone invite`.
- The node that made the invite must be online when someone joins with it.
- Once joined, a node keeps the keys. To remove members, start a new channel (a new secret) and invite the nodes that should stay.
- A channel with an allowlist refuses invites; its nodes keep authorizing each other by NodeId (Option B).

---

### Option B: Explicit Allowlist Provisioning Across N Nodes (Deterministic / Automated)

If you are provisioning 2, 3, or more hosts via a setup script or SSH, you can pre-populate each node's allowlist directly using `dialtone status`, `dialtone join --once`, and `dialtone allowlist add`:

```bash
# 1. On EVERY host, initialize its persistent Ed25519 identity (~/.dialtone/iroh-secret-key)
#    and record its 64-character hex "node_id":
./dialtone status --node <node-name>

# 2. On ONE host, generate the shared channel secret:
./dialtone secret
# -> e.g. dt-R9xK4mP7vQ2wL8nJ5tB3yF6hC1zX0sW9_AbCdEfGhIj

# 3. On EVERY host, derive the Argon2id channel keys into ~/.dialtone/config.json:
./dialtone join "<CHANNEL_PW>" --node <node-name> --once

# 4. On EVERY host, authorize every peer's NodeId (adds to allowlist & seeds):
./dialtone allowlist add <node-id-of-node-alpha>
./dialtone allowlist add <node-id-of-node-beta>
./dialtone allowlist add <node-id-of-node-gamma>

# Verify the local allowlist and seeds:
./dialtone allowlist list

# 5. Start dialtone in the foreground (or install as a persistent background service):
./dialtone up --node <node-name>
# or:
./dialtone daemon install
```

### Step 4 — Verify Mesh Convergence

Within a few seconds of starting, verify that all nodes are exchanging encrypted messages (`dialtone.iroh.envelope.v5`) and incrementing their beat `counter`. All nodes must run the same envelope version, so upgrade a mesh together:

```bash
# Check discovered peers and beat counters via the local HTTP API
curl -s http://127.0.0.1:8788/api/state | jq '.nodes[] | {node, role, node_id, counter}'

# Check the 5 boot stages and active channel fingerprint (ch-...)
curl -s http://127.0.0.1:8788/api/config | jq '{node, channel_fingerprint: .mesh_config.channel_fingerprint, boot_stages}'
```

Or open **`http://127.0.0.1:8788`** in your browser to view the live 3D topology and terminal `top` table.

---

## 4. Channel Security, Peer Allowlist & Control API Reference

**How the mesh is protected**

- **Open channel or allowlist, at the handshake.** With an empty allowlist the channel is open: gossip and join (`dialtone/join/1`) accept any NodeId, gossip frames that do not open with the channel keys are dropped (and cost their sender its score), and fetch, blobs and link accept only members, NodeIds this node has had a valid message from. With NodeIds listed, every QUIC connection (gossip and blobs, in and out) is closed right after the TLS handshake unless the remote NodeId is on the allowlist. `dialtone allowlist add/remove` edits `~/.dialtone/config.json`; a running node picks the change up within 5 seconds, no restart.
- **Signed messages.** Nodes gossip three typed messages (see [Scaling the mesh](#scaling-the-mesh)): a **Beat** (liveness, load, the node's probe checks and its gossip neighbors with their Rtt), an **Inventory** (the node's processes, services and details) when it changes, and a **Deploy** (a program the node deploys to the mesh, or removes from it). Each message is signed with the sender's Key and encrypted with the channel keys. A node drops messages whose signature does not match the NodeId they claim, messages from NodeIds not on its allowlist (when it has one), and replays (each node's `sent_unix_ms` must increase and be within 5 minutes of local time — keep node clocks roughly in sync).
- **No process secrets on the wire.** An inventory lists each process without its `env` or `args`.
- **Deploys are announced, and only targeted nodes pull.** `POST /api/processes/blob` with `"deploy_to_mesh": true` (and optionally `"deploy_targets": ["node-name", "<NodeId prefix>", ...]`) makes the origin gossip a signed **Deploy** naming the program, its blob ticket and its targets (every node when none are named). A targeted node pulls the program, from up to three peers whose inventories say they already run it (gossip neighbors first) and then from the origin, after a random delay of up to one beat interval so a large mesh does not pull at once; it checks the SHA-256, stages and starts it. Nothing auto-deploys from inventories, and no node's probe program is ever deployed.
- **Deploys follow their origin.** A copy is never announced further. It is removed when the origin announces the program removed (removing it on the origin), no longer targets this node, or stops announcing it for 30 minutes while still in the mesh. The origin announces every change at once, and all its deploys again every 10 minutes and soon after a node joins (removed ones for an hour), so a node that was away catches up through gossip alone.
- **Deploys only from the allowlist.** A Deploy is admitted only from an allowlisted signer, and blob pulls use the node's own endpoint, so each provider's allowlist decides.
- **HUD.** The page carries no API token; a per-response Content-Security-Policy nonce lets only its own `app.js` run with zero external or vendored 3D libraries (the 3D H3 globe lives in `dialtone.earth`).

### Unlock & Join the `"dialtone"` Channel (`join` & `secret`)

The `"dialtone"` channel (and any custom `--channel <name>`) is **secret-protected and end-to-end encrypted**:
- Booting `dialtone` without a configured secret places the node on an isolated per-node standby topic (`dialtone:locked-standby`) and does **not** dial mesh seeds until unlocked.
- **Minimum Secret Strength**: Secrets must be at least 16 characters long with multiple character classes and `>= 8` unique characters; weak or dictionary secrets (`"dialtone"`, `"dialtone2"`, `"secret123"`, `"default"`) are rejected. Run `./dialtone secret` to generate a CSPRNG 256-bit secret (`dt-...`).
- **Argon2id Key Derivation (`v2`) & XChaCha20-Poly1305 Gossip Encryption**:
  1. `dialtone` derives three domain-separated 32-byte subkeys (`topic_id`, `auth_key`, `enc_key`) from `(channel, secret)` using **Argon2id** (`m=19456 KiB, t=2, p=1`).
  2. Only the derived subkey bundle (`derived_keys`) is persisted in `~/.dialtone/config.json` (`0600` permissions) — the plaintext secret is **never** written to disk. Any legacy `~/.dialtone2/config.json` is automatically migrated and scrubbed on startup.
  3. Every message broadcast over `iroh-gossip` is signed with the sender's Key and encrypted with `enc_key` using **XChaCha20-Poly1305** (`dialtone.iroh.envelope.v5`: a binary frame, random 24-byte nonce). Unencrypted or unsigned frames are dropped.
- **Deny-by-Default Peer Allowlist (`allowlist`)**:
  - On the main `"dialtone"` channel, inbound peers are **denied by default** unless their `NodeId` is listed in the host's local `~/.dialtone/config.json` (`allowlist`), even if `--invite` is passed.
  - Manage the allowlist via CLI:
    ```bash
    ./dialtone allowlist list
    ./dialtone allowlist add <node_id>
    ./dialtone allowlist add <node_id> --addr 192.168.1.50:19440
    ./dialtone allowlist remove <node_id>
    ```
- **Expiring invites (`invite`)**:
  - The running node makes an invite (`dialtone-invite-v2:...`) that any node can join with until it expires:
    ```bash
    ./dialtone invite --ttl 15m
    ```

```bash
# Generate a high-entropy 256-bit channel secret
./dialtone secret

# Unlock the default 'dialtone' channel with a secret (updates a running local daemon live, or boots a new one)
./dialtone join <secret>

# Redeem a single-use invite while joining
./dialtone join <secret> --invite dialtone-invite-v1:<ticket>

# Save derived channel keys to ~/.dialtone/config.json (0600 permissions) and exit immediately
./dialtone join <secret> --once
```

### Local HTTP Control API Bearer Authentication (`~/.dialtone/api-token`)

All state-changing `POST` routes on the local HTTP control plane require bearer token authentication (`Authorization: Bearer <token>` or `X-Dialtone-Token: <token>`):
- On first boot, `dialtone` generates a 32-byte random token in `~/.dialtone/api-token` (`0600` permissions). Override with `--api-token <token>` or `DIALTONE_API_TOKEN`.
- Binding `--listen` to a non-loopback address (e.g. `0.0.0.0:8788`) is refused unless an explicit `--api-token` or `DIALTONE_API_TOKEN` is configured.
- The HTTP server processes requests concurrently on bounded process threads (`MAX_CONCURRENT_HTTP_CONNECTIONS = 32`) with a 2-second socket read/write timeout and 2 MiB body size limit.

```bash
API_TOKEN=$(cat ~/.dialtone/api-token)
curl -X POST http://127.0.0.1:8788/api/mesh/join \
  -H "Authorization: Bearer $API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"channel":"dialtone","secret":"dt-...","node":"node-alpha"}'
```

### Transport Inspection (`status`)

```bash
# Bind persistent Ed25519 identity (~/.dialtone/iroh-secret-key) and print transport diagnostics
./dialtone status --node node-alpha
```

### Transport & Discovery Flags

A node never publishes itself to a public directory (Pkarr DNS or Mainline DHT), so its `NodeId` and IP addresses never appear there; the full probe's `SEC` check fails if it ever does. By default it uses the public Iroh relays and leaves Tailscale addresses (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`) out of what it advertises, binding QUIC to the primary physical IPv4 interface.

| Flag | Behavior |
| :--- | :--- |
| `--private-mesh` | No relays: peers are dialed only at the direct `ip:port` addresses from `allowlist add --addr` or invites. |
| `--relay-only` | Strips direct IP addresses from tickets so traffic goes only through the relay (`relay_only` profile). |
| `--relay-url <url>` | Uses this Iroh relay instead of the public ones (repeatable). |
| `--quic-port <port>` | Binds the Iroh QUIC UDP socket to a fixed port (e.g. `19440`) so peers can dial it directly. |
| `--lan` | Also finds peers on the local network with mDNS (`lan_only` profile). |
| `--allow-tailnet` | Also advertises Tailscale interface addresses. |

---

## 5. Persistent OS Daemon & Service Units

`dialtone` can install itself into your user account so it starts automatically on boot/login without requiring `root` or `sudo`. Derived Argon2id channel keys are saved to `~/.dialtone/config.json` (`0600`) and raw secrets are never written to disk or passed on the service command line:

```bash
# Copy binary to ~/.dialtone/bin/ and register OS login service
./dialtone daemon install

# Check installation status and saved configuration
./dialtone daemon status
```

| Operating System | Installed Service Blob |
| :--- | :--- |
| **macOS** | `~/Library/LaunchAgents/com.timcash.dialtone.plist` (`launchctl load -w`) |
| **Linux** | `~/.config/systemd/user/dialtone.service` (`systemctl --user enable --now dialtone.service`) |
| **Windows** | `~/.dialtone/start-dialtone.cmd` registered in `HKCU\...\Run\DialtoneDaemon` + Scheduled Task `DialtoneDaemon` |

### Self-update: a new release reaches every node on its own

A node that runs from `~/.dialtone/bin` (every service install does) updates itself whenever a new release is tagged, and rolls back a release that does not start healthy:

- **Detect.** Every beat carries the version its node runs. A node asks GitHub for the latest release about once an hour, and as soon as a peer's beat shows a newer one.
- **Trust.** The release workflow signs `dialtone-release.json` (each binary's SHA-256, BLAKE3 hash and size) with the release key, and every binary holds the public key. A binary is installed only if the manifest verifies and the binary matches it, so a binary from a peer is as trusted as one from GitHub.
- **Fetch.** From peers that already run the release on the same OS and architecture (iroh-blobs), else from GitHub. A node that cannot reach GitHub still updates from its peers.
- **A/B install.** The running binary moves aside as `dialtone.prev`, the new one takes its path, and the node exits (code 75) so its service starts the new one. A node with no service (one `dialtone join` could not install, or a bare `nohup dialtone up &`) runs as its own restart loop: it starts the new binary itself, and restarts the node after a crash (2s, doubling to 60s).
- **Trial and rollback.** The new binary is kept once it has run for a minute with gossip joined and, if the old one had neighbors, at least one neighbor. If it is not healthy within 3 minutes, or it fails to start 3 times, `dialtone.prev` takes the path back, the version is marked bad in `~/.dialtone/update.json` (never tried again), and the old binary runs.

`DIALTONE_AUTO_UPDATE=0` turns it off. A binary run from anywhere else (a development build) never replaces itself. `./dialtone.sh test --only probes` shows the version every test VM runs. `./dialtone.sh test --only rejoin` checks the whole path on the live channel: a node on the previous signed release joins by invite, goes away and rejoins, hears of the newest release in a peer's beat, installs it, restarts and keeps it (about two minutes on the test VMs).

---

## 6. Blob Store

The store is an iroh-blobs `FsStore` in `~/.dialtone/blobs/` (`blobs.db`, `data/`). Every blob is named by its digest through the tag `sha256/<hex>`, which points at its BLAKE3 hash; tagged blobs are kept and garbage collection removes anything untagged (such as an interrupted download). Uploads are checked against their SHA-256 before they are added, and a pulled blob is checked against the ticket's digest before it is tagged. Blobs left in the old one-file-per-digest layout are imported the first time the node starts. A store belongs to one process: one-shot runs (`--once`) next to a running node use a private temporary store.

### Store, Fetch & Verify Blobs via HTTP

```bash
API_TOKEN=$(cat ~/.dialtone/api-token)

# 1. Upload base64 payload into the verified store
BLOB_B64=$(printf '#!/bin/sh\nsleep 30\n' | base64 | tr -d '\n')
curl -X POST http://127.0.0.1:8788/api/blob \
  -H "Authorization: Bearer $API_TOKEN" \
  -H "Content-Type: application/json" \
  -d "{\"bytes_base64\":\"$BLOB_B64\"}"

# 2. Check blob presence and byte length (HEAD) or download bytes/metadata (GET)
curl -I "http://127.0.0.1:8788/api/blob?sha256=<64-hex-digest>"
curl -s "http://127.0.0.1:8788/api/blob?sha256=<64-hex-digest>"
```

### Live Cross-Peer `iroh-blobs` QUIC Share & Pull (`blob share` / `blob pull`)

Every running `dialtone` daemon attaches `iroh_blobs::BlobsProtocol` to its live QUIC router so peers can share and pull content-addressed blobs directly over QUIC:

```bash
# On Node A: add a file (or text) to the store and get a ticket for it
./dialtone blob share ./process-script.sh
# -> {"digest": "sha256:...", "ticket_uri": "iroh-blobs://ticket/blob...#sha256:...", ...}

# On Node B: pull it over QUIC from Node A; its SHA-256 is checked against the ticket before it is kept
./dialtone blob pull "iroh-blobs://ticket/blob...#sha256:..." --force
```

---

### Self-test loop (Probe)

Every running node checks the gossip mesh every 30 seconds. These checks read what gossip already brought, so they cost no traffic of their own:

| Check | What it proves |
| :--- | :--- |
| `MSH` | Every allowlisted peer is in the mesh; on an open channel, a node with seeds hears at least one peer |
| `NBR` | The node has at least two gossip neighbors (one in a two-node mesh) |
| `BEAT` | Every peer's beats are fresh (within three of its beat intervals) and every peer hears as many nodes as this one |

A full probe also tests the node's other capabilities, which move data, so it runs only when asked (`dialtone probe --all`, or `POST /api/probe` with `{"all": true}`; `./dialtone.sh test` and `deploy` run one on every test VM):

| Check | What it proves |
| :--- | :--- |
| `STO` | A fresh blob is written to the store and read back intact |
| `PUL` | Up to 3 peers, chosen at random, each write a fresh blob on request; it downloads over QUIC through the node's downloader, SHA-256 verified |
| `PRC` | The probe program, staged from the store, is running under the supervisor |

A compact report (the checks, without per-peer results) travels in the node's beats, so each HUD shows every node's results (PRB row, tour steps). Failed checks are logged. Probe blobs are forgotten after use, so the store does not grow. `dialtone probe` (or `POST /api/probe`) runs one immediately; `GET /api/probe` returns the latest.

### Scaling the mesh

Gossip is routed the way [libp2p GossipSub](https://docs.libp2p.io/concepts/pubsub/overview/) routes it, on top of iroh-gossip's HyParView membership and Plumtree broadcast tree:

- **A few neighbors, not every node.** Each node keeps 2 to 5 gossip neighbors. Below two (GossipSub's `D_lo`) it joins up to three known peers chosen at random; nobody dials every other node. A message reaches the whole mesh along the broadcast tree, each node forwarding it once.
- **Gossip only.** Once a node has joined, it talks to the mesh only through gossip: no node fetches from another unless someone asks (a HUD focusing a node, a full probe). The three-node test (`tests/e2e.rs`) checks that no node opens a connection in 20s of steady state.
- **Small, fixed-size beats.** A beat is a compact binary record (postcard, `wire.rs`), about 255 bytes sealed for a healthy node and at most about 310: name, counter, load (CPU, memory, disk, network), coarse location, home relay and two addresses, the probe's checks, the inventory version and up to five gossip neighbors with their Rtt. No seed lists, no per-peer results, nothing that grows with the mesh. Rolling summaries are not gossiped.
- **A stuck node restarts itself.** A watchdog thread restarts the node (through its service) when its Mesh actor has not finished a beat for 6 beat intervals (at least 2 minutes), or when it has gossip neighbors but no gossip message has reached it for the peer TTL (5 minutes): its gossip stopped delivering, which only a restart was seen to cure (issue #26). A paused process gets a full TTL after it wakes to rejoin by itself first. A development build run from outside its state dir only logs it.
- **Rtt for free.** Each neighbor's Rtt is QUIC's own estimate on the gossip connection that is already open, read through a weak handle the allowlist hook keeps (the Paths actor); no ping is sent. So is whether the path is direct or through the relay.
- **Separate topics.** Beats go on the channel's beats topic; inventories are broadcast on its events topic when they change. An inventory leaves out process pids, statuses and restart counts, so a restart does not re-broadcast it.
- **Beat interval from a budget.** Every node hears every beat, so a node beats every `clamp(nodes × 500 B / 4 KB/s, 5, 120)` seconds: about 4 KB/s of incoming beats per node at any size (5s up to 40 nodes, 13s at 100, 120s at 1,000). Freshness checks use each peer's own interval (three of them). iroh-gossip remembers message ids for 6 minutes (three of the longest intervals; its default is 90s), so a beat still travelling is not delivered twice.
- **One-sided links repaired from beats.** iroh-gossip's HyParView can lose the one reply that completes a link. Each beat lists its sender's neighbors; a neighbor whose beats leave this node out twice in a row is joined again.
- **Peer scores.** As in GossipSub, each node scores its peers: credit for messages a neighbor delivered, a squared penalty for invalid frames it delivered. Below −20 a peer is graylisted: what it delivers is dropped, it is not joined, and the node joins other peers when it has fewer than two good neighbors. Failed fetches are counted apart: three recent ones make the node fetch from other peers for a while, never graylist (a restarting peer fails fetches without misbehaving). Every counter decays each beat. `GET /api/net` lists the scores.
- **Details on focus.** What beats leave out (devices, the full probe report, processes with their status, services, the rolling summary, store, full stats and transport) is fetched for the node a HUD focuses (`GET /api/details?node_id=…`, which asks that node over `dialtone/fetch/1` and keeps the answer for 10s).
- **Peers that go silent are forgotten.** A peer pruned from the mesh is no longer a join candidate (seeds stay), so a node short of neighbors does not keep dialing dead peers.
- **Seeds follow the mesh.** About once a minute (every 12 beats) a node saves the peers it hears as its seeds in `config.json`: seeds it still hears stay first, other live peers fill up to 8, silent ones are dropped (a node that hears nobody keeps what it had). A node that restarts after the member it joined through has left still reaches the mesh.

`./dialtone.sh test --here --only scale --scale N [--secs S]` starts N nodes on this machine, each given 3 random seeds, and reports how long until every node sees all N and the traffic per node (`GET /api/net`: socket bytes from iroh's counters, gossip messages, neighbors, and iroh-gossip's own counts of data frames, duplicates included, and control messages). Measured on one laptop:

| Nodes | Before | After |
| ---: | :--- | :--- |
| 10 | converged in 4s; 56 Mbit/s in and out per node, 2001 connections opened | converged in 7s; 60 kbit/s per node, 4.6 neighbors |
| 30 | never converged (180s) | converged in 8s; 120 kbit/s per node |
| 50 | — | converged in 19s; 200 kbit/s per node |
| 100 | — | converged in 48s on one overloaded laptop |

With gossip only and compact beats (envelope v6), 50 nodes on the same laptop converge in 12s at 42.5 kbit/s in per node (14 kbit/s of it gossip payload, 1.33 data frames per message delivered). On the live mesh a node takes in 0.76 kbit/s of gossip payload; the rest of its roughly 11 kbit/s is iroh's own upkeep of relay and paths.

`./dialtone.sh test --only scale --scale N [--secs S]` does the same across the test VMs: N throwaway nodes on every VM in `fleet.local.env` (each runs the VM's installed binary), one mesh, seeds on any VM, links direct or through the relay. It waits 60s after convergence (`SCALE_WARMUP`), then reports traffic per VM, and stops every scale node afterwards (the VMs' own nodes are left alone); `./dialtone.sh test` ends with it, 10 nodes per VM. On the three VMs (US, Europe, Asia), 10 nodes on each (30 in all) converge in 17s and run at about 61 kbit/s in and out per node, of which 12.5 kbit/s is gossip payload (6 messages a second, 2.14 data frames per message delivered, 4.2 neighbors, none graylisted). Before the fleet moved to VMs, 20 nodes on each of three machines (60 in all) converged in 30 to 50s and settled in one of two states: most at about 420 kbit/s in per node, of which 133 kbit/s is beats (10 messages a second, about 2.1 data frames per message delivered); some at about 850 kbit/s, with 15 messages a second delivered and 2.8 frames each. The extra messages are not yet explained; old beats arriving up to 100s late (seen in node logs as replay rejects) suggest messages coming round again after iroh-gossip forgets their ids. Changing Plumtree's graft timeout made no difference.

### Direct links (video)

Gossip carries only what every node needs. Live media goes over a **link**: a direct QUIC connection between exactly two nodes (ALPN `dialtone/link/1`, `link.rs`), opened only while someone uses it. The allowlist decides who may open one, and iroh's hole punching finds a direct path; when two nodes cannot reach each other directly the link still runs through the relay and says so (`RELAY`, with more latency).

```bash
# On the node with the camera: offer what arrives on 127.0.0.1:5000 as "cam".
dialtone link export cam --udp 127.0.0.1:5000
ffmpeg -f dshow -i video="Cam Link 4K" -c:v libx264 -preset ultrafast -tune zerolatency \
  -g 30 -f mpegts "udp://127.0.0.1:5000?pkt_size=1128"          # macOS: -f avfoundation -i "0"

# On the viewer: deliver node "camera-node"'s "cam" to 127.0.0.1:6000 and play it.
dialtone link import camera-node/cam --udp 127.0.0.1:6000
ffplay -fflags nobuffer -flags low_delay -framedrop udp://127.0.0.1:6000

dialtone link list      # each link: DIRECT or RELAY, QUIC's Rtt, packets in / out / dropped
dialtone link close camera-node/cam
```

- **UDP** (`--udp`): on the exporting node, the address the source sends to; on the importing node, where packets are delivered. Packets travel as QUIC datagrams: unreliable and unordered, so a late frame is dropped instead of delaying the next one. A packet larger than the path allows is split into parts and put back together (a lost part drops its packet); `pkt_size=1128` (six MPEG-TS packets) keeps each one in a single datagram. Replies (RTCP) travel back to the source.
- **TCP** (`--tcp`): on the exporting node, a service to connect to (an RTSP or HTTP server); on the importing node, an address to listen on. Each TCP connection gets its own QUIC stream.
- Exports live in the running node until it restarts or `link close`; imports reconnect until closed. `GET /api/links` and `POST /api/links/{export,import,close}` are the API; the HUD lists this node's links with their path and Rtt.

### Devices

Every node lists the devices connected to it — cameras, microphones, speakers, keyboards, pointers (mice, trackpads), displays, printers, storage, Bluetooth devices and gamepads — using the OS's own view: `system_profiler` on macOS, `Get-PnpDevice` on Windows, `/sys` and `/proc` on Linux. Only each device's kind, name, bus (`built-in`, `usb`, `bluetooth`, `hid`, `display`, ...) and a short detail are kept; serial numbers and device IDs are dropped.

```bash
./dialtone devices          # table of this machine's devices
./dialtone devices --json   # the same as JSON
curl -s http://127.0.0.1:8788/api/devices | jq
```

A running node lists its devices every 60 seconds. They are not gossiped: a peer asks for them when its HUD focuses the node (`GET /api/details?node_id=…`), and the HUD lists them under the node table; the tour's `DEV` step describes them. Device names (for example a Bluetooth headset named after its owner) are visible to every allowlisted node that asks.

---

## 7. Supervised Processes

### Keep a store Blob Running as a Daemon Process

Once an executable binary or script is stored in the local store (`~/.dialtone/blobs`), you can configure `dialtone` to stage it into `~/.dialtone/run/<name>-<short_sha>` (`chmod 0755`) and supervise it as a child process of the daemon:

```bash
API_TOKEN=$(cat ~/.dialtone/api-token)

# Spawn and supervise a store blob as a child process of dialtone
curl -X POST http://127.0.0.1:8788/api/processes/blob \
  -H "Authorization: Bearer $API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "stats-blob-process",
    "digest": "<64-hex-digest>",
    "desired_state": "running",
    "args": ["--interval", "5"],
    "env": ["PROCESS_MODE=live"]
  }'

# Inspect live supervised processes (status, PID, restart_count, sha256)
curl -s http://127.0.0.1:8788/api/processes

# Stop a supervised blob process cleanly
curl -X POST http://127.0.0.1:8788/api/processes/blob \
  -H "Authorization: Bearer $API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "stats-blob-process",
    "digest": "<64-hex-digest>",
    "desired_state": "stopped"
  }'

# Remove it: stop it, forget its spec and delete its staged program
# (on the node that deployed it to the mesh, this removes every copy)
curl -X POST http://127.0.0.1:8788/api/processes \
  -H "Authorization: Bearer $API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"name": "stats-blob-process", "desired_state": "removed"}'
```

- **Crash Auto-Respawn**: Every second (and on process status queries), the daemon checks all managed child PIDs via `try_wait()`. If a process with `"desired_state": "running"` exits or crashes, `dialtone` increments `restart_count`, re-stages the verified store blob, and spawns a fresh child PID automatically.
- **Environment Sanitization**: the node's own `DIALTONE_*` / `DAEMON_V1_*` variables (such as `DIALTONE_SECRET`) are removed from every process's environment, and a spec's `env` entries with those prefixes are ignored.
- **Restart Persistence**: process definitions are saved to `~/.dialtone/config.json` and automatically re-staged and started when `dialtone` boots.

## 8. HTTP API Quick Reference

All `POST` routes require `Authorization: Bearer <token>` (or `X-Dialtone-Token: <token>`) matching `~/.dialtone/api-token`.

Requests are parsed with `httparse`. The API refuses what it never needs: `Transfer-Encoding` (501), missing, duplicate or conflicting `Content-Length` values and bodies shorter than declared (400), bodies over 2 MiB (413), and request heads over 64 KiB or with more than 64 headers (431). Query values are percent-decoded.

| Method & Path | Description |
| :--- | :--- |
| `GET /` | The HUD (served with a per-response Content-Security-Policy nonce) |
| `GET /hud/...` | The local HUD's zero-dependency static files (`app.js`, `style.css`) |
| `GET /health` | `{"status": "ok", "node": ..., "peers": ..., "boot_stages": ...}` |
| `GET /api/config` (`/api/boot-status`) | Boot stages, mesh config (`derived_keys` redacted), store path |
| `POST /api/mesh/join` | Join or switch the channel of the running node |
| `POST /api/daemon/install` | Install the daemon (OS login service) |
| `GET /api/state` | Full node state |
| `GET /api/mesh` | Every node's latest beat, the Rtt matrix and Services |
| `POST /api/blob` | Put a base64 blob in the store (`~/.dialtone/blobs`) |
| `GET /api/blob?digest=...` | Blob bytes and metadata (`HEAD` also supported) |
| `POST /api/blob/share` | Put a blob in the store and return its `iroh-blobs://ticket/...` |
| `POST /api/blob/pull` | Pull a blob by ticket over QUIC into the store |
| `GET /api/processes` | Supervised processes with live PID / status |
| `GET /api/devices` | Devices connected to this node (cameras, microphones, keyboards, ...) |
| `POST /api/processes/blob` | Stage a program blob (or ticket) and run / stop it as a process; `"deploy_to_mesh": true` announces it to the mesh (`"deploy_targets"` to name nodes) |
| `POST /api/processes` | Same, and `{"name": ..., "desired_state": "removed"}` stops a process and forgets it (mesh-deployed copies follow) |
| `POST /api/probe` | Run one probe now, `{"all": true}` for a full probe (`GET` returns the latest); nodes check the mesh every 30s |
| `POST /api/restart` | Exit so the node's service starts it again on the binary now at its path (`dialtone join <invite>` uses it to replace a running node on Windows) |
| `GET /api/net` | Traffic since boot: socket bytes in and out, connections, gossip messages, neighbors, iroh-gossip data and control frames, and peer scores |
| `GET /api/details?node_id=…` | A node's devices and full probe report, fetched from that node (kept 10s) |


---

## 9. Environment Variables & Local Paths

| Variable / Path | Default | Purpose |
| :--- | :--- | :--- |
| `DIALTONE_STATE_DIR` / `DIALTONE_HOME` | `~/.dialtone` | Root state directory for config, identity, blobs, and staged executables |
| `DIALTONE_IROH_SECRET_KEY_FILE` | `~/.dialtone/iroh-secret-key` | Persistent 32-byte Ed25519 Iroh endpoint secret key (`0600` permissions) |
| `DIALTONE_API_TOKEN` | `~/.dialtone/api-token` | Bearer token required for all `POST` control API routes (and required when `--listen` is non-loopback) |
| `DIALTONE_HUD_DIR` | *(unset)* | Serve the HUD from this directory (e.g. `src/hud`) instead of the copy in the binary, uncached: HUD edits show on a browser reload with no rebuild or restart |
| `DIALTONE_CHANNEL` | `dialtone` | Default gossip channel name when `--channel` is not passed |
| `DIALTONE_SECRET` (`DIALTONE_SECRET_KEY`) | *(unset)* | Channel secret used to derive Argon2id `v2` channel keys on boot |
| `~/.dialtone/config.json` | — | Host-local mesh config (`0600`): Argon2id `derived_keys` (no plaintext secret), `seeds`, `allowlist`, `used_invite_nonces`, and supervised process specs |
| `~/.dialtone/api-token` | — | Auto-generated 256-bit local HTTP control API bearer token (`0600`) |
| `~/.dialtone/blobs/` | — | Blob store (iroh-blobs `FsStore`; blobs named by `sha256/<hex>` tags) |
| `~/.dialtone/run/` | — | Staged `0755` executables spawned by the blob process supervisor |
| `DIALTONE_AUTO_UPDATE` | *(on)* | `0` stops a node updating itself to new releases |
| `DIALTONE_RELEASE_URL` | GitHub releases | Where a node looks for releases (a mirror); they must still be signed with the release key |
| `DIALTONE_UPDATE_CHECK_SECS` | `3600` | How often a node asks for the latest release |
| `~/.dialtone/update.json` | — | Self-update state: the release on trial, the one kept, versions rolled back |
| `~/.dialtone/bin/dialtone.prev` | — | The binary that ran before the last update (what a rollback restores) |

---

## 10. Working on dialtone: `./dialtone.sh`

The Rust developer tasks are a small crate, `xtask/`, and `./dialtone.sh <task>` is the one entry point (a one-line wrapper for `cargo run -p xtask`). Those tasks need no Python, jq or curl; `test`, `dev` and `deploy` reach the test VMs with the system's `ssh` / `scp`, and `git` runs the leak gate. Only the `dialtone` binary is distributed and run.

`cargo test` covers each capability with real iroh endpoints (signed gossip between two nodes, blob pulls through the node's downloader, the handshake allowlist, a two-node probe, the supervisor and the API), and runs real nodes from the built binary on every OS: `tests/node.rs` (one node: CLI, secrets, allowlist, API auth, supervisor, blobs, probe, one-shot runs) and `tests/e2e.rs` (three nodes: mesh, gossip only in steady state, probes, mesh deploys, a direct link, a stopped node caught, an open channel joined by invite, a node that started while its seed was down, a seed that restarted) and `tests/update.rs` (self-update from a signed release: a healthy one kept, one that panics or never gets healthy rolled back, a node updated from a peer, a node with no service restarting itself; not on macOS, where the test releases would be unsigned).

**Rust runtime testing goes through one command, `./dialtone.sh test`.** The separate [installer fixture tests](install.md#installer-tests) use Python and run on each native CI platform without starting nodes. With no options it runs every test end to end on Linux VMs, never on the machine you type on: that machine only lints, packs the sources and drives the VMs over SSH. Options pick one part, or run on this machine instead (GitHub CI runs `test --here`).

```bash
./dialtone.sh test                  # everything: lint here; on the build VM the whole cargo test
                                    # suite and the release build; the rejoin test; every VM
                                    # installs that build and must pass its gossip probe on exactly
                                    # that binary, then a full probe; then 10 scale nodes per VM
                                    # as one mesh
./dialtone.sh test --scale 20       # ... with 20 scale nodes per VM (--scale 0 skips them)
./dialtone.sh test --only lint      # leak gate (no host names / NodeIds in git), domain language,
                                    # fmt and clippy
./dialtone.sh test --only suite     # just cargo test, on the build VM
./dialtone.sh test --only suite -- --test e2e   # just the three-node tests (anything after -- goes
                                                # to cargo test)
./dialtone.sh test --only rejoin    # a node on the previous signed release joins the live channel
                                    # by invite, goes away, rejoins and must update itself to the
                                    # newest release, having heard of it in a peer's beat
./dialtone.sh test --only scale --scale 20 --secs 60   # just the scale test on the VMs' installed
                                    # build: convergence time and traffic per node per VM
./dialtone.sh test --only probes    # every VM's latest probe in the live mesh; fails unless all pass
./dialtone.sh test --here           # on this machine instead: lint, cargo test, release build
./dialtone.sh test --here --only scale --scale 30   # 30 nodes on this machine; fails above
                                    # SCALE_BUDGET_KBPS kbit/s in or out per node when set
```

Two more tasks look after the VMs; neither tests anything:

```bash
./dialtone.sh dev       # set up every VM for development: C toolchain, pkg-config, git, curl (apt)
                        # and Rust (rustup) with rustfmt and clippy; skips what is already there
./dialtone.sh dev user@10.0.0.9     # ... or any machine you can SSH to
./dialtone.sh deploy    # build on the build VM and install on every VM, waiting for every probe
                        # (`test` already deploys the build it tested)
./dialtone.sh deploy --tag v0.5.1   # every VM downloads that release instead (SHA-256 checked)
```

The VMs come from `fleet.local.env` next to the script. It is never committed (`*.local.env` is ignored), so host names and addresses stay on your machine. Each VM runs a node as the systemd user service `dialtone` (`dialtone daemon install`); the build VM keeps its cargo target directory between runs, so only what changed is rebuilt, and every other VM gets the build VM's binary (so all VMs share its OS and architecture).

```bash
FLEET_NODES="vm-alpha vm-beta vm-gamma"          # every VM; deploy waits for all of their probes
BUILD_NODE="vm-alpha"                            # builds and runs the test suite (default: the first)
SSH_vm_alpha="-i $HOME/.ssh/id_vm user@203.0.113.10"   # SSH options and destination
SSH_vm_beta="user@203.0.113.11|-J vm-alpha user@10.0.0.2"   # alternatives; the first that answers wins
SSH_vm_gamma="user@203.0.113.12"
```

To check a single running node by hand, `./dialtone probe --all` runs every probe check on it: mesh, neighbors, beats, store, pulls from peers, programs and security.

**Releasing.** Bump `version` in `Cargo.toml`, commit, and push a tag `vX.Y.Z`. After the assets are available, update the default version in both installer scripts and the install documentation, keeping the published platform table accurate. The release workflow builds every main binary with `./dialtone.sh release build <target>` (the same command builds one here) and the Go plugins with `./dialtone.sh release plugins` (`logs`, `agent`, `autoscreen`, `loop`, `template`, plus `reconstruction` and `video` when `DIALTONE_PLUGIN_REPOS_TOKEN` can read those repos). `./dialtone.sh release manifest` then signs every `dialtone-*` binary into `dialtone-release.json` with the `DIALTONE_RELEASE_KEY` repository secret (it refuses a key whose public half is not the one in `src/update.rs`). Nodes install a plugin from that manifest only when the release version is strictly newer than the version recorded for the installed plugin. Running nodes pick the release up within the hour, or within a beat once any peer runs it.

**Build profiles.** `cargo build --release` is the everyday optimized build (no LTO, parallel and incremental codegen): `./dialtone.sh`, GitHub CI and deploys use it, and a one-file change rebuilds in about a second. Published binaries are built with `cargo build --profile dist` (size-optimized, fat LTO), which takes about a minute and only runs when a version is tagged.
