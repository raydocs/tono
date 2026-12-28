"""One real session of the light prototype on a throwaway machine.

python session.py <folder with TonoLite, tono-lite-helper and tono-lite-core>

TonoLite is a debug build: only that one signs in at a server on this machine,
which this script plays. A second sing-box plays the node and the residential gateway, on an address
that is public for tono-core and added to this machine's own network card.
Whatever asks for an AI name or address through the gateway reaches a local
page that answers "home", so an answer shows which way the request went.
Every key and password is made here for this run. Changes the firewall and
DNS, needs administrator or root: only for a hosted CI runner.
"""

import base64
import hashlib
import http.server
import json
import os
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
import zipfile

import psutil

WINDOWS = sys.platform == "win32"
FOLDER = os.path.abspath(sys.argv[1])
EXE = ".exe" if WINDOWS else ""
APP, HELPER, CORE = (os.path.join(FOLDER, n + EXE) for n in ("TonoLite", "tono-lite-helper", "tono-lite-core"))
WORK = tempfile.mkdtemp(prefix="tono-lite-")
STATE = os.path.join(WORK, "state")

NODE = "9.9.9.9"
HOME = "8.8.4.4"
EMAIL, CODE = "user@tono.example", "123456"
ROUTES = {"Fixture": 8443, "Fixture B": 8444}
# The first node's other route.
HY2, HY2_PORT = "Fixture · hy2", 8445
NAMES = ["Fixture", HY2, "Fixture B"]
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


class Accounts(http.server.BaseHTTPRequestHandler):
    """The account server: one account, tokens that work once, one catalog."""

    catalog = None
    token = None
    issued = 0
    down = False

    def do_POST(self):
        if Accounts.down:
            return self.answer(503, {})
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        path = self.path.removeprefix("/api/v1/auth/")
        if path == "email/start":
            return self.answer(200, {"challengeId": "c1", "expiresIn": 600, "message": "sent"})
        if path == "email/verify" and body["code"] == CODE:
            return self.answer(200, {"auth": {**self.tokens(), "user": {"id": "u1", "email": EMAIL}}})
        if path == "email/verify":
            return self.answer(401, {"error": {"code": "INVALID_OR_EXPIRED_CODE", "message": "no"}})
        if path == "refresh" and Accounts.token and body["refreshToken"] == Accounts.token:
            return self.answer(200, self.tokens())
        if path == "logout" and self.known():
            Accounts.token = None
            return self.answer(200, {"ok": True})
        self.answer(401, {"error": {"code": "UNAUTHORIZED", "message": "no"}})

    def do_GET(self):
        if Accounts.down:
            return self.answer(503, {})
        if self.path == "/api/v1/exit-catalog" and self.known():
            return self.answer(200, Accounts.catalog)
        self.answer(401, {"error": {"code": "UNAUTHORIZED", "message": "no"}})

    def tokens(self):
        Accounts.issued += 1
        Accounts.token = f"refresh-{Accounts.issued}"
        return {"accessToken": f"access-{Accounts.issued}", "refreshToken": Accounts.token}

    def known(self):
        return self.headers["Authorization"] == f"Bearer access-{Accounts.issued}"

    def answer(self, status, value):
        body = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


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


def app(*words):
    answer = os.path.join(WORK, "answer.json")
    subprocess.run([APP, *words, answer], timeout=60, env=ENV)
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


def start_node(without=()):
    """The node, less the listeners of those tags."""
    with open(os.path.join(WORK, "node.json"), encoding="utf-8") as file:
        config = json.load(file)
    config["inbounds"] = [i for i in config["inbounds"] if i["tag"] not in without]
    path = os.path.join(WORK, "node-now.json")
    with open(path, "w", encoding="utf-8") as file:
        json.dump(config, file)
    log = open(os.path.join(WORK, "node.log"), "a")
    return subprocess.Popen([NODE_CORE, "run", "-c", path], stdout=log, stderr=log)


