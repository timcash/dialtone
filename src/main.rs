use std::env;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dialtone::api::{
    default_boot_stages, load_or_create_api_token, serve_gateway_http_blocking,
    serve_http_blocking, validate_gateway_token, validate_listen_addr_security, NodeState,
};
use dialtone::blob::{Blobs, Store};
use dialtone::collect_node_diagnostics;
use dialtone::deploy::install_persistent_os_daemon;
use dialtone::mesh::{
    allow_peer_in_config_with_addrs, cached_local_public_ip_geo, default_arch, default_config_path,
    default_os, default_seeds, default_store_dir, derive_standby_topic_id,
    detect_default_node_name, load_mesh_config, new_secret, node_capabilities_for, node_role_for,
    normalize_channel_name, now_unix, parse_duration_secs, redeem_invite, revoke_peer_in_config,
    save_mesh_config, spawn_background_public_ip_geo_probe, validate_secret, Beat, ChannelKeys,
    LiveAllowlist, MeshControlCommand, SeedList, StoreStats, BEAT_INTERVAL_SECS, BEAT_SCHEMA,
    DEFAULT_CHANNEL_NAME, INVITE_PREFIX, SUMMARY_INTERVAL_SECS,
};
use dialtone::node::{
    advertised_endpoint_addr, attach_mdns_lookup, build_diagnostics, build_endpoint_builder,
    build_endpoint_builder_without_mdns, default_secret_key_path, load_or_create_secret_key_at,
    AllowlistHook, IrohRelayPolicy, IrohTransportConfig, IrohTransportDiagnostics,
};
use dialtone::stats::{sample_stats, StatsWindow};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::protocol::Router;
use iroh_gossip::{Gossip, ALPN as GOSSIP_ALPN};
use serde_json::json;

mod actors;

fn print_usage() {
    println!(
        "usage: dialtone [action] [flags]\n\n\
         Single-binary Iroh 1.5 + Rust mesh control plane, local status HUD, blob store & daemon.\n\
         Running `dialtone` with no arguments boots in dependency order and prints the local Web HUD URL.\n\n\
         actions:\n\
         \x20 up                       Start the node: HUD -> store -> Iroh QUIC -> mesh\n\
         \x20 join <invite>            Join a channel with an invite from any member (dialtone-invite-v2:...),\n\
         \x20                          install this binary and start the node at login (--once: only join; --invite-file <path> keeps invite out of argv)\n\
         \x20 join <secret>            Unlock (or start) a channel with its secret\n\
         \x20 channel create <name> [--allow shell,agent,logs] Create a channel and sign its seq=1 manifest\n\
         \x20 channel use <name|id>    Switch active channel back to any previously joined/created channel\n\
         \x20 channel list             List saved channels with local credentials\n\
         \x20 channel manifest [init|sign|show|allow <plugin>|deny <plugin>|revoke <node_id>|unrevoke <node_id>] Manage signed channel policy manifest\n\
         \x20 channel secret           Generate a new channel secret (dt-...)\n\
         \x20 channel allowlist [list|add|remove] [<node_id>] Manage the peer allowlist in ~/.dialtone/config.json\n\
         \x20 channel log [--channel <id>] [--follow|--no-follow] [--json] Stream the encrypted channel-scoped log (follows by default)\n\
         \x20 lease --scope <scope> [--type gcp_token|cf_token|channel_join|admin_exec|admin_shell] [--ttl 30m] [--hub <url>] [--out <file>] Request a temporary 1-tap email-approved credential lease\n\
         \x20 blob [share|pull] <arg>  Share a file or text as a blob, or pull a blob by ticket\n\
         \x20 link export <name> --udp|--tcp <ip:port>    Offer a local source to peers over a direct link\n\
         \x20 link import <node>/<name> --udp|--tcp <ip:port>  Open a peer's source and deliver it here\n\
         \x20 link [list|close <id>]   Show links (path direct or relay, Rtt, packets), or close one\n\
         \x20 invite [--ttl 24h]       Make an invite any node can join with until it expires (max 30d)\n\
         \x20 daemon [install|status]  install: put this binary in ~/.dialtone/bin, register the login\n\
         \x20                          service and start the node (a running one restarts into it)\n\
         \x20 probe [--all]            Run one probe now: the gossip checks (MSH, NBR, BEAT; nodes run them\n\
         \x20                          every 30s), and with --all the store, pulls, programs and security\n\
         \x20                          (STO, PUL, PRC, SEC)\n\
         \x20 exec [--node <peer>] [--shell auto|bash|powershell] [--follow|--no-follow] [--] <cmd...>  Stream a bash or PowerShell command on a node\n\
         \x20 plugin [list|install <name>|share <name>|release <name>|remove <name>] Manage, test-release, and install blob-backed plugins\n\
         \x20 service [start|stop|restart|status|logs|ls] <name> [-- <args...>] Supervise detached background plugin services across Linux/macOS/Windows\n\
         \x20 shell new <name> [--node <peer>] [--shell auto|bash|powershell] [--cwd <dir>] Start a persistent terminal session\n\
         \x20 shell send <name> [--node <peer>] [--timeout 30s] [--] <cmd...> Run a bash/ps1 command in a running session\n\
         \x20 shell capture <name> [--node <peer>] [--lines 100] Read scrollback output from a session\n\
         \x20 shell ls [--node <peer>] [--json] List running terminal sessions\n\
         \x20 shell attach <name> [--node <peer>] Attach interactively to a local or remote session\n\
         \x20 shell interrupt <name> [--node <peer>] Interrupt/reset a running session in place (keeps scrollback)\n\
         \x20 shell kill <name> [--node <peer>] Stop a running terminal session\n\
         \x20 status                   Print this node's NodeId and transport report\n\
         \x20 <plugin> [args...]       Run an installed plugin binary from ~/.dialtone/plugins/<plugin>/\n\
         \x20 version                  Print this binary's version (--version / -V)\n\
         \x20 help                     Show this help\n\n\
         flags:\n\
         \x20 --node <name>            Node name (default: saved config or hostname)\n\
         \x20 --listen <addr>          HUD and API listen address (default: 127.0.0.1:8788)\n\
         \x20 --api-token <token>      Explicit API bearer token for POST routes (default: ~/.dialtone/api-token)\n\
         \x20 --gateway-listen <addr>  Optional read-only Bearer-authenticated origin listener (e.g. 127.0.0.1:8790)\n\
         \x20 --gateway-token <token>  Bearer token (>= 16 chars) for --gateway-listen (or DIALTONE_GATEWAY_TOKEN / MESH_ORIGIN_TOKEN)\n\
         \x20 --channel <name>         Channel name (default: dialtone)\n\
         \x20 --secret <secret>        Channel secret (or set DIALTONE_SECRET)\n\
         \x20 --invite-file <path>     Read invite or secret for 'dialtone join' from file (or '-' for stdin)\n\
         \x20 --ttl <duration>         TTL for 'dialtone invite' / 'dialtone lease' (e.g. 15m, 1h, 7d)\n\
         \x20 --hub <url>              Grants hub URL for 'dialtone lease' (default: https://dialtone.earth)\n\
         \x20 --type <grant_type>      Grant type for 'dialtone lease' (gcp_token, cf_token, channel_join, admin_exec, admin_shell)\n\
         \x20 --scope <scope>          Scope for 'dialtone lease' (e.g. gcp:974113796451:youtube-publish, cf:dialtone-earth-test)\n\
         \x20 --out <file>             Output file (mode 0600) for decrypted 'dialtone lease' payload\n\
         \x20 --shell <shell>          Shell for 'dialtone exec' (auto, bash, powershell; aliases --bash, --powershell)\n\
         \x20 --cwd <dir>              Working directory for 'dialtone exec'\n\
         \x20 --timeout <duration>     Timeout for 'dialtone exec' (optional, no limit by default) / 'dialtone shell send' (default: 30s)\n\
         \x20 --ticket <uri>           Blob ticket URI for 'dialtone plugin install <plugin>'\n\
         \x20 --repo <owner/repo>      Plugin repo override for 'dialtone plugin install <plugin>' (default: dialtone.earth registry)\n\
         \x20 --file <path>            Local blob path for 'dialtone plugin install <plugin>'\n\
         \x20 --lines <n>              Number of scrollback lines for 'dialtone shell capture' (default: 100)\n\
         \x20 --addr <ip:port>         Direct address for 'dialtone channel allowlist add' (repeatable)\n\
         \x20 --force                  Pull over QUIC even if the blob is already in the store\n\
         \x20 --udp <ip:port>          'dialtone link': where the source sends (export) or packets go (import)\n\
         \x20 --tcp <ip:port>          'dialtone link': the service to connect to (export) or listen on (import)\n\
         \x20 --json                   Print JSON ('invite', 'lease', 'link list', 'exec', 'plugin', 'channel')\n\
         \x20 --once                   'up': boot, beat once and exit; 'join': only join, start nothing\n\
         \x20 --all                    'dialtone probe': also test the store, pulls, programs and security\n\n\
         transport (the default: relays on, no public DNS or DHT, Tailscale addresses left out):\n\
         \x20 --private-mesh           No relays: dial peers only at their direct addresses\n\
         \x20 --relay-only             Advertise only the relay, no direct addresses\n\
         \x20 --relay-url <url>        Use this Iroh relay instead of the public ones (repeatable)\n\
         \x20 --quic-port <port>       Bind the QUIC endpoint to this UDP port\n\
         \x20 --lan                    Also find peers on the local network (mDNS)\n\
         \x20 --allow-tailnet          Also use Tailscale addresses\n\
         \x20 DIALTONE_PROXY_FROM_ENV=1  Opt-in Iroh relay proxy from env + OS CA trust (keeps TLS verification on)"
    );
}

struct CliOptions {
    action: String,
    node: String,
    node_explicit: bool,
    listen: String,
    listen_explicit: bool,
    api_token: Option<String>,
    gateway_listen: Option<String>,
    gateway_token: Option<String>,
    channel: String,
    secret_key: Option<String>,
    daemon_subcmd: String,
    allowlist_subcmd: String,
    peer_target: Option<String>,
    peer_addrs: Vec<String>,
    blob_subcmd: String,
    blob_target: Option<String>,
    link_subcmd: String,
    link_target: Option<String>,
    link_udp: Option<String>,
    link_tcp: Option<String>,
    exec_shell: dialtone::exec::Shell,
    exec_cwd: Option<String>,
    exec_timeout_secs: Option<u64>,
    exec_command: Vec<String>,
    exec_admin: bool,
    exec_reason: Option<String>,
    require_exec_approval: bool,
    plugin_subcmd: String,
    plugin_name: Option<String>,
    plugin_args: Vec<String>,
    plugin_ticket: Option<String>,
    plugin_file: Option<String>,
    plugin_repo: Option<String>,
    service_subcmd: String,
    service_name: Option<String>,
    service_args: Vec<String>,
    shell_subcmd: String,
    shell_name: Option<String>,
    shell_lines: usize,
    shell_command: Vec<String>,
    log_channel: Option<String>,
    log_source: Option<String>,
    log_task_id: Option<String>,
    log_limit: Option<usize>,
    kv_args: Vec<String>,
    channel_subcmd: String,
    channel_manifest_subcmd: String,
    channel_manifest_admin_subcmd: String,
    channel_target: Option<String>,
    channel_allow: Vec<String>,
    manifest_min_version: Option<String>,
    manifest_digest: Option<String>,
    manifest_from: Vec<String>,
    manifest_file: Option<String>,
    manifest_hub: Option<String>,
    lease_type: Option<String>,
    lease_scope: Option<String>,
    lease_hub: Option<String>,
    lease_out: Option<String>,
    follow: bool,
    no_follow: bool,
    force: bool,
    json: bool,
    invite_ttl_secs: u64,
    once: bool,
    all: bool,
    invites: Vec<String>,
    transport: IrohTransportConfig,
}

