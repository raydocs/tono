#!/usr/bin/env python3
"""Change deployed exits one at a time, from the machine that manages them.

    node-rollout.py list                       the exits the ops hub knows
    node-rollout.py check [HOST ...]           read-only; every exit without HOST
    node-rollout.py patch HOST                 the security patch (Xray restarts once)
    node-rollout.py undo-patch HOST
    node-rollout.py kernel HOST                install the newest kernel, no reboot
    node-rollout.py reboot HOST                reboot, wait, start the agent, check
    node-rollout.py upgrade HOST --clients-ready    Xray v26.12.22
    node-rollout.py undo-upgrade HOST

HOST is an address or a name from `list`. Each command sends the scripts from this
checkout to a root-only temporary directory on the exit, runs one, and removes them.
The work and the way back live in remote/patch-tono-node-security.sh and
remote/upgrade-tono-xray.sh; NODE_PROVISIONING.md has the order to use them in.

An exit is reached through your SSH alias `tono-HOST` if that works, else through
the ops hub, which holds a credential for every exit. No credential is printed or
leaves the hub, and an exit whose host key is not pinned there is refused.

Exit 0: done. 1: refused, or it failed and the exit is back as it was. 2: the exit
needs a person now. 3: the connection broke; run `check` to see where it stands.
"""
from __future__ import annotations

import argparse
import hashlib
import io
import json
import re
import shlex
import subprocess
import sys
import tarfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
HUB_SSH = "tono-199.30.91.172"
SSH = ["ssh", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", "-o", "ConnectTimeout=15",
       "-o", "ServerAliveInterval=15"]
PAYLOAD = [HERE / "remote" / name for name in (
    "tono-node-lib.sh", "patch-tono-node-security.sh", "upgrade-tono-xray.sh",
    "disable-node-mptcp.sh", "exit_metering_config.py",
)] + [REPO / "services/exit-agent/reconcile_and_report.py"]
ZIPS = {"x86_64": "Xray-linux-64.zip", "aarch64": "Xray-linux-arm64-v8a.zip"}
CONNECTION_BROKE = 3

LIST_ON_HUB = r"""
import json
for n in json.load(open("/opt/tono-ops/nodes.secrets.json"))["nodes"]:
    print(json.dumps({"name": n.get("name"), "host": n.get("host")}))
"""
# Runs on the hub. stdin and the exit code pass straight through to the exit.
RELAY_ON_HUB = r"""
import json, os, sys
host, command = sys.argv[1:]
found = [n for n in json.load(open("/opt/tono-ops/nodes.secrets.json"))["nodes"] if n.get("host") == host]
if len(found) != 1:
    sys.exit("the hub does not know this exit")
n = found[0]
options = ["-o", "StrictHostKeyChecking=yes", "-o", "UserKnownHostsFile=/opt/tono-ops/tono-collector-known-hosts",
           "-o", "LogLevel=ERROR", "-o", "ConnectTimeout=15", "-o", "ServerAliveInterval=15",
           "-p", str(n.get("port", 22)), "%s@%s" % (n.get("user", "root"), host), command]
if n.get("key"):
    argv = ["ssh", "-i", "/opt/tono-ops/tono-collector", "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes"]
else:
    os.environ["SSHPASS"] = n.get("password", "")
    argv = ["sshpass", "-e", "ssh"]
os.execvp(argv[0], argv + options)
"""


def die(message: str) -> None:
    raise SystemExit(f"node-rollout: {message}")


def python_command(program: str, *arguments: str) -> str:
    return shlex.join(["python3", "-c", program, *arguments])


def fleet() -> list[dict]:
    result = subprocess.run([*SSH, HUB_SSH, python_command(LIST_ON_HUB)], capture_output=True, text=True)
    if result.returncode:
        die(f"the ops hub ({HUB_SSH}) did not answer: {result.stderr.strip()[-300:]}")
    return [json.loads(line) for line in result.stdout.splitlines()]


class Exit:
    def __init__(self, host: str) -> None:
        self.host = host
        self.alias = next((alias for alias in (f"tono-dmit-{host}", f"tono-{host}") if self._answers(alias)), None)

    @staticmethod
    def _answers(alias: str) -> bool:
        # Without a Host entry in the SSH config the alias resolves to itself.
        resolved = subprocess.run(["ssh", "-G", alias], capture_output=True, text=True).stdout
        if f"hostname {alias}\n" in resolved:
            return False
        return subprocess.run([*SSH, alias, "true"], capture_output=True).returncode == 0

    def run(self, command: str, stdin: bytes = b"", capture: bool = False) -> subprocess.CompletedProcess:
        argv = [*SSH, self.alias, command] if self.alias else \
            [*SSH, HUB_SSH, python_command(RELAY_ON_HUB, self.host, command)]
        return subprocess.run(argv, input=stdin, stdout=subprocess.PIPE if capture else None)

    def script(self, name: str, *arguments: str, extra: Path | None = None) -> int:
        """Send the scripts, run one, remove them."""
        packed = io.BytesIO()
        with tarfile.open(fileobj=packed, mode="w:gz") as archive:
            for path in [*PAYLOAD, *([extra] if extra else [])]:
                archive.add(path, arcname=path.name, filter=_as_root)
        inner = shlex.join(["bash", f"./{name}", *arguments])
        command = ("umask 077; d=$(mktemp -d /root/tono-rollout.XXXXXX) && cd \"$d\" && tar -xzf - && "
                   f"{inner} </dev/null; code=$?; cd /; rm -rf \"$d\"; exit $code")
        code = self.run(f"bash -c {shlex.quote(command)}", packed.getvalue()).returncode
        # The scripts only use 0 to 2; ssh and sshpass report their own trouble above that.
        return code if code in (0, 1, 2) else CONNECTION_BROKE


