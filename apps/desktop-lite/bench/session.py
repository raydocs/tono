"""One real session of the light prototype on a throwaway machine.

python session.py <folder with TonoLite, tono-lite-helper and sing-box>

A second sing-box plays the node and the residential gateway, on an address
that is public for tono-core and added to this machine's own network card.
Whatever asks for an AI name or address through the gateway reaches a local
page that answers "home", so an answer shows which way the request went.
Every key and password is made here for this run. Changes the firewall and
DNS, needs administrator or root: only for a hosted CI runner.
"""

import http.server
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

WINDOWS = sys.platform == "win32"
FOLDER = os.path.abspath(sys.argv[1])
EXE = ".exe" if WINDOWS else ""
APP, HELPER, CORE = (os.path.join(FOLDER, n + EXE) for n in ("TonoLite", "tono-lite-helper", "sing-box"))
WORK = tempfile.mkdtemp(prefix="tono-lite-")
STATE = os.path.join(WORK, "state")

NODE = "9.9.9.9"
HOME = "8.8.4.4"
AI_NAME = "claude.ai"
AI_ADDRESS = "160.79.104.10"
UUID = "11111111-1111-4111-8111-111111111111"
SUDO = [] if WINDOWS else ["sudo", "-n", "-E"]

results = []
sys.stdout.reconfigure(encoding="utf-8")


def run(*command, check=True):
    done = subprocess.run(command, capture_output=True, text=True, errors="replace", timeout=60)
    if check and done.returncode:
        raise SystemExit(f"{command}: {done.stdout}{done.stderr}")
    return done.stdout


def page(port, answer):
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.send_header("Content-Length", str(len(answer)))
            self.end_headers()
            if self.command == "GET":
                self.wfile.write(answer.encode())

        do_HEAD = do_GET

        def log_message(self, *_):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()


def fetch(host, timeout=4):
    """The first bytes of http://host/, or None."""
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(f"http://{host}/", timeout=timeout) as reply:
            return reply.read(2000).decode(errors="replace")
    except Exception:
        return None


def opens(host, port=443, timeout=4):
    try:
        socket.create_connection((host, port), timeout).close()
        return True
    except OSError:
        return False


def app(verb):
    answer = os.path.join(WORK, "answer.json")
    subprocess.run([APP, verb, answer], timeout=60, env=ENV)
    with open(answer, encoding="utf-8") as file:
        return json.load(file)


def expect(what, ok, detail=""):
    results.append(bool(ok))
    print("SESSION", "ok  " if ok else "FAIL", what, detail, flush=True)


def until(ready, seconds):
    started = time.monotonic()
    while time.monotonic() - started < seconds:
        if ready():
            return time.monotonic() - started
        time.sleep(0.25)
    return None


def phase():
    return app("status").get("phase")


def network_card():
    if WINDOWS:
        return run(
            "powershell", "-NoProfile", "-Command",
            "(Get-NetRoute -DestinationPrefix 0.0.0.0/0 | Sort-Object RouteMetric | Select-Object -First 1).InterfaceAlias",
        ).strip()
    for line in run("route", "-n", "get", "default").splitlines():
        if "interface:" in line:
            return line.split()[-1]


def start_node():
    log = open(os.path.join(WORK, "node.log"), "a")
    return subprocess.Popen(
        [NODE_CORE, "run", "-c", os.path.join(WORK, "node.json")], stdout=log, stderr=log
    )


def start_helper():
    log = open(os.path.join(WORK, "helper.log"), "a")
    owner = (
        run("whoami", "/user", "/fo", "csv", "/nh").strip().split(",")[-1].strip('"')
        if WINDOWS
        else str(os.getuid())
    )
    return subprocess.Popen(
        [*SUDO, HELPER, "--state", STATE, "--core", CORE, "--app", APP, "--owner", owner],
        stdout=log, stderr=log,
    )


def kill_image(path):
    if WINDOWS:
        run("taskkill", "/F", "/IM", os.path.basename(path), check=False)
    else:
        run("sudo", "-n", "pkill", "-9", "-f", path, check=False)


