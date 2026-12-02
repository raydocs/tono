//! Product JSON compiler. Callers retain snapshot admission and native leases.
use super::{MAX_BYTES, SingBoxError};
use crate::{
    catalog::CatalogRouting,
    config::{self, DirectPlan, RuntimePorts},
    node::{self, NodeProtocol, ValidatedNode},
};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    net::Ipv4Addr,
};

/// sing-box fake-IP pool: the upper half of the 198.18.0.0/16 the Windows DNS proof accepts,
/// clear of the TUN /30 (198.18.0.0–198.18.0.3). The template refuses plain-IP connections
/// into it.
#[cfg(test)]
pub const SING_BOX_FAKE_IPV4: &str = "198.18.128.0/17";

/// The pool holds eight /20 slots, and one process allocates from one of them (#1258). Its
/// fake-IP store is in memory only and hands addresses out in order from the start of its
/// range, so a replacement on the same range maps a name an app still has cached to another
/// name. On a different slot that address is a plain IP, which the template refuses. A slot
/// is the size of the whole pool before the split, so a process wraps no sooner than it did.
const SING_BOX_FAKE_IPV4_SLOTS: usize = 8;

fn fake_ipv4_range(slot: usize) -> String {
    format!("198.18.{}.0/20", 128 + 16 * (slot % SING_BOX_FAKE_IPV4_SLOTS))
}

/// All fields are required at the API boundary; there is no inferred policy.
pub struct RuntimeInput<'a> {
    pub nodes: &'a [ValidatedNode],
    pub selected: &'a str,
    pub controller_secret: &'a str,
    pub direct_plan: Option<&'a DirectPlan>,
    pub routing: &'a CatalogRouting,
    pub platform: &'a str,
    pub ports: RuntimePorts,
    pub required_capabilities: &'a [String],
    pub home_process_names: &'a [String],
    pub home_process_path_regexes: &'a [String],
    pub direct_process_names: &'a [String],
    /// Which slot of the fake-IP pool this document's process allocates from, modulo the
    /// slot count. The caller passes the next one for every document it composes (#1258).
    pub fake_ip_slot: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Tcp,
    Udp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DialEndpoint {
    pub host: Ipv4Addr,
    pub port: u16,
    pub transport: Transport,
}

pub struct OwnedSingBoxRuntime {
    runtime_json: String,
    runtime_sha256: String,
    dial_endpoints: Vec<DialEndpoint>,
    direct_endpoints: Vec<DialEndpoint>,
    unavailable_nodes: Vec<usize>,
}

impl fmt::Debug for OwnedSingBoxRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedSingBoxRuntime")
            .field("runtime_sha256", &self.runtime_sha256)
            .finish_non_exhaustive()
    }
}

impl OwnedSingBoxRuntime {
    pub fn runtime_json(&self) -> &str {
        &self.runtime_json
    }
    pub fn runtime_sha256(&self) -> &str {
        &self.runtime_sha256
    }
    pub fn dial_endpoints(&self) -> &[DialEndpoint] {
        &self.dial_endpoints
    }
    pub fn direct_endpoints(&self) -> &[DialEndpoint] {
        &self.direct_endpoints
    }
    /// Full-catalog indices unavailable because stock TLS cannot enforce DER pin.
    /// Callers must surface these, not silently hide them or select an alternate.
    pub fn unavailable_nodes(&self) -> &[usize] {
        &self.unavailable_nodes
    }
    /// Allowlisted metadata, never a runnable configuration or credential dump.
    pub fn redacted_json(&self) -> String {
        json!({"engine":"sing-box", "contract_version":2, "runtime_sha256":self.runtime_sha256,
            "scope":"redacted-not-runnable"})
        .to_string()
    }
}

fn canonical_spki(value: &str) -> Result<String, SingBoxError> {
    let raw = STANDARD
        .decode(value)
        .map_err(|_| SingBoxError::UnsupportedCertificatePin)?;
    if raw.len() != 32 {
        return Err(SingBoxError::UnsupportedCertificatePin);
    }
    Ok(STANDARD.encode(raw))
}

fn certificate_sha256(hex_pin: &str) -> Result<String, SingBoxError> {
    if hex_pin.len() != 64 || !hex_pin.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(SingBoxError::UnsupportedCertificatePin);
    }
    let mut raw = [0u8; 32];
    for (index, byte) in raw.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex_pin[index * 2..index * 2 + 2], 16)
            .map_err(|_| SingBoxError::UnsupportedCertificatePin)?;
    }
    Ok(STANDARD.encode(raw))
}

fn endpoint(node: &ValidatedNode) -> DialEndpoint {
    DialEndpoint {
        host: node.server,
        port: node.port,
        transport: if node.is_hysteria2() {
            Transport::Udp
        } else {
            Transport::Tcp
        },
    }
}