def _as_root(info: tarfile.TarInfo) -> tarfile.TarInfo:
    info.uid = info.gid = 0
    info.uname = info.gname = "root"
    return info


def xray_zip(machine: str) -> Path:
    """The official release zip, downloaded once and checked against the pinned digest."""
    if machine not in ZIPS:
        die(f"unsupported architecture {machine!r}")
    script = (HERE / "remote/upgrade-tono-xray.sh").read_text()
    version = re.search(r'^VERSION="(.+)"$', script, re.M).group(1)
    digest = re.search(rf'^SHA256_{machine.upper()}="(.+)"$', script, re.M).group(1)
    path = Path.home() / ".cache/tono/xray" / version / ZIPS[machine]
    if not path.exists():
        path.parent.mkdir(parents=True, exist_ok=True)
        url = f"https://github.com/XTLS/Xray-core/releases/download/{version}/{ZIPS[machine]}"
        print(f"downloading {url}", flush=True)
        partial = path.with_suffix(".partial")
        subprocess.run(["curl", "-fsSL", "--retry", "3", "-o", str(partial), url], check=True)
        partial.replace(path)
    if hashlib.sha256(path.read_bytes()).hexdigest() != digest:
        path.unlink()
        die("the downloaded Xray is not the pinned release; it was removed")
    return path


def reboot(node: Exit, wait: float = 600) -> int:
    boot_id = "cat /proc/sys/kernel/random/boot_id"
    before = node.run(boot_id, capture=True)
    if before.returncode:
        return CONNECTION_BROKE
    print("rebooting (customers on this exit are offline until it is back)", flush=True)
    node.run("systemctl reboot")
    deadline = time.time() + wait
    while time.time() < deadline:
        time.sleep(10)
        now = node.run(boot_id, capture=True)
        if now.returncode == 0 and now.stdout.strip() and now.stdout != before.stdout:
            break
    else:
        print("the exit did not come back; open the provider's console", file=sys.stderr)
        return 2
    # Its timer has been seen without a next run after a restart.
    node.run("systemctl restart tono-exit-agent.timer; systemctl start tono-exit-agent.service; sleep 5; uname -r")
    return node.script("patch-tono-node-security.sh", "check")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("command", choices=("list", "check", "patch", "undo-patch", "kernel", "reboot",
                                            "upgrade", "undo-upgrade"))
    parser.add_argument("host", nargs="*")
    parser.add_argument("--clients-ready", action="store_true",
                        help="no customer build has a sing-box older than 1.15.0-beta.5 any more")
    options = parser.parse_args(argv)

    if options.command not in ("list", "check") and len(options.host) != 1:
        die("name exactly one exit")
    if options.command == "upgrade" and not options.clients_ready:
        die("refused: customers on an older sing-box lose this exit; pass --clients-ready once none are left")
    known = fleet()
    if options.command == "list":
        for entry in known:
            print(f"{entry['host']}\t{entry['name']}")
        return 0
    chosen = []
    for wanted in options.host or [entry["host"] for entry in known]:
        found = [entry for entry in known if wanted in (entry["host"], entry["name"])]
        if len(found) != 1:
            die(f"{wanted!r} is not one exit in `list`")
        chosen.append(found[0])

    if options.command == "check":
        codes = []
        for entry in chosen:
            print(f"\n== {entry['name']} ({entry['host']})", flush=True)
            codes.append(Exit(entry["host"]).script("patch-tono-node-security.sh", "check"))
        return max(codes, default=0)

    entry = chosen[0]
    print(f"== {entry['name']} ({entry['host']}): {options.command}", flush=True)
    node = Exit(entry["host"])
    if options.command == "reboot":
        return reboot(node)
    if options.command == "upgrade":
        machine = node.run("uname -m", capture=True).stdout.decode().strip()
        if not machine:
            return CONNECTION_BROKE
        artifact = xray_zip(machine)
        code = node.script("upgrade-tono-xray.sh", "apply", "--artifact", artifact.name, "--clients-ready",
                           extra=artifact)
        if code == 0:
            print(f"to undo: node-rollout.py undo-upgrade {entry['host']}")
        return code
    name, argument = {
        "patch": ("patch-tono-node-security.sh", "apply"),
        "undo-patch": ("patch-tono-node-security.sh", "rollback"),
        "kernel": ("patch-tono-node-security.sh", "kernel"),
        "undo-upgrade": ("upgrade-tono-xray.sh", "rollback"),
    }[options.command]
    code = node.script(name, argument)
    if code == 0 and options.command == "patch":
        print(f"to undo: node-rollout.py undo-patch {entry['host']}")
    return code


if __name__ == "__main__":
    raise SystemExit(main())