def prepare():
    keys = dict(
        line.split(": ", 1) for line in run(CORE, "generate", "reality-keypair").strip().splitlines()
    )
    pair = run(CORE, "generate", "tls-keypair", "node.example")
    split = pair.index("-----BEGIN CERTIFICATE")
    key, cert = pair[:split], pair[split:]
    if "PRIVATE KEY" not in key:
        raise SystemExit("unexpected key pair order")
    page(18080, "node")
    page(18081, "home")
    card = network_card()
    print("SESSION card", card)
    # The helper's own probe needs a certificate the system trusts, and so do
    # the encrypted DNS questions sent through the gateway. Those two go on to
    # the internet, past the client's tunnel. The borrowed handshake needs a
    # real TLS 1.3 server.
    node = {
        "log": {"level": "info"},
        "inbounds": [
            {"type": "vless", "tag": "node", "listen": NODE, "listen_port": 8443,
             "users": [{"uuid": UUID, "flow": "xtls-rprx-vision"}],
             "tls": {"enabled": True, "server_name": "node.example", "reality": {
                 "enabled": True, "private_key": keys["PrivateKey"], "short_id": ["a1b2"],
                 "handshake": {"server": "127.0.0.1", "server_port": 14433}}}},
            {"type": "socks", "tag": "home", "listen": "127.0.0.1", "listen_port": 10001,
             "users": [{"username": "fixture-user", "password": "fixture-password"}]},
            {"type": "http", "tag": "tls", "listen": "127.0.0.1", "listen_port": 14433,
             "tls": {"enabled": True, "min_version": "1.3",
                     "certificate": cert.strip().splitlines(), "key": key.strip().splitlines()}},
        ],
        "dns": {"servers": [{"type": "udp", "tag": "dns", "server": "1.1.1.1", "bind_interface": card}]},
        "outbounds": [{"type": "direct", "tag": "out"},
                      {"type": "direct", "tag": "internet", "bind_interface": card,
                       "domain_resolver": {"server": "dns", "strategy": "ipv4_only"}}],
        "route": {"default_domain_resolver": "dns", "rules": [
            {"inbound": ["home"], "domain_suffix": ["gstatic.com"], "action": "route", "outbound": "internet"},
            {"ip_cidr": ["1.1.1.1/32"], "action": "route", "outbound": "internet"},
            {"inbound": ["home"], "action": "route", "outbound": "out",
             "override_address": "127.0.0.1", "override_port": 18081},
            {"inbound": ["node"], "ip_cidr": [f"{HOME}/32"], "action": "route", "outbound": "out",
             "override_address": "127.0.0.1", "override_port": 10001},
            {"inbound": ["node"], "action": "route", "outbound": "out",
             "override_address": "127.0.0.1", "override_port": 18080},
        ], "final": "out"},
    }
    profile = {
        "nodes": [{
            "name": "Fixture", "type": "vless", "server": NODE, "port": 8443, "uuid": UUID,
            "tls": True, "network": "tcp", "servername": "node.example",
            "client-fingerprint": "chrome", "flow": "xtls-rprx-vision",
            "reality-opts": {"public-key": keys["PublicKey"], "short-id": "a1b2"}}],
        "selected": "Fixture",
        "home_socks5": {"host": HOME, "port": 10001,
                        "username": "fixture-user", "password": "fixture-password"},
    }
    for name, value in (("node.json", node), ("profile.json", profile)):
        with open(os.path.join(WORK, name), "w", encoding="utf-8") as file:
            json.dump(value, file)
    if WINDOWS:
        # Otherwise a second address turns DHCP off and the runner goes dark.
        run("netsh", "interface", "ipv4", "set", "interface", card, "dhcpstaticipcoexistence=enabled")
        run("powershell", "-NoProfile", "-Command",
            f"New-NetIPAddress -InterfaceAlias '{card}' -IPAddress {NODE} -PrefixLength 32 -SkipAsSource $true")
        time.sleep(4)
    else:
        run("sudo", "-n", "ifconfig", card, "alias", NODE, "255.255.255.255")


