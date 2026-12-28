//! Real sing-box processes and a real packet filter, driven by Segue's client.
//!
//! Client and node each get their own network namespace, joined by one cable.
//! Nothing here touches the host's network: the node addresses exist only
//! inside those namespaces. Needs Linux, root, `ip`, `nft`, `curl`, `python3`
//! and `openssl`:
//!
//! `TONO_SING_BOX=/path/to/sing-box cargo test -p tono-segue-core --test live -- --ignored`
#![cfg(target_os = "linux")]

use segue_client::{
    Ack, ApiRequest, ApiResponse, ArmAck, ArmRequest, Client, ClientConfig, Clock, Core,
    CredentialError, CredentialKey, CredentialStore, DataPlane, DataPlaneError, DisarmIntent,
    DisarmRequest, EgressTransport, Event, EventKind, HttpTransport, KernelPlan, Phase, Ports,
    ProbeResult, Protector, ProtectorError, ProtectorEvidence, ProtectorStatus, Secret, StateKey,
    StateStore, StoreError, TransportError,
};
use serde_json::json;
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    rc::Rc,
    thread::sleep,
    time::{Duration, Instant},
};
use tono_core::{CatalogHomeSocks5, CatalogRouting, config::RuntimePorts, node::admit_node};
use tono_segue_core::{Mode, SingBoxCore, SingBoxInput};

/// The compiler refuses documentation ranges for a node, so these are the
/// public addresses its own fixtures use. They never leave the namespaces.
const NODE: &str = "9.9.9.9";
const CLIENT: &str = "192.0.2.2";
/// The residential gateway behind the node, for AI Home.
const HOME: &str = "8.8.4.4";
/// An address in the assistant range AI Home pins to the residential gateway.
const ASSISTANT: &str = "160.79.104.10";
const SITE: &str = "198.51.100.80";
const REALITY: &str = "Fixture Reality";
const HYSTERIA2: &str = "Fixture Hysteria";
const CONTROLLER_SECRET: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
const REALITY_UUID: &str = "11111111-1111-4111-8111-111111111111";
const HYSTERIA2_UUID: &str = "22222222-2222-4222-8222-222222222222";

/// Answers HTTP on 80 and UDP on 4000 with the address it was reached from.
const SITE_SERVER: &str = r#"
import http.server, socket, threading
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = self.client_address[0].encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *args):
        pass
def echo(address):
    udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    udp.bind((address, 4000))
    while True:
        _, peer = udp.recvfrom(2048)
        udp.sendto(peer[0].encode(), peer)
for address in ("SITE", "ASSISTANT"):
    threading.Thread(target=echo, args=(address,), daemon=True).start()
http.server.ThreadingHTTPServer(("0.0.0.0", 80), Handler).serve_forever()
"#;

const UDP_CLIENT: &str = r#"
import socket, sys
udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
udp.settimeout(3)
udp.sendto(b"?", (sys.argv[1], 4000))
print(udp.recvfrom(64)[0].decode(), end="")
"#;

/// A child that never outlives the test.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A network namespace (and a mount namespace, for its own resolv.conf),
/// alive as long as the process holding it.
struct Namespace(Running);

impl Namespace {
    fn new(resolv: &Path) -> Self {
        let child = Command::new("unshare")
            .args(["--net", "--mount", "sh", "-c"])
            .arg("mount --bind \"$0\" /etc/resolv.conf && echo ready && exec sleep 600")
            .arg(resolv)
            .stdout(Stdio::piped())
            .spawn()
            .expect("unshare");
        let mut namespace = Self(Running(child));
        let mut ready = [0; 6];
        std::io::Read::read_exact(namespace.0.0.stdout.as_mut().unwrap(), &mut ready)
            .expect("a namespace needs root");
        namespace.run("ip", &["link", "set", "lo", "up"]);
        namespace
    }

    fn pid(&self) -> String {
        self.0.0.id().to_string()
    }

