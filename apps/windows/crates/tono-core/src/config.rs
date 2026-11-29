//! Owned runtime configuration.
//!
//! The runtime is generated locally per connect from validated catalog
//! nodes only — imported YAML is never copied. Every control value is
//! forced; there is no user-facing override. The controller secret is
//! 32 random bytes (base64) per start and exists only in the in-memory
//! runtime copy; [`redact_secret`] produces the disk-safe variant.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_yaml_ng::{Mapping, Value};
use thiserror::Error;

use crate::catalog::CatalogHomeSocks5;
use crate::node::{
    EXIT_GROUP_NAME, NodeProtocol, NodeRejection, ValidatedNode, validate_node_set,
};

pub const MIXED_PORT: u16 = 28990;
pub const EXTERNAL_CONTROLLER: &str = "127.0.0.1:9090";
pub const TUN_DEVICE_NAME: &str = "Tono";
pub const FAKE_IP_RANGE: &str = "198.18.0.1/16";
/// How long the OS may cache a fake-ip answer.
///
/// Mihomo's default is 1s, so every app re-queries once a second. Those
/// answers stay on the local fake-ip map and never leave the machine. 30s is
/// the recovery bound: macOS does not flush mDNSResponder on disconnect, and a
/// missed Windows flush must not leave apps on 198.18.0.0/16. After this TTL
/// the next lookup uses the restored resolver and the machine has network again.
pub const FAKE_IP_TTL_SECONDS: i64 = 30;
pub const DNS_LISTEN: &str = "127.0.0.1:53";
/// Names of the physical-interface-bound DIRECT outbounds (present only when
/// the corresponding DirectPlan rules exist).
pub const DIRECT_GROUP_NAME: &str = "Tono-China-Direct";
pub const WEB_DIRECT_GROUP_NAME: &str = "Tono-China-Web-Direct";
pub use crate::direct_domains::{
    ADDRESS_FREE_WEB_SUFFIXES, ALWAYS_ADDRESS_FREE_WEB_SUFFIXES, CLAUDE_HOME_DOMAINS,
    CLAUDE_HOME_IPV4_CIDRS, CLOUD_IPV4_CIDRS, CLOUD_IPV6_CIDRS, CLOUD_VIDEO_DOMAINS,
    DEDICATED_MODEL_API_SUFFIXES, ENCRYPTED_DNS_PORTS, MOBILE_HOME_AUX_SUFFIXES,
    OVERSEAS_CLOUD_SUFFIXES, OVERSEAS_UDP_REJECT_IPV4_CIDRS, OVERSEAS_UDP_REJECT_IPV6_CIDRS,
    PUBLIC_STUN_SUFFIXES, STUN_UDP_PORTS, X_CLOUD_SUFFIXES, is_address_free_web_suffix,
    is_valid_signed_web_suffix,
};

/// Main and known helper executables for the three reviewed China-office
/// clients. These names are used only alongside exact cloud-approved media
/// IP/port tuples; TCP raw-IP traffic uses the signature-verified path regexes
/// discovered by `signed_apps`.
pub const REVIEWED_DIRECT_PROCESS_NAMES: [&str; 17] = [
    "WeChat.exe",
    "Weixin.exe",
    "xwechat.exe",
    "WeChatAppEx.exe",
    "WeChatPlayer.exe",
    "WeixinPlay.exe",
    "WeChatApp.exe",
    "WeixinApp.exe",
    "WeChatBrowser.exe",
    "DingTalk.exe",
    "dingtalk.exe",
    "DingTalkHelper.exe",
    "DingTalkLauncher.exe",
    "Feishu.exe",
    "feishu.exe",
    "Lark.exe",
    "lark.exe",
];
/// Desktop assistants that should share Claude's residential (or exit) path.
/// Command-line `node.exe` is deliberately absent: it would capture every
/// Node process on the machine.
pub const HOME_PROCESS_NAMES: [&str; 19] = [
    "Claude.exe",
    "claude.exe",
    "Claude Helper.exe",
    "ChatGPT.exe",
    "chatgpt.exe",
    "Codex.exe",
    "codex.exe",
    "Cursor.exe",
    "Code.exe",
    "Code Helper.exe",
    "Windsurf.exe",
    "Trae.exe",
    "Zed.exe",
    "VSCodium.exe",
    "Cursor Helper.exe",
    "Windsurf Helper.exe",
    "Grok.exe",
    "grok.exe",
    "Grok Helper.exe",
];
/// Windows install-tree fragments whose helpers should share the home (or
/// exit) hop. These are contains-matches, not identity: a mistaken hit still
/// leaves through the tunnel. The AND payload cannot contain `,` or `()`.
/// `claude\versions` covers Claude Code's versioned launcher (`2.1.223`),
/// whose process name is not `claude.exe`.
const HOME_PROCESS_PATH_FRAGMENTS: [&str; 14] = [
    "AnthropicClaude",
    r"claude\versions",
    r".local\share\claude",
    "claude-code",
    r"@anthropic-ai\claude-code",
    r"@anthropic-ai+claude-code",
    "ChatGPT",
    r"openai\codex",
    r"Programs\cursor",
    r"Microsoft VS Code",
    "Windsurf",
    r"Programs\Trae",
    "VSCodium",
    r"Programs\Grok",
];
/// Signed WeChat/DingTalk/Feishu install prefixes that may join a DirectPlan.
/// Discovery is bounded so a poisoned registry cannot grow the rule table
/// without limit.
pub const MAX_WECHAT_PROCESS_PATH_REGEXES: usize = 16;
/// Name of the Claude→home-broadband select group, present only when the
/// catalog carries a verified `homeProxy` or `homeSocks5` routing directive.
pub const CLAUDE_HOME_GROUP_NAME: &str = "Tono-Claude-Home";
/// Name of the chained residential SOCKS5 outbound emitted when the catalog
/// carries a verified `homeSocks5` directive. It dials through `Tono-Exit`
/// (`dialer-proxy`), so the chain hop follows the user's node selection and
/// the VPS needs no change.
pub const HOME_SOCKS5_OUTBOUND_NAME: &str = "Tono-Home-Residential";
/// Reserved prefix for per-exit hidden VLESS outbounds emitted by `homeTunnel`
/// (`Tono-Home-<ExitBase>`). Catalog nodes may never carry this prefix.
pub const HOME_TUNNEL_OUTBOUND_PREFIX: &str = "Tono-Home-";

/// Resolve the active VLESS catalog exit node that `Tono-Home-Residential`
/// defaults to when `homeTunnel` is in force. Strips any `" · hy2"` transport
/// suffix on `selected`, prefers that matching VLESS exit when listed in
/// `tunnel.exit_base_names`, and otherwise falls back to the first listed
/// VLESS exit in catalog-acknowledged order.
pub fn select_home_tunnel_exit<'a>(
    selected: &str,
    nodes: &'a [ValidatedNode],
    tunnel: &crate::catalog::CatalogHomeTunnel,
) -> Option<&'a ValidatedNode> {
    let selected_base = crate::node::catalog_base_name(selected);
    let mut first_vless = None;
    for base in &tunnel.exit_base_names {
        let Some(candidate) = nodes
            .iter()
            .find(|node| !node.is_hysteria2() && node.name == *base)
        else {
            continue;
        };
        if candidate.name == selected_base {
            return Some(candidate);
        }
        if first_vless.is_none() {
            first_vless = Some(candidate);
        }
    }
    first_vless
}

/// DoH resolvers pinned through the exit group; the `#Tono-Exit` fragment
/// routes the lookups through the tunnel. Mihomo races every `nameserver`
/// in parallel. The backup stays on `fallback` and is queried only when
/// `fallback-lazy-query` is set and the primary answer is not usable.
pub const DOH_PRIMARY_NAMESERVER: &str = "https://1.1.1.1/dns-query#Tono-Exit";
pub const DOH_BACKUP_NAMESERVER: &str = "https://8.8.8.8/dns-query#Tono-Exit";
pub const DOH_NAMESERVERS: [&str; 2] = [DOH_PRIMARY_NAMESERVER, DOH_BACKUP_NAMESERVER];
/// The only rules the runtime ever carries (§5).
pub const RULES: [&str; 3] = [
    "IP-CIDR,127.0.0.0/8,DIRECT,no-resolve",
    "IP-CIDR6,::1/128,DIRECT,no-resolve",
    "MATCH,Tono-Exit",
];

/// Why runtime generation failed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConfigError {
    #[error("selected node is not in the catalog: {0}")]
    MissingSelection(String),
    #[error("the required residential route is unavailable or invalid")]
    ResidentialRouteUnavailable,
    #[error("node set rejected: {0}")]
    Node(#[from] NodeRejection),
    #[error("direct plan rejected: {0}")]
    DirectPlan(String),
    #[error("runtime listener plan rejected: {0}")]
    RuntimePorts(String),
}

/// Per-connection loopback listeners. The App gives the mixed listener an ephemeral port used
/// only for a post-failure cross-check: a request through that listener bypasses WinTUN while
/// still exercising the selected node. It therefore distinguishes node/Core egress failure from
/// a broken Windows TUN data plane without weakening the real TUN connection verdict. The
/// controller must be non-zero because the App needs its exact authenticated endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimePorts {
    pub mixed_port: u16,
    pub controller_port: u16,
}

impl Default for RuntimePorts {
    fn default() -> Self {
        Self {
            mixed_port: MIXED_PORT,
            controller_port: 9090,
        }
    }
}

/// The exact China-DIRECT overlay for one connect. All
/// fields are already policy-validated by the caller; `build_owned_runtime`
/// re-checks the invariants that guard the tunnel (interface shape, no
/// rule targeting the selected node's IP).
///
/// - `hosts`: (domain, pinned IP) pairs rendered into the top-level
///   `hosts:` section (grouped per domain, sorted).
/// - `tcp_wechat_rules`: exact (host, IP, port) tuples for reviewed native-app
///   TCP rules (the field name is retained for wire/API compatibility).
/// - `tcp_web_rules`: exact (host, IP, TCP/443) tuples for reviewed web rules.
/// - `web_suffix_rules`: (suffix, TCP port) tuples for suffix-level web
///   direct rules — no pinned IP, TCP only, sorted by (suffix, port).
/// - `udp_wechat_rules`: exact (IP, port) tuples for reviewed native-app media
///   UDP rules (ports ⊆ {443, 8000}).
/// - `wechat_process_path_regexes`: extra PROCESS-PATH-REGEX rows for signed
///   WeChat, DingTalk and Feishu install trees. Empty keeps name-only matching.
///   Each pattern is re-checked at build time so a bad payload cannot ship.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectPlan {
    pub physical_interface: String,
    pub hosts: Vec<(String, String)>,
    pub tcp_wechat_rules: Vec<(String, std::net::Ipv4Addr, u16)>,
    pub tcp_web_rules: Vec<(String, std::net::Ipv4Addr, u16)>,
    pub web_suffix_rules: Vec<(String, u16)>,
    pub udp_wechat_rules: Vec<(std::net::Ipv4Addr, u16)>,
    pub tcp_direct_endpoints: Vec<(std::net::Ipv4Addr, u16)>,
    pub tcp_direct_addresses: Vec<std::net::Ipv4Addr>,
    pub wechat_process_path_regexes: Vec<String>,
    /// Ports the kill switch will let the staged core reach directly, straight from
    /// `tono_service_protocol::REVIEWED_DIRECT_PORTS`. The process rules below are
    /// constrained to exactly this set, so what gets *routed* to the physical interface and
    /// what the WFP permit *lets out* are the same surface by construction. Empty means the
    /// caller declared no permit, and no process rule is emitted at all — the fail-closed
    /// default.
    pub reviewed_direct_ports: Vec<u16>,
}

impl DirectPlan {
    /// Accept a Windows interface alias exactly as returned by `MIB_IF_ROW2::Alias`. Aliases are
    /// user-visible Unicode and commonly contain localized text, dots, parentheses, or trademark
    /// characters. The runtime is serialized through `serde_yaml`, so validation needs to reject
    /// control characters and ambiguous surrounding whitespace rather than imposing an ASCII
    /// grammar. The Windows API reserves 257 UTF-16 code units including the terminator.
    pub fn validate_physical_interface(interface: &str) -> Result<(), ConfigError> {
        let reject =
            || ConfigError::DirectPlan(format!("invalid physical interface: {interface:?}"));
        if interface.is_empty()
            || interface.trim() != interface
            || interface.encode_utf16().count() > 256
            || interface.chars().any(char::is_control)
        {
            return Err(reject());
        }
        let lowered = interface.to_lowercase();
        if lowered == "tono" || matches!(lowered.as_str(), "lo" | "lo0" | "loopback") {
            return Err(reject());
        }
        Ok(())
    }

    /// Whether the runtime emits address-free `DOMAIN-SUFFIX` web-direct rules: only alongside
    /// the signed native-app path permit, and only for reviewed address-free suffixes.
    fn emits_address_free_web(&self) -> bool {
        !self.tcp_wechat_rules.is_empty()
            && !self.wechat_process_path_regexes.is_empty()
            && self
                .web_suffix_rules
                .iter()
                .any(|(suffix, _)| is_address_free_web_suffix(suffix))
    }
}

/// Whether a PROCESS-PATH-REGEX payload can be embedded in a Mihomo AND rule
/// without changing how that rule parses. Commas split sub-rules and
/// parentheses delimit them; a pattern that contains either is refused.
pub fn is_rule_payload_safe(pattern: &str) -> bool {
    !pattern.is_empty()
        && pattern.len() <= 2_048
        && !pattern.contains([',', '(', ')'])
        && pattern.chars().all(|character| {
            let value = character as u32;
            value >= 0x20 && value != 0x7F && value != 0x85 && value != 0x2028 && value != 0x2029
        })
}

/// Kind of Windows process-path regex to emit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsPathRegexKind {
    /// `^prefix` — every executable under a signed WeChat install tree.
    AnchoredPrefix,
    /// `^file$` — one verified portable executable, no directory grant.
    ExactFile,
    /// Unanchored contains-match for a home-assistant folder fragment.
    ContainsFragment,
}

/// Build a Mihomo PROCESS-PATH-REGEX payload from a Windows path or fragment.
///
/// `(?i)` cannot be used: parentheses would break the AND splitter. ASCII
/// letters become `[Xx]` classes instead, and `\` / `/` both match so Mihomo's
/// reported separator cannot miss the rule.
pub fn windows_path_regex(path: &str, kind: WindowsPathRegexKind) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.len() > 1_024 {
        return None;
    }
    let mut pattern = String::new();
    if matches!(
        kind,
        WindowsPathRegexKind::AnchoredPrefix | WindowsPathRegexKind::ExactFile
    ) {
        pattern.push('^');
    }
    for character in trimmed.chars() {
        push_windows_path_regex_char(&mut pattern, character);
    }
    if kind == WindowsPathRegexKind::ExactFile {
        pattern.push('$');
    }
    is_rule_payload_safe(&pattern).then_some(pattern)
}

/// Anchored prefix regex for a signed WeChat install directory. The directory
/// must already end with a separator so helpers under it match and a sibling
/// folder does not.
pub fn wechat_prefix_path_regex(prefix: &str) -> Option<String> {
    let normalized = normalize_windows_prefix(prefix)?;
    windows_path_regex(&normalized, WindowsPathRegexKind::AnchoredPrefix)
}

