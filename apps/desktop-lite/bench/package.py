"""The test installer on a throwaway machine, beside the released app.

python package.py <session folder> <installer> <installer with the debug app>

Installs the first, installs the second over it (its app can sign in at
session.py's server), connects, ends the service, installs again while
connected, and uninstalls while connected. The released app must stay as it
was, and nothing of the light one may be left. Needs administrator or root:
only for a hosted CI runner.
"""

import hashlib
import json
import os
import subprocess
import sys
import time

import psutil

import session as s

PLAIN, TESTED = sys.argv[2:4]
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
    expect("signing in works", answer.get("account", {}).get("routes") == list(s.ROUTES), answer.get("error", ""))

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
    expect("AI stays blocked", not opens(s.AI_NAME) and not opens(s.AI_ADDRESS))
    took = until(lambda: service() not in (None, before) and s.phase() == "connected", 45)
    expect("the system starts it again and it reconnects", took is not None, f"{took and round(took, 1)} s")
    expect("AI leaves through the home gateway", fetch(s.AI_NAME) == "home")

    print("SESSION -- installed again while connected")
    expect("the package installs", install(TESTED))
    expect("it reconnects by itself", until(lambda: s.phase() == "connected", 30) is not None)
    expect("AI leaves through the home gateway", fetch(s.AI_NAME) == "home")

    print("SESSION -- uninstalled while connected")
    expect("it uninstalls", uninstall())
    expect("the account was signed out", s.Accounts.token is None)
    left = [f for f in FILES if subprocess.run([*s.SUDO, *(["cmd", "/c", "dir", f] if s.WINDOWS else ["ls", "-d", f])],
                                               capture_output=True).returncode == 0]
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


# Until the first install the node's core comes from the session folder.
installed, s.CORE = s.CORE, os.path.join(s.FOLDER, os.path.basename(s.CORE))
prepare_node = s.prepare


def prepare():
    prepare_node()
    if not s.WINDOWS:
        # session.py's copy left its installation id. Without a certificate
        # each build is a different program to the keychain, which would ask
        # at the screen before showing it to this one.
        while subprocess.run(["security", "delete-generic-password", "-s", "Tono Lite"], capture_output=True).returncode == 0:
            pass
    s.CORE = installed


s.prepare = prepare
s.play(scenario)
