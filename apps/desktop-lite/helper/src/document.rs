//! The document the unprivileged app sends, before root or LocalSystem runs
//! it. The routes, DNS and outbounds must be `tono-core`'s compiled AI Home
//! contract. What decides files, ports and interfaces is written here.

use std::net::SocketAddr;

use segue_helper::RefusalCode;
use segue_service::bundle::{Refusal, refuse, write_atomic};
use segue_service::paths::Paths;
use segue_service::protocol::InstallBundle;
use serde_json::{Value, json};
use tono_core::three_tier::admit_ai_home_runtime;

use crate::platform::{DNS_LISTEN, TUNNEL};

const MAX_BYTES: usize = 2 * 1024 * 1024;

/// What goes to disk: the document, and where its control API answers.
#[derive(Debug)]
struct Admitted {
    document: String,
    control: String,
}

pub fn install(paths: &Paths, bundle: &InstallBundle, _now: u64) -> Result<(), Refusal> {
    let admitted = admit(&bundle.kernel_config_json)
        .map_err(|why| refuse(RefusalCode::BundleKernelConfigInvalid, why))?;
    let write = || {
        std::fs::create_dir_all(paths.config_dir())?;
        std::fs::create_dir_all(paths.kernel_state_dir())?;
        write_atomic(&paths.kernel_config(), &admitted.document)?;
        write_atomic(&paths.control_token(), &admitted.control)
    };
    write().map_err(|_| refuse(RefusalCode::BundleWriteFailed, "could not write the bundle"))
}

fn admit(text: &str) -> Result<Admitted, &'static str> {
    if text.len() > MAX_BYTES {
        return Err("too large");
    }
    let mut document: Value = serde_json::from_str(text).map_err(|_| "not JSON")?;
    if admit_ai_home_runtime(&document) != Ok(true) {
        return Err("not the compiled AI Home contract");
    }
    if !document["outbounds"]
        .as_array()
        .is_some_and(|all| all.iter().all(plain))
    {
        return Err("an outbound reads a file or skips a certificate check");
    }
    let api = &document["experimental"]["clash_api"];
    let addr = api["external_controller"]
        .as_str()
        .and_then(|a| a.parse::<SocketAddr>().ok())
        .filter(|a| a.ip().is_loopback() && a.port() != 0)
        .ok_or("control address")?;
    let secret = api["secret"]
        .as_str()
        .filter(|s| s.len() >= 43 && s.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or("control secret")?
        .to_owned();
    let exclude = document["inbounds"][0]["route_exclude_address"].clone();
    let hosts = exclude.as_array().ok_or("excluded addresses")?;
    if hosts.is_empty()
        || hosts.len() > 4
        || !hosts
            .iter()
            .all(|h| h.as_str().is_some_and(|h| h.ends_with("/32")))
    {
        return Err("excluded addresses");
    }
    let route = document["route"].take();
    let mut dns = document["dns"].take();
    // An expired name is answered at once and refreshed behind. Otherwise each
    // expiry waits for a lookup through the gateway, and when the route is
    // dead that wait is no connection `control` could see going unanswered.
    dns["optimistic"] = json!({"enabled": true, "timeout": "1h"});
    let mut outbounds = document["outbounds"].take();
    keep_alive(&mut outbounds);
    let document = json!({
        "log": {"level": "warn"},
        "dns": dns,
        "inbounds": [
            {"type": "tun", "tag": "Tono-TUN", "interface_name": TUNNEL,
             "address": ["198.18.0.1/30"], "dns_address": ["198.18.0.2"], "dns_mode": "disabled",
             "auto_route": true, "strict_route": false, "mtu": 1500, "multi_queue": false,
             "route_exclude_address": exclude},
            {"type": "direct", "tag": "Tono-DNS",
             "listen": DNS_LISTEN.0, "listen_port": DNS_LISTEN.1},
        ],
        "outbounds": outbounds,
        "route": route,
        "experimental": {
            "cache_file": {"enabled": false},
            "clash_api": {"external_controller": addr.to_string(), "secret": secret,
                          "default_mode": "rule"},
        },
    });
    Ok(Admitted {
        document: document.to_string(),
        control: json!({"addr": addr.to_string(), "token": secret}).to_string(),
    })
}

/// sing-box asks an idle TCP connection for life after 5 minutes. Home routers
/// and carriers forget one sooner, and it then dies without a word. A value
/// that `tono-core` compiled wins.
fn keep_alive(outbounds: &mut Value) {
    let nodes = outbounds.as_array_mut().into_iter().flatten();
    for node in nodes.filter(|node| node["type"] == "vless") {
        for field in ["tcp_keep_alive", "tcp_keep_alive_interval"] {
            if node.get(field).is_none() {
                node[field] = json!("45s");
            }
        }
    }
}

