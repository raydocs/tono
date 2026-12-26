#!/usr/bin/env python3
"""node-rollout.py with an `ssh` that runs its command here instead of remotely."""
from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parents[1]
SECRET = "do-not-print-me"
# `ssh -G` answers like OpenSSH for an alias nobody configured.
FAKE_SSH = """#!/usr/bin/env python3
import os, sys
arguments = sys.argv[1:]
if arguments[0] == "-G":
    print("hostname " + arguments[1]); sys.exit()
target, command = arguments[-2:]
print(target, "password" if os.environ.get("SSHPASS") else "key", file=open("STATE/targets", "a"))
if target.endswith("192.0.2.9"):
    sys.exit(255)
os.execvp("sh", ["sh", "-c", command])
"""


class NodeRollout(unittest.TestCase):
    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.tmp = Path(directory.name)
        stubs = self.tmp / "bin"
        stubs.mkdir()
        (self.tmp / "nodes.json").write_text(json.dumps({"nodes": [
            {"name": "City · One", "host": "192.0.2.1", "password": SECRET},
            {"name": "City · Two", "host": "192.0.2.2", "key": True, "port": 2222},
            {"name": "City · Gone", "host": "192.0.2.9", "key": True},
        ]}))
        for name, body in (("ssh", FAKE_SSH), ("sshpass", '#!/bin/sh\nshift; exec "$@"\n')):
            (stubs / name).write_text(body.replace("STATE", str(self.tmp)))
            (stubs / name).chmod(0o755)
        # The scripts themselves are tested elsewhere; here one only says how it was called.
        remote = self.tmp / "tooling/scripts/remote"
        remote.mkdir(parents=True)
        source = (SCRIPTS / "node-rollout.py").read_text()
        for old, new in (("/opt/tono-ops/nodes.secrets.json", str(self.tmp / "nodes.json")),
                         ("/root/tono-rollout", str(self.tmp / "sent"))):
            self.assertIn(old, source)
            source = source.replace(old, new)
        (self.tmp / "tooling/scripts/node-rollout.py").write_text(source)
        agent = self.tmp / "services/exit-agent/reconcile_and_report.py"
        agent.parent.mkdir(parents=True)
        agent.write_text("agent\n")
        for name in ("tono-node-lib.sh", "disable-node-mptcp.sh", "exit_metering_config.py"):
            (remote / name).write_text("")
        for name in ("patch-tono-node-security.sh", "upgrade-tono-xray.sh"):
            (remote / name).write_text(f'echo "{name} $*"; test -f reconcile_and_report.py || exit 9\nexit "${{FAKE_CODE:-0}}"\n')
        self.env = {**os.environ, "PATH": f"{stubs}:{os.environ['PATH']}"}

    def run_tool(self, *arguments: str, **env: str) -> tuple[int, str]:
        result = subprocess.run([sys.executable, str(self.tmp / "tooling/scripts/node-rollout.py"), *arguments],
                                env={**self.env, **env}, capture_output=True, text=True, timeout=60)
        self.assertNotIn(SECRET, result.stdout + result.stderr)
        self.assertEqual(list(self.tmp.glob("sent*")), [])  # nothing left behind
        return result.returncode, result.stdout + result.stderr

    def test_reaches_exits_through_the_hub(self) -> None:
        self.assertIn("192.0.2.2\tCity · Two", self.run_tool("list")[1])
        code, output = self.run_tool("patch", "City · One")
        self.assertEqual(code, 0, output)
        self.assertIn("patch-tono-node-security.sh apply", output)
        self.assertIn("root@192.0.2.1 password", (self.tmp / "targets").read_text())
        self.assertIn("patch-tono-node-security.sh rollback", self.run_tool("undo-patch", "192.0.2.2")[1])
        self.assertIn("root@192.0.2.2 key", (self.tmp / "targets").read_text())
        self.assertIn("upgrade-tono-xray.sh rollback", self.run_tool("undo-upgrade", "192.0.2.2")[1])

    def test_exit_codes_pass_through(self) -> None:
        for code in ("1", "2"):
            self.assertEqual(self.run_tool("patch", "192.0.2.1", FAKE_CODE=code)[0], int(code))
        self.assertEqual(self.run_tool("patch", "192.0.2.9")[0], 3)
        self.assertEqual(self.run_tool("check")[0], 3)  # one unreachable exit is not a pass

    def test_refusals(self) -> None:
        for arguments in (("patch",), ("patch", "192.0.2.1", "192.0.2.2"), ("patch", "192.0.2.77"),
                          ("upgrade", "192.0.2.1")):
            self.assertNotEqual(self.run_tool(*arguments)[0], 0, arguments)
        targets = self.tmp / "targets"
        self.assertNotIn("root@", targets.read_text() if targets.exists() else "")


if __name__ == "__main__":
    unittest.main()
