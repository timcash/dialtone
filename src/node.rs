use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

use iroh::{
    endpoint::{presets, AfterHandshakeOutcome, BindOpts, Connection, EndpointHooks, VarInt},
    Endpoint, EndpointAddr, RelayMode, SecretKey,
};
use iroh_mainline_address_lookup::DhtAddressLookup;
use iroh_mdns_address_lookup::MdnsAddressLookup;
use serde::{Deserialize, Serialize};

pub fn is_tailnet_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            // Tailscale CGNAT range 100.64.0.0/10 (100.64.0.0 - 100.127.255.255)
            o[0] == 100 && (o[1] & 0b1100_0000) == 64
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            // Tailscale ULA range fd7a:115c:a1e0::/48
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

/// True for RFC1918 private LAN IPv4 addresses (excluding loopback, link-local, and tailnet).
pub fn is_private_lan_ipv4(ip: Ipv4Addr) -> bool {
    if ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || is_tailnet_ip(IpAddr::V4(ip))
    {
        return false;
    }
    let o = ip.octets();
    o[0] == 10 || (o[0] == 172 && (16..=31).contains(&o[1])) || (o[0] == 192 && o[1] == 168)
}

/// True when two private LAN IPv4 addresses share the same `/24` local subnet.
pub fn same_lan_subnet(a: Ipv4Addr, b: Ipv4Addr) -> bool {
    if !is_private_lan_ipv4(a) || !is_private_lan_ipv4(b) {
        return false;
    }
    let ao = a.octets();
    let bo = b.octets();
    ao[0] == bo[0] && ao[1] == bo[1] && ao[2] == bo[2]
}

/// Extract only private LAN IPv4 socket addresses from `addr` (dropping relay URLs and WAN IPs)
/// so same-LAN peers can prefer or upgrade to a direct local path without hairpinning through a relay.
pub fn lan_only_endpoint_addr(addr: &EndpointAddr) -> Option<EndpointAddr> {
    let mut lan = EndpointAddr::new(addr.id);
    let mut count = 0usize;
    for sock in addr.ip_addrs() {
        if let IpAddr::V4(v4) = sock.ip() {
            if is_private_lan_ipv4(v4) {
                lan = lan.with_ip_addr(*sock);
                count += 1;
            }
        }
    }
    (count > 0).then_some(lan)
}

