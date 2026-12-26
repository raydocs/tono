"""The route goes away and comes back while nobody touches the app.

python drops.py <folder with TonoLite, tono-lite-helper and tono-lite-core> node|network

"node" leaves this machine's own network alone; "network" takes it away.

session.py's machine, account server and node. The app stays open; each part
takes the node or this machine's network away for a while, and the connection
has to come back without a press. Meanwhile an AI name and address may be
blocked or answered by the home gateway, never by the real site.
"""

import http.server
import os
import signal
import subprocess
import sys
import threading
import time
import urllib.request

import session as s

expect, until, fetch, app = s.expect, s.until, s.fetch, s.app
IDLE = 200


class Home(http.server.BaseHTTPRequestHandler):
    """The page behind the gateway. /ticks sends a line a second, /wait
    answers after IDLE seconds of silence."""

    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        try:
            if self.path == "/ticks":
                while True:
                    self.wfile.write(b"tick\n")
                    time.sleep(1)
            if self.path == "/wait":
                time.sleep(IDLE)
            self.wfile.write(b"home")
        except OSError:
            pass

    def log_message(self, *_):
        pass


def page(port, answer):
    if port != 18081:
        return plain_page(port, answer)
    server = http.server.ThreadingHTTPServer(("127.0.0.1", port), Home)
    threading.Thread(target=server.serve_forever, daemon=True).start()


plain_page, s.page = s.page, page


class Ticks(threading.Thread):
    """One connection held through the whole outage."""

    def __init__(self):
        super().__init__(daemon=True)
        self.end, self.gap = None, 0.0
        self.last = time.monotonic()
        self.start()

    def run(self):
        try:
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            with opener.open(f"http://{s.AI_NAME}/ticks", timeout=90) as reply:
                while reply.readline():
                    now = time.monotonic()
                    self.gap, self.last = max(self.gap, now - self.last), now
                self.end = "closed"
        except Exception as error:
            self.end = type(error).__name__

    def __str__(self):
        return f"open connection {self.end or 'kept'}, longest gap {self.gap:.1f} s"


class Asking(threading.Thread):
    """Asks for an AI name and address all along; keeps what the real site said."""

    def __init__(self):
        super().__init__(daemon=True)
        self.direct, self.tries, self.done = [], 0, threading.Event()
        self.start()

    def run(self):
        while not self.done.is_set():
            for host in (s.AI_NAME, s.AI_ADDRESS):
                answer = fetch(host, timeout=2)
                self.tries += 1
                if answer not in (None, "home"):
                    self.direct.append((host, answer[:60]))
            time.sleep(0.3)


def works():
    return s.phase() == "connected" and fetch(s.AI_NAME) == "home"


def stop_node():
    s.node.kill()
    s.node.wait()


def start_node():
    s.node = s.start_node()


routes, rescue = [], []


def network_off():
    """No way out, as when Wi-Fi drops. A runner loses only its default
    route: it may not get a disabled card back."""
    if not s.WINDOWS:
        text = s.run("route", "-n", "get", "default")
        routes[:] = [line.split()[-1] for line in text.splitlines() if "gateway:" in line]
        # Even if this script dies, the machine gets its way out back.
        rescue.append(subprocess.Popen(["sh", "-c", f"sleep 60; sudo -n route -n add default {routes[0]}"],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True))
        s.run("sudo", "-n", "route", "-n", "delete", "default")
        return
    text = s.run("powershell", "-NoProfile", "-Command",
                 "Get-NetRoute -DestinationPrefix 0.0.0.0/0 -PolicyStore ActiveStore | Where-Object NextHop -ne '0.0.0.0'"
                 " | ForEach-Object { \"$($_.InterfaceIndex) $($_.NextHop) $($_.RouteMetric)\" }")
    routes[:] = [line.split() for line in text.splitlines() if line.strip()]
    for index, hop, _ in routes:
        s.run("powershell", "-NoProfile", "-Command",
              f"Remove-NetRoute -DestinationPrefix 0.0.0.0/0 -InterfaceIndex {index} -NextHop {hop} -Confirm:$false")