    fn command(&self, program: &str, args: &[&str]) -> Command {
        let mut command = Command::new("nsenter");
        command
            .args(["--net", "--mount", "--target", &self.pid(), program])
            .args(args)
            // Everything stays inside: no inherited proxy.
            .env_remove("http_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("all_proxy")
            .env_remove("ALL_PROXY");
        command
    }

    fn output(&self, program: &str, args: &[&str]) -> Output {
        self.command(program, args).output().unwrap()
    }

    fn run(&self, program: &str, args: &[&str]) {
        let output = self.output(program, args);
        assert!(
            output.status.success(),
            "{program} {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn spawn(&self, log: &Path, program: &str, args: &[&str]) -> Running {
        let log = std::fs::File::create(log).unwrap();
        Running(
            self.command(program, args)
                .stdin(Stdio::null())
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .unwrap(),
        )
    }
}

/// The address the site saw a request from, or `None` if none got through.
fn http_from(client: &Namespace, host: &str) -> Option<String> {
    let url = format!("http://{host}/");
    let output = client.output("curl", &["-sS", "--max-time", "3", &url]);
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).unwrap())
}

fn udp_from(client: &Namespace, host: &str) -> Option<String> {
    let output = client.output("python3", &["-c", UDP_CLIENT, host]);
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).unwrap())
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        sleep(Duration::from_millis(100));
    }
}

fn sing_box() -> String {
    std::env::var("TONO_SING_BOX").expect("TONO_SING_BOX names a sing-box binary")
}

fn stdout(command: &mut Command) -> Vec<u8> {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{command:?}");
    output.stdout
}

struct Lab {
    client: Namespace,
    dir: PathBuf,
    input: SingBoxInput,
    /// What to fetch through the tunnel, and where it must appear to come from.
    probe: (&'static str, &'static str),
    _server: Namespace,
    _processes: Vec<Running>,
}