pub fn detect_non_tailnet_ipv4() -> Option<Ipv4Addr> {
    // Try public default route first; fall back to common private LAN routes so nodes
    // booting while the internet is down still bind their physical LAN interface.
    const PROBE_TARGETS: &[&str] = &[
        "1.1.1.1:80",
        "192.168.1.1:80",
        "192.168.0.1:80",
        "10.0.0.1:80",
        "172.16.0.1:80",
    ];
    for target in PROBE_TARGETS {
        let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
            continue;
        };
        if sock.connect(target).is_err() {
            continue;
        }
        if let Ok(SocketAddr::V4(v4_sock)) = sock.local_addr() {
            let v4 = *v4_sock.ip();
            if !is_tailnet_ip(IpAddr::V4(v4)) && !v4.is_loopback() && !v4.is_unspecified() {
                return Some(v4);
            }
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IrohRelayPolicy {
    Default,
    Disabled,
    RelayOnly,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrohTransportConfig {
    pub profile: String,
    pub dns_lookup: bool,
    pub local_discovery: bool,
    pub dht_lookup: bool,
    pub relay_mode: IrohRelayPolicy,
    pub relay_urls: Vec<String>,
    #[serde(default = "default_true")]
    pub exclude_tailnet: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quic_port: Option<u16>,
}

fn default_true() -> bool {
    true
}

impl Default for IrohTransportConfig {
    fn default() -> Self {
        Self {
            profile: "wan_with_relay".to_string(),
            dns_lookup: false,
            local_discovery: true,
            dht_lookup: false,
            relay_mode: IrohRelayPolicy::Default,
            relay_urls: Vec::new(),
            exclude_tailnet: true,
            quic_port: None,
        }
    }
}

impl IrohTransportConfig {
    pub fn local_offline() -> Self {
        Self {
            profile: "local_offline".to_string(),
            dns_lookup: false,
            local_discovery: false,
            dht_lookup: false,
            relay_mode: IrohRelayPolicy::Disabled,
            relay_urls: Vec::new(),
            exclude_tailnet: false,
            quic_port: None,
        }
    }

    pub fn private_mesh(quic_port: Option<u16>) -> Self {
        Self {
            profile: "private_mesh".to_string(),
            dns_lookup: false,
            local_discovery: false,
            dht_lookup: false,
            relay_mode: IrohRelayPolicy::Disabled,
            relay_urls: Vec::new(),
            exclude_tailnet: true,
            quic_port,
        }
    }

    pub fn preset_name(&self) -> &'static str {
        match (self.dns_lookup, self.relay_mode) {
            (true, IrohRelayPolicy::Disabled) => "n0-disable-relay",
            (true, _) => "n0",
            (false, IrohRelayPolicy::Disabled) => "minimal-no-relay",
            (false, _) => "minimal-with-relay",
        }
    }

    pub fn relay_config_name(&self) -> &'static str {
        if self.relay_mode == IrohRelayPolicy::Disabled {
            "disabled"
        } else if self.relay_urls.is_empty() {
            "n0-public"
        } else {
            "custom"
        }
    }

    pub fn active_lookup_modes(&self) -> Vec<String> {
        let mut modes = vec!["ticket-memory".to_string(), "endpoint-id-hint".to_string()];
        if self.dns_lookup {
            modes.push("dns-pkarr".to_string());
        }
        if self.local_discovery {
            modes.push("mdns-local".to_string());
        }
        if self.dht_lookup {
            modes.push("mainline-dht".to_string());
        }
        modes
    }
}

/// How a node's endpoint is set up and reached. Empty fields are left out of the JSON: a
/// beat carries only the advertised addresses (`Beat::for_wire`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IrohTransportDiagnostics {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub profile: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub endpoint_preset: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub relay_mode: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub relay_config: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub relay_urls: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub persistent_identity: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity_key_path: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub node_id: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub address_lookup_modes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ticket_addr_modes: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub exclude_tailnet: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bound_non_tailnet_ipv4: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub advertised_relay_urls: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub advertised_ip_addrs: Vec<String>,
}

pub fn default_secret_key_path() -> PathBuf {
    if let Ok(path) = env::var("DIALTONE_IROH_SECRET_KEY_FILE") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let home = env::var("DIALTONE_STATE_DIR")
        .or_else(|_| env::var("DIALTONE_HOME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var("HOME")
                .or_else(|_| env::var("USERPROFILE"))
                .ok()
                .map(|h| PathBuf::from(h).join(".dialtone"))
        })
        .unwrap_or_else(|| PathBuf::from(".dialtone"));
    home.join("iroh-secret-key")
}

pub fn load_or_create_secret_key_at(path: &Path) -> Result<SecretKey, String> {
    match fs::read_to_string(path) {
        Ok(raw) => {
            let text = raw.trim();
            if text.is_empty() {
                return Err(format!("iroh secret key {} is empty", path.display()));
            }
            SecretKey::from_str(text)
                .map_err(|err| format!("parse iroh secret key {}: {err}", path.display()))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let secret_key = SecretKey::generate();
            write_secret_key(path, &secret_key)?;
            Ok(secret_key)
        }
        Err(err) => Err(format!("read iroh secret key {}: {err}", path.display())),
    }
}