/// Compile only owner-admitted complete requirements. This is not a trust or
/// lifecycle API. A returned config must still pass fixed-core check and native
/// protected-start verification. No fallback, reload or HTTP operations occur.
pub fn build_runtime(input: RuntimeInput<'_>) -> Result<OwnedSingBoxRuntime, SingBoxError> {
    use SingBoxError::*;
    let interface = match input.platform {
        "macos-arm64" => "utun199",
        "windows-amd64-v2" => "Tono",
        _ => return Err(InvalidControl),
    };
    for capability in input.required_capabilities {
        match capability.as_str() {
            "reality-tcp" | "dns-proxied" | "tun" | "clash-api" => (),
            "hy2" if input.nodes.iter().any(|node| node.is_hysteria2()) => (),
            "hy2" => return Err(UnsupportedCertificatePin),
            "direct" if input.direct_plan.is_some() => (),
            "home" if input.routing.home_proxy.is_some() || input.routing.has_residential_home() => {}
            _ => return Err(UnsupportedPolicy),
        }
    }
    let ports = input.ports;
    let hex_secret = input.controller_secret.len() == 64
        && input
            .controller_secret
            .bytes()
            .all(|b| b.is_ascii_hexdigit());
    if ports.controller_port == 0
        || ports.controller_port == 53
        || ports.mixed_port == 53
        || ports.controller_port == ports.mixed_port
        || (!hex_secret
            && STANDARD
                .decode(input.controller_secret)
                .map_or(true, |s| s.len() != 32))
    {
        return Err(InvalidControl);
    }
    node::validate_node_set(input.nodes).map_err(|_| InvalidNode)?;
    let selected = input
        .nodes
        .iter()
        .find(|n| n.name == input.selected)
        .ok_or(InvalidNode)?;
    crate::catalog::validate_residential_routing(input.routing, input.nodes)
        .map_err(|_| UnsupportedHomeRoute)?;
    let home = if input.routing.has_residential_home() {
        None
    } else {
        input
            .routing
            .home_proxy
            .as_ref()
            .and_then(|name| input.nodes.iter().find(|n| &n.name == name))
    };
    let mut outbounds = Vec::new();
    let mut unavailable_nodes = Vec::new();
    for (index, node) in input.nodes.iter().enumerate() {
        let checked = node::admit_node(&serde_yaml_ng::Value::Mapping(node.to_runtime_mapping()))
            .map_err(|_| InvalidNode)?;
        if checked != *node
            || [
                "Tono-TUN",
                "Tono-DNS",
                "Tono-Mixed",
                "Tono-FakeIP",
                "Tono-DoH",
                "Tono-DoH-Backup",
                "Tono-Hosts",
            ]
            .contains(&node.name.as_str())
        {
            return Err(InvalidNode);
        }
        let outbound = match node.protocol {
            NodeProtocol::Hysteria2 => {
                // Decision 020: sing-box needs the published SPKI pin. A DER
                // fingerprint is never copied into certificate_public_key_sha256.
                // A selected block without SPKI refuses the runtime. An
                // unselected block is recorded unavailable and omitted.
                let Some(spki) = node.certificate_public_key_sha256.as_deref() else {
                    if node.name == input.selected {
                        return Err(UnsupportedCertificatePin);
                    }
                    unavailable_nodes.push(index);
                    continue;
                };
                let encoded_spki = canonical_spki(spki)?;
                let mut tls = json!({"enabled":true,"server_name":node.servername,
                    "certificate_public_key_sha256":[encoded_spki]});
                if let Some(pin) = node.tls_fingerprint.as_deref() {
                    let encoded_der = certificate_sha256(pin)?;
                    if encoded_der == encoded_spki {
                        return Err(UnsupportedCertificatePin);
                    }
                    tls["certificate_sha256"] = json!([encoded_der]);
                }
                let mut outbound = json!({"type":"hysteria2","tag":node.name,"server":node.server,"server_port":node.port,
                    "password":node.uuid, "tls":tls});
                if let Some(down_mbps) = node.hy2_down_mbps {
                    outbound["down_mbps"] = json!(down_mbps);
                }
                outbound
            }
            NodeProtocol::VlessReality => {
                // Catalog admission allows omission. Match the Mihomo and
                // macOS product default while keeping explicit overrides bounded.
                if node.client_fingerprint.as_deref().unwrap_or("chrome") != "chrome" {
                    return Err(UnsupportedFingerprint);
                }
                if URL_SAFE_NO_PAD
                    .decode(&node.reality_public_key)
                    .map_or(true, |v| v.len() != 32)
                {
                    return Err(InvalidNode);
                }
                let mut value = json!({"type":"vless", "tag":node.name, "server":node.server, "server_port":node.port,
                    "uuid":node.uuid, "tls":{"enabled":true,"server_name":node.servername,
                    "utls":{"enabled":true,"fingerprint":"chrome"},
                    "reality":{"enabled":true,"public_key":node.reality_public_key,"short_id":node.reality_short_id}}});
                if let Some(flow) = &node.flow {
                    value["flow"] = json!(flow);
                }
                value
            }
        };
        outbounds.push(outbound);
    }
    let choices: Vec<_> = std::iter::once(input.selected)
        .chain(
            input
                .nodes
                .iter()
                .enumerate()
                .filter(|(i, n)| n.name != input.selected && !unavailable_nodes.contains(i))
                .map(|(_, n)| n.name.as_str()),
        )
        .collect();
    outbounds.push(json!({"type":"selector","tag":"Tono-Exit","outbounds":choices,"default":input.selected,"interrupt_exist_connections":true}));
    let mut dial_endpoints = vec![endpoint(selected)];
    if let Some(home) = home {
        dial_endpoints.push(endpoint(home));
    }
    let active_home_tunnel_exit = if let Some(tunnel) = &input.routing.home_tunnel {
        let Some(active) = config::select_home_tunnel_exit(input.selected, input.nodes, tunnel) else {
            return Err(UnsupportedHomeRoute);
        };
        dial_endpoints.push(endpoint(active));
        Some(active)
    } else {
        None
    };
    dial_endpoints.sort();
    dial_endpoints.dedup();
    let exclusions: BTreeSet<_> = dial_endpoints
        .iter()
        .map(|e| format!("{}/32", e.host))
        .collect();
    let mut runtime: Value = serde_json::from_str(include_str!(
        "../../../../../../tooling/scripts/sing-box/runtime-template.json"
    ))
    .map_err(|_| UnsupportedPolicy)?;
    runtime["dns"]["servers"][0]["inet4_range"] = json!(fake_ipv4_range(input.fake_ip_slot));
    runtime["inbounds"][0]["interface_name"] = json!(interface);
    runtime["inbounds"][0]["route_exclude_address"] = json!(exclusions);
    if ports.mixed_port != 0 {
        runtime["inbounds"].as_array_mut().unwrap().push(json!({"type":"mixed","tag":"Tono-Mixed","listen":"127.0.0.1","listen_port":ports.mixed_port}));
    }
    runtime["experimental"]["clash_api"]["external_controller"] =
        json!(format!("127.0.0.1:{}", ports.controller_port));
    runtime["experimental"]["clash_api"]["secret"] = json!(input.controller_secret);
    let rules = runtime["route"]["rules"].as_array_mut().unwrap();
    // Same anti-leak rows as the mobile contract: DoT/DoQ 853, STUN (including
    // IPv6), public STUN suffixes, and overseas UDP CIDRs. They sit ahead of the
    // blanket IPv6 reject so an IPv6 STUN probe matches this rule.
    rules.splice(
        0..0,
        [
            json!({"port": crate::direct_domains::ENCRYPTED_DNS_PORTS.as_slice(), "action": "reject"}),
            json!({"network": ["udp", "icmp"], "port": crate::direct_domains::STUN_UDP_PORTS.as_slice(), "action": "reject"}),
            json!({"network": ["udp", "icmp"], "domain_suffix": crate::direct_domains::PUBLIC_STUN_SUFFIXES.as_slice(), "action": "reject"}),
            json!({"network": ["udp", "icmp"], "ip_cidr": crate::direct_domains::OVERSEAS_UDP_REJECT_IPV4_CIDRS.as_slice(), "action": "reject"}),
            json!({"ip_version": 6, "network": ["udp", "icmp"], "ip_cidr": crate::direct_domains::OVERSEAS_UDP_REJECT_IPV6_CIDRS.as_slice(), "action": "reject"}),
            json!({"ip_version": 6, "network": "tcp", "ip_cidr": crate::direct_domains::CLOUD_IPV6_CIDRS.as_slice(), "action": "route", "outbound": "Tono-Exit"}),
        ],
    );
    if let Some(home) = home
        && unavailable_nodes
            .iter()
            .any(|index| input.nodes[*index].name == home.name)
    {
        return Err(UnsupportedCertificatePin);
    }
    let home_target = if let Some(tunnel) = &input.routing.home_tunnel {
        let active = active_home_tunnel_exit.ok_or(UnsupportedHomeRoute)?;
        if input
            .nodes
            .iter()
            .any(|node| !node.is_hysteria2() && node.uuid.eq_ignore_ascii_case(&tunnel.client_uuid))
        {
            return Err(UnsupportedHomeRoute);
        }
        let mut home_choices = Vec::with_capacity(tunnel.exit_base_names.len());
        let mut seen_bases = BTreeSet::new();
        for base in &tunnel.exit_base_names {
            if !seen_bases.insert(base.as_str()) {
                continue;
            }
            if format!("{}{}", config::HOME_TUNNEL_OUTBOUND_PREFIX, base)
                == config::HOME_SOCKS5_OUTBOUND_NAME
            {
                return Err(UnsupportedHomeRoute);
            }
            let Some((idx, exit_node)) = input
                .nodes
                .iter()
                .enumerate()
                .find(|(_, node)| !node.is_hysteria2() && &node.name == base)
            else {
                return Err(UnsupportedHomeRoute);
            };
            if unavailable_nodes.contains(&idx)
                || exit_node.uuid.eq_ignore_ascii_case(&tunnel.client_uuid)
                || exit_node.client_fingerprint.as_deref().unwrap_or("chrome") != "chrome"
                || URL_SAFE_NO_PAD
                    .decode(&exit_node.reality_public_key)
                    .map_or(true, |v| v.len() != 32)
            {
                return Err(UnsupportedHomeRoute);
            }
            let tag = format!("{}{}", config::HOME_TUNNEL_OUTBOUND_PREFIX, exit_node.name);
            let mut outbound = json!({
                "type": "vless",
                "tag": tag,
                "server": exit_node.server,
                "server_port": exit_node.port,
                "uuid": tunnel.client_uuid,
                "network": "tcp",
                "tls": {
                    "enabled": true,
                    "server_name": exit_node.servername,
                    "utls": {"enabled": true, "fingerprint": "chrome"},
                    "reality": {
                        "enabled": true,
                        "public_key": exit_node.reality_public_key,
                        "short_id": exit_node.reality_short_id
                    }
                }
            });
            if let Some(flow) = &exit_node.flow {
                outbound["flow"] = json!(flow);
            }
            outbounds.push(outbound);
            home_choices.push(tag);
        }
        let default_tag = format!("{}{}", config::HOME_TUNNEL_OUTBOUND_PREFIX, active.name);
        if home_choices.is_empty() || !home_choices.iter().any(|c| c == &default_tag) {
            return Err(UnsupportedHomeRoute);
        }
        let ordered_home: Vec<String> = std::iter::once(default_tag.clone())
            .chain(home_choices.into_iter().filter(|tag| tag != &default_tag))
            .collect();
        outbounds.push(json!({
            "type": "selector",
            "tag": config::HOME_SOCKS5_OUTBOUND_NAME,
            "outbounds": ordered_home,
            "default": default_tag,
            "interrupt_exist_connections": true
        }));
        Some(config::HOME_SOCKS5_OUTBOUND_NAME)
    } else if let Some(socks) = &input.routing.home_socks5 {
        outbounds.push(json!({"type":"socks","tag":config::HOME_SOCKS5_OUTBOUND_NAME,"server":socks.host,"server_port":socks.port,
            "version":"5","username":socks.username,"password":socks.password,"detour":"Tono-Exit"}));
        Some(config::HOME_SOCKS5_OUTBOUND_NAME)
    } else {
        home.map(|n| n.name.as_str())
    };
    // YouTube API children override Google Home; video overrides process
    // fallbacks too. Match macOS even without Home/DIRECT: HY2 must not turn
    // the reviewed TCP-only video contract into a UDP forwarding exception.
    rules.push(json!({"network":"tcp","domain_suffix":config::CLOUD_VIDEO_DOMAINS.to_vec(),"action":"route","outbound":"Tono-Exit"}));
    rules.push(json!({"network":"udp","domain_suffix":config::CLOUD_VIDEO_DOMAINS.to_vec(),"action":"reject"}));
    if let Some(target) = home_target {
        rules.push(json!({"network":"tcp","domain_suffix":config::CLAUDE_HOME_DOMAINS.to_vec(),"action":"route","outbound":target}));
        rules.push(json!({"network":"tcp","ip_cidr":config::CLAUDE_HOME_IPV4_CIDRS.to_vec(),"action":"route","outbound":target}));
    } else if input.direct_plan.is_some() {
        // Assistant hosts, the dedicated API children of the Alibaba DIRECT
        // suffix among them, never fall through to DIRECT. The signed-app
        // process rule has no destination bound, so an assistant site opened
        // in WeChat needs this pin too (mihomo emits the same pins).
        rules.push(json!({"network":"tcp","domain_suffix":config::CLAUDE_HOME_DOMAINS.to_vec(),"action":"route","outbound":"Tono-Exit"}));
        rules.push(json!({"network":"tcp","ip_cidr":config::CLAUDE_HOME_IPV4_CIDRS.to_vec(),"action":"route","outbound":"Tono-Exit"}));
    }
    if home_target.is_some() || input.direct_plan.is_some() {
        for (field, values) in [
            ("process_name", input.home_process_names),
            ("process_path_regex", input.home_process_path_regexes),
        ] {
            if !values.is_empty() {
                let mut rule = json!({"network":"tcp","action":"route","outbound":home_target.unwrap_or("Tono-Exit")});
                rule[field] = json!(values);
                rules.push(rule);
            }
        }
    }
    if home_target.is_some() {
        // The residential pins above are TCP only. A Hysteria2 exit carries UDP,
        // so assistant QUIC would otherwise ride `final` out of the cloud exit and
        // show that identity instead of the residential one. Reject it so the
        // app retries over TCP, as mihomo and the macOS compiler already do.
        rules.push(json!({"network":"udp","domain_suffix":config::CLAUDE_HOME_DOMAINS.to_vec(),"action":"reject"}));
        rules.push(json!({"network":"udp","ip_cidr":config::CLAUDE_HOME_IPV4_CIDRS.to_vec(),"action":"reject"}));
        for (field, values) in [
            ("process_name", input.home_process_names),
            ("process_path_regex", input.home_process_path_regexes),
        ] {
            if !values.is_empty() {
                let mut rule = json!({"network":"udp","action":"reject"});
                rule[field] = json!(values);
                rules.push(rule);
            }
        }
    }
    let shared_home = home_target.unwrap_or("Tono-Exit");
    let cloud_suffixes = crate::three_tier::cloud_exit_suffixes();
    rules.push(json!({"network":"tcp","domain_suffix":crate::direct_domains::MOBILE_HOME_AUX_SUFFIXES.as_slice(),"action":"route","outbound":shared_home}));
    rules.push(json!({"network":"udp","domain_suffix":crate::direct_domains::MOBILE_HOME_AUX_SUFFIXES.as_slice(),"action":"reject"}));
    rules.push(json!({"network":"tcp","domain_suffix":cloud_suffixes,"action":"route","outbound":"Tono-Exit"}));
    rules.push(json!({"network":"udp","domain_suffix":cloud_suffixes,"action":"reject"}));
    rules.push(json!({"network":"tcp","ip_cidr":crate::direct_domains::CLOUD_IPV4_CIDRS.as_slice(),"action":"route","outbound":"Tono-Exit"}));
    let mut direct_endpoints = BTreeSet::new();
    let mut hosts: BTreeMap<String, BTreeSet<Ipv4Addr>> = BTreeMap::new();
    if let Some(plan) = input.direct_plan {
        DirectPlan::validate_physical_interface(&plan.physical_interface)
            .map_err(|_| UnsupportedPolicy)?;
        if plan.physical_interface.starts_with("utun")
            || plan.wechat_process_path_regexes.len() > config::MAX_WECHAT_PROCESS_PATH_REGEXES
            || plan
                .wechat_process_path_regexes
                .iter()
                .any(|p| !p.starts_with('^') || p.chars().any(char::is_control))
        {
            return Err(UnsupportedPolicy);
        }
        for (host, address) in &plan.hosts {
            let ip: Ipv4Addr = address.parse().map_err(|_| UnsupportedPolicy)?;
            if !node::is_public_ipv4(ip) || !valid_domain(host) {
                return Err(UnsupportedPolicy);
            }
            // DNS names are case-insensitive and Service admission folds object keys like Go,
            // so `qq.com` and `QQ.com` must become one `predefined` key, never two.
            hosts
                .entry(host.to_ascii_lowercase())
                .or_default()
                .insert(ip);
        }
        outbounds.push(json!({"type":"direct","tag":config::DIRECT_GROUP_NAME,"bind_interface":plan.physical_interface}));
        for (host, ip, port) in plan.tcp_wechat_rules.iter().chain(&plan.tcp_web_rules) {
            if !valid_domain(host)
                || !hosts
                    .get(&host.to_ascii_lowercase())
                    .is_some_and(|ips| ips.contains(ip))
            {
                return Err(UnsupportedPolicy);
            }
            validate_direct(*ip, *port, &dial_endpoints)?;
            direct_endpoints.insert(DialEndpoint {
                host: *ip,
                port: *port,
                transport: Transport::Tcp,
            });
            // Default sing-box rules OR domain/IP destination items. Explicit
            // logical AND is mandatory to preserve the exact endpoint boundary.
            rules.push(json!({"type":"logical","mode":"and","rules":[
                {"network":"tcp","port":port,"domain":[host]}, {"ip_cidr":[format!("{ip}/32")]}],
                "action":"route","outbound":config::DIRECT_GROUP_NAME}));
        }
        if !plan.wechat_process_path_regexes.is_empty() {
            if plan.tcp_wechat_rules.is_empty()
                || plan.reviewed_direct_ports.is_empty()
                || plan
                    .reviewed_direct_ports
                    .iter()
                    .any(|p| ![80, 443, 8080, 8443].contains(p))
            {
                return Err(UnsupportedPolicy);
            }
            rules.push(json!({"network":"tcp","port":plan.reviewed_direct_ports,"process_path_regex":plan.wechat_process_path_regexes,
                "action":"route","outbound":config::DIRECT_GROUP_NAME}));
        }
        for (suffix, port) in &plan.web_suffix_rules {
            if !(config::is_address_free_web_suffix(suffix)
                || config::is_valid_signed_web_suffix(suffix))
                || ![80, 443].contains(port)
                || plan.wechat_process_path_regexes.is_empty()
                || !plan.reviewed_direct_ports.contains(port)
            {
                return Err(UnsupportedPolicy);
            }
            rules.push(json!({"network":"tcp","port":port,"domain_suffix":[suffix],"action":"route","outbound":config::DIRECT_GROUP_NAME}));
        }
        for (ip, port) in &plan.udp_wechat_rules {
            validate_direct(*ip, *port, &dial_endpoints)?;
            if ![443, 8000].contains(port)
                || (input.direct_process_names.is_empty()
                    && plan.wechat_process_path_regexes.is_empty())
            {
                return Err(UnsupportedPolicy);
            }
            direct_endpoints.insert(DialEndpoint {
                host: *ip,
                port: *port,
                transport: Transport::Udp,
            });
            for (field, values) in [
                ("process_name", input.direct_process_names),
                (
                    "process_path_regex",
                    plan.wechat_process_path_regexes.as_slice(),
                ),
            ] {
                if values.is_empty() {
                    continue;
                }
                let mut rule = json!({"network":"udp","ip_cidr":[format!("{ip}/32")],"port":port,"action":"route","outbound":config::DIRECT_GROUP_NAME});
                rule[field] = json!(values);
                rules.push(rule);
            }
        }
        for (ip, port) in &plan.tcp_direct_endpoints {
            validate_direct(*ip, *port, &dial_endpoints)?;
            direct_endpoints.insert(DialEndpoint {
                host: *ip,
                port: *port,
                transport: Transport::Tcp,
            });
            rules.push(json!({"network":"tcp","ip_cidr":[format!("{ip}/32")],"port":port,"action":"route","outbound":config::DIRECT_GROUP_NAME}));
        }
        for ip in &plan.tcp_direct_addresses {
            if !node::is_public_ipv4(*ip)
                || crate::policy::is_protected_direct_ipv4(*ip)
                || dial_endpoints.iter().any(|e| e.host == *ip)
            {
                return Err(UnsupportedPolicy);
            }
            rules.push(json!({"network":"tcp","ip_cidr":[format!("{ip}/32")],"action":"route","outbound":config::DIRECT_GROUP_NAME}));
        }
    }
    rules.push(if selected.is_hysteria2() {
        json!({"network":"icmp","action":"reject"})
    } else {
        json!({"network":["udp","icmp"],"action":"reject"})
    });
    if !hosts.is_empty() {
        runtime["dns"]["servers"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"hosts","tag":"Tono-Hosts","predefined":hosts}));
        runtime["dns"]["rules"].as_array_mut().unwrap().insert(1, json!({"inbound":["Tono-TUN","Tono-DNS","Tono-Mixed"],"query_type":["A"],"domain":hosts.keys().collect::<Vec<_>>(),"action":"route","server":"Tono-Hosts"}));
    }
    runtime["dns"]["rules"].as_array_mut().unwrap().insert(
        1,
        json!({"inbound":["Tono-TUN","Tono-DNS","Tono-Mixed"],"query_type":["HTTPS","SVCB"],"action":"predefined","rcode":"NOERROR"}),
    );
    // Residential NAT: stamp keep_alive_period on every hysteria2 outbound
    // this compiler already built. This does not add an outbound and does not
    // relax the DER-pin refusal.
    let mut outbound_value = json!(outbounds);
    crate::hy2_idle::apply_sing_box_keep_alive(&mut outbound_value);
    runtime["outbounds"] = outbound_value;
    let runtime_json = runtime.to_string();
    if runtime_json.len() > MAX_BYTES {
        return Err(UnsupportedPolicy);
    }
    let runtime_sha256 = Sha256::digest(runtime_json.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(OwnedSingBoxRuntime {
        runtime_json,
        runtime_sha256,
        dial_endpoints,
        direct_endpoints: direct_endpoints.into_iter().collect(),
        unavailable_nodes,
    })
}