impl Lab {
    fn new(name: &str, selected: &str, mode: Mode) -> Self {
        let dir = std::env::temp_dir().join(format!("tono-live-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = |file: &str| dir.join(file).to_str().unwrap().to_owned();

        std::fs::write(path("resolv.conf"), "nameserver 198.18.0.2\n").unwrap();
        let client = Namespace::new(&dir.join("resolv.conf"));
        let server = Namespace::new(&dir.join("resolv.conf"));
        let cable = [
            "link", "add", "eth-c", "type", "veth", "peer", "name", "eth-s",
        ];
        client.run("ip", &cable);
        client.run("ip", &["link", "set", "eth-s", "netns", &server.pid()]);
        client.run(
            "ip",
            &["addr", "add", &format!("{CLIENT}/24"), "dev", "eth-c"],
        );
        client.run("ip", &["link", "set", "eth-c", "up"]);
        for address in [
            "192.0.2.1/24",
            &format!("{NODE}/32"),
            &format!("{HOME}/32"),
            &format!("{ASSISTANT}/32"),
            &format!("{SITE}/32"),
        ] {
            server.run("ip", &["addr", "add", address, "dev", "eth-s"]);
        }
        server.run("ip", &["link", "set", "eth-s", "up"]);
        client.run("ip", &["route", "add", "default", "via", "192.0.2.1"]);

        // Fresh keys on every run; none is worth keeping.
        let keys = stdout(Command::new(sing_box()).args(["generate", "reality-keypair"]));
        let keys = String::from_utf8(keys).unwrap();
        let key = |label: &str| {
            let line = keys.lines().find_map(|line| line.strip_prefix(label));
            line.unwrap().trim().to_owned()
        };
        stdout(Command::new("openssl").args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-days",
            "2",
            "-subj",
            "/CN=node.example",
            "-addext",
            "subjectAltName=DNS:node.example",
            "-keyout",
            &path("key.pem"),
            "-out",
            &path("cert.pem"),
        ]));
        let spki = stdout(
            Command::new("sh")
                .arg("-c")
                .arg(
                    "openssl x509 -in \"$0\" -pubkey -noout | openssl pkey -pubin -outform der \
             | openssl dgst -sha256 -binary | openssl base64",
                )
                .arg(path("cert.pem")),
        );
        let spki = String::from_utf8(spki).unwrap().trim().to_owned();
        let fingerprint = stdout(
            Command::new("openssl")
                .args(["x509", "-noout", "-fingerprint", "-sha256", "-in"])
                .arg(path("cert.pem")),
        );
        let fingerprint = String::from_utf8(fingerprint).unwrap();
        let (_, fingerprint) = fingerprint.trim().split_once('=').unwrap();

        let node = json!({
            "log": {"level": "debug"},
            "dns": {"servers": [{"type": "hosts", "tag": "hosts", "predefined": {"site.example": SITE}}]},
            "inbounds": [
                {"type": "vless", "listen": NODE, "listen_port": 443,
                 "users": [{"uuid": REALITY_UUID, "flow": "xtls-rprx-vision"}],
                 "tls": {"enabled": true, "server_name": "node.example", "reality": {
                     "enabled": true, "private_key": key("PrivateKey:"), "short_id": ["a1b2"],
                     "handshake": {"server": "127.0.0.1", "server_port": 4433}}}},
                {"type": "hysteria2", "listen": NODE, "listen_port": 443,
                 "users": [{"password": HYSTERIA2_UUID}],
                 "tls": {"enabled": true, "alpn": ["h3"], "certificate_path": path("cert.pem"),
                         "key_path": path("key.pem")}},
                {"type": "socks", "tag": "home", "listen": HOME, "listen_port": 10001,
                 "users": [{"username": "fixture-user", "password": "fixture-password"}]},
                // Reality borrows its handshake from a real TLS 1.3 server.
                {"type": "http", "listen": "127.0.0.1", "listen_port": 4433,
                 "tls": {"enabled": true, "min_version": "1.3", "certificate_path": path("cert.pem"),
                         "key_path": path("key.pem")}}
            ],
            "outbounds": [{"type": "direct", "tag": "out", "inet4_bind_address": NODE,
                           "domain_resolver": "hosts"},
                          {"type": "direct", "tag": "home-out", "inet4_bind_address": HOME,
                           "domain_resolver": "hosts"}],
            "route": {"rules": [{"inbound": ["home"], "outbound": "home-out"}], "final": "out"}
        });
        std::fs::write(path("node.json"), node.to_string()).unwrap();
        let processes = vec![
            server.spawn(
                &dir.join("site.log"),
                "python3",
                &[
                    "-c",
                    &SITE_SERVER
                        .replace("SITE", SITE)
                        .replace("ASSISTANT", ASSISTANT),
                ],
            ),
            server.spawn(
                &dir.join("node.log"),
                &sing_box(),
                &["run", "-c", &path("node.json")],
            ),
        ];
        wait_for("the site answers a direct request", || {
            http_from(&client, SITE).as_deref() == Some(CLIENT)
        });

        let nodes = [
            json!({"name": REALITY, "type": "vless", "server": NODE, "port": 443,
                   "uuid": REALITY_UUID, "tls": true, "network": "tcp",
                   "servername": "node.example", "client-fingerprint": "chrome",
                   "flow": "xtls-rprx-vision",
                   "reality-opts": {"public-key": key("PublicKey:"), "short-id": "a1b2"}}),
            json!({"name": HYSTERIA2, "type": "hysteria2", "server": NODE, "port": 443,
                   "password": HYSTERIA2_UUID, "sni": "node.example", "fingerprint": fingerprint,
                   "certificate-public-key-sha256": spki}),
        ];
        let probe = match mode {
            Mode::AiHome { .. } | Mode::ThreeTier { .. } => (ASSISTANT, HOME),
            Mode::Stable => ("site.example", NODE),
        };
        let mut routing = CatalogRouting::default();
        if mode != Mode::Stable {
            routing.home_socks5 = Some(CatalogHomeSocks5 {
                host: HOME.to_owned(),
                port: 10001,
                username: "fixture-user".to_owned(),
                password: "fixture-password".to_owned(),
            });
        }
        let input = SingBoxInput {
            mode,
            nodes: nodes
                .iter()
                .map(|node| admit_node(&serde_yaml_ng::to_value(node).unwrap()).unwrap())
                .collect(),
            selected: selected.to_owned(),
            routing,
            controller_secret: CONTROLLER_SECRET.to_owned(),
            platform: "windows-amd64-v2",
            ports: RuntimePorts {
                mixed_port: 29190,
                controller_port: 29191,
            },
            fake_ip_slot: 0,
        };
        Self {
            client,
            dir,
            input,
            probe,
            _server: server,
            _processes: processes,
        }
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("logs kept in {}", self.dir.display());
        } else {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// The shell a product would write: sing-box is the data plane, nftables the
/// protector.
#[derive(Clone)]
struct Shell<'a> {
    lab: &'a Lab,
    core: Rc<RefCell<Option<Running>>>,
    /// Permit every endpoint as TCP, as an arm request without a transport
    /// was read.
    tcp_only: bool,
    armed: Rc<Cell<bool>>,
}

impl<'a> Shell<'a> {
    fn new(lab: &'a Lab) -> Self {
        Self {
            lab,
            core: Rc::default(),
            tcp_only: false,
            armed: Rc::default(),
        }
    }