fn write_secret_key(path: &Path, secret_key: &SecretKey) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("create iroh secret key dir {}: {err}", parent.display()))?;
    }
    let encoded = crate::hex_encode(&secret_key.to_bytes());
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|err| format!("create iroh secret key {}: {err}", path.display()))?;
    file.write_all(encoded.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .map_err(|err| format!("write iroh secret key {}: {err}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = file
            .metadata()
            .map_err(|err| format!("metadata iroh secret key {}: {err}", path.display()))?
            .permissions();
        permissions.set_mode(0o600);
        fs::set_permissions(path, permissions)
            .map_err(|err| format!("chmod iroh secret key {}: {err}", path.display()))?;
    }
    Ok(())
}

/// QUIC close code sent to a node that is not on the allowlist.
pub const NOT_ALLOWLISTED_CLOSE_CODE: u32 = 403;

/// How this node reaches one gossip peer, read from the open QUIC connection: no packets
/// are sent to learn it.
#[derive(Clone, Debug, PartialEq)]
pub struct GossipPath {
    /// QUIC's Rtt estimate on the selected path, in milliseconds.
    pub rtt_ms: f64,
    /// The selected path is a direct IP path (not the relay).
    pub direct: bool,
}

/// The gossip connections iroh-gossip has open, by peer, kept as weak handles (they never
/// keep a connection alive). Filled by `AllowlistHook`, read by the Paths actor.
#[derive(Clone, Debug, Default)]
pub struct GossipConnections(
    std::sync::Arc<
        std::sync::Mutex<
            std::collections::HashMap<iroh::EndpointId, Vec<iroh::endpoint::WeakConnectionHandle>>,
        >,
    >,
);

impl GossipConnections {
    fn add(&self, conn: &Connection) {
        if let Ok(mut map) = self.0.lock() {
            let handles = map.entry(conn.remote_id()).or_default();
            handles.retain(|h| h.upgrade().is_some());
            handles.push(conn.weak_handle());
        }
    }

    /// The selected path to `peer` on its open gossip connection with the lowest Rtt.
    pub fn path(&self, peer: &iroh::EndpointId) -> Option<GossipPath> {
        let mut map = self.0.lock().ok()?;
        let handles = map.get_mut(peer)?;
        handles.retain(|h| h.upgrade().is_some());
        handles
            .iter()
            .filter_map(|h| {
                let conn = h.upgrade()?;
                let paths = conn.paths();
                let selected = paths.iter().find(|p| p.is_selected())?;
                Some(GossipPath {
                    rtt_ms: (selected.rtt().as_secs_f64() * 10_000.0).round() / 10.0,
                    direct: selected.is_ip(),
                })
            })
            .min_by(|a, b| a.rtt_ms.total_cmp(&b.rtt_ms))
    }

    /// Forget peers whose gossip connections have all closed.
    pub fn prune(&self) {
        if let Ok(mut map) = self.0.lock() {
            map.retain(|_, handles| {
                handles.retain(|h| h.upgrade().is_some());
                !handles.is_empty()
            });
        }
    }

    /// Close all open gossip connections to a silent peer so iroh-gossip drops the stale
    /// neighbor entry and sends a fresh `Join` if the peer restarted on the same NodeId.
    pub fn close_peer(&self, peer: &iroh::EndpointId) {
        if let Ok(mut map) = self.0.lock() {
            if let Some(handles) = map.remove(peer) {
                for handle in handles {
                    if let Some(conn) = handle.upgrade() {
                        conn.close(0u32.into(), b"peer silent");
                    }
                }
            }
        }
    }
}

/// Endpoint hook that decides, right after the TLS handshake, which connections (in and
/// out) stay open, and keeps a weak handle to each admitted gossip connection
/// (`GossipConnections`).
///
/// - A listed allowlist admits only its NodeIds, for every protocol.
/// - An empty allowlist is an open channel. Gossip and join are open to any NodeId: gossip
///   frames that do not open with the channel keys are dropped, and join hands out the keys
///   only for a valid invite. Every other protocol (fetch, blobs, link) admits only members,
///   NodeIds this node has had a valid message from.
#[derive(Clone, Debug)]
pub struct AllowlistHook {
    allowlist: crate::mesh::LiveAllowlist,
    members: crate::mesh::LiveAllowlist,
    revoked: crate::mesh::LiveAllowlist,
    gossip: GossipConnections,
}

impl AllowlistHook {
    pub fn new(allowlist: crate::mesh::LiveAllowlist) -> Self {
        Self {
            allowlist,
            members: crate::mesh::LiveAllowlist::default(),
            revoked: crate::mesh::LiveAllowlist::default(),
            gossip: GossipConnections::default(),
        }
    }

    /// The members an open channel admits to fetch, blobs and link (filled by the Mesh actor).
    pub fn with_members(mut self, members: crate::mesh::LiveAllowlist) -> Self {
        self.members = members;
        self
    }

    /// Nodes revoked by the signed channel manifest; rejected fail-closed before any protocol stream.
    pub fn with_revoked(mut self, revoked: crate::mesh::LiveAllowlist) -> Self {
        self.revoked = revoked;
        self
    }

    /// Record admitted gossip connections in `gossip`.
    pub fn with_gossip_connections(mut self, gossip: GossipConnections) -> Self {
        self.gossip = gossip;
        self
    }
}

impl EndpointHooks for AllowlistHook {
    async fn after_handshake<'a>(&'a self, conn: &'a Connection) -> AfterHandshakeOutcome {
        let remote = conn.remote_id();
        let alpn = conn.alpn();
        if self.revoked.contains(&remote) {
            crate::dt_warn!(
                "[manifest-revoke-reject] closed QUIC connection from revoked node_id={remote}"
            );
            return AfterHandshakeOutcome::Reject {
                error_code: VarInt::from_u32(NOT_ALLOWLISTED_CLOSE_CODE),
                reason: b"node revoked by channel manifest".to_vec(),
            };
        }
        let admitted = if self.allowlist.is_empty() {
            alpn == iroh_gossip::ALPN || alpn == crate::join::ALPN || self.members.contains(&remote)
        } else {
            self.allowlist.contains(&remote)
        };
        if admitted {
            if alpn == iroh_gossip::ALPN {
                self.gossip.add(conn);
            }
            return AfterHandshakeOutcome::accept();
        }
        if !self.allowlist.is_empty() {
            crate::dt_warn!(
                "[allowlist-reject] closed QUIC connection from node_id={remote} (run 'dialtone channel allowlist add {remote}' to authorize)"
            );
        }
        AfterHandshakeOutcome::Reject {
            error_code: VarInt::from_u32(NOT_ALLOWLISTED_CLOSE_CODE),
            reason: b"not on allowlist".to_vec(),
        }
    }
}