/// Exact-file regex for a verified portable WeChat executable.
pub fn wechat_file_path_regex(path: &str) -> Option<String> {
    let normalized = normalize_windows_file(path)?;
    windows_path_regex(&normalized, WindowsPathRegexKind::ExactFile)
}

/// Home-assistant folder fragments, already encoded for AND-rule emission.
pub fn home_process_path_regexes() -> Vec<String> {
    HOME_PROCESS_PATH_FRAGMENTS
        .iter()
        .filter_map(|fragment| windows_path_regex(fragment, WindowsPathRegexKind::ContainsFragment))
        .collect()
}

fn normalize_windows_prefix(prefix: &str) -> Option<String> {
    let mut value = prefix.trim().replace('/', "\\");
    if value.is_empty() {
        return None;
    }
    if !value.ends_with('\\') {
        value.push('\\');
    }
    is_windows_path_shape(&value).then_some(value)
}

fn normalize_windows_file(path: &str) -> Option<String> {
    let value = path.trim().replace('/', "\\");
    if value.ends_with('\\') || !is_windows_path_shape(&value) {
        return None;
    }
    Some(value)
}

fn is_windows_path_shape(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes[2] == b'\\'
        && !path.contains("..")
        && path.chars().all(|character| {
            let value = character as u32;
            value >= 0x20 && value != 0x7F
        })
}

fn push_windows_path_regex_char(pattern: &mut String, character: char) {
    match character {
        '/' | '\\' => pattern.push_str(r"[\\/]"),
        ',' => pattern.push_str(r"\x2c"),
        '(' => pattern.push_str(r"\x28"),
        ')' => pattern.push_str(r"\x29"),
        letter if letter.is_ascii_alphabetic() => {
            pattern.push('[');
            pattern.push(letter.to_ascii_uppercase());
            pattern.push(letter.to_ascii_lowercase());
            pattern.push(']');
        }
        special @ ('.' | '^' | '$' | '*' | '+' | '?' | '{' | '}' | '[' | ']' | '|') => {
            pattern.push('\\');
            pattern.push(special);
        }
        other => pattern.push(other),
    }
}

fn validate_wechat_process_path_regexes(patterns: &[String]) -> Result<(), ConfigError> {
    if patterns.len() > MAX_WECHAT_PROCESS_PATH_REGEXES {
        return Err(ConfigError::DirectPlan(format!(
            "too many reviewed direct process-path regexes: {}",
            patterns.len()
        )));
    }
    for pattern in patterns {
        if !pattern.starts_with('^') || !is_rule_payload_safe(pattern) {
            return Err(ConfigError::DirectPlan(format!(
                "reviewed direct process-path regex is not safe to emit: {pattern:?}"
            )));
        }
    }
    Ok(())
}

/// 32 random bytes, base64-encoded — the per-start controller secret (§5).
pub fn generate_controller_secret() -> String {
    STANDARD.encode(rand::random::<[u8; 32]>())
}

/// Build the owned Mihomo runtime (§5). `nodes` must come from catalog
/// admission; `selected` must name one of them and is placed first in the
/// single `Tono-Exit` group. `direct` is the optional WeChat-DIRECT
/// overlay — `None` produces byte-identical output to a plan-less build.
pub fn build_owned_runtime(
    nodes: &[ValidatedNode],
    selected: &str,
    secret: &str,
    direct: Option<&DirectPlan>,
) -> Result<OwnedRuntime, ConfigError> {
    build_owned_runtime_with_ports(nodes, selected, secret, direct, None, None, RuntimePorts::default())
}

/// Build the owned runtime with listeners chosen for this connection generation. This removes
/// the fixed 7890/9090 collision without allowing cloud/user configuration to choose a bind.
///
/// `home_proxy` is the catalog's verified `homeProxy` routing directive: when it names one of
/// `nodes`, Claude processes and the Claude/Anthropic domains exit through a dedicated
/// `Tono-Claude-Home` group holding that node alone, and the node's address joins the TUN
/// route exclusions so Mihomo's second Reality socket stays out of the tunnel. A name not in
/// `nodes` (stale caller) is rejected rather than silently changing the final egress.
///
/// `home_socks5` is the catalog's verified `homeSocks5` directive and takes precedence over
/// `home_proxy` (mirroring [`crate::catalog::sanitize_routing`]): the group then holds a
/// chained SOCKS5 outbound that dials the residential upstream through the user's selected
/// node (`dialer-proxy: Tono-Exit`). The upstream stays inside the tunnel, so it joins
/// neither the TUN route exclusions nor the WFP permit set.
pub fn build_owned_runtime_with_ports(
    nodes: &[ValidatedNode],
    selected: &str,
    secret: &str,
    direct: Option<&DirectPlan>,
    home_proxy: Option<&str>,
    home_socks5: Option<&CatalogHomeSocks5>,
    ports: RuntimePorts,
) -> Result<OwnedRuntime, ConfigError> {
    if ports.controller_port == 0 {
        return Err(ConfigError::RuntimePorts(
            "controller port must be non-zero".to_string(),
        ));
    }
    if ports.mixed_port != 0 && ports.mixed_port == ports.controller_port {
        return Err(ConfigError::RuntimePorts(
            "mixed and controller listeners must use different ports".to_string(),
        ));
    }
    validate_node_set(nodes)?;
    let selected = selected.trim();
    let selected_node = nodes
        .iter()
        .find(|node| node.name == selected)
        .ok_or_else(|| ConfigError::MissingSelection(selected.to_string()))?;
    crate::catalog::validate_residential_routing(
        &crate::catalog::CatalogRouting {
            home_proxy: home_proxy.map(str::to_owned),
            default_proxy: None,
            home_socks5: home_socks5.cloned(),
            home_tunnel: None,
        },
        nodes,
    ).map_err(|_| ConfigError::ResidentialRouteUnavailable)?;
    // `home_socks5` wins over `home_proxy`: a catalog home node is ignored
    // while a chained residential upstream is in force.
    let home_node = if home_socks5.is_some() {
        None
    } else {
        home_proxy.and_then(|name| nodes.iter().find(|node| node.name == name))
    };
    let mut route_exclusions = vec![format!("{}/32", selected_node.server)];
    if let Some(home) = home_node
        && home.server != selected_node.server
    {
        route_exclusions.push(format!("{}/32", home.server));
    }

    if let Some(plan) = direct {
        DirectPlan::validate_physical_interface(&plan.physical_interface)?;
        validate_wechat_process_path_regexes(&plan.wechat_process_path_regexes)?;
        // A DIRECT rule that targets the selected node's own IP would pull
        // the tunnel's control socket out of the tunnel.
        let hits_node = plan
            .tcp_wechat_rules
            .iter()
            .chain(plan.tcp_web_rules.iter())
            .any(|(_, ip, _)| *ip == selected_node.server)
            || plan
                .udp_wechat_rules
                .iter()
                .any(|(ip, _)| *ip == selected_node.server);
        if hits_node {
            return Err(ConfigError::DirectPlan(format!(
                "direct rule targets the selected node: {}",
                selected_node.server
            )));
        }
    }

    let yaml = serde_yaml_ng::to_string(&runtime_value(
        nodes,
        selected,
        secret,
        &route_exclusions,
        direct,
        HomeRoute { node: home_node, socks5: home_socks5 },
        ports,
    ))
    .map_err(|err| ConfigError::Node(NodeRejection::Malformed(err.to_string())))?;
    Ok(OwnedRuntime {
        yaml: quote_block_sequence_scalars_with_flow_indicators(&yaml),
    })
}

/// serde_yaml_ng emits PROCESS-PATH-REGEX character classes unquoted
/// (`[Aa][Nn]…`). go-yaml, which Mihomo uses, treats `[` as a flow
/// sequence. Quote those block-sequence scalars so the sidecar loads the
/// rule as one string.
fn quote_block_sequence_scalars_with_flow_indicators(yaml: &str) -> String {
    let mut lines: Vec<String> = yaml
        .lines()
        .map(|line| {
            let trimmed = line.trim_start();
            let Some(scalar) = trimmed.strip_prefix("- ") else {
                return line.to_string();
            };
            if scalar.starts_with('\'') || scalar.starts_with('"') {
                return line.to_string();
            }
            // A sequence entry can start a mapping (`- name: Tokyo [primary]`).
            // Its value is already serialized safely; quoting the entire entry
            // would turn the mapping into a scalar and orphan the following keys.
            if scalar.contains(": ") {
                return line.to_string();
            }
            if !(scalar.contains('[') || scalar.contains(']') || scalar.contains('{') || scalar.contains('}'))
            {
                return line.to_string();
            }
            let indent = &line[..line.len() - trimmed.len()];
            let escaped = scalar.replace('\'', "''");
            format!("{indent}- '{escaped}'")
        })
        .collect();
    if yaml.ends_with('\n') {
        lines.push(String::new());
    }
    lines.join("\n")
}

/// A freshly built owned runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedRuntime {
    yaml: String,
}

impl OwnedRuntime {
    /// Full runtime YAML including the controller secret. In-memory only.
    pub fn yaml(&self) -> &str {
        &self.yaml
    }

    /// Disk-safe copy with the controller secret blanked (§5: the secret
    /// exists only in the service-held runtime copy).
    pub fn redacted_yaml(&self) -> String {
        redact_secret(&self.yaml)
    }
}

/// Blank the top-level `secret` key. Returns the input unchanged if it is
/// not a YAML mapping (never the case for [`build_owned_runtime`] output).
pub fn redact_secret(runtime_yaml: &str) -> String {
    let Ok(mut value) = serde_yaml_ng::from_str::<Value>(runtime_yaml) else {
        return runtime_yaml.to_string();
    };
    if let Some(mapping) = value.as_mapping_mut() {
        let key = Value::String("secret".to_string());
        if mapping.contains_key(&key) {
            mapping.insert(key, Value::String(String::new()));
        }
    }
    let yaml = serde_yaml_ng::to_string(&value).unwrap_or_else(|_| runtime_yaml.to_string());
    quote_block_sequence_scalars_with_flow_indicators(&yaml)
}

fn string(value: &str) -> Value {
    Value::String(value.to_string())
}

fn strings(values: &[&str]) -> Value {
    Value::Sequence(values.iter().map(|value| string(value)).collect())
}

fn put(mapping: &mut Mapping, key: &str, value: Value) {
    mapping.insert(string(key), value);
}

/// Mihomo proxy map for one admitted node.
///
/// Mihomo refuses a Reality dial that has no uTLS fingerprint
/// (`REALITY is based on uTLS, please set a client-fingerprint`) and retries
/// until the connect budget is gone. `chrome` is the default when the signed
/// catalog omits `client-fingerprint`. An explicit catalog value is kept.
/// This is not `skip-cert-verify`: Reality still checks the public key, and
/// Hysteria2 still pins the leaf.
fn proxy_mapping(node: &ValidatedNode) -> Value {
    let mut mapping = node.to_runtime_mapping();
    // Only `sing-box` consumes `down-mbps`; Mihomo ignores unknown hy2 keys.
    mapping.remove(string("down-mbps"));
    if node.protocol == NodeProtocol::VlessReality {
        let key = string("client-fingerprint");
        if !mapping.contains_key(&key) {
            mapping.insert(key, string("chrome"));
        }
    }
    Value::Mapping(mapping)
}

fn direct_outbound(name: &str, physical_interface: &str) -> Value {
    let mut outbound = Mapping::new();
    put(&mut outbound, "name", string(name));
    put(&mut outbound, "type", string("direct"));
    put(&mut outbound, "udp", Value::Bool(true));
    // Mihomo v1.19.29 accepts `ipv4`, not `ipv4-only`. Unknown values silently fall back to
    // dual-stack, which would make this security boundary weaker than the IPv4-only rule/WFP
    // plan around it.
    put(&mut outbound, "ip-version", string("ipv4"));
    // Current Mihomo releases remove proxy groups carrying interface-name.
    // The supported form binds the concrete DIRECT outbound instead.
    put(&mut outbound, "interface-name", string(physical_interface));
    Value::Mapping(outbound)
}

fn home_socks5_outbound(socks5: &CatalogHomeSocks5) -> Value {
    let mut outbound = Mapping::new();
    put(&mut outbound, "name", string(HOME_SOCKS5_OUTBOUND_NAME));
    put(&mut outbound, "type", string("socks5"));
    put(&mut outbound, "server", string(&socks5.host));
    put(&mut outbound, "port", Value::Number(socks5.port.into()));
    put(&mut outbound, "username", string(&socks5.username));
    put(&mut outbound, "password", string(&socks5.password));
    // Client-side chaining: the residential upstream is dialed through
    // whatever node the user currently has selected in Tono-Exit, so the
    // chain hop follows a node switch and the VPS needs no change.
    put(&mut outbound, "dialer-proxy", string(EXIT_GROUP_NAME));
    // The Claude rules pointing here are TCP-scoped; the upstream never
    // carries UDP (the UDP REJECT row stays ahead of any fallthrough).
    put(&mut outbound, "udp", Value::Bool(false));
    Value::Mapping(outbound)
}

/// The two ways Claude traffic can be routed to a home exit, passed together so
/// `runtime_value` stays within clippy's argument limit.
#[derive(Clone, Copy)]
struct HomeRoute<'a> {
    node: Option<&'a ValidatedNode>,
    socks5: Option<&'a CatalogHomeSocks5>,
}

