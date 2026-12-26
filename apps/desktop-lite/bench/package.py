"""The test installer on a throwaway machine, beside the released app.

python package.py <session folder> <installer> <installer with the debug app> <build 1> <feed>

The last two are for the update: build 1's installer, and a folder with the
signed release of build 2 and its installer.

Installs the first, installs the second over it (its app can sign in at
session.py's server), connects, ends the service, installs again while
connected, and uninstalls while connected. The released app must stay as it
was, and nothing of the light one may be left. Needs administrator or root:
only for a hosted CI runner.
"""

import functools
import hashlib
import http.server
import json
import os
import subprocess
import sys
import threading
import time

import psutil

import session as s

PLAIN, TESTED, FIRST, FEED = sys.argv[2:6]
if s.WINDOWS:
    PROGRAM = os.path.join(os.environ["ProgramFiles"], "Tono Lite")
    s.APP, s.HELPER, s.CORE = (
        os.path.join(PROGRAM, n) for n in ("TonoLite.exe", "tono-lite-helper.exe", "tono-lite-core.exe")
    )
    s.STATE = os.path.join(os.environ["ProgramData"], "Tono Lite")
    SETTINGS = os.path.join(os.environ["LOCALAPPDATA"], "Tono Lite")
    RELEASED = os.path.join(os.environ["ProgramFiles"], "Tono")
    MENU = os.path.join(os.environ["ProgramData"], r"Microsoft\Windows\Start Menu\Programs\Tono Lite.lnk")
    FILES = [PROGRAM, s.STATE, SETTINGS, MENU]
    RELEASED_TUNNEL = "Tono"
else:
    ID = "com.raydocs.tono.lite"
    PROGRAM = "/Applications/Tono Lite"
    TOOLS = f"/Library/PrivilegedHelperTools/{ID}"
    s.APP = f"{PROGRAM}/Tono Lite.app/Contents/MacOS/TonoLite"
    s.HELPER, s.CORE = f"{TOOLS}/tono-lite-helper", f"{TOOLS}/tono-lite-core"
    s.STATE = f"/Library/Application Support/{ID}"
    SETTINGS = os.path.expanduser("~/Library/Application Support/Tono Lite")
    RELEASED = "/Applications/Tono.app"
    PLIST = f"/Library/LaunchDaemons/{ID}.helper.plist"
    FILES = [PROGRAM, TOOLS, s.STATE, SETTINGS, PLIST, "/var/run/tono-lite.sock", "/var/run/tono-lite.pf-token"]
    RELEASED_TUNNEL = "utun199"
expect, until, app, fetch, opens = s.expect, s.until, s.app, s.fetch, s.opens


def powershell(text):
    return s.run("powershell", "-NoProfile", "-Command", text, check=False).strip()


def install(package):
    command = (
        [package, "/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", f"/LOG={s.WORK}\\setup.log"]
        if s.WINDOWS
        else ["sudo", "-n", "installer", "-pkg", package, "-target", "/", "-verboseR"]
    )
    done = subprocess.run(command, capture_output=True, text=True, errors="replace", timeout=180)
    if done.returncode:
        print(done.stdout, done.stderr)
    return done.returncode == 0


def uninstall():
    if not s.WINDOWS:
        done = subprocess.run([f"{PROGRAM}/Uninstall Tono Lite.command"], capture_output=True,
                              text=True, timeout=120, env=s.ENV)
        print(done.stdout, done.stderr)
        return done.returncode == 0
    done = subprocess.run([os.path.join(PROGRAM, "unins000.exe"), "/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"],
                          timeout=120, env=s.ENV)
    # The uninstaller ends in a copy of itself.
    return done.returncode == 0 and until(lambda: not os.path.exists(PROGRAM), 30) is not None


def service():
    """The process id of the running service, or None."""
    if s.WINDOWS:
        text = powershell("(Get-CimInstance Win32_Service -Filter \"Name='TonoLiteService'\").ProcessId")
    else:
        text = next((line.split("=")[1] for line in
                     s.run("sudo", "-n", "launchctl", "print", f"system/{ID}.helper", check=False).splitlines()
                     if line.strip().startswith("pid =")), "")
    return int(text) if text.strip() not in ("", "0") else None


def starts_with_the_system():
    if s.WINDOWS:
        return powershell("(Get-Service TonoLiteService).StartType") == "Automatic"
    return "<key>RunAtLoad</key><true/>" in open(PLIST, encoding="utf-8").read()