fn parse_cli(args: Vec<String>) -> Result<CliOptions, String> {
    let saved = load_mesh_config(&default_config_path());
    let default_node = saved
        .node_name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(detect_default_node_name);
    let default_listen = saved
        .listen_addr
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "127.0.0.1:8788".to_string());
    let default_channel = env::var("DIALTONE_CHANNEL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| normalize_channel_name(Some(&saved.channel)));
    let env_secret = env::var("DIALTONE_SECRET")
        .or_else(|_| env::var("DIALTONE_SECRET_KEY"))
        .ok()
        .filter(|s| !s.trim().is_empty());

    let mut opts = CliOptions {
        action: "up".to_string(),
        node: default_node,
        node_explicit: false,
        listen: default_listen,
        listen_explicit: false,
        api_token: env::var("DIALTONE_API_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty()),
        gateway_listen: env::var("DIALTONE_GATEWAY_LISTEN")
            .ok()
            .filter(|s| !s.trim().is_empty()),
        gateway_token: env::var("DIALTONE_GATEWAY_TOKEN")
            .or_else(|_| env::var("MESH_ORIGIN_TOKEN"))
            .ok()
            .filter(|s| !s.trim().is_empty()),
        channel: default_channel,
        secret_key: env_secret.or(saved.secret_key),
        daemon_subcmd: "install".to_string(),
        allowlist_subcmd: "list".to_string(),
        peer_target: None,
        peer_addrs: Vec::new(),
        blob_subcmd: "share".to_string(),
        blob_target: None,
        link_subcmd: "list".to_string(),
        link_target: None,
        link_udp: None,
        link_tcp: None,
        exec_shell: dialtone::exec::Shell::Auto,
        exec_cwd: None,
        exec_timeout_secs: None,
        exec_command: Vec::new(),
        exec_admin: false,
        exec_reason: None,
        require_exec_approval: matches!(
            std::env::var("DIALTONE_REQUIRE_EXEC_APPROVAL")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes" | "on"
        ),
        plugin_subcmd: "list".to_string(),
        plugin_name: None,
        plugin_args: Vec::new(),
        plugin_ticket: None,
        plugin_file: None,
        plugin_repo: None,
        service_subcmd: "status".to_string(),
        service_name: None,
        service_args: Vec::new(),
        shell_subcmd: "ls".to_string(),
        shell_name: None,
        shell_lines: 100,
        shell_command: Vec::new(),
        log_channel: None,
        log_source: None,
        log_task_id: None,
        log_limit: None,
        kv_args: Vec::new(),
        channel_subcmd: String::new(),
        channel_manifest_subcmd: "show".to_string(),
        channel_manifest_admin_subcmd: "list".to_string(),
        channel_target: None,
        channel_allow: Vec::new(),
        manifest_min_version: None,
        manifest_digest: None,
        manifest_from: Vec::new(),
        manifest_file: None,
        manifest_hub: None,
        lease_type: None,
        lease_scope: None,
        lease_hub: None,
        lease_out: None,
        follow: false,
        no_follow: false,
        force: false,
        json: false,
        invite_ttl_secs: 86_400,
        once: false,
        all: false,
        invites: saved.invites,
        transport: IrohTransportConfig::default(),
    };

    let mut action_set = false;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "help" | "-h" | "--help" => {
                opts.action = "help".to_string();
                return Ok(opts);
            }
            "version" | "-V" | "--version" if !action_set => {
                opts.action = "version".to_string();
                return Ok(opts);
            }
            "channel" if !action_set => {
                opts.action = "channel".to_string();
                action_set = true;
                if let Some(sub) = args.get(idx + 1).filter(|s| !s.starts_with('-')) {
                    idx += 1;
                    opts.channel_subcmd = sub.clone();
                    if matches!(opts.channel_subcmd.as_str(), "create" | "use") {
                        if let Some(name) = args.get(idx + 1).filter(|s| !s.starts_with('-')) {
                            idx += 1;
                            opts.channel_target = Some(name.clone());
                        }
                    } else if opts.channel_subcmd == "manifest" {
                        if let Some(msub) = args.get(idx + 1).filter(|s| !s.starts_with('-')) {
                            idx += 1;
                            opts.channel_manifest_subcmd = msub.clone();
                            if opts.channel_manifest_subcmd == "admin" {
                                if let Some(asub) =
                                    args.get(idx + 1).filter(|s| !s.starts_with('-'))
                                {
                                    idx += 1;
                                    opts.channel_manifest_admin_subcmd = asub.clone();
                                    if matches!(
                                        opts.channel_manifest_admin_subcmd.as_str(),
                                        "add" | "remove" | "rm"
                                    ) {
                                        if let Some(pk) =
                                            args.get(idx + 1).filter(|s| !s.starts_with('-'))
                                        {
                                            idx += 1;
                                            opts.channel_target = Some(pk.clone());
                                        }
                                    }
                                }
                            } else if matches!(
                                opts.channel_manifest_subcmd.as_str(),
                                "allow"
                                    | "deny"
                                    | "revoke"
                                    | "unrevoke"
                                    | "deny-exec"
                                    | "allow-exec"
                                    | "apply"
                            ) {
                                if let Some(plug) =
                                    args.get(idx + 1).filter(|s| !s.starts_with('-'))
                                {
                                    idx += 1;
                                    opts.channel_target = Some(plug.clone());
                                }
                            }
                        }
                    } else if opts.channel_subcmd == "allowlist" {
                        if let Some(asub) = args.get(idx + 1).filter(|s| !s.starts_with('-')) {
                            idx += 1;
                            opts.allowlist_subcmd = asub.clone();
                            if matches!(opts.allowlist_subcmd.as_str(), "add" | "remove") {
                                if let Some(target) =
                                    args.get(idx + 1).filter(|s| !s.starts_with('-'))
                                {
                                    idx += 1;
                                    opts.peer_target = Some(target.clone());
                                }
                            }
                        }
                    }
                }
            }
            "--allow" if opts.action == "channel" => {
                idx += 1;
                let raw = args.get(idx).ok_or("missing --allow value")?;
                for part in raw.split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        opts.channel_allow.push(trimmed.to_string());
                    }
                }
            }
            "--min-version" if opts.action == "channel" => {
                idx += 1;
                opts.manifest_min_version =
                    Some(args.get(idx).ok_or("missing --min-version value")?.clone());
            }
            "--digest" if opts.action == "channel" => {
                idx += 1;
                opts.manifest_digest = Some(args.get(idx).ok_or("missing --digest value")?.clone());
            }
            "--file" if opts.action == "channel" => {
                idx += 1;
                opts.manifest_file = Some(args.get(idx).ok_or("missing --file value")?.clone());
            }
            "--hub" if opts.action == "channel" => {
                idx += 1;
                opts.manifest_hub = Some(args.get(idx).ok_or("missing --hub value")?.clone());
            }
            "--from" if opts.action == "channel" => {
                idx += 1;
                let raw = args.get(idx).ok_or("missing --from value")?;
                for part in raw.split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        opts.manifest_from.push(trimmed.to_string());
                    }
                }
            }
            "blob" if !action_set => {
                opts.action = "blob".to_string();
                action_set = true;
                if let Some(sub) = args.get(idx + 1) {
                    if !sub.starts_with('-') {
                        idx += 1;
                        opts.blob_subcmd = sub.clone();
                        if let Some(target) = args.get(idx + 1) {
                            if !target.starts_with('-') {
                                idx += 1;
                                opts.blob_target = Some(target.clone());
                            }
                        }
                    }
                }
            }
            "link" if !action_set => {
                opts.action = "link".to_string();
                action_set = true;
                if let Some(sub) = args.get(idx + 1).filter(|s| !s.starts_with('-')) {
                    idx += 1;
                    opts.link_subcmd = sub.clone();
                    if let Some(target) = args.get(idx + 1).filter(|s| !s.starts_with('-')) {
                        idx += 1;
                        opts.link_target = Some(target.clone());
                    }
                }
            }
            "--udp" => {
                idx += 1;
                opts.link_udp = Some(args.get(idx).ok_or("missing --udp value")?.clone());
            }
            "--tcp" => {
                idx += 1;
                opts.link_tcp = Some(args.get(idx).ok_or("missing --tcp value")?.clone());
            }
            "invite" if !action_set => {
                opts.action = "invite".to_string();
                action_set = true;
            }
            "lease" if !action_set => {
                opts.action = "lease".to_string();
                action_set = true;
            }
            "--type" if opts.action == "lease" => {
                idx += 1;
                opts.lease_type = Some(args.get(idx).ok_or("missing --type value")?.clone());
            }
            "--scope" if opts.action == "lease" => {
                idx += 1;
                opts.lease_scope = Some(args.get(idx).ok_or("missing --scope value")?.clone());
            }
            "--hub" if opts.action == "lease" => {
                idx += 1;
                opts.lease_hub = Some(args.get(idx).ok_or("missing --hub value")?.clone());
            }
            "--out" if opts.action == "lease" => {
                idx += 1;
                opts.lease_out = Some(args.get(idx).ok_or("missing --out value")?.clone());
            }
            "--follow" | "-f"
                if (opts.action == "channel" && opts.channel_subcmd == "log")
                    || opts.action == "exec" =>
            {
                opts.follow = true;
                opts.no_follow = false;
            }
            "--no-follow"
                if (opts.action == "channel" && opts.channel_subcmd == "log")
                    || opts.action == "exec" =>
            {
                opts.no_follow = true;
                opts.follow = false;
            }
            "--source" if opts.action == "channel" && opts.channel_subcmd == "log" => {
                idx += 1;
                opts.log_source = Some(args.get(idx).ok_or("missing --source value")?.clone());
            }
            "--task-id" if opts.action == "channel" && opts.channel_subcmd == "log" => {
                idx += 1;
                opts.log_task_id = Some(args.get(idx).ok_or("missing --task-id value")?.clone());
            }
            "--limit" if opts.action == "channel" && opts.channel_subcmd == "log" => {
                idx += 1;
                let raw = args.get(idx).ok_or("missing --limit value")?;
                opts.log_limit = Some(
                    raw.parse::<usize>()
                        .map_err(|e| format!("invalid --limit value: {e}"))?,
                );
            }
            "exec" if !action_set => {
                opts.action = "exec".to_string();
                action_set = true;
            }
            "plugin" if !action_set => {
                opts.action = "plugin".to_string();
                action_set = true;
                if let Some(sub) = args.get(idx + 1).filter(|s| !s.starts_with('-')) {
                    idx += 1;
                    opts.plugin_subcmd = sub.clone();
                    if let Some(name) = args.get(idx + 1).filter(|s| !s.starts_with('-')) {
                        idx += 1;
                        opts.plugin_name = Some(name.clone());
                    }
                }
            }
            "service" if !action_set => {
                opts.action = "service".to_string();
                action_set = true;
                if let Some(sub) = args.get(idx + 1).filter(|s| !s.starts_with('-')) {
                    idx += 1;
                    opts.service_subcmd = sub.clone();
                    if let Some(name) = args.get(idx + 1).filter(|s| !s.starts_with('-')) {
                        idx += 1;
                        opts.service_name = Some(name.clone());
                    }
                }
            }
            "shell" if !action_set => {
                opts.action = "shell".to_string();
                action_set = true;
                if let Some(sub) = args.get(idx + 1).filter(|s| !s.starts_with('-')) {
                    idx += 1;
                    opts.shell_subcmd = sub.clone();
                    if matches!(
                        opts.shell_subcmd.as_str(),
                        "new" | "send" | "capture" | "kill" | "attach" | "interrupt"
                    ) {
                        if let Some(name) = args.get(idx + 1).filter(|s| !s.starts_with('-')) {
                            idx += 1;
                            opts.shell_name = Some(name.clone());
                        }
                    }
                }
            }
            "--ticket" => {
                idx += 1;
                opts.plugin_ticket = Some(args.get(idx).ok_or("missing --ticket value")?.clone());
            }
            "--file" => {
                idx += 1;
                opts.plugin_file = Some(args.get(idx).ok_or("missing --file value")?.clone());
            }
            "--repo" => {
                idx += 1;
                opts.plugin_repo = Some(args.get(idx).ok_or("missing --repo value")?.clone());
            }
            "--lines" => {
                idx += 1;
                let raw = args.get(idx).ok_or("missing --lines value")?;
                opts.shell_lines = raw
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --lines value: {e}"))?;
            }
            "--shell" => {
                idx += 1;
                let raw = args.get(idx).ok_or("missing --shell value")?;
                opts.exec_shell = dialtone::exec::Shell::parse(raw)?;
            }
            "--bash" => {
                opts.exec_shell = dialtone::exec::Shell::Bash;
            }
            "--powershell" | "--pwsh" => {
                opts.exec_shell = dialtone::exec::Shell::Powershell;
            }
            "--cwd" => {
                idx += 1;
                opts.exec_cwd = Some(args.get(idx).ok_or("missing --cwd value")?.clone());
            }
            "--timeout" => {
                idx += 1;
                let raw = args.get(idx).ok_or("missing --timeout value")?;
                opts.exec_timeout_secs = Some(parse_duration_secs(raw)?);
            }
            "--admin" => {
                opts.exec_admin = true;
            }
            "--require-exec-approval" => {
                opts.require_exec_approval = true;
            }
            "--reason" => {
                idx += 1;
                let raw = args.get(idx).ok_or("missing --reason value")?;
                opts.exec_reason = Some(raw.clone());
            }
            "--" if opts.action == "exec" => {
                opts.exec_command.extend(args[idx + 1..].iter().cloned());
                break;
            }
            "--" if opts.action == "shell" => {
                opts.shell_command.extend(args[idx + 1..].iter().cloned());
                break;
            }
            "--" if opts.action == "service" => {
                opts.service_args.extend(args[idx + 1..].iter().cloned());
                break;
            }

            "up" if !action_set => {
                opts.action = "up".to_string();
                action_set = true;
            }
            "join" if !action_set => {
                opts.action = "join".to_string();
                action_set = true;
                if let Some(next_arg) = args.get(idx + 1) {
                    if !next_arg.starts_with('-') {
                        idx += 1;
                        if let Some((ch, pass)) = next_arg.split_once(':') {
                            if !ch.trim().is_empty()
                                && !pass.trim().is_empty()
                                && !next_arg.starts_with("iroh-gossip-v1:")
                                && !next_arg.starts_with("dialtone-gossip-v1:")
                                && !next_arg.starts_with(INVITE_PREFIX)
                                && !next_arg.starts_with(dialtone::mesh::OPEN_INVITE_PREFIX)
                            {
                                opts.channel = normalize_channel_name(Some(ch));
                                opts.secret_key = Some(pass.trim().to_string());
                            } else {
                                opts.secret_key = Some(next_arg.clone());
                            }
                        } else {
                            opts.secret_key = Some(next_arg.clone());
                        }
                    }
                }
            }
            "daemon" if !action_set => {
                opts.action = "daemon".to_string();
                action_set = true;
                if let Some(next_arg) = args.get(idx + 1) {
                    if !next_arg.starts_with('-') {
                        idx += 1;
                        opts.daemon_subcmd = next_arg.clone();
                    }
                }
            }
            cmd @ ("status" | "probe") if !action_set => {
                opts.action = cmd.to_string();
                action_set = true;
            }
            "kv" if !action_set => {
                opts.action = "kv".to_string();
                opts.kv_args = args[idx + 1..].to_vec();
                break;
            }
            "--node" => {
                idx += 1;
                opts.node = args.get(idx).ok_or("missing --node value")?.clone();
                opts.node_explicit = true;
            }
            "--listen" => {
                idx += 1;
                opts.listen = args.get(idx).ok_or("missing --listen value")?.clone();
                opts.listen_explicit = true;
            }
            "--api-token" => {
                idx += 1;
                opts.api_token = Some(args.get(idx).ok_or("missing --api-token value")?.clone());
            }
            "--gateway-listen" => {
                idx += 1;
                opts.gateway_listen = Some(
                    args.get(idx)
                        .ok_or("missing --gateway-listen value")?
                        .clone(),
                );
            }
            "--gateway-token" => {
                idx += 1;
                opts.gateway_token = Some(
                    args.get(idx)
                        .ok_or("missing --gateway-token value")?
                        .clone(),
                );
            }
            "--channel" => {
                idx += 1;
                let ch = args.get(idx).ok_or("missing --channel value")?;
                opts.channel = normalize_channel_name(Some(ch));
                opts.log_channel = Some(ch.trim().to_string());
            }
            "--secret" => {
                idx += 1;
                opts.secret_key = Some(args.get(idx).ok_or("missing --secret value")?.clone());
            }
            "--invite-file" => {
                idx += 1;
                let fpath = args.get(idx).ok_or("missing --invite-file value")?;
                let raw = if fpath == "-" {
                    let mut buf = String::new();
                    std::io::stdin()
                        .read_to_string(&mut buf)
                        .map_err(|e| format!("read invite from stdin: {e}"))?;
                    buf
                } else {
                    std::fs::read_to_string(fpath)
                        .map_err(|e| format!("read --invite-file '{fpath}': {e}"))?
                };
                let trimmed = raw.trim().to_string();
                if trimmed.is_empty() {
                    return Err(format!("--invite-file '{fpath}' is empty"));
                }
                opts.secret_key = Some(trimmed);
            }
            "--ttl" => {
                idx += 1;
                let raw_ttl = args.get(idx).ok_or("missing --ttl value")?;
                opts.invite_ttl_secs = parse_duration_secs(raw_ttl)?;
            }
            "--force" => {
                opts.force = true;
            }
            "--json" => {
                opts.json = true;
            }
            "--addr" => {
                idx += 1;
                let addr = args.get(idx).ok_or("missing --addr value")?.clone();
                opts.peer_addrs.push(addr);
            }
            "--allow-tailnet" => {
                opts.transport.exclude_tailnet = false;
            }
            "--private-mesh" => {
                opts.transport = IrohTransportConfig::private_mesh(opts.transport.quic_port);
            }
            "--quic-port" => {
                idx += 1;
                let raw_port = args.get(idx).ok_or("missing --quic-port value")?;
                let port = raw_port
                    .parse::<u16>()
                    .map_err(|e| format!("invalid --quic-port value: {e}"))?;
                opts.transport.quic_port = Some(port);
            }
            "--once" => {
                opts.once = true;
            }
            "--all" => {
                opts.all = true;
            }
            "--lan" => {
                opts.transport.local_discovery = true;
                opts.transport.profile = "lan_only".to_string();
            }
            "--no-lan" => {
                opts.transport.local_discovery = false;
            }
            "--relay-only" => {
                opts.transport.relay_mode = IrohRelayPolicy::RelayOnly;
                opts.transport.profile = "relay_only".to_string();
            }
            "--relay-url" => {
                idx += 1;
                let url = args.get(idx).ok_or("missing --relay-url value")?.clone();
                opts.transport.relay_urls.push(url);
            }
            other if other.starts_with("-psn_") => {
                // Ignore macOS Finder LaunchServices ProcessSerialNumber argument on double-click
            }
            other if opts.action == "exec" && !other.starts_with('-') => {
                opts.exec_command.push(other.to_string());
            }
            other if opts.action == "shell" && !other.starts_with('-') => {
                if opts.shell_name.is_none()
                    && matches!(
                        opts.shell_subcmd.as_str(),
                        "new" | "send" | "capture" | "kill" | "attach"
                    )
                {
                    opts.shell_name = Some(other.to_string());
                } else {
                    opts.shell_command.push(other.to_string());
                }
            }
            other if opts.action == "service" && !other.starts_with('-') => {
                if opts.service_name.is_none() {
                    opts.service_name = Some(other.to_string());
                } else {
                    opts.service_args.push(other.to_string());
                }
            }
            other
                if opts.action == "plugin"
                    && matches!(
                        opts.plugin_subcmd.as_str(),
                        "install" | "share" | "release" | "remove" | "rm"
                    )
                    && opts.plugin_name.is_none()
                    && !other.starts_with('-') =>
            {
                opts.plugin_name = Some(other.to_string());
            }
            other if !action_set && !other.starts_with('-') => {
                opts.action = "plugin-dispatch".to_string();
                opts.plugin_name = Some(other.to_string());
                opts.plugin_args = args[idx + 1..].to_vec();
                break;
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
        idx += 1;
    }

    Ok(opts)
}

fn self_beat(
    blobs: &Blobs,
    node: &str,
    node_id: &str,
    ticket: String,
    counter: u64,
    diag: IrohTransportDiagnostics,
) -> Beat {
    let resources = sample_stats(node, diag.bound_non_tailnet_ipv4.as_deref(), counter);
    let summary = blobs.summary();
    Beat {
        schema: BEAT_SCHEMA.to_string(),
        node: node.to_string(),
        node_id: node_id.to_string(),
        ticket,
        counter,
        updated_at_unix: now_unix(),
        kind: "regular".to_string(),
        beat_interval_secs: BEAT_INTERVAL_SECS,
        summary_interval_secs: SUMMARY_INTERVAL_SECS,
        heard: 0,
        inventory_version: 0,
        peer_rtt_ms: std::collections::BTreeMap::new(),
        neighbors: Vec::new(),
        summary_stats: None,
        os: default_os(),
        arch: default_arch(),
        role: node_role_for(node),
        capabilities: node_capabilities_for(node),
        capability_offers: Vec::new(),
        stats: resources,
        service_endpoints: Vec::new(),
        processes: Vec::new(),
        iroh_transport: diag,
        observed_remote_addrs: vec!["local:self".to_string()],
        tailnet_used: false,
        devices: Vec::new(),
        route_metrics: None,
        presence: None,
        version: dialtone::update::running_version().to_string(),
        geo_location: cached_local_public_ip_geo(),
        probe: None,
        store: Some(StoreStats {
            blob_keys: summary.blob_keys as u64,
            blob_bytes: summary.blob_bytes,
            latest_digest: summary.latest_digest,
        }),
        sent_unix_ms: 0,
    }
}

fn bind_local_web_listener(requested: &str, explicit: bool) -> Result<TcpListener, String> {
    if let Ok(l) = TcpListener::bind(requested) {
        return Ok(l);
    }
    if explicit {
        return TcpListener::bind(requested).map_err(|e| format!("bind {requested}: {e}"));
    }
    for port in 8788..=8799 {
        let candidate = format!("127.0.0.1:{port}");
        if let Ok(l) = TcpListener::bind(&candidate) {
            return Ok(l);
        }
    }
    TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind local web port: {e}"))
}

fn update_boot_stage(
    state: &Option<Arc<Mutex<NodeState>>>,
    step: u8,
    status: &str,
    detail: String,
) {
    if let Some(st_arc) = state {
        if let Ok(mut st) = st_arc.lock() {
            if let Some(stage) = st.boot_stages.iter_mut().find(|s| s.step == step) {
                stage.status = status.to_string();
                stage.detail = detail;
                stage.updated_at_unix = now_unix();
            }
        }
    }
}

/// Print `GET /api/links` as a table. A link over the relay is flagged: expect more latency.
fn print_links(resp: &serde_json::Value) {
    let text = |v: &serde_json::Value, k: &str| {
        v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string()
    };
    let rtt = |v: &serde_json::Value| {
        v.get("rtt_ms")
            .and_then(|r| r.as_f64())
            .map(|r| format!("{r:.1}ms"))
            .unwrap_or_else(|| "-".to_string())
    };
    let counters = |v: &serde_json::Value| {
        let c = &v["counters"];
        format!(
            "in {} pkts / out {} pkts, {} dropped",
            c["packets_in"], c["packets_out"], c["drops"]
        )
    };
    let path = |p: String| match p.as_str() {
        "relay" => "RELAY (slower: no direct path)".to_string(),
        "direct" => "DIRECT".to_string(),
        _ => "-".to_string(),
    };
    let empty = Vec::new();
    for e in resp["exports"].as_array().unwrap_or(&empty) {
        println!(
            "export {:<16} {} {:<22} {}",
            text(e, "name"),
            text(e, "kind"),
            text(e, "addr"),
            counters(e)
        );
        for v in e["viewers"].as_array().unwrap_or(&empty) {
            let id = text(v, "node_id");
            println!(
                "    viewer {}  {}  {}",
                id.get(..10).unwrap_or(&id),
                path(text(v, "path")),
                rtt(v)
            );
        }
    }
    for i in resp["imports"].as_array().unwrap_or(&empty) {
        let err = text(i, "error");
        println!(
            "import {:<24} {} -> {:<22} {:<10} {}  {}  {}{}",
            text(i, "id"),
            text(i, "kind"),
            text(i, "addr"),
            text(i, "state"),
            path(text(i, "path")),
            rtt(i),
            counters(i),
            if err.is_empty() {
                String::new()
            } else {
                format!("  ({err})")
            }
        );
    }
}

/// Send an HTTP GET/POST JSON request to an already-running local `dialtone` daemon.
fn local_daemon_http_json(
    listen_addr: &str,
    method: &str,
    path: &str,
    body_json: Option<&serde_json::Value>,
    api_token: &str,
    timeout_secs: u64,
) -> Result<serde_json::Value, String> {
    let sock_addr = listen_addr
        .parse::<std::net::SocketAddr>()
        .map_err(|e| format!("invalid listen address '{listen_addr}': {e}"))?;
    let mut stream = TcpStream::connect_timeout(&sock_addr, Duration::from_millis(800))
        .map_err(|e| format!("connect local daemon at http://{listen_addr}: {e}"))?;
    let io_timeout = (timeout_secs > 0).then(|| Duration::from_secs(timeout_secs));
    let _ = stream.set_read_timeout(io_timeout);
    let _ = stream.set_write_timeout(io_timeout);
    let payload = body_json
        .map(|v| serde_json::to_string(v).unwrap_or_default())
        .unwrap_or_default();
    let req = if method.eq_ignore_ascii_case("POST") {
        format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {api_token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            payload.len(),
            payload
        )
    } else {
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
    };
    let write_err = stream.write_all(req.as_bytes()).err();
    let mut resp_bytes = Vec::new();
    let read_res = stream.read_to_end(&mut resp_bytes);
    if resp_bytes.is_empty() {
        if let Some(e) = write_err {
            return Err(format!("write HTTP request to {listen_addr}: {e}"));
        }
        read_res.map_err(|e| format!("read HTTP response from {listen_addr}: {e}"))?;
    }
    let resp_str = String::from_utf8_lossy(&resp_bytes);
    let (headers, body) = resp_str
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("malformed HTTP response from {listen_addr}"))?;
    let parsed: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| format!("parse JSON response from {listen_addr}: {e} (body={body})"))?;
    if !headers.contains("200 OK") {
        let err_msg = parsed.get("error").and_then(|v| v.as_str()).unwrap_or(body);
        return Err(format!("daemon returned error ({headers}): {err_msg}"));
    }
    Ok(parsed)
}

enum ExecStreamHttpError {
    NotFound,
    Other(String),
}

/// Stream NDJSON `ExecStreamEvent` lines from `POST /api/exec/stream` on the local daemon,
/// flushing stdout/stderr chunks to the terminal as soon as they arrive.
fn local_daemon_http_exec_stream(
    listen_addr: &str,
    body_json: &serde_json::Value,
    api_token: &str,
    timeout_secs: u64,
    emit_ndjson: bool,
) -> Result<(i32, bool), ExecStreamHttpError> {
    use std::io::{BufRead, BufReader};

    let sock_addr = listen_addr.parse::<std::net::SocketAddr>().map_err(|e| {
        ExecStreamHttpError::Other(format!("invalid listen address '{listen_addr}': {e}"))
    })?;
    let mut stream =
        TcpStream::connect_timeout(&sock_addr, Duration::from_millis(800)).map_err(|e| {
            ExecStreamHttpError::Other(format!("connect local daemon at http://{listen_addr}: {e}"))
        })?;
    let _ = stream.set_nodelay(true);
    let io_timeout = (timeout_secs > 0).then(|| Duration::from_secs(timeout_secs));
    let _ = stream.set_read_timeout(io_timeout);
    let _ = stream.set_write_timeout(io_timeout);

    let payload = serde_json::to_string(body_json).unwrap_or_default();
    let req = format!(
        "POST /api/exec/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {api_token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    stream.write_all(req.as_bytes()).map_err(|e| {
        ExecStreamHttpError::Other(format!("write HTTP request to {listen_addr}: {e}"))
    })?;
    let _ = stream.flush();

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).map_err(|e| {
        ExecStreamHttpError::Other(format!("read HTTP status from {listen_addr}: {e}"))
    })?;
    let mut header_lines = Vec::new();
    loop {
        let mut h = String::new();
        let n = reader.read_line(&mut h).map_err(|e| {
            ExecStreamHttpError::Other(format!("read HTTP headers from {listen_addr}: {e}"))
        })?;
        if n == 0 || h == "\r\n" || h == "\n" {
            break;
        }
        header_lines.push(h);
    }

    if status_line.contains("404") {
        let mut rest = String::new();
        let _ = reader.read_to_string(&mut rest);
        if rest.contains("no node ") {
            let err_msg = serde_json::from_str::<serde_json::Value>(&rest)
                .ok()
                .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
                .unwrap_or(rest);
            return Err(ExecStreamHttpError::Other(err_msg));
        }
        return Err(ExecStreamHttpError::NotFound);
    }
    if !status_line.contains("200") {
        let mut rest = String::new();
        let _ = reader.read_to_string(&mut rest);
        let err_msg = serde_json::from_str::<serde_json::Value>(&rest)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
            .unwrap_or_else(|| rest.clone());
        return Err(ExecStreamHttpError::Other(format!(
            "daemon returned error ({}): {err_msg}",
            status_line.trim()
        )));
    }

    let mut exit_code = 0i32;
    let mut timed_out = false;
    let mut line = String::new();
    let mut stdout_handle = std::io::stdout();
    let mut stderr_handle = std::io::stderr();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).map_err(|e| {
            ExecStreamHttpError::Other(format!("read exec stream from {listen_addr}: {e}"))
        })?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ev: dialtone::exec::ExecStreamEvent = serde_json::from_str(trimmed)
            .map_err(|e| ExecStreamHttpError::Other(format!("decode exec stream event: {e}")))?;
        if emit_ndjson {
            let _ = writeln!(stdout_handle, "{trimmed}");
            let _ = stdout_handle.flush();
        }
        match ev {
            dialtone::exec::ExecStreamEvent::Stdout { data } => {
                if !emit_ndjson {
                    let _ = write!(stdout_handle, "{data}");
                    let _ = stdout_handle.flush();
                }
            }
            dialtone::exec::ExecStreamEvent::Stderr { data } => {
                if !emit_ndjson {
                    let _ = write!(stderr_handle, "{data}");
                    let _ = stderr_handle.flush();
                }
            }
            dialtone::exec::ExecStreamEvent::Error { error } => {
                return Err(ExecStreamHttpError::Other(error));
            }
            dialtone::exec::ExecStreamEvent::Exit {
                exit_code: code,
                timed_out: to,
                ..
            } => {
                exit_code = code;
                timed_out = to;
            }
        }
    }
    Ok((exit_code, timed_out))
}