def start_app():
    """The app itself, window and all, as the user leaves it running."""
    return subprocess.Popen([APP], env=ENV)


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
        # The helper names the core in its own arguments.
        run("sudo", "-n", "pkill", "-9", "-f", f"^{path}", check=False)


def prepare():
    keys = dict(
        line.split(": ", 1) for line in run(CORE, "generate", "reality-keypair").strip().splitlines()
    )
    pair = run(CORE, "generate", "tls-keypair", "node.example")
    split = pair.index("-----BEGIN CERTIFICATE")
    key, cert = pair[:split], pair[split:]
    if "PRIVATE KEY" not in key:
        raise SystemExit("unexpected key pair order")
    pem = os.path.join(WORK, "node.pem")
    with open(pem, "w") as file:
        file.write(cert)
    public = run("openssl", "x509", "-in", pem, "-pubkey", "-noout").strip().splitlines()
    pins = {
        "fingerprint": hashlib.sha256(ssl.PEM_cert_to_DER_cert(cert.strip())).hexdigest(),
        "certificate-public-key-sha256": base64.b64encode(
            hashlib.sha256(base64.b64decode("".join(public[1:-1]))).digest()).decode(),
    }
    tls = {"enabled": True, "certificate": cert.strip().splitlines(), "key": key.strip().splitlines()}
    page(18080, "node")
    page(18081, "home")
    page(18082, "home b")
    card = network_card()
    print("SESSION card", card)
    # The helper's own probe needs a certificate the system trusts, and so do
    # the encrypted DNS questions sent through the gateway. Those two go on to
    # the internet, past the client's tunnel. The borrowed handshake needs a
    # real TLS 1.3 server.
    node = {
        "log": {"level": "info"},
        "inbounds": [
            *({"type": "vless", "tag": tag, "listen": NODE, "listen_port": port,
               "users": [{"uuid": UUID, "flow": "xtls-rprx-vision"}],
               "tls": {"enabled": True, "server_name": "node.example", "reality": {
                   "enabled": True, "private_key": keys["PrivateKey"], "short_id": ["a1b2"],
                   "handshake": {"server": "127.0.0.1", "server_port": 14433}}}}
              for tag, port in zip(("node", "node b"), ROUTES.values())),
            {"type": "hysteria2", "tag": "node hy2", "listen": NODE, "listen_port": HY2_PORT,
             "users": [{"password": UUID}], "tls": {**tls, "alpn": ["h3"]}},
            *({"type": "socks", "tag": tag, "listen": "127.0.0.1", "listen_port": port,
               "users": [{"username": "fixture-user", "password": "fixture-password"}]}
              for tag, port in (("home", 10001), ("home b", 10002))),
            {"type": "http", "tag": "tls", "listen": "127.0.0.1", "listen_port": 14433,
             "tls": {**tls, "min_version": "1.3"}},
        ],
        "dns": {"servers": [{"type": "udp", "tag": "dns", "server": "1.1.1.1", "bind_interface": card}]},
        "outbounds": [{"type": "direct", "tag": "out"},
                      {"type": "direct", "tag": "internet", "bind_interface": card,
                       "domain_resolver": {"server": "dns", "strategy": "ipv4_only"}}],
        "route": {"default_domain_resolver": "dns", "rules": [
            {"inbound": ["home", "home b"], "domain_suffix": ["gstatic.com"], "action": "route", "outbound": "internet"},
            {"ip_cidr": ["1.1.1.1/32"], "action": "route", "outbound": "internet"},
            {"inbound": ["home"], "action": "route", "outbound": "out",
             "override_address": "127.0.0.1", "override_port": 18081},
            {"inbound": ["home b"], "action": "route", "outbound": "out",
             "override_address": "127.0.0.1", "override_port": 18082},
            {"inbound": ["node", "node hy2"], "ip_cidr": [f"{HOME}/32"], "action": "route", "outbound": "out",
             "override_address": "127.0.0.1", "override_port": 10001},
            {"inbound": ["node b"], "ip_cidr": [f"{HOME}/32"], "action": "route", "outbound": "out",
             "override_address": "127.0.0.1", "override_port": 10002},
            {"inbound": ["node", "node hy2", "node b"], "action": "route", "outbound": "out",
             "override_address": "127.0.0.1", "override_port": 18080},
        ], "final": "out"},
    }
    # JSON is YAML too.
    proxies = [{
        "name": name, "type": "vless", "server": NODE, "port": port, "uuid": UUID,
        "tls": True, "network": "tcp", "servername": "node.example",
        "client-fingerprint": "chrome", "flow": "xtls-rprx-vision",
        "reality-opts": {"public-key": keys["PublicKey"], "short-id": "a1b2"},
    } for name, port in ROUTES.items()]
    proxies.insert(1, {"name": HY2, "type": "hysteria2", "server": NODE, "port": HY2_PORT,
                       "password": UUID, "sni": "node.example", **pins})
    nodes = json.dumps({"proxies": proxies}, ensure_ascii=False)
    digest = base64.urlsafe_b64encode(hashlib.sha256(nodes.encode()).digest()).decode().rstrip("=")
    Accounts.catalog = {
        "revision": 1, "yaml": nodes, "sha256": digest, "hy2AutoSwitch": True,
        "routing": {"homeSocks5": {"host": HOME, "port": 10001,
                                   "username": "fixture-user", "password": "fixture-password"}},
    }
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 18090), Accounts)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    with open(os.path.join(WORK, "node.json"), "w", encoding="utf-8") as file:
        json.dump(node, file)
    if any(a.address == NODE for card in psutil.net_if_addrs().values() for a in card):
        return
    if WINDOWS:
        # Otherwise a second address turns DHCP off and the runner goes dark.
        run("netsh", "interface", "ipv4", "set", "interface", card, "dhcpstaticipcoexistence=enabled")
        run("powershell", "-NoProfile", "-Command",
            f"New-NetIPAddress -InterfaceAlias '{card}' -IPAddress {NODE} -PrefixLength 32 -SkipAsSource $true")
        time.sleep(4)
    else:
        run("sudo", "-n", "ifconfig", card, "alias", NODE, "255.255.255.255")


