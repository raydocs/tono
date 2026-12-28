//! Segue's client, driven from connect to connected and back on sing-box plans.
//! Every node, address and secret is a synthetic fixture.

use segue_client::{
    Ack, ApiRequest, ApiResponse, ArmAck, ArmRequest, Client, ClientConfig, ClientError, Clock,
    Core, CredentialError, CredentialKey, CredentialStore, DataPlane, DataPlaneError, DisarmIntent,
    DisarmRequest, Egress, EgressTransport, Event, EventKind, HttpTransport, KernelPlan, Phase,
    Ports, PrepareError, ProbeResult, Protector, ProtectorError, ProtectorEvidence,
    ProtectorStatus, Secret, StateKey, StateStore, StoreError, TransportError,
};
use serde_json::Value;
use std::{cell::RefCell, process::Command, rc::Rc};
use tono_core::{CatalogHomeSocks5, CatalogRouting, config::RuntimePorts, node::admit_node};
use tono_segue_core::{Mode, SingBoxCore, SingBoxInput};

/// The shell's side of the ports. Records what the client asked for.
#[derive(Clone, Default)]
struct Shell {
    armed_digests: Rc<RefCell<Vec<String>>>,
    armed_egress: Rc<RefCell<Vec<Egress>>>,
    disarms: Rc<RefCell<Vec<DisarmIntent>>>,
}

impl HttpTransport for Shell {
    fn send(&self, _: &ApiRequest) -> Result<ApiResponse, TransportError> {
        Err(TransportError::Unavailable)
    }
}

impl CredentialStore for Shell {
    fn get(&self, _: CredentialKey) -> Result<Option<Secret>, CredentialError> {
        Ok(None)
    }
    fn set(&self, _: CredentialKey, _: &Secret) -> Result<(), CredentialError> {
        Ok(())
    }
    fn delete(&self, _: CredentialKey) -> Result<(), CredentialError> {
        Ok(())
    }
}

impl StateStore for Shell {
    fn get(&self, _: StateKey) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(None)
    }
    fn put(&self, _: StateKey, _: &[u8]) -> Result<(), StoreError> {
        Ok(())
    }
    fn delete(&self, _: StateKey) -> Result<(), StoreError> {
        Ok(())
    }
}

impl DataPlane for Shell {
    fn apply(&self, _: &KernelPlan) -> Result<(), DataPlaneError> {
        Ok(())
    }
    fn set_user_enabled(&self, _: bool) -> Result<(), DataPlaneError> {
        Ok(())
    }
    fn probe(&self) -> Result<ProbeResult, DataPlaneError> {
        Ok(ProbeResult::Ready)
    }
    fn disconnect(&self, _: DisarmIntent) -> Result<(), DataPlaneError> {
        Ok(())
    }
    fn release_ordinary(&self) -> Result<(), DataPlaneError> {
        Ok(())
    }
}

impl Protector for Shell {
    fn arm(&self, req: &ArmRequest) -> Result<ArmAck, ProtectorError> {
        self.armed_digests
            .borrow_mut()
            .push(req.manifest_digest.clone());
        *self.armed_egress.borrow_mut() = req.egress.clone();
        Ok(ArmAck {
            generation: req.generation,
            rules_digest: "rules".to_owned(),
        })
    }
    fn disarm(&self, req: &DisarmRequest) -> Result<Ack, ProtectorError> {
        self.disarms.borrow_mut().push(req.intent);
        Ok(Ack {
            generation: req.generation,
        })
    }
    fn status(&self) -> ProtectorStatus {
        ProtectorStatus {
            armed: false,
            generation: 0,
            held: false,
            rules_digest: String::new(),
            evidence: ProtectorEvidence {
                tcp_proof_ms: None,
                dns_readback: false,
            },
            last_error: None,
        }
    }
}

impl Clock for Shell {
    fn now_unix(&self) -> u64 {
        1_800_000_000
    }
    fn monotonic_ms(&self) -> u64 {
        0
    }
}

fn client(shell: &Shell) -> Client<Shell, Shell, Shell, Shell, Shell, Shell> {
    Client::new(
        ClientConfig::default(),
        Ports {
            http: shell.clone(),
            credentials: shell.clone(),
            data_plane: shell.clone(),
            protector: shell.clone(),
            clock: shell.clone(),
            state: shell.clone(),
        },
    )
    .unwrap()
}

fn input(mode: Mode) -> SingBoxInput {
    let reference: Value = serde_json::from_str(include_str!(
        "../../../../../docs/reports/sing-box-evaluation/migration-m0/reference.json"
    ))
    .unwrap();
    let nodes = reference["input"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| admit_node(&serde_yaml_ng::to_value(node).unwrap()).unwrap())
        .collect();
    let mut routing = CatalogRouting::default();
    if mode != Mode::Stable {
        routing.home_socks5 = Some(CatalogHomeSocks5 {
            // The compiler refuses reserved names, so this is the gateway its
            // own tests use, with made-up credentials.
            host: "isp.decodo.com".to_owned(),
            port: 10001,
            username: "fixture-user".to_owned(),
            password: "fixture-password".to_owned(),
        });
    }
    SingBoxInput {
        mode,
        nodes,
        selected: "Fixture Beta".to_owned(),
        routing,
        controller_secret: "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=".to_owned(),
        platform: "windows-amd64-v2",
        ports: RuntimePorts {
            mixed_port: 29190,
            controller_port: 29191,
        },
        fake_ip_slot: 0,
    }
}