/// Send `POST /api/mesh/join` to an already-running local `dialtone` HTTP server if reachable.
fn try_join_running_local_daemon(
    listen_addr: &str,
    channel: &str,
    secret: &str,
    invites: &[String],
    node: Option<&str>,
    api_token: &str,
) -> Option<serde_json::Value> {
    local_daemon_http_json(
        listen_addr,
        "POST",
        "/api/mesh/join",
        Some(&json!({
            "channel": channel,
            "secret": secret,
            "invite": invites.first().cloned().unwrap_or_default(),
            "node": node
        })),
        api_token,
        3,
    )
    .ok()
}

/// Present an open invite to the members it names, then save the channel keys and seeds they
/// hand back. Joining by invite makes this node part of an open channel, so any allowlist from
/// a previous channel is cleared.
async fn join_with_invite(opts: &CliOptions, raw: &str) -> Result<serde_json::Value, String> {
    let invite: dialtone::mesh::OpenInvite = raw.parse()?;
    if invite.expires_at_unix < now_unix() {
        return Err(
            "this invite has expired; ask a member for a new one ('dialtone invite')".to_string(),
        );
    }
    let secret_key = load_or_create_secret_key_at(&default_secret_key_path())?;
    let endpoint = build_endpoint_builder(&opts.transport)?
        .secret_key(secret_key)
        .bind()
        .await
        .map_err(|e| format!("bind iroh endpoint: {e}"))?;
    let node_id = endpoint.id().to_string();
    let answer = dialtone::join::redeem(&endpoint, &invite, Duration::from_secs(20)).await;
    endpoint.close().await;
    let answer = answer?;

    let state_dir = dialtone::mesh::default_state_dir();
    let path = default_config_path();
    let mut cfg = load_mesh_config(&path);
    let _ = dialtone::mesh::save_channel_credentials(&state_dir, &cfg);
    cfg.node_name = Some(opts.node.clone());
    cfg.listen_addr = Some(opts.listen.clone());
    let keys = cfg.apply_keys(&answer.channel, answer.derived_keys)?;
    let cid = keys.fingerprint();
    let cleared = std::mem::take(&mut cfg.allowlist).len();
    cfg.seeds = answer.seeds;
    let now = now_unix();
    cfg.updated_at_unix = now;
    save_mesh_config(&path, &cfg)?;
    let _ = dialtone::mesh::save_channel_credentials(&state_dir, &cfg);
    let _ =
        dialtone::channel_manifest::ensure_channel_local_meta(&state_dir, &cid, &keys.channel, now);
    let mut manifest_seq: Option<u64> = None;
    if let Some(ref m) = answer.manifest {
        if dialtone::channel_manifest::apply_incoming_manifest(&state_dir, &cid, m).is_ok() {
            manifest_seq = Some(m.seq);
        }
    }
    Ok(json!({
        "status": "joined",
        "node": opts.node,
        "node_id": node_id,
        "channel": keys.channel,
        "channel_fingerprint": cid,
        "manifest_seq": manifest_seq,
        "seeds": cfg.seeds.len(),
        "allowlist_cleared": cleared,
        "config_path": path
    }))
}