/// Compile the explicit bounded three-tier mode. This does not grant a native
/// permit, launch a process, or assert strict-session readiness. Stable callers
/// continue using build_runtime and retain their original document bytes.
pub fn build_three_tier_runtime(
    input: RuntimeInput<'_>,
    physical_interface: &str,
) -> Result<OwnedSingBoxRuntime, SingBoxError> {
    build_owned_graph_runtime(
        input,
        physical_interface,
        crate::three_tier::Variant::ThreeTier,
    )
}

/// Compile the explicit bounded AI Home mode (`Tono-AIHome-*` graph).
pub fn build_ai_home_runtime(
    input: RuntimeInput<'_>,
    physical_interface: &str,
) -> Result<OwnedSingBoxRuntime, SingBoxError> {
    build_owned_graph_runtime(
        input,
        physical_interface,
        crate::three_tier::Variant::AiHome,
    )
}

fn build_owned_graph_runtime(
    input: RuntimeInput<'_>,
    physical_interface: &str,
    variant: crate::three_tier::Variant,
) -> Result<OwnedSingBoxRuntime, SingBoxError> {
    if input.direct_plan.is_some() || !input.routing.has_residential_home() {
        return Err(SingBoxError::UnsupportedPolicy);
    }
    let mut compiled = build_runtime(input)?;
    let mut runtime: Value = serde_json::from_str(&compiled.runtime_json)
        .map_err(|_| SingBoxError::UnsupportedPolicy)?;
    let fake = runtime["dns"]["servers"][0]["inet4_range"].as_str()
        .ok_or(SingBoxError::UnsupportedPolicy)?;
    let graph = crate::three_tier::graph_for_variant(
        config::HOME_SOCKS5_OUTBOUND_NAME,
        physical_interface,
        fake,
        variant,
    )
    .map_err(|_| SingBoxError::UnsupportedPolicy)?;
    runtime["route"] = graph["route"].clone();
    runtime["dns"] = graph["dns"].clone();
    let outbounds = runtime["outbounds"].as_array_mut().ok_or(SingBoxError::UnsupportedPolicy)?;
    if outbounds.iter().any(|outbound| {
        outbound["tag"] == crate::three_tier::DIRECT
            || outbound["tag"] == crate::three_tier::AI_HOME_DIRECT
    }) {
        return Err(SingBoxError::UnsupportedPolicy);
    }
    if let Some(home) = outbounds.iter_mut().find(|outbound| outbound["type"] == "socks") {
        home["network"] = json!("tcp");
    }
    outbounds.push(graph["direct_outbound"].clone());
    let admitted = match variant {
        crate::three_tier::Variant::ThreeTier => crate::three_tier::admit_runtime(&runtime),
        crate::three_tier::Variant::AiHome => crate::three_tier::admit_ai_home_runtime(&runtime),
    }
    .map_err(|_| SingBoxError::UnsupportedPolicy)?;
    if !admitted {
        return Err(SingBoxError::UnsupportedPolicy);
    }
    compiled.runtime_json = runtime.to_string();
    if compiled.runtime_json.len() > MAX_BYTES { return Err(SingBoxError::UnsupportedPolicy); }
    compiled.runtime_sha256 = Sha256::digest(compiled.runtime_json.as_bytes())
        .iter().map(|byte| format!("{byte:02x}")).collect();
    compiled.direct_endpoints = vec![DialEndpoint {
        host: Ipv4Addr::new(223, 5, 5, 5), port: 443, transport: Transport::Tcp,
    }];
    Ok(compiled)
}