def released():
    """Everything the released app put on this machine."""
    digest = hashlib.sha256()
    for folder, folders, names in os.walk(RELEASED):
        folders.sort()
        for name in sorted(names):
            path = os.path.join(folder, name)
            digest.update(path.encode())
            if not os.path.islink(path):
                with open(path, "rb") as file:
                    digest.update(hashlib.file_digest(file, "sha256").digest())
    setup = powershell(
        "Get-CimInstance Win32_Service | Where-Object Name -like 'Tono*' | Where-Object Name -ne 'TonoLiteService' |"
        " Sort-Object Name | Select-Object Name, PathName, StartMode, State | ConvertTo-Json -Compress;"
        " (Get-ItemProperty 'HKLM:\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Tono').DisplayVersion"
    ) if s.WINDOWS else ""
    return digest.hexdigest(), setup


def network():
    """The parts of the system's network set-up the lock writes to."""
    if s.WINDOWS:
        filters = os.path.join(s.WORK, "filters.xml")
        s.run("netsh", "wfp", "show", "state", f"file={filters}", check=False)
        with open(filters, encoding="utf-8", errors="replace") as file:
            locks = file.read().count("Segue AI lock")
        names = powershell("@(Get-ChildItem 'HKLM:\\SYSTEM\\CurrentControlSet\\Services\\Dnscache\\Parameters\\DnsPolicyConfig',"
                           "'HKLM:\\SOFTWARE\\Policies\\Microsoft\\Windows NT\\DNSClient\\DnsPolicyConfig'"
                           " -ErrorAction SilentlyContinue).Count")
        return {"locks": locks, "names": names}
    info = s.run("sudo", "-n", "pfctl", "-s", "info", check=False)
    return {
        "rules": s.run("sudo", "-n", "pfctl", "-a", "com.apple/tono-lite", "-sr", check=False).strip(),
        "pf on": "Status: Enabled" in info,
        "names": sorted(os.listdir("/etc/resolver")) if os.path.isdir("/etc/resolver") else [],
    }


def released_connection():
    """Stands in for the released app's tunnel: an adapter of its name."""
    config = os.path.join(s.WORK, "released.json")
    with open(config, "w", encoding="utf-8") as file:
        json.dump({"inbounds": [{"type": "tun", "interface_name": RELEASED_TUNNEL,
                                 "address": ["172.30.9.1/30"], "auto_route": False}]}, file)
    log = open(os.path.join(s.WORK, "released.log"), "w")
    return subprocess.Popen([*s.SUDO, s.NODE_CORE, "run", "-c", config], stdout=log, stderr=log)


def app_runs():
    names = ("TonoLite.exe",) if s.WINDOWS else ("TonoLite",)
    return next((p.pid for p in psutil.process_iter(["name"]) if p.info["name"] in names), None)


def updates_itself():
    print("SESSION -- build 1 updates itself while connected")
    handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=os.path.abspath(FEED))
    feed = http.server.ThreadingHTTPServer(("127.0.0.1", 18091), handler)
    threading.Thread(target=feed.serve_forever, daemon=True).start()
    s.ENV["TONO_LITE_FEED"] = "http://127.0.0.1:18091"
    if not s.WINDOWS:
        # `open` starts an app with the session's environment, not its caller's.
        for name in ("TONO_LITE_FEED", "TONO_LITE_API"):
            s.run("launchctl", "setenv", name, s.ENV[name])
        forget_keychain()
    expect("build 1 installs", install(FIRST))
    app("sign-in", s.EMAIL, s.CODE)
    app("connect")
    expect("connect", until(lambda: s.phase() == "connected", 25) is not None)
    mark = os.path.join(os.path.dirname(s.HELPER), "installed-build")
    build = lambda: open(mark).read().strip() if os.path.exists(mark) else ""
    expect("it is build 1", build() == "1", build())
    before = service()
    started = time.monotonic()
    said = os.path.join(s.WORK, "update.json")
    # Ends without an answer when it works: the installer ends it.
    subprocess.Popen([s.APP, "update", said], env=s.ENV)
    blocked = True
    while time.monotonic() - started < 120 and build() != "2" and not os.path.exists(said):
        blocked = blocked and fetch(s.AI_NAME, timeout=1) in (None, "home")
        time.sleep(0.3)
    said = open(said, encoding="utf-8").read() if os.path.exists(said) else ""
    expect("build 2 is installed", build() == "2", f"{time.monotonic() - started:.1f} s {said}")
    expect("AI never went out directly", blocked)
    expect("the service runs the new copy", service() not in (None, before))
    expect("the app opens again", until(app_runs, 40) is not None)
    # Without a certificate a new Mac build may not read the old one's
    # keychain entries unasked, so the window is closed before anything else.
    took = until(lambda: s.phase() == "connected", 30)
    expect("it is connected again by itself", took is not None, f"{time.monotonic() - started:.1f} s in all")
    expect("AI leaves through the home gateway", fetch(s.AI_NAME) == "home")
    if s.WINDOWS:
        s.run("taskkill", "/F", "/IM", "TonoLite.exe", check=False)
    else:
        s.run("pkill", "-x", "TonoLite", check=False)
        forget_keychain()
    expect("it uninstalls", uninstall())
    expect("no file is left", not files_left(), files_left())