def memory():
    for process in psutil.process_iter(["name", "exe"]):
        name = (process.info["name"] or "").lower()
        if process.info["exe"] in (HELPER, CORE) or name.startswith("tono-lite-helper"):
            if WINDOWS:
                private = process.memory_info().private / 2**20
            else:
                text = run("sudo", "-n", "footprint", "-p", str(process.pid), check=False)
                private = next((line.strip() for line in text.splitlines() if "ootprint:" in line), "?")
            print("SESSION memory", name, private if isinstance(private, str) else f"{private:.1f} MB")


def window():
    """The signed-in, connected window and its settings, for the log."""
    measure = os.path.join(os.path.dirname(os.path.abspath(__file__)), "measure.py")
    # ENV names the test account server; without it the app asks the real one.
    for name, more in (("connected", {}), ("settings", {"TONO_LITE_SETTINGS": "1"})):
        subprocess.run([sys.executable, measure, f"lite-{name}", APP, "--runs", "1", "--idle", "3"],
                       env={**ENV, **more}, timeout=60)
        if os.path.exists(f"lite-{name}-window.png"):
            with open(f"lite-{name}-window.png", "rb") as file:
                print(name.upper(), base64.b64encode(file.read()).decode())


def lost(what, seconds):
    took = until(lambda: phase() not in ("connected", "off"), 60)
    expect(f"{what}: the app notices", took is not None and took < seconds, f"{took and round(took, 1)} s")
    until(lambda: phase() == "protected_offline", 30)
    expect("AI is blocked by name and address", not opens(AI_NAME) and not opens(AI_ADDRESS))
    expect("an ordinary site still works", until(lambda: fetch("example.com"), 15) is not None)