/// No outbound names a file on this machine or turns verification off.
fn plain(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().all(|(key, value)| {
            !key.ends_with("_path")
                && !(key == "insecure" && value != &json!(false))
                && plain(value)
        }),
        Value::Array(items) => items.iter().all(plain),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tono_core::node::admit_node;
    use tono_core::sing_box::{RuntimeInput, build_ai_home_runtime};
    use tono_core::{CatalogHomeSocks5, CatalogRouting, config::RuntimePorts};

    fn compiled() -> Value {
        let reference: Value = serde_json::from_str(include_str!(
            "../../../../docs/reports/sing-box-evaluation/migration-m0/reference.json"
        ))
        .unwrap();
        let hy2 = json!({"name": "Fixture Beta · hy2", "type": "hysteria2",
            "server": "8.8.8.8", "port": 8443, "sni": "node.example",
            "password": "11111111-1111-4111-8111-111111111111",
            "fingerprint": "ab".repeat(32),
            "certificate-public-key-sha256": format!("{}=", "A".repeat(43))});
        let nodes: Vec<_> = reference["input"]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .chain([&hy2])
            .map(|n| admit_node(&serde_yaml_ng::to_value(n).unwrap()).unwrap())
            .collect();
        let routing = CatalogRouting {
            home_socks5: Some(CatalogHomeSocks5 {
                host: "203.0.113.60".into(),
                port: 11080,
                username: "fixture-user".into(),
                password: "fixture-password".into(),
            }),
            ..CatalogRouting::default()
        };
        let runtime = build_ai_home_runtime(
            RuntimeInput {
                nodes: &nodes,
                selected: "Fixture Beta",
                controller_secret: "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
                direct_plan: None,
                routing: &routing,
                platform: "windows-amd64-v2",
                ports: RuntimePorts {
                    mixed_port: 0,
                    controller_port: 29191,
                },
                required_capabilities: &[],
                home_process_names: &[],
                home_process_path_regexes: &[],
                direct_process_names: &[],
                fake_ip_slot: 0,
            },
            "Ethernet 7",
        )
        .unwrap();
        serde_json::from_str(runtime.runtime_json()).unwrap()
    }

    #[test]
    fn the_compiled_contract_is_admitted_with_our_own_listeners() {
        let admitted = admit(&compiled().to_string()).unwrap();
        let document: Value = serde_json::from_str(&admitted.document).unwrap();
        assert_eq!(document["inbounds"][1]["listen"], DNS_LISTEN.0);
        assert_eq!(document["route"], compiled()["route"]);
        let mut dns = compiled()["dns"].take();
        dns["optimistic"] = json!({"enabled": true, "timeout": "1h"});
        assert_eq!(document["dns"], dns);
        assert!(admitted.control.contains("127.0.0.1:29191"));
    }

    /// The app is not trusted: every field that reaches the core with
    /// privileges is either checked or replaced.
    #[test]
    fn a_changed_document_is_refused_or_loses_the_change() {
        type Edit = fn(&mut Value);
        let refused: [(&str, Edit); 6] = [
            ("other route", |d| d["route"]["final"] = json!("Tono-Exit")),
            ("other resolver", |d| d["dns"]["final"] = json!("Tono-DoH")),
            ("reads a file", |d| {
                d["outbounds"][0]["tls"]["certificate_path"] = json!("/etc/shadow");
            }),
            ("no verification", |d| {
                d["outbounds"][0]["tls"]["insecure"] = json!(true)
            }),
            ("open control", |d| {
                d["experimental"]["clash_api"]["external_controller"] = json!("0.0.0.0:29191");
            }),
            ("everything excluded", |d| {
                d["inbounds"][0]["route_exclude_address"] = json!(["0.0.0.0/0"]);
            }),
        ];
        for (what, edit) in refused {
            let mut document = compiled();
            edit(&mut document);
            assert!(admit(&document.to_string()).is_err(), "{what}");
        }
        let mut document = compiled();
        document["log"]["output"] = json!("/etc/hosts");
        document["experimental"]["clash_api"]["external_ui"] = json!("/tmp/ui");
        document["services"] = json!([{"type": "ssm-api"}]);
        let written = admit(&document.to_string()).unwrap().document;
        for gone in ["/etc/hosts", "/tmp/ui", "ssm-api"] {
            assert!(!written.contains(gone), "{gone}");
        }
    }

    #[test]
    fn only_tcp_nodes_are_kept_alive_and_a_compiled_value_wins() {
        let mut document = compiled();
        let at = |d: &Value, kind: &str| {
            let all = d["outbounds"].as_array().unwrap();
            all.iter().position(|o| o["type"] == kind).unwrap()
        };
        let vless = at(&document, "vless");
        document["outbounds"][vless]["tcp_keep_alive_interval"] = json!("15s");
        let written = admit(&document.to_string()).unwrap().document;
        let written: Value = serde_json::from_str(&written).unwrap();
        assert_eq!(written["outbounds"][vless]["tcp_keep_alive"], "45s");
        assert_eq!(
            written["outbounds"][vless]["tcp_keep_alive_interval"],
            "15s"
        );
        for node in written["outbounds"].as_array().unwrap() {
            assert_eq!(
                node.get("tcp_keep_alive").is_some(),
                node["type"] == "vless"
            );
        }
    }

    /// Both routes of a node: the app may name either one as the exit.
    #[test]
    fn a_hysteria_route_is_admitted_and_never_unchecked() {
        let mut document = compiled();
        let hy2 = |d: &Value| {
            d["outbounds"]
                .as_array()
                .unwrap()
                .iter()
                .position(|o| o["type"] == "hysteria2")
        };
        let at = hy2(&document).expect("the reference has a Hysteria 2 node");
        let tag = document["outbounds"][at]["tag"].clone();
        let exit = document["outbounds"]
            .as_array()
            .unwrap()
            .iter()
            .position(|o| o["tag"] == "Tono-Exit")
            .unwrap();
        document["outbounds"][exit]["default"] = tag;
        let admitted = admit(&document.to_string()).unwrap();
        let written: Value = serde_json::from_str(&admitted.document).unwrap();
        let tls = &written["outbounds"][at]["tls"];
        assert!(tls["certificate_public_key_sha256"].is_array());
        document["outbounds"][at]["tls"]["insecure"] = json!(true);
        assert!(admit(&document.to_string()).is_err());
    }
}