fn modes() -> [Mode; 3] {
    let interface = "Ethernet 7".to_owned();
    [
        Mode::Stable,
        Mode::ThreeTier {
            interface: interface.clone(),
        },
        Mode::AiHome { interface },
    ]
}

#[test]
fn segue_client_connects_and_disconnects_on_sing_box_plans() {
    for mode in modes() {
        let shell = Shell::default();
        let mut client = client(&shell);
        let input = input(mode);
        client.connect().unwrap();
        let plan = client.prepare_with(&SingBoxCore, &input).unwrap();

        // The compiler's own document, and the firewall was armed for it.
        let compiled = SingBoxCore.compile(&input).unwrap();
        assert_eq!(plan.config_json, compiled.runtime_json());
        assert_eq!(plan.digest, compiled.runtime_sha256());
        assert!(plan.files.is_empty());
        assert_eq!(*shell.armed_digests.borrow(), [plan.digest]);

        assert_eq!(client.status().phase, Phase::Connecting);
        client
            .push(Event::bare(EventKind::PostureConnected))
            .unwrap();
        client.push(Event::bare(EventKind::ExitEvidence)).unwrap();
        assert_eq!(client.status().phase, Phase::Verifying);
        client
            .push(Event::bare(EventKind::AiRouteEvidence))
            .unwrap();
        assert_eq!(client.status().phase, Phase::Connected);

        client.disconnect(DisarmIntent::UserDisconnect).unwrap();
        assert_eq!(client.status().phase, Phase::Off);
        assert_eq!(*shell.disarms.borrow(), [DisarmIntent::UserDisconnect]);
    }
}

#[test]
fn arming_asks_for_the_selected_node_by_its_own_transport() {
    let mut input = input(Mode::Stable);
    let hysteria2 = serde_json::json!({
        "name": "Fixture Hysteria", "type": "hysteria2", "server": "8.8.4.4", "port": 443,
        "password": "33333333-3333-4333-8333-333333333333", "sni": "gamma.example",
        "fingerprint": "ab".repeat(32),
        "certificate-public-key-sha256": "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
    });
    input
        .nodes
        .push(admit_node(&serde_yaml_ng::to_value(hysteria2).unwrap()).unwrap());
    for (selected, ip, port, transport) in [
        ("Fixture Beta", "9.9.9.9", 8443, EgressTransport::Tcp),
        ("Fixture Hysteria", "8.8.4.4", 443, EgressTransport::Udp),
    ] {
        input.selected = selected.to_owned();
        let shell = Shell::default();
        let mut client = client(&shell);
        client.connect().unwrap();
        client.prepare_with(&SingBoxCore, &input).unwrap();
        let ip = ip.to_owned();
        assert_eq!(
            *shell.armed_egress.borrow(),
            [Egress {
                ip,
                port,
                transport
            }]
        );
    }
}

#[test]
fn a_refused_sing_box_input_never_arms() {
    let shell = Shell::default();
    let mut client = client(&shell);
    let mut input = input(Mode::AiHome {
        interface: "Ethernet 7".to_owned(),
    });
    input.routing = CatalogRouting::default();
    client.connect().unwrap();
    assert_eq!(
        client.prepare_with(&SingBoxCore, &input),
        Err(ClientError::Prepare(PrepareError::Core(
            "TONO_SINGBOX_UNSUPPORTED_POLICY"
        )))
    );
    assert_eq!(client.status().phase, Phase::Off);
    assert!(shell.armed_digests.borrow().is_empty());
}

/// `TONO_SING_BOX=/path/to/sing-box cargo test -p tono-segue-core -- --ignored`
#[test]
#[ignore = "needs a sing-box binary in TONO_SING_BOX"]
fn a_real_sing_box_accepts_every_mode() {
    let binary = std::env::var("TONO_SING_BOX").expect("TONO_SING_BOX names a sing-box binary");
    let dir = std::env::temp_dir().join(format!("tono-segue-core-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for mode in modes() {
        let plan = SingBoxCore.plan(&input(mode.clone())).unwrap();
        let config = dir.join("config.json");
        std::fs::write(&config, plan.config_json).unwrap();
        let check = Command::new(&binary)
            .arg("check")
            .arg("-c")
            .arg(&config)
            .output()
            .unwrap();
        assert!(
            check.status.success(),
            "{mode:?}: {}",
            String::from_utf8_lossy(&check.stderr)
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
