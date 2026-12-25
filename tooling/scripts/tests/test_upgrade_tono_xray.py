#!/usr/bin/env python3
"""upgrade-tono-xray.sh against stand-ins for Xray, systemd and the exit agent."""
from __future__ import annotations

import hashlib
import json
import os
import subprocess
import tempfile
import unittest
import zipfile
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
  show) echo 4242 ;;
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


class UpgradeTonoXray(unittest.TestCase):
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
        self.zip = self.tmp / "Xray-linux-64.zip"
        with zipfile.ZipFile(self.zip, "w") as archive:
            archive.writestr("xray", self.fake(FAKE_XRAY, "26.12.22"))
        digest = hashlib.sha256(self.zip.read_bytes()).hexdigest()
        script = (REMOTE / "upgrade-tono-xray.sh").read_text()
        for name, value in (("SHA256_X86_64", digest), ("ROOT", self.root), ("HY2_ROOT", self.hy2),
                            ("AGENT", self.agent), ("LOCK", self.tmp / "lock")):
            before = next(line for line in script.splitlines() if line.startswith(f"{name}="))
            script = script.replace(f"\n{before}\n", f'\n{name}="{value}"\n', 1)
        self.script = self.tmp / "upgrade-tono-xray.sh"
        self.executable(self.script, script)
        (self.tmp / "exit_metering_config.py").write_text((REMOTE / "exit_metering_config.py").read_text())
        self.env = {**os.environ, "PATH": f"{stubs}:{os.environ['PATH']}", "TONO_UPGRADE_SETTLE_SEC": "0"}

    def fake(self, body: str, version: str) -> str:
        return body.replace("VERSION", version).replace("STATE", str(self.state)).replace("ROOT", str(self.root))

    @staticmethod
    def executable(path: Path, body: str) -> None:
        path.write_text(body)
        path.chmod(0o755)

    def run_script(self, *arguments: str) -> tuple[int, str]:
        result = subprocess.run(["bash", str(self.script), *arguments], env=self.env,
                                capture_output=True, text=True, timeout=60)
        return result.returncode, result.stdout + result.stderr

    def apply(self, *extra: str) -> tuple[int, str]:
        return self.run_script("apply", "--artifact", str(self.zip), "--clients-ready", *extra)

    def calls(self) -> str:
        path = self.state / "calls"
        return path.read_text() if path.exists() else ""

    def current(self) -> Path:
        return (self.root / "current").resolve()

    def up(self, unit: str) -> bool:
        return (self.state / f"up-{unit}").exists()

    def assert_untouched(self) -> None:
        self.assertEqual(self.current(), self.old.resolve())
        self.assertNotIn("restart", self.calls())
        self.assertEqual([path.name for path in (self.root / "releases").iterdir()], ["old"])
        self.assertTrue(self.up("tono-hy2.service") and self.up("tono-exit-agent.timer"))

    def test_upgrade_and_rollback_without_hy2(self) -> None:
        code, output = self.apply()
        self.assertEqual(code, 0, output)
        self.assertNotEqual(self.current(), self.old.resolve())
        config = json.loads((self.current() / "config.json").read_text())
        self.assertEqual(config["inbounds"][0]["port"], 443)
        self.assertNotIn("tono-hy2", [inbound.get("tag") for inbound in config["inbounds"]])
        self.assertTrue(self.up("tono-hy2.service") and self.up("tono-exit-agent.timer"))
        self.assertEqual(self.apply()[0], 1)  # already there
        code, output = self.run_script("rollback")
        self.assertEqual(code, 0, output)
        self.assertEqual(self.current(), self.old.resolve())
        self.assertEqual((self.state / "accounts").read_text().strip(), "3")
        self.assertEqual(json.loads((self.old / "config.json").read_text()), self.config)

    def test_moving_hy2_carries_its_settings_and_rollback_restores_the_service(self) -> None:
        code, output = self.apply("--move-hy2")
        self.assertEqual(code, 0, output)
        self.assertFalse(self.up("tono-hy2.service"))
        inbound = json.loads((self.current() / "config.json").read_text())["inbounds"][-1]
        self.assertEqual((inbound["tag"], inbound["port"]), ("tono-hy2", 8443))
        stream = inbound["streamSettings"]
        certificate = stream["tlsSettings"]["certificates"][0]
        self.assertEqual(Path(certificate["certificateFile"]).read_text(), "cert.pem")
        self.assertEqual(Path(certificate["keyFile"]).stat().st_mode & 0o777, 0o640)
        self.assertEqual(stream["hysteriaSettings"]["masquerade"]["url"], "https://front.test/")
        self.assertEqual(stream["finalmask"]["quicParams"],
                         {"brutalUp": "500 mbps", "brutalDown": "500 mbps"})
        self.assertEqual(self.run_script("rollback")[0], 0)
        self.assertTrue(self.up("tono-hy2.service"))

    def test_any_failure_after_the_switch_goes_back(self) -> None:
        for fault in ("agent-fails-26.12.22", "api-down-26.12.22"):
            with self.subTest(fault):
                (self.state / fault).touch()
                code, output = self.apply("--move-hy2")
                self.assertEqual(code, 1, output)
                self.assertIn("back on the previous release", output)
                self.assertEqual(self.current(), self.old.resolve())
                self.assertEqual([p.name for p in (self.root / "releases").iterdir()], ["old"])
                self.assertTrue(self.up("tono-hy2.service") and self.up("tono-exit-agent.timer"))
                (self.state / fault).unlink()

    def test_a_node_that_cannot_go_back_says_so(self) -> None:
        (self.state / "agent-fails-26.12.22").touch()
        (self.state / "api-down-26.3.27").touch()
        code, output = self.apply()
        self.assertEqual(code, 2, output)
        self.assertIn("by hand", output)

    def test_refusals_change_nothing(self) -> None:
        cases = {
            "clients not confirmed": lambda: self.run_script("apply", "--artifact", str(self.zip)),
            "agent already failing": lambda: self.fault("agent-fails-26.3.27"),
            "agent too old": lambda: self.rewrite(self.agent, "old agent\n"),
            "wrong artifact": lambda: self.rewrite(self.zip, "not the release"),
            "unknown hy2 settings": lambda: self.rewrite(
                self.hy2 / "current" / "config.yaml", "listen: :1-2\n", "--move-hy2"),
            "rejected config": lambda: self.rewrite(self.old / "config.json", json.dumps(
                {**self.config, "remarks": "reject-me"})),
        }
        for name, attempt in cases.items():
            with self.subTest(name):
                code, output = attempt()
                self.assertEqual(code, 1, output)
                self.assert_untouched()

    def fault(self, name: str) -> tuple[int, str]:
        (self.state / name).touch()
        try:
            return self.apply()
        finally:
            (self.state / name).unlink()

    def rewrite(self, path: Path, body: str, *extra: str) -> tuple[int, str]:
        original = path.read_bytes()
        path.write_text(body)
        try:
            return self.apply(*extra)
        finally:
            path.write_bytes(original)


if __name__ == "__main__":
    unittest.main()