fn valid_domain(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn validate_direct(ip: Ipv4Addr, port: u16, dial: &[DialEndpoint]) -> Result<(), SingBoxError> {
    if !node::is_public_ipv4(ip)
        || crate::policy::is_protected_direct_ipv4(ip)
        || port == 0
        || port == 53
        || port == 853
        || dial.iter().any(|e| e.host == ip)
    {
        return Err(SingBoxError::UnsupportedPolicy);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nodes() -> Vec<ValidatedNode> {
        let reference: Value = serde_json::from_str(include_str!(
            "../../../../../../docs/reports/sing-box-evaluation/migration-m0/reference.json"
        ))
        .unwrap();
        reference["input"]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| node::admit_node(&serde_yaml_ng::to_value(n).unwrap()).unwrap())
            .collect()
    }

    fn input<'a>(nodes: &'a [ValidatedNode], routing: &'a CatalogRouting) -> RuntimeInput<'a> {
        RuntimeInput {
            nodes,
            selected: "Fixture Beta",
            controller_secret: "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
            direct_plan: None,
            routing,
            platform: "windows-amd64-v2",
            ports: RuntimePorts {
                mixed_port: 29190,
                controller_port: 29191,
            },
            required_capabilities: &[],
            home_process_names: &[],
            home_process_path_regexes: &[],
            direct_process_names: &[],
            fake_ip_slot: 0,
        }
    }

    #[test]
    fn three_tier_compiler_keeps_video_home_country_dns_and_unknown_boundaries() {
        let nodes = nodes();
        let routing = CatalogRouting {
            home_socks5: Some(crate::CatalogHomeSocks5 {
                host: "203.0.113.60".into(), port: 11080,
                username: "fixture-user".into(), password: "fixture-password".into(),
            }),
            ..CatalogRouting::default()
        };
        let baseline = build_runtime(input(&nodes, &routing)).unwrap();
        let compiled = build_three_tier_runtime(input(&nodes, &routing), "Ethernet 7").unwrap();
        let document: Value = serde_json::from_str(compiled.runtime_json()).unwrap();
        assert_eq!(crate::three_tier::admit_runtime(&document), Ok(true));
        let rules = document["route"]["rules"].as_array().unwrap();
        let video = rules.iter().position(|rule| rule["domain_suffix"].as_array().is_some_and(|hosts| hosts.contains(&json!("youtubei.googleapis.com"))) && rule["action"] == "route").unwrap();
        let home = rules.iter().position(|rule| rule["domain_suffix"].as_array().is_some_and(|hosts| hosts.contains(&json!("googleapis.com"))) && rule["action"] == "route").unwrap();
        let domestic = rules.iter().position(|rule| rule["domain"].as_array().is_some_and(|hosts| hosts.contains(&json!("www.12306.cn"))) && rule["outbound"] == "Tono-ThreeTier-Direct").unwrap();
        assert!(video < home && home < domestic);
        let template: Value = serde_json::from_str(include_str!("../../../../../../tooling/scripts/sing-box/three-tier-template.json")).unwrap();
        let protected_suffixes = [
            config::CLAUDE_HOME_DOMAINS.as_slice(),
            config::CLOUD_VIDEO_DOMAINS.as_slice(),
            config::MOBILE_HOME_AUX_SUFFIXES.as_slice(),
            crate::three_tier::cloud_exit_suffixes().as_slice(),
        ].concat();
        let protected_names = json!({
            "type": "logical", "mode": "or", "invert": true,
            "rules": [{"domain_suffix": protected_suffixes}, {"domain": template["overseas_full"]}],
        });
        let early_lan = rules[..home].iter().filter(|rule| rule["outbound"] == "Tono-ThreeTier-Direct").collect::<Vec<_>>();
        assert!(!early_lan.is_empty(), "LAN routes precede Home");
        for rule in early_lan {
            assert_eq!(rule["type"], "logical");
            assert_eq!(rule["mode"], "and");
            assert!(rule["rules"].as_array().unwrap().contains(&protected_names), "every LAN row before Home excludes all protected Home/AI/cloud names");
        }
        assert_eq!(rules[video]["outbound"], "Tono-Exit");
        assert_eq!(rules[home]["outbound"], "Tono-Home-Residential");
        assert!(rules[home]["domain_suffix"].as_array().unwrap().contains(&json!("dashscope-intl.aliyuncs.com")));
        assert_eq!(rules[domestic]["domain"], json!(["www.12306.cn", "kyfw.12306.cn", "www.bilibili.com", "api.bilibili.com", "www.jd.com", "www.taobao.com", "www.tmall.com", "www.meituan.com", "www.dianping.com", "www.amap.com"]));
        assert!(rules[domestic].get("domain_suffix").is_none());
        assert_eq!(rules[domestic]["network"], "tcp");
        assert_eq!(rules[domestic]["port"], json!([80, 443]));
        let cloud = rules.iter().position(|rule| rule["domain"].as_array().is_some_and(|hosts| hosts.contains(&json!("www.wikipedia.org"))) && rule["action"] == "route").unwrap();
        let ordinary = rules.iter().position(|rule| rule["outbound"] == "Tono-ThreeTier-Direct" && rule.get("domain").is_none() && rule.get("type").is_none()).unwrap();
        assert!(home < cloud && cloud < ordinary, "protected routes terminate before ordinary DIRECT");
        assert_eq!(rules[cloud]["outbound"], "Tono-Exit");
        // This unconditional supported-port rule also accepts a new ordinary
        // hostname or public cached IP: no country list admission is needed.
        assert_eq!(rules[ordinary], json!({"network":"tcp","port":[80,443],"action":"route","outbound":"Tono-ThreeTier-Direct"}));
        assert_eq!(rules[ordinary - 3], json!({"network":"tcp","port":[80,443],"action":"resolve","server":"Tono-ThreeTier-China-DNS","strategy":"ipv4_only"}));
        assert_eq!(rules[ordinary - 2]["action"], "reject", "reject private answers after ordinary resolution too");
        // A sequential graph interpreter with injected DNS answers, not a
        // network/Core test: resolve enriches metadata and never rewinds to
        // an earlier CIDR rule. Start with a fake-IP-restored hostname only.
        // Follows sing-box's logical rules: a LAN row is an `and` of the CIDR and
        // the protected-name exclusion, so reading only its top level would make
        // it unconditional.
        fn matches(rule: &Value, host: &str, destination: Option<Ipv4Addr>) -> bool {
            let matched = if rule["type"] == "logical" {
                let mut inner = rule["rules"].as_array().unwrap().iter().map(|inner| matches(inner, host, destination));
                if rule["mode"] == "and" { inner.all(|hit| hit) } else { inner.any(|hit| hit) }
            } else {
                !(rule.get("ip_version").is_some_and(|value| value != 4)
                    || rule.get("inbound").is_some_and(|value| !value.as_array().unwrap().contains(&json!("Tono-TUN")))
                    || rule.get("network").is_some_and(|value| value != "tcp" && !value.as_array().is_some_and(|items| items.contains(&json!("tcp"))))
                    || rule.get("port").is_some_and(|value| !value.as_array().unwrap().contains(&json!(443)))
                    || rule.get("domain").is_some_and(|value| !value.as_array().unwrap().contains(&json!(host)))
                    || rule.get("domain_suffix").is_some_and(|value| !value.as_array().unwrap().iter().any(|suffix| {
                        let suffix = suffix.as_str().unwrap();
                        host == suffix || host.ends_with(&format!(".{suffix}"))
                    }))
                    || rule.get("ip_cidr").is_some_and(|value| !destination.is_some_and(|ip| value.as_array().unwrap().iter().any(|cidr| {
                        let (network, bits) = cidr.as_str().unwrap().split_once('/').unwrap();
                        // An IPv4 destination never falls in an IPv6 CIDR.
                        network.parse::<Ipv4Addr>().is_ok_and(|network| {
                            let mask = u32::MAX << (32 - bits.parse::<u32>().unwrap());
                            u32::from(ip) & mask == u32::from(network) & mask
                        })
                    }))))
            };
            matched != rule.get("invert").is_some_and(|invert| invert == true)
        }
        let routed = |host: &str, answer: Ipv4Addr| -> String {
            let mut destination: Option<Ipv4Addr> = None;
            for rule in rules {
                if !matches(rule, host, destination) {
                    continue;
                }
                match rule["action"].as_str().unwrap() {
                    "resolve" => destination = Some(answer),
                    "route" => return rule["outbound"].as_str().unwrap().to_owned(),
                    "reject" => return "reject".into(),
                    other => panic!("unexpected action for this TCP fixture: {other}"),
                }
            }
            panic!("TCP fixture did not terminate")
        };
        assert_eq!(routed("unlisted.example", Ipv4Addr::new(160, 79, 104, 10)), "Tono-Home-Residential");
        assert_eq!(routed("www.bilibili.com", Ipv4Addr::new(160, 79, 111, 255)), "Tono-Home-Residential");
        assert_eq!(routed("unlisted.example", Ipv4Addr::new(160, 79, 103, 255)), "Tono-ThreeTier-Direct");
        assert_eq!(routed("unlisted.example", Ipv4Addr::new(160, 79, 112, 0)), "Tono-ThreeTier-Direct");
        assert_eq!(routed("www.bilibili.com", Ipv4Addr::new(9, 9, 9, 9)), "Tono-ThreeTier-Direct");
        // Owner decision 2026-11-04: Three-tier LAN, CGNAT included, is DIRECT.
        assert_eq!(routed("unlisted.example", Ipv4Addr::new(10, 2, 3, 4)), "Tono-ThreeTier-Direct");
        assert_eq!(routed("unlisted.example", Ipv4Addr::new(100, 64, 1, 2)), "Tono-ThreeTier-Direct");
        // A LAN answer must not pull a protected name out of Home or the cloud.
        assert_eq!(routed("auth.workos.com", Ipv4Addr::new(10, 2, 3, 4)), "Tono-Home-Residential");
        assert_eq!(routed("www.wikipedia.org", Ipv4Addr::new(192, 168, 1, 1)), "Tono-Exit");
        assert_eq!(routed("youtubei.googleapis.com", Ipv4Addr::new(160, 79, 104, 10)), "Tono-Exit");
        assert_eq!(routed("www.wikipedia.org", Ipv4Addr::new(160, 79, 104, 10)), "Tono-Exit");
        assert_eq!(routed("auth.workos.com", Ipv4Addr::new(9, 9, 9, 9)), "Tono-Home-Residential");
        assert_eq!(routed("www.gstatic.com", Ipv4Addr::new(9, 9, 9, 9)), "Tono-Home-Residential");
        assert_eq!(routed("web.whatsapp.com", Ipv4Addr::new(9, 9, 9, 9)), "Tono-Home-Residential");
        assert_eq!(routed("grok.x.com", Ipv4Addr::new(9, 9, 9, 9)), "Tono-Home-Residential");
        assert_eq!(routed("api.x.com", Ipv4Addr::new(9, 9, 9, 9)), "Tono-Exit");
        assert_eq!(routed("web.telegram.org", Ipv4Addr::new(9, 9, 9, 9)), "Tono-Exit");
        assert_eq!(routed("discord.com", Ipv4Addr::new(9, 9, 9, 9)), "Tono-Exit");
        assert!(rules[..ordinary].contains(&json!({"network": "tcp", "ip_cidr": config::CLOUD_IPV4_CIDRS, "action": "route", "outbound": "Tono-Exit"})));
        assert!(rules[..ordinary].contains(&json!({"port": config::ENCRYPTED_DNS_PORTS, "action": "reject"})));
        assert!(rules[..ordinary].contains(&json!({"network": ["udp", "icmp"], "port": config::STUN_UDP_PORTS, "action": "reject"})));
        assert_eq!(document["route"]["final"], "Tono-ThreeTier-Direct");
        let blanket_v6 = rules.iter().position(|rule| rule == &json!({"ip_version": 6, "action": "reject", "no_drop": true})).unwrap();
        let ipv6_stun = rules.iter().position(|rule| rule.get("ip_version") == Some(&json!(6)) && rule["network"] == json!(["udp", "icmp"])).unwrap();
        let cloud_v6 = rules.iter().position(|rule| rule.get("ip_version") == Some(&json!(6)) && rule["outbound"] == "Tono-Exit").unwrap();
        assert!(ipv6_stun < blanket_v6 && cloud_v6 < blanket_v6, "IPv6 STUN and cloud TCP match before the blanket IPv6 reject");
        assert_eq!(rules.last().unwrap(), &json!({"action":"reject","no_drop":true}));
        assert!(rules[..domestic].iter().any(|rule| rule["network"] == json!(["udp", "icmp"]) && rule["action"] == "reject"));
        assert_eq!(document["dns"]["servers"][2]["detour"], "Tono-Home-Residential");
        assert_eq!(document["dns"]["servers"][2]["server"], "1.1.1.1");
        assert_eq!(document["dns"]["servers"][3]["detour"], "Tono-ThreeTier-Direct");
        assert_eq!(document["dns"]["final"], "Tono-ThreeTier-China-DNS");
        assert_eq!(document["dns"]["rules"].as_array().unwrap().last().unwrap(), &json!({"action":"route","server":"Tono-ThreeTier-China-DNS"}));
        assert!(document["dns"]["rules"].as_array().unwrap().contains(&json!({"inbound":["Tono-TUN","Tono-DNS","Tono-Mixed"],"query_type":["A"],"action":"route","server":"Tono-FakeIP","rewrite_ttl":30})));
        assert_eq!(compiled.direct_endpoints(), &[DialEndpoint {host: Ipv4Addr::new(223,5,5,5), port:443, transport:Transport::Tcp}]);
        let mut weakened = document.clone();
        weakened["route"]["rules"].as_array_mut().unwrap().remove(video);
        assert!(crate::three_tier::admit_runtime(&weakened).is_err());
        let mut wrong_dns = document.clone();
        wrong_dns["dns"]["servers"][2]["detour"] = json!("Tono-Exit");
        assert!(crate::three_tier::admit_runtime(&wrong_dns).is_err());
        let mut home_direct = document.clone();
        home_direct["route"]["rules"][home]["outbound"] = json!("Tono-ThreeTier-Direct");
        assert!(crate::three_tier::admit_runtime(&home_direct).is_err());
        assert!(build_three_tier_runtime(input(&nodes, &CatalogRouting::default()), "Ethernet 7").is_err());
        assert!(build_three_tier_runtime(input(&nodes, &routing), "Tono").is_err());
        assert_eq!(build_runtime(input(&nodes, &routing)).unwrap().runtime_json(), baseline.runtime_json());
    }

    #[test]
    fn admitted_vless_without_a_fingerprint_uses_the_product_chrome_default() {
        let mut nodes = nodes();
        let mut proxy = nodes[0].to_runtime_mapping();
        proxy.remove(serde_yaml_ng::Value::String("client-fingerprint".into()));
        nodes[0] = node::admit_node(&serde_yaml_ng::Value::Mapping(proxy)).unwrap();
        assert_eq!(nodes[0].client_fingerprint, None);
        let routing = CatalogRouting::default();
        // Even an unselected node must compile: the full catalog is emitted.
        let runtime = build_runtime(input(&nodes, &routing)).unwrap();
        let value: Value = serde_json::from_str(runtime.runtime_json()).unwrap();
        assert_eq!(value["outbounds"][0]["tls"]["utls"]["fingerprint"], "chrome");
        assert_eq!(value["outbounds"][0]["tls"]["reality"]["enabled"], true);
        assert!(value["outbounds"][0]["tls"].get("insecure").is_none());
    }

    #[test]
    fn json_boundary_keeps_second_selection_and_scopes_fake_dns_without_stack() {
        let nodes = nodes();
        let routing = CatalogRouting::default();
        let mut request = input(&nodes, &routing);
        request.platform = "macos-arm64";
        request.ports.mixed_port = 0;
        request.controller_secret =
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let runtime = build_runtime(request).unwrap();
        let value: Value = serde_json::from_str(runtime.runtime_json()).unwrap();
        assert_eq!(value["inbounds"][0]["interface_name"], "utun199");
        assert!(value["inbounds"][0].get("stack").is_none());
        assert_eq!(value["inbounds"].as_array().unwrap().len(), 2);
        assert_eq!(
            value["dns"]["rules"][1]["inbound"],
            json!(["Tono-TUN", "Tono-DNS", "Tono-Mixed"])
        );
        assert_eq!(value["dns"]["final"], "Tono-DoH");
        assert_eq!(
            value["outbounds"][2]["outbounds"],
            json!(["Fixture Beta", "Fixture Alpha"])
        );
        assert_eq!(
            runtime.dial_endpoints(),
            &[DialEndpoint {
                host: "9.9.9.9".parse().unwrap(),
                port: 8443,
                transport: Transport::Tcp
            }]
        );
        assert!(!format!("{runtime:?}").contains("Fixture"));
        assert!(!runtime.redacted_json().contains("0123456789abcdef"));
        let requirements = ["future-capability".to_string()];
        let mut request = input(&nodes, &routing);
        request.required_capabilities = &requirements;
        assert_eq!(
            build_runtime(request).unwrap_err(),
            SingBoxError::UnsupportedPolicy
        );
    }

    #[test]
    fn direct_domain_and_ip_are_conjunctive_and_dns_pins_do_not_capture_api_refresh() {
        let nodes = nodes();
        let routing = CatalogRouting::default();
        let mut plan = DirectPlan {
            physical_interface: "Ethernet".into(),
            hosts: vec![("qq.com".into(), "101.1.2.3".into())],
            tcp_wechat_rules: vec![("qq.com".into(), "101.1.2.3".parse().unwrap(), 443)],
            tcp_web_rules: vec![],
            web_suffix_rules: vec![],
            udp_wechat_rules: vec![],
            tcp_direct_endpoints: vec![],
            tcp_direct_addresses: vec![],
            wechat_process_path_regexes: vec![],
            reviewed_direct_ports: vec![],
        };
        let mut request = input(&nodes, &routing);
        request.direct_plan = Some(&plan);
        let runtime = build_runtime(request).unwrap();
        let value: Value = serde_json::from_str(runtime.runtime_json()).unwrap();
        assert_eq!(
            value["route"]["rules"].as_array().unwrap().iter()
                .find(|rule| rule["type"] == "logical").unwrap(),
            &json!({"type":"logical","mode":"and","rules":[
            {"network":"tcp","port":443,"domain":["qq.com"]},{"ip_cidr":["101.1.2.3/32"]}],
            "action":"route","outbound":"Tono-China-Direct"})
        );
        assert_eq!(
            value["dns"]["servers"][3]["predefined"]["qq.com"],
            json!(["101.1.2.3"])
        );
        assert_eq!(
            value["dns"]["rules"][1]["inbound"],
            json!(["Tono-TUN", "Tono-DNS", "Tono-Mixed"])
        );
        assert_eq!(runtime.direct_endpoints()[0].port, 443);
        plan.tcp_wechat_rules[0].1 = "101.1.2.4".parse().unwrap();
        let mut request = input(&nodes, &routing);
        request.direct_plan = Some(&plan);
        assert_eq!(
            build_runtime(request).unwrap_err(),
            SingBoxError::UnsupportedPolicy
        );
    }

    #[test]
    fn mixed_case_direct_hosts_emit_one_lowercase_predefined_key() {
        // #1260: Service admission folds object keys like Go and refuses collisions.
        let nodes = nodes();
        let routing = CatalogRouting::default();
        let plan = DirectPlan {
            physical_interface: "Ethernet".into(),
            hosts: vec![
                ("qq.com".into(), "101.1.2.3".into()),
                ("QQ.com".into(), "101.1.2.4".into()),
            ],
            tcp_wechat_rules: vec![("QQ.com".into(), "101.1.2.4".parse().unwrap(), 443)],
            tcp_web_rules: vec![],
            web_suffix_rules: vec![],
            udp_wechat_rules: vec![],
            tcp_direct_endpoints: vec![],
            tcp_direct_addresses: vec![],
            wechat_process_path_regexes: vec![],
            reviewed_direct_ports: vec![],
        };
        let mut request = input(&nodes, &routing);
        request.direct_plan = Some(&plan);
        let runtime = build_runtime(request).unwrap();
        let value: Value = serde_json::from_str(runtime.runtime_json()).unwrap();
        assert_eq!(
            value["dns"]["servers"][3]["predefined"],
            json!({"qq.com": ["101.1.2.3", "101.1.2.4"]})
        );
    }

    #[test]
    fn dashscope_routes_precede_alibaba_direct_with_and_without_a_home_hop() {
        let nodes = nodes();
        let plan = DirectPlan {
            physical_interface: "Ethernet".into(),
            hosts: vec![("qq.com".into(), "101.1.2.3".into())],
            tcp_wechat_rules: vec![("qq.com".into(), "101.1.2.3".parse().unwrap(), 443)],
            tcp_web_rules: vec![], web_suffix_rules: vec![("aliyuncs.com".into(), 443)],
            udp_wechat_rules: vec![], tcp_direct_endpoints: vec![], tcp_direct_addresses: vec![],
            wechat_process_path_regexes: vec![r"^C:\\WeChat\\.*$".into()],
            reviewed_direct_ports: vec![443],
        };
        let check = |routing: CatalogRouting, target: &str| {
            let mut request = input(&nodes, &routing);
            request.direct_plan = Some(&plan);
            let runtime = build_runtime(request).unwrap();
            let value: Value = serde_json::from_str(runtime.runtime_json()).unwrap();
            let rules = value["route"]["rules"].as_array().unwrap();
            let direct = rules.iter().position(|rule| rule["outbound"] == config::DIRECT_GROUP_NAME).unwrap();
            assert!(rules.iter().any(|rule| rule["domain_suffix"] == json!(["aliyuncs.com"])
                && rule["outbound"] == config::DIRECT_GROUP_NAME));
            for suffix in ["dashscope-intl.aliyuncs.com", "dashscope-us.aliyuncs.com", "maas.aliyuncs.com"] {
                let protected = rules.iter().position(|rule| rule["network"] == "tcp"
                    && rule["domain_suffix"].as_array().is_some_and(|hosts| hosts.contains(&json!(suffix)))
                    && rule["outbound"] == target).expect(suffix);
                assert!(protected < direct, "{suffix}");
            }
            assert_eq!(value["dns"]["final"], "Tono-DoH");
        };
        check(CatalogRouting::default(), "Tono-Exit");
        check(CatalogRouting { home_proxy: Some("Fixture Alpha".into()), ..Default::default() }, "Fixture Alpha");
        check(CatalogRouting { home_socks5: Some(crate::catalog::CatalogHomeSocks5 {
            host: "home.example.com".into(), port: 1080, username: "u".into(), password: "p".into(),
        }), ..Default::default() }, config::HOME_SOCKS5_OUTBOUND_NAME);
    }

    #[test]
    fn home_socks_detours_through_selected_exit_without_a_physical_home_permit() {
        let nodes = nodes();
        let routing = CatalogRouting {
            home_proxy: Some("Fixture Alpha".into()),
            default_proxy: None,
            home_socks5: Some(crate::catalog::CatalogHomeSocks5 {
                host: "home.example".into(),
                port: 1080,
                username: "user".into(),
                password: "sensitive-home-secret".into(),
            }),
            home_tunnel: None,
        };
        let runtime = build_runtime(input(&nodes, &routing)).unwrap();
        let value: Value = serde_json::from_str(runtime.runtime_json()).unwrap();
        assert_eq!(value["outbounds"][3]["detour"], "Tono-Exit");
        let rules = value["route"]["rules"].as_array().unwrap();
        let home = rules.iter().position(|rule| rule["outbound"] == "Tono-Home-Residential").unwrap();
        for host in ["google.com", "github.com", "reddit.com", "redd.it", "tiktok.com", "tiktokv.com", "tiktokcdn.com"] {
            assert!(rules[home]["domain_suffix"].as_array().unwrap().contains(&json!(host)), "{host}");
        }
        for host in ["youtubei.googleapis.com", "youtube-ui.l.google.com", "googlevideo.com", "pornhub.com", "phncdn.com"] {
            let cloud = rules.iter().position(|rule| rule["network"] == "tcp"
                && rule["outbound"] == "Tono-Exit"
                && rule["domain_suffix"].as_array().is_some_and(|domains| domains.contains(&json!(host)))).unwrap();
            assert!(cloud < home, "{host} must override broad Google and process Home rules");
        }
        assert_eq!(runtime.dial_endpoints().len(), 1);
        assert!(!runtime.redacted_json().contains("sensitive-home-secret"));
        let routing = CatalogRouting {
            home_socks5: None,
            ..routing
        };
        assert_eq!(
            build_runtime(input(&nodes, &routing))
                .unwrap()
                .dial_endpoints()
                .len(),
            2
        );
    }

    #[test]
    fn hy2_der_pin_never_becomes_spki_or_disappears_silently() {
        let mut nodes = nodes();
        let routing = CatalogRouting::default();
        let required = ["hy2".into()];
        let mut request = input(&nodes, &routing);
        request.required_capabilities = &required;
        assert_eq!(
            build_runtime(request).unwrap_err(),
            SingBoxError::UnsupportedCertificatePin
        );
        let pin = "ab".repeat(32);
        let hy2 = node::admit_node(&serde_yaml_ng::to_value(json!({"name":"Fixture Alpha · hy2","type":"hysteria2",
            "server":"8.8.4.4","port":8444,"password":"11111111-1111-4111-8111-111111111111","sni":"hy2.example","fingerprint":pin})).unwrap()).unwrap();
        nodes.push(hy2);
        let routing = CatalogRouting::default();
        let mut request = input(&nodes, &routing);
        request.selected = "Fixture Alpha · hy2";
        assert_eq!(
            build_runtime(request).unwrap_err(),
            SingBoxError::UnsupportedCertificatePin
        );
        let unselected = build_runtime(input(&nodes, &routing)).unwrap();
        let encoded = "q6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6s=";
        assert!(!unselected.runtime_json().contains("Fixture Alpha · hy2"));
        assert!(!unselected.runtime_json().contains(encoded));
        assert!(
            !unselected
                .runtime_json()
                .contains("certificate_public_key_sha256")
        );
        assert_eq!(unselected.unavailable_nodes(), &[2]);
        use base64::Engine as _;
        let spki = base64::engine::general_purpose::STANDARD.encode([0x11u8; 32]);
        let pinned = node::admit_node(&serde_yaml_ng::to_value(json!({"name":"Fixture Gamma · hy2","type":"hysteria2",
            "server":"1.0.0.1","port":8445,"password":"22222222-2222-4222-8222-222222222222","sni":"hy2.example",
            "fingerprint":pin,"certificate-public-key-sha256":spki})).unwrap()).unwrap();
        nodes.push(pinned);
        let mut request = input(&nodes, &routing);
        request.selected = "Fixture Gamma · hy2";
        let selected = build_runtime(request).unwrap();
        assert!(selected.runtime_json().contains(&spki));
        assert!(selected.runtime_json().contains("certificate_public_key_sha256"));
        assert!(selected.runtime_json().contains(encoded));
        assert!(selected.runtime_json().contains("\"keep_alive_period\":\"5s\""));
        assert!(!selected.runtime_json().contains("idle_timeout"));
        assert!(!selected.runtime_json().contains("disable_chrome_parrot"));
        assert!(!selected.runtime_json().contains("insecure"));
        assert!(!selected.runtime_json().contains("\"down_mbps\""));
        assert!(!selected.runtime_json().contains("\"up_mbps\""));
        assert_eq!(selected.unavailable_nodes(), &[2]);

        let mut brutaled = nodes.clone();
        let gamma_brutal = node::admit_node(&serde_yaml_ng::to_value(json!({"name":"Fixture Delta · hy2","type":"hysteria2",
            "server":"1.0.0.2","port":8446,"password":"22222222-2222-4222-8222-222222222222","sni":"hy2.example",
            "fingerprint":pin,"certificate-public-key-sha256":spki,"down-mbps":100})).unwrap()).unwrap();
        brutaled.push(gamma_brutal);
        let mut brutal_req = input(&brutaled, &routing);
        brutal_req.selected = "Fixture Delta · hy2";
        let brutal_runtime = build_runtime(brutal_req).unwrap();
        let brutal_doc: Value = serde_json::from_str(brutal_runtime.runtime_json()).unwrap();
        let outbounds = brutal_doc["outbounds"].as_array().unwrap();
        let delta = outbounds.iter().find(|o| o["tag"] == "Fixture Delta · hy2").unwrap();
        assert_eq!(delta["down_mbps"], 100);
        assert!(delta.get("up_mbps").is_none());
        let gamma = outbounds.iter().find(|o| o["tag"] == "Fixture Gamma · hy2").unwrap();
        assert!(gamma.get("down_mbps").is_none());
        assert!(gamma.get("up_mbps").is_none());
        let vless = outbounds.iter().find(|o| o["tag"] == "Fixture Alpha").unwrap();
        assert!(vless.get("down_mbps").is_none());
        assert!(vless.get("up_mbps").is_none());
        // No Home binding or DIRECT plan: video still uses cloud TCP, while
        // ordinary HY2 UDP remains supported (no unconditional UDP rejection).
        let value: Value = serde_json::from_str(selected.runtime_json()).unwrap();
        let rules = value["route"]["rules"].as_array().unwrap();
        assert!(rules.iter().any(|rule| rule["network"] == "tcp" && rule["action"] == "route"
            && rule["outbound"] == "Tono-Exit"
            && rule["domain_suffix"].as_array().is_some_and(|hosts| hosts.contains(&json!("youtubei.googleapis.com")))));
        assert!(rules.iter().any(|rule| rule["network"] == "udp" && rule["action"] == "reject"
            && rule["domain_suffix"].as_array().is_some_and(|hosts| hosts.contains(&json!("youtubei.googleapis.com")))));
        assert!(!rules.iter().any(|rule| rule["network"] == "udp" && rule["action"] == "reject"
            && rule.get("domain_suffix").is_none() && rule.get("ip_cidr").is_none()));
        nodes[2].tls_fingerprint = None;
        assert_eq!(
            build_runtime(input(&nodes, &routing)).unwrap_err(),
            SingBoxError::InvalidNode
        );
        nodes[2].tls_fingerprint = Some("zz".repeat(32));
        assert_eq!(
            build_runtime(input(&nodes, &routing)).unwrap_err(),
            SingBoxError::InvalidNode
        );
        assert_eq!(
            certificate_sha256("abcd").unwrap_err(),
            SingBoxError::UnsupportedCertificatePin
        );
    }

    #[test]
    fn hy2_exit_with_a_home_hop_rejects_assistant_udp() {
        use base64::Engine as _;
        let mut nodes = nodes();
        let spki = base64::engine::general_purpose::STANDARD.encode([0x11u8; 32]);
        nodes.push(node::admit_node(&serde_yaml_ng::to_value(json!({"name":"Fixture Gamma · hy2","type":"hysteria2",
            "server":"1.0.0.1","port":8445,"password":"22222222-2222-4222-8222-222222222222","sni":"hy2.example",
            "fingerprint":"ab".repeat(32),"certificate-public-key-sha256":spki})).unwrap()).unwrap());
        let routing = CatalogRouting { home_proxy: Some("Fixture Alpha".into()), ..Default::default() };
        let mut request = input(&nodes, &routing);
        request.selected = "Fixture Gamma · hy2";
        let runtime = build_runtime(request).unwrap();
        let value: Value = serde_json::from_str(runtime.runtime_json()).unwrap();
        let rules = value["route"]["rules"].as_array().unwrap();
        assert!(rules.iter().any(|rule| rule["network"] == "udp" && rule["action"] == "reject"
            && rule["domain_suffix"].as_array().is_some_and(|hosts| hosts.contains(&json!("claude.ai")))));
        assert!(rules.iter().any(|rule| rule["network"] == "udp" && rule["action"] == "reject"
            && rule["ip_cidr"] == json!(config::CLAUDE_HOME_IPV4_CIDRS.to_vec())));
    }

    #[test]
    fn sing_box_fake_ip_pool_is_inside_the_probe_prefix_and_outside_tun() {
        let nodes = nodes();
        let routing = CatalogRouting::default();
        let runtime = build_runtime(input(&nodes, &routing)).unwrap();
        let value: Value = serde_json::from_str(runtime.runtime_json()).unwrap();
        assert_eq!(value["dns"]["servers"][0]["inet4_range"], "198.18.128.0/20");
        assert_eq!(value["inbounds"][0]["address"][0], "198.18.0.1/30");
        assert_eq!(value["inbounds"][0]["dns_address"][0], "198.18.0.2");
        // alpha.12 sing-tun (stack omitted) caps send at 2 MiB and receive at
        // 4 MiB. Those limits are compiled into the pinned binary. Emitting
        // `stack` would select the deprecated gVisor path.
        assert!(value["inbounds"][0].get("stack").is_none());
        assert!(value["inbounds"][0].get("tcp_fast_open").is_none());
        assert!(probe_sees_fake([198, 18, 128, 0]));
        assert!(probe_sees_fake([198, 18, 255, 255]));
        assert!(!sing_box_pool([198, 18, 0, 1]));
        assert!(!sing_box_pool([198, 18, 0, 2]));
        assert!(!sing_box_pool([198, 19, 0, 1]));
        assert!(sing_box_pool([198, 18, 128, 1]));
    }

    /// #1258: a replacement process starts with an empty fake-IP store and allocates from the
    /// start of its range. On the previous process's range, a name an app still has cached
    /// resolves to whichever name the new process hands that address first.
    #[test]
    fn a_replacement_document_leaves_the_previous_fake_ip_range() {
        let nodes = nodes();
        let routing = CatalogRouting::default();
        let document = |slot| {
            let mut request = input(&nodes, &routing);
            request.fake_ip_slot = slot;
            let runtime = build_runtime(request).unwrap();
            serde_json::from_str::<Value>(runtime.runtime_json()).unwrap()
        };
        let bounds = |value: &Value| {
            let range = value["dns"]["servers"][0]["inet4_range"].as_str().unwrap();
            let (address, bits) = range.split_once('/').unwrap();
            // A slot is as large as the range one process had before the pool was split:
            // a smaller one wraps sooner and hands a cached address to another name.
            assert_eq!(bits, "20");
            let first = u32::from(address.parse::<Ipv4Addr>().unwrap());
            (first, first + (1u32 << (32 - bits.parse::<u32>().unwrap())) - 1)
        };
        let replaced = document(0);
        let (first, last) = bounds(&replaced);
        let (next_first, next_last) = bounds(&document(1));
        assert!(
            last < next_first || next_last < first,
            "the replacement allocates from the range the replaced process answered from"
        );
        for octets in [first, last, next_first, next_last].map(u32::to_be_bytes) {
            assert!(probe_sees_fake(octets));
        }
        // Outside the new range the cached address is a plain IP to sing-box. It is refused
        // before a home, DIRECT or exit rule can dial it, and so is one cached from a build
        // that still used the old pool. `no_drop`: the refusal stays a reset however many
        // connections retry at once.
        let rules = replaced["route"]["rules"].as_array().unwrap();
        let fake_ip = json!({
            "ip_cidr": [SING_BOX_FAKE_IPV4, "198.18.16.0/20"],
            "action": "reject",
            "no_drop": true
        });
        let index = rules.iter().position(|rule| rule == &fake_ip).expect("fake-ip reject");
        // The cloud IPv6 TCP route sits above the blanket IPv6 reject, so it is
        // also above this IPv4 rule. ip_version 6 plus IPv6 CIDRs cannot select
        // 198.18.0.0/15. Any other outbound still has to follow the reject.
        assert!(
            rules[..index].iter().all(|rule| {
                if rule.get("outbound").is_none() {
                    return true;
                }
                rule.get("ip_version") == Some(&json!(6))
                    && rule
                        .get("ip_cidr")
                        .and_then(|value| value.as_array())
                        .is_some_and(|cidrs| {
                            !cidrs.is_empty()
                                && cidrs.iter().all(|cidr| {
                                    cidr.as_str().is_some_and(|text| text.contains(':'))
                                })
                        })
            }),
            "the cached IPv4 range is refused before a home, DIRECT or exit rule can dial it"
        );
    }

    #[test]
    fn sing_box_dns_falls_back_to_a_second_doh_without_plaintext() {
        let nodes = nodes();
        let routing = CatalogRouting::default();
        let runtime = build_runtime(input(&nodes, &routing)).unwrap();
        let value: Value = serde_json::from_str(runtime.runtime_json()).unwrap();
        let servers = value["dns"]["servers"].as_array().unwrap();
        assert!(
            servers
                .iter()
                .all(|server| { matches!(server["type"].as_str(), Some("fakeip" | "https")) })
        );
        assert_eq!(servers[1]["tag"], "Tono-DoH");
        assert_eq!(servers[1]["server"], "1.1.1.1");
        assert_eq!(servers[1]["detour"], "Tono-Exit");
        assert_eq!(servers[1]["tls"]["alpn"], json!(["h2"]));
        assert_eq!(servers[2]["tag"], "Tono-DoH-Backup");
        assert_eq!(servers[2]["server"], "8.8.8.8");
        assert_eq!(servers[2]["tls"]["server_name"], "dns.google");
        assert_eq!(servers[2]["detour"], "Tono-Exit");
        assert_eq!(servers[2]["tls"]["alpn"], json!(["h2"]));
        let rules = value["dns"]["rules"].as_array().unwrap();
        assert_eq!(rules[1]["query_type"], json!(["HTTPS", "SVCB"]));
        assert_eq!(rules[1]["action"], "predefined");
        assert_eq!(rules[1]["rcode"], "NOERROR");
        assert_eq!(rules[2]["rewrite_ttl"], 30);
        assert_eq!(rules[2]["server"], "Tono-FakeIP");
        assert_eq!(rules[3]["action"], "evaluate");
        assert_eq!(rules[3]["server"], "Tono-DoH");
        assert_eq!(rules[3].get("race"), None);
        assert_eq!(rules[4]["match_response"], "primary");
        assert_eq!(rules[4]["response_rcode"], "NOERROR");
        assert_eq!(rules[4]["action"], "respond");
        assert_eq!(rules[5]["server"], "Tono-DoH-Backup");
        assert_eq!(rules[5]["action"], "evaluate");
        assert_eq!(rules[6]["match_response"], "backup");
        assert_eq!(rules[6]["action"], "respond");
        assert!(rules.iter().all(|rule| rule.get("race").is_none()));
        let primary = rules
            .iter()
            .position(|rule| rule["tag"] == "primary")
            .unwrap();
        let respond = rules
            .iter()
            .position(|rule| rule["match_response"] == "primary")
            .unwrap();
        let backup = rules
            .iter()
            .position(|rule| rule["tag"] == "backup")
            .unwrap();
        assert!(primary < respond && respond < backup);
        assert_eq!(value["dns"]["final"], "Tono-DoH");
        assert_eq!(value["route"]["default_domain_resolver"], "Tono-DoH");
        let mut stolen = nodes.clone();
        stolen[0].name = "Tono-DoH-Backup".into();
        assert_eq!(
            build_runtime(input(&stolen, &routing)).unwrap_err(),
            SingBoxError::InvalidNode
        );
    }

    fn probe_sees_fake(octets: [u8; 4]) -> bool {
        octets[0] == 198 && octets[1] == 18 && sing_box_pool(octets)
    }

    fn sing_box_pool(octets: [u8; 4]) -> bool {
        octets[0] == 198 && octets[1] == 18 && octets[2] >= 128
    }

    #[test]
    fn live_mihomo_yaml_stays_byte_for_byte_on_its_own_fake_ip_range() {
        // Pinned YAML includes #732's dial defaults (`tcp-concurrent: true`,
        // `dns.ipv6: false`, chrome on each Reality proxy) plus fake-ip-ttl,
        // prefer-h3, cache-algorithm, and the lazy exit-DoH fallback.
        // sing-box is the Windows default; this document is the mihomo fallback.
        const PINNED_YAML_SHA256: &str =
            "884ee2292c509cc84aa43b2ee51c74a3113a8795bc277c6f8021e0f537baf804";
        let nodes = [
            mihomo_node("US Reality 01", "8.8.8.8"),
            mihomo_node("JP Reality 02", "1.1.1.1"),
            mihomo_node("SG Reality 03", "9.9.9.9"),
        ];
        let runtime =
            crate::config::build_owned_runtime(&nodes, "JP Reality 02", "test-secret", None)
                .unwrap();
        let yaml = runtime.yaml();
        assert!(yaml.contains("fake-ip-range: 198.18.0.1/16"));
        assert!(!yaml.contains("198.18.16.0/20"));
        // Pin the approved addition independently of the compiler's domain constant;
        // every other byte must still match the original fallback document below.
        let video_rules: Vec<String> = [
            "youtube.com", "youtube-nocookie.com", "youtu.be", "googlevideo.com", "ytimg.com",
            "youtube.googleapis.com", "youtubei.googleapis.com", "youtubeembeddedplayer.googleapis.com",
            "youtube-ui.l.google.com", "wide-youtube.l.google.com", "yt3.googleusercontent.com", "ggpht.com",
            "pornhub.com", "pornhub.org", "pornhubpremium.com", "phncdn.com", "phprcdn.com",
            "porngub.com", "pornhub-deutsch.net", "pornhubapparel.com", "gaytube.com",
        ]
        .iter()
        .flat_map(|domain| [
            format!("AND,((NETWORK,TCP),(DOMAIN-SUFFIX,{domain})),Tono-Exit"),
            format!("AND,((NETWORK,UDP),(DOMAIN-SUFFIX,{domain})),REJECT"),
        ])
        .collect();
        let mut expected = vec![
            "IP-CIDR,127.0.0.0/8,DIRECT,no-resolve".to_string(),
            "IP-CIDR6,::1/128,DIRECT,no-resolve".to_string(),
        ];
        expected.extend(video_rules.iter().cloned());
        expected.push("AND,((NETWORK,UDP)),REJECT".to_string());
        expected.push("MATCH,Tono-Exit".to_string());
        let parsed: serde_yaml_ng::Value = serde_yaml_ng::from_str(yaml).unwrap();
        let rules: Vec<_> = parsed["rules"]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        assert_eq!(rules, expected);
        let mut unchanged_yaml = yaml.to_owned();
        for rule in video_rules {
            let line = format!("- {rule}\n");
            assert_eq!(unchanged_yaml.matches(&line).count(), 1);
            unchanged_yaml = unchanged_yaml.replacen(&line, "", 1);
        }
        let digest = Sha256::digest(unchanged_yaml.as_bytes());
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, PINNED_YAML_SHA256);
    }

    fn mihomo_node(name: &str, server: &str) -> ValidatedNode {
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
        node::admit_node(&serde_yaml_ng::from_str(&yaml).unwrap()).unwrap()
    }

    #[test]
    fn ai_home_and_three_tier_compile_hostname_home_gateways_and_reject_mixed_tags() {
        let nodes = nodes();
        let routing = CatalogRouting {
            home_socks5: Some(crate::CatalogHomeSocks5 {
                host: "isp.decodo.com".into(),
                port: 10001,
                username: "fixture-user".into(),
                password: "fixture-password".into(),
            }),
            ..CatalogRouting::default()
        };
        let three_tier = build_three_tier_runtime(input(&nodes, &routing), "Ethernet 7").unwrap();
        let ai_home = build_ai_home_runtime(input(&nodes, &routing), "Ethernet 7").unwrap();
        let three_tier_doc: Value = serde_json::from_str(three_tier.runtime_json()).unwrap();
        let mut ai_home_doc: Value = serde_json::from_str(ai_home.runtime_json()).unwrap();
        assert_eq!(crate::three_tier::admit_runtime(&three_tier_doc), Ok(true));
        assert_eq!(crate::three_tier::admit_ai_home_runtime(&three_tier_doc), Ok(false));
        assert_eq!(crate::three_tier::admit_ai_home_runtime(&ai_home_doc), Ok(true));
        assert_eq!(crate::three_tier::admit_runtime(&ai_home_doc), Ok(false));
        assert_eq!(ai_home_doc["route"]["final"], "Tono-AIHome-Direct");

        ai_home_doc["dns"]["servers"][2]["tag"] = json!(crate::three_tier::HOME_DNS);
        assert!(crate::three_tier::admit_ai_home_runtime(&ai_home_doc).is_err());
        assert!(crate::three_tier::admit_runtime(&ai_home_doc).is_err());
    }

    #[test]
    fn tcp_direct_endpoints_and_addresses_emit_after_protected_rules_and_reject_unsafe_targets() {
        let nodes = nodes();
        let routing = CatalogRouting::default();
        let plan = DirectPlan {
            physical_interface: "Ethernet".into(),
            hosts: vec![],
            tcp_wechat_rules: vec![],
            tcp_web_rules: vec![],
            web_suffix_rules: vec![],
            udp_wechat_rules: vec![],
            tcp_direct_endpoints: vec![("139.224.114.71".parse().unwrap(), 55300)],
            tcp_direct_addresses: vec!["103.253.207.41".parse().unwrap()],
            wechat_process_path_regexes: vec![],
            reviewed_direct_ports: vec![],
        };
        let mut request = input(&nodes, &routing);
        request.direct_plan = Some(&plan);
        let runtime = build_runtime(request).unwrap();
        let value: Value = serde_json::from_str(runtime.runtime_json()).unwrap();
        let rules = value["route"]["rules"].as_array().unwrap();
        let ai_pos = rules
            .iter()
            .position(|rule| rule["ip_cidr"] == json!(config::CLAUDE_HOME_IPV4_CIDRS.to_vec()))
            .unwrap();
        let ep_pos = rules
            .iter()
            .position(|rule| {
                rule["network"] == "tcp"
                    && rule["ip_cidr"] == json!(["139.224.114.71/32"])
                    && rule["port"] == 55300
                    && rule["outbound"] == config::DIRECT_GROUP_NAME
            })
            .unwrap();
        let addr_pos = rules
            .iter()
            .position(|rule| {
                rule["network"] == "tcp"
                    && rule["ip_cidr"] == json!(["103.253.207.41/32"])
                    && rule.get("port").is_none()
                    && rule["outbound"] == config::DIRECT_GROUP_NAME
            })
            .unwrap();
        let final_reject = rules.len() - 1;
        assert!(ai_pos < ep_pos && ep_pos < addr_pos && addr_pos < final_reject);
        assert!(runtime.direct_endpoints().contains(&DialEndpoint {
            host: "139.224.114.71".parse().unwrap(),
            port: 55300,
            transport: Transport::Tcp,
        }));

        for unsafe_port in [53_u16, 853_u16] {
            let mut bad = plan.clone();
            bad.tcp_direct_endpoints = vec![("139.224.114.71".parse().unwrap(), unsafe_port)];
            let mut req = input(&nodes, &routing);
            req.direct_plan = Some(&bad);
            assert_eq!(build_runtime(req).unwrap_err(), SingBoxError::UnsupportedPolicy);
        }
        for unsafe_ip in ["1.1.1.1", "160.79.104.10", "179.253.244.3", "10.0.0.1"] {
            let mut bad = plan.clone();
            bad.tcp_direct_addresses = vec![unsafe_ip.parse().unwrap()];
            let mut req = input(&nodes, &routing);
            req.direct_plan = Some(&bad);
            assert_eq!(build_runtime(req).unwrap_err(), SingBoxError::UnsupportedPolicy);
        }
    }

    #[test]
    fn home_tunnel_compiles_vless_selector_across_all_modes_and_keeps_tcp_permit_for_hy2() {
        use base64::Engine as _;
        let spki = base64::engine::general_purpose::STANDARD.encode([0x11u8; 32]);
        let mut nodes = nodes();
        let hy2 = node::admit_node(
            &serde_yaml_ng::to_value(json!({
                "name": "Fixture Beta · hy2",
                "type": "hysteria2",
                "server": "9.9.9.9",
                "port": 8443,
                "password": "22222222-2222-4222-8222-222222222222",
                "sni": "hy2.example",
                "fingerprint": "ab".repeat(32),
                "certificate-public-key-sha256": spki,
            }))
            .unwrap(),
        )
        .unwrap();
        nodes.push(hy2);

        let routing = CatalogRouting {
            home_tunnel: Some(crate::CatalogHomeTunnel {
                home_exit_id: "exit-1".into(),
                client_uuid: "33333333-3333-4333-8333-333333333333".into(),
                exit_base_names: vec!["Fixture Alpha".into(), "Fixture Beta".into()],
            }),
            ..CatalogRouting::default()
        };
        let make_req = || {
            let mut req = input(&nodes, &routing);
            req.selected = "Fixture Beta · hy2";
            req
        };

        let stable = build_runtime(make_req()).unwrap();
        let three_tier = build_three_tier_runtime(make_req(), "Ethernet 7").unwrap();
        let ai_home = build_ai_home_runtime(make_req(), "Ethernet 7").unwrap();

        assert!(stable.dial_endpoints().contains(&DialEndpoint {
            host: "9.9.9.9".parse().unwrap(),
            port: 8443,
            transport: Transport::Udp,
        }));
        assert!(stable.dial_endpoints().contains(&DialEndpoint {
            host: "9.9.9.9".parse().unwrap(),
            port: 8443,
            transport: Transport::Tcp,
        }));

        for (label, json_str) in [
            ("stable", stable.runtime_json()),
            ("three-tier", three_tier.runtime_json()),
            ("ai-home", ai_home.runtime_json()),
        ] {
            let doc: Value = serde_json::from_str(json_str).unwrap();
            let outbounds = doc["outbounds"].as_array().unwrap();
            assert_eq!(
                crate::three_tier::admit_home_tunnel_outbounds(outbounds, true),
                Ok(true),
                "{label} must satisfy paired homeTunnel outbound contract"
            );
            let exit_sel = outbounds.iter().find(|o| o["tag"] == "Tono-Exit").unwrap();
            assert!(!exit_sel["outbounds"]
                .as_array()
                .unwrap()
                .iter()
                .any(|choice| choice.as_str().is_some_and(|s| s.starts_with(config::HOME_TUNNEL_OUTBOUND_PREFIX))));
            let home_sel = outbounds
                .iter()
                .find(|o| o["tag"] == config::HOME_SOCKS5_OUTBOUND_NAME)
                .unwrap();
            assert_eq!(home_sel["default"], "Tono-Home-Fixture Beta");
            assert_eq!(home_sel["interrupt_exist_connections"], json!(true));
            assert_eq!(
                home_sel["outbounds"],
                json!(["Tono-Home-Fixture Beta", "Tono-Home-Fixture Alpha"])
            );
            let home_beta = outbounds.iter().find(|o| o["tag"] == "Tono-Home-Fixture Beta").unwrap();
            assert_eq!(home_beta["type"], "vless");
            assert_eq!(home_beta["network"], "tcp");
            assert_eq!(home_beta["uuid"], "33333333-3333-4333-8333-333333333333");
            assert!(home_beta.get("detour").is_none());
        }
        assert_eq!(
            crate::three_tier::admit_runtime(&serde_json::from_str(three_tier.runtime_json()).unwrap()),
            Ok(true)
        );
        assert_eq!(
            crate::three_tier::admit_ai_home_runtime(&serde_json::from_str(ai_home.runtime_json()).unwrap()),
            Ok(true)
        );

        // Cross-node VLESS UUID reuse (Fixture Alpha's UUID used on homeTunnel paired only with Fixture Beta).
        let cross_uuid_routing = CatalogRouting {
            home_tunnel: Some(crate::CatalogHomeTunnel {
                home_exit_id: "exit-1".into(),
                client_uuid: nodes[0].uuid.clone(),
                exit_base_names: vec!["Fixture Beta".into()],
            }),
            ..CatalogRouting::default()
        };
        assert_eq!(
            build_runtime(input(&nodes, &cross_uuid_routing)).unwrap_err(),
            SingBoxError::UnsupportedHomeRoute
        );
    }
}