    fn client(&self) -> Client<Self, Self, Self, Self, Self, Self> {
        Client::new(
            ClientConfig::default(),
            Ports {
                http: self.clone(),
                credentials: self.clone(),
                data_plane: self.clone(),
                protector: self.clone(),
                clock: self.clone(),
                state: self.clone(),
            },
        )
        .unwrap()
    }

    /// One user connect, up to the point where only evidence is missing.
    fn start(&self, client: &mut Client<Self, Self, Self, Self, Self, Self>) {
        self.apply(&SingBoxCore.plan(&self.lab.input).unwrap())
            .unwrap();
        client.connect().unwrap();
        if client.status().phase == Phase::Preparing {
            client.prepare_with(&SingBoxCore, &self.lab.input).unwrap();
        }
        assert_eq!(client.status().phase, Phase::Connecting);
        assert!(self.armed.get() && self.core.borrow().is_some());
    }

    /// Hand the client evidence measured through the tunnel.
    fn verify(&self, client: &mut Client<Self, Self, Self, Self, Self, Self>) {
        let (host, exit) = self.lab.probe;
        wait_for("traffic leaves from the right exit", || {
            http_from(&self.lab.client, host).as_deref() == Some(exit)
        });
        for evidence in [
            EventKind::PostureConnected,
            EventKind::ExitEvidence,
            EventKind::AiRouteEvidence,
        ] {
            client.push(Event::bare(evidence)).unwrap();
        }
        assert_eq!(client.status().phase, Phase::Connected);
    }
}

impl DataPlane for Shell<'_> {
    fn apply(&self, plan: &KernelPlan) -> Result<(), DataPlaneError> {
        std::fs::write(self.lab.dir.join("client.json"), &plan.config_json).unwrap();
        Ok(())
    }
    fn set_user_enabled(&self, enabled: bool) -> Result<(), DataPlaneError> {
        let mut core = self.core.borrow_mut();
        *core = None;
        if enabled {
            // The filter is up before the core sends its first packet.
            assert!(self.armed.get());
            let config = self.lab.dir.join("client.json");
            *core = Some(self.lab.client.spawn(
                &self.lab.dir.join("client.log"),
                &sing_box(),
                &["run", "-c", config.to_str().unwrap()],
            ));
        }
        Ok(())
    }
    fn probe(&self) -> Result<ProbeResult, DataPlaneError> {
        Ok(ProbeResult::Ready)
    }
    fn disconnect(&self, _: DisarmIntent) -> Result<(), DataPlaneError> {
        self.set_user_enabled(false)
    }
    fn release_ordinary(&self) -> Result<(), DataPlaneError> {
        Ok(())
    }
}

impl Protector for Shell<'_> {
    fn arm(&self, req: &ArmRequest) -> Result<ArmAck, ProtectorError> {
        let mut rules = String::from(
            "add table inet segue\n\
             flush table inet segue\n\
             add chain inet segue out { type filter hook output priority 0; policy drop; }\n\
             add rule inet segue out oifname { \"lo\", \"Tono\" } accept\n",
        );
        for endpoint in &req.egress {
            let protocol = match endpoint.transport {
                EgressTransport::Udp if !self.tcp_only => "udp",
                _ => "tcp",
            };
            let (ip, port) = (&endpoint.ip, endpoint.port);
            rules +=
                &format!("add rule inet segue out ip daddr {ip} {protocol} dport {port} accept\n");
        }
        let file = self.lab.dir.join("rules.nft");
        std::fs::write(&file, rules).unwrap();
        self.lab.client.run("nft", &["-f", file.to_str().unwrap()]);
        self.armed.set(true);
        Ok(ArmAck {
            generation: req.generation,
            rules_digest: "rules".to_owned(),
        })
    }
    fn disarm(&self, req: &DisarmRequest) -> Result<Ack, ProtectorError> {
        assert!(
            self.core.borrow().is_none(),
            "the core stops before the filter goes"
        );
        self.lab
            .client
            .run("nft", &["delete", "table", "inet", "segue"]);
        self.armed.set(false);
        Ok(Ack {
            generation: req.generation,
        })
    }
    fn status(&self) -> ProtectorStatus {
        ProtectorStatus {
            armed: self.armed.get(),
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

impl HttpTransport for Shell<'_> {
    fn send(&self, _: &ApiRequest) -> Result<ApiResponse, TransportError> {
        Err(TransportError::Unavailable)
    }
}

impl CredentialStore for Shell<'_> {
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

impl StateStore for Shell<'_> {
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

impl Clock for Shell<'_> {
    fn now_unix(&self) -> u64 {
        1_800_000_000
    }
    fn monotonic_ms(&self) -> u64 {
        0
    }
}