def session():
    before = opens("api.anthropic.com")
    expect("before: AI and ordinary sites are direct", before and fetch("example.com"))
    helper = start_helper()
    expect("the app reaches the helper", until(lambda: phase() == "off", 15) is not None)

    expect("no connection without an account", app("connect").get("error") == "请先登录")
    refused = app("sign-in", EMAIL, "000000").get("error")
    expect("a wrong code is refused", refused == "验证码不对或已过期", refused)
    answer = app("sign-in", EMAIL, CODE)
    routes = answer.get("account", {}).get("routes")
    expect("signing in brings the routes", routes == NAMES, answer.get("error", routes))
    if routes != NAMES:
        return

    started = time.monotonic()
    first = app("connect")
    took = until(lambda: phase() == "connected", 25)
    expect("connect", took is not None, f"{time.monotonic() - started:.1f} s, first answer {first.get('phase', first)}")
    expect("an AI name leaves through the home gateway", fetch(AI_NAME) == "home")
    expect("an AI address leaves through the home gateway", fetch(AI_ADDRESS) == "home")
    ordinary = fetch("example.com")
    expect("an ordinary site stays direct", ordinary and "Example Domain" in ordinary)
    memory()
    window()

    print("SESSION -- the same node over Hysteria 2, while connected")
    started = time.monotonic()
    chosen = app("choose", HY2)
    moved = until(lambda: phase() == "connected" and fetch(AI_NAME) == "home", 25)
    expect("AI goes through the home gateway over Hysteria 2", moved is not None,
           f"{time.monotonic() - started:.1f} s, {chosen.get('error', '')}")
    expect("an AI address too", fetch(AI_ADDRESS) == "home")
    memory()

    print("SESSION -- another route while connected")
    started = time.monotonic()
    chosen = app("choose", "Fixture B")
    moved = until(lambda: phase() == "connected" and fetch(AI_NAME) == "home b", 25)
    expect("AI moves to the other route", moved is not None,
           f"{time.monotonic() - started:.1f} s, {chosen.get('error', '')}")

    print("SESSION -- the node dies while nothing uses it")
    node.kill()
    lost("a quiet route", 25)

    print("SESSION -- the node comes back and the user reconnects")
    globals()["node"] = start_node()
    Accounts.down = True
    started = time.monotonic()
    app("connect")
    expect("reconnect while the account server is down", until(lambda: phase() == "connected", 25) is not None,
           f"{time.monotonic() - started:.1f} s")
    Accounts.down = False
    expect("the chosen route is remembered", fetch(AI_NAME) == "home b")

    # The machine still answers, the node says nothing: the worst case.
    print("SESSION -- the node falls silent while AI is in use")
    stop = threading.Event()

    def use():
        while not stop.wait(0.5):
            fetch(AI_NAME)

    threading.Thread(target=use, daemon=True).start()
    time.sleep(2)
    psutil.Process(node.pid).suspend()
    lost("a route in use", 12)
    stop.set()
    psutil.Process(node.pid).resume()
    app("connect")
    expect("reconnect", until(lambda: phase() == "connected", 25) is not None)
    expect("AI goes through the home gateway again", fetch(AI_NAME) == "home b")

    print("SESSION -- the helper and the core are killed")
    kill_image(HELPER)
    kill_image(CORE)
    helper.wait(timeout=20)
    time.sleep(2)
    expect("AI stays blocked", not opens(AI_NAME) and not opens(AI_ADDRESS))
    expect("an ordinary site still works", until(lambda: fetch("example.com"), 15) is not None)
    helper = start_helper()
    expect("a new helper reconnects by itself", until(lambda: phase() == "connected", 30) is not None)

    itself()
    diagnostics()

    last = app("sign-out")
    signed_out = Accounts.token is None and not last.get("account", {}).get("email")
    expect("signing out disconnects and ends the session", last.get("phase") == "off" and signed_out,
           last.get("phase", last))
    expect("AI is direct again", until(lambda: opens("api.anthropic.com"), 15) is not None)
    expect("an ordinary site is direct", fetch("example.com"))
    if not WINDOWS:
        left = run("sudo", "-n", "pfctl", "-a", "com.apple/tono-lite", "-sr", check=False).strip()
        files = [f for f in os.listdir("/etc/resolver")] if os.path.isdir("/etc/resolver") else []
        expect("no rule or resolver file is left", not left and not files, f"{len(files)} files")
    kill_image(HELPER)