/// Ask the node answering on `listen` to restart, and wait until it has stopped and answers
/// again; false if it did not come back.
fn restart_running_node(listen: &str, token: &str) -> bool {
    let up = || local_daemon_http_json(listen, "GET", "/api/net", None, token, 2).is_ok();
    let within = |secs: u64, f: &dyn Fn() -> bool| {
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(secs) {
            if f() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        false
    };
    local_daemon_http_json(listen, "POST", "/api/restart", None, token, 5).is_ok()
        && within(20, &|| !up())
        && within(30, &up)
}

/// `dialtone daemon install`, and `dialtone join <invite>` after joining: put this binary in the
/// state directory and start the node, so it keeps running after this command and, in the
/// default state directory, starts at login. A node already running there restarts into the
/// new binary. Where no service can be installed (a container without systemd, say) the node
/// keeps itself running, and restarts after updates and crashes, but does not start at boot.
fn install_and_start(opts: &CliOptions) -> Result<(), String> {
    use dialtone::deploy::{
        custom_state_dir, place_binary, start_detached, start_service, stop_existing_supervisor,
    };
    let state = dialtone::mesh::default_state_dir();
    let log = state.join("daemon.log");
    let token = load_or_create_api_token().unwrap_or_default();
    let is_up = || local_daemon_http_json(&opts.listen, "GET", "/api/net", None, &token, 2).is_ok();
    let running = is_up();
    // Single-instance takeover: if a node is already serving on `opts.listen`, restart it cleanly
    // in place instead of spawning a second supervisor that fights over `~/.dialtone/blobs`.
    let start_without_service = |bin: &std::path::Path| -> Result<String, String> {
        if running {
            if restart_running_node(&opts.listen, &token) {
                return Ok("the running node restarted cleanly into the new binary".into());
            }
            if is_up() {
                return Ok("the running node is already healthy (skipped duplicate start)".into());
            }
            let _ = stop_existing_supervisor(&state);
        }
        let pid = start_detached(bin, &opts.node, &opts.listen, &log)?;
        Ok(format!("started it (pid {pid})"))
    };
    let bin = if custom_state_dir() {
        let bin = place_binary(&state)?;
        let how = start_without_service(&bin)?;
        println!(
            "Installed {}; {how}. DIALTONE_STATE_DIR is set, so it does not start at login.",
            bin.display()
        );
        bin
    } else {
        let rep =
            install_persistent_os_daemon(&opts.node, &opts.listen, opts.secret_key.as_deref())?;
        let bin = std::path::PathBuf::from(&rep.program_path);
        let service = if running && cfg!(windows) {
            local_daemon_http_json(&opts.listen, "POST", "/api/restart", None, &token, 5)?;
            println!(
                "Installed {}; the running node restarts into it.",
                bin.display()
            );
            true
        } else if rep.status == "installed_watchdog" {
            let how = start_without_service(&bin)?;
            println!("Installed {}; {how}. {}", bin.display(), rep.instructions);
            rep.survives_restarts
        } else if let Err(e) = start_service() {
            let how = start_without_service(&bin)?;
            println!(
                "Installed {}; {how}. It restarts itself after updates and crashes, but {e}, \
                 so it does not start at boot.",
                bin.display()
            );
            false
        } else {
            println!(
                "Installed {}; it runs now and starts at login ({}).",
                bin.display(),
                rep.service_unit_path
            );
            true
        };
        let mut cfg = load_mesh_config(&default_config_path());
        cfg.daemon_installed = service;
        cfg.daemon_service_path = Some(rep.service_unit_path.clone());
        cfg.updated_at_unix = now_unix();
        save_mesh_config(&default_config_path(), &cfg)?;
        bin
    };
    println!("  HUD:    http://{}", opts.listen);
    println!("  Status: {} status", bin.display());
    Ok(())
}

async fn run_node(mut opts: CliOptions) -> Result<(), String> {
    // Only the node that owns the state dir cleans its run dir and updates itself: one-shot
    // runs may share it with a running node.
    let owns_run_dir = !opts.once;
    let update_paths = dialtone::update::Paths::current().ok();
    if let Some(p) = update_paths
        .as_ref()
        .filter(|p| owns_run_dir && p.managed())
    {
        let var = |name: &str| env::var(name).ok();
        if !dialtone::update::has_service(&p.state_dir, std::process::id(), var) {
            let args: Vec<std::ffi::OsString> = env::args_os().skip(1).collect();
            return dialtone::supervisor::keep_running(&p.exe, &args, shutdown_signal()).await;
        }
    }
    let auto_update = owns_run_dir && update_paths.as_ref().is_some_and(dialtone::update::enabled);
    dialtone::disable_stdio_inheritance();
    if auto_update {
        if let Some(p) = &update_paths {
            dialtone::update::on_start(p);
        }
    }
    let config_path = default_config_path();
    let blob_dir = default_store_dir();
    // One-shot runs may share the state dir with a running node, which owns the store; they
    // get a private one instead.
    let blobs = if opts.once {
        Blobs::open_or_private(&blob_dir).await?
    } else {
        Blobs::open(&blob_dir).await?
    };
    let run_dir = blob_dir.parent().unwrap_or(&blob_dir).join("run");
    if owns_run_dir {
        let reaped = dialtone::supervisor::reap_stale_processes(&run_dir);
        if reaped > 0 {
            dialtone::dt_info!(
                "[supervisor] stopped {reaped} process tree(s) left by a previous run"
            );
        }
    }

    if !opts.once {
        spawn_background_public_ip_geo_probe();
    }

    validate_listen_addr_security(&opts.listen, opts.api_token.is_some())?;

    // =========================================================================
    // [BOOT 1/5] Local Runtime, Config & Stdout Logger
    // =========================================================================
    let mut saved_cfg = load_mesh_config(&config_path);
    if owns_run_dir {
        let mut keep: Vec<(String, String)> = saved_cfg
            .processes
            .iter()
            .map(|p| (p.name.clone(), p.digest.clone()))
            .collect();
        keep.push((
            dialtone::supervisor::PROBE_PROGRAM_NAME.to_string(),
            dialtone::blob::digest_of(dialtone::supervisor::probe_program_bytes()),
        ));
        let swept = dialtone::supervisor::sweep_run_dir(&run_dir, &keep);
        if swept > 0 {
            dialtone::dt_info!("[supervisor] deleted {swept} staged program(s) no process uses");
        }
    }
    if opts.channel == DEFAULT_CHANNEL_NAME && !saved_cfg.channel.trim().is_empty() {
        opts.channel = normalize_channel_name(Some(&saved_cfg.channel));
    }
    if opts.secret_key.is_none() && saved_cfg.secret_key.is_some() {
        opts.secret_key = saved_cfg.secret_key.clone();
    }
    for t in &saved_cfg.invites {
        if !opts.invites.contains(t) {
            opts.invites.push(t.clone());
        }
    }
    let active_channel = normalize_channel_name(Some(&opts.channel));
    let validated_secret = opts
        .secret_key
        .as_deref()
        .and_then(|raw| validate_secret(raw).ok());
    let active_keys: Option<ChannelKeys> = if let Some(ref pass) = validated_secret {
        Some(saved_cfg.apply_secret(&active_channel, pass))
    } else if saved_cfg.channel == active_channel {
        saved_cfg.active_channel_keys()
    } else {
        None
    };
    let has_mesh_credentials = active_keys.is_some();

    dialtone::dt_info!(
        "[BOOT 1/5] Local Runtime & Stdout Logger ................. [READY] (node={}, os={}/{})",
        opts.node,
        default_os(),
        default_arch()
    );

    // =========================================================================
    // [BOOT 2/5] Local Web HUD & Configuration Console (starts FIRST!)
    // =========================================================================
    let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel::<MeshControlCommand>();
    let mut local_web_url = format!("http://{}", opts.listen);

    let placeholder_diag = IrohTransportDiagnostics {
        profile: opts.transport.profile.clone(),
        endpoint_preset: opts.transport.preset_name().to_string(),
        relay_mode: if opts.transport.relay_mode == IrohRelayPolicy::Disabled {
            "disabled".to_string()
        } else {
            "default".to_string()
        },
        relay_config: opts.transport.relay_config_name().to_string(),
        relay_urls: opts.transport.relay_urls.clone(),
        persistent_identity: true,
        identity_key_path: Some(default_secret_key_path().to_string_lossy().to_string()),
        node_id: "booting-iroh-endpoint".to_string(),
        address_lookup_modes: opts.transport.active_lookup_modes(),
        ticket_addr_modes: vec!["relay".to_string(), "direct-ip".to_string()],
        exclude_tailnet: opts.transport.exclude_tailnet,
        bound_non_tailnet_ipv4: None,
        advertised_relay_urls: Vec::new(),
        advertised_ip_addrs: Vec::new(),
    };

    let shared_state: Option<Arc<Mutex<NodeState>>> = {
        // Persist the requested address, not an auto-fallback port that was only free this boot.
        let requested_listen = opts.listen.clone();
        let listener = bind_local_web_listener(&opts.listen, opts.listen_explicit)?;
        let bound_addr = listener.local_addr().map_err(|e| e.to_string())?;
        opts.listen = bound_addr.to_string();
        local_web_url = format!("http://{bound_addr}");

        let mut runtime_state = NodeState::new_live(
            &opts.node,
            &opts.action,
            &opts.listen,
            blobs.clone(),
            placeholder_diag.clone(),
        );
        if let Some(ref explicit_tok) = opts.api_token {
            runtime_state.api_token = explicit_tok.clone();
        } else if let Ok(tok) = load_or_create_api_token() {
            runtime_state.api_token = tok;
        }
        runtime_state.control_tx = Some(control_tx.clone());
        runtime_state.boot_stages = default_boot_stages(&opts.listen, &blob_dir);
        for stg in &mut runtime_state.boot_stages {
            if stg.step >= 3 {
                stg.status = "booting".to_string();
                stg.detail = "Initializing subsystem in dependency order...".to_string();
            }
        }
        let fp = if let Some(ref keys) = active_keys {
            keys.fingerprint()
        } else {
            format!("{active_channel}:locked-standby")
        };
        saved_cfg.node_name = Some(opts.node.clone());
        saved_cfg.listen_addr = Some(requested_listen);
        saved_cfg.channel = active_channel.clone();
        saved_cfg.configured = has_mesh_credentials;
        saved_cfg.channel_fingerprint = fp;
        saved_cfg.invites = opts.invites.clone();
        if opts.require_exec_approval {
            saved_cfg.require_exec_approval = true;
        }
        saved_cfg.updated_at_unix = now_unix();
        // A one-shot run may share the state dir with a running node: it leaves the config alone.
        if !opts.once {
            let _ = save_mesh_config(&config_path, &saved_cfg);
        }
        runtime_state.mesh_config = saved_cfg.clone();

        for mut saved_proc in saved_cfg.processes.clone() {
            if let Ok((verified_sha, staged_path)) =
                dialtone::supervisor::stage_program(&blobs, &saved_proc.name, &saved_proc.digest)
            {
                saved_proc.digest = verified_sha;
                saved_proc.path = staged_path.to_string_lossy().to_string();
            }
            if let Some(existing) = runtime_state
                .processes
                .iter_mut()
                .find(|p| p.name == saved_proc.name)
            {
                *existing = saved_proc;
            } else {
                runtime_state.processes.push(saved_proc);
            }
        }
        if !opts.once {
            let _ = dialtone::supervisor::ensure_probe_program(
                &blobs,
                &mut runtime_state.processes,
                None,
            );
        }
        runtime_state.reconcile_processes();

        if !opts.once {
            let mut boot_beat = self_beat(
                &blobs,
                &opts.node,
                "initializing-endpoint",
                "iroh-gossip-v1:booting".to_string(),
                0,
                placeholder_diag,
            );
            boot_beat.processes = runtime_state.processes.clone();
            runtime_state.nodes = vec![boot_beat];
        }

        let state = Arc::new(Mutex::new(runtime_state));
        let state_for_http = Arc::clone(&state);
        std::thread::spawn(move || {
            let _ = serve_http_blocking(listener, state_for_http, None);
        });

        if let Some(ref gw_addr) = opts.gateway_listen {
            let gw_token = validate_gateway_token(opts.gateway_token.as_deref().unwrap_or(""))?;
            let gw_listener = TcpListener::bind(gw_addr)
                .map_err(|e| format!("failed to bind gateway listener on {gw_addr}: {e}"))?;
            let state_for_gw = Arc::clone(&state);
            std::thread::spawn(move || {
                let _ = serve_gateway_http_blocking(gw_listener, state_for_gw, gw_token, None);
            });
            dialtone::dt_info!(
                "[BOOT 2/5] Read-Only Gateway Listener ................. [READY] http://{gw_addr}"
            );
        }

        dialtone::dt_info!(
            "[BOOT 2/5] Local Web HUD & Config Server ................. [READY] {local_web_url}"
        );
        dialtone::dt_info!(
            "DIALTONE // LOCAL NODE STATUS HUD ONLINE (3D globe runs at dialtone.earth)"
        );
        dialtone::dt_info!("Open Local Web UI: {local_web_url}");
        dialtone::dt_info!("Join Channel CLI: dialtone join <SECRET>");
        dialtone::dt_info!("Survive Restarts: dialtone daemon install");
        Some(state)
    };

    // =========================================================================
    // [BOOT 3/5] Content-Addressed Blob Store (iroh-blobs)
    // =========================================================================
    let probe_bytes = format!("dialtone-store-ready-{}", opts.node);
    let (probe_sha, _) = blobs.put(probe_bytes.as_bytes(), None).await?;
    update_boot_stage(
        &shared_state,
        3,
        "ready",
        format!(
            "Store active at {} (self-check {})",
            blobs.dir().display(),
            &probe_sha[..18]
        ),
    );
    dialtone::dt_info!(
        "[BOOT 3/5] Content-Addressed Blob Store (iroh-blobs) ..... [READY] {} (stage blobs via Web UI or POST /api/blob)",
        blobs.dir().display()
    );

    // =========================================================================
    // [BOOT 4/5] Iroh 1.5 QUIC Endpoint & Non-Tailnet Physical NIC
    // =========================================================================
    let key_path = default_secret_key_path();
    let secret_key = load_or_create_secret_key_at(&key_path)?;
    // Beats are signed with this Key; peers verify them against our NodeId.
    let node_key = secret_key.clone();
    // Enforced at the QUIC handshake for every protocol, and for beats and deploys below.
    let live_allowlist = LiveAllowlist::new(&saved_cfg.allowlist);
    let initial_cid = saved_cfg.active_channel_keys().map(|k| k.fingerprint());
    let live_revoked = LiveAllowlist::new(&dialtone::channel_manifest::revoked_nodes_for_channel(
        &dialtone::mesh::default_state_dir(),
        initial_cid.as_deref(),
    ));
    // On an open channel: NodeIds that sent a valid message, admitted to fetch, blobs, link.
    let members = LiveAllowlist::default();
    let memory_lookup = MemoryLookup::new();
    // Weak handles to the open gossip connections: their QUIC Rtt and path, read for free.
    let gossip_conns = dialtone::node::GossipConnections::default();
    let endpoint = build_endpoint_builder_without_mdns(&opts.transport)?
        .address_lookup(memory_lookup.clone())
        .secret_key(secret_key)
        .hooks(
            AllowlistHook::new(live_allowlist.clone())
                .with_members(members.clone())
                .with_revoked(live_revoked.clone())
                .with_gossip_connections(gossip_conns.clone()),
        )
        .bind()
        .await
        .map_err(|e| format!("bind iroh endpoint: {e}"))?;
    let mdns = if opts.transport.local_discovery && !opts.once {
        attach_mdns_lookup(&endpoint)
    } else {
        None
    };
    let node_id = endpoint.id().to_string();

    if opts.transport.relay_mode != IrohRelayPolicy::Disabled && !opts.once {
        let _ = tokio::time::timeout(Duration::from_secs(4), endpoint.online()).await;
    }

    // Remember message ids for three of the longest beat intervals: a beat still travelling
    // after iroh-gossip forgot its id would be delivered again (the default is 90s).
    let mut broadcast_config = iroh_gossip::BroadcastConfig::default();
    broadcast_config.message_id_retention =
        Duration::from_secs(3 * dialtone::mesh::MAX_BEAT_INTERVAL_SECS);
    let gossip = Gossip::builder()
        .max_message_size(65_536)
        .broadcast_config(broadcast_config)
        .spawn(endpoint.clone());
    if let Some(st) = shared_state.as_ref().and_then(|s| s.lock().ok()).as_mut() {
        st.gossip_metrics = Some(gossip.metrics().clone());
    }
    let blobs_proto = dialtone::blob::ChannelBlobsProtocol::new(
        active_keys
            .as_ref()
            .map(|k| k.fingerprint())
            .unwrap_or_else(|| format!("{active_channel}:locked-standby")),
        iroh_blobs::BlobsProtocol::new(blobs.api(), None),
        live_allowlist.clone(),
        members.clone(),
    );
    let links = dialtone::link::Links::new(endpoint.clone());
    if let Some(st) = shared_state.as_ref().and_then(|s| s.lock().ok()).as_mut() {
        st.links = Some(links.clone());
    }
    let joins = dialtone::join::Joins::new(
        endpoint.clone(),
        opts.transport.clone(),
        config_path.clone(),
    );
    if let Some(st) = shared_state.as_ref().and_then(|s| s.lock().ok()).as_mut() {
        st.joins = Some(joins.clone());
    }
    let shell_manager = shared_state
        .as_ref()
        .and_then(|s| s.lock().ok())
        .map(|st| st.shell_manager.clone())
        .unwrap_or_else(|| Arc::new(dialtone::shell::ShellManager::new(opts.node.clone())));
    let plugins_dir = dialtone::plugin::plugins_dir_for_store(blobs.dir());
    let state_dir = dialtone::mesh::default_state_dir();
    let active_cid = active_keys.as_ref().map(|k| k.fingerprint());
    let policy_guard = dialtone::channel_manifest::ChannelPolicyGuard::new(
        state_dir.clone(),
        active_cid.clone(),
        opts.node.clone(),
        Some(node_key.clone()),
    );
    let require_exec_approval = opts.require_exec_approval
        || dialtone::mesh::try_load_mesh_config(&config_path)
            .map(|c| c.require_exec_approval)
            .unwrap_or(false);
    if require_exec_approval {
        dialtone::dt_info!(
            "[security] --require-exec-approval active on '{}': all inbound remote exec/shell require Email/iOS Ed25519 approval lease",
            opts.node
        );
    }
    let admin_verifier =
        dialtone::admin_lease::AdminLeaseVerifier::from_state_dir(Some(&state_dir));
    let router = Router::builder(endpoint.clone())
        .accept(GOSSIP_ALPN, gossip.clone())
        .accept(iroh_blobs::ALPN, blobs_proto.clone())
        .accept(
            dialtone::fetch::ALPN,
            dialtone::fetch::FetchHandler::new(shared_state.clone()),
        )
        .accept(dialtone::link::ALPN, links)
        .accept(dialtone::join::ALPN, joins)
        .accept(
            dialtone::exec::ALPN,
            dialtone::exec::ExecHandler::with_verifier(opts.node.clone(), admin_verifier.clone())
                .with_policy(policy_guard.clone())
                .with_require_exec_approval(require_exec_approval),
        )
        .accept(
            dialtone::exec::STREAM_ALPN,
            dialtone::exec::ExecStreamHandler::with_verifier(
                opts.node.clone(),
                admin_verifier.clone(),
            )
            .with_policy(policy_guard.clone())
            .with_require_exec_approval(require_exec_approval),
        )
        .accept(
            dialtone::shell::ALPN,
            dialtone::shell::ShellHandler::new(shell_manager, blobs.clone(), plugins_dir)
                .with_verifier(admin_verifier)
                .with_policy(policy_guard.clone())
                .with_require_exec_approval(require_exec_approval),
        )
        .spawn();

    if let Some(st_arc) = &shared_state {
        if let Ok(mut st) = st_arc.lock() {
            st.node_key = Some(node_key.clone());
            st.policy_guard = Some(policy_guard.clone());
            st.live_revoked = live_revoked.clone();
            if let Some(ref keys) = active_keys {
                let cid = keys.fingerprint();
                let _ = dialtone::channel_manifest::ensure_channel_local_meta(
                    &state_dir,
                    &cid,
                    &keys.channel,
                    now_unix(),
                );
                let log_path = dialtone::channel_log::channel_log_path(&state_dir, &cid);
                if let Ok(store) =
                    dialtone::channel_log::ChannelLogStore::open(&log_path, cid.clone())
                {
                    let log_arc = Arc::new(Mutex::new(store));
                    st.channel_log = Some(log_arc.clone());
                    policy_guard.set_active_channel(Some(cid.clone()), Some(log_arc));
                }
                let kv_path = dialtone::channel_kv::channel_kv_path(&state_dir, &cid);
                if let Ok(kv_store) =
                    dialtone::channel_kv::ChannelKvStore::open(&kv_path, cid.clone())
                {
                    st.channel_kv = Some(Arc::new(Mutex::new(kv_store)));
                }
                if !opts.once {
                    st.reconcile_managed_plugins();
                }
            }
        }
    }
    if let Some(st_arc) = &shared_state {
        let bridge = Store::new(
            endpoint.clone(),
            blobs.clone(),
            memory_lookup.clone(),
            opts.transport.clone(),
        );
        let default_ticket = if !opts.once {
            bridge
                .share_blob(dialtone::supervisor::probe_program_bytes(), None)
                .ok()
                .map(|r| r.ticket_uri)
        } else {
            None
        };
        if let Ok(mut st) = st_arc.lock() {
            st.store = Some(bridge);
            if !opts.once {
                let _ = dialtone::supervisor::ensure_probe_program(
                    &blobs,
                    &mut st.processes,
                    default_ticket.as_deref(),
                );
                st.reconcile_processes();
            }
        }
    }

    let advertised = advertised_endpoint_addr(&endpoint.addr(), &opts.transport);
    let diagnostics = build_diagnostics(&opts.transport, &advertised, Some(&key_path), &node_id);

    update_boot_stage(
        &shared_state,
        4,
        "ready",
        format!(
            "Bound endpoint {}.. on physical IP {}",
            &node_id[..12],
            diagnostics
                .bound_non_tailnet_ipv4
                .as_deref()
                .unwrap_or("LAN/WAN")
        ),
    );
    dialtone::dt_info!(
        "[BOOT 4/5] Iroh 1.5 QUIC Endpoint (No-Tailnet NIC) ....... [READY] id={}.. ip={}",
        &node_id[..16],
        diagnostics
            .bound_non_tailnet_ipv4
            .as_deref()
            .unwrap_or("LAN/WAN")
    );

    // =========================================================================
    // [BOOT 5/5] Gossip Mesh & Channel Secret (iroh-gossip)
    // =========================================================================
    let mut invite_peer_addrs = Vec::new();
    if let Some(ref keys) = active_keys {
        let now = now_unix();
        let raw_tickets_snapshot = opts.invites.clone();
        let mut redeemed_any = false;
        for raw_t in &raw_tickets_snapshot {
            if raw_t.starts_with(INVITE_PREFIX) {
                if let Ok(parsed_inv) = raw_t.parse::<dialtone::mesh::Invite>() {
                    if let Ok(issuer_addr) =
                        redeem_invite(&parsed_inv, keys, &node_id, now, &mut saved_cfg)
                    {
                        invite_peer_addrs.push(issuer_addr);
                        redeemed_any = true;
                    }
                }
            }
        }
        if redeemed_any {
            let _ = save_mesh_config(&config_path, &saved_cfg);
        }
    }

    let (topic_id, channel_fp) = if let Some(ref keys) = active_keys {
        (keys.topic_id, keys.fingerprint())
    } else {
        (
            derive_standby_topic_id(&node_id),
            format!("{active_channel}:locked-standby"),
        )
    };

    let mut known_peer_addrs: std::collections::HashMap<iroh::EndpointId, iroh::EndpointAddr> =
        std::collections::HashMap::new();
    let mut joined_peer_ids: std::collections::HashSet<iroh::EndpointId> =
        std::collections::HashSet::new();
    let mut seed_ids = Vec::new();

    // Dial mesh seed peers once valid channel keys are active (either via relay or static direct IP).
    if has_mesh_credentials && !opts.once {
        for seed_addr in default_seeds() {
            let clean_seed = advertised_endpoint_addr(&seed_addr, &opts.transport);
            if clean_seed.id != endpoint.id()
                && (opts.transport.relay_mode != IrohRelayPolicy::Disabled
                    || clean_seed.ip_addrs().next().is_some())
            {
                if joined_peer_ids.insert(clean_seed.id) {
                    seed_ids.push(clean_seed.id);
                }
                known_peer_addrs.insert(clean_seed.id, clean_seed.clone());
                memory_lookup.add_endpoint_info(clean_seed);
            }
        }
    }

    if has_mesh_credentials {
        for peer_addr in invite_peer_addrs {
            let clean_addr = advertised_endpoint_addr(&peer_addr, &opts.transport);
            if clean_addr.id != endpoint.id() {
                if joined_peer_ids.insert(clean_addr.id) {
                    seed_ids.push(clean_addr.id);
                }
                known_peer_addrs.insert(clean_addr.id, clean_addr.clone());
            }
            memory_lookup.add_endpoint_info(clean_addr);
        }

        for raw_ticket in &opts.invites {
            if let Ok(parsed) = SeedList::from_str(raw_ticket) {
                for peer_addr in parsed.peers {
                    let clean_addr = advertised_endpoint_addr(&peer_addr, &opts.transport);
                    if clean_addr.id != endpoint.id() {
                        if joined_peer_ids.insert(clean_addr.id) {
                            seed_ids.push(clean_addr.id);
                        }
                        known_peer_addrs.insert(clean_addr.id, clean_addr.clone());
                    }
                    memory_lookup.add_endpoint_info(clean_addr);
                }
            }
        }
    }

    let initial_ticket = SeedList {
        topic: topic_id,
        peers: vec![advertised.clone()],
    }
    .to_text()?;

    let mut rolling_window = StatsWindow::new(SUMMARY_INTERVAL_SECS);
    let measured_peer_rtt_ms = std::collections::BTreeMap::new();

    let mut initial_self_beat = self_beat(
        &blobs,
        &opts.node,
        &node_id,
        initial_ticket,
        1,
        diagnostics.clone(),
    );
    initial_self_beat.kind = "summary".to_string();

    if let Some(st_arc) = &shared_state {
        if let Ok(mut st) = st_arc.lock() {
            st.reconcile_processes();
            initial_self_beat.processes = st.processes.clone();
            initial_self_beat.service_endpoints = st.service_endpoints.clone();
            initial_self_beat.probe = st.probe.clone();
        }
    }

    let init_restarts: u32 = initial_self_beat
        .processes
        .iter()
        .map(|p| p.restart_count)
        .sum();
    let now_init = now_unix();
    rolling_window.record_sample(
        now_init,
        &initial_self_beat.stats,
        &measured_peer_rtt_ms,
        init_restarts,
    );
    initial_self_beat.summary_stats = Some(rolling_window.summarize(now_init));

    if let Some(st_arc) = &shared_state {
        if let Ok(mut st) = st_arc.lock() {
            st.iroh_runtime = diagnostics.clone();
            st.stats = initial_self_beat.stats.clone();
            st.nodes = vec![initial_self_beat.clone()];
            st.refresh_live_alerts();
        }
    }

    let topic = gossip
        .subscribe(topic_id, seed_ids.clone())
        .await
        .map_err(|e| format!("subscribe gossip topic: {e}"))?;
    let (sender, receiver) = topic.split();
    if !seed_ids.is_empty() {
        let _ = tokio::time::timeout(
            Duration::from_millis(800),
            sender.join_peers(seed_ids.clone()),
        )
        .await;
    }

    if has_mesh_credentials {
        update_boot_stage(
            &shared_state,
            5,
            "ready",
            format!(
                "Unlocked '{}' channel ({}) with {} seeds",
                active_channel,
                channel_fp,
                seed_ids.len()
            ),
        );
        dialtone::dt_info!(
            "[BOOT 5/5] Gossip Mesh & Channel Secret ................ [READY] channel={} fp={} peers={}",
            active_channel,
            channel_fp,
            seed_ids.len()
        );
    } else {
        update_boot_stage(
            &shared_state,
            5,
            "setup_needed",
            format!(
                "Channel '{}' is secret-protected — enter secret at {} or run 'dialtone join <SECRET>'",
                active_channel, local_web_url
            ),
        );
        dialtone::dt_info!(
            "[BOOT 5/5] Gossip Mesh & Channel Secret ................ [SECRET REQUIRED]"
        );
        dialtone::dt_info!(
            "Enter the '{}' channel secret in the Web UI at {}",
            active_channel,
            local_web_url
        );
        dialtone::dt_info!("Or run in terminal: dialtone join <SECRET>");
    }

    if opts.once {
        let json = serde_json::to_string_pretty(&initial_self_beat).map_err(|e| e.to_string())?;
        println!("{json}");
        if let Some(ref keys) = active_keys {
            let msg = dialtone::mesh::Message::Beat(initial_self_beat.clone());
            if let Ok(enc) = dialtone::mesh::seal_message(&msg, keys, &node_key) {
                let _ = sender.broadcast(enc.into()).await;
            }
        }
        let _ = router.shutdown().await;
        blobs.close().await;
        return Ok(());
    }

    live_allowlist.replace(&saved_cfg.allowlist);
    let cancel = tokio_util::sync::CancellationToken::new();
    let ctx = actors::Ctx {
        node_id: node_id.clone(),
        endpoint: endpoint.clone(),
        memory_lookup: memory_lookup.clone(),
        transport: opts.transport.clone(),
        key_path: key_path.clone(),
        config_path: config_path.clone(),
        blobs: blobs.clone(),
        allowlist: live_allowlist.clone(),
        members,
        revoked: live_revoked.clone(),
        blobs_proto,
        state: shared_state.clone(),
        net: shared_state
            .as_ref()
            .and_then(|s| s.lock().ok().map(|st| st.net.clone()))
            .unwrap_or_default(),
        gossip_conns,
        scores: shared_state
            .as_ref()
            .and_then(|s| s.lock().ok().map(|st| st.scores.clone()))
            .unwrap_or_default(),
        cancel: cancel.clone(),
    };
    // A node run from its state dir's bin always has something that starts it again (a
    // service, or `keep_running` above); a development build only logs when it is stuck.
    let restarts = owns_run_dir && update_paths.as_ref().is_some_and(|p| p.managed());
    actors::spawn_watchdog(ctx.net.clone(), restarts);
    let actors = actors::spawn_all(
        ctx,
        actors::MeshStart {
            node: opts.node.clone(),
            node_key,
            gossip: gossip.clone(),
            sender,
            receiver,
            keys: active_keys,
            channel: active_channel,
            topic_id,
            seed_ids,
            known_peer_addrs,
            mdns,
            update: update_paths.clone().filter(|_| auto_update),
            control_rx,
        },
    );

    let signal_name = shutdown_signal().await;
    dialtone::dt_info!(
        "[shutdown] {signal_name} received; stopping processes and closing the endpoint"
    );
    cancel.cancel();
    for actor in actors {
        let _ = tokio::time::timeout(Duration::from_secs(5), actor).await;
    }

    // Graceful shutdown: stop every process tree, then close the endpoint.
    if let Some(st_arc) = &shared_state {
        if let Ok(st) = st_arc.lock() {
            if let Ok(mut sup) = st.supervisor.lock() {
                sup.shutdown_all();
            }
        }
    }
    // A stuck gossip layer never finishes shutting down (dialtone#26).
    if tokio::time::timeout(Duration::from_secs(5), router.shutdown())
        .await
        .is_err()
    {
        dialtone::dt_warn!("[shutdown] the endpoint did not close within 5s; exiting anyway");
    }
    blobs.close().await;
    Ok(())
}

#[cfg(unix)]
async fn recv_or_pending(signal: &mut Option<tokio::signal::unix::Signal>) {
    match signal {
        Some(s) => {
            s.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// Resolves with the name of the first shutdown signal: ctrl-c, or SIGTERM / SIGHUP on Unix.
async fn shutdown_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).ok();
        let mut hup = signal(SignalKind::hangup()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => "SIGINT",
            _ = recv_or_pending(&mut term) => "SIGTERM",
            _ = recv_or_pending(&mut hup) => "SIGHUP",
            _ = dialtone::update::restart_token().cancelled() => "update",
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => "ctrl-c",
            _ = dialtone::update::restart_token().cancelled() => "update",
        }
    }
}

fn request_admin_lease_via_auth(
    target: &str,
    action: &str,
    command: &str,
    caller_id: &str,
    reason: Option<&str>,
) -> Result<dialtone::admin_lease::AdminLease, String> {
    let hub_url = dialtone::lease::grants_hub_url(None);
    let cfg = load_mesh_config(&default_config_path());
    let channel = if cfg.channel.trim().is_empty() {
        "metal".to_string()
    } else {
        cfg.channel.trim().to_string()
    };
    let node_name = cfg
        .node_name
        .clone()
        .unwrap_or_else(|| "dialtone-node".to_string());
    let effective_caller = if caller_id.trim().is_empty() {
        load_or_create_secret_key_at(&default_secret_key_path())
            .map(|k| k.public().to_string())
            .unwrap_or_default()
    } else {
        caller_id.trim().to_string()
    };
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(dialtone::lease::request_admin_lease(
            &dialtone::lease::AdminLeaseRequestOpts {
                hub_url: &hub_url,
                channel: &channel,
                node_name: &node_name,
                caller_id: &effective_caller,
                target,
                action,
                command,
                reason,
                ttl_sec: 900,
                timeout_sec: 600,
            },
        ))
    })
}