pub fn build_endpoint_builder(
    config: &IrohTransportConfig,
) -> Result<iroh::endpoint::Builder, String> {
    build_endpoint_builder_inner(config, config.local_discovery)
}

/// Build an endpoint without registering `MdnsAddressLookup` on the builder so the caller
/// can attach a subscribable `MdnsAddressLookup` via [`attach_mdns_lookup`] after bind.
pub fn build_endpoint_builder_without_mdns(
    config: &IrohTransportConfig,
) -> Result<iroh::endpoint::Builder, String> {
    build_endpoint_builder_inner(config, false)
}

/// Attach a subscribable `MdnsAddressLookup` to a bound endpoint so same-LAN peers discover
/// each other automatically with zero internet. Fails gracefully if multicast is unavailable.
pub fn attach_mdns_lookup(endpoint: &Endpoint) -> Option<MdnsAddressLookup> {
    match MdnsAddressLookup::builder().build(endpoint.id()) {
        Ok(mdns) => {
            if let Ok(services) = endpoint.address_lookup() {
                services.add(mdns.clone());
                Some(mdns)
            } else {
                None
            }
        }
        Err(err) => {
            crate::dt_warn!("[mdns] local LAN discovery unavailable: {err}");
            None
        }
    }
}

pub(crate) fn proxy_from_env_enabled_value(val: Option<&str>, has_env_proxy: bool) -> bool {
    match val.map(str::trim) {
        Some("1") | Some("true") | Some("TRUE") => true,
        Some("0") | Some("false") | Some("FALSE") => false,
        _ => has_env_proxy,
    }
}

fn has_standard_proxy_env() -> bool {
    [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ]
    .iter()
    .any(|k| std::env::var(k).ok().is_some_and(|v| !v.trim().is_empty()))
}

fn build_endpoint_builder_inner(
    config: &IrohTransportConfig,
    include_mdns: bool,
) -> Result<iroh::endpoint::Builder, String> {
    let use_proxy = proxy_from_env_enabled_value(
        std::env::var("DIALTONE_PROXY_FROM_ENV").ok().as_deref(),
        has_standard_proxy_env(),
    );
    build_endpoint_builder_with_proxy(config, include_mdns, use_proxy)
}

