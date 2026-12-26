#!/usr/bin/env python3
"""A deployed exit in a temporary directory, with stand-ins for Xray and systemd."""
from __future__ import annotations

import json
import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

REMOTE = Path(__file__).resolve().parents[1] / "remote"
HY2_CONFIG = (REMOTE / "manage-tono-hy2-node.sh").read_text().split(
    'cat >"$release/config.yaml" <<EOF\n')[1].split("\nEOF\n")[0]

# Holds accounts in a file, which systemctl empties on restart like a real Xray.
FAKE_XRAY = """#!/bin/bash
case "$1 ${2:-}" in
  version*) echo "Xray VERSION (fake)" ;;
  "run -test") grep -q reject-me "$4" && exit 1; exit 0 ;;
  "api statsquery") [[ ! -e STATE/api-down-VERSION ]] ;;
  "api inbounduser") n=$(cat STATE/accounts); python3 -c "import json; print(json.dumps({'users': [{'email': str(i)} for i in range($n)]}))" ;;
esac
"""
FAKE_SYSTEMCTL = """#!/bin/bash
echo "$*" >> STATE/calls
args=(); for a in "$@"; do [[ $a == --* ]] || args+=("$a"); done
verb=${args[0]}; unit=${args[1]:-}
case "$verb" in
  is-active) [[ -e STATE/up-$unit ]] ;;
  show) if [[ -e STATE/timer-elapsed && "$*" == *SubState* ]]; then echo elapsed; elif [[ "$*" == *Result* ]]; then echo success; else echo 4242; fi ;;
  cat) [[ ! -e STATE/no-agent ]] ;;
  restart) echo 0 > STATE/accounts; touch STATE/up-$unit ;;
  stop|disable) rm -f STATE/up-$unit ;;
  start|enable)
    touch STATE/up-$unit
    if [[ $unit == tono-exit-agent.service ]]; then
      version=$(ROOT/current/xray version | awk '{print $2}')
      [[ ! -e STATE/agent-fails-$version ]] || exit 1
      echo 3 > STATE/accounts
    fi ;;
esac
"""


class FakeNode(unittest.TestCase):
    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.tmp = Path(directory.name)
        self.state, self.root = self.tmp / "state", self.tmp / "tono-xray"
        self.hy2, self.agent = self.tmp / "tono-hy2", self.tmp / "agent.py"
        self.old = self.root / "releases" / "old"
        stubs = self.tmp / "bin"
        for directory in (self.state, self.old, self.hy2 / "current", stubs):
            directory.mkdir(parents=True)
        self.executable(self.old / "xray", self.fake(FAKE_XRAY, "26.3.27"))
        self.config = {"inbounds": [{"tag": "tono-vless", "port": 443, "protocol": "vless", "settings": {
            "clients": [{"id": "x"}]}}], "outbounds": [{"protocol": "freedom"}]}
        (self.old / "config.json").write_text(json.dumps(self.config))
        (self.root / "current").symlink_to(self.old)
        (self.state / "accounts").write_text("3")
        for unit in ("tono-xray.service", "tono-hy2.service", "tono-exit-agent.timer"):
            (self.state / f"up-{unit}").touch()
        for name in ("cert.pem", "key.pem"):
            (self.hy2 / "current" / name).write_text(name)
        (self.hy2 / "current" / "config.yaml").write_text(
            HY2_CONFIG.replace("$port", "8443").replace("$INSTALL_ROOT", str(self.hy2))
            .replace("$AUTH_HTTP_URL", "http://127.0.0.1:18765/auth").replace("$CERT_CN", "front.test") + "\n")
        self.agent.write_text('HY2_INBOUND_TAG = "tono-hy2"\n')
        self.executable(stubs / "systemctl", self.fake(FAKE_SYSTEMCTL, ""))
        self.executable(stubs / "ss", "#!/bin/sh\necho LISTEN\n")
        self.executable(stubs / "id", "#!/bin/sh\necho 0\n")
        self.executable(stubs / "chown", "#!/bin/sh\n")
        self.executable(stubs / "uname", "#!/bin/sh\necho x86_64\n")
        # The real one, minus the owner this test may not set.
        self.executable(stubs / "install", """#!/bin/bash
args=(); while (($#)); do case "$1" in -o|-g) shift 2 ;; *) args+=("$1"); shift ;; esac; done
exec /usr/bin/install "${args[@]}"
""")
        self.paths = {"ROOT": self.root, "HY2_ROOT": self.hy2, "AGENT": self.agent, "LOCK": self.tmp / "lock"}
        self.env = {**os.environ, "PATH": f"{stubs}:{os.environ['PATH']}", "TONO_UPGRADE_SETTLE_SEC": "0"}

    def fake(self, body: str, version: str) -> str:
        return body.replace("VERSION", version).replace("STATE", str(self.state)).replace("ROOT", str(self.root))

    @staticmethod
    def executable(path: Path, body: str) -> None:
        path.write_text(body)
        path.chmod(0o755)

    def install_scripts(self, *names: str) -> None:
        """Copy the scripts, with their fixed paths pointed into the temporary node."""
        for name in ("tono-node-lib.sh", "exit_metering_config.py", *names):
            script = (REMOTE / name).read_text()
            for variable, value in self.paths.items():
                script = re.sub(rf'^{variable}=.*$', f'{variable}="{value}"', script, flags=re.M)
            self.executable(self.tmp / name, script)

    def run_script(self, *arguments: str) -> tuple[int, str]:
        result = subprocess.run(["bash", str(self.script), *arguments], env=self.env,
                                capture_output=True, text=True, timeout=60)
        return result.returncode, result.stdout + result.stderr

    def calls(self) -> str:
        path = self.state / "calls"
        return path.read_text() if path.exists() else ""

    def current(self) -> Path:
        return (self.root / "current").resolve()

    def up(self, unit: str) -> bool:
        return (self.state / f"up-{unit}").exists()