def itself():
    """What the app does while nobody presses anything."""
    print("SESSION -- the node goes and comes back, the app is open")
    app("choose", "Fixture")
    until(lambda: phase() == "connected" and fetch(AI_NAME) == "home", 25)
    window = start_app()
    time.sleep(4)
    node.kill()
    until(lambda: phase() == "protected_offline", 40)
    time.sleep(5)
    globals()["node"] = start_node()
    took = until(lambda: phase() == "connected" and fetch(AI_NAME) == "home", 90)
    expect("it reconnects by itself", took is not None, f"{took and round(took, 1)} s after the node")

    print("SESSION -- the node's TCP route stays away, Hysteria 2 works")
    node.kill()
    globals()["node"] = start_node(without=("node",))
    took = until(lambda: phase() == "connected" and fetch(AI_NAME) == "home", 150)
    expect("it changes to Hysteria 2 by itself", took is not None, f"{took and round(took, 1)} s")
    window.kill()
    window.wait(timeout=20)
    node.kill()
    globals()["node"] = start_node()
    app("connect")
    expect("reconnect", until(lambda: phase() == "connected", 25) is not None)


def diagnostics():
    saved = app("diagnostics").get("saved")
    expect("diagnostics are saved", saved and os.path.exists(saved), saved)
    if not saved:
        return
    with zipfile.ZipFile(saved) as file:
        texts = {name: file.read(name).decode(errors="replace") for name in file.namelist()}
    os.remove(saved)
    print("SESSION diagnostics", sorted((name, len(text)) for name, text in texts.items()))
    expect("with the helper's logs", any(name.startswith("logs/") for name in texts))
    found = [(name, secret) for name, text in texts.items()
             for secret in (UUID, EMAIL, "fixture-password") if secret in text]
    expect("and no credential", not found, found)


def logs():
    for name in ("helper.log", "node.log"):
        if not os.path.exists(os.path.join(WORK, name)):
            continue
        print(f"--- {name}")
        print("".join(open(os.path.join(WORK, name), errors="replace").readlines()[-40:]))
    print(run(*SUDO, sys.executable, "-c",
              "import glob,sys\nfor p in glob.glob(sys.argv[1]+'/logs/*'):\n"
              " print('---',p); print(''.join(open(p,errors='replace').readlines()[-40:]))",
              STATE, check=False))


# Its own copy, so killing the client's core leaves the node alone.
NODE_CORE = os.path.join(WORK, "node-core" + EXE)
ENV = {**os.environ, "TONO_LITE_API": "http://127.0.0.1:18090"}
node = None


def play(scenario):
    """Starts the node, runs the checks and exits with their result."""
    global node
    shutil.copy(CORE, NODE_CORE)
    prepare()
    node = start_node()
    time.sleep(2)
    if node.poll() is not None:
        raise SystemExit(open(os.path.join(WORK, "node.log")).read())
    try:
        scenario()
    finally:
        node.kill()
        if not results or not all(results):
            # Leave the runner its network, then say what happened.
            kill_image(HELPER)
            kill_image(CORE)
            if os.path.exists(APP):
                print("SESSION status", json.dumps(app("status"), ensure_ascii=False))
            logs()
    print(f"SESSION {sum(results)} of {len(results)} checks passed")
    sys.exit(0 if all(results) else 1)


if __name__ == "__main__":
    play(session)
