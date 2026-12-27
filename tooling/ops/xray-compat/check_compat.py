#!/usr/bin/env python3
"""Can the clients customers run today use an exit on this Xray version?

Starts the given Xray on loopback with the configuration Tono really deploys
(exit_metering_config.py), connects each sing-box core through Reality + Vision
and downloads through it. It also proves that the exit still behaves: usage is
counted per account, a customer cannot reach the management API, and the exit
agent can install a residential outbound.

    check_compat.py --xray ./xray --sing-box v1.15.0-alpha.13=./sing-box [...]

Exit 0: every check passed. Exit 1: at least one failed; do not roll this out.
Only loopback is used. Nothing here contacts a real exit.
"""
from __future__ import annotations

import argparse
import contextlib
import http.server
import importlib.util
import json
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]
SERVER_NAME = "reality.test"
SHORT_ID = "0123456789abcdef"
ACCOUNT = "11111111-2222-4333-8444-555555555555"
BODY = bytes(4 * 1024 * 1024)


def load(name: str, path: str):
    spec = importlib.util.spec_from_file_location(name, REPO / path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def wait_port(port: int, process: subprocess.Popen) -> None:
    for _ in range(100):
        if process.poll() is not None:
            raise RuntimeError(f"process exited {process.returncode} before listening")
        with contextlib.suppress(OSError), socket.create_connection(("127.0.0.1", port), 1):
            return
        time.sleep(0.1)
    raise RuntimeError(f"nothing listened on {port}")


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self) -> None:
        self.send_response(200)
        self.send_header("Content-Length", str(len(BODY)))
        self.end_headers()
        self.wfile.write(BODY)

    def log_message(self, *_args) -> None:
        pass


def serve_front(work: Path) -> int:
    """The TLS 1.3 site Reality borrows its handshake from."""
    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
         "-keyout", work / "key.pem", "-out", work / "cert.pem",
         "-subj", f"/CN={SERVER_NAME}", "-addext", f"subjectAltName=DNS:{SERVER_NAME}"],
        check=True, capture_output=True,
    )
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.minimum_version = ssl.TLSVersion.TLSv1_3
    context.set_alpn_protocols(["h2", "http/1.1"])
    context.load_cert_chain(work / "cert.pem", work / "key.pem")
    listener = socket.create_server(("127.0.0.1", 0), backlog=64)

    def one(raw: socket.socket) -> None:
        with contextlib.suppress(OSError), context.wrap_socket(raw, server_side=True) as tls:
            tls.recv(4096)

    def accept() -> None:
        while True:
            raw, _ = listener.accept()
            threading.Thread(target=one, args=(raw,), daemon=True).start()

    threading.Thread(target=accept, daemon=True).start()
    return listener.getsockname()[1]


def exit_config(metering, front: int, port: int, api: int, private_key: str) -> dict:
    metering.API_PORT = api
    return metering.with_node_home({
        "log": {"loglevel": "warning"},
        "inbounds": [{
            "tag": "tono-vless", "listen": "127.0.0.1", "port": port, "protocol": "vless",
            "settings": {"clients": [{"id": ACCOUNT, "flow": "xtls-rprx-vision", "email": "u:42"}],
                         "decryption": "none"},
            "streamSettings": {"network": "raw", "security": "reality", "realitySettings": {
                "target": f"127.0.0.1:{front}", "serverNames": [SERVER_NAME],
                "privateKey": private_key, "shortIds": [SHORT_ID]}},
        }],
        "outbounds": [{"protocol": "freedom"}],
    })


def allow_echo(config: dict, echo: int) -> dict:
    """Let the harness's own loopback download through; everything else stays guarded."""
    config = json.loads(json.dumps(config))
    config["outbounds"][0]["settings"] = {
        "finalRules": [{"action": "allow", "ip": ["127.0.0.1/32"]}],
    }
    config["routing"]["rules"].insert(1, {
        "type": "field", "ip": ["127.0.0.1/32"], "port": str(echo), "outboundTag": "direct"})
    return config


def client_config(listen: int, port: int, public_key: str) -> dict:
    return {
        "log": {"level": "error"},
        "inbounds": [{"type": "mixed", "listen": "127.0.0.1", "listen_port": listen}],
        "outbounds": [{
            "type": "vless", "server": "127.0.0.1", "server_port": port, "uuid": ACCOUNT,
            "flow": "xtls-rprx-vision",
            "tls": {"enabled": True, "server_name": SERVER_NAME,
                    "utls": {"enabled": True, "fingerprint": "chrome"},
                    "reality": {"enabled": True, "public_key": public_key, "short_id": SHORT_ID}},
        }],
    }


def fetch(proxy: int, target: int, timeout: float = 10) -> int:
    """Bytes read through the client's HTTP proxy; 0 when the exit refuses."""
    request = f"GET http://127.0.0.1:{target}/ HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    received = b""
    with contextlib.suppress(OSError):
        with socket.create_connection(("127.0.0.1", proxy), timeout) as connection:
            connection.settimeout(timeout)
            connection.sendall(request.encode())
            while chunk := connection.recv(65536):
                received += chunk
    head, _, body = received.partition(b"\r\n\r\n")
    return len(body) if b" 200 " in head.split(b"\r\n")[0] else 0