def network_on():
    if not s.WINDOWS:
        s.run("sudo", "-n", "route", "-n", "add", "default", routes[0], check=False)
        os.killpg(rescue.pop().pid, signal.SIGKILL)
        until(lambda: "interface:" in s.run("route", "-n", "get", "default", check=False), 30)
        return
    for index, hop, metric in routes:
        s.run("powershell", "-NoProfile", "-Command",
              f"New-NetRoute -DestinationPrefix 0.0.0.0/0 -InterfaceIndex {index} -NextHop {hop}"
              f" -RouteMetric {metric} -PolicyStore ActiveStore | Out-Null")


def outage(what, away, limit, off, on, keeps=False):
    print(f"SESSION -- {what}, {away} s")
    if until(works, 60) is None:
        expect(f"{what}: connected before it", False, s.phase())
        return
    ticks, asking = Ticks(), Asking()
    time.sleep(3)
    off()
    time.sleep(away)
    during = s.phase()
    on()
    took = until(works, limit)
    time.sleep(2)
    asking.done.set()
    asking.join()
    expect(f"{what}: it comes back by itself", took is not None,
           f"{took and round(took, 1)} s after, was {during}, {ticks}")
    expect(f"{what}: AI never went out directly", not asking.direct, asking.direct[:3] or f"{asking.tries} tries")
    if keeps:
        expect(f"{what}: an open connection survives", ticks.end is None and ticks.gap < away + 15, ticks)
    expect(f"{what}: an ordinary site works", until(lambda: fetch("example.com"), 20) is not None)


def scenario():
    helper = s.start_helper()
    until(lambda: s.phase() == "off", 15)
    app("sign-in", s.EMAIL, s.CODE)
    app("connect")
    expect("connect", until(works, 30) is not None)
    window = s.start_app()
    time.sleep(4)

    def pause():
        s.psutil.Process(s.node.pid).suspend()

    def resume():
        s.psutil.Process(s.node.pid).resume()

    if sys.argv[2] == "node":
        outage("the node pauses", 5, 15, pause, resume, keeps=True)
        outage("the node restarts", 3, 30, stop_node, start_node)
        outage("the node is away", 40, 90, stop_node, start_node)

    def away():
        stop_node()
        network_off()

    def back():
        network_on()
        start_node()

    if sys.argv[2] == "network":
        outage("the network is away", 25, 90, away, back)

    def core():
        s.kill_image(s.CORE)

    if sys.argv[2] == "node":
        outage("the core is killed", 0, 45, core, lambda: None)

    def boot():
        nonlocal helper
        away()
        s.kill_image(s.HELPER)
        s.kill_image(s.CORE)
        helper.wait(timeout=20)
        helper = s.start_helper()

    if sys.argv[2] == "network":
        outage("the helper starts without a network", 30, 90, boot, back)
    else:
        silence()

    window.kill()
    last = app("sign-out")
    expect("signing out disconnects", last.get("phase") == "off", last.get("phase", last))
    s.kill_image(s.HELPER)


def silence():
    print(f"SESSION -- nothing is said for {IDLE} s")
    until(works, 60)
    before = [p.pid for p in s.psutil.process_iter(["exe"]) if p.info["exe"] == s.CORE]
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(f"http://{s.AI_NAME}/wait", timeout=IDLE + 30) as reply:
            said = reply.read().decode()
    except Exception as error:
        said = type(error).__name__
    after = [p.pid for p in s.psutil.process_iter(["exe"]) if p.info["exe"] == s.CORE]
    expect("a silent connection still answers", said == "home", said)
    expect("the core was not replaced", before == after, (before, after))


if __name__ == "__main__":
    s.play(scenario)