fn build_endpoint_builder_with_proxy(
    config: &IrohTransportConfig,
    include_mdns: bool,
    proxy_from_env: bool,
) -> Result<iroh::endpoint::Builder, String> {
    let mut builder = match (config.dns_lookup, config.relay_mode) {
        (true, IrohRelayPolicy::Disabled) => Endpoint::builder(presets::N0DisableRelay),
        (true, _) => Endpoint::builder(presets::N0),
        (false, IrohRelayPolicy::Disabled) => Endpoint::builder(presets::Minimal),
        (false, _) => Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Default),
    };

    if proxy_from_env {
        builder = builder.proxy_from_env();
        #[cfg(not(target_os = "android"))]
        {
            builder = builder.ca_tls_config(iroh::tls::CaTlsConfig::system());
        }
    }
    let bind_port = config.quic_port.unwrap_or(0);
    if config.exclude_tailnet {
        if let Some(v4) = detect_non_tailnet_ipv4() {
            builder = builder
                .clear_ip_transports()
                .bind_addr_with_opts(
                    SocketAddr::new(IpAddr::V4(v4), bind_port),
                    BindOpts::default()
                        .set_prefix_len(24)
                        .set_is_default_route(true),
                )
                .map_err(|err| format!("bind non-tailnet ipv4 {v4}:{bind_port}: {err}"))?;
        }
    } else if let Some(port) = config.quic_port {
        builder = builder
            .clear_ip_transports()
            .bind_addr_with_opts(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port),
                BindOpts::default().set_is_default_route(true),
            )
            .map_err(|err| format!("bind ipv4 0.0.0.0:{port}: {err}"))?;
    }

    if !config.relay_urls.is_empty() {
        if config.relay_mode == IrohRelayPolicy::Disabled {
            return Err(
                "custom Iroh relay URLs cannot be used when relays are disabled".to_string(),
            );
        }
        let parsed: Vec<iroh::RelayUrl> = config
            .relay_urls
            .iter()
            .map(|u| {
                u.parse::<iroh::RelayUrl>()
                    .map_err(|err| format!("invalid iroh relay URL {u:?}: {err}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        builder = builder.relay_mode(RelayMode::custom(parsed));
    }
    if include_mdns {
        builder = builder.address_lookup(MdnsAddressLookup::builder());
    }
    if config.dht_lookup {
        builder = builder.address_lookup(DhtAddressLookup::builder());
    }
    Ok(builder)
}

pub fn advertised_endpoint_addr(addr: &EndpointAddr, config: &IrohTransportConfig) -> EndpointAddr {
    let mut filtered = EndpointAddr::new(addr.id);
    if config.relay_mode != IrohRelayPolicy::Disabled {
        let mut has_relay = false;
        for relay_url in addr.relay_urls() {
            filtered = filtered.with_relay_url(relay_url.clone());
            has_relay = true;
        }
        if !has_relay {
            for raw_url in &config.relay_urls {
                if let Ok(parsed) = raw_url.parse::<iroh::RelayUrl>() {
                    filtered = filtered.with_relay_url(parsed);
                }
            }
        }
    }
    if config.relay_mode != IrohRelayPolicy::RelayOnly {
        for sock_addr in addr.ip_addrs() {
            if config.exclude_tailnet && is_tailnet_ip(sock_addr.ip()) {
                continue;
            }
            filtered = filtered.with_ip_addr(*sock_addr);
        }
    }
    filtered
}

/// Build the advertised `EndpointAddr` for tickets and diagnostics, briefly awaiting
/// `endpoint.online()` when relays are enabled (`wan_with_relay` / `relay_only`) and no
/// home relay URL has been observed yet so NAT-traversing blob tickets include the relay URL.
pub async fn advertised_endpoint_addr_online(
    endpoint: &Endpoint,
    config: &IrohTransportConfig,
    wait: std::time::Duration,
) -> EndpointAddr {
    if config.relay_mode != IrohRelayPolicy::Disabled
        && endpoint.addr().relay_urls().next().is_none()
        && !wait.is_zero()
    {
        let _ = tokio::time::timeout(wait, endpoint.online()).await;
    }
    advertised_endpoint_addr(&endpoint.addr(), config)
}

pub fn build_diagnostics(
    config: &IrohTransportConfig,
    advertised_addr: &EndpointAddr,
    key_path: Option<&Path>,
    node_id: &str,
) -> IrohTransportDiagnostics {
    let mut ticket_addr_modes = Vec::new();
    let advertised_relay_urls: Vec<String> = advertised_addr
        .relay_urls()
        .map(|u| u.to_string())
        .collect();
    let advertised_ip_addrs: Vec<String> =
        advertised_addr.ip_addrs().map(|a| a.to_string()).collect();

    if !advertised_relay_urls.is_empty() {
        ticket_addr_modes.push("relay".to_string());
    }
    if !advertised_ip_addrs.is_empty() {
        ticket_addr_modes.push("direct-ip".to_string());
    }
    if ticket_addr_modes.is_empty() {
        ticket_addr_modes.push("endpoint-id-only".to_string());
    }

    let relay_mode = match config.relay_mode {
        IrohRelayPolicy::Default => "default",
        IrohRelayPolicy::Disabled => "disabled",
        IrohRelayPolicy::RelayOnly => "relay-only",
    };

    let bound_non_tailnet_ipv4 = if config.exclude_tailnet {
        detect_non_tailnet_ipv4().map(|ip| ip.to_string())
    } else {
        None
    };

    IrohTransportDiagnostics {
        profile: config.profile.clone(),
        endpoint_preset: config.preset_name().to_string(),
        relay_mode: relay_mode.to_string(),
        relay_config: config.relay_config_name().to_string(),
        relay_urls: config.relay_urls.clone(),
        persistent_identity: key_path.is_some(),
        identity_key_path: key_path.map(|p| p.to_string_lossy().to_string()),
        node_id: node_id.to_string(),
        address_lookup_modes: config.active_lookup_modes(),
        ticket_addr_modes,
        exclude_tailnet: config.exclude_tailnet,
        bound_non_tailnet_ipv4,
        advertised_relay_urls,
        advertised_ip_addrs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_key_persists_with_0600_and_produces_stable_node_id() {
        let path = env::temp_dir().join(format!("dialtone-secret-key-test-{}", std::process::id()));
        let _ = fs::remove_file(&path);

        let key1 = load_or_create_secret_key_at(&path).unwrap();
        let key2 = load_or_create_secret_key_at(&path).unwrap();
        assert_eq!(key1.public(), key2.public());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let cfg = IrohTransportConfig::local_offline();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (id1, id2) = rt.block_on(async {
            let ep1 = build_endpoint_builder(&cfg)
                .unwrap()
                .secret_key(key1)
                .bind()
                .await
                .unwrap();
            let id1 = ep1.id().to_string();
            ep1.close().await;

            let ep2 = build_endpoint_builder(&cfg)
                .unwrap()
                .secret_key(key2)
                .bind()
                .await
                .unwrap();
            let id2 = ep2.id().to_string();
            ep2.close().await;
            (id1, id2)
        });

        assert_eq!(id1, id2);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn tailnet_ip_filter_strips_cgnat_and_ula_while_preserving_physical_addrs() {
        assert!(is_tailnet_ip("100.64.0.1".parse().unwrap()));
        assert!(is_tailnet_ip("100.127.255.254".parse().unwrap()));
        assert!(is_tailnet_ip("fd7a:115c:a1e0::1".parse().unwrap()));
        assert!(!is_tailnet_ip("192.168.1.212".parse().unwrap()));
        assert!(!is_tailnet_ip("203.0.113.7".parse().unwrap()));

        let id = SecretKey::generate().public();
        let addr = EndpointAddr::new(id)
            .with_ip_addr("100.64.0.1:41641".parse().unwrap())
            .with_ip_addr("192.168.1.212:57987".parse().unwrap());
        let filtered = advertised_endpoint_addr(&addr, &IrohTransportConfig::default());
        let ips: Vec<String> = filtered.ip_addrs().map(|a| a.to_string()).collect();
        assert_eq!(ips, vec!["192.168.1.212:57987".to_string()]);
    }

    #[test]
    fn default_transport_enables_mdns_lan_discovery_and_identifies_lan_subnets() {
        let def = IrohTransportConfig::default();
        assert!(
            def.local_discovery,
            "default transport should enable mDNS LAN discovery"
        );
        assert!(def
            .active_lookup_modes()
            .contains(&"mdns-local".to_string()));
        assert!(!IrohTransportConfig::private_mesh(None).local_discovery);
        assert!(!IrohTransportConfig::local_offline().local_discovery);

        assert!(is_private_lan_ipv4("192.168.1.40".parse().unwrap()));
        assert!(is_private_lan_ipv4("10.0.0.15".parse().unwrap()));
        assert!(is_private_lan_ipv4("172.20.1.5".parse().unwrap()));
        assert!(!is_private_lan_ipv4("100.108.221.4".parse().unwrap()));
        assert!(!is_private_lan_ipv4("127.0.0.1".parse().unwrap()));
        assert!(!is_private_lan_ipv4("172.113.98.47".parse().unwrap()));

        assert!(same_lan_subnet(
            "192.168.1.40".parse().unwrap(),
            "192.168.1.220".parse().unwrap(),
        ));
        assert!(!same_lan_subnet(
            "192.168.1.40".parse().unwrap(),
            "192.168.50.27".parse().unwrap(),
        ));

        let id = SecretKey::generate().public();
        let mixed = EndpointAddr::new(id)
            .with_relay_url("https://usw1-1.relay.n0.iroh.link./".parse().unwrap())
            .with_ip_addr("172.113.98.47:60554".parse().unwrap())
            .with_ip_addr("192.168.1.220:60554".parse().unwrap());
        let lan = lan_only_endpoint_addr(&mixed).expect("should extract LAN addr");
        assert_eq!(lan.relay_urls().count(), 0);
        let lan_ips: Vec<String> = lan.ip_addrs().map(|a| a.to_string()).collect();
        assert_eq!(lan_ips, vec!["192.168.1.220:60554".to_string()]);
    }

    #[test]
    fn proxy_from_env_opt_in_parser_and_endpoint_builder_paths() {
        // Without proxy env vars, default stays off unless explicitly enabled
        assert!(!proxy_from_env_enabled_value(None, false));
        assert!(!proxy_from_env_enabled_value(Some(""), false));
        assert!(!proxy_from_env_enabled_value(Some("0"), false));
        assert!(proxy_from_env_enabled_value(Some("1"), false));
        assert!(proxy_from_env_enabled_value(Some("true"), false));

        // When standard proxy env vars (HTTPS_PROXY, etc.) are present, auto-enable unless explicitly disabled ("0")
        assert!(proxy_from_env_enabled_value(None, true));
        assert!(!proxy_from_env_enabled_value(Some("0"), true));
        assert!(!proxy_from_env_enabled_value(Some("false"), true));
        assert!(proxy_from_env_enabled_value(Some("1"), true));

        // Verify both default (proxy_from_env=false) and enabled (proxy_from_env=true)
        // endpoint builders bind cleanly with TLS verification enabled.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = IrohTransportConfig::local_offline();
        rt.block_on(async {
            let ep_default = build_endpoint_builder_with_proxy(&cfg, false, false)
                .expect("default builder should succeed")
                .bind()
                .await
                .expect("default endpoint should bind");
            ep_default.close().await;

            let ep_proxy = build_endpoint_builder_with_proxy(&cfg, false, true)
                .expect("proxy_from_env builder should succeed")
                .bind()
                .await
                .expect("proxy_from_env endpoint should bind with system CA");
            ep_proxy.close().await;
        });
    }

    #[test]
    fn advertised_addr_includes_relay_in_wan_with_relay_mode() {
        let id = SecretKey::generate().public();
        let ip_only = EndpointAddr::new(id).with_ip_addr("192.168.0.2:54668".parse().unwrap());
        let mut wan_cfg = IrohTransportConfig::default();
        wan_cfg.relay_urls = vec!["https://use1-2.relay.n0.iroh.link./".to_string()];

        let adv = advertised_endpoint_addr(&ip_only, &wan_cfg);
        let relays: Vec<String> = adv.relay_urls().map(|u| u.to_string()).collect();
        assert_eq!(
            relays,
            vec!["https://use1-2.relay.n0.iroh.link./".to_string()]
        );
        let diag = build_diagnostics(&wan_cfg, &adv, None, &id.to_string());
        assert!(diag.ticket_addr_modes.contains(&"relay".to_string()));
        assert!(diag.ticket_addr_modes.contains(&"direct-ip".to_string()));

        let disabled_cfg = IrohTransportConfig::private_mesh(None);
        let with_relay =
            ip_only.with_relay_url("https://use1-2.relay.n0.iroh.link./".parse().unwrap());
        let adv_disabled = advertised_endpoint_addr(&with_relay, &disabled_cfg);
        assert_eq!(adv_disabled.relay_urls().count(), 0);
    }
}