#[tokio::main]
async fn main() {
    dialtone::update::ensure_rustls_crypto_provider();
    let args: Vec<String> = env::args().skip(1).collect();
    let opts = match parse_cli(args) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("dialtone: {err}");
            print_usage();
            std::process::exit(2);
        }
    };

    let result: Result<(), String> = match opts.action.as_str() {
        "help" => {
            print_usage();
            Ok(())
        }
        "version" => {
            println!("dialtone {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "blob" => (|| -> Result<(), String> {
            let api_token = opts
                .api_token
                .clone()
                .or_else(|| load_or_create_api_token().ok())
                .unwrap_or_default();
            match opts.blob_subcmd.as_str() {
                "share" | "push" | "stage" => {
                    let arg = opts.blob_target.as_deref().ok_or_else(|| {
                        "usage: dialtone blob share <file-path-or-payload>".to_string()
                    })?;
                    let path = PathBuf::from(arg);
                    let body = if path.exists() && path.is_file() {
                        let abs = std::fs::canonicalize(&path).unwrap_or(path);
                        json!({ "file_path": abs.to_string_lossy() })
                    } else {
                        let b64 = dialtone::base64_encode(arg.as_bytes());
                        json!({ "bytes_base64": b64 })
                    };
                    let resp = local_daemon_http_json(
                        &opts.listen,
                        "POST",
                        "/api/blob/share",
                        Some(&body),
                        &api_token,
                        120,
                    )?;
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                    Ok(())
                }
                "pull" | "fetch" | "get" => {
                    let ticket_uri = opts.blob_target.as_deref().ok_or_else(|| {
                        concat!("usage: dialtone blob pull <iroh-blobs://", "ticket/...#sha256:...> [--force]")
                            .to_string()
                    })?;
                    let resp = local_daemon_http_json(
                        &opts.listen,
                        "POST",
                        "/api/blob/pull",
                        Some(&json!({
                            "ticket_uri": ticket_uri,
                            "force": opts.force
                        })),
                        &api_token,
                        150,
                    )?;
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                    Ok(())
                }
                other => Err(format!(
                    "unknown blob subcommand {other:?}; use: dialtone blob [share|pull] <arg>"
                )),
            }
        })(),
        "link" => (|| -> Result<(), String> {
            let api_token = opts
                .api_token
                .clone()
                .or_else(|| load_or_create_api_token().ok())
                .unwrap_or_default();
            let call = |path: &str, body: serde_json::Value| {
                local_daemon_http_json(&opts.listen, "POST", path, Some(&body), &api_token, 20)
            };
            let resp = match opts.link_subcmd.as_str() {
                "export" => {
                    let name = opts.link_target.as_deref().ok_or(
                        "usage: dialtone link export <name> --udp <ip:port> | --tcp <ip:port>",
                    )?;
                    call(
                        "/api/links/export",
                        json!({ "name": name, "udp": opts.link_udp, "tcp": opts.link_tcp }),
                    )?
                }
                "import" => {
                    let (node, name) = opts
                        .link_target
                        .as_deref()
                        .and_then(|t| t.split_once('/'))
                        .ok_or("usage: dialtone link import <node>/<name> --udp <ip:port> | --tcp <ip:port>")?;
                    call(
                        "/api/links/import",
                        json!({ "node": node, "name": name, "udp": opts.link_udp, "tcp": opts.link_tcp }),
                    )?
                }
                "close" => {
                    let id = opts
                        .link_target
                        .as_deref()
                        .ok_or("usage: dialtone link close <name | node/name>")?;
                    call("/api/links/close", json!({ "id": id }))?
                }
                "list" | "status" => {
                    let resp =
                        local_daemon_http_json(&opts.listen, "GET", "/api/links", None, &api_token, 5)?;
                    if opts.json {
                        resp
                    } else {
                        print_links(&resp);
                        return Ok(());
                    }
                }
                other => {
                    return Err(format!(
                        "unknown link subcommand {other:?}; use: dialtone link [export|import|list|close]"
                    ))
                }
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&resp).unwrap_or_default()
            );
            Ok(())
        })(),
        "exec" => (|| -> Result<(), String> {
            let command = opts.exec_command.join(" ").trim().to_string();
            if command.is_empty() {
                return Err(
                    "usage: dialtone exec [--node <peer>] [--shell auto|bash|powershell] [--bash|--powershell] [--cwd <dir>] [--timeout <dur>] [--json] [--] <command...>"
                        .to_string(),
                );
            }
            let cfg = load_mesh_config(&default_config_path());
            let listen = match (&cfg.listen_addr, opts.listen_explicit) {
                (Some(saved), false) => saved.clone(),
                _ => opts.listen.clone(),
            };
            let api_token = opts
                .api_token
                .clone()
                .or_else(|| load_or_create_api_token().ok())
                .unwrap_or_default();
            let target_node = if opts.node_explicit {
                opts.node.clone()
            } else {
                String::new()
            };
            let admin_lease = if opts.exec_admin {
                let effective_target = if target_node.is_empty() {
                    cfg.node_name.clone().unwrap_or_else(|| opts.node.clone())
                } else {
                    target_node.clone()
                };
                let caller_id = local_daemon_http_json(&listen, "GET", "/api/status", None, &api_token, 5)
                    .ok()
                    .and_then(|v| v.get("diagnostics").and_then(|d| d.get("node_id")).and_then(|s| s.as_str()).map(str::to_string))
                    .unwrap_or_default();
                Some(request_admin_lease_via_auth(
                    &effective_target,
                    "exec",
                    &command,
                    &caller_id,
                    opts.exec_reason.as_deref(),
                )?)
            } else {
                None
            };
            let body = json!({
                "node": target_node,
                "shell": opts.exec_shell.as_str(),
                "command": command,
                "cwd": opts.exec_cwd,
                "timeout_secs": opts.exec_timeout_secs,
                "admin": opts.exec_admin,
                "admin_lease": admin_lease,
            });
            let http_timeout = opts
                .exec_timeout_secs
                .filter(|&s| s > 0)
                .map(|s| s.saturating_add(15))
                .unwrap_or(0);
            let want_stream = !opts.no_follow && (!opts.json || opts.follow);
            if want_stream {
                match local_daemon_http_exec_stream(
                    &listen,
                    &body,
                    &api_token,
                    http_timeout,
                    opts.json,
                ) {
                    Ok((exit_code, timed_out)) => {
                        if timed_out {
                            return Err("command timed out".to_string());
                        }
                        if exit_code != 0 {
                            std::process::exit(exit_code);
                        }
                        return Ok(());
                    }
                    Err(ExecStreamHttpError::NotFound) => {
                        // Older local daemon without /api/exec/stream: fall back to /api/exec.
                    }
                    Err(ExecStreamHttpError::Other(err)) => return Err(err),
                }
            }
            let resp = local_daemon_http_json(
                &listen,
                "POST",
                "/api/exec",
                Some(&body),
                &api_token,
                http_timeout,
            )?;
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&resp).unwrap_or_default()
                );
            } else {
                if let Some(out) = resp.get("stdout").and_then(|v| v.as_str()) {
                    print!("{out}");
                }
                if let Some(err) = resp.get("stderr").and_then(|v| v.as_str()) {
                    eprint!("{err}");
                }
            }
            let exit_code = resp.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(1) as i32;
            let timed_out = resp
                .get("timed_out")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if timed_out {
                return Err("command timed out".to_string());
            }
            if exit_code != 0 {
                std::process::exit(exit_code);
            }
            Ok(())
        })(),
        "plugin" => (async {
            let cfg = load_mesh_config(&default_config_path());
            let listen = match (&cfg.listen_addr, opts.listen_explicit) {
                (Some(saved), false) => saved.clone(),
                _ => opts.listen.clone(),
            };
            let api_token = opts
                .api_token
                .clone()
                .or_else(|| load_or_create_api_token().ok())
                .unwrap_or_default();
            match opts.plugin_subcmd.as_str() {
                "install" => {
                    let name = opts
                        .plugin_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or("usage: dialtone plugin install <plugin> [--ticket <ticket>] [--file <path>] [--repo <owner/repo>] [--force] [--json]")?;
                    let body = json!({
                        "name": name,
                        "ticket": opts.plugin_ticket,
                        "file": opts.plugin_file,
                        "repo": opts.plugin_repo,
                        "force": opts.force,
                    });
                    // Prefer the live daemon's HTTP API so we don't contend on store.lock;
                    // if no daemon is running and no peer ticket pull is requested, install offline directly.
                    let resp = match local_daemon_http_json(
                        &listen,
                        "POST",
                        "/api/plugins/install",
                        Some(&body),
                        &api_token,
                        60,
                    ) {
                        Ok(v) => v,
                        Err(daemon_err)
                            if daemon_err.contains("403")
                                || daemon_err.contains("not allowed by channel")
                                || daemon_err.contains("manifest")
                                || daemon_err.contains("min_version")
                                || daemon_err.contains("pinned") =>
                        {
                            return Err(daemon_err);
                        }
                        Err(daemon_err) if opts.plugin_ticket.is_none() => {
                            let state_dir = dialtone::mesh::default_state_dir();
                            let active_cid = cfg.active_channel_keys().map(|k| k.fingerprint());
                            let decision = dialtone::channel_manifest::check_plugin_allowed(
                                &state_dir,
                                active_cid.as_deref(),
                                name,
                                None,
                                None,
                            )?;
                            dialtone::channel_manifest::record_legacy_manifest_warning(
                                &state_dir,
                                &opts.node,
                                None,
                                None,
                                None,
                                &decision,
                            );
                            let store_dir = default_store_dir();
                            let plugins_dir = dialtone::plugin::plugins_dir_for_store(&store_dir);
                            let blobs = Blobs::open(&store_dir)
                                .await
                                .map_err(|e| format!("{daemon_err}; offline open failed: {e}"))?;
                            let res = if let Some(file_path) = opts.plugin_file.as_deref() {
                                dialtone::plugin::install_plugin_from_file_with_repo(
                                    &blobs,
                                    &plugins_dir,
                                    name,
                                    std::path::Path::new(file_path),
                                    opts.plugin_repo.as_deref(),
                                )
                            } else if let Some(repo_slug) = opts.plugin_repo.as_deref() {
                                dialtone::plugin::install_plugin_from_repo(
                                    &blobs,
                                    &plugins_dir,
                                    name,
                                    repo_slug,
                                )
                            } else {
                                dialtone::plugin::install_plugin_default(&blobs, &plugins_dir, name)
                            };
                            blobs.close().await;
                            let manifest = res?;
                            if let Err(err) = dialtone::channel_manifest::check_plugin_allowed(
                                &state_dir,
                                active_cid.as_deref(),
                                &manifest.name,
                                Some(&manifest.version),
                                Some(&manifest.blob_digest),
                            ) {
                                let _ = dialtone::plugin::remove_installed_plugin(
                                    &plugins_dir,
                                    &manifest.name,
                                );
                                return Err(err);
                            }
                            serde_json::to_value(&manifest).unwrap_or_default()
                        }
                        Err(err) => return Err(err),
                    };
                    if opts.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&resp).unwrap_or_default()
                        );
                    } else {
                        println!(
                            "installed plugin '{}' ({}) digest={} bytes={}",
                            resp.get("name").and_then(|v| v.as_str()).unwrap_or(name),
                            resp.get("kind").and_then(|v| v.as_str()).unwrap_or(""),
                            resp.get("blob_digest")
                                .and_then(|v| v.as_str())
                                .unwrap_or(""),
                            resp.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0),
                        );
                    }
                    Ok(())
                }
                "list" | "ls" => {
                    let resp = match local_daemon_http_json(
                        &listen,
                        "GET",
                        "/api/plugins",
                        None,
                        &api_token,
                        10,
                    ) {
                        Ok(v) => v,
                        Err(_) => {
                            let store_dir = default_store_dir();
                            let plugins_dir = dialtone::plugin::plugins_dir_for_store(&store_dir);
                            let blobs = Blobs::open(&store_dir).await?;
                            let list =
                                dialtone::plugin::list_installed_plugins(&blobs, &plugins_dir)?;
                            blobs.close().await;
                            json!({ "plugins": list })
                        }
                    };
                    if opts.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&resp).unwrap_or_default()
                        );
                    } else {
                        println!("{:<16} {:<10} {:<18} DIGEST", "PLUGIN", "VERIFIED", "KIND");
                        if let Some(arr) = resp.get("plugins").and_then(|v| v.as_array()) {
                            for item in arr {
                                let m = item.get("manifest").unwrap_or(item);
                                println!(
                                    "{:<16} {:<10} {:<18} {}",
                                    m.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                                    item.get("verified")
                                        .and_then(|v| v.as_bool())
                                        .unwrap_or(false),
                                    m.get("kind").and_then(|v| v.as_str()).unwrap_or(""),
                                    m.get("blob_digest")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or(""),
                                );
                            }
                        }
                    }
                    Ok(())
                }
                "share" => {
                    let name = opts
                        .plugin_name
                        .as_deref()
                        .ok_or("usage: dialtone plugin share <plugin> [--json]")?;
                    let resp = local_daemon_http_json(
                        &listen,
                        "POST",
                        "/api/plugins/share",
                        Some(&json!({ "name": name })),
                        &api_token,
                        20,
                    )?;
                    if opts.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&resp).unwrap_or_default()
                        );
                    } else {
                        println!(
                            "{}",
                            resp.get("ticket_uri")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                        );
                    }
                    Ok(())
                }
                "remove" | "rm" => {
                    let name = opts
                        .plugin_name
                        .as_deref()
                        .ok_or("usage: dialtone plugin remove <plugin>")?;
                    let resp = match local_daemon_http_json(
                        &listen,
                        "POST",
                        "/api/plugins/remove",
                        Some(&json!({ "name": name })),
                        &api_token,
                        10,
                    ) {
                        Ok(v) => v,
                        Err(_) => {
                            let plugins_dir =
                                dialtone::plugin::plugins_dir_for_store(&default_store_dir());
                            dialtone::plugin::remove_installed_plugin(&plugins_dir, name)?;
                            json!({ "status": "removed", "name": name })
                        }
                    };
                    if opts.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&resp).unwrap_or_default()
                        );
                    } else {
                        println!("removed plugin '{name}'");
                    }
                    Ok(())
                }
                "release" => {
                    let name = opts
                        .plugin_name
                        .as_deref()
                        .ok_or("usage: dialtone plugin release <plugin> [--json]")?;
                    let plugins_dir = dialtone::plugin::plugins_dir_for_store(&default_store_dir());
                    let resolved = dialtone::plugin::resolve_plugin_binary(&plugins_dir, name)
                        .map_err(|e| format!("resolve plugin '{name}': {e}"))?;
                    // 1. Run plugin self-test (Mode B offline) before sharing on the mesh.
                    let test_out = std::process::Command::new(&resolved.binary_path)
                        .args(["test", "--offline", "--json"])
                        .env("DIALTONE_PLUGIN_NAME", name)
                        .output()
                        .map_err(|e| format!("run plugin '{name}' self-test: {e}"))?;
                    if !test_out.status.success() {
                        let stderr = String::from_utf8_lossy(&test_out.stderr);
                        let stdout = String::from_utf8_lossy(&test_out.stdout);
                        return Err(format!(
                            "plugin '{name}' self-test failed (exit {:?}): {stderr}{stdout}",
                            test_out.status.code()
                        ));
                    }
                    // 2. Share verified plugin blob via live daemon.
                    let resp = local_daemon_http_json(
                        &listen,
                        "POST",
                        "/api/plugins/share",
                        Some(&json!({ "name": name })),
                        &api_token,
                        30,
                    )?;
                    let out = json!({
                        "ok": true,
                        "plugin": name,
                        "test_passed": true,
                        "digest": resolved.manifest.blob_digest,
                        "share": resp,
                    });
                    if opts.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&out).unwrap_or_default()
                        );
                    } else {
                        println!(
                            "released plugin '{name}' (test=PASS digest={} ticket={})",
                            resolved.manifest.blob_digest,
                            resp.get("ticket_uri")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                        );
                    }
                    Ok(())
                }
                "rollout" => {
                    let name = opts
                        .plugin_name
                        .as_deref()
                        .ok_or("usage: dialtone plugin rollout <plugin> --file <path> [--force] [--json]")?;
                    let file_path = opts
                        .plugin_file
                        .as_deref()
                        .ok_or("usage: dialtone plugin rollout <plugin> --file <path> [--force] [--json]")?;
                    let state_dir = dialtone::mesh::default_state_dir();
                    let store_dir = default_store_dir();
                    let plugins_dir = dialtone::plugin::plugins_dir_for_store(&store_dir);
                    let mut rollout_opts = dialtone::plugin::PluginRolloutOptions::from_file(
                        env!("CARGO_PKG_VERSION"),
                        std::path::Path::new(file_path),
                    )?;
                    rollout_opts.source_repo = opts.plugin_repo.clone();
                    rollout_opts.offline_args = vec![
                        "test".to_string(),
                        "--offline".to_string(),
                        "--json".to_string(),
                    ];
                    rollout_opts.force = opts.force;
                    let blobs = Blobs::open(&store_dir).await?;
                    let report = dialtone::plugin::rollout_plugin_ab(
                        &blobs,
                        &state_dir,
                        &plugins_dir,
                        name,
                        &rollout_opts,
                        None,
                    );
                    blobs.close().await;
                    let report = report?;
                    if opts.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&report).unwrap_or_default()
                        );
                    } else {
                        println!(
                            "rolled out plugin '{}' -> {} (digest={} offline_test={} elapsed={}ms)",
                            report.plugin,
                            report.active_slot.as_str(),
                            report.blob_digest,
                            report.offline_test_passed,
                            report.elapsed_ms
                        );
                    }
                    Ok(())
                }
                "rollback" => {
                    let name = opts
                        .plugin_name
                        .as_deref()
                        .ok_or("usage: dialtone plugin rollback <plugin> [--json]")?;
                    let plugins_dir =
                        dialtone::plugin::plugins_dir_for_store(&default_store_dir());
                    let restored =
                        dialtone::plugin::rollback_installed_plugin(&plugins_dir, name)?;
                    if opts.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&restored).unwrap_or_default()
                        );
                    } else {
                        println!(
                            "rolled back plugin '{}' to version {} ({})",
                            restored.name, restored.version, restored.blob_digest
                        );
                    }
                    Ok(())
                }
                other => Err(format!(
                    "unknown plugin subcommand '{other}' (expected list, install, share, release, rollout, rollback, or remove)"
                )),
            }
        }).await,
        "service" => (|| -> Result<(), String> {
            let state_dir = dialtone::mesh::default_state_dir();
            let plugins_dir = dialtone::plugin::plugins_dir_for_store(&default_store_dir());
            let resolve_plugin_or_saved =
                |name: &str, args_override: &[String]| -> Result<(Option<String>, String, Vec<String>), String> {
                    let existing = dialtone::service::load_managed_service(&state_dir, name).ok();
                    if let Ok(resolved) = dialtone::plugin::resolve_plugin_binary(&plugins_dir, name) {
                        let args = if !args_override.is_empty() {
                            args_override.to_vec()
                        } else if let Some(prev) = existing {
                            prev.args
                        } else {
                            vec!["serve".to_string()]
                        };
                        return Ok((
                            Some(name.to_string()),
                            resolved.binary_path.to_string_lossy().to_string(),
                            args,
                        ));
                    }
                    if let Some(prev) = existing {
                        let args = if !args_override.is_empty() {
                            args_override.to_vec()
                        } else {
                            prev.args
                        };
                        return Ok((prev.plugin, prev.binary, args));
                    }
                    Err(format!(
                        "plugin '{name}' is not installed and no saved service '{name}' exists"
                    ))
                };

            match opts.service_subcmd.as_str() {
                "start" | "up" => {
                    let name = opts
                        .service_name
                        .as_deref()
                        .ok_or("usage: dialtone service start <plugin|name> [-- <args...>] [--force] [--json]")?;
                    let (plugin, binary, args) =
                        resolve_plugin_or_saved(name, &opts.service_args)?;
                    let st = dialtone::service::start_managed_service(
                        &state_dir,
                        name,
                        plugin,
                        binary,
                        args,
                        opts.exec_cwd.clone(),
                        opts.force,
                    )?;
                    if opts.json {
                        println!("{}", serde_json::to_string_pretty(&st).unwrap_or_default());
                    } else {
                        println!(
                            "service '{}' started (alive={} pid={:?} restarts={} log={})",
                            st.name, st.alive, st.pid, st.restart_count, st.log_path
                        );
                    }
                    Ok(())
                }
                "restart" => {
                    let name = opts
                        .service_name
                        .as_deref()
                        .ok_or("usage: dialtone service restart <plugin|name> [-- <args...>] [--json]")?;
                    let (plugin, binary, args) =
                        resolve_plugin_or_saved(name, &opts.service_args)?;
                    let st = dialtone::service::start_managed_service(
                        &state_dir,
                        name,
                        plugin,
                        binary,
                        args,
                        opts.exec_cwd.clone(),
                        true,
                    )?;
                    if opts.json {
                        println!("{}", serde_json::to_string_pretty(&st).unwrap_or_default());
                    } else {
                        println!(
                            "service '{}' restarted (alive={} pid={:?} restarts={} log={})",
                            st.name, st.alive, st.pid, st.restart_count, st.log_path
                        );
                    }
                    Ok(())
                }
                "stop" => {
                    let name = opts
                        .service_name
                        .as_deref()
                        .ok_or("usage: dialtone service stop <name> [--json]")?;
                    let st = dialtone::service::stop_managed_service(&state_dir, name)?;
                    if opts.json {
                        println!("{}", serde_json::to_string_pretty(&st).unwrap_or_default());
                    } else {
                        println!("service '{}' stopped", st.name);
                    }
                    Ok(())
                }
                "status" | "ls" | "list" => {
                    if let Some(name) = opts.service_name.as_deref() {
                        let st = dialtone::service::managed_service_status(&state_dir, name)?;
                        if opts.json {
                            println!("{}", serde_json::to_string_pretty(&st).unwrap_or_default());
                        } else {
                            println!(
                                "{:<16} alive={:<5} pid={:<8} uptime={}s restarts={} log={}",
                                st.name,
                                st.alive,
                                st.pid.map(|p| p.to_string()).unwrap_or_else(|| "-".to_string()),
                                st.uptime_secs,
                                st.restart_count,
                                st.log_path
                            );
                        }
                    } else {
                        let list = dialtone::service::list_managed_services(&state_dir);
                        if opts.json {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&json!({ "services": list }))
                                    .unwrap_or_default()
                            );
                        } else if list.is_empty() {
                            println!("no managed services");
                        } else {
                            println!(
                                "{:<16} {:<6} {:<8} {:<10} {:<8} LOG",
                                "SERVICE", "ALIVE", "PID", "UPTIME", "RESTARTS"
                            );
                            for st in list {
                                println!(
                                    "{:<16} {:<6} {:<8} {:<10} {:<8} {}",
                                    st.name,
                                    st.alive,
                                    st.pid.map(|p| p.to_string()).unwrap_or_else(|| "-".to_string()),
                                    format!("{}s", st.uptime_secs),
                                    st.restart_count,
                                    st.log_path
                                );
                            }
                        }
                    }
                    Ok(())
                }
                "logs" => {
                    let name = opts
                        .service_name
                        .as_deref()
                        .ok_or("usage: dialtone service logs <name> [--lines N]")?;
                    let text = dialtone::service::read_managed_service_logs(
                        &state_dir,
                        name,
                        opts.shell_lines,
                    )?;
                    println!("{text}");
                    Ok(())
                }
                other => Err(format!(
                    "unknown service subcommand '{other}' (expected start, stop, restart, status, ls, or logs)"
                )),
            }
        })(),
        "shell" => (|| -> Result<(), String> {
            let cfg = load_mesh_config(&default_config_path());
            let listen = match (&cfg.listen_addr, opts.listen_explicit) {
                (Some(saved), false) => saved.clone(),
                _ => opts.listen.clone(),
            };
            let api_token = opts
                .api_token
                .clone()
                .or_else(|| load_or_create_api_token().ok())
                .unwrap_or_default();
            let target_node = if opts.node_explicit {
                opts.node.clone()
            } else {
                String::new()
            };

            let call_shell = |req: &dialtone::shell::ShellRequest,
                              http_timeout: u64|
             -> Result<serde_json::Value, String> {
                let body = json!({
                    "node": target_node,
                    "request": req,
                });
                local_daemon_http_json(
                    &listen,
                    "POST",
                    "/api/shell",
                    Some(&body),
                    &api_token,
                    http_timeout,
                )
            };

            match opts.shell_subcmd.as_str() {
                "new" => {
                    let name = opts
                        .shell_name
                        .clone()
                        .ok_or("usage: dialtone shell new <name> [--node <peer>] [--shell auto|bash|powershell] [--cwd <dir>]")?;
                    let admin_lease = if opts.exec_admin {
                        let effective_target = if target_node.is_empty() {
                            cfg.node_name.clone().unwrap_or_else(|| opts.node.clone())
                        } else {
                            target_node.clone()
                        };
                        let caller_id = local_daemon_http_json(&listen, "GET", "/api/status", None, &api_token, 5)
                            .ok()
                            .and_then(|v| v.get("diagnostics").and_then(|d| d.get("node_id")).and_then(|s| s.as_str()).map(str::to_string))
                            .unwrap_or_default();
                        Some(request_admin_lease_via_auth(
                            &effective_target,
                            "shell",
                            "",
                            &caller_id,
                            opts.exec_reason.as_deref(),
                        )?)
                    } else {
                        None
                    };
                    let req = dialtone::shell::ShellRequest::New {
                        name,
                        shell: opts.exec_shell,
                        cwd: opts.exec_cwd.clone(),
                        admin: opts.exec_admin,
                        admin_lease,
                    };
                    let resp = call_shell(&req, 20)?;
                    if opts.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&resp).unwrap_or_default()
                        );
                    } else if let Some(s) = resp.get("session") {
                        println!(
                            "session '{}' started on {} ({}/{}, pid={})",
                            s.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                            s.get("node").and_then(|v| v.as_str()).unwrap_or(""),
                            s.get("os").and_then(|v| v.as_str()).unwrap_or(""),
                            s.get("shell").and_then(|v| v.as_str()).unwrap_or(""),
                            s.get("pid").and_then(|v| v.as_u64()).unwrap_or(0),
                        );
                    }
                    Ok(())
                }
                "send" => {
                    let name = opts
                        .shell_name
                        .clone()
                        .ok_or("usage: dialtone shell send <name> [--node <peer>] [--timeout 30s] [--] <command...>")?;
                    let command = opts.shell_command.join(" ").trim().to_string();
                    if command.is_empty() {
                        return Err(
                            "usage: dialtone shell send <name> [--node <peer>] [--timeout 30s] [--] <command...>"
                                .to_string(),
                        );
                    }
                    let admin_lease = if opts.exec_admin {
                        let effective_target = if target_node.is_empty() {
                            cfg.node_name.clone().unwrap_or_else(|| opts.node.clone())
                        } else {
                            target_node.clone()
                        };
                        let caller_id = local_daemon_http_json(&listen, "GET", "/api/status", None, &api_token, 5)
                            .ok()
                            .and_then(|v| v.get("diagnostics").and_then(|d| d.get("node_id")).and_then(|s| s.as_str()).map(str::to_string))
                            .unwrap_or_default();
                        Some(request_admin_lease_via_auth(
                            &effective_target,
                            "shell",
                            &command,
                            &caller_id,
                            opts.exec_reason.as_deref(),
                        )?)
                    } else {
                        None
                    };
                    let shell_timeout = opts
                        .exec_timeout_secs
                        .unwrap_or(dialtone::shell::DEFAULT_TIMEOUT_SECS);
                    let req = dialtone::shell::ShellRequest::Send {
                        name,
                        command,
                        timeout_secs: Some(shell_timeout),
                        admin: opts.exec_admin,
                        admin_lease,
                    };
                    let resp = call_shell(&req, shell_timeout.saturating_add(15))?;
                    if opts.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&resp).unwrap_or_default()
                        );
                    } else if let Some(r) = resp.get("result") {
                        if let Some(out) = r.get("stdout").and_then(|v| v.as_str()) {
                            print!("{out}");
                        }
                        if let Some(err) = r.get("stderr").and_then(|v| v.as_str()) {
                            eprint!("{err}");
                        }
                    }
                    let r = resp.get("result").unwrap_or(&resp);
                    if r.get("timed_out").and_then(|v| v.as_bool()).unwrap_or(false) {
                        return Err("shell command timed out".to_string());
                    }
                    let exit_code = r.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                    if exit_code != 0 {
                        std::process::exit(exit_code);
                    }
                    Ok(())
                }
                "capture" => {
                    let name = opts
                        .shell_name
                        .clone()
                        .ok_or("usage: dialtone shell capture <name> [--node <peer>] [--lines 100]")?;
                    let req = dialtone::shell::ShellRequest::Capture {
                        name,
                        lines: Some(opts.shell_lines),
                    };
                    let resp = call_shell(&req, 15)?;
                    if opts.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&resp).unwrap_or_default()
                        );
                    } else if let Some(lines) = resp
                        .get("capture")
                        .and_then(|c| c.get("lines"))
                        .and_then(|v| v.as_array())
                    {
                        for line in lines {
                            if let Some(s) = line.as_str() {
                                println!("{s}");
                            }
                        }
                    }
                    Ok(())
                }
                "ls" | "list" => {
                    let resp = call_shell(&dialtone::shell::ShellRequest::List, 15)?;
                    if opts.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&resp).unwrap_or_default()
                        );
                    } else {
                        println!(
                            "{:<16} {:<12} {:<10} {:<8} {:<6} CMDS",
                            "SESSION", "SHELL", "OS", "PID", "ALIVE"
                        );
                        if let Some(sessions) = resp.get("sessions").and_then(|v| v.as_array()) {
                            for s in sessions {
                                println!(
                                    "{:<16} {:<12} {:<10} {:<8} {:<6} {}",
                                    s.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                                    s.get("shell").and_then(|v| v.as_str()).unwrap_or(""),
                                    s.get("os").and_then(|v| v.as_str()).unwrap_or(""),
                                    s.get("pid").and_then(|v| v.as_u64()).unwrap_or(0),
                                    s.get("alive").and_then(|v| v.as_bool()).unwrap_or(false),
                                    s.get("commands_run").and_then(|v| v.as_u64()).unwrap_or(0),
                                );
                            }
                        }
                    }
                    Ok(())
                }
                "interrupt" | "ctrl-c" => {
                    let name = opts
                        .shell_name
                        .clone()
                        .ok_or("usage: dialtone shell interrupt <name> [--node <peer>]")?;
                    let req = dialtone::shell::ShellRequest::Interrupt { name: name.clone() };
                    let resp = call_shell(&req, 15)?;
                    if opts.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&resp).unwrap_or_default()
                        );
                    } else {
                        println!("interrupted session '{name}'");
                    }
                    Ok(())
                }
                "kill" | "rm" => {
                    let name = opts
                        .shell_name
                        .clone()
                        .ok_or("usage: dialtone shell kill <name> [--node <peer>]")?;
                    let req = dialtone::shell::ShellRequest::Kill { name: name.clone() };
                    let resp = call_shell(&req, 15)?;
                    if opts.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&resp).unwrap_or_default()
                        );
                    } else {
                        println!("killed session '{name}'");
                    }
                    Ok(())
                }
                "attach" => {
                    let name = opts
                        .shell_name
                        .clone()
                        .ok_or("usage: dialtone shell attach <name> [--node <peer>]")?;
                    // Print recent scrollback first, like attaching to a tmux pane.
                    let cap = call_shell(
                        &dialtone::shell::ShellRequest::Capture {
                            name: name.clone(),
                            lines: Some(40),
                        },
                        15,
                    )?;
                    if let Some(lines) = cap
                        .get("capture")
                        .and_then(|c| c.get("lines"))
                        .and_then(|v| v.as_array())
                    {
                        for line in lines {
                            if let Some(s) = line.as_str() {
                                println!("{s}");
                            }
                        }
                    }
                    let peer_label = if target_node.is_empty() {
                        "local"
                    } else {
                        target_node.as_str()
                    };
                    let stdin = std::io::stdin();
                    let mut line = String::new();
                    loop {
                        print!("[dialtone:{peer_label}/{name}]> ");
                        let _ = std::io::stdout().flush();
                        line.clear();
                        match stdin.read_line(&mut line) {
                            Ok(0) => break,
                            Ok(_) => {
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                if trimmed == "detach" || trimmed == ":detach" {
                                    break;
                                }
                                let shell_timeout = opts
                                    .exec_timeout_secs
                                    .unwrap_or(dialtone::shell::DEFAULT_TIMEOUT_SECS);
                                let resp = call_shell(
                                    &dialtone::shell::ShellRequest::Send {
                                        name: name.clone(),
                                        command: trimmed.to_string(),
                                        timeout_secs: Some(shell_timeout),
                                        admin: false,
                                        admin_lease: None,
                                    },
                                    shell_timeout.saturating_add(15),
                                )?;
                                if let Some(r) = resp.get("result") {
                                    if let Some(out) = r.get("stdout").and_then(|v| v.as_str()) {
                                        print!("{out}");
                                    }
                                    if let Some(err) = r.get("stderr").and_then(|v| v.as_str()) {
                                        eprint!("{err}");
                                    }
                                }
                            }
                            Err(e) => return Err(format!("read stdin: {e}")),
                        }
                    }
                    Ok(())
                }
                other => Err(format!(
                    "unknown shell subcommand '{other}' (expected new, send, capture, ls, attach, or kill)"
                )),
            }
        })(),
        "probe" => (|| -> Result<(), String> {
            let api_token = opts
                .api_token
                .clone()
                .or_else(|| load_or_create_api_token().ok())
                .unwrap_or_default();
            let resp = local_daemon_http_json(
                &opts.listen,
                "POST",
                "/api/probe",
                Some(&json!({ "all": opts.all })),
                &api_token,
                if opts.all { 120 } else { 5 },
            )?;
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            Ok(())
        })(),
        "kv" => (|| -> Result<(), String> {
            fn pct_encode(s: &str) -> String {
                let mut out = String::with_capacity(s.len());
                for b in s.bytes() {
                    if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                        out.push(b as char);
                    } else {
                        out.push_str(&format!("%{b:02X}"));
                    }
                }
                out
            }
            let mut listen = opts.listen.clone();
            let mut api_token = opts.api_token.clone();
            let mut as_json = opts.json;
            let mut prefix = String::new();
            let mut mode = "lww".to_string();
            let mut rank: u64 = 0;
            let mut peer: Option<String> = None;
            let mut include_deleted = false;
            let mut positional: Vec<String> = Vec::new();
            let mut i = 0;
            while i < opts.kv_args.len() {
                match opts.kv_args[i].as_str() {
                    "--listen" => {
                        i += 1;
                        listen = opts.kv_args.get(i).ok_or("missing --listen value")?.clone();
                    }
                    "--api-token" => {
                        i += 1;
                        api_token = Some(opts.kv_args.get(i).ok_or("missing --api-token value")?.clone());
                    }
                    "--json" => as_json = true,
                    "--prefix" => {
                        i += 1;
                        prefix = opts.kv_args.get(i).ok_or("missing --prefix value")?.clone();
                    }
                    "--mode" => {
                        i += 1;
                        mode = opts.kv_args.get(i).ok_or("missing --mode value")?.clone();
                    }
                    "--rank" => {
                        i += 1;
                        rank = opts
                            .kv_args
                            .get(i)
                            .ok_or("missing --rank value")?
                            .parse::<u64>()
                            .map_err(|_| "invalid --rank integer".to_string())?;
                    }
                    "--peer" | "--node" => {
                        i += 1;
                        peer = Some(opts.kv_args.get(i).ok_or("missing --peer value")?.clone());
                    }
                    "--include-deleted" => include_deleted = true,
                    other => positional.push(other.to_string()),
                }
                i += 1;
            }
            let token = api_token
                .or_else(|| load_or_create_api_token().ok())
                .unwrap_or_default();
            let sub = positional.first().map(|s| s.as_str()).unwrap_or("list");
            match sub {
                "list" | "ls" => {
                    let mut path = format!(
                        "/api/kv?include_deleted={}",
                        if include_deleted { "1" } else { "0" }
                    );
                    if !prefix.is_empty() {
                        path.push_str("&prefix=");
                        path.push_str(&pct_encode(&prefix));
                    }
                    let resp = local_daemon_http_json(&listen, "GET", &path, None, &token, 10)?;
                    if as_json {
                        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                    } else if let Some(entries) = resp.get("entries").and_then(|v| v.as_array()) {
                        for e in entries {
                            let k = e.get("key").and_then(|v| v.as_str()).unwrap_or("");
                            let v = e.get("value").and_then(|v| v.as_str()).unwrap_or("");
                            let m = e.get("mode").and_then(|v| v.as_str()).unwrap_or("lww");
                            let del = e.get("deleted").and_then(|v| v.as_bool()).unwrap_or(false);
                            if del {
                                println!("{k}\t[DELETED]\tmode={m}");
                            } else {
                                println!("{k}\t{v}\tmode={m}");
                            }
                        }
                    }
                    Ok(())
                }
                "get" => {
                    let key = positional
                        .get(1)
                        .ok_or("usage: dialtone kv get <key> [--include-deleted] [--json]")?;
                    let path = format!(
                        "/api/kv/get?key={}&include_deleted={}",
                        pct_encode(key),
                        if include_deleted { "1" } else { "0" }
                    );
                    let resp = local_daemon_http_json(&listen, "GET", &path, None, &token, 10)?;
                    if as_json {
                        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                    } else if let Some(val) = resp
                        .get("entry")
                        .and_then(|e| e.get("value"))
                        .and_then(|v| v.as_str())
                    {
                        println!("{val}");
                    }
                    Ok(())
                }
                "put" | "set" => {
                    let key = positional
                        .get(1)
                        .ok_or("usage: dialtone kv put <key> <value> [--mode lww|monotonic|first_wins] [--rank N] [--json]")?;
                    let value = positional
                        .get(2)
                        .ok_or("usage: dialtone kv put <key> <value> [--mode lww|monotonic|first_wins] [--rank N] [--json]")?;
                    let resp = local_daemon_http_json(
                        &listen,
                        "POST",
                        "/api/kv/put",
                        Some(&json!({
                            "key": key,
                            "value": value,
                            "mode": mode,
                            "rank": rank
                        })),
                        &token,
                        10,
                    )?;
                    if as_json {
                        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                    } else {
                        let status = resp.get("status").and_then(|v| v.as_str()).unwrap_or("ok");
                        println!("{status} {key}");
                    }
                    Ok(())
                }
                "del" | "delete" | "rm" => {
                    let key = positional
                        .get(1)
                        .ok_or("usage: dialtone kv del <key> [--json]")?;
                    let resp = local_daemon_http_json(
                        &listen,
                        "POST",
                        "/api/kv/delete",
                        Some(&json!({ "key": key })),
                        &token,
                        10,
                    )?;
                    if as_json {
                        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                    } else {
                        let status = resp.get("status").and_then(|v| v.as_str()).unwrap_or("ok");
                        println!("{status} {key}");
                    }
                    Ok(())
                }
                "sync" => {
                    let mut payload = json!({});
                    if let Some(p) = peer {
                        payload["peer"] = json!(p);
                    }
                    if !prefix.is_empty() {
                        payload["prefix"] = json!(prefix);
                    }
                    let resp = local_daemon_http_json(
                        &listen,
                        "POST",
                        "/api/kv/sync",
                        Some(&payload),
                        &token,
                        15,
                    )?;
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                    Ok(())
                }
                other => Err(format!(
                    "unknown kv subcommand '{other}' (expected list, get, put, del, or sync)"
                )),
            }
        })(),
        "lease" => (async {
            let scope = opts
                .lease_scope
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("usage: dialtone lease --scope <scope> [--type gcp_token|cf_token|channel_join|admin_exec|admin_shell] [--channel metal|test] [--ttl 30m] [--hub https://dialtone.earth] [--reason <text>] [--out <file>] [--json]")?
                .to_string();
            let grant_type = opts
                .lease_type
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("gcp_token")
                .to_string();
            let state_dir = dialtone::mesh::default_state_dir();
            let key_path = default_secret_key_path();
            let secret_key = load_or_create_secret_key_at(&key_path)?;
            let node_id = secret_key.public().to_string();
            let ttl_sec = if opts.invite_ttl_secs == 86_400 {
                1800
            } else {
                opts.invite_ttl_secs.clamp(60, 3600)
            };
            let lease_opts = dialtone::lease::LeaseRequestOpts {
                hub_url: dialtone::lease::grants_hub_url(opts.lease_hub.as_deref()),
                node_id,
                node_name: opts.node.clone(),
                channel: opts.channel.clone(),
                grant_type,
                scope,
                reason: opts.exec_reason.clone().unwrap_or_default(),
                ttl_sec,
                timeout_sec: opts.exec_timeout_secs.unwrap_or(600),
                out_path: opts.lease_out.as_deref().map(PathBuf::from),
            };
            let outcome = dialtone::lease::request_and_poll_grant(&lease_opts, &state_dir).await?;
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&outcome).unwrap_or_default()
                );
            } else {
                println!(
                    "approved grant {} (channel={}, type={}, scope={}, expires_at={}, lease_verified={}, payload_path={})",
                    outcome.grant_id,
                    outcome.channel,
                    outcome.grant_type,
                    outcome.scope,
                    outcome.expires_at,
                    outcome.lease_verified,
                    outcome.payload_path.as_deref().unwrap_or("-")
                );
            }
            Ok::<(), String>(())
        })
        .await,
        "invite" => (|| -> Result<(), String> {
            // The running node makes the invite: it is the member a new node presents it to.
            let cfg = load_mesh_config(&default_config_path());
            let listen = match (&cfg.listen_addr, opts.listen_explicit) {
                (Some(saved), false) => saved.clone(),
                _ => opts.listen.clone(),
            };
            let api_token = opts
                .api_token
                .clone()
                .or_else(|| load_or_create_api_token().ok())
                .unwrap_or_default();
            // A node that has just started serves its API before its endpoint is up, and
            // answers "node not running" until then.
            let started = std::time::Instant::now();
            let mut body = json!({ "ttl_secs": opts.invite_ttl_secs });
            if let Some(ref req_ch) = opts.log_channel {
                body["channel"] = json!(req_ch);
            }
            let resp = loop {
                match local_daemon_http_json(
                    &listen,
                    "POST",
                    "/api/invites",
                    Some(&body),
                    &api_token,
                    10,
                ) {
                    Err(e)
                        if e.contains("node not running")
                            && started.elapsed() < Duration::from_secs(30) =>
                    {
                        std::thread::sleep(Duration::from_millis(500))
                    }
                    r => break r,
                }
            }
            .map_err(|e| format!("{e} (the node must be running: 'dialtone up')"))?;
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&resp).unwrap_or_default()
                );
            } else {
                println!(
                    "{}",
                    resp.get("invite")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                );
                let ch = resp.get("channel").and_then(|v| v.as_str()).unwrap_or_default();
                let cid = resp.get("channel_id").and_then(|v| v.as_str()).unwrap_or_default();
                let exp = resp.get("expires_at_unix").and_then(|v| v.as_u64()).unwrap_or_default();
                if cid.is_empty() {
                    eprintln!(
                        "Invite to channel '{ch}', valid until {exp} (unix). Any node joins with:\n  dialtone join <invite>"
                    );
                } else {
                    eprintln!(
                        "Invite to channel '{ch}' ({cid}), valid until {exp} (unix). Any node joins with:\n  dialtone join <invite>"
                    );
                }
                if let Some(warnings) = resp.get("warnings").and_then(|v| v.as_array()) {
                    for w in warnings.iter().filter_map(|v| v.as_str()) {
                        eprintln!("warning: {w}");
                    }
                }
            }
            Ok(())
        })(),
        "join"
            if opts
                .secret_key
                .as_deref()
                .is_some_and(|s| s.trim().starts_with(dialtone::mesh::OPEN_INVITE_PREFIX)) =>
        {
            let raw = opts.secret_key.clone().unwrap_or_default();
            match join_with_invite(&opts, &raw).await {
                Err(err) => {
                    eprintln!("dialtone: {err}");
                    std::process::exit(2);
                }
                Ok(report) => {
                    if opts.once {
                        println!("{}", serde_json::to_string_pretty(&report).unwrap());
                        Ok(())
                    } else {
                        println!(
                            "Joined channel '{}' ({}) as '{}'.",
                            report["channel"].as_str().unwrap_or_default(),
                            report["channel_fingerprint"].as_str().unwrap_or_default(),
                            opts.node
                        );
                        // Invite was already redeemed into config.json; never re-apply the
                        // dialtone-invite-v2:... string as a raw channel secret during daemon install.
                        let mut opts = opts;
                        opts.secret_key = None;
                        install_and_start(&opts)
                    }
                }
            }
        }
        "join" => {
            let Some(raw_secret) = opts
                .secret_key
                .clone()
                .or_else(|| opts.invites.first().cloned())
            else {
                eprintln!(
                    "dialtone: usage: dialtone join <SECRET> [--channel dialtone] [--listen 127.0.0.1:8788]"
                );
                std::process::exit(2);
            };
            let channel = normalize_channel_name(Some(&opts.channel));
            let secret = match validate_secret(&raw_secret) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("dialtone: {err}");
                    std::process::exit(2);
                }
            };
            let state_dir = dialtone::mesh::default_state_dir();
            let mut cfg = load_mesh_config(&default_config_path());
            let _ = dialtone::mesh::save_channel_credentials(&state_dir, &cfg);
            cfg.node_name = Some(opts.node.clone());
            cfg.listen_addr = Some(opts.listen.clone());
            let keys = cfg.apply_secret(&channel, &secret);
            let fp = keys.fingerprint();
            let topic_id = keys.topic_id;

            let key_path = default_secret_key_path();
            let self_ep_id = load_or_create_secret_key_at(&key_path)
                .ok()
                .map(|k| k.public().to_string())
                .unwrap_or_default();
            let now = now_unix();

            for t in &opts.invites {
                if t.starts_with(INVITE_PREFIX) {
                    let parsed_inv = match t.parse::<dialtone::mesh::Invite>() {
                        Ok(inv) => inv,
                        Err(err) => {
                            eprintln!("dialtone: {err}");
                            std::process::exit(2);
                        }
                    };
                    if let Err(err) = redeem_invite(&parsed_inv, &keys, &self_ep_id, now, &mut cfg)
                    {
                        eprintln!("dialtone: {err}");
                        std::process::exit(2);
                    }
                } else if !cfg.invites.contains(t) {
                    cfg.invites.push(t.clone());
                }
            }
            cfg.updated_at_unix = now;
            let _ = save_mesh_config(&default_config_path(), &cfg);
            let _ = dialtone::mesh::save_channel_credentials(&state_dir, &cfg);
            let _ = dialtone::channel_manifest::ensure_channel_local_meta(
                &state_dir,
                &fp,
                &channel,
                now,
            );

            let api_token = opts
                .api_token
                .clone()
                .or_else(|| load_or_create_api_token().ok())
                .unwrap_or_default();

            if let Some(resp) = try_join_running_local_daemon(
                &opts.listen,
                &channel,
                &secret,
                &opts.invites,
                if opts.node_explicit {
                    Some(opts.node.as_str())
                } else {
                    None
                },
                &api_token,
            ) {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "status": "joined_running_daemon",
                        "channel": channel,
                        "channel_fingerprint": fp,
                        "topic_id": topic_id.to_string(),
                        "daemon_response": resp
                    }))
                    .unwrap()
                );
                Ok(())
            } else if opts.once {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "status": "saved_mesh_config",
                        "node": opts.node,
                        "channel": channel,
                        "channel_fingerprint": fp,
                        "topic_id": topic_id.to_string(),
                        "config_path": default_config_path()
                    }))
                    .unwrap()
                );
                Ok(())
            } else {
                println!(
                    "[JOIN] Derived & saved v2 channel subkeys for '{}' channel ({}) — booting dialtone daemon & local Web HUD...",
                    channel, fp
                );
                run_node(opts).await
            }
        }
        "daemon" => {
            if opts.daemon_subcmd == "status" {
                let cfg = load_mesh_config(&default_config_path());
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "schema": "dialtone.daemon_status.v1",
                        "node": opts.node,
                        "listen": opts.listen,
                        "channel": cfg.channel,
                        "daemon_installed": cfg.daemon_installed,
                        "daemon_service_path": cfg.daemon_service_path,
                        "channel_fingerprint": cfg.channel_fingerprint,
                        "configured": cfg.configured
                    }))
                    .unwrap()
                );
                Ok(())
            } else {
                install_and_start(&opts)
            }
        }
        "status" => collect_node_diagnostics(&opts.transport).await.map(|diag| {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "schema": "dialtone.iroh_runtime.v1",
                    "owner": "dialtone-rust-daemon",
                    "steady_state_data_plane": "iroh-quic",
                    "node": opts.node,
                    "diagnostics": diag
                }))
                .unwrap()
            );
        }),
        "channel" => (|| -> Result<(), String> {
            let state_dir = dialtone::mesh::default_state_dir();
            let config_path = default_config_path();
            let mut cfg = load_mesh_config(&config_path);
            let listen = match (&cfg.listen_addr, opts.listen_explicit) {
                (Some(saved), false) => saved.clone(),
                _ => opts.listen.clone(),
            };
            let api_token = opts
                .api_token
                .clone()
                .or_else(|| load_or_create_api_token().ok())
                .unwrap_or_default();

            let broadcast_to_daemon = |manifest: &dialtone::channel_manifest::ChannelManifest| {
                let _ = local_daemon_http_json(
                    &listen,
                    "POST",
                    "/api/channel/manifest",
                    Some(&json!({ "manifest": manifest })),
                    &api_token,
                    5,
                );
            };

            match opts.channel_subcmd.as_str() {
                "create" => {
                    let raw_name = opts
                        .channel_target
                        .as_deref()
                        .ok_or("usage: dialtone channel create <name> [--allow task,shell,agent] [--json]")?;
                    let channel = normalize_channel_name(Some(raw_name));
                    let secret = new_secret();
                    let now = now_unix();
                    // Preserve the previously active channel's keys/seeds before switching config.json
                    // so users can always switch back with `dialtone channel use <name-or-id>`.
                    let _ = dialtone::mesh::save_channel_credentials(&state_dir, &cfg);
                    cfg.node_name = Some(opts.node.clone());
                    cfg.listen_addr = Some(listen.clone());
                    let keys = cfg.apply_secret(&channel, &secret);
                    let cid = keys.fingerprint();
                    cfg.seeds.clear();
                    cfg.allowlist.clear();
                    cfg.updated_at_unix = now;
                    save_mesh_config(&config_path, &cfg)?;
                    let _ = dialtone::mesh::save_channel_credentials(&state_dir, &cfg);
                    dialtone::channel_manifest::ensure_channel_local_meta(
                        &state_dir, &cid, &channel, now,
                    )?;
                    let admin_key =
                        dialtone::channel_manifest::load_channel_admin_key(&state_dir, &cid)?;
                    let manifest = dialtone::channel_manifest::ChannelManifest::new_signed(
                        &cid,
                        &channel,
                        &opts.channel_allow,
                        &admin_key,
                    )?;
                    let mpath =
                        dialtone::channel_manifest::save_channel_manifest(&state_dir, &manifest)?;
                    let _ = try_join_running_local_daemon(
                        &listen,
                        &channel,
                        &secret,
                        &[],
                        if opts.node_explicit {
                            Some(opts.node.as_str())
                        } else {
                            None
                        },
                        &api_token,
                    );
                    broadcast_to_daemon(&manifest);
                    if opts.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "status": "created",
                                "channel": channel,
                                "channel_id": cid,
                                "admin": manifest.admin,
                                "seq": manifest.seq,
                                "allowed_plugins": manifest.allowed_plugins,
                                "manifest_path": mpath,
                                "manifest": manifest,
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        println!(
                            "created channel '{}' ({}) with creator admin {} (seq={}, allowed=[{}])",
                            channel,
                            cid,
                            &manifest.admin[..manifest.admin.len().min(12)],
                            manifest.seq,
                            manifest.allowed_plugins.join(", ")
                        );
                    }
                    Ok(())
                }
                "use" => {
                    let target = opts
                        .channel_target
                        .as_deref()
                        .or(opts.log_channel.as_deref())
                        .ok_or("usage: dialtone channel use <name-or-channel-id> [--json]")?;
                    let _ = dialtone::mesh::save_channel_credentials(&state_dir, &cfg);
                    let creds = dialtone::mesh::load_channel_credentials(&state_dir, target)?;
                    let keys = cfg.apply_keys(&creds.channel, creds.derived_keys.clone())?;
                    let cid = keys.fingerprint();
                    cfg.seeds = creds.seeds.clone();
                    cfg.allowlist = creds.allowlist.clone();
                    let now = now_unix();
                    cfg.updated_at_unix = now;
                    save_mesh_config(&config_path, &cfg)?;
                    let _ = dialtone::mesh::save_channel_credentials(&state_dir, &cfg);
                    let _ = dialtone::channel_manifest::ensure_channel_local_meta(
                        &state_dir,
                        &cid,
                        &creds.channel,
                        now,
                    );
                    let daemon_running =
                        local_daemon_http_json(&listen, "GET", "/api/net", None, &api_token, 2)
                            .is_ok();
                    let restarted = if daemon_running {
                        restart_running_node(&listen, &api_token)
                    } else {
                        false
                    };
                    if opts.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "status": "switched",
                                "channel": creds.channel,
                                "channel_id": cid,
                                "seeds": cfg.seeds.len(),
                                "allowlist": cfg.allowlist.len(),
                                "daemon_running": daemon_running,
                                "daemon_restarted": restarted,
                                "config_path": config_path,
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        println!(
                            "switched active channel to '{}' ({}) [seeds={}, daemon_restarted={}]",
                            creds.channel,
                            cid,
                            cfg.seeds.len(),
                            restarted
                        );
                    }
                    Ok(())
                }
                "list" | "ls" => {
                    let _ = dialtone::mesh::save_channel_credentials(&state_dir, &cfg);
                    let active_cid = cfg
                        .active_channel_keys()
                        .map(|k| k.fingerprint())
                        .unwrap_or_default();
                    let saved = dialtone::mesh::list_saved_channel_credentials(&state_dir);
                    if opts.json {
                        let rows: Vec<serde_json::Value> = saved
                            .iter()
                            .map(|c| {
                                json!({
                                    "channel": c.channel,
                                    "channel_id": c.channel_id,
                                    "active": c.channel_id == active_cid,
                                    "seeds": c.seeds.len(),
                                    "allowlist": c.allowlist.len(),
                                    "updated_at_unix": c.updated_at_unix,
                                })
                            })
                            .collect();
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "active_channel_id": active_cid,
                                "channels": rows,
                            }))
                            .unwrap_or_default()
                        );
                    } else if saved.is_empty() {
                        println!("no saved channels found");
                    } else {
                        for c in &saved {
                            let mark = if c.channel_id == active_cid { "*" } else { " " };
                            println!(
                                "{mark} {} ({}) seeds={}",
                                c.channel,
                                c.channel_id,
                                c.seeds.len()
                            );
                        }
                    }
                    Ok(())
                }
                "manifest" => {
                    let target_cid = opts
                        .log_channel
                        .clone()
                        .or_else(|| cfg.active_channel_keys().map(|k| k.fingerprint()))
                        .or_else(|| {
                            let fp = cfg.channel_fingerprint.trim();
                            if !fp.is_empty()
                                && fp != "unconfigured"
                                && !fp.ends_with(":locked-standby")
                            {
                                Some(fp.to_string())
                            } else {
                                None
                            }
                        })
                        .ok_or("no active channel configured; join or create a channel first, or pass --channel <channel_id>")?;
                    let channel_name = dialtone::channel_manifest::load_channel_local_meta(
                        &state_dir,
                        &target_cid,
                    )
                    .map(|m| m.name)
                    .unwrap_or_else(|| cfg.channel.clone());

                    match opts.channel_manifest_subcmd.as_str() {
                        "init" => {
                            let admin_key = dialtone::channel_manifest::load_channel_admin_key(
                                &state_dir,
                                &target_cid,
                            )?;
                            let local_pub = admin_key.public().to_string();
                            if let Some(existing) =
                                dialtone::channel_manifest::load_channel_manifest(
                                    &state_dir,
                                    &target_cid,
                                )?
                            {
                                if !existing.admin.eq_ignore_ascii_case(&local_pub) {
                                    return Err(format!(
                                        "refusing manifest init for '{target_cid}': manifest already owned by admin {}",
                                        existing.admin
                                    ));
                                }
                                return Err(format!(
                                    "channel '{target_cid}' manifest already initialized at seq {}; use 'dialtone channel manifest allow|deny|sign'",
                                    existing.seq
                                ));
                            }
                            let manifest =
                                dialtone::channel_manifest::ChannelManifest::new_signed(
                                    &target_cid,
                                    &channel_name,
                                    &opts.channel_allow,
                                    &admin_key,
                                )?;
                            let mpath = dialtone::channel_manifest::save_channel_manifest(
                                &state_dir,
                                &manifest,
                            )?;
                            let _ = dialtone::channel_manifest::ensure_channel_local_meta(
                                &state_dir,
                                &target_cid,
                                &channel_name,
                                now_unix(),
                            );
                            broadcast_to_daemon(&manifest);
                            if opts.json {
                                println!(
                                    "{}",
                                    serde_json::to_string_pretty(&json!({
                                        "status": "initialized",
                                        "manifest_path": mpath,
                                        "manifest": manifest
                                    }))
                                    .unwrap_or_default()
                                );
                            } else {
                                println!(
                                    "initialized manifest for '{}' ({}) seq={} admin={} allowed=[{}]",
                                    manifest.channel_name,
                                    manifest.channel_id,
                                    manifest.seq,
                                    &manifest.admin[..manifest.admin.len().min(12)],
                                    manifest.allowed_plugins.join(", ")
                                );
                            }
                            Ok(())
                        }
                        "sign" => {
                            let mut manifest =
                                dialtone::channel_manifest::load_channel_manifest(
                                    &state_dir,
                                    &target_cid,
                                )?
                                .ok_or_else(|| {
                                    format!(
                                        "channel '{target_cid}' has no manifest yet; run 'dialtone channel manifest init'"
                                    )
                                })?;
                            let admin_key = dialtone::channel_manifest::load_channel_admin_key(
                                &state_dir,
                                &target_cid,
                            )?;
                            manifest.bump_and_sign(&admin_key)?;
                            dialtone::channel_manifest::save_channel_manifest(
                                &state_dir,
                                &manifest,
                            )?;
                            broadcast_to_daemon(&manifest);
                            if opts.json {
                                println!(
                                    "{}",
                                    serde_json::to_string_pretty(&manifest).unwrap_or_default()
                                );
                            } else {
                                println!(
                                    "signed manifest for '{}' seq={} allowed=[{}]",
                                    manifest.channel_id,
                                    manifest.seq,
                                    manifest.allowed_plugins.join(", ")
                                );
                            }
                            Ok(())
                        }
                        "show" => {
                            let manifest_opt =
                                dialtone::channel_manifest::load_channel_manifest(
                                    &state_dir,
                                    &target_cid,
                                )?;
                            let self_id =
                                load_or_create_secret_key_at(&default_secret_key_path())
                                    .ok()
                                    .map(|k| k.public().to_string())
                                    .unwrap_or_default();
                            match manifest_opt {
                                Some(manifest) => {
                                    let valid = manifest.verify_for_channel(&target_cid).is_ok();
                                    let is_admin = dialtone::channel_manifest::is_local_admin(
                                        &state_dir,
                                        &target_cid,
                                        &self_id,
                                        &manifest,
                                    );
                                    if opts.json {
                                        println!(
                                            "{}",
                                            serde_json::to_string_pretty(&json!({
                                                "channel_id": target_cid,
                                                "is_admin": is_admin,
                                                "signature_valid": valid,
                                                "admins": manifest.effective_admins(),
                                                "signed_by": manifest.effective_signer(),
                                                "manifest": manifest
                                            }))
                                            .unwrap_or_default()
                                        );
                                    } else {
                                        println!("channel_id:      {}", manifest.channel_id);
                                        println!("channel_name:    {}", manifest.channel_name);
                                        println!("schema:          {}", manifest.schema);
                                        println!("seq:             {}", manifest.seq);
                                        println!("admin:           {}", manifest.admin);
                                        println!(
                                            "admins:          {}",
                                            manifest.effective_admins().join(", ")
                                        );
                                        println!("signed_by:       {}", manifest.effective_signer());
                                        println!("is_admin:        {}", is_admin);
                                        println!("signature_valid: {}", valid);
                                        println!(
                                            "allowed_plugins: {}",
                                            manifest.allowed_plugins.join(", ")
                                        );
                                        println!("issued_at_unix:  {}", manifest.issued_at_unix);
                                    }
                                    Ok(())
                                }
                                None => {
                                    if opts.json {
                                        println!(
                                            "{}",
                                            serde_json::to_string_pretty(&json!({
                                                "channel_id": target_cid,
                                                "is_admin": false,
                                                "signature_valid": false,
                                                "manifest": serde_json::Value::Null
                                            }))
                                            .unwrap_or_default()
                                        );
                                    } else {
                                        println!(
                                            "channel '{target_cid}' has no signed manifest (legacy mode)"
                                        );
                                    }
                                    Ok(())
                                }
                            }
                        }
                        "allow" => {
                            let plugin = opts
                                .channel_target
                                .as_deref()
                                .ok_or("usage: dialtone channel manifest allow <plugin> [--min-version <v>] [--digest <sha256:...>]")?;
                            let mut manifest =
                                dialtone::channel_manifest::load_channel_manifest(
                                    &state_dir,
                                    &target_cid,
                                )?
                                .ok_or_else(|| {
                                    format!(
                                        "channel '{target_cid}' has no manifest yet; run 'dialtone channel manifest init'"
                                    )
                                })?;
                            let admin_key = dialtone::channel_manifest::load_channel_admin_key(
                                &state_dir,
                                &target_cid,
                            )?;
                            let constraint = if opts.manifest_min_version.is_some()
                                || opts.manifest_digest.is_some()
                            {
                                Some(dialtone::channel_manifest::PluginConstraint {
                                    min_version: opts.manifest_min_version.clone(),
                                    blob_digest: opts.manifest_digest.clone(),
                                    blob_digests: std::collections::BTreeMap::new(),
                                })
                            } else {
                                None
                            };
                            manifest.allow_plugin(plugin, constraint, &admin_key)?;
                            dialtone::channel_manifest::save_channel_manifest(
                                &state_dir,
                                &manifest,
                            )?;
                            broadcast_to_daemon(&manifest);
                            if opts.json {
                                println!(
                                    "{}",
                                    serde_json::to_string_pretty(&manifest).unwrap_or_default()
                                );
                            } else {
                                println!(
                                    "allowed plugin '{}' on '{}' (seq={}, allowed=[{}])",
                                    plugin,
                                    manifest.channel_id,
                                    manifest.seq,
                                    manifest.allowed_plugins.join(", ")
                                );
                            }
                            Ok(())
                        }
                        "deny" => {
                            let plugin = opts
                                .channel_target
                                .as_deref()
                                .ok_or("usage: dialtone channel manifest deny <plugin>")?;
                            let mut manifest =
                                dialtone::channel_manifest::load_channel_manifest(
                                    &state_dir,
                                    &target_cid,
                                )?
                                .ok_or_else(|| {
                                    format!(
                                        "channel '{target_cid}' has no manifest yet; run 'dialtone channel manifest init'"
                                    )
                                })?;
                            let admin_key = dialtone::channel_manifest::load_channel_admin_key(
                                &state_dir,
                                &target_cid,
                            )?;
                            manifest.deny_plugin(plugin, &admin_key)?;
                            dialtone::channel_manifest::save_channel_manifest(
                                &state_dir,
                                &manifest,
                            )?;
                            broadcast_to_daemon(&manifest);
                            if opts.json {
                                println!(
                                    "{}",
                                    serde_json::to_string_pretty(&manifest).unwrap_or_default()
                                );
                            } else {
                                println!(
                                    "denied plugin '{}' on '{}' (seq={}, allowed=[{}])",
                                    plugin,
                                    manifest.channel_id,
                                    manifest.seq,
                                    manifest.allowed_plugins.join(", ")
                                );
                            }
                            Ok(())
                        }
                        "revoke" => {
                            let target_node = opts
                                .channel_target
                                .as_deref()
                                .ok_or("usage: dialtone channel manifest revoke <node_id>")?;
                            let mut manifest =
                                dialtone::channel_manifest::load_channel_manifest(
                                    &state_dir,
                                    &target_cid,
                                )?
                                .ok_or_else(|| {
                                    format!(
                                        "channel '{target_cid}' has no manifest yet; run 'dialtone channel manifest init'"
                                    )
                                })?;
                            let admin_key = dialtone::channel_manifest::load_channel_admin_key(
                                &state_dir,
                                &target_cid,
                            )?;
                            manifest.revoke_node(target_node, &admin_key)?;
                            dialtone::channel_manifest::save_channel_manifest(
                                &state_dir,
                                &manifest,
                            )?;
                            broadcast_to_daemon(&manifest);
                            if opts.json {
                                println!(
                                    "{}",
                                    serde_json::to_string_pretty(&manifest).unwrap_or_default()
                                );
                            } else {
                                println!(
                                    "revoked node '{}' on '{}' (seq={}, revoked={})",
                                    target_node,
                                    manifest.channel_id,
                                    manifest.seq,
                                    manifest.revoked_nodes.len()
                                );
                            }
                            Ok(())
                        }
                        "unrevoke" => {
                            let target_node = opts
                                .channel_target
                                .as_deref()
                                .ok_or("usage: dialtone channel manifest unrevoke <node_id>")?;
                            let mut manifest =
                                dialtone::channel_manifest::load_channel_manifest(
                                    &state_dir,
                                    &target_cid,
                                )?
                                .ok_or_else(|| {
                                    format!(
                                        "channel '{target_cid}' has no manifest yet; run 'dialtone channel manifest init'"
                                    )
                                })?;
                            let admin_key = dialtone::channel_manifest::load_channel_admin_key(
                                &state_dir,
                                &target_cid,
                            )?;
                            manifest.unrevoke_node(target_node, &admin_key)?;
                            dialtone::channel_manifest::save_channel_manifest(
                                &state_dir,
                                &manifest,
                            )?;
                            broadcast_to_daemon(&manifest);
                            if opts.json {
                                println!(
                                    "{}",
                                    serde_json::to_string_pretty(&manifest).unwrap_or_default()
                                );
                            } else {
                                println!(
                                    "unrevoked node '{}' on '{}' (seq={}, revoked={})",
                                    target_node,
                                    manifest.channel_id,
                                    manifest.seq,
                                    manifest.revoked_nodes.len()
                                );
                            }
                            Ok(())
                        }
                        "deny-exec" => {
                            let raw_targets = opts.channel_target.as_deref().ok_or(
                                "usage: dialtone channel manifest deny-exec <target[,target2]> --from <node_id[,node_id2]>",
                            )?;
                            let targets: Vec<String> = raw_targets
                                .split(',')
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                                .collect();
                            if opts.manifest_from.is_empty() {
                                return Err(
                                    "missing --from <caller_node_id[,caller_node_id2]>"
                                        .to_string(),
                                );
                            }
                            let mut manifest =
                                dialtone::channel_manifest::load_channel_manifest(
                                    &state_dir,
                                    &target_cid,
                                )?
                                .ok_or_else(|| {
                                    format!(
                                        "channel '{target_cid}' has no manifest yet; run 'dialtone channel manifest init'"
                                    )
                                })?;
                            let admin_key = dialtone::channel_manifest::load_channel_admin_key(
                                &state_dir,
                                &target_cid,
                            )?;
                            manifest.deny_exec_from(&targets, &opts.manifest_from, &admin_key)?;
                            dialtone::channel_manifest::save_channel_manifest(
                                &state_dir,
                                &manifest,
                            )?;
                            broadcast_to_daemon(&manifest);
                            if opts.json {
                                println!(
                                    "{}",
                                    serde_json::to_string_pretty(&manifest).unwrap_or_default()
                                );
                            } else {
                                println!(
                                    "denied exec on [{}] from {} peer(s) on '{}' (seq={})",
                                    targets.join(","),
                                    opts.manifest_from.len(),
                                    manifest.channel_id,
                                    manifest.seq
                                );
                            }
                            Ok(())
                        }
                        "allow-exec" => {
                            let raw_targets = opts.channel_target.as_deref().ok_or(
                                "usage: dialtone channel manifest allow-exec <target[,target2]> --from <node_id[,node_id2]>",
                            )?;
                            let targets: Vec<String> = raw_targets
                                .split(',')
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                                .collect();
                            if opts.manifest_from.is_empty() {
                                return Err(
                                    "missing --from <caller_node_id[,caller_node_id2]>"
                                        .to_string(),
                                );
                            }
                            let mut manifest =
                                dialtone::channel_manifest::load_channel_manifest(
                                    &state_dir,
                                    &target_cid,
                                )?
                                .ok_or_else(|| {
                                    format!(
                                        "channel '{target_cid}' has no manifest yet; run 'dialtone channel manifest init'"
                                    )
                                })?;
                            let admin_key = dialtone::channel_manifest::load_channel_admin_key(
                                &state_dir,
                                &target_cid,
                            )?;
                            manifest.allow_exec_from(&targets, &opts.manifest_from, &admin_key)?;
                            dialtone::channel_manifest::save_channel_manifest(
                                &state_dir,
                                &manifest,
                            )?;
                            broadcast_to_daemon(&manifest);
                            if opts.json {
                                println!(
                                    "{}",
                                    serde_json::to_string_pretty(&manifest).unwrap_or_default()
                                );
                            } else {
                                println!(
                                    "removed exec denial on [{}] for {} peer(s) on '{}' (seq={})",
                                    targets.join(","),
                                    opts.manifest_from.len(),
                                    manifest.channel_id,
                                    manifest.seq
                                );
                            }
                            Ok(())
                        }
                        "admin" => match opts.channel_manifest_admin_subcmd.as_str() {
                            "list" | "ls" => {
                                let manifest =
                                    dialtone::channel_manifest::load_channel_manifest(
                                        &state_dir,
                                        &target_cid,
                                    )?
                                    .ok_or_else(|| {
                                        format!(
                                            "channel '{target_cid}' has no manifest yet; run 'dialtone channel manifest init'"
                                        )
                                    })?;
                                let admins = manifest.effective_admins();
                                if opts.json {
                                    println!(
                                        "{}",
                                        serde_json::to_string_pretty(&json!({
                                            "channel_id": manifest.channel_id,
                                            "seq": manifest.seq,
                                            "admin": manifest.admin,
                                            "admins": admins,
                                            "signed_by": manifest.effective_signer(),
                                        }))
                                        .unwrap_or_default()
                                    );
                                } else {
                                    for a in &admins {
                                        println!("{a}");
                                    }
                                }
                                Ok(())
                            }
                            "add" => {
                                let pubkey = opts
                                    .channel_target
                                    .as_deref()
                                    .ok_or("usage: dialtone channel manifest admin add <pubkey>")?;
                                let mut manifest =
                                    dialtone::channel_manifest::load_channel_manifest(
                                        &state_dir,
                                        &target_cid,
                                    )?
                                    .ok_or_else(|| {
                                        format!(
                                            "channel '{target_cid}' has no manifest yet; run 'dialtone channel manifest init'"
                                        )
                                    })?;
                                let admin_key = dialtone::channel_manifest::load_channel_admin_key(
                                    &state_dir,
                                    &target_cid,
                                )?;
                                manifest.add_admin(pubkey, &admin_key)?;
                                dialtone::channel_manifest::save_channel_manifest(
                                    &state_dir,
                                    &manifest,
                                )?;
                                broadcast_to_daemon(&manifest);
                                if opts.json {
                                    println!(
                                        "{}",
                                        serde_json::to_string_pretty(&manifest).unwrap_or_default()
                                    );
                                } else {
                                    println!(
                                        "added co-admin '{}' on '{}' (seq={}, admins={})",
                                        pubkey,
                                        manifest.channel_id,
                                        manifest.seq,
                                        manifest.effective_admins().len()
                                    );
                                }
                                Ok(())
                            }
                            "remove" | "rm" => {
                                let pubkey = opts
                                    .channel_target
                                    .as_deref()
                                    .ok_or("usage: dialtone channel manifest admin remove <pubkey>")?;
                                let mut manifest =
                                    dialtone::channel_manifest::load_channel_manifest(
                                        &state_dir,
                                        &target_cid,
                                    )?
                                    .ok_or_else(|| {
                                        format!(
                                            "channel '{target_cid}' has no manifest yet; run 'dialtone channel manifest init'"
                                        )
                                    })?;
                                let admin_key = dialtone::channel_manifest::load_channel_admin_key(
                                    &state_dir,
                                    &target_cid,
                                )?;
                                manifest.remove_admin(pubkey, &admin_key)?;
                                dialtone::channel_manifest::save_channel_manifest(
                                    &state_dir,
                                    &manifest,
                                )?;
                                broadcast_to_daemon(&manifest);
                                if opts.json {
                                    println!(
                                        "{}",
                                        serde_json::to_string_pretty(&manifest).unwrap_or_default()
                                    );
                                } else {
                                    println!(
                                        "removed admin '{}' on '{}' (seq={}, admins={})",
                                        pubkey,
                                        manifest.channel_id,
                                        manifest.seq,
                                        manifest.effective_admins().len()
                                    );
                                }
                                Ok(())
                            }
                            other => Err(format!(
                                "unknown channel manifest admin subcommand '{other}' (expected list, add, or remove)"
                            )),
                        },
                        "apply" => {
                            let file_path = opts
                                .manifest_file
                                .as_deref()
                                .or(opts.channel_target.as_deref())
                                .ok_or("usage: dialtone channel manifest apply --file <manifest.json>")?;
                            let raw = std::fs::read_to_string(file_path)
                                .map_err(|e| format!("read {file_path}: {e}"))?;
                            let parsed: serde_json::Value = serde_json::from_str(&raw)
                                .map_err(|e| format!("parse {file_path}: {e}"))?;
                            let manifest_val = parsed.get("manifest").cloned().unwrap_or(parsed);
                            let manifest: dialtone::channel_manifest::ChannelManifest =
                                serde_json::from_value(manifest_val)
                                    .map_err(|e| format!("decode channel manifest in {file_path}: {e}"))?;
                            let changed = dialtone::channel_manifest::apply_incoming_manifest(
                                &state_dir,
                                &target_cid,
                                &manifest,
                            )?;
                            broadcast_to_daemon(&manifest);
                            if opts.json {
                                println!(
                                    "{}",
                                    serde_json::to_string_pretty(&json!({
                                        "status": if changed { "updated" } else { "unchanged" },
                                        "channel_id": target_cid,
                                        "signature_valid": true,
                                        "admins": manifest.effective_admins(),
                                        "signed_by": manifest.effective_signer(),
                                        "manifest": manifest
                                    }))
                                    .unwrap_or_default()
                                );
                            } else {
                                println!(
                                    "{} manifest for '{}' seq={} (signed_by={}, admins={}, allowed=[{}])",
                                    if changed { "applied" } else { "unchanged" },
                                    manifest.channel_id,
                                    manifest.seq,
                                    &manifest.effective_signer()[..manifest.effective_signer().len().min(12)],
                                    manifest.effective_admins().len(),
                                    manifest.allowed_plugins.join(", ")
                                );
                            }
                            Ok(())
                        }
                        "sync" => {
                            let hub = opts
                                .manifest_hub
                                .clone()
                                .or_else(|| std::env::var("DIALTONE_MANIFEST_HUB_URL").ok())
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or_else(|| "https://dialtone.earth".to_string());
                            let ch_name_owned = channel_name.clone();
                            let cid_owned = target_cid.clone();
                            let hub_owned = hub.clone();
                            let fetched = std::thread::spawn(move || -> Result<Option<dialtone::channel_manifest::ChannelManifest>, String> {
                                let rt = tokio::runtime::Builder::new_current_thread()
                                    .enable_all()
                                    .build()
                                    .map_err(|e| format!("create http runtime: {e}"))?;
                                rt.block_on(dialtone::channel_manifest::fetch_manifest_from_hub(
                                    &hub_owned,
                                    &ch_name_owned,
                                    &cid_owned,
                                    None,
                                ))
                            })
                            .join()
                            .map_err(|_| "manifest sync background thread panicked".to_string())??;
                            let Some(manifest) = fetched else {
                                if opts.json {
                                    println!(
                                        "{}",
                                        serde_json::to_string_pretty(&json!({
                                            "status": "none",
                                            "hub": hub,
                                            "channel_id": target_cid,
                                            "manifest": serde_json::Value::Null
                                        }))
                                        .unwrap_or_default()
                                    );
                                } else {
                                    println!("no manifest published on {hub} for '{channel_name}' ({target_cid})");
                                }
                                return Ok(());
                            };
                            let local_seq = dialtone::channel_manifest::load_channel_manifest(
                                &state_dir,
                                &target_cid,
                            )?
                            .map(|m| m.seq)
                            .unwrap_or(0);
                            if manifest.seq <= local_seq {
                                if opts.json {
                                    println!(
                                        "{}",
                                        serde_json::to_string_pretty(&json!({
                                            "status": "up_to_date",
                                            "hub": hub,
                                            "channel_id": target_cid,
                                            "local_seq": local_seq,
                                            "hub_seq": manifest.seq,
                                            "signed_by": manifest.effective_signer()
                                        }))
                                        .unwrap_or_default()
                                    );
                                } else {
                                    println!(
                                        "manifest for '{}' is already up to date (local seq={}, hub seq={})",
                                        target_cid, local_seq, manifest.seq
                                    );
                                }
                                return Ok(());
                            }
                            let changed = dialtone::channel_manifest::apply_incoming_manifest(
                                &state_dir,
                                &target_cid,
                                &manifest,
                            )?;
                            broadcast_to_daemon(&manifest);
                            if opts.json {
                                println!(
                                    "{}",
                                    serde_json::to_string_pretty(&json!({
                                        "status": if changed { "updated" } else { "unchanged" },
                                        "hub": hub,
                                        "channel_id": target_cid,
                                        "signature_valid": true,
                                        "admins": manifest.effective_admins(),
                                        "signed_by": manifest.effective_signer(),
                                        "manifest": manifest
                                    }))
                                    .unwrap_or_default()
                                );
                            } else {
                                println!(
                                    "synced manifest for '{}' seq={} from {} (signed_by={}, allowed=[{}])",
                                    manifest.channel_id,
                                    manifest.seq,
                                    hub,
                                    &manifest.effective_signer()[..manifest.effective_signer().len().min(12)],
                                    manifest.allowed_plugins.join(", ")
                                );
                            }
                            Ok(())
                        }
                        other => Err(format!(
                            "unknown channel manifest subcommand '{other}' (expected init, sign, show, allow, deny, revoke, unrevoke, deny-exec, allow-exec, admin, apply, or sync)"
                        )),
                    }
                }
                "secret" => {
                    let pw = new_secret();
                    println!("{pw}");
                    Ok(())
                }
                "allowlist" => match opts.allowlist_subcmd.as_str() {
                    "list" | "ls" => {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "schema": "dialtone.peers_allowlist.v1",
                                "config_path": config_path,
                                "default_policy": "deny_unless_listed",
                                "allowlist": cfg.allowlist,
                                "seeds": cfg.seeds
                            }))
                            .unwrap()
                        );
                        Ok(())
                    }
                    "add" => {
                        let target = opts.peer_target.as_deref().ok_or_else(|| {
                            "usage: dialtone channel allowlist add <node_id> [--addr <ip:port>]"
                                .to_string()
                        })?;
                        let relay_override = opts.transport.relay_urls.first().map(String::as_str);
                        let updated = allow_peer_in_config_with_addrs(
                            &config_path,
                            target,
                            relay_override,
                            &opts.peer_addrs,
                        )?;
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "status": "allowed",
                                "node_id": target.trim().to_ascii_lowercase(),
                                "allowlist": updated.allowlist,
                                "seeds": updated.seeds,
                                "config_path": config_path
                            }))
                            .unwrap()
                        );
                        Ok(())
                    }
                    "remove" => {
                        let target = opts.peer_target.as_deref().ok_or_else(|| {
                            "usage: dialtone channel allowlist remove <node_id>".to_string()
                        })?;
                        let updated = revoke_peer_in_config(&config_path, target)?;
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "status": "revoked",
                                "node_id": target.trim().to_ascii_lowercase(),
                                "allowlist": updated.allowlist,
                                "config_path": config_path
                            }))
                            .unwrap()
                        );
                        Ok(())
                    }
                    other => Err(format!(
                        "unknown channel allowlist subcommand {other:?}; use: dialtone channel allowlist [list|add|remove] [<node_id>]"
                    )),
                },
                "log" => {
                    let target_channel = opts.log_channel.clone().unwrap_or_else(|| {
                        cfg.active_channel_keys()
                            .map(|k| k.fingerprint())
                            .unwrap_or_else(|| cfg.channel_fingerprint.clone())
                    });
                    let fetch_entries = |since_ms: Option<u64>| -> Result<
                        (String, Vec<dialtone::channel_log::ChannelLogEntry>),
                        String,
                    > {
                        let mut params: Vec<String> = Vec::new();
                        if !target_channel.is_empty() && target_channel != "unconfigured" {
                            params.push(format!("channel={target_channel}"));
                        }
                        if let Some(ref src) = opts.log_source {
                            params.push(format!("source={src}"));
                        }
                        if let Some(ref tid) = opts.log_task_id {
                            params.push(format!("task_id={tid}"));
                        }
                        if let Some(ms) = since_ms {
                            params.push(format!("since_ms={ms}"));
                        }
                        if let Some(lim) = opts.log_limit {
                            params.push(format!("limit={lim}"));
                        }
                        let path = if params.is_empty() {
                            "/api/channel/log".to_string()
                        } else {
                            format!("/api/channel/log?{}", params.join("&"))
                        };
                        match local_daemon_http_json(&listen, "GET", &path, None, &api_token, 10) {
                            Ok(resp) => {
                                let cid = resp
                                    .get("channel_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or(&target_channel)
                                    .to_string();
                                let entries: Vec<dialtone::channel_log::ChannelLogEntry> = resp
                                    .get("entries")
                                    .cloned()
                                    .and_then(|v| serde_json::from_value(v).ok())
                                    .unwrap_or_default();
                                Ok((cid, entries))
                            }
                            Err(_) => {
                                let log_path = dialtone::channel_log::channel_log_path(
                                    &dialtone::mesh::default_state_dir(),
                                    &target_channel,
                                );
                                let store = dialtone::channel_log::ChannelLogStore::open(
                                    &log_path,
                                    target_channel.clone(),
                                )?;
                                let entries =
                                    store.query(&dialtone::channel_log::ChannelLogQuery {
                                        source: opts.log_source.clone(),
                                        task_id: opts.log_task_id.clone(),
                                        since_ms,
                                        limit: opts.log_limit,
                                    });
                                Ok((target_channel.clone(), entries))
                            }
                        }
                    };
                    let effective_follow = !opts.no_follow && (!opts.json || opts.follow);
                    let print_entry = |e: &dialtone::channel_log::ChannelLogEntry| {
                        use std::io::Write;
                        if opts.json {
                            println!("{}", serde_json::to_string(e).unwrap_or_default());
                            let _ = std::io::stdout().flush();
                        } else {
                            let task_part = e
                                .task_id
                                .as_deref()
                                .map(|t| format!(" task={t}"))
                                .unwrap_or_default();
                            let ts = dialtone::logfmt::format_unix_ms_local_rfc3339(e.hlc_ms);
                            let msg = format!(
                                "[{}] {}/{}{task_part} ({}): {}",
                                e.channel_id, e.source, e.kind, e.author_node, e.message
                            );
                            let line = dialtone::logfmt::format_log_line_at(
                                &ts,
                                &e.level,
                                file!(),
                                "channel_log_print",
                                line!(),
                                &msg,
                            );
                            println!("{line}");
                            let _ = std::io::stdout().flush();
                        }
                    };
                    let mut last_ms: Option<u64> = None;
                    let mut seen_ids: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    let mut emitted_any = false;
                    loop {
                        let query_since = last_ms.map(|m| m.saturating_sub(1));
                        let (cid, entries) = fetch_entries(query_since)?;
                        if opts.json && !effective_follow {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&json!({
                                    "channel_id": cid,
                                    "entries": entries
                                }))
                                .unwrap_or_default()
                            );
                            break;
                        }
                        for e in &entries {
                            if seen_ids.insert(e.id.clone()) {
                                print_entry(e);
                                emitted_any = true;
                            }
                            last_ms = Some(last_ms.map_or(e.hlc_ms, |m| m.max(e.hlc_ms)));
                        }
                        if !effective_follow {
                            break;
                        }
                        if !emitted_any {
                            dialtone::dt_info!(
                                "[channel-log] following channel '{cid}' (no entries yet)"
                            );
                            emitted_any = true;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Ok(())
                }
                other => Err(format!(
                    "unknown channel subcommand '{other}' (expected create, use, list, manifest, secret, allowlist, or log)"
                )),
            }
        })(),
        "up" => run_node(opts).await,
        "plugin-dispatch" => {
            let name = opts.plugin_name.as_deref().unwrap_or("");
            let state_dir = dialtone::mesh::default_state_dir();
            let plugins_dir = dialtone::plugin::default_plugins_dir();
            let cfg = load_mesh_config(&default_config_path());
            let listen = match (&cfg.listen_addr, opts.listen_explicit) {
                (Some(saved), false) => saved.clone(),
                _ => opts.listen.clone(),
            };
            let api_url = if listen.starts_with("http://") || listen.starts_with("https://") {
                listen
            } else {
                format!("http://{listen}")
            };
            let ctx = dialtone::plugin::PluginDispatchContext {
                state_dir,
                plugins_dir,
                api_url,
                node_name: opts.node.clone(),
                channel_keys: cfg.active_channel_keys(),
            };
            match dialtone::plugin::dispatch_plugin(&ctx, name, &opts.plugin_args) {
                Ok(0) => Ok(()),
                Ok(code) => std::process::exit(code),
                Err(dialtone::plugin::PluginDispatchError::NotFound(msg)) => {
                    dialtone::dt_error!("dialtone: {msg}");
                    std::process::exit(2);
                }
                Err(dialtone::plugin::PluginDispatchError::Refused(msg)) => Err(msg),
            }
        }
        other => Err(format!("unsupported action {other:?}")),
    };

    if let Err(err) = result {
        dialtone::dt_error!("dialtone: {err}");
        std::process::exit(1);
    }
    if dialtone::update::restart_requested() {
        dialtone::dt_info!("[update] exiting so the service starts the new binary");
        std::process::exit(dialtone::update::EXIT_RESTART);
    }
}