def files_left():
    look = ["cmd", "/c", "dir"] if s.WINDOWS else ["ls", "-d"]
    return [f for f in FILES if subprocess.run([*s.SUDO, *look, f], capture_output=True).returncode == 0]


def scenario():
    expect("the released app is installed", os.path.isdir(RELEASED))
    released_before, network_before = released(), network()
    print("SESSION released", released_before, network_before)

    print("SESSION -- a first install")
    expect("the package installs", install(PLAIN))
    expect("its service runs and starts with the system", service() and starts_with_the_system())
    expect("its app reaches the service", until(lambda: s.phase() == "off", 15) is not None, s.phase())

    print("SESSION -- another build over it")
    before = service()
    expect("the package installs", install(TESTED))
    expect("the service runs the new copy", service() not in (None, before))
    answer = app("sign-in", s.EMAIL, s.CODE)
    expect("signing in works", answer.get("account", {}).get("routes") == s.NAMES, answer.get("error", ""))

    other = released_connection()
    until(lambda: getattr(psutil.net_if_stats().get(RELEASED_TUNNEL), "isup", False), 15)
    refused = app("connect").get("error", "")
    expect("no connection while the released app is connected", "旧版" in refused, refused)
    if s.WINDOWS:
        other.kill()
    else:
        s.run("sudo", "-n", "pkill", "-f", "released.json", check=False)
    other.wait(timeout=15)
    until(lambda: RELEASED_TUNNEL not in psutil.net_if_stats(), 15)

    first = app("connect")
    expect("connect", until(lambda: s.phase() == "connected", 25) is not None, first.get("error", ""))
    expect("AI leaves through the home gateway", fetch(s.AI_NAME) == "home")

    print("SESSION -- the service is killed")
    before = service()
    s.kill_image(s.HELPER)
    s.kill_image(s.CORE)
    # The system may have it back within seconds, so what counts is who
    # answers until then: nobody, or the home gateway, never the real site.
    answers, back = {s.AI_NAME: [], s.AI_ADDRESS: []}, threading.Event()

    def ask(host):
        while not back.is_set():
            answers[host].append(fetch(host, timeout=2))
            time.sleep(0.1)

    asking = [threading.Thread(target=ask, args=(host,)) for host in answers]
    for thread in asking:
        thread.start()
    took = until(lambda: service() not in (None, before) and s.phase() == "connected", 45)
    back.set()
    for thread in asking:
        thread.join()
    direct = {host: [a[:60] for a in got if a not in (None, "home")] for host, got in answers.items()}
    expect("AI is blocked at first", all(got[0] is None for got in answers.values()))
    expect("AI never went out directly", not any(direct.values()),
           direct if any(direct.values()) else f"{[len(got) for got in answers.values()]} tries")
    expect("the system starts it again and it reconnects", took is not None, f"{took and round(took, 1)} s")
    expect("AI leaves through the home gateway", fetch(s.AI_NAME) == "home")

    print("SESSION -- installed again while connected")
    expect("the package installs", install(TESTED))
    expect("it reconnects by itself", until(lambda: s.phase() == "connected", 30) is not None)
    expect("AI leaves through the home gateway", fetch(s.AI_NAME) == "home")

    print("SESSION -- uninstalled while connected")
    expect("it uninstalls", uninstall())
    expect("the account was signed out", s.Accounts.token is None)
    left = files_left()
    expect("no file is left", not left, left)
    expect("no service is left", service() is None)
    if s.WINDOWS:
        entry = powershell("Test-Path HKLM:\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\TonoLite_is1")
        expect("Windows no longer lists it", entry == "False", entry)
    else:
        expect("macOS no longer lists it", ID not in s.run("pkgutil", "--pkgs"))
    expect("the firewall and DNS are as before", network() == network_before, network())
    expect("AI is direct again", until(lambda: opens("api.anthropic.com"), 15) is not None)
    expect("an ordinary site is direct", fetch("example.com"))
    expect("the released app is as before", released() == released_before)
    updates_itself()
    expect("the firewall and DNS are as before", network() == network_before, network())


def forget_keychain():
    """Without a certificate each build is a different program to the
    keychain, which would ask at the screen before showing it an entry."""
    while subprocess.run(["security", "delete-generic-password", "-s", "Tono Lite"], capture_output=True).returncode == 0:
        pass


# Until the first install the node's core comes from the session folder.
installed, s.CORE = s.CORE, os.path.join(s.FOLDER, os.path.basename(s.CORE))
prepare_node = s.prepare


def prepare():
    prepare_node()
    if not s.WINDOWS:
        # session.py's copy left its installation id.
        forget_keychain()
    s.CORE = installed


s.prepare = prepare
s.play(scenario)
