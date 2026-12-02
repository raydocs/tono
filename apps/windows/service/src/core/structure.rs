use serde::{Deserialize, Serialize};
#[cfg(feature = "client")]
use serde_json::Value;
use sha2::{Digest as _, Sha256};

pub const OWNER_TOKEN_FILE_NAME: &str = ".tono-service-owner-token";
pub const LEGACY_OWNER_TOKEN_FILE_NAME: &str = ".clash-verge-service-owner-token";
pub const SERVICE_PROTOCOL_HEADER: &str = "X-Tono-Service-Protocol";
pub const LEGACY_SERVICE_PROTOCOL_HEADER: &str = "X-Clash-Verge-Service-Protocol";
pub const SESSION_TOKEN_HEX_LEN: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolVersion {
    pub epoch: u16,
    pub revision: u16,
}

impl ProtocolVersion {
    pub const fn current() -> Self {
        Self {
            epoch: crate::PROTOCOL_EPOCH,
            revision: crate::PROTOCOL_REVISION,
        }
    }

    pub fn header_value(self) -> String {
        format!("{}.{}", self.epoch, self.revision)
    }

    pub fn parse_header(value: &str) -> Option<Self> {
        let (epoch, revision) = value.split_once('.')?;
        Some(Self {
            epoch: epoch.parse().ok()?,
            revision: revision.parse().ok()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolInfo {
    pub build_version: String,
    pub protocol: ProtocolVersion,
    pub min_client_revision: u16,
    /// The Service's attempt epoch at the moment of this response (filled only by the serving
    /// side of the pipe; bumped by every explicit release and by an update takeover's Prepare).
    /// A destructive owner-gated request that carries a snapshot of this value older than the
    /// live epoch belongs to an attempt one of those already superseded, and the Service
    /// refuses it. `#[serde(default)]` so a client still parses an
    /// older Service's answer, which never carries the field — and such a Service also fails
    /// [`ProtocolInfo::supports_prepare_start_epoch`], so the defaulted zero is never sent as a
    /// freshness proof.
    #[serde(default)]
    pub release_epoch: u64,
}

impl ProtocolInfo {
    pub fn current() -> Self {
        Self {
            build_version: crate::VERSION.to_owned(),
            protocol: ProtocolVersion::current(),
            min_client_revision: crate::MIN_SUPPORTED_CLIENT_REVISION,
            // Only the serving side fills the real epoch (the GetVersion route); everywhere
            // else this stays the neutral value of the local build's protocol statement.
            release_epoch: 0,
        }
    }

    pub const fn supports_client(
        &self,
        client: ProtocolVersion,
        min_service_revision: u16,
    ) -> bool {
        self.protocol.epoch == client.epoch
            && self.protocol.revision >= min_service_revision
            && client.revision >= self.min_client_revision
    }

    /// Whether this service can stage a runtime in place instead of being stopped and restarted.
    ///
    /// Deliberately finer-grained than `supports_client`: an installed service that predates
    /// staging is still fully *compatible*, so it must not be pushed into a reinstall. Callers
    /// gate the fast path on this and fall back to stop + start when it is false.
    pub const fn supports_runtime_staging(&self) -> bool {
        self.protocol.epoch == ProtocolVersion::current().epoch
            && self.protocol.revision >= crate::MIN_SERVICE_REVISION_FOR_RUNTIME_STAGING
    }

    pub const fn supports_macos_kill_switch(&self) -> bool {
        self.protocol.epoch == ProtocolVersion::current().epoch
            && self.protocol.revision >= crate::MIN_SERVICE_REVISION_FOR_MACOS_KILL_SWITCH
    }

    pub const fn supports_macos_kill_switch_preflight(&self) -> bool {
        self.protocol.epoch == ProtocolVersion::current().epoch
            && self.protocol.revision >= crate::MIN_SERVICE_REVISION_FOR_MACOS_KILL_SWITCH_PREFLIGHT
    }

    pub const fn supports_windows_kill_switch(&self) -> bool {
        self.protocol.epoch == ProtocolVersion::current().epoch
            && self.protocol.revision >= crate::MIN_SERVICE_REVISION_FOR_WINDOWS_KILL_SWITCH
    }

    /// Whether this service has `POST /kill-switch/release` (the owner-gated release).
    pub const fn supports_kill_switch_release(&self) -> bool {
        self.protocol.epoch == ProtocolVersion::current().epoch
            && self.protocol.revision >= crate::MIN_SERVICE_REVISION_FOR_KILL_SWITCH_RELEASE
    }

    /// Whether this service persists the post-verification logical-session marker.
    pub const fn supports_kill_switch_verification(&self) -> bool {
        self.protocol.epoch == ProtocolVersion::current().epoch
            && self.protocol.revision >= crate::MIN_SERVICE_REVISION_FOR_KILL_SWITCH_VERIFICATION
    }

    /// Whether the Service provides the fail-closed DIRECT hot-reload bracket.
    pub const fn supports_direct_runtime_reload(&self) -> bool {
        self.protocol.epoch == ProtocolVersion::current().epoch
            && self.protocol.revision >= crate::MIN_SERVICE_REVISION_FOR_DIRECT_RUNTIME_RELOAD
    }

    /// Whether the Service persists learned control-plane addresses in ProgramData.
    pub const fn supports_bootstrap_pins(&self) -> bool {
        self.protocol.epoch == ProtocolVersion::current().epoch
            && self.protocol.revision >= crate::MIN_SERVICE_REVISION_FOR_BOOTSTRAP_PINS
    }

    /// Whether `POST /clash/prepare-start` enforces the release-epoch freshness snapshot the
    /// client copies from [`ProtocolInfo::release_epoch`] into the request.
    pub const fn supports_prepare_start_epoch(&self) -> bool {
        self.protocol.epoch == ProtocolVersion::current().epoch
            && self.protocol.revision >= crate::MIN_SERVICE_REVISION_FOR_PREPARE_START_EPOCH
    }

    /// Whether `StartClash` can run `sing-box.exe` instead of treating every core as mihomo.
    pub const fn supports_sing_box_core(&self) -> bool {
        self.protocol.epoch == ProtocolVersion::current().epoch
            && self.protocol.revision >= crate::MIN_SERVICE_REVISION_FOR_SING_BOX
    }

    /// Whether a connected sing-box session can replace its process for reviewed-app DIRECT.
    pub const fn supports_sing_box_direct(&self) -> bool {
        self.protocol.epoch == ProtocolVersion::current().epoch
            && self.protocol.revision >= crate::MIN_SERVICE_REVISION_FOR_SING_BOX_DIRECT
    }

    /// Whether `ReplaceSingBoxRuntime` verifies the signed traffic policy a DIRECT document comes
    /// from (#1280). An older Service admits the DIRECT shapes alone, so a new App skips the
    /// optional overlay against it and keeps the full tunnel.
    pub const fn supports_sing_box_direct_policy(&self) -> bool {
        self.protocol.epoch == ProtocolVersion::current().epoch
            && self.protocol.revision >= crate::MIN_SERVICE_REVISION_FOR_SING_BOX_DIRECT_POLICY
    }

    /// Whether, armed without a tunnel, rule C permits the [`crate::API_RELAYS`] for the Tono
    /// app (decision 090), so the App may reach the control plane through them alone (091).
    pub const fn supports_api_relay_permit(&self) -> bool {
        self.protocol.epoch == ProtocolVersion::current().epoch
            && self.protocol.revision >= crate::MIN_SERVICE_REVISION_FOR_API_RELAY_PERMIT
    }

    /// Whether `StartClash` admits the AI Home graph and installs the AI-prefix-only WFP scope.
    pub const fn supports_ai_home(&self) -> bool {
        self.protocol.epoch == ProtocolVersion::current().epoch
            && self.protocol.revision >= crate::MIN_SERVICE_REVISION_FOR_AI_HOME
    }

    /// Whether `CommitSingBoxDirect` verifies signed custom-port TCP endpoints and all-non-DNS-TCP
    /// IPv4 addresses against the compiled policy key.
    pub const fn supports_sing_box_direct_tcp_endpoints(&self) -> bool {
        self.protocol.epoch == ProtocolVersion::current().epoch
            && self.protocol.revision
                >= crate::MIN_SERVICE_REVISION_FOR_SING_BOX_DIRECT_TCP_ENDPOINTS
    }

    /// Whether the Service admits node-side residential (`homeTunnel`) VLESS selector outbounds.
    pub const fn supports_node_home(&self) -> bool {
        self.protocol.epoch == ProtocolVersion::current().epoch
            && self.protocol.revision >= crate::MIN_SERVICE_REVISION_FOR_NODE_HOME
    }
}

/// The image file name selects the engine. Omitted and unknown names stay mihomo,
/// which is what a revision-17 App sends.
pub fn is_sing_box_core_path(path: &str) -> bool {
    std::path::Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("sing-box.exe") || name.eq_ignore_ascii_case("sing-box")
        })
}

/// Arguments for one core start. sing-box ignores the mihomo directory and pipe flags.
pub fn core_launch_args(
    core_path: &str,
    config_dir: &str,
    config_path: &str,
    ipc_path: &str,
) -> Vec<String> {
    if is_sing_box_core_path(core_path) {
        vec![
            "run".to_string(),
            "-c".to_string(),
            config_path.to_string(),
            "--disable-color".to_string(),
        ]
    } else {
        vec![
            "-d".to_string(),
            config_dir.to_string(),
            "-f".to_string(),
            config_path.to_string(),
            if cfg!(windows) {
                "-ext-ctl-pipe".to_string()
            } else {
                "-ext-ctl-unix".to_string()
            },
            ipc_path.to_string(),
        ]
    }
}

/// Learned control-plane addresses persisted by GET/POST `/bootstrap-pins`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BootstrapPins {
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub addresses: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OwnerIdentity {
    Unix { uid: u32, gid: u32 },
    Windows { sid: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerCredentials {
    pub identity: OwnerIdentity,
    pub app_data_dir: String,
    pub token: Option<String>,
}

/// Body of `POST /kill-switch/release`. Absent on older clients, which must
/// keep the full release and must not install the secondary AI hold.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseKillSwitchPayload {
    #[serde(default)]
    pub apply_narrow_layer: bool,
    /// The release generation of the session this teardown is for (revision 21). The Service
    /// refuses it once a restore or a newer Connect has moved the generation on, so an old
    /// teardown cannot reach a newer session. Also the body of `POST /dns/restore`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_generation: Option<u64>,
}

/// `null` (older clients) or the payload object.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ReleaseKillSwitchBody {
    Options(ReleaseKillSwitchPayload),
    Absent(()),
}

impl ReleaseKillSwitchBody {
    pub fn apply_narrow_layer(&self) -> bool {
        match self {
            Self::Options(options) => options.apply_narrow_layer,
            Self::Absent(()) => false,
        }
    }

    pub fn release_generation(&self) -> Option<u64> {
        match self {
            Self::Options(options) => options.release_generation,
            Self::Absent(()) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthenticatedRequest<T> {
    pub credentials: OwnerCredentials,
    pub payload: T,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerSessionProof {
    pub generation: u64,
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthenticatedSessionRequest<T> {
    pub credentials: OwnerCredentials,
    pub session: OwnerSessionProof,
    pub payload: T,
}

/// A file the client owns and the service copies into the runtime generation.
///
/// The distinction from [`RemoteProvider`] is who writes the file: these are copied in by the
/// service and can therefore be compared against their source, so an unchanged one is skipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeAsset {
    pub source: String,
    pub destination: String,
}

/// A provider file the *core* fetches and owns; the service never writes it.
///
/// Recorded only so the service can tell a reusable download cache from a stale one. The core
/// will not re-fetch a provider whose file already exists, so when `url` changes underneath an
/// unchanged `destination` the cache must be deleted before the core reloads — otherwise it
/// keeps serving the previous source's content until the provider's own interval elapses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteProvider {
    pub destination: String,
    pub url: String,
}

/// The complete declaration of what a runtime generation should contain.
///
/// "Complete" is load-bearing: staging decides what to delete by subtracting this declaration
/// from what is on disk, so anything omitted here is something staging cannot reason about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeBundle {
    pub yaml: String,
    pub assets: Vec<RuntimeAsset>,
    /// Absent on the wire from clients older than revision 2; an empty list simply means
    /// staging cannot distinguish a reusable cache from a stale one and keeps neither.
    #[serde(default)]
    pub remote_providers: Vec<RemoteProvider>,
    pub core_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum MacosProxyConfig {
    Disabled,
    Global {
        host: String,
        port: u16,
        bypass: String,
    },
    Pac {
        url: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProxyApplyOutcome {
    NotRequested,
    Applied,
    DirectFallback { message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MacosKillSwitchMode {
    #[default]
    Disabled,
    Standard,
    Permanent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacosKillSwitchConfig {
    pub mode: MacosKillSwitchMode,
    pub tunnel_interface: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProxyProtocol {
    #[default]
    Tcp,
    Udp,
}

/// One proxy node endpoint the staged core binary is allowed to reach directly.
///
/// `ip` is a literal IP (v4 or v6) — the catalog contract guarantees literals, which is what
/// makes an exact WFP permit cheap. It is validated before any rule is written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyEndpoint {
    pub ip: String,
    pub port: u16,
    #[serde(default)]
    pub protocol: ProxyProtocol,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceProxyEndpointsRequest {
    pub proxy_endpoints: Vec<ProxyEndpoint>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceDirectEndpointsRequest {
    pub reload_id: u64,
    #[serde(default)]
    pub direct_endpoints: Vec<ProxyEndpoint>,
    /// Ports the App actually emitted process-scoped DIRECT rules for.
    ///
    /// Declared rather than inferred, because the Service cannot tell one pin from another:
    /// `direct_endpoints` is the union of the native-app, web and media pins, and a web pin is
    /// 80/443 exactly like a WeChat one. Gating the reviewed-port permit on "some pin exists"
    /// therefore rendered it for policies that route nothing to it — a web-only or media-only
    /// plan got the permit with no process rule anywhere.
    ///
    /// Empty is the fail-closed default and what an older App sends, so the permit simply does
    /// not render. The Service still validates every entry against its own
    /// `REVIEWED_DIRECT_PORTS`: the App proposes, the Service decides, and neither side alone
    /// can widen the boundary.
    #[serde(default)]
    pub reviewed_direct_ports: Vec<u16>,
}

fn default_restore_previous() -> bool {
    true
}

/// Revision 19. The JSON the compiler produced for the running sing-box process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceSingBoxRuntimeRequest {
    pub runtime_json: String,
    /// The first DIRECT install restores the previous full tunnel. A later
    /// rollback sets this false so failure cannot write DIRECT rules back.
    #[serde(default = "default_restore_previous")]
    pub restore_previous: bool,
    /// Revision 22. The signed traffic policy the DIRECT rules in `runtime_json` come from. The
    /// Service verifies it with the compiled-in policy key and admits only the DIRECT entries it
    /// lists. A document with no DIRECT rule (the full-tunnel rollback) needs none; an older App
    /// sends none, so a document with DIRECT rules is refused and the overlay is skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traffic_policy: Option<SignedTrafficPolicy>,
}

/// Revision 22. The traffic policy exactly as the control plane served it: the signed JSON
/// bytes, their detached Ed25519 signature (standard base64) over
/// `tono-traffic-policy-v1\n` + `json`, and the envelope's revision, which must equal the
/// revision embedded in the signed JSON when there is one.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedTrafficPolicy {
    pub revision: i64,
    pub json: String,
    pub signature: String,
}

impl std::fmt::Debug for SignedTrafficPolicy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SignedTrafficPolicy")
            .field("revision", &self.revision)
            .field("json_len", &self.json.len())
            .finish_non_exhaustive()
    }
}

/// Revision 19. Permits for the rules the App already read back. No reload id:
/// the Service creates the Committed lease itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitSingBoxDirectRequest {
    #[serde(default)]
    pub direct_endpoints: Vec<ProxyEndpoint>,
    #[serde(default)]
    pub reviewed_direct_ports: Vec<u16>,
    /// Revision 24. Exact public IPv4 addresses permitted on all non-DNS TCP ports
    /// (`1..=52`, `54..=852`, `854..=65535`), verified against `traffic_policy`.
    #[serde(default)]
    pub direct_tcp_addresses: Vec<String>,
    /// Revision 24. Signed traffic policy authorizing custom-port TCP endpoints and
    /// `direct_tcp_addresses` in WFP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traffic_policy: Option<SignedTrafficPolicy>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinalizeDirectRuntimeReloadRequest {
    pub reload_id: u64,
    /// Lower-case SHA-256 of the exact endpoint set whose post-install proofs the App completed.
    pub endpoint_digest: String,
}

/// Authenticated heartbeat for an already committed DIRECT lease. Keeping this separate from
/// finalize makes the one operation allowed to extend the deadline explicit on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenewDirectRuntimeReloadRequest {
    pub reload_id: u64,
    pub endpoint_digest: String,
}

/// Commit proof returned by both halves of the DIRECT runtime-reload bracket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectRuntimeReloadResult {
    pub owner_generation: u64,
    /// Volatile Service bracket identity. Every begin, including a replay after an ambiguous
    /// response, invalidates older replace/finalize requests from the same owner session.
    pub reload_id: u64,
    /// Lower-case SHA-256 of the canonical public endpoint tuples (never configuration secrets).
    pub endpoint_digest: String,
}

fn direct_protocol_order(protocol: ProxyProtocol) -> u8 {
    match protocol {
        ProxyProtocol::Tcp => 0,
        ProxyProtocol::Udp => 1,
    }
}

/// Normalize, sort, and deduplicate an exact DIRECT endpoint set before either side hashes it.
///
/// Admission policy (public-only addresses and the narrow WeChat port table) remains the
/// Service's responsibility. This shared wire helper only makes the commit proof impossible for
/// the App and Service to calculate differently.
pub fn canonical_direct_endpoints(
    endpoints: &[ProxyEndpoint],
) -> Result<Vec<ProxyEndpoint>, String> {
    let mut canonical = endpoints
        .iter()
        .map(|endpoint| {
            let ip = endpoint
                .ip
                .trim()
                .parse::<std::net::IpAddr>()
                .map_err(|_| format!("invalid DIRECT endpoint address {:?}", endpoint.ip))?;
            if endpoint.port == 0 {
                return Err(format!("invalid DIRECT endpoint port for {ip}"));
            }
            Ok(ProxyEndpoint {
                ip: ip.to_string(),
                port: endpoint.port,
                protocol: endpoint.protocol,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    canonical.sort_by(|left, right| {
        (
            left.ip.as_str(),
            left.port,
            direct_protocol_order(left.protocol),
        )
            .cmp(&(
                right.ip.as_str(),
                right.port,
                direct_protocol_order(right.protocol),
            ))
    });
    canonical.dedup();
    Ok(canonical)
}

/// Normalize, sort, and deduplicate exact IPv4-only DIRECT TCP addresses before hashing.
pub fn canonical_direct_tcp_addresses(addresses: &[String]) -> Result<Vec<String>, String> {
    let mut canonical = addresses
        .iter()
        .map(|raw| {
            raw.trim()
                .parse::<std::net::Ipv4Addr>()
                .map_err(|_| format!("invalid DIRECT TCP address {raw:?}"))
        })
        .collect::<Result<Vec<_>, String>>()?;
    canonical.sort_unstable();
    canonical.dedup();
    Ok(canonical
        .into_iter()
        .map(|address| address.to_string())
        .collect())
}

/// SHA-256 commit proof for a canonical exact DIRECT endpoint set.
pub fn direct_endpoint_digest(endpoints: &[ProxyEndpoint]) -> Result<String, String> {
    direct_endpoint_digest_with_tcp_addresses(endpoints, &[])
}

/// SHA-256 commit proof combining exact endpoint tuples and optional all-non-DNS-TCP IPv4 addresses.
/// When `tcp_addresses` is empty, the output is byte-identical to [`direct_endpoint_digest`].
pub fn direct_endpoint_digest_with_tcp_addresses(
    endpoints: &[ProxyEndpoint],
    tcp_addresses: &[String],
) -> Result<String, String> {
    let canonical = canonical_direct_endpoints(endpoints)?;
    let canonical_tcp = canonical_direct_tcp_addresses(tcp_addresses)?;
    let mut hash = Sha256::new();
    for endpoint in canonical {
        let ip = endpoint
            .ip
            .parse::<std::net::IpAddr>()
            .map_err(|_| "canonical DIRECT endpoint became invalid".to_owned())?;
        match ip {
            std::net::IpAddr::V4(address) => {
                hash.update([4]);
                hash.update(address.octets());
            }
            std::net::IpAddr::V6(address) => {
                hash.update([6]);
                hash.update(address.octets());
            }
        }
        hash.update([direct_protocol_order(endpoint.protocol)]);
        hash.update(endpoint.port.to_be_bytes());
    }
    if !canonical_tcp.is_empty() {
        hash.update(b"\xfftcp-direct-v1\0");
        for raw in canonical_tcp {
            let ip = raw
                .parse::<std::net::Ipv4Addr>()
                .map_err(|_| "canonical DIRECT TCP address became invalid".to_owned())?;
            hash.update(ip.octets());
        }
    }
    Ok(hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// The cross-platform (Windows) kill switch configuration, generalized from the macOS-only
/// [`MacosKillSwitchConfig`]. Accepted on Windows in [`StartClashRequest::windows_kill_switch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KillSwitchConfig {
    pub tunnel_interface: String,
    #[serde(default)]
    pub proxy_endpoints: Vec<ProxyEndpoint>,
    /// Bootstrap API channel destinations, as **literal public IPs**. The service never
    /// resolves a name here: a permit whose destination came out of the system resolver is a
    /// permit a hostile DHCP resolver or captive portal chose, and the client already pins
    /// literals for exactly that reason. Non-literals are dropped, not looked up.
    #[serde(default)]
    pub bootstrap_api_hosts: Vec<String>,
    /// Cloud-approved DIRECT endpoints (WeChat acceleration): exact `IP:port` tuples any
    /// process may reach on the physical NIC **while the tunnel is locked** — a DIRECT plan is
    /// a bypass of the tunnel, so it exists only while there is a tunnel to bypass.
    /// **omission = clear**: never persisted, never restored on service start, never inherited
    /// by the next arm.
    #[serde(default)]
    pub direct_endpoints: Vec<ProxyEndpoint>,
    /// AI Home mode (decision 130): install only the AI-prefix WFP blocks and locked tunnel
    /// permits, without a whole-host `WEIGHT_BLOCK_ALL` filter. Admitted only alongside the
    /// `ai-home` sing-box graph.
    #[serde(default)]
    pub ai_home_scoped: bool,
}

/// Reported via `GET /kill-switch/status`: which phase of the two-phase arm is live.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum KillSwitchStatusMode {
    /// Floor + session rules up, bootstrap API channel open, tunnel not yet permitted.
    Bootstrap,
    /// Full policy live: tunnel permitted, bootstrap API channel retracted.
    Locked,
    /// Armed but not connected: the API recovery channel stays open, the tunnel is absent.
    #[default]
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KillSwitchStatus {
    pub wanted: bool,
    /// This logical protection session has completed the app's full verification barrier.
    #[serde(default)]
    pub verified: bool,
    /// All expected WFP objects verified by key in the last check.
    pub live: bool,
    pub mode: KillSwitchStatusMode,
    /// Whether the last render actually included the tunnel permit.
    ///
    /// `mode` cannot answer this. A `Locked` session whose permit was retracted — the core was
    /// respawned, or the core instance could not be identified when the lock was taken — looks
    /// exactly like a `Locked` session that is carrying traffic, while in fact every
    /// application's traffic is dropped leaving the TUN and `wanted`/`verified`/`live` all keep
    /// reporting health. `#[serde(default)]` so an older client (which never sees the field)
    /// still parses the payload and reads the conservative `false`.
    #[serde(default)]
    pub tunnel_permit_rendered: bool,
    #[serde(default)]
    pub endpoints: Vec<ProxyEndpoint>,
    /// Digest of the volatile physical-interface DIRECT set. This is deliberately separate from
    /// `endpoints`, which names the selected proxy node permits.
    #[serde(default)]
    pub direct_endpoint_digest: String,
    #[serde(default)]
    pub last_error: Option<String>,
    /// The Service opened the network because a restored wanted session never proved Core.
    /// Older payloads omit it and read as false, so a user disconnect does not reconnect.
    /// Over IPC it is true only for the owner whose session was released (#1291).
    #[serde(default)]
    pub reconnect_after_release: bool,
    /// Whether the armed WFP barrier uses the AI-prefix-only `AI Home` scope rather than a
    /// whole-host block.
    #[serde(default)]
    pub ai_home_scoped: bool,
}

/// `POST /kill-switch/lock` payload. `None` locks the interface named at arm time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KillSwitchLockRequest {
    #[serde(default)]
    pub tunnel_interface: Option<String>,
}

/// `GET /dns/status` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DnsProtectionStatus {
    /// The service currently holds adapters on loopback DNS.
    pub enabled: bool,
    /// A pre-protection snapshot exists to restore from.
    pub snapshot_present: bool,
    /// Adapters covered by the snapshot.
    pub adapters: u32,
    #[serde(default)]
    pub last_error: Option<String>,
    /// Advisory only (X2-2, `TONO_DNS_POLICY_CONFLICT: …`): the adapters are protected, but the
    /// resolver policy Windows applies was observed to disagree. Never an error: update
    /// admission, startup takeover and the App's lost-response read-back decide on `last_error`
    /// alone, and a group-policy NRPT Tono cannot change must not close them. Omitted when absent
    /// so an older App or Service reads this status unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolver_policy_warning: Option<String>,
}

/// The service's network-change feed, aggregated into `/status`.
///
/// The product layer polls and compares `counter` against its last seen value: any increment
/// means sleep/wake or an adapter/route change happened, at which point `Connected` is
/// invalidated and the reconnect runs behind the still-armed barrier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct NetworkEventsStatus {
    /// Monotonic count of debounced network/power events since service start.
    pub counter: u64,
    #[serde(default)]
    pub last_kind: Option<String>,
    /// Unix seconds of the latest event.
    #[serde(default)]
    pub last_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct StopClashOptions {
    /// Absent means **do not release**. Releasing runs the full disarm — DNS restore plus the
    /// removal of every filter, the persistent block-all floor included — on protection that is
    /// machine-wide, so only a caller that says so explicitly may ask for it. A payload that
    /// omits the field (an older Clash-Verge-derived client sharing this service, a hand-rolled
    /// caller, a serialization regression) therefore stops the core and leaves the block armed.
    #[serde(default)]
    pub release_kill_switch: bool,
}

/// `null` was the v2.6.1 payload. It stays a distinct untagged variant so the shape still
/// parses, but it now means exactly what an options object with the field omitted means: keep
/// the kill switch armed. Because both arms agree on the absent-field answer, the untagged
/// variant *order* — which decides where an ambiguous payload lands — can no longer change what
/// a payload means; only an explicit `"release_kill_switch": true` releases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StopClashPayload {
    Legacy(()),
    Options(StopClashOptions),
}

impl StopClashPayload {
    pub fn release_kill_switch(&self) -> bool {
        match self {
            Self::Legacy(()) => false,
            Self::Options(value) => value.release_kill_switch,
        }
    }
}

/// `POST /clash/prepare-start` freshness proof: the client's snapshot of the Service's
/// attempt epoch, read from `GET /version` immediately before the mutating request.
/// Every explicit release bumps it together with the `RELEASE_EPOCH` StartClash snapshots
/// itself inside the Service, and an update takeover's Prepare bumps it too (see
/// `windows_kill_switch::attempt_epoch`); carrying the client's copy is what makes the gate
/// catch a request that was already in flight when the release completed — the in-Service
/// snapshot is only taken once the request arrives, which is too late for exactly that case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareCoreStartFreshness {
    pub release_epoch: u64,
}

/// `null` was the payload before revision 17. It stays a distinct untagged variant so the
/// shape still parses. A revision-17 Service accepts it from an older client, which still
/// pairs at the probe, and takes the release-epoch snapshot itself when the request arrives
/// (the pre-17 freshness). It does not refuse the request, because an older App that passes
/// the probe must not then fail every connection at this route. A client that has probed an
/// older Service still sends this arm, because that Service has no gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PrepareCoreStartPayload {
    Legacy(()),
    Freshness(PrepareCoreStartFreshness),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartClashRequest {
    pub runtime: RuntimeBundle,
    pub proposed_session_token: String,
    pub macos_proxy: Option<MacosProxyConfig>,
    #[serde(default)]
    pub kill_switch: Option<MacosKillSwitchConfig>,
    /// The Windows kill switch. Kept as a separate field from `kill_switch` so the macOS wire
    /// contract is byte-identical to what existing clients send; absent from older clients.
    #[serde(default)]
    pub windows_kill_switch: Option<KillSwitchConfig>,
    /// The release generation this App last saw (revision 21). A start prepared before a
    /// Restore internet carries the old one and is refused as stale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_generation: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerSessionHandle {
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartClashResult {
    pub session: OwnerSessionHandle,
    pub proxy_outcome: ProxyApplyOutcome,
    /// The release generation this session was admitted under (revision 21).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_generation: Option<u64>,
}

/// What staging a bundle into the running core's generation achieved.
///
/// `RestartRequired` is an outcome, not an error: staging is an optimisation that is allowed to
/// decline. Every way of declining leaves the generation exactly as the running core left it,
/// so the caller can fall back to stop + start — which builds a fresh generation and therefore
/// has none of the constraints that made staging decline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum StageRuntimeOutcome {
    /// The generation now matches the bundle. The core still runs the previous configuration
    /// until the caller points it at `config_path`.
    Staged {
        config_path: String,
    },
    RestartRequired {
        reason: StageRejection,
    },
}

/// Why staging declined. Each variant is a fact only the service can establish.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum StageRejection {
    /// No core is running, so there is nothing to reload into.
    CoreNotRunning,
    /// The bundle names a different core binary. A configuration reload would succeed and
    /// silently leave the previous binary running, which is worse than declining.
    CorePathChanged,
    /// A file that had to be replaced or removed could not be. Expected on Windows, where the
    /// running core holds handles on its provider files.
    RuntimeUnwritable { detail: String },
    /// The core was replaced while the runtime was being staged, so the work done so far was done
    /// for a core that is no longer there. The service's own watchdog can do this, and it restarts
    /// the core from the configuration still on disk — meaning the generation may now be serving a
    /// mixture nothing recorded.
    CoreRestarted,
}

#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServiceErrorCode {
    UnauthorizedOwner = 1001,
    NotActive = 1002,
    InvalidInstallLocation = 1003,
    InvalidRuntimeAsset = 1004,
    LegacyCleanupFailed = 1005,
    OwnerSwitchFailed = 1006,
    ProtocolMismatch = 1007,
    StaleOwnerSession = 1008,
    InvalidProxyConfig = 1009,
    ProxyClearFailed = 1010,
    ProxyApplyFailed = 1011,
    /// `POST /lifecycle/owner-goodbye` refused: the kill switch is armed, or the durable desired
    /// state wants (or cannot prove it does not want) the core running. Mapped to 409 Conflict.
    StillProtected = 1012,
    /// `POST /clash/prepare-start` refused: the request's client-snapshotted release epoch has
    /// been superseded by an explicit release (for an epoch-less legacy request, the Service's
    /// own arrival-time snapshot). The refusal happens before any Core is touched. Mapped to
    /// 409 Conflict.
    StaleReleaseEpoch = 1013,
    /// `StartClash` / `PrepareCoreStart` refused: the armed network protection belongs to a
    /// different local user whose Windows logon session still exists. Taking it over would stop
    /// that user's Core and hand their protection to the caller. Mapped to 409 Conflict.
    ProtectionHeldByAnotherUser = 1014,
    /// `StartClash` / `PrepareCoreStart` refused: the caller's Windows session is a Remote
    /// Desktop session (or cannot be confirmed as the console) and the caller holds no armed
    /// protection yet. Arming would block the physical interface that session arrives on, and the
    /// block cannot be released from outside the console. Mapped to 409 Conflict.
    RemoteSessionConnectRefused = 1015,
    /// A route that arms or widens protection could not prove that its caller is the registered
    /// installation's `Tono.exe` (registry, ACL or file read failed, or the tree was changing).
    /// Unlike `UnauthorizedOwner` this is not a verdict about the caller: retry. Release and the
    /// other disconnect routes never run this proof. Mapped to 503. (1013–1015
    /// are taken on main by `StaleReleaseEpoch`, `ProtectionHeldByAnotherUser` and
    /// `RemoteSessionConnectRefused`.)
    AppIdentityUnproven = 1016,
    /// `StartClash` refused: a Restore internet run holds the release lock right now. Retry
    /// once it has answered. Mapped to 409 Conflict.
    ReleaseInProgress = 1017,
    /// `StartClash` refused: the last Restore internet left a worker or a writer that may still
    /// change the network. Mapped to 409 Conflict.
    ReleaseUnfinished = 1018,
    /// `StartClash` refused: `release-state.json` cannot be read, and it is never retired
    /// automatically. Mapped to 409 Conflict.
    ReleaseRecordCorrupt = 1019,
    /// `StartClash` refused: it was prepared for a session a Restore internet already ended.
    /// Mapped to 409 Conflict.
    StaleGeneration = 1020,
}

pub fn owner_key(identity: &OwnerIdentity) -> String {
    match identity {
        OwnerIdentity::Unix { uid, .. } => uid.to_string(),
        OwnerIdentity::Windows { sid } => Sha256::digest(sid.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ClashConfig {
    pub core_config: CoreConfig,
    pub log_config: WriterConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoreConfig {
    pub core_path: String,
    pub core_ipc_path: String,
    pub config_path: String,
    pub config_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriterConfig {
    pub directory: String,
    pub max_log_size: u64,
    pub max_log_files: usize,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServiceLifecycleState {
    Starting = 0,
    Running = 1,
    RecoveringCore = 2,
    RecoveringIpc = 3,
    Fatal = 4,
}

impl ServiceLifecycleState {
    pub fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Running,
            2 => Self::RecoveringCore,
            3 => Self::RecoveringIpc,
            4 => Self::Fatal,
            _ => Self::Starting,
        }
    }
}

/// The privileged mutation currently owning the Service lifecycle writer.
///
/// This is intentionally a small wire enum rather than an arbitrary route string: status is an
/// authenticated diagnostic surface and must not reflect untrusted request paths or payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceOperationKind {
    PrepareCoreStart,
    StartCore,
    StopCore,
    StageRuntime,
    LockKillSwitch,
    BeginDirectRuntimeReload,
    ReplaceDirectEndpoints,
    FinalizeDirectRuntimeReload,
    RenewDirectRuntimeReload,
    ReplaceProxyEndpoints,
    VerifyKillSwitch,
    RestrictKillSwitch,
    ReleaseKillSwitch,
    EnableDns,
    RestoreDns,
    UpdateWriter,
    SetSystemProxy,
}

/// Observable metadata for the lifecycle writer. Reads never wait for this operation; they show
/// the last committed state plus this record so the UI can distinguish "old snapshot while a
/// mutation is running" from a frozen or unreachable Service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceOperationSnapshot {
    pub id: u64,
    pub kind: ServiceOperationKind,
    pub started_at_ms: u64,
    pub deadline_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStatusSnapshot {
    /// Monotonic within one Service process. It changes when a lifecycle operation starts or
    /// finishes, allowing polling clients to discard an older aggregate response.
    #[serde(default)]
    pub snapshot_generation: u64,
    /// Present only while a privileged mutation owns the lifecycle writer.
    #[serde(default)]
    pub active_operation: Option<ServiceOperationSnapshot>,
    pub is_active: bool,
    pub active_generation: Option<u64>,
    pub service_state: ServiceLifecycleState,
    pub core_pid: Option<u32>,
    /// Monotonic Core process-instance identity within one Service process. Unlike
    /// `restart_count`, this changes for every publication, including an ordinary app-driven
    /// replacement, and is sampled atomically with `core_pid` by the Service.
    #[serde(default)]
    pub core_generation: u32,
    pub core_started_at: Option<u64>,
    pub last_core_exit_reason: Option<String>,
    pub restart_count: u32,
    pub last_recovery_at: Option<u64>,
    pub desired_core_should_be_running: bool,
    pub desired_generation: u64,
    pub desired_updated_at: u64,
    /// `true` when this owner's durable desired state could not be read for this snapshot, so
    /// the three fields above are placeholders rather than observations. A client must not read
    /// an unknown desired state as "this owner lost its core": the read can fail transiently
    /// while the tunnel is perfectly healthy.
    #[serde(default)]
    pub desired_state_unknown: bool,
    #[serde(default)]
    pub macos_kill_switch_wanted: bool,
    #[serde(default)]
    pub macos_kill_switch_live: bool,
    #[serde(default)]
    pub macos_kill_switch_mode: MacosKillSwitchMode,
    /// Windows kill switch aggregate. `None` on platforms without the WFP backend; the
    /// `macos_kill_switch_*` fields above are untouched.
    #[serde(default)]
    pub kill_switch: Option<KillSwitchStatus>,
    /// Network/power event feed (Windows netmon); zeroed where no monitor exists.
    #[serde(default)]
    pub network_events: NetworkEventsStatus,
    /// Whether the Windows update store records an attempt that is not committed, read from the
    /// retained update state without its lock, a lease or a write (BRICK-W10). `None` when the
    /// Service could not read it, runs on another platform, or predates the field: unknown, never
    /// absence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_attempt_pending: Option<bool>,
    /// The release generation on disk (revision 21), read fresh for this snapshot. A teardown
    /// with no captured generation sends this one, so a Connect admitted after the read still
    /// refuses it. `None` when unreadable or from an older Service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_generation: Option<u64>,
    /// `kill_switch` describes an armed barrier that another signed-in Windows user owns, not
    /// this caller (#1290). Computed with the rule `authorize_write_for` applies to a release, so
    /// an intent whose owner record was lost (any caller may release it) is never reported as
    /// foreign. An older Service omits it and reads as false: the barrier is the caller's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kill_switch_held_by_another_user: bool,
    /// The secondary AI hold is installed with no armed session behind it: a Quit, a replacement
    /// sign-in, a crash or a failed update left it (decision 125). Only a full release removes
    /// it, so an App that finds this set owes the user that release on Sign Out even when it is
    /// idle. `None` from an older Service: unknown, and the App keeps its own in-process memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_hold_retained: Option<bool>,
}

impl ServiceStatusSnapshot {
    /// The snapshot as the calling App must read it. Another user's machine-wide barrier is not
    /// this caller's protection: the App must not fold it into its own state (Protected Offline,
    /// a refused Restore internet, a refused Quit). It reads the caller's own view, "no barrier
    /// of mine", while the flag itself stays set for anything that wants to say who holds it.
    #[must_use]
    pub fn seen_by_caller(mut self) -> Self {
        if self.kill_switch_held_by_another_user
            && let Some(status) = self.kill_switch.as_mut()
        {
            *status = KillSwitchStatus {
                wanted: false,
                verified: false,
                live: false,
                mode: KillSwitchStatusMode::Blocked,
                tunnel_permit_rendered: false,
                endpoints: Vec::new(),
                direct_endpoint_digest: direct_endpoint_digest(&[]).unwrap_or_default(),
                last_error: None,
                reconnect_after_release: false,
                ai_home_scoped: false,
            };
            // Another user's machine-wide barrier is armed, which a full release of ours could not
            // remove: do not promise this caller a hold to release.
            self.ai_hold_retained = self.ai_hold_retained.map(|_| false);
        }
        self
    }
}

/// Whether an already-running Windows Core is safe to preserve until `StartClash` replaces it.
///
/// This proof is intentionally shared by the App and Service. The App uses it to admit the
/// expected loopback-DNS collision during a fail-closed startup replacement; the Service uses it
/// to decide whether `PrepareCoreStart` may leave its supervised process alive before that bind
/// probe. Anything weaker must be stopped first, otherwise an inactive Tono Core can permanently
/// occupy `127.0.0.1:53` and prevent the replacement path from ever reaching `StartClash`.
pub fn is_protected_startup_replacement_candidate(
    snapshot: &ServiceStatusSnapshot,
    dns: &DnsProtectionStatus,
) -> bool {
    let protected_runtime = snapshot.kill_switch.as_ref().is_some_and(|status| {
        status.wanted
            && status.live
            && status.verified
            && status.mode == KillSwitchStatusMode::Locked
            && status.tunnel_permit_rendered
            && status.last_error.is_none()
    });
    snapshot.active_operation.is_none()
        && snapshot.is_active
        && snapshot.active_generation.is_some()
        && snapshot.service_state == ServiceLifecycleState::Running
        && snapshot.core_pid.is_some()
        && snapshot.desired_core_should_be_running
        && !snapshot.desired_state_unknown
        && protected_runtime
        && dns.enabled
        && dns.snapshot_present
        && dns.adapters > 0
        && dns.last_error.is_none()
}

#[cfg(feature = "response")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response<T> {
    pub code: u16,
    pub message: String,
    pub data: Option<T>,
}

impl Default for CoreConfig {
    fn default() -> Self {
        let core_ipc_path = if cfg!(windows) {
            format!(r"\\.\pipe\tono-core-{}", crate::CHANNEL_IDENTITY.id)
        } else if cfg!(feature = "test") {
            "/tmp/tono-service-ipc-test/tono-core.sock".to_string()
        } else if cfg!(target_os = "macos") {
            format!("/var/run/{}/users/0/tono-core.sock", crate::SERVICE_SLUG)
        } else {
            format!("/run/{}/users/0/tono-core.sock", crate::SERVICE_SLUG)
        };
        Self {
            core_path: "./clash".to_string(),
            core_ipc_path,
            config_path: "./config.yaml".to_string(),
            config_dir: "./configs".to_string(),
        }
    }
}

impl Default for WriterConfig {
    fn default() -> Self {
        Self {
            directory: "./logs".to_string(),
            max_log_size: 10 * 1024 * 1024, // 10 MB
            max_log_files: 8,
        }
    }
}

#[cfg(feature = "client")]
pub trait JsonConvert: Serialize + for<'de> Deserialize<'de> {
    /// 转换为 JSON Value
    fn to_json_value(&self) -> Result<Value, serde_json::Error> {
        serde_json::to_value(self)
    }
}
#[cfg(feature = "client")]
impl<T> JsonConvert for T where T: Serialize + for<'de> Deserialize<'de> {}

#[cfg(test)]
mod tests {
    use super::{
        MacosProxyConfig, OwnerIdentity, ProtocolInfo, ProtocolVersion, ReleaseKillSwitchBody,
        RuntimeBundle, ServiceErrorCode, ServiceStatusSnapshot, StartClashRequest,
        StopClashPayload, core_launch_args, is_sing_box_core_path, owner_key,
    };

    #[test]
    fn service_250_contract_round_trips_owner_session_and_proxy() {
        let request = StartClashRequest {
            runtime: RuntimeBundle {
                yaml: "mode: rule\n".to_owned(),
                assets: Vec::new(),
                remote_providers: Vec::new(),
                core_path: "/tmp/mihomo".to_owned(),
            },
            proposed_session_token: "11".repeat(32),
            macos_proxy: Some(MacosProxyConfig::Global {
                host: "127.0.0.1".to_owned(),
                port: 7897,
                bypass: "localhost".to_owned(),
            }),
            kill_switch: None,
            windows_kill_switch: None,
            release_generation: None,
        };
        let encoded = serde_json::to_vec(&request).expect("request should serialize");
        let decoded: StartClashRequest =
            serde_json::from_slice(&encoded).expect("request should deserialize");
        assert_eq!(decoded, request);
    }

    #[test]
    fn legacy_start_and_stop_payloads_remain_compatible() {
        let old_start = serde_json::json!({
            "runtime": { "yaml": "", "assets": [], "core_path": "/mihomo" },
            "proposed_session_token": "11".repeat(32),
            "macos_proxy": null
        });
        let decoded: StartClashRequest = serde_json::from_value(old_start).unwrap();
        assert_eq!(decoded.kill_switch, None);
    }

    /// Fail-closed wire default: disarming machine-wide protection needs an explicit request.
    /// Every shape that merely *omits* the flag — the v2.6.1 `null` payload, an empty options
    /// object, an options object that dropped the field — must keep the block armed, and the
    /// two payloads the current app actually sends must keep meaning exactly what they say.
    #[test]
    fn only_an_explicit_request_releases_the_kill_switch_after_stop() {
        for omitted in ["null", "{}"] {
            let payload: StopClashPayload = serde_json::from_str(omitted).unwrap();
            assert!(
                !payload.release_kill_switch(),
                "{omitted} must not disarm machine-wide protection"
            );
        }
        let keep: StopClashPayload =
            serde_json::from_str(r#"{"release_kill_switch":false}"#).unwrap();
        assert!(!keep.release_kill_switch());
        let release: StopClashPayload =
            serde_json::from_str(r#"{"release_kill_switch":true}"#).unwrap();
        assert!(release.release_kill_switch());

        // The untagged variant order decides which arm a payload lands in, so pin that both
        // arms of the current app's two payloads survive a round trip unchanged.
        for wanted in [false, true] {
            let sent = StopClashPayload::Options(super::StopClashOptions {
                release_kill_switch: wanted,
            });
            let encoded = serde_json::to_vec(&sent).unwrap();
            let decoded: StopClashPayload = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(decoded, sent);
            assert_eq!(decoded.release_kill_switch(), wanted);
        }
    }

    #[test]
    fn stable_session_error_codes_do_not_overlap_existing_codes() {
        assert_eq!(ServiceErrorCode::ProtocolMismatch as u16, 1007);
        assert_eq!(ServiceErrorCode::StaleOwnerSession as u16, 1008);
        assert_eq!(ServiceErrorCode::InvalidProxyConfig as u16, 1009);
        assert_eq!(ServiceErrorCode::ProxyClearFailed as u16, 1010);
        assert_eq!(ServiceErrorCode::ProxyApplyFailed as u16, 1011);
    }

    #[test]
    fn protocol_header_is_independent_from_the_build_version() {
        let current = ProtocolVersion::current();
        assert_eq!(
            ProtocolVersion::parse_header(&current.header_value()),
            Some(current)
        );
        assert!(ProtocolVersion::parse_header(crate::VERSION).is_none());
    }

    #[test]
    fn parse_header_bounded_garbage_does_not_panic() {
        assert_eq!(
            ProtocolVersion::parse_header("1.2"),
            Some(ProtocolVersion {
                epoch: 1,
                revision: 2
            })
        );
        assert!(ProtocolVersion::parse_header("").is_none());
        assert!(ProtocolVersion::parse_header("1").is_none());
        assert!(ProtocolVersion::parse_header("1.2.3").is_none());
        assert!(ProtocolVersion::parse_header("a.b").is_none());
        let mut state: u64 = 7;
        for _ in 0..32 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let text: String = (0..12)
                .map(|shift| {
                    let byte = b'0' + ((state >> (shift % 8)) & 0x0f) as u8;
                    byte as char
                })
                .collect();
            let _ = ProtocolVersion::parse_header(&text);
        }
    }

    #[test]
    fn staging_capability_keeps_its_feature_revision_after_the_protocol_floor_advances() {
        let mut older = ProtocolInfo::current();
        older.protocol.revision = crate::MIN_SERVICE_REVISION_FOR_RUNTIME_STAGING - 1;

        assert!(
            !older.supports_client(
                ProtocolVersion::current(),
                crate::MIN_REQUIRED_SERVICE_REVISION
            ),
            "the current wire contract must reject this old service"
        );
        assert!(
            !older.supports_runtime_staging(),
            "the feature gate must still record when staging itself was introduced"
        );
        assert!(ProtocolInfo::current().supports_runtime_staging());
    }

    #[test]
    fn staging_does_not_survive_an_epoch_change() {
        let mut newer_epoch = ProtocolInfo::current();
        newer_epoch.protocol.epoch += 1;
        newer_epoch.protocol.revision = crate::MIN_SERVICE_REVISION_FOR_RUNTIME_STAGING;

        assert!(
            !newer_epoch.supports_runtime_staging(),
            "a revision number means nothing across an epoch boundary"
        );
    }

    #[test]
    fn kill_switch_preflight_requires_revision_four_in_the_current_epoch() {
        let mut info = ProtocolInfo::current();
        info.protocol.revision = crate::MIN_SERVICE_REVISION_FOR_MACOS_KILL_SWITCH_PREFLIGHT - 1;
        assert!(!info.supports_macos_kill_switch_preflight());

        info.protocol.revision = crate::MIN_SERVICE_REVISION_FOR_MACOS_KILL_SWITCH_PREFLIGHT;
        assert!(info.supports_macos_kill_switch_preflight());

        info.protocol.epoch += 1;
        assert!(!info.supports_macos_kill_switch_preflight());
    }

    #[test]
    fn windows_kill_switch_requires_revision_five_in_the_current_epoch() {
        let mut info = ProtocolInfo::current();
        info.protocol.revision = crate::MIN_SERVICE_REVISION_FOR_WINDOWS_KILL_SWITCH - 1;
        assert!(!info.supports_windows_kill_switch());

        info.protocol.revision = crate::MIN_SERVICE_REVISION_FOR_WINDOWS_KILL_SWITCH;
        assert!(info.supports_windows_kill_switch());

        info.protocol.epoch += 1;
        assert!(!info.supports_windows_kill_switch());
    }

    #[test]
    fn network_events_status_defaults_for_older_snapshots() {
        // Older services never sent the field; newer clients must still parse their snapshots.
        let old_snapshot = serde_json::json!({
            "is_active": false,
            "active_generation": null,
            "service_state": "Running",
            "core_pid": null,
            "core_started_at": null,
            "last_core_exit_reason": null,
            "restart_count": 0,
            "last_recovery_at": null,
            "desired_core_should_be_running": false,
            "desired_generation": 0,
            "desired_updated_at": 0
        });
        let decoded: super::ServiceStatusSnapshot =
            serde_json::from_value(old_snapshot).expect("old snapshot should deserialize");
        assert_eq!(
            decoded.network_events,
            super::NetworkEventsStatus::default()
        );
        assert_eq!(decoded.kill_switch, None);

        let status = super::NetworkEventsStatus {
            counter: 7,
            last_kind: Some("network-change (ip-interface/route)".to_owned()),
            last_at: Some(1_700_000_000),
        };
        let encoded = serde_json::to_vec(&status).expect("status should serialize");
        assert_eq!(
            serde_json::from_slice::<super::NetworkEventsStatus>(&encoded)
                .expect("status should deserialize"),
            status
        );
    }

    #[test]
    fn kill_switch_release_requires_revision_six_in_the_current_epoch() {
        let mut info = ProtocolInfo::current();
        info.protocol.revision = crate::MIN_SERVICE_REVISION_FOR_KILL_SWITCH_RELEASE - 1;
        assert!(!info.supports_kill_switch_release());

        info.protocol.revision = crate::MIN_SERVICE_REVISION_FOR_KILL_SWITCH_RELEASE;
        assert!(info.supports_kill_switch_release());

        info.protocol.epoch += 1;
        assert!(!info.supports_kill_switch_release());
    }

    #[test]
    fn kill_switch_verification_requires_revision_eight_in_the_current_epoch() {
        let mut info = ProtocolInfo::current();
        info.protocol.revision = crate::MIN_SERVICE_REVISION_FOR_KILL_SWITCH_VERIFICATION - 1;
        assert!(!info.supports_kill_switch_verification());

        info.protocol.revision = crate::MIN_SERVICE_REVISION_FOR_KILL_SWITCH_VERIFICATION;
        assert!(info.supports_kill_switch_verification());

        info.protocol.epoch += 1;
        assert!(!info.supports_kill_switch_verification());
    }

    #[test]
    fn windows_kill_switch_config_is_absent_from_older_clients() {
        use super::{KillSwitchConfig, KillSwitchStatus, KillSwitchStatusMode, ProxyProtocol};

        let old_start = serde_json::json!({
            "runtime": { "yaml": "", "assets": [], "core_path": "/mihomo" },
            "proposed_session_token": "11".repeat(32),
            "macos_proxy": null,
            "kill_switch": null
        });
        let decoded: StartClashRequest = serde_json::from_value(old_start).unwrap();
        assert_eq!(decoded.windows_kill_switch, None);

        let config = KillSwitchConfig {
            tunnel_interface: "Tono".to_owned(),
            proxy_endpoints: vec![super::ProxyEndpoint {
                ip: "203.0.113.7".to_owned(),
                port: 443,
                protocol: ProxyProtocol::Tcp,
            }],
            bootstrap_api_hosts: vec!["api.example.com".to_owned()],
            direct_endpoints: Vec::new(),
            ai_home_scoped: false,
        };
        let encoded = serde_json::to_vec(&config).expect("config should serialize");
        assert_eq!(
            serde_json::from_slice::<KillSwitchConfig>(&encoded)
                .expect("config should deserialize"),
            config
        );

        let status = KillSwitchStatus {
            wanted: true,
            verified: false,
            live: true,
            mode: KillSwitchStatusMode::Bootstrap,
            tunnel_permit_rendered: true,
            endpoints: config.proxy_endpoints.clone(),
            direct_endpoint_digest: super::direct_endpoint_digest(&[]).unwrap(),
            last_error: None,
            reconnect_after_release: false,
            ai_home_scoped: false,
        };
        let encoded = serde_json::to_vec(&status).expect("status should serialize");
        assert_eq!(
            serde_json::from_slice::<KillSwitchStatus>(&encoded)
                .expect("status should deserialize"),
            status
        );
        // A payload from a build that predates the field still parses, and reads the
        // conservative value — the app must not infer "the permit is up" from its absence.
        let older = serde_json::json!({
            "wanted": true,
            "verified": true,
            "live": true,
            "mode": "locked",
            "endpoints": [],
        });
        let parsed = serde_json::from_value::<KillSwitchStatus>(older)
            .expect("an older payload without the field must still parse");
        assert!(!parsed.tunnel_permit_rendered);
        assert!(!parsed.reconnect_after_release);
        assert!(!parsed.ai_home_scoped);
        assert_eq!(parsed.mode, KillSwitchStatusMode::Locked);
        assert_eq!(
            serde_json::from_value::<KillSwitchStatusMode>(serde_json::json!("locked")).unwrap(),
            KillSwitchStatusMode::Locked
        );
    }

    #[test]
    fn protocol_compatibility_is_epoch_and_revision_based() {
        let info = ProtocolInfo::current();
        let current = ProtocolVersion::current();
        assert!(info.supports_client(current, crate::MIN_REQUIRED_SERVICE_REVISION));
        assert!(!info.supports_client(
            ProtocolVersion {
                epoch: current.epoch.saturating_add(1),
                revision: current.revision,
            },
            crate::MIN_REQUIRED_SERVICE_REVISION,
        ));
        assert!(!info.supports_client(
            ProtocolVersion {
                epoch: current.epoch,
                revision: info.min_client_revision.saturating_sub(1),
            },
            crate::MIN_REQUIRED_SERVICE_REVISION,
        ));
    }

    #[test]
    fn direct_runtime_reload_requires_revision_ten_in_the_current_epoch() {
        let mut info = ProtocolInfo::current();
        info.protocol.revision = 9;
        assert!(!info.supports_direct_runtime_reload());
        info.protocol.revision = 10;
        assert!(info.supports_direct_runtime_reload());
        info.protocol.epoch = info.protocol.epoch.saturating_add(1);
        assert!(!info.supports_direct_runtime_reload());
    }

    #[test]
    fn bootstrap_pins_require_revision_thirteen_in_the_current_epoch() {
        let mut info = ProtocolInfo::current();
        info.protocol.revision = 12;
        assert!(!info.supports_bootstrap_pins());
        info.protocol.revision = 13;
        assert!(info.supports_bootstrap_pins());
        info.protocol.epoch = info.protocol.epoch.saturating_add(1);
        assert!(!info.supports_bootstrap_pins());
    }

    #[test]
    fn unix_owner_key_is_decimal_uid() {
        let identity = OwnerIdentity::Unix { uid: 501, gid: 20 };

        assert_eq!(owner_key(&identity), "501");
    }

    #[test]
    fn windows_owner_key_is_stable_and_does_not_embed_sid() {
        let identity = OwnerIdentity::Windows {
            sid: "S-1-5-21-1-2-3-1001".to_string(),
        };

        let first = owner_key(&identity);
        let second = owner_key(&identity);

        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
        assert!(!first.contains("S-1-5"));
        assert!(
            first
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
    }

    #[cfg(feature = "test")]
    #[test]
    fn an_absent_release_body_does_not_apply_the_narrow_layer() {
        let absent: ReleaseKillSwitchBody = serde_json::from_str("null").unwrap();
        assert!(!absent.apply_narrow_layer());
        let present: ReleaseKillSwitchBody =
            serde_json::from_str(r#"{"apply_narrow_layer":true}"#).unwrap();
        assert!(present.apply_narrow_layer());
        let omitted: ReleaseKillSwitchBody = serde_json::from_str("{}").unwrap();
        assert!(!omitted.apply_narrow_layer());
    }

    #[test]
    fn sing_box_launch_args_are_run_c_and_mihomo_keeps_its_flags() {
        let sing = core_launch_args(
            r"C:\Program Files\Tono\sing-box.exe",
            r"C:\runtime",
            r"C:\runtime\config.json",
            r"\\.\pipe\tono",
        );
        assert_eq!(
            sing,
            vec![
                "run".to_string(),
                "-c".to_string(),
                r"C:\runtime\config.json".to_string(),
                "--disable-color".to_string(),
            ]
        );
        let mihomo = core_launch_args(
            r"C:\Program Files\Tono\tono-core.exe",
            r"C:\runtime",
            r"C:\runtime\config.yaml",
            r"\\.\pipe\tono",
        );
        assert!(
            mihomo
                .windows(2)
                .any(|pair| pair[0] == "-f" && pair[1] == r"C:\runtime\config.yaml")
        );
        assert!(!mihomo.iter().any(|arg| arg == "run"));
        assert!(is_sing_box_core_path("sing-box"));
        assert!(!is_sing_box_core_path("tono-core.exe"));
    }

    #[test]
    fn sing_box_direct_requires_revision_nineteen() {
        let mut info = ProtocolInfo::current();
        info.protocol.revision = 18;
        assert!(info.supports_sing_box_core());
        assert!(!info.supports_sing_box_direct());
        info.protocol.revision = 19;
        assert!(info.supports_sing_box_direct());
    }

    /// Decision 091: a revision-19 Service, which may predate the relay permit, keeps the App's
    /// full walk while armed without a tunnel.
    #[test]
    fn api_relay_permit_requires_revision_twenty() {
        let mut info = ProtocolInfo::current();
        info.protocol.revision = 19;
        assert!(!info.supports_api_relay_permit());
        info.protocol.revision = 20;
        assert!(info.supports_api_relay_permit());
    }

    #[test]
    fn sing_box_core_requires_revision_eighteen() {
        let mut info = ProtocolInfo::current();
        info.protocol.revision = 17;
        assert!(!info.supports_sing_box_core());
        info.protocol.revision = 18;
        assert!(info.supports_sing_box_core());
    }

    #[test]
    fn node_home_requires_revision_twenty_five_and_current_protocol_matches() {
        assert_eq!(crate::PROTOCOL_REVISION, 25);
        let mut info = ProtocolInfo::current();
        assert!(info.supports_node_home());
        info.protocol.revision = 24;
        assert!(!info.supports_node_home());
        info.protocol.revision = 25;
        assert!(info.supports_node_home());
        info.protocol.epoch = info.protocol.epoch.saturating_add(1);
        assert!(!info.supports_node_home());
    }
    /// A `/status` payload whose Windows barrier is armed, verified and live.
    fn snapshot_with_barrier(held_by_another_user: bool) -> ServiceStatusSnapshot {
        let mut snapshot = serde_json::from_value::<ServiceStatusSnapshot>(serde_json::json!({
            "is_active": false,
            "active_generation": null,
            "service_state": "Running",
            "core_pid": null,
            "core_started_at": null,
            "last_core_exit_reason": null,
            "restart_count": 0,
            "last_recovery_at": null,
            "desired_core_should_be_running": false,
            "desired_generation": 0,
            "desired_updated_at": 0,
            "kill_switch": {
                "wanted": true,
                "verified": true,
                "live": true,
                "mode": "locked",
                "endpoints": [],
            },
        }))
        .expect("status payload parses");
        snapshot.kill_switch_held_by_another_user = held_by_another_user;
        snapshot
    }

    /// #1290: a second user's App reads another user's machine-wide barrier as "none of mine",
    /// so it neither shows Protected Offline nor asks a Quit to release what it cannot release.
    #[test]
    fn another_users_barrier_reads_as_no_barrier_of_the_callers() {
        let seen = snapshot_with_barrier(true).seen_by_caller();
        let status = seen.kill_switch.expect("the reading stays present");
        assert!(!status.wanted && !status.verified && !status.live);
        assert!(seen.kill_switch_held_by_another_user, "the flag still says who holds it");
    }

    /// Decision 125: another user's armed barrier is not a hold this caller could release.
    #[test]
    fn another_users_barrier_is_not_a_hold_the_caller_owes_a_release_for() {
        let mut snapshot = snapshot_with_barrier(true);
        snapshot.ai_hold_retained = Some(true);
        assert_eq!(snapshot.seen_by_caller().ai_hold_retained, Some(false));
        let mut own = snapshot_with_barrier(false);
        own.ai_hold_retained = Some(true);
        assert_eq!(own.seen_by_caller().ai_hold_retained, Some(true));
    }

    /// An older Service omits the field: unknown, never "no hold".
    #[test]
    fn a_snapshot_from_an_older_service_reports_no_hold_information() {
        let snapshot = snapshot_with_barrier(false);
        assert_eq!(snapshot.ai_hold_retained, None);
        let json = serde_json::to_value(&snapshot).unwrap();
        assert!(json.get("ai_hold_retained").is_none(), "an absent report is not serialized");
    }

    #[test]
    fn the_callers_own_barrier_is_read_unchanged() {
        let seen = snapshot_with_barrier(false).seen_by_caller();
        let status = seen.kill_switch.expect("the reading stays present");
        assert!(status.wanted && status.verified && status.live);
    }
}