def memory():
    import psutil

    total = 0
    for process in psutil.process_iter(["name", "exe"]):
        name = (process.info["name"] or "").lower()
        if process.info["exe"] in (HELPER, CORE) or name.startswith("tono-lite-helper"):
            if WINDOWS:
                private = process.memory_info().private / 2**20
            else:
                text = run("sudo", "-n", "footprint", "-p", str(process.pid), check=False)
                private = next((line.strip() for line in text.splitlines() if "ootprint:" in line), "?")
            print("SESSION memory", name, private if isinstance(private, str) else f"{private:.1f} MB")


def session():
    before = opens("api.anthropic.com")
    expect("before: AI and ordinary sites are direct", before and fetch("example.com"))
    helper = start_helper()
    expect("the app reaches the helper", until(lambda: phase() == "off", 15) is not None)

    started = time.monotonic()
    first = app("connect")
    took = until(lambda: phase() == "connected", 25)
    expect("connect", took is not None, f"{time.monotonic() - started:.1f} s, first answer {first.get('phase', first)}")
    expect("an AI name leaves through the home gateway", fetch(AI_NAME) == "home")
    expect("an AI address leaves through the home gateway", fetch(AI_ADDRESS) == "home")
    ordinary = fetch("example.com")
    expect("an ordinary site stays direct", ordinary and "Example Domain" in ordinary)
    memory()

    print("SESSION -- the node goes away")
    node.kill()
    took = until(lambda: phase() not in ("connected", "off"), 60)
    expect("the app notices", took is not None, f"{took and round(took, 1)} s, {phase()}")
    until(lambda: phase() == "protected_offline", 30)
    expect("AI is blocked by name and address", not opens(AI_NAME) and not opens(AI_ADDRESS))
    expect("an ordinary site still works", until(lambda: fetch("example.com"), 15) is not None)

    print("SESSION -- the node comes back and the user reconnects")
    globals()["node"] = start_node()
    app("connect")
    expect("reconnect", until(lambda: phase() == "connected", 25) is not None)
    expect("AI goes through the home gateway again", fetch(AI_NAME) == "home")

    print("SESSION -- the helper and the core are killed")
    kill_image(HELPER)
    kill_image(CORE)
    helper.wait(timeout=20)
    time.sleep(2)
    expect("AI stays blocked", not opens(AI_NAME) and not opens(AI_ADDRESS))
    expect("an ordinary site still works", until(lambda: fetch("example.com"), 15) is not None)
    helper = start_helper()
    expect("a new helper reconnects by itself", until(lambda: phase() == "connected", 30) is not None)

    last = app("disconnect")
    expect("disconnect", last.get("phase") == "off", last.get("phase", last))
    expect("AI is direct again", until(lambda: opens("api.anthropic.com"), 15) is not None)
    expect("an ordinary site is direct", fetch("example.com"))
    if not WINDOWS:
        left = run("sudo", "-n", "pfctl", "-a", "com.apple/tono-lite", "-sr", check=False).strip()
        files = [f for f in os.listdir("/etc/resolver")] if os.path.isdir("/etc/resolver") else []
        expect("no rule or resolver file is left", not left and not files, f"{len(files)} files")
    kill_image(HELPER)


def logs():
    for name in ("helper.log", "node.log"):
        print(f"--- {name}")
        print("".join(open(os.path.join(WORK, name), errors="replace").readlines()[-40:]))
    print(run(*SUDO, sys.executable, "-c",
              "import glob,sys\nfor p in glob.glob(sys.argv[1]+'/logs/*'):\n"
              " print('---',p); print(''.join(open(p,errors='replace').readlines()[-40:]))",
              STATE, check=False))


# Its own copy, so killing the client's core leaves the node alone.
NODE_CORE = os.path.join(WORK, "node-core" + EXE)
shutil.copy(CORE, NODE_CORE)
ENV = {**os.environ, "TONO_LITE_PROFILE": os.path.join(WORK, "profile.json")}
prepare()
node = start_node()
time.sleep(2)
if node.poll() is not None:
    raise SystemExit(open(os.path.join(WORK, "node.log")).read())
try:
    session()
finally:
    node.kill()
    if not results or not all(results):
        # Leave the runner its network, then say what happened.
        kill_image(HELPER)
        kill_image(CORE)
        print("SESSION status", json.dumps(app("status"), ensure_ascii=False))
        logs()
print(f"SESSION {sum(results)} of {len(results)} checks passed")
sys.exit(0 if all(results) else 1)