fn runtime_value(
    nodes: &[ValidatedNode],
    selected: &str,
    secret: &str,
    route_exclusions: &[String],
    direct: Option<&DirectPlan>,
    home: HomeRoute<'_>,
    ports: RuntimePorts,
) -> Value {
    let mut root = Mapping::new();
    // Extra listeners stay disabled (macOS owned-runtime parity); the only
    // ingress is the mixed port below, bound locally.
    put(&mut root, "port", Value::Number(0.into()));
    put(&mut root, "socks-port", Value::Number(0.into()));
    put(&mut root, "redir-port", Value::Number(0.into()));
    put(
        &mut root,
        "mixed-port",
        Value::Number(ports.mixed_port.into()),
    );
    // `allow-lan: false` already limits Mihomo's normal listener scope. Keep the concrete bind as
    // a second, explicit boundary because the diagnostic port is not part of the product API and
    // must never become reachable from another machine after a future Mihomo default changes.
    put(&mut root, "bind-address", string("127.0.0.1"));
    put(&mut root, "allow-lan", Value::Bool(false));
    // IPv6 would be a second data plane. AAAA dials fail-close and retry IPv4.
    put(&mut root, "ipv6", Value::Bool(false));
    put(&mut root, "mode", string("rule"));
    put(&mut root, "log-level", string("warning"));
    // Without the top-level udp flag Mihomo shortcuts TUN UDP sessions to a
    // ruleless DIRECT dial (QUIC, Discord STUN, …) — the real egress leaks
    // past the tunnel and the MATCH fallback never runs. Every UDP packet
    // must face the rule engine like TCP does.
    put(&mut root, "udp", Value::Bool(true));
    // Second HTTP sample, so the UI delay is the warm path RTT rather than the
    // cold Reality+TLS handshake (which reads 400–800 ms on a healthy Japan
    // exit). Connect no longer treats `/delay` as the data-plane verdict, so
    // the doubled request cannot stall the fail-closed TUN check.
    put(&mut root, "unified-delay", Value::Bool(true));
    // Dial every resolved address at once. With `ipv6: false` this does not open a
    // second data plane; it only removes the serial wait when a name has more
    // than one A record. Certificate checks are unchanged.
    put(&mut root, "tcp-concurrent", Value::Bool(true));
    // Activity is an all-application view, not just a view of PROCESS rules.
    // `strict` may skip lookup when an earlier destination rule matched (notably
    // Claude residential traffic), and `off` loses every cloud-only attribution.
    // Ask the local desktop core to look up every flow. Lookup can still fail:
    // never infer an application from a hostname or promise complete coverage.
    put(&mut root, "find-process-mode", string("always"));
    let mut profile = Mapping::new();
    // Never let a stale cache.db choice resurrect an old selection.
    put(&mut profile, "store-selected", Value::Bool(false));
    put(&mut root, "profile", Value::Mapping(profile));
    put(
        &mut root,
        "external-controller",
        string(&format!("127.0.0.1:{}", ports.controller_port)),
    );
    put(&mut root, "secret", string(secret));

    // WeChat-DIRECT: pin resolved domain addresses into `hosts:` so the
    // runtime never depends on a resolver for them (F/Mac Build 28).
    if let Some(plan) = direct
        && !plan.hosts.is_empty()
    {
        let mut grouped: std::collections::BTreeMap<&str, std::collections::BTreeSet<&str>> =
            std::collections::BTreeMap::new();
        for (domain, address) in &plan.hosts {
            grouped
                .entry(domain.as_str())
                .or_default()
                .insert(address.as_str());
        }
        let mut hosts = Mapping::new();
        for (domain, addresses) in grouped {
            hosts.insert(
                Value::String(domain.to_string()),
                Value::Sequence(addresses.iter().map(|address| string(address)).collect()),
            );
        }
        put(&mut root, "hosts", Value::Mapping(hosts));

        // WeChat helpers may dial HTTPDNS results as raw IPs. Recover TLS SNI
        // only for reviewed pinned hosts, without globally replacing destinations.
        let force_domains: Vec<Value> = plan
            .hosts
            .iter()
            .map(|(host, _)| host.as_str())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(string)
            .collect();
        let mut tls = Mapping::new();
        put(
            &mut tls,
            "ports",
            Value::Sequence(vec![Value::Number(443.into())]),
        );
        let mut sniff = Mapping::new();
        put(&mut sniff, "TLS", Value::Mapping(tls));
        let mut sniffer = Mapping::new();
        put(&mut sniffer, "enable", Value::Bool(true));
        // A sniffed SNI feeds `RuleHost()` but the dial keeps the original IP. With an
        // address-free suffix rule in the same runtime, a raw-IP dial carrying a listed SNI
        // would take the physical interface to any address. Signed WeChat raw-IP dials
        // already match their path rules there, so pure-IP sniffing is off in that runtime.
        // Mihomo defaults this key to true, so it is always written explicitly.
        put(&mut sniffer, "parse-pure-ip", Value::Bool(!plan.emits_address_free_web()));
        put(&mut sniffer, "override-destination", Value::Bool(false));
        put(&mut sniffer, "sniff", Value::Mapping(sniff));
        put(&mut sniffer, "force-domain", Value::Sequence(force_domains));
        put(&mut root, "sniffer", Value::Mapping(sniffer));
    }

    let mut dns = Mapping::new();
    put(&mut dns, "enable", Value::Bool(true));
    put(&mut dns, "listen", string(DNS_LISTEN));
    // Top-level `ipv6: false` is not always enough to skip the AAAA lookup.
    // An unanswered AAAA sits on the first request in front of the A answer.
    put(&mut dns, "ipv6", Value::Bool(false));
    put(&mut dns, "enhanced-mode", string("fake-ip"));
    put(&mut dns, "fake-ip-range", string(FAKE_IP_RANGE));
    put(&mut dns, "fake-ip-ttl", Value::Number(FAKE_IP_TTL_SECONDS.into()));
    // VLESS Reality cannot carry UDP. prefer-h3 races a QUIC probe against the
    // first TLS handshake and, on failure, drops the HTTP client. HTTP/2
    // keep-alive (mihomo's 5-minute idle pool) is the reuse path. Leave it off
    // so a DoH miss still falls through to the second server instead of a reset.
    put(&mut dns, "prefer-h3", Value::Bool(false));
    // Default is already LRU with stale. Name it so a later edit cannot switch
    // to arc, which drops stale answers and turns a slow upstream into a miss.
    put(&mut dns, "cache-algorithm", string("lru"));
    put(&mut dns, "respect-rules", Value::Bool(true));
    put(&mut dns, "use-hosts", Value::Bool(true));
    // One primary. A second URL on this list is a second Reality handshake
    // on every lookup. The backup is https through the same exit, and
    // mihomo asks it only after the primary answer is empty or an error.
    // Exits are IPv4, and the proxy resolver has no fallback of its own.
    put(&mut dns, "nameserver", strings(&[DOH_PRIMARY_NAMESERVER]));
    put(&mut dns, "fallback", strings(&[DOH_BACKUP_NAMESERVER]));
    put(&mut dns, "fallback-lazy-query", Value::Bool(true));
    put(
        &mut dns,
        "proxy-server-nameserver",
        strings(&[DOH_PRIMARY_NAMESERVER]),
    );
    put(&mut root, "dns", Value::Mapping(dns));

    let mut tun = Mapping::new();
    put(&mut tun, "enable", Value::Bool(true));
    put(&mut tun, "stack", string("gvisor"));
    put(&mut tun, "device", string(TUN_DEVICE_NAME));
    put(&mut tun, "auto-route", Value::Bool(true));
    put(&mut tun, "auto-detect-interface", Value::Bool(true));
    put(&mut tun, "strict-route", Value::Bool(true));
    // gVisor ICMP would otherwise attempt a host-direct socket (macOS
    // parity; honored where the core build supports it).
    put(&mut tun, "disable-icmp-forwarding", Value::Bool(true));
    put(&mut tun, "dns-hijack", strings(&["any:53", "tcp://any:53"]));
    // Keeps Mihomo's own Reality sockets out of the tunnel: the selected
    // node's address, plus the home node's when split routing is in force.
    put(
        &mut tun,
        "route-exclude-address",
        Value::Sequence(route_exclusions.iter().map(|ip| string(ip)).collect()),
    );
    put(&mut root, "tun", Value::Mapping(tun));

    let mut proxies: Vec<Value> = nodes.iter().map(proxy_mapping).collect();
    if let Some(socks5) = home.socks5 {
        proxies.push(home_socks5_outbound(socks5));
    }
    if let Some(plan) = direct {
        let has_wechat = !plan.tcp_wechat_rules.is_empty() || !plan.udp_wechat_rules.is_empty();
        // Address-free suffix routes are enabled only alongside the signed
        // native-app path permit. That permit is what gives the staged core a
        // bounded TCP port escape through WFP; without it, a suffix route
        // would match in Mihomo and then be dropped by the kill switch.
        let has_address_free_web = plan.emits_address_free_web();
        let has_web = !plan.tcp_web_rules.is_empty() || has_address_free_web;
        if has_wechat {
            proxies.push(direct_outbound(DIRECT_GROUP_NAME, &plan.physical_interface));
        }
        if has_web {
            proxies.push(direct_outbound(
                WEB_DIRECT_GROUP_NAME,
                &plan.physical_interface,
            ));
        }
    }
    put(&mut root, "proxies", Value::Sequence(proxies));

    let mut groups: Vec<Value> = Vec::new();
    let mut ordered: Vec<&str> = Vec::with_capacity(nodes.len());
    ordered.push(selected);
    ordered.extend(
        nodes
            .iter()
            .map(|node| node.name.as_str())
            .filter(|name| *name != selected),
    );
    let mut group = Mapping::new();
    put(&mut group, "name", string(EXIT_GROUP_NAME));
    put(&mut group, "type", string("select"));
    put(
        &mut group,
        "proxies",
        Value::Sequence(ordered.iter().map(|name| string(name)).collect()),
    );
    groups.push(Value::Mapping(group));
    if home.socks5.is_some() {
        // Claude split routing via the cloud-assigned residential exit: the
        // dedicated group holds exactly the chained SOCKS5 outbound.
        let mut home_group = Mapping::new();
        put(&mut home_group, "name", string(CLAUDE_HOME_GROUP_NAME));
        put(&mut home_group, "type", string("select"));
        put(
            &mut home_group,
            "proxies",
            Value::Sequence(vec![string(HOME_SOCKS5_OUTBOUND_NAME)]),
        );
        groups.push(Value::Mapping(home_group));
    } else if let Some(home_node) = home.node {
        // Claude split routing: a dedicated group holding exactly the bound
        // home-broadband node, so the Claude rules below cannot follow the
        // user's Tono-Exit selection.
        let mut home_group = Mapping::new();
        put(&mut home_group, "name", string(CLAUDE_HOME_GROUP_NAME));
        put(&mut home_group, "type", string("select"));
        put(
            &mut home_group,
            "proxies",
            Value::Sequence(vec![string(&home_node.name)]),
        );
        groups.push(Value::Mapping(home_group));
    }
    put(&mut root, "proxy-groups", Value::Sequence(groups));

    // Loopback, protected Claude processes, exact DIRECT pins, then MATCH.
    let mut rules: Vec<String> = RULES[..RULES.len() - 1]
        .iter()
        .map(|rule| rule.to_string())
        .collect();
    // Specific video/API exceptions precede Google parents and every
    // Home/DIRECT process rule. Keep the same TCP-only contract without a
    // Home hop or DIRECT plan, including when the cloud exit supports HY2 UDP.
    for domain in CLOUD_VIDEO_DOMAINS {
        rules.push(format!("AND,((NETWORK,TCP),(DOMAIN-SUFFIX,{domain})),{EXIT_GROUP_NAME}"));
        rules.push(format!("AND,((NETWORK,UDP),(DOMAIN-SUFFIX,{domain})),REJECT"));
    }
    if home.node.is_some() || home.socks5.is_some() {
        // TCP-scoped on purpose: these pins sit ahead of the UDP REJECT rows,
        // and a network-agnostic Claude pin would swallow UDP into a group
        // that cannot carry it (Vision) — Mihomo's fallback for that is a
        // ruleless DIRECT dial, leaking Claude's UDP to the physical egress.
        // With TCP scope, Claude UDP falls through to REJECT and the app
        // retries over TCP, through the tunnel.
        // No PROCESS-NAME here: a Chrome tab to ChatGPT / Claude / Grok /
        // Perplexity / Gemini takes the same residential hop as the apps.
        // Domain identity comes first so npm/bun Claude Code is covered by
        // its real hosts without capturing every node.exe connection.
        for domain in CLAUDE_HOME_DOMAINS {
            rules.push(format!(
                "AND,((NETWORK,TCP),(DOMAIN-SUFFIX,{domain})),{CLAUDE_HOME_GROUP_NAME}"
            ));
        }
        // Raw Anthropic unicast. Claude Code has dialed this range by IP,
        // which no DOMAIN-SUFFIX can see.
        for cidr in CLAUDE_HOME_IPV4_CIDRS {
            rules.push(format!(
                "AND,((NETWORK,TCP),(IP-CIDR,{cidr},no-resolve)),{CLAUDE_HOME_GROUP_NAME}"
            ));
        }
        for process in HOME_PROCESS_NAMES {
            rules.push(format!(
                "AND,((NETWORK,TCP),(PROCESS-NAME,{process})),{CLAUDE_HOME_GROUP_NAME}"
            ));
        }
        for regex in home_process_path_regexes() {
            rules.push(format!(
                "AND,((NETWORK,TCP),(PROCESS-PATH-REGEX,{regex})),{CLAUDE_HOME_GROUP_NAME}"
            ));
        }
        // An HY2 exit can carry UDP, so reject the same assistant matchers
        // before MATCH to keep retries on the residential TCP hop.
        for domain in CLAUDE_HOME_DOMAINS {
            rules.push(format!(
                "AND,((NETWORK,UDP),(DOMAIN-SUFFIX,{domain})),REJECT"
            ));
        }
        for cidr in CLAUDE_HOME_IPV4_CIDRS {
            rules.push(format!(
                "AND,((NETWORK,UDP),(IP-CIDR,{cidr},no-resolve)),REJECT"
            ));
        }
        for process in HOME_PROCESS_NAMES {
            rules.push(format!(
                "AND,((NETWORK,UDP),(PROCESS-NAME,{process})),REJECT"
            ));
        }
        for regex in home_process_path_regexes() {
            rules.push(format!(
                "AND,((NETWORK,UDP),(PROCESS-PATH-REGEX,{regex})),REJECT"
            ));
        }
    } else if let Some(plan) = direct
        && (!plan.tcp_wechat_rules.is_empty()
            || !plan.tcp_web_rules.is_empty()
            || !plan.web_suffix_rules.is_empty()
            || !plan.udp_wechat_rules.is_empty())
        {
            // The address-free signed-app rules below match every destination
            // on the reviewed ports, including an assistant site opened in
            // WeChat, DingTalk, or Feishu. Pin the same assistant hosts the
            // residential hop uses before those rules exist. Hostname flows
            // and the Anthropic range then stay on Tono-Exit; raw CDN IPs
            // that are not in that set still take the signed-app shortcut.
            if !plan.tcp_wechat_rules.is_empty() && !plan.wechat_process_path_regexes.is_empty() {
                for domain in CLAUDE_HOME_DOMAINS {
                    rules.push(format!(
                        "AND,((NETWORK,TCP),(DOMAIN-SUFFIX,{domain})),{EXIT_GROUP_NAME}"
                    ));
                }
                for cidr in CLAUDE_HOME_IPV4_CIDRS {
                    rules.push(format!(
                        "AND,((NETWORK,TCP),(IP-CIDR,{cidr},no-resolve)),{EXIT_GROUP_NAME}"
                    ));
                }
            }
            for process in HOME_PROCESS_NAMES {
                rules.push(format!(
                    "AND,((NETWORK,TCP),(PROCESS-NAME,{process})),Tono-Exit"
                ));
            }
            for regex in home_process_path_regexes() {
                rules.push(format!(
                    "AND,((NETWORK,TCP),(PROCESS-PATH-REGEX,{regex})),Tono-Exit"
                ));
            }
        }
    if let Some(plan) = direct {
        // WeChat TCP is pinned per resolved endpoint, exactly like the web rules below.
        //
        // WeChat TCP is pinned per resolved endpoint, while the signed path
        // rules below cover the raw-IP file/CDN dials that cannot carry a
        // hostname. The latter are bounded to `reviewed_direct_ports`, and
        // the Service installs the matching staged-core WFP permit only for
        // that reviewed path. An unreviewed filename never inherits it.
        for (host, address, port) in &plan.tcp_wechat_rules {
            rules.push(format!(
                "AND,((NETWORK,TCP),(DST-PORT,{port}),(DOMAIN,{host}),(IP-CIDR,{address}/32,no-resolve)),{DIRECT_GROUP_NAME}"
            ));
        }
        // Process-scoped WeChat TCP, restored now that the kill switch has a permit that can
        // cover it. The clients dial their file and CDN endpoints through their own HTTPDNS,
        // by raw IP, so a domain pin can never describe where they go — measured on macOS,
        // 21.2 MB of WeChat upload left through the port permit against 95 KB through all 58
        // exact pins. Withdrawing these rules (the previous commit) kept that traffic working
        // by putting it back on the tunnel; this restores the acceleration they exist for.
        //
        // Constrained to `reviewed_direct_ports`, and that is load-bearing rather than
        // tidiness: an unconstrained process rule routes *every* port WeChat opens to the
        // physical interface, where only these four have a permit and the rest hit the
        // block-all floor — the silent hang this whole change is undoing. WeChat on any other
        // port falls through to `MATCH,Tono-Exit` and rides the tunnel: slower than intended,
        // and working.
        //
        // Path regexes only, never `PROCESS-NAME`. Mihomo matches a process name on the
        // executable's basename, so `C:\Users\me\Downloads\WeChat.exe` matches as readily as
        // the real one. While the permit was an exact `IP:port` tuple that bought an attacker
        // nothing — the pins were the boundary. Paired with an address-free port permit it
        // becomes a way for any binary a user can be talked into naming `WeChat.exe` to reach
        // arbitrary public addresses outside the tunnel. The regexes come from
        // `signed_apps.rs`, which requires WinVerifyTrust to succeed and the signer to be a
        // reviewed Tencent publisher, so they carry an identity a filename does not.
        //
        // The pinned-domain rules above still use no process condition at all, unchanged: they
        // are bounded by an exact address instead.
        if !plan.tcp_wechat_rules.is_empty() {
            for port in &plan.reviewed_direct_ports {
                for regex in &plan.wechat_process_path_regexes {
                    rules.push(format!(
                        "AND,((NETWORK,TCP),(DST-PORT,{port}),(PROCESS-PATH-REGEX,{regex})),{DIRECT_GROUP_NAME}"
                    ));
                }
            }
        }
        for (address, port) in &plan.udp_wechat_rules {
            for process in REVIEWED_DIRECT_PROCESS_NAMES {
                rules.push(format!(
                    "AND,((NETWORK,UDP),(DST-PORT,{port}),(IP-CIDR,{address}/32,no-resolve),(PROCESS-NAME,{process})),{DIRECT_GROUP_NAME}"
                ));
            }
            for regex in &plan.wechat_process_path_regexes {
                rules.push(format!(
                    "AND,((NETWORK,UDP),(DST-PORT,{port}),(IP-CIDR,{address}/32,no-resolve),(PROCESS-PATH-REGEX,{regex})),{DIRECT_GROUP_NAME}"
                ));
            }
        }
        for (host, address, port) in &plan.tcp_web_rules {
            rules.push(format!(
                "AND,((NETWORK,TCP),(DST-PORT,{port}),(DOMAIN,{host}),(IP-CIDR,{address}/32,no-resolve)),{WEB_DIRECT_GROUP_NAME}"
            ));
        }
        // Address-free path: Bilibili family plus product China suffixes.
        // The signed native-app path permit above is the WFP boundary.
        if !plan.tcp_wechat_rules.is_empty() && !plan.wechat_process_path_regexes.is_empty() {
            for (suffix, port) in &plan.web_suffix_rules {
                if !is_address_free_web_suffix(suffix) {
                    continue;
                }
                rules.push(format!(
                    "AND,((NETWORK,TCP),(DST-PORT,{port}),(DOMAIN-SUFFIX,{suffix})),{WEB_DIRECT_GROUP_NAME}"
                ));
            }
        }
    }
    // Every node is VLESS+Vision today, and Vision cannot carry UDP — Mihomo
    // marks the exit group "UDP is not supported" and *falls back to a
    // ruleless DIRECT dial*, leaking the physical egress (QUIC, Discord
    // STUN, …). Reject all non-pinned UDP instead: whitelisted WeChat media
    // already matched its pins above, everything else must fail over to TCP
    // rather than leave the machine. Revisit when nodes speak UoT.
    let is_hy2 = nodes
        .iter()
        .find(|node| node.name == selected)
        .is_some_and(|node| node.is_hysteria2());
    if !is_hy2 {
        rules.push("AND,((NETWORK,UDP)),REJECT".to_string());
    }
    rules.push(RULES[RULES.len() - 1].to_string());
    put(
        &mut root,
        "rules",
        Value::Sequence(rules.iter().map(|rule| string(rule)).collect()),
    );
    Value::Mapping(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::admit_node;

    fn node(name: &str, server: &str) -> ValidatedNode {
        let yaml = format!(
            r#"
name: "{name}"
type: vless
server: {server}
port: 443
uuid: "9e107d9d-372b-4c81-8d2b-3f2d0a1b2c3d"
tls: true
sni: "www.microsoft.com"
flow: xtls-rprx-vision
reality-opts:
  public-key: "0123456789abcdef0123456789abcdef0123456789a"
  short-id: "0123456789abcdef"
"#
        );
        admit_node(&serde_yaml_ng::from_str(&yaml).unwrap()).unwrap()
    }

    fn three_nodes() -> Vec<ValidatedNode> {
        vec![
            node("US Reality 01", "8.8.8.8"),
            node("JP Reality 02", "1.1.1.1"),
            node("SG Reality 03", "9.9.9.9"),
        ]
    }

    fn build() -> OwnedRuntime {
        build_owned_runtime(&three_nodes(), "JP Reality 02", "test-secret", None).unwrap()
    }

    fn parsed(runtime: &OwnedRuntime) -> Value {
        serde_yaml_ng::from_str(runtime.yaml()).expect("generated YAML must parse")
    }

    fn get<'a>(value: &'a Value, path: &[&str]) -> &'a Value {
        let mut current = value;
        for key in path {
            current = &current.as_mapping().unwrap()[string(key)];
        }
        current
    }

    #[test]
    fn generated_yaml_parses_back_to_a_map() {
        assert!(parsed(&build()).as_mapping().is_some());
    }

    #[test]
    fn activity_process_attribution_is_requested_for_every_owned_route_mode() {
        // Destination rules can match before PROCESS rules. `strict` then leaves
        // Claude/CDN/browser rows unattributed; cloud-only `off` never looks up.
        for runtime in [
            build(),
            build_with_home(Some("US Reality 01")),
            build_with_home_socks5(Some(&home_socks5())),
        ] {
            assert_eq!(
                get(&parsed(&runtime), &["find-process-mode"]).as_str(),
                Some("always"),
            );
        }
    }

    #[test]
    fn forces_top_level_control_values() {
        let value = parsed(&build());
        assert_eq!(get(&value, &["mixed-port"]).as_i64(), Some(28990));
        assert_eq!(get(&value, &["bind-address"]).as_str(), Some("127.0.0.1"));
        assert_eq!(get(&value, &["allow-lan"]).as_bool(), Some(false));
        assert_eq!(get(&value, &["ipv6"]).as_bool(), Some(false));
        assert_eq!(get(&value, &["mode"]).as_str(), Some("rule"));
        assert_eq!(get(&value, &["log-level"]).as_str(), Some("warning"));
        assert_eq!(get(&value, &["unified-delay"]).as_bool(), Some(true));
        assert_eq!(get(&value, &["tcp-concurrent"]).as_bool(), Some(true));
        assert_eq!(get(&value, &["find-process-mode"]).as_str(), Some("always"));
        assert_eq!(get(&value, &["dns", "ipv6"]).as_bool(), Some(false));
        assert_eq!(
            get(&value, &["profile", "store-selected"]).as_bool(),
            Some(false)
        );
        assert_eq!(
            get(&value, &["external-controller"]).as_str(),
            Some("127.0.0.1:9090")
        );
        assert_eq!(get(&value, &["secret"]).as_str(), Some("test-secret"));
        // No leftover listeners.
        for key in ["port", "socks-port", "redir-port"] {
            assert_eq!(get(&value, &[key]).as_i64(), Some(0), "{key}");
        }
    }

    #[test]
    fn per_connection_ports_disable_mixed_listener_and_move_controller() {
        let runtime = build_owned_runtime_with_ports(
            &three_nodes(),
            "JP Reality 02",
            "test-secret",
            None,
            None,
            None,
            RuntimePorts {
                mixed_port: 0,
                controller_port: 41_237,
            },
        )
        .unwrap();
        let value = parsed(&runtime);
        assert_eq!(get(&value, &["mixed-port"]).as_i64(), Some(0));
        assert_eq!(
            get(&value, &["external-controller"]).as_str(),
            Some("127.0.0.1:41237")
        );
    }

    #[test]
    fn rejects_invalid_runtime_listener_plan() {
        for ports in [
            RuntimePorts {
                mixed_port: 0,
                controller_port: 0,
            },
            RuntimePorts {
                mixed_port: 9_090,
                controller_port: 9_090,
            },
        ] {
            assert!(matches!(
                build_owned_runtime_with_ports(
                    &three_nodes(),
                    "JP Reality 02",
                    "test-secret",
                    None,
                    None,
                    None,
                    ports,
                ),
                Err(ConfigError::RuntimePorts(_))
            ));
        }
    }

    #[test]
    fn forces_dns_contract() {
        let value = parsed(&build());
        assert_eq!(get(&value, &["dns", "enable"]).as_bool(), Some(true));
        assert_eq!(
            get(&value, &["dns", "listen"]).as_str(),
            Some("127.0.0.1:53")
        );
        assert_eq!(
            get(&value, &["dns", "enhanced-mode"]).as_str(),
            Some("fake-ip")
        );
        assert_eq!(
            get(&value, &["dns", "fake-ip-range"]).as_str(),
            Some("198.18.0.1/16")
        );
        assert_eq!(
            get(&value, &["dns", "fake-ip-ttl"]).as_i64(),
            Some(FAKE_IP_TTL_SECONDS)
        );
        assert_eq!(get(&value, &["dns", "prefer-h3"]).as_bool(), Some(false));
        assert_eq!(
            get(&value, &["dns", "cache-algorithm"]).as_str(),
            Some("lru")
        );
        assert_eq!(get(&value, &["dns", "respect-rules"]).as_bool(), Some(true));
        assert_eq!(get(&value, &["dns", "use-hosts"]).as_bool(), Some(true));
        let primary = vec![string(DOH_PRIMARY_NAMESERVER)];
        let backup = vec![string(DOH_BACKUP_NAMESERVER)];
        assert_eq!(
            get(&value, &["dns", "nameserver"]).as_sequence().unwrap(),
            &primary
        );
        assert_eq!(
            get(&value, &["dns", "fallback"]).as_sequence().unwrap(),
            &backup
        );
        assert_eq!(
            get(&value, &["dns", "fallback-lazy-query"]).as_bool(),
            Some(true)
        );
        assert_eq!(
            get(&value, &["dns", "proxy-server-nameserver"])
                .as_sequence()
                .unwrap(),
            &primary
        );
    }

    #[test]
    fn forces_tun_contract_and_route_exclusion() {
        let value = parsed(&build());
        assert_eq!(get(&value, &["tun", "enable"]).as_bool(), Some(true));
        // TUN UDP must reach the rule engine — a ruleless DIRECT dial leaks
        // the physical egress (QUIC/STUN) past the tunnel.
        assert_eq!(get(&value, &["udp"]).as_bool(), Some(true));
        assert_eq!(get(&value, &["tun", "stack"]).as_str(), Some("gvisor"));
        assert_eq!(get(&value, &["tun", "device"]).as_str(), Some("Tono"));
        assert_eq!(get(&value, &["tun", "auto-route"]).as_bool(), Some(true));
        assert_eq!(
            get(&value, &["tun", "auto-detect-interface"]).as_bool(),
            Some(true)
        );
        assert_eq!(get(&value, &["tun", "strict-route"]).as_bool(), Some(true));
        assert_eq!(
            get(&value, &["tun", "dns-hijack"]).as_sequence().unwrap(),
            &vec![string("any:53"), string("tcp://any:53")]
        );
        // Selected node is JP Reality 02 at 1.1.1.1.
        assert_eq!(
            get(&value, &["tun", "route-exclude-address"])
                .as_sequence()
                .unwrap(),
            &vec![string("1.1.1.1/32")]
        );
    }

    #[test]
    fn emits_exactly_one_select_group_with_selected_first() {
        let value = parsed(&build());
        let groups = get(&value, &["proxy-groups"]).as_sequence().unwrap();
        assert_eq!(groups.len(), 1, "no DIRECT/fallback group may exist");
        assert_eq!(groups[0][string("name")].as_str(), Some("Tono-Exit"));
        assert_eq!(groups[0][string("type")].as_str(), Some("select"));
        let choices: Vec<&str> = groups[0][string("proxies")]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|entry| entry.as_str().unwrap())
            .collect();
        assert_eq!(choices, ["JP Reality 02", "US Reality 01", "SG Reality 03"]);
    }

    #[test]
    fn emits_exactly_the_contract_rules() {
        let value = parsed(&build());
        let rules: Vec<&str> = get(&value, &["rules"])
            .as_sequence()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        assert_eq!(rules, expected_cloud_only_rules(true));
        let raw = build().yaml().to_string();
        assert!(!raw.contains("GEOIP"), "no GEOIP rules may leak in");
    }

    #[test]
    fn serializes_vless_with_servername_and_reality_opts() {
        let value = parsed(&build());
        let proxies = get(&value, &["proxies"]).as_sequence().unwrap();
        assert_eq!(proxies.len(), 3);
        let first = &proxies[0];
        assert_eq!(first[string("type")].as_str(), Some("vless"));
        assert_eq!(
            first[string("servername")].as_str(),
            Some("www.microsoft.com")
        );
        assert!(
            first.get(string("sni")).is_none(),
            "sni alias must not be emitted"
        );
        assert_eq!(first[string("tls")].as_bool(), Some(true));
        assert_eq!(first[string("network")].as_str(), Some("tcp"));
        assert_eq!(
            first[string("client-fingerprint")].as_str(),
            Some("chrome"),
            "an omitted catalog fingerprint still dials with uTLS chrome"
        );
        assert!(
            !build().yaml().contains("skip-cert-verify"),
            "dial defaults must not disable certificate checks"
        );
        let mut nodes_with_hy2 = three_nodes();
        nodes_with_hy2.push(
            crate::node::admit_node(
                &serde_yaml_ng::from_str(
                    r#"
name: "Tokyo · Sakura · hy2"
type: hysteria2
server: 8.8.8.8
port: 443
password: "9e107d9d-372b-4c81-8d2b-3f2d0a1b2c3d"
sni: www.microsoft.com
fingerprint: "E3:AA:4A:74:5A:A9:05:39:AB:1A:49:3D:94:0E:EB:A7:B4:30:5B:75:16:AB:84:16:7E:46:C9:8A:D9:FE:D3:DB"
down-mbps: 100
"#,
                )
                .unwrap(),
            )
            .unwrap(),
        );
        let mihomo_hy2 = build_owned_runtime(&nodes_with_hy2, "US Reality 01", "s", None).unwrap();
        assert!(
            !mihomo_hy2.yaml().contains("down-mbps"),
            "Mihomo fallback must strip down-mbps"
        );
        assert_eq!(first[string("flow")].as_str(), Some("xtls-rprx-vision"));
        assert_eq!(first[string("server")].as_str(), Some("8.8.8.8"));
        assert_eq!(
            first[string("reality-opts")][string("public-key")].as_str(),
            Some("0123456789abcdef0123456789abcdef0123456789a")
        );
        assert_eq!(
            first[string("reality-opts")][string("short-id")].as_str(),
            Some("0123456789abcdef")
        );
    }

    #[test]
    fn rejects_duplicate_and_reserved_names() {
        let mut nodes = three_nodes();
        nodes.push(node("US Reality 01", "1.0.0.1"));
        assert!(matches!(
            build_owned_runtime(&nodes, "US Reality 01", "s", None).unwrap_err(),
            ConfigError::Node(NodeRejection::DuplicateOrReservedName(_))
        ));
        let reserved = vec![node("Tono-Exit", "1.1.1.1")];
        assert_eq!(
            build_owned_runtime(&reserved, "Tono-Exit", "s", None).unwrap_err(),
            ConfigError::Node(NodeRejection::DuplicateOrReservedName(
                "Tono-Exit".to_string()
            ))
        );
        // A forged node named after the Claude home group must be refused
        // before it can capture the split-routing rules.
        let reserved = vec![node("Tono-Claude-Home", "1.1.1.1")];
        assert_eq!(
            build_owned_runtime(&reserved, "Tono-Claude-Home", "s", None).unwrap_err(),
            ConfigError::Node(NodeRejection::DuplicateOrReservedName(
                "Tono-Claude-Home".to_string()
            ))
        );
    }

    #[test]
    fn rejects_missing_selection() {
        assert_eq!(
            build_owned_runtime(&three_nodes(), "No Such Node", "s", None).unwrap_err(),
            ConfigError::MissingSelection("No Such Node".to_string())
        );
        assert!(matches!(
            build_owned_runtime(&[], "anything", "s", None).unwrap_err(),
            ConfigError::MissingSelection(_)
        ));
    }

    #[test]
    fn secret_lives_only_in_the_memory_copy() {
        let runtime =
            build_owned_runtime(&three_nodes(), "US Reality 01", "super-secret-value", None)
                .unwrap();
        assert!(runtime.yaml().contains("super-secret-value"));
        let redacted = runtime.redacted_yaml();
        assert!(!redacted.contains("super-secret-value"));
        // The redacted copy is still valid YAML with a blanked secret.
        let value: Value = serde_yaml_ng::from_str(&redacted).unwrap();
        assert_eq!(get(&value, &["secret"]).as_str(), Some(""));
        // Everything else survives redaction.
        assert_eq!(get(&value, &["mixed-port"]).as_i64(), Some(28990));
    }

    #[test]
    fn redact_secret_handles_garbage_input() {
        assert_eq!(redact_secret("not: [valid"), "not: [valid");
        // A bare scalar parses fine and round-trips unchanged in content.
        assert_eq!(redact_secret("plain scalar").trim(), "plain scalar");
    }

    #[test]
    fn controller_secret_is_32_random_bytes_base64() {
        let first = generate_controller_secret();
        let second = generate_controller_secret();
        assert_ne!(first, second, "secret must be per-start random");
        let decoded = STANDARD.decode(&first).unwrap();
        assert_eq!(decoded.len(), 32);
        assert_eq!(first.len(), 44);
    }

    #[test]
    fn redact_secret_preserves_everything_but_the_secret() {
        let runtime = build();
        let redacted: Value = serde_yaml_ng::from_str(&runtime.redacted_yaml()).unwrap();
        assert_eq!(get(&redacted, &["secret"]).as_str(), Some(""));
        assert_eq!(
            get(&redacted, &["external-controller"]).as_str(),
            Some("127.0.0.1:9090")
        );
        let rules: Vec<&str> = get(&redacted, &["rules"])
            .as_sequence()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        assert_eq!(rules, expected_cloud_only_rules(true));
        assert_eq!(get(&redacted, &["proxies"]).as_sequence().unwrap().len(), 3);
        let groups = get(&redacted, &["proxy-groups"]).as_sequence().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0][string("name")].as_str(), Some("Tono-Exit"));
        let choices: Vec<&str> = groups[0][string("proxies")]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|entry| entry.as_str().unwrap())
            .collect();
        assert_eq!(choices, ["JP Reality 02", "US Reality 01", "SG Reality 03"]);
    }

    // ---- WeChat-DIRECT overlay ----

    fn direct_plan() -> DirectPlan {
        DirectPlan {
            physical_interface: "Ethernet 2".to_string(),
            hosts: vec![
                ("wxs.qq.com".to_string(), "9.0.0.11".to_string()),
                ("qpic.cn".to_string(), "9.0.0.12".to_string()),
                ("wxs.qq.com".to_string(), "9.0.0.10".to_string()),
                ("wxs.qq.com".to_string(), "9.0.0.10".to_string()),
            ],
            tcp_wechat_rules: vec![
                (
                    "wxs.qq.com".to_string(),
                    std::net::Ipv4Addr::new(9, 0, 0, 10),
                    443,
                ),
                (
                    "wxs.qq.com".to_string(),
                    std::net::Ipv4Addr::new(9, 0, 0, 10),
                    80,
                ),
                (
                    "qpic.cn".to_string(),
                    std::net::Ipv4Addr::new(9, 0, 0, 12),
                    443,
                ),
            ],
            tcp_web_rules: vec![(
                "www.bilibili.com".to_string(),
                std::net::Ipv4Addr::new(9, 0, 0, 30),
                443,
            )],
            web_suffix_rules: vec![("baidu.com".to_string(), 80), ("baidu.com".to_string(), 443)],
            udp_wechat_rules: vec![(std::net::Ipv4Addr::new(9, 0, 0, 20), 443)],
            tcp_direct_endpoints: Vec::new(),
            tcp_direct_addresses: Vec::new(),
            wechat_process_path_regexes: Vec::new(),
            // Mirrors what the App passes from `tono_service_protocol::REVIEWED_DIRECT_PORTS`.
            reviewed_direct_ports: vec![80, 443, 8000, 8080],
        }
    }

    fn expected_home_process_rules(group: &str) -> Vec<String> {
        let mut rules: Vec<String> = HOME_PROCESS_NAMES
            .iter()
            .map(|process| format!("AND,((NETWORK,TCP),(PROCESS-NAME,{process})),{group}"))
            .collect();
        for regex in home_process_path_regexes() {
            rules.push(format!(
                "AND,((NETWORK,TCP),(PROCESS-PATH-REGEX,{regex})),{group}"
            ));
        }
        rules
    }

    fn expected_cloud_video_rules() -> Vec<String> {
        CLOUD_VIDEO_DOMAINS.iter().flat_map(|domain| [
            format!("AND,((NETWORK,TCP),(DOMAIN-SUFFIX,{domain})),Tono-Exit"),
            format!("AND,((NETWORK,UDP),(DOMAIN-SUFFIX,{domain})),REJECT"),
        ]).collect()
    }

    fn expected_cloud_only_rules(reject_udp: bool) -> Vec<String> {
        let mut rules = vec![RULES[0].to_string(), RULES[1].to_string()];
        rules.extend(expected_cloud_video_rules());
        if reject_udp {
            rules.push("AND,((NETWORK,UDP)),REJECT".to_string());
        }
        rules.push(RULES[2].to_string());
        rules
    }

    /// Mirrors the emission order in `runtime_value`: the resolved TCP pins in plan order,
    /// then the UDP media rules. TCP is pinned rather than process-scoped because only a
    /// pinned endpoint has a matching WFP permit.
    fn expected_wechat_direct_rules() -> Vec<String> {
        let plan = direct_plan();
        let mut rules: Vec<String> = plan
            .tcp_wechat_rules
            .iter()
            .map(|(host, address, port)| {
                format!(
                    "AND,((NETWORK,TCP),(DST-PORT,{port}),(DOMAIN,{host}),(IP-CIDR,{address}/32,no-resolve)),Tono-China-Direct"
                )
            })
            .collect();
        // Process scope is path-regex only — a signature-verified install tree, never a
        // filename. The fixture has no regexes, so this contributes nothing here; the shape is
        // asserted in `signed_wechat_path_regexes_govern_udp_media_and_not_tcp`.
        for port in &plan.reviewed_direct_ports {
            for regex in &plan.wechat_process_path_regexes {
                rules.push(format!(
                    "AND,((NETWORK,TCP),(DST-PORT,{port}),(PROCESS-PATH-REGEX,{regex})),Tono-China-Direct"
                ));
            }
        }
        for process in REVIEWED_DIRECT_PROCESS_NAMES {
            rules.push(format!(
                "AND,((NETWORK,UDP),(DST-PORT,443),(IP-CIDR,9.0.0.20/32,no-resolve),(PROCESS-NAME,{process})),Tono-China-Direct"
            ));
        }
        rules
    }

    fn expected_home_only_rules() -> Vec<String> {
        let mut rules = vec![
            "IP-CIDR,127.0.0.0/8,DIRECT,no-resolve".to_string(),
            "IP-CIDR6,::1/128,DIRECT,no-resolve".to_string(),
        ];
        rules.extend(expected_cloud_video_rules());
        let home_start = rules.len();
        for domain in CLAUDE_HOME_DOMAINS {
            rules.push(format!(
                "AND,((NETWORK,TCP),(DOMAIN-SUFFIX,{domain})),{CLAUDE_HOME_GROUP_NAME}"
            ));
        }
        for cidr in CLAUDE_HOME_IPV4_CIDRS {
            rules.push(format!(
                "AND,((NETWORK,TCP),(IP-CIDR,{cidr},no-resolve)),{CLAUDE_HOME_GROUP_NAME}"
            ));
        }
        rules.extend(expected_home_process_rules(CLAUDE_HOME_GROUP_NAME));
        let udp_rules: Vec<String> = rules[home_start..]
            .iter()
            .map(|rule| {
                rule.replace("(NETWORK,TCP)", "(NETWORK,UDP)")
                    .replace(CLAUDE_HOME_GROUP_NAME, "REJECT")
            })
            .collect();
        rules.extend(udp_rules);
        rules.push("AND,((NETWORK,UDP)),REJECT".to_string());
        rules.push("MATCH,Tono-Exit".to_string());
        rules
    }

    fn expected_home_with_direct_rules() -> Vec<String> {
        let mut rules = vec![
            "IP-CIDR,127.0.0.0/8,DIRECT,no-resolve".to_string(),
            "IP-CIDR6,::1/128,DIRECT,no-resolve".to_string(),
        ];
        rules.extend(expected_cloud_video_rules());
        let home_start = rules.len();
        for domain in CLAUDE_HOME_DOMAINS {
            rules.push(format!(
                "AND,((NETWORK,TCP),(DOMAIN-SUFFIX,{domain})),{CLAUDE_HOME_GROUP_NAME}"
            ));
        }
        for cidr in CLAUDE_HOME_IPV4_CIDRS {
            rules.push(format!(
                "AND,((NETWORK,TCP),(IP-CIDR,{cidr},no-resolve)),{CLAUDE_HOME_GROUP_NAME}"
            ));
        }
        rules.extend(expected_home_process_rules(CLAUDE_HOME_GROUP_NAME));
        let udp_rules: Vec<String> = rules[home_start..]
            .iter()
            .map(|rule| {
                rule.replace("(NETWORK,TCP)", "(NETWORK,UDP)")
                    .replace(CLAUDE_HOME_GROUP_NAME, "REJECT")
            })
            .collect();
        rules.extend(udp_rules);
        rules.extend(expected_wechat_direct_rules());
        rules.push("AND,((NETWORK,TCP),(DST-PORT,443),(DOMAIN,www.bilibili.com),(IP-CIDR,9.0.0.30/32,no-resolve)),Tono-China-Web-Direct".to_string());
        // This fixture has no signed native-app path regex, so its suffix rows are
        // intentionally withheld; without the matching WFP port permit the dial
        // would be dropped by the block-all floor.
        rules.push("AND,((NETWORK,UDP)),REJECT".to_string());
        rules.push("MATCH,Tono-Exit".to_string());
        rules
    }

    #[test]
    fn no_direct_build_contains_only_cloud_routes() {
        let without =
            build_owned_runtime(&three_nodes(), "JP Reality 02", "test-secret", None).unwrap();
        let value = parsed(&without);
        // No direct artifacts at all.
        assert!(value.as_mapping().unwrap().get(string("hosts")).is_none());
        assert!(value.as_mapping().unwrap().get(string("sniffer")).is_none());
        let groups = get(&value, &["proxy-groups"]).as_sequence().unwrap();
        assert_eq!(groups.len(), 1);
        let rules: Vec<&str> = get(&value, &["rules"])
            .as_sequence()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        assert_eq!(rules, expected_cloud_only_rules(true));
        let proxies = get(&value, &["proxies"]).as_sequence().unwrap();
        assert_eq!(proxies.len(), 3);
        assert!(
            proxies
                .iter()
                .all(|proxy| proxy[string("type")].as_str() != Some("direct"))
        );
    }

    #[test]
    fn direct_build_renders_hosts_outbounds_and_rules_in_order() {
        let runtime = build_owned_runtime(
            &three_nodes(),
            "JP Reality 02",
            "test-secret",
            Some(&direct_plan()),
        )
        .unwrap();
        let value = parsed(&runtime);

        // hosts: grouped per domain, pinned addresses only.
        let hosts = get(&value, &["hosts"]);
        let wxs = hosts
            .as_mapping()
            .unwrap()
            .get(string("wxs.qq.com"))
            .unwrap()
            .as_sequence()
            .unwrap();
        assert_eq!(wxs.len(), 2);
        assert_eq!(wxs, &vec![string("9.0.0.10"), string("9.0.0.11")]);
        let qpic = hosts
            .as_mapping()
            .unwrap()
            .get(string("qpic.cn"))
            .unwrap()
            .as_sequence()
            .unwrap();
        assert_eq!(qpic.len(), 1);

        let sniffer = get(&value, &["sniffer"]);
        assert_eq!(sniffer[string("enable")].as_bool(), Some(true));
        assert_eq!(sniffer[string("parse-pure-ip")].as_bool(), Some(true));
        assert_eq!(
            sniffer[string("override-destination")].as_bool(),
            Some(false)
        );
        assert_eq!(
            sniffer[string("sniff")][string("TLS")][string("ports")]
                .as_sequence()
                .unwrap(),
            &vec![Value::Number(443.into())]
        );
        assert_eq!(
            sniffer[string("force-domain")].as_sequence().unwrap(),
            &vec![string("qpic.cn"), string("wxs.qq.com")]
        );

        // Current Mihomo accepts interface binding on concrete proxies, not
        // on proxy groups. Both DIRECT rule targets are concrete outbounds.
        let proxies = get(&value, &["proxies"]).as_sequence().unwrap();
        assert_eq!(proxies.len(), 5);
        let direct = &proxies[3];
        assert_eq!(direct[string("name")].as_str(), Some("Tono-China-Direct"));
        assert_eq!(direct[string("type")].as_str(), Some("direct"));
        assert_eq!(direct[string("udp")].as_bool(), Some(true));
        assert_eq!(direct[string("ip-version")].as_str(), Some("ipv4"));
        assert_eq!(
            direct[string("interface-name")].as_str(),
            Some("Ethernet 2")
        );
        let web_direct = &proxies[4];
        assert_eq!(
            web_direct[string("name")].as_str(),
            Some("Tono-China-Web-Direct")
        );
        assert_eq!(web_direct[string("type")].as_str(), Some("direct"));
        assert_eq!(web_direct[string("ip-version")].as_str(), Some("ipv4"));
        assert_eq!(
            web_direct[string("interface-name")].as_str(),
            Some("Ethernet 2")
        );

        // Tono-Exit remains the only group and still carries the selected
        // Reality node first; no deprecated group interface-name is emitted.
        let groups = get(&value, &["proxy-groups"]).as_sequence().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0][string("name")].as_str(), Some("Tono-Exit"));
        assert!(groups[0].get(string("interface-name")).is_none());

        // Rules: loopback, then TCP pins, then UDP WeChat pins, then MATCH.
        let rules: Vec<&str> = get(&value, &["rules"])
            .as_sequence()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        let mut expected = vec![
            "IP-CIDR,127.0.0.0/8,DIRECT,no-resolve".to_string(),
            "IP-CIDR6,::1/128,DIRECT,no-resolve".to_string(),
        ];
        expected.extend(expected_cloud_video_rules());
        expected.extend(expected_home_process_rules("Tono-Exit"));
        // The shared helper, not a second hand-written copy: this test and
        // `expected_direct_rules` drifted apart exactly once already.
        expected.extend(expected_wechat_direct_rules());
        expected.push("AND,((NETWORK,TCP),(DST-PORT,443),(DOMAIN,www.bilibili.com),(IP-CIDR,9.0.0.30/32,no-resolve)),Tono-China-Web-Direct".to_string());
        expected.push("AND,((NETWORK,UDP)),REJECT".to_string());
        expected.push("MATCH,Tono-Exit".to_string());
        assert_eq!(
            rules,
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );
        let home_rules = expected_home_process_rules("Tono-Exit");
        let home_start = 2 + 2 * CLOUD_VIDEO_DOMAINS.len();
        assert_eq!(
            &rules[home_start..home_start + home_rules.len()],
            home_rules
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        );
        // MATCH remains the only fallback.
        assert_eq!(rules.last(), Some(&"MATCH,Tono-Exit"));

        let mut reordered = direct_plan();
        reordered.hosts.reverse();
        let reordered_runtime = build_owned_runtime(
            &three_nodes(),
            "JP Reality 02",
            "test-secret",
            Some(&reordered),
        )
        .unwrap();
        assert_eq!(runtime.yaml(), reordered_runtime.yaml());
    }

    #[test]
    fn bilibili_suffix_direct_is_bounded_by_the_signed_native_path_permit() {
        let mut plan = direct_plan();
        plan.web_suffix_rules = vec![
            ("bilibili.com".to_string(), 80),
            ("bilibili.com".to_string(), 443),
        ];
        plan.wechat_process_path_regexes = vec![
            wechat_prefix_path_regex(r"C:\Program Files\Tencent\WeChat")
                .expect("reviewed prefix"),
        ];
        let runtime = build_owned_runtime(
            &three_nodes(),
            "JP Reality 02",
            "test-secret",
            Some(&plan),
        )
        .expect("runtime");
        let yaml = runtime.yaml();
        assert!(yaml.contains(
            "AND,((NETWORK,TCP),(DST-PORT,80),(DOMAIN-SUFFIX,bilibili.com)),Tono-China-Web-Direct"
        ));
        assert!(yaml.contains(
            "AND,((NETWORK,TCP),(DST-PORT,443),(DOMAIN-SUFFIX,bilibili.com)),Tono-China-Web-Direct"
        ));
        assert!(!yaml.contains("DOMAIN-SUFFIX,zoom.us"));
        for suffix in ALWAYS_ADDRESS_FREE_WEB_SUFFIXES {
            plan.web_suffix_rules.push((suffix.to_string(), 443));
        }
        let extra_runtime = build_owned_runtime(
            &three_nodes(),
            "JP Reality 02",
            "test-secret",
            Some(&plan),
        )
        .expect("runtime");
        for suffix in ALWAYS_ADDRESS_FREE_WEB_SUFFIXES {
            assert!(
                extra_runtime.yaml().contains(&format!(
                    "AND,((NETWORK,TCP),(DST-PORT,443),(DOMAIN-SUFFIX,{suffix})),Tono-China-Web-Direct"
                )),
                "{suffix} must emit as address-free web-direct"
            );
        }

        let suffix_index = yaml
            .find("DOMAIN-SUFFIX,bilibili.com")
            .expect("Bilibili suffix rule");
        let reject_index = yaml
            .find("AND,((NETWORK,UDP)),REJECT")
            .expect("UDP floor");
        assert!(suffix_index < reject_index);

        let home_runtime = build_owned_runtime_with_ports(
            &three_nodes(),
            "JP Reality 02",
            "test-secret",
            Some(&plan),
            Some("US Reality 01"),
            None,
            RuntimePorts::default(),
        )
        .expect("home runtime");
        let home_yaml = home_runtime.yaml();
        let assistant_index = home_yaml
            .find("DOMAIN-SUFFIX,chatgpt.com")
            .expect("ChatGPT home rule");
        let home_bilibili_index = home_yaml
            .find("DOMAIN-SUFFIX,bilibili.com")
            .expect("Bilibili web rule");
        assert!(assistant_index < home_bilibili_index);
        let home_value = parsed(&home_runtime);
        let groups = get(&home_value, &["proxy-groups"]).as_sequence().unwrap();
        let home_group = groups
            .iter()
            .find(|group| group[string("name")].as_str() == Some(CLAUDE_HOME_GROUP_NAME))
            .expect("home group");
        assert_eq!(home_group[string("type")].as_str(), Some("select"));
        let home_choices: Vec<&str> = home_group[string("proxies")]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|entry| entry.as_str().unwrap())
            .collect();
        assert_eq!(home_choices, ["US Reality 01"]);

        // Without the signed native path discovery there is no address-free
        // WFP permit, so the same suffix remains tunnelled.
        plan.wechat_process_path_regexes.clear();
        let runtime_without_permit = build_owned_runtime(
            &three_nodes(),
            "JP Reality 02",
            "test-secret",
            Some(&plan),
        )
        .expect("runtime");
        assert!(!runtime_without_permit
            .yaml()
            .contains("DOMAIN-SUFFIX,bilibili.com"));
    }

    #[test]
    fn address_free_suffix_direct_never_matches_a_sniffed_raw_ip_dial() {
        let mut plan = direct_plan();
        plan.web_suffix_rules = vec![("zhihu.com".to_string(), 443)];
        plan.wechat_process_path_regexes = vec![
            wechat_prefix_path_regex(r"C:\Program Files\Tencent\WeChat")
                .expect("reviewed prefix"),
        ];
        let runtime = build_owned_runtime(
            &three_nodes(),
            "JP Reality 02",
            "test-secret",
            Some(&plan),
        )
        .expect("runtime");
        assert!(runtime.yaml().contains(
            "AND,((NETWORK,TCP),(DST-PORT,443),(DOMAIN-SUFFIX,zhihu.com)),Tono-China-Web-Direct"
        ));
        let value = parsed(&runtime);
        // A raw-IP dial has no Host; only pure-IP sniffing could hand the suffix rule a
        // client-chosen SNI while the dial keeps the arbitrary original address.
        assert_eq!(
            get(&value, &["sniffer"])[string("parse-pure-ip")].as_bool(),
            Some(false)
        );
    }

    #[test]
    fn direct_rules_never_target_the_selected_node() {
        let mut plan = direct_plan();
        // JP Reality 02 is 1.1.1.1 in the fixture set; adding it must fail.
        plan.tcp_wechat_rules.push((
            "wxs.qq.com".to_string(),
            std::net::Ipv4Addr::new(1, 1, 1, 1),
            443,
        ));
        assert!(matches!(
            build_owned_runtime(&three_nodes(), "JP Reality 02", "s", Some(&plan)),
            Err(ConfigError::DirectPlan(_))
        ));
        // The same address is fine when it is not the selected node.
        assert!(
            build_owned_runtime(&three_nodes(), "US Reality 01", "s", Some(&plan)).is_ok(),
            "a pin matching an unselected node stays legal"
        );
    }

    #[test]
    fn physical_interface_validation() {
        for good in [
            "Ethernet 2",
            "Wi-Fi",
            "en0",
            "以太网",
            "イーサネット",
            "vEthernet (Default Switch)",
            "Ethernet.Intel®",
            "LAN_1",
            "a",
        ] {
            DirectPlan::validate_physical_interface(good)
                .unwrap_or_else(|err| panic!("{good}: {err}"));
        }
        for bad in [
            "",
            &"x".repeat(257),
            "Tono",
            "tono",
            "lo0",
            "Loopback",
            " Ethernet",
            "Ethernet ",
            "Ethernet\nInjected",
            "Ethernet\0Hidden",
        ] {
            assert!(
                DirectPlan::validate_physical_interface(bad).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn direct_plan_with_empty_collections_keeps_outbounds_groups_and_rules_stable() {
        let plan = DirectPlan {
            physical_interface: "Ethernet".to_string(),
            hosts: Vec::new(),
            tcp_wechat_rules: Vec::new(),
            tcp_web_rules: Vec::new(),
            web_suffix_rules: Vec::new(),
            udp_wechat_rules: Vec::new(),
            tcp_direct_endpoints: Vec::new(),
            tcp_direct_addresses: Vec::new(),
            wechat_process_path_regexes: Vec::new(),
            reviewed_direct_ports: Vec::new(),
        };
        let runtime =
            build_owned_runtime(&three_nodes(), "JP Reality 02", "s", Some(&plan)).unwrap();
        let value = parsed(&runtime);
        assert!(value.as_mapping().unwrap().get(string("hosts")).is_none());
        assert!(value.as_mapping().unwrap().get(string("sniffer")).is_none());
        let groups = get(&value, &["proxy-groups"]).as_sequence().unwrap();
        assert_eq!(groups.len(), 1, "an empty plan declares no DIRECT group");
        let proxies = get(&value, &["proxies"]).as_sequence().unwrap();
        assert_eq!(
            proxies.len(),
            3,
            "an empty plan declares no DIRECT outbound"
        );
        let rules: Vec<&str> = get(&value, &["rules"])
            .as_sequence()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        assert_eq!(rules, expected_cloud_only_rules(true));
    }

    /// The Windows Service admits exactly these strings (`direct_admission` tests carry the same
    /// literals): short installs and the drive-root regex the encoder also writes for `D:\`.
    #[test]
    fn windows_path_regex_for_short_installs_is_pinned() {
        assert_eq!(
            wechat_prefix_path_regex(r"D:\A\").as_deref(),
            Some(r"^[Dd]:[\\/][Aa][\\/]")
        );
        assert_eq!(
            wechat_prefix_path_regex(r"D:\飞书").as_deref(),
            Some(r"^[Dd]:[\\/]飞书[\\/]")
        );
        assert_eq!(
            wechat_file_path_regex(r"D:\A").as_deref(),
            Some(r"^[Dd]:[\\/][Aa]$")
        );
        assert_eq!(
            wechat_file_path_regex(r"D:\Lark.exe").as_deref(),
            Some(r"^[Dd]:[\\/][Ll][Aa][Rr][Kk]\.[Ee][Xx][Ee]$")
        );
        // The encoder also writes the whole-drive regex; the Service refuses it.
        assert_eq!(
            wechat_prefix_path_regex(r"D:\").as_deref(),
            Some(r"^[Dd]:[\\/]")
        );
    }

    #[test]
    fn windows_path_regex_is_case_insensitive_and_payload_safe() {
        let prefix = wechat_prefix_path_regex(r"C:\Users\foo\AppData\Local\Tencent\WeChat").unwrap();
        assert!(prefix.starts_with('^'), "{prefix}");
        assert!(is_rule_payload_safe(&prefix), "{prefix}");
        assert!(prefix.contains(r"[\\/]"), "{prefix}");
        assert!(prefix.contains("[Ww][Ee][Cc][Hh][Aa][Tt]"), "{prefix}");
        assert!(!prefix.contains('(') && !prefix.contains(')'), "{prefix}");
        assert_eq!(
            wechat_prefix_path_regex(r"C:/Users/foo/AppData/Local/Tencent/WeChat/").as_deref(),
            Some(prefix.as_str())
        );

        let file = wechat_file_path_regex(r"D:\Apps\WeChat.exe").unwrap();
        assert!(file.starts_with('^') && file.ends_with('$'), "{file}");
        assert!(is_rule_payload_safe(&file), "{file}");
        assert!(file.contains(r"[Ww][Ee][Cc][Hh][Aa][Tt]\.[Ee][Xx][Ee]$"), "{file}");

        assert!(wechat_prefix_path_regex("").is_none());
        assert!(wechat_prefix_path_regex(r"WeChat").is_none());
        assert!(wechat_prefix_path_regex(r"C:\Users\foo\..\Tencent\WeChat").is_none());
        assert!(wechat_file_path_regex(r"C:\Tencent\WeChat\").is_none());
    }

    #[test]
    fn process_path_regex_rules_are_quoted_yaml_scalars() {
        let runtime = build_with_home(Some("US Reality 01"));
        let yaml = runtime.yaml();
        let mut saw_path_regex = false;
        for line in yaml.lines() {
            if !line.contains("PROCESS-PATH-REGEX") {
                continue;
            }
            saw_path_regex = true;
            let trimmed = line.trim_start();
            assert!(
                trimmed.starts_with("- \"")
                    || trimmed.starts_with("- '")
                    || trimmed.contains(": \"")
                    || trimmed.contains(": '"),
                "go-yaml treats an unquoted [ as a flow sequence: {line}"
            );
        }
        assert!(saw_path_regex, "home routing must emit PROCESS-PATH-REGEX rows");
    }

    #[test]
    fn flow_indicators_in_admitted_node_names_preserve_proxy_mappings() {
        let name = "Tokyo [primary]";
        let nodes = [node(name, "9.9.9.9")];
        let runtime = build_owned_runtime(&nodes, name, "test-secret", None).unwrap();
        let value = parsed(&runtime);
        assert_eq!(value["proxies"][0]["name"].as_str(), Some(name));
        let redacted: Value = serde_yaml_ng::from_str(&runtime.redacted_yaml()).unwrap();
        assert_eq!(redacted["proxies"][0]["name"].as_str(), Some(name));
        assert_eq!(redacted["secret"].as_str(), Some(""));
    }

    #[test]
    fn home_domains_cover_owner_destinations_with_cloud_video_exceptions() {
        let socks5 = home_socks5();
        let runtime = build_with_home_socks5(Some(&socks5));
        let yaml = runtime.yaml();
        for required in [
            "stripe.com", "stripecdn.com", "link.com", "hcaptcha.com", "statsig.com",
            "openai.com",
            "chatgpt.com",
            "anthropic.com",
            "claude.ai",
            "claude.com",
            "claude.app",
            "claude.site",
            "clau.de",
            "claudestudio.com",
            "claudemcpclient.com",
            "claudemcpcontent.com",
            "claudeusercontent.com",
            "x.ai",
            "grok.com",
            "perplexity.ai",
            "perplexity.com",
            "gemini.google.com",
            "bard.google.com",
            "generativelanguage.googleapis.com",
            "storage.googleapis.com",
            "registry.npmjs.org",
            "raw.githubusercontent.com",
            "formulae.brew.sh",
            "sentry.io",
            "browser-intake-us3-datadoghq.com",
            "browser-intake-ap1-datadoghq.com",
            "browser-intake-ap2-datadoghq.com",
            "browser-intake-datadoghq.eu",
            "browser-intake-ddog-gov.com",
            "muse.ai",
            "meta.com",
            "facebook.com",
            "instagram.com",
            "gmail.com",
            "accounts.google.com",
            "cdn.usefathom.com", "g.ai", "dify.ai", "poe.com", "groq.com",
            "sora.com", "cursor.sh", "ampcode.com", "jasper.ai", "openart.ai", "clipdrop.co",
            "cursor.com", "js.workos.com", "githubcopilot.com", "kiro.dev", "hark.com",
            "chatgpt.site", "deepmind.com", "ai.google.dev", "gemini.google",
            "openrouter.ai", "api.github.com", "deepmind.google", "api.jetbrains.ai",
            "jules.google.com", "notebooklm.google", "antigravity.google",
            "aida.googleapis.com", "generativeai.google", "makersuite.google.com",
            "antigravity-unleash.goog", "geller-pa.googleapis.com", "gateway.ai.cloudflare.com",
            "aisandbox-pa.googleapis.com", "cloudcode-pa.googleapis.com",
            "robinfrontend-pa.googleapis.com", "alkalicore-pa.clients6.google.com",
            "daily-cloudcode-pa.googleapis.com", "proactivebackend-pa.googleapis.com",
            "alkalimakersuite-pa.clients6.google.com",
            "google.com", "googleapis.com", "github.com", "githubusercontent.com", "githubassets.com",
            "reddit.com", "redd.it", "redditmedia.com", "redditstatic.com", "reddit.map.fastly.net",
            "tiktok.com", "tiktokv.com", "tiktokcdn.com", "tiktokcdn-us.com", "ttlivecdn.com",
        ] {
            assert!(
                CLAUDE_HOME_DOMAINS.contains(&required),
                "{required} must leave through the home hop"
            );
            assert!(
                yaml.contains(&format!(
                    "AND,((NETWORK,TCP),(DOMAIN-SUFFIX,{required})),Tono-Claude-Home"
                )),
                "{required} must route to the residential hop in the public runtime"
            );
            assert!(
                yaml.contains(&format!(
                    "AND,((NETWORK,UDP),(DOMAIN-SUFFIX,{required})),REJECT"
                )),
                "{required} must not escape over cloud UDP"
            );
        }
        for forbidden in [
            "gstatic.com",
            "youtube.com",
            "googlevideo.com",
            "google.dev",
            "cloudflare.com",
            "bytedance.com", "ibyteimg.com", "fastly.net", "akamaized.net", "edgesuite.net",
        ] {
            assert!(
                !CLAUDE_HOME_DOMAINS.contains(&forbidden),
                "{forbidden} would pull unrelated traffic onto the home hop"
            );
            assert!(!yaml.contains(&format!(
                "AND,((NETWORK,TCP),(DOMAIN-SUFFIX,{forbidden})),Tono-Claude-Home"
            )));
        }
        assert!(
            CLAUDE_HOME_IPV4_CIDRS.contains(&"160.79.104.0/21"),
            "Anthropic's first-party unicast must ride the home hop by IP"
        );
        for forbidden in ["1.1.1.1/32", "8.8.8.8/32", "8.8.4.4/32", "0.0.0.0/0"] {
            assert!(
                !CLAUDE_HOME_IPV4_CIDRS.contains(&forbidden),
                "{forbidden} is Tono's own probe or a wildcard, not Claude"
            );
        }
        assert!(
            yaml.contains("AND,((NETWORK,TCP),(IP-CIDR,160.79.104.0/21,no-resolve)),Tono-Claude-Home"),
            "Anthropic IPv4 must ride the home hop by IP"
        );
        assert!(
            !yaml.contains("2607:6bc0"),
            "IPv6 home CIDRs must not ship while the runtime is ipv6: false"
        );

        let value = parsed(&runtime);
        let rules: Vec<&str> = value[string("rules")]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        let home = rules.iter().position(|rule| rule.ends_with(",Tono-Claude-Home")).unwrap();
        for host in ["youtube.com", "googlevideo.com", "youtubei.googleapis.com", "youtube-ui.l.google.com", "pornhub.com", "phncdn.com"] {
            let cloud = format!("AND,((NETWORK,TCP),(DOMAIN-SUFFIX,{host})),Tono-Exit");
            let index = rules.iter().position(|rule| *rule == cloud).expect(host);
            assert!(index < home, "{host} must override Home domain/process rules");
            assert!(rules.contains(&format!("AND,((NETWORK,UDP),(DOMAIN-SUFFIX,{host})),REJECT").as_str()),
                "{host} UDP must be rejected, not sent to a potentially unsupported exit");
            assert!(crate::direct_domains::is_protected_from_direct(host));
        }
        for domain in [
            "storage.googleapis.com",
            "registry.npmjs.org",
            "raw.githubusercontent.com",
            "formulae.brew.sh",
            "sentry.io",
            "browser-intake-us3-datadoghq.com",
            "browser-intake-ap1-datadoghq.com",
            "browser-intake-ap2-datadoghq.com",
            "browser-intake-datadoghq.eu",
            "browser-intake-ddog-gov.com",
        ] {
            let domain_rule = format!(
                "AND,((NETWORK,TCP),(DOMAIN-SUFFIX,{domain})),{CLAUDE_HOME_GROUP_NAME}"
            );
            let domain_index = rules.iter().position(|rule| *rule == domain_rule).unwrap();
            let process_index = rules
                .iter()
                .position(|rule| rule.contains("PROCESS-NAME,Claude.exe"))
                .unwrap();
            assert!(
                domain_index < process_index,
                "{domain} must be decided by hostname before process fallback rules"
            );
        }
    }

    #[test]
    fn claude_home_covers_desktop_helpers_and_versioned_code_launcher() {
        for shared_runtime in ["node", "node.exe"] {
            assert!(
                !HOME_PROCESS_NAMES.contains(&shared_runtime),
                "{shared_runtime} would route every npm/bun workload over the residential hop"
            );
        }
        for process in [
            "Claude.exe",
            "claude.exe",
            "Claude Helper.exe",
            "Cursor.exe",
            "Code.exe",
            "Windsurf.exe",
            "Trae.exe",
            "Grok.exe",
        ] {
            assert!(
                HOME_PROCESS_NAMES.contains(&process),
                "{process} must share the home hop"
            );
        }
        for fragment in [
            "AnthropicClaude",
            r"claude\versions",
            r".local\share\claude",
            "claude-code",
            r"@anthropic-ai\claude-code",
            r"@anthropic-ai+claude-code",
            r"Programs\cursor",
            r"Microsoft VS Code",
        ] {
            assert!(
                HOME_PROCESS_PATH_FRAGMENTS.contains(&fragment),
                "{fragment} must share the home hop"
            );
        }
        let regexes = home_process_path_regexes();
        for sample in [
            r"C:\Users\me\AppData\Local\AnthropicClaude\app-1.0.0\Claude.exe",
            r"C:\Users\me\AppData\Local\AnthropicClaude\app-1.0.0\Claude Helper (Renderer).exe",
            r"C:\Users\me\.local\share\claude\versions\2.1.223",
            r"C:\Users\me\AppData\Roaming\npm\node_modules\@anthropic-ai\claude-code\cli.js",
            r"C:\Users\me\AppData\Local\pnpm\store\v3\@anthropic-ai+claude-code@1.2.3\node_modules\@anthropic-ai\claude-code\cli.js",
            r"C:\Users\me\AppData\Local\Programs\cursor\Cursor.exe",
            r"C:\Users\me\AppData\Local\Programs\Microsoft VS Code\Code.exe",
            r"C:\Users\me\AppData\Local\Programs\Grok\Grok.exe",
        ] {
            let encoded = windows_path_regex(sample, WindowsPathRegexKind::ContainsFragment)
                .expect(sample);
            assert!(
                regexes.iter().any(|regex| encoded.contains(regex.as_str())),
                "{sample} must match a home path fragment"
            );
        }
    }

    #[test]
    fn home_process_path_regexes_are_payload_safe_contains_matches() {
        let regexes = home_process_path_regexes();
        assert_eq!(regexes.len(), HOME_PROCESS_PATH_FRAGMENTS.len());
        for regex in &regexes {
            assert!(is_rule_payload_safe(regex), "{regex}");
            assert!(!regex.starts_with('^'), "{regex}");
            assert!(!regex.ends_with('$'), "{regex}");
        }
        assert!(
            regexes
                .iter()
                .any(|regex| regex.contains("[Aa][Nn][Tt][Hh][Rr][Oo][Pp][Ii][Cc][Cc][Ll][Aa][Uu][Dd][Ee]"))
        );
    }

    /// Signed-install discovery still governs UDP media, and deliberately no longer
    /// governs TCP.
    ///
    /// A TCP process rule routes *every* flow the process opens out the physical
    /// interface, and `wfp_model::session_rules` permits only the exact
    /// `direct_endpoints` tuples — so anything the pins did not cover was dropped by the
    /// block-all floor rather than hairpinned through the exit. UDP is different: those
    /// rules carry their own `IP-CIDR` pin, which is in the permit set.
    /// The cage around mihomo's ruleless UDP dial.
    ///
    /// VLESS+Vision cannot carry UDP. When a flow is routed to an exit that cannot take it,
    /// mihomo does not fail the flow — it *falls back to a DIRECT dial no rule asked for*,
    /// which is how QUIC and STUN once left through the physical interface. The whole
    /// defence is the terminating `AND,((NETWORK,UDP)),REJECT`, and it is the last rule in
    /// the list, which is the most shadowable position there is: any unconditional UDP rule
    /// above it takes the flow first.
    ///
    /// That matters more once the kill switch grows an app-scoped port permit, because then
    /// nothing downstream stops such a flow either — this rule becomes the only control.
    /// Rule shadowing is not hypothetical in this codebase; it has already happened in this
    /// very function.
    ///
    /// So: every rule that admits UDP before the REJECT must narrow the flow to
    /// something reviewed — a process identity or a pinned address. Earlier REJECT
    /// rules deny traffic and cannot open a ruleless dial.
    #[test]
    fn no_unconditional_udp_rule_may_precede_the_reject() {
        let mut plan = direct_plan();
        plan.wechat_process_path_regexes = vec![
            wechat_prefix_path_regex(r"C:\Program Files\Tencent\WeChat").expect("prefix"),
        ];
        for (label, direct) in [("with a direct plan", Some(&plan)), ("without one", None)] {
            let runtime =
                build_owned_runtime(&three_nodes(), "JP Reality 02", "test-secret", direct).unwrap();
            let parsed_runtime = parsed(&runtime);
            let rules: Vec<&str> = get(&parsed_runtime, &["rules"])
                .as_sequence()
                .unwrap()
                .iter()
                .map(|rule| rule.as_str().unwrap())
                .collect();
            let reject = rules
                .iter()
                .position(|rule| *rule == "AND,((NETWORK,UDP)),REJECT")
                .unwrap_or_else(|| panic!("the UDP catch-all is missing {label}"));
            for rule in &rules[..reject] {
                // A rule with no NETWORK condition carries UDP too. Skipping those was the
                // exact hole this test's own comment warns about: the check would have waved
                // through `AND,((DST-PORT,443)),Tono-China-Direct`, which is unconditional for
                // UDP in everything but name. Only a rule that names TCP is out of scope.
                if rule.contains("(NETWORK,TCP)") {
                    continue;
                }
                // Cloud-video UDP denials terminate the flow; only forwarding
                // rules can bypass the final rejection. Their targets remain
                // checked by the exact graph and Home/video regressions.
                if rule.ends_with(",REJECT") {
                    continue;
                }
                // Bare rules (`IP-CIDR,127.0.0.0/8,DIRECT,no-resolve`) carry no parenthesis,
                // so the match cannot require one — they are address-constrained all the same,
                // which is what this asserts.
                assert!(
                    rule.contains("PROCESS-NAME,")
                        || rule.contains("PROCESS-PATH-REGEX,")
                        || rule.contains("IP-CIDR"),
                    "unconditional UDP rule ahead of the catch-all {label}: {rule}"
                );
            }
        }
    }

    #[test]
    fn signed_wechat_path_regexes_govern_udp_media_and_not_tcp() {
        let mut plan = direct_plan();
        let prefix = wechat_prefix_path_regex(r"C:\Program Files\Tencent\WeChat").unwrap();
        plan.wechat_process_path_regexes = vec![prefix.clone()];
        let runtime =
            build_owned_runtime(&three_nodes(), "JP Reality 02", "test-secret", Some(&plan)).unwrap();
        let parsed_runtime = parsed(&runtime);
        let rules: Vec<&str> = get(&parsed_runtime, &["rules"])
            .as_sequence()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        assert!(rules.contains(&format!(
            "AND,((NETWORK,UDP),(DST-PORT,443),(IP-CIDR,9.0.0.20/32,no-resolve),(PROCESS-PATH-REGEX,{prefix})),Tono-China-Direct"
        ).as_str()));
        // Home rules are process-scoped to `Tono-Exit`, which is inside the tunnel and needs
        // no physical permit; only the China-Direct outbound is constrained by WFP.
        assert!(
            !rules.iter().any(|rule| rule.starts_with("AND,((NETWORK,TCP),(PROCESS-NAME,")
                && rule.ends_with(DIRECT_GROUP_NAME)),
            "a TCP process rule routes flows the WFP permit set cannot cover"
        );
        assert!(
            !rules.iter().any(|rule| rule
                .starts_with("AND,((NETWORK,TCP),(PROCESS-PATH-REGEX,")
                && rule.ends_with(DIRECT_GROUP_NAME)),
            "a TCP path-regex rule routes flows the WFP permit set cannot cover"
        );
        // WeChat still accelerates for everything that does have a permit.
        assert!(rules.contains(
            &"AND,((NETWORK,TCP),(DST-PORT,443),(DOMAIN,wxs.qq.com),(IP-CIDR,9.0.0.10/32,no-resolve)),Tono-China-Direct"
        ));
    }

    #[test]
    fn assistant_hosts_precede_address_free_signed_app_direct_without_a_home_hop() {
        let mut plan = direct_plan();
        let prefix = wechat_prefix_path_regex(r"C:\Program Files\Tencent\WeChat").unwrap();
        plan.wechat_process_path_regexes = vec![prefix.clone()];
        let runtime =
            build_owned_runtime(&three_nodes(), "JP Reality 02", "test-secret", Some(&plan)).unwrap();
        // `rules` borrows the YAML document. A temporary `parsed(...)` is freed
        // at the end of the statement, which rustc rejects (E0716).
        let parsed_runtime = parsed(&runtime);
        let rules: Vec<&str> = get(&parsed_runtime, &["rules"])
            .as_sequence()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        let direct = format!(
            "AND,((NETWORK,TCP),(DST-PORT,443),(PROCESS-PATH-REGEX,{prefix})),{DIRECT_GROUP_NAME}"
        );
        let direct_at = rules
            .iter()
            .position(|rule| *rule == direct)
            .expect("signed-app port rule");
        for domain in ["claude.ai", "chatgpt.com", "openai.com"] {
            let shield = format!("AND,((NETWORK,TCP),(DOMAIN-SUFFIX,{domain})),{EXIT_GROUP_NAME}");
            let at = rules.iter().position(|rule| *rule == shield).expect(domain);
            assert!(at < direct_at, "{domain} must win before the signed-app DIRECT rule");
        }
        let cidr = format!(
            "AND,((NETWORK,TCP),(IP-CIDR,{},no-resolve)),{EXIT_GROUP_NAME}",
            CLAUDE_HOME_IPV4_CIDRS[0]
        );
        let cidr_at = rules.iter().position(|rule| *rule == cidr).expect("anthropic range");
        assert!(cidr_at < direct_at);
    }

    #[test]
    fn reviewed_office_process_names_share_exact_media_permits() {
        let runtime = build_owned_runtime(
            &three_nodes(),
            "JP Reality 02",
            "test-secret",
            Some(&direct_plan()),
        )
        .unwrap();
        let parsed_runtime = parsed(&runtime);
        let rules: Vec<&str> = get(&parsed_runtime, &["rules"])
            .as_sequence()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        for process in ["DingTalk.exe", "Feishu.exe", "Lark.exe"] {
            let expected = format!(
                "AND,((NETWORK,UDP),(DST-PORT,443),(IP-CIDR,9.0.0.20/32,no-resolve),(PROCESS-NAME,{process})),Tono-China-Direct"
            );
            assert!(rules.contains(&expected.as_str()), "{process}");
        }
    }

    #[test]
    fn unsafe_wechat_path_regexes_are_refused() {
        let mut plan = direct_plan();
        plan.wechat_process_path_regexes = vec!["^C:\\Apps (2)\\WeChat\\".to_string()];
        assert!(matches!(
            build_owned_runtime(&three_nodes(), "JP Reality 02", "s", Some(&plan)),
            Err(ConfigError::DirectPlan(_))
        ));
        plan.wechat_process_path_regexes = vec!["not-anchored".to_string()];
        assert!(matches!(
            build_owned_runtime(&three_nodes(), "JP Reality 02", "s", Some(&plan)),
            Err(ConfigError::DirectPlan(_))
        ));
        plan.wechat_process_path_regexes = (0..=MAX_WECHAT_PROCESS_PATH_REGEXES)
            .map(|index| format!("^C:\\\\WeChat{index}\\\\"))
            .collect();
        assert!(matches!(
            build_owned_runtime(&three_nodes(), "JP Reality 02", "s", Some(&plan)),
            Err(ConfigError::DirectPlan(_))
        ));
    }

    // ---- Claude→home-exit split routing ----

    fn build_with_home(home: Option<&str>) -> OwnedRuntime {
        build_owned_runtime_with_ports(
            &three_nodes(),
            "JP Reality 02",
            "test-secret",
            None,
            home,
            None,
            RuntimePorts::default(),
        )
        .unwrap()
    }

    fn build_with_home_socks5(socks5: Option<&CatalogHomeSocks5>) -> OwnedRuntime {
        build_owned_runtime_with_ports(
            &three_nodes(),
            "JP Reality 02",
            "test-secret",
            None,
            None,
            socks5,
            RuntimePorts::default(),
        )
        .unwrap()
    }

    fn home_socks5() -> CatalogHomeSocks5 {
        CatalogHomeSocks5 {
            host: "resi-gateway.example.com".to_string(),
            port: 11080,
            username: "resi-user".to_string(),
            password: "resi-secret".to_string(),
        }
    }

    #[test]
    fn no_home_build_is_byte_identical_to_the_plain_build() {
        assert_eq!(build_with_home(None).yaml(), build().yaml());
    }

    #[test]
    fn unknown_home_name_is_refused_instead_of_generating_a_cloud_runtime() {
        assert_eq!(build_owned_runtime_with_ports(
            &three_nodes(), "JP Reality 02", "s", None, Some("No Such Node"),
            None, RuntimePorts::default(),
        ).unwrap_err(), ConfigError::ResidentialRouteUnavailable);
        let mut upstream = home_socks5();
        upstream.password.clear();
        assert_eq!(build_owned_runtime_with_ports(
            &three_nodes(), "JP Reality 02", "s", None, Some("US Reality 01"),
            Some(&upstream), RuntimePorts::default(),
        ).unwrap_err(), ConfigError::ResidentialRouteUnavailable);
    }

    #[test]
    fn home_build_adds_the_dedicated_group_rules_and_route_exclusion() {
        let value = parsed(&build_with_home(Some("US Reality 01")));
        assert_eq!(get(&value, &["find-process-mode"]).as_str(), Some("always"));

        let groups = get(&value, &["proxy-groups"]).as_sequence().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0][string("name")].as_str(), Some("Tono-Exit"));
        let exit_choices: Vec<&str> = groups[0][string("proxies")]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|entry| entry.as_str().unwrap())
            .collect();
        assert_eq!(exit_choices, ["JP Reality 02", "US Reality 01", "SG Reality 03"]);
        assert_eq!(groups[1][string("name")].as_str(), Some("Tono-Claude-Home"));
        assert_eq!(groups[1][string("type")].as_str(), Some("select"));
        let home_choices: Vec<&str> = groups[1][string("proxies")]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|entry| entry.as_str().unwrap())
            .collect();
        assert_eq!(home_choices, ["US Reality 01"]);

        let rules: Vec<&str> = get(&value, &["rules"])
            .as_sequence()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        assert_eq!(
            rules,
            expected_home_only_rules()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        );

        // Both Reality sockets stay out of the tunnel: selected (1.1.1.1)
        // first, then the home node (8.8.8.8).
        assert_eq!(
            get(&value, &["tun", "route-exclude-address"])
                .as_sequence()
                .unwrap(),
            &vec![string("1.1.1.1/32"), string("8.8.8.8/32")]
        );
    }

    #[test]
    fn home_equal_to_the_selected_node_adds_no_second_route_exclusion() {
        let value = parsed(&build_with_home(Some("JP Reality 02")));
        let groups = get(&value, &["proxy-groups"]).as_sequence().unwrap();
        assert_eq!(groups.len(), 2, "the dedicated group still exists");
        assert_eq!(
            get(&value, &["tun", "route-exclude-address"])
                .as_sequence()
                .unwrap(),
            &vec![string("1.1.1.1/32")]
        );
    }

    #[test]
    fn home_build_with_direct_plan_replaces_the_bare_process_pins() {
        let runtime = build_owned_runtime_with_ports(
            &three_nodes(),
            "JP Reality 02",
            "test-secret",
            Some(&direct_plan()),
            Some("US Reality 01"),
            None,
            RuntimePorts::default(),
        )
        .unwrap();
        let value = parsed(&runtime);
        let rules: Vec<&str> = get(&value, &["rules"])
            .as_sequence()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        // The home pins take the bare PROCESS-NAME slot, ahead of the DIRECT
        // pins; no Claude rule may keep targeting Tono-Exit.
        assert_eq!(
            rules,
            expected_home_with_direct_rules()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        );
    }

    // ---- Claude→residential SOCKS5 split routing ----

    #[test]
    fn no_home_socks5_build_is_byte_identical_to_the_plain_build() {
        assert_eq!(build_with_home_socks5(None).yaml(), build().yaml());
    }

    #[test]
    fn home_socks5_build_adds_the_chained_outbound_group_and_rules() {
        let socks5 = home_socks5();
        let value = parsed(&build_with_home_socks5(Some(&socks5)));

        let proxies = get(&value, &["proxies"]).as_sequence().unwrap();
        assert_eq!(proxies.len(), 4);
        let outbound = &proxies[3];
        assert_eq!(
            outbound[string("name")].as_str(),
            Some(HOME_SOCKS5_OUTBOUND_NAME)
        );
        assert_eq!(outbound[string("type")].as_str(), Some("socks5"));
        assert_eq!(
            outbound[string("server")].as_str(),
            Some("resi-gateway.example.com")
        );
        assert_eq!(outbound[string("port")].as_i64(), Some(11080));
        assert_eq!(outbound[string("username")].as_str(), Some("resi-user"));
        assert_eq!(outbound[string("password")].as_str(), Some("resi-secret"));
        assert_eq!(outbound[string("dialer-proxy")].as_str(), Some("Tono-Exit"));
        assert_eq!(outbound[string("udp")].as_bool(), Some(false));

        let groups = get(&value, &["proxy-groups"]).as_sequence().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0][string("name")].as_str(), Some("Tono-Exit"));
        // The chained outbound never joins the user's exit choices.
        let exit_choices: Vec<&str> = groups[0][string("proxies")]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|entry| entry.as_str().unwrap())
            .collect();
        assert_eq!(exit_choices, ["JP Reality 02", "US Reality 01", "SG Reality 03"]);
        assert_eq!(groups[1][string("name")].as_str(), Some("Tono-Claude-Home"));
        assert_eq!(groups[1][string("type")].as_str(), Some("select"));
        let home_choices: Vec<&str> = groups[1][string("proxies")]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|entry| entry.as_str().unwrap())
            .collect();
        assert_eq!(home_choices, [HOME_SOCKS5_OUTBOUND_NAME]);

        // The Claude TCP scope rules are unchanged, still ahead of the UDP
        // REJECT row and the MATCH fallback.
        let rules: Vec<&str> = get(&value, &["rules"])
            .as_sequence()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        assert_eq!(
            rules,
            expected_home_only_rules()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        );

        // The upstream dials through the tunnel: only the selected node is
        // route-excluded; the socks5 server must NOT appear.
        assert_eq!(
            get(&value, &["tun", "route-exclude-address"])
                .as_sequence()
                .unwrap(),
            &vec![string("1.1.1.1/32")]
        );
    }

    #[test]
    fn home_socks5_takes_precedence_over_home_proxy() {
        let socks5 = home_socks5();
        let runtime = build_owned_runtime_with_ports(
            &three_nodes(),
            "JP Reality 02",
            "test-secret",
            None,
            Some("US Reality 01"),
            Some(&socks5),
            RuntimePorts::default(),
        )
        .unwrap();
        let value = parsed(&runtime);
        let groups = get(&value, &["proxy-groups"]).as_sequence().unwrap();
        let home_choices: Vec<&str> = groups[1][string("proxies")]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|entry| entry.as_str().unwrap())
            .collect();
        assert_eq!(home_choices, [HOME_SOCKS5_OUTBOUND_NAME]);
        // The ignored catalog home node (8.8.8.8) earns no route exclusion.
        assert_eq!(
            get(&value, &["tun", "route-exclude-address"])
                .as_sequence()
                .unwrap(),
            &vec![string("1.1.1.1/32")]
        );
    }

    #[test]
    fn dashscope_routes_precede_signed_app_and_alibaba_direct_routes() {
        let mut plan = direct_plan();
        plan.wechat_process_path_regexes = vec![r"^C:\\Program Files\\Tencent\\WeChat\\.*$".into()];
        plan.web_suffix_rules = vec![("aliyuncs.com".into(), 443)];
        let check = |home: Option<&str>, socks: Option<&CatalogHomeSocks5>| {
            let runtime = build_owned_runtime_with_ports(
                &three_nodes(), "JP Reality 02", "test-secret", Some(&plan), home, socks,
                RuntimePorts::default(),
            ).unwrap();
            let value = parsed(&runtime);
            let rules: Vec<_> = get(&value, &["rules"]).as_sequence().unwrap()
                .iter().map(|rule| rule.as_str().unwrap()).collect();
            let first_direct = rules.iter().position(|rule| rule.ends_with(",Tono-China-Direct")).unwrap();
            let alibaba = rules.iter().position(|rule| rule.contains("DOMAIN-SUFFIX,aliyuncs.com)")
                && rule.ends_with(",Tono-China-Web-Direct")).unwrap();
            let target = if home.is_some() || socks.is_some() { CLAUDE_HOME_GROUP_NAME } else { EXIT_GROUP_NAME };
            for suffix in ["dashscope-intl.aliyuncs.com", "dashscope-us.aliyuncs.com", "maas.aliyuncs.com"] {
                let guard = format!("AND,((NETWORK,TCP),(DOMAIN-SUFFIX,{suffix})),{target}");
                let protected = rules.iter().position(|rule| *rule == guard).expect(suffix);
                assert!(protected < first_direct && protected < alibaba, "{suffix}");
            }
            assert!(get(&value, &["dns", "nameserver"]).as_sequence().unwrap()
                .iter().all(|server| server.as_str().unwrap().ends_with("#Tono-Exit")));
        };
        check(None, None);
        check(Some("US Reality 01"), None);
        check(None, Some(&home_socks5()));
    }

    #[test]
    fn home_socks5_build_with_direct_plan_keeps_rule_order() {
        let socks5 = home_socks5();
        let runtime = build_owned_runtime_with_ports(
            &three_nodes(),
            "JP Reality 02",
            "test-secret",
            Some(&direct_plan()),
            None,
            Some(&socks5),
            RuntimePorts::default(),
        )
        .unwrap();
        let value = parsed(&runtime);
        let rules: Vec<&str> = get(&value, &["rules"])
            .as_sequence()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        assert_eq!(
            rules,
            expected_home_with_direct_rules()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn hysteria2_home_route_rejects_assistant_udp_before_match() {
        let yaml = r#"
name: "Buffalo · Niagara · hy2"
type: hysteria2
server: 23.94.79.123
port: 443
password: "9e107d9d-372b-4c81-8d2b-3f2d0a1b2c3d"
sni: "www.microsoft.com"
fingerprint: "1e5374a79bdb83b04c3d3c84722c03211d1c941c2de9f92431d2198ba7212cad"
"#;
        let hy2_node = admit_node(&serde_yaml_ng::from_str(yaml).unwrap()).unwrap();
        let nodes = vec![hy2_node, node("Home Reality", "8.8.8.8")];
        let runtime = build_owned_runtime_with_ports(
            &nodes,
            "Buffalo · Niagara · hy2",
            "test-secret",
            None,
            Some("Home Reality"),
            None,
            RuntimePorts::default(),
        )
        .unwrap();
        let value = parsed(&runtime);
        let rules: Vec<&str> = get(&value, &["rules"])
            .as_sequence()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        let tcp_home_rules: Vec<&str> = rules
            .iter()
            .copied()
            .filter(|rule| rule.ends_with(",Tono-Claude-Home"))
            .collect();
        let home_rows = CLAUDE_HOME_DOMAINS.len() + CLAUDE_HOME_IPV4_CIDRS.len()
            + HOME_PROCESS_NAMES.len() + home_process_path_regexes().len();
        assert_eq!(tcp_home_rules.len(), home_rows);
        let first_udp = 2 + 2 * CLOUD_VIDEO_DOMAINS.len() + home_rows;
        for (offset, tcp_rule) in tcp_home_rules.iter().enumerate() {
            let udp_rule = tcp_rule.replace("(NETWORK,TCP)", "(NETWORK,UDP)")
                .replace(CLAUDE_HOME_GROUP_NAME, "REJECT");
            assert_eq!(rules[first_udp + offset], udp_rule);
        }
        assert_eq!(rules.len(), first_udp + home_rows + 1);
        assert_eq!(rules.last().copied(), Some("MATCH,Tono-Exit"));
        assert!(!rules.contains(&"AND,((NETWORK,UDP)),REJECT"));
    }

    #[test]
    fn hysteria2_selected_node_omits_udp_reject_rule() {
        let yaml = r#"
name: "Buffalo · Niagara · hy2"
type: hysteria2
server: 23.94.79.123
port: 443
password: "9e107d9d-372b-4c81-8d2b-3f2d0a1b2c3d"
sni: "www.microsoft.com"
fingerprint: "1e5374a79bdb83b04c3d3c84722c03211d1c941c2de9f92431d2198ba7212cad"
"#;
        let hy2_node = admit_node(&serde_yaml_ng::from_str(yaml).unwrap()).unwrap();
        let nodes = vec![hy2_node];
        let runtime = build_owned_runtime_with_ports(
            &nodes,
            "Buffalo · Niagara · hy2",
            "test-secret",
            None,
            None,
            None,
            RuntimePorts::default(),
        )
        .unwrap();
        let value = parsed(&runtime);
        let rules: Vec<&str> = get(&value, &["rules"])
            .as_sequence()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        assert!(!rules.contains(&"AND,((NETWORK,UDP)),REJECT"));
        assert_eq!(rules, expected_cloud_only_rules(false));
        assert!(rules.contains(&"AND,((NETWORK,TCP),(DOMAIN-SUFFIX,youtubei.googleapis.com)),Tono-Exit"));
        assert!(rules.contains(&"AND,((NETWORK,UDP),(DOMAIN-SUFFIX,youtubei.googleapis.com)),REJECT"));
    }

}