def reaches_api(proxy: int, host: str, api: int) -> bool:
    """Whether a customer can open the management API: it answers HTTP/2 with SETTINGS."""
    with contextlib.suppress(OSError):
        with socket.create_connection(("127.0.0.1", proxy), 5) as connection:
            connection.settimeout(5)
            connection.sendall(f"CONNECT {host}:{api} HTTP/1.1\r\nHost: x\r\n\r\n".encode())
            answer = b""
            while b"\r\n\r\n" not in answer:
                chunk = connection.recv(4096)
                if not chunk:
                    return False
                answer += chunk
            connection.sendall(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n" + bytes([0, 0, 0, 4, 0, 0, 0, 0, 0]))
            return bool(connection.recv(9))
    return False


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--xray", required=True, type=Path)
    parser.add_argument("--sing-box", required=True, action="append", metavar="NAME=PATH")
    args = parser.parse_args()
    xray = args.xray.resolve()
    metering = load("exit_metering_config", "tooling/scripts/remote/exit_metering_config.py")
    agent = load("exit_agent", "services/exit-agent/reconcile_and_report.py")
    results: list[tuple[str, bool, str]] = []
    processes: list[subprocess.Popen] = []

    with tempfile.TemporaryDirectory() as raw:
        work = Path(raw)
        try:
            keys = subprocess.run([xray, "x25519"], check=True, capture_output=True, text=True).stdout
            private_key = keys.split("PrivateKey:")[1].split()[0]
            public_key = keys.split("(PublicKey):")[1].split()[0]
            front, port, api = serve_front(work), free_port(), free_port()
            web = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
            threading.Thread(target=web.serve_forever, daemon=True).start()
            echo = web.server_address[1]

            deployed = exit_config(metering, front, port, api, private_key)
            path = work / "exit.json"
            path.write_text(json.dumps(deployed))
            tested = subprocess.run([xray, "run", "-test", "-config", path], capture_output=True, text=True)
            output = (tested.stdout + tested.stderr).strip().splitlines()
            results.append(("Xray accepts Tono's configuration", tested.returncode == 0,
                            "" if tested.returncode == 0 else output[-1]))
            for line in output:
                if "deprecated" in line:
                    print("note:", line)
            if tested.returncode == 0:
                path.write_text(json.dumps(allow_echo(deployed, echo)))
                log = (work / "exit.log").open("w")
                process = subprocess.Popen([xray, "run", "-config", path], stdout=log, stderr=log)
                processes.append(process)
                wait_port(port, process)
                wait_port(api, process)

                connected = []
                for index, item in enumerate(args.sing_box):
                    name, _, binary = item.partition("=")
                    listen = free_port()
                    client = work / f"client-{index}.json"
                    client.write_text(json.dumps(client_config(listen, port, public_key)))
                    client_log = work / f"client-{index}.log"
                    with client_log.open("w") as sink:
                        process = subprocess.Popen([Path(binary).resolve(), "run", "-c", client],
                                                   stdout=sink, stderr=sink)
                    processes.append(process)
                    wait_port(listen, process)
                    sizes = [fetch(listen, echo) for _ in range(3)]
                    ok = all(size == len(BODY) for size in sizes)
                    detail = "" if ok else next(
                        (line.split("] ", 1)[-1] for line in client_log.read_text().splitlines()), str(sizes))
                    results.append((f"sing-box {name} connects and downloads", ok, detail))
                    if ok:
                        connected.append(listen)

                commands = agent.require_commands(xray)
                address = f"127.0.0.1:{api}"
                if connected:
                    stats = subprocess.run([xray, "api", "statsquery", f"--server={address}"],
                                           capture_output=True, text=True)
                    counted = {row["name"]: int(row.get("value", 0))
                               for row in json.loads(stats.stdout or "{}").get("stat", [])}
                    total = counted.get("user>>>u:42>>>traffic>>>downlink", 0)
                    results.append(("usage is counted per account", total >= 3 * len(BODY), f"{total} bytes"))
                    results.append(("customers cannot reach the management API",
                                    not any(reaches_api(connected[0], host, api)
                                            for host in ("127.0.0.1", "localhost")), ""))
                else:
                    results.append(("usage and management API checks", False, "no client connected"))

                home = {"homeExitId": "line1", "bindingGeneration": "1", "host": "198.51.100.7",
                        "port": 1080, "username": "user", "password": "pass"}
                try:
                    agent.ensure_home_outbound(xray, commands, address, work / "state", home, {})
                    live = agent.list_home_outbounds(xray, commands, address)
                    ok = any(agent._outbound_matches_spec(found, home) for found in live.values())
                    detail = "" if ok else "read-back differs"
                except agent.Refusal as error:
                    ok, detail = False, str(error)
                results.append(("exit agent installs a residential outbound", ok, detail))
                # Last: this replaces the harness's own allowance for its download.
                rules = agent.build_node_home_rules({})
                try:
                    agent.replace_routing_rules(xray, commands, address, work / "state", rules)
                    agent.verify_node_home_rules_and_routes(xray, commands, address, "tono-vless", rules, {})
                    ok, detail = True, ""
                except agent.Refusal as error:
                    ok, detail = False, str(error)
                results.append(("exit agent installs and verifies its routing rules", ok, detail))
        finally:
            for process in processes:
                process.kill()
                process.wait()

    print("| Check | Result | Detail |\n|---|---|---|")
    for name, ok, detail in results:
        print(f"| {name} | {'pass' if ok else '**FAIL**'} | {detail.replace('|', '/')} |")
    return 0 if all(ok for _, ok, _ in results) else 1


if __name__ == "__main__":
    raise SystemExit(main())