/// Connect, lose the core, recover, disconnect, connect again, disconnect.
fn full_session(name: &str, selected: &str, mode: Mode, udp: Option<&str>) {
    let lab = Lab::new(name, selected, mode);
    let shell = Shell::new(&lab);
    let mut client = shell.client();

    shell.start(&mut client);
    shell.verify(&mut client);
    assert_eq!(udp_from(&lab.client, lab.probe.0).as_deref(), udp);

    // The core dies. The client keeps the filter, so nothing goes out bare.
    *shell.core.borrow_mut() = None;
    client.push(Event::bare(EventKind::CarrierLost)).unwrap();
    assert_eq!(client.status().phase, Phase::ProtectedOffline);
    assert!(shell.armed.get());
    for address in [SITE, ASSISTANT] {
        assert_eq!(http_from(&lab.client, address), None);
    }

    client.push(Event::bare(EventKind::ProbeOk)).unwrap();
    shell.verify(&mut client);

    let disconnect = |client: &mut Client<_, _, _, _, _, _>| {
        client.disconnect(DisarmIntent::UserDisconnect).unwrap();
        assert_eq!(client.status().phase, Phase::Off);
        assert!(!shell.armed.get());
        // The machine is back on its own network.
        assert_eq!(http_from(&lab.client, SITE).as_deref(), Some(CLIENT));
    };
    disconnect(&mut client);
    let first = client.status().generation;
    shell.start(&mut client);
    shell.verify(&mut client);
    assert!(client.status().generation > first);
    disconnect(&mut client);
}

#[test]
#[ignore = "needs root and a sing-box binary in TONO_SING_BOX"]
fn a_reality_node_connects_recovers_and_reconnects() {
    // Reality carries TCP only; the graph refuses UDP rather than leak it.
    full_session("reality", REALITY, Mode::Stable, None);
}

#[test]
#[ignore = "needs root and a sing-box binary in TONO_SING_BOX"]
fn a_hysteria2_node_connects_recovers_and_reconnects() {
    full_session("hysteria2", HYSTERIA2, Mode::Stable, Some(NODE));
}

/// Only the assistant route is checked. DIRECT needs a filter that knows the
/// core's process, which this one does not.
#[test]
#[ignore = "needs root and a sing-box binary in TONO_SING_BOX"]
fn ai_home_reaches_the_assistant_through_the_residential_gateway() {
    let mode = Mode::AiHome {
        interface: "eth-c".to_owned(),
    };
    // Assistant UDP is refused, so it cannot show the node's address.
    full_session("ai-home", HYSTERIA2, mode, None);
}

#[test]
#[ignore = "needs root and a sing-box binary in TONO_SING_BOX"]
fn hysteria2_is_unreachable_when_the_filter_reads_every_endpoint_as_tcp() {
    let lab = Lab::new("tcp-only", HYSTERIA2, Mode::Stable);
    let mut shell = Shell::new(&lab);
    shell.tcp_only = true;
    let mut client = shell.client();
    shell.start(&mut client);
    wait_for("the core is up", || {
        lab.client
            .output("ip", &["link", "show", "Tono"])
            .status
            .success()
    });
    for _ in 0..3 {
        assert_eq!(http_from(&lab.client, "site.example"), None);
    }
}
