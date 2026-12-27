#!/usr/bin/env python3
"""patch-tono-node-security.sh against stand-ins for Xray, systemd and the exit agent."""
from __future__ import annotations

import json
import unittest

from fake_exit_node import FakeNode

NEW_AGENT = "new agent\n"


class PatchTonoNodeSecurity(FakeNode):
    def setUp(self) -> None:
        super().setUp()
        self.mptcp, self.dropin = self.tmp / "mptcp", self.tmp / "99-tono-mptcp.conf"
        self.mptcp.write_text("1\n")
        self.paths |= {"MPTCP_DROPIN": self.dropin, "DROPIN": self.dropin}
        self.install_scripts("patch-tono-node-security.sh", "disable-node-mptcp.sh")
        for name in ("patch-tono-node-security.sh", "disable-node-mptcp.sh"):
            path = self.tmp / name
            path.write_text(path.read_text().replace("/proc/sys/net/mptcp/enabled", str(self.mptcp)))
        stubs = self.tmp / "bin"
        self.executable(stubs / "sysctl", f'#!/bin/sh\necho "${{2#*=}}" > {self.mptcp}\n')
        # `ss -M` reports MPTCP listeners; any other call, a plain one.
        self.executable(stubs / "ss", f"""#!/bin/sh
case "$2" in *M*) [ "$(cat {self.mptcp})" = 0 ] || echo 'LISTEN users:(("xray",pid=1))' ;; *) echo LISTEN ;; esac
""")
        self.script = self.tmp / "patch-tono-node-security.sh"
        (self.tmp / "reconcile_and_report.py").write_text(NEW_AGENT)
        self.old_agent = self.agent.read_text()
        self.config_path = self.old / "config.json"

    def assert_as_before(self) -> None:
        self.assertEqual(json.loads(self.config_path.read_text()), self.config)
        self.assertEqual(self.agent.read_text(), self.old_agent)
        self.assertEqual(self.mptcp.read_text().strip(), "1")
        self.assertFalse(self.dropin.exists())
        self.assertTrue(self.up("tono-exit-agent.timer"))
        self.assertEqual((self.state / "accounts").read_text().strip(), "3")

    def test_patch_check_and_rollback(self) -> None:
        code, output = self.run_script("check")
        self.assertEqual((code, output.count("TODO")), (1, 3), output)
        self.assertNotIn("restart", self.calls())
        code, output = self.run_script("apply")
        self.assertEqual(code, 0, output)
        self.assertIn("tono-local-port-guard", self.config_path.read_text())
        self.assertEqual(self.agent.read_text(), NEW_AGENT)
        self.assertTrue(self.dropin.exists())
        self.assertEqual(self.calls().count("restart tono-xray"), 1)
        code, output = self.run_script("check")
        self.assertEqual(code, 0, output)
        # Again: no second disconnection, and the way back is still the first state.
        self.assertEqual(self.run_script("apply")[0], 0)
        self.assertEqual(self.calls().count("restart tono-xray"), 1)
        (self.tmp / "reconcile_and_report.py").write_text("newer agent\n")
        self.assertEqual(self.run_script("apply")[0], 0)
        code, output = self.run_script("rollback")
        self.assertEqual(code, 0, output)
        self.assert_as_before()
        self.assertEqual(self.run_script("rollback")[0], 1)

    def test_a_failure_after_the_switch_goes_back(self) -> None:
        # The new agent cannot finish a round; the old one could.
        path = self.tmp / "bin" / "systemctl"
        path.write_text(path.read_text().replace(
            "      echo 3 >", f"      ! grep -q 'new agent' {self.agent} || exit 1\n      echo 3 >"))
        code, output = self.run_script("apply")
        self.assertEqual(code, 1, output)
        self.assertIn("back to the state before the patch", output)
        self.assert_as_before()
        self.assertFalse((self.root / "security-patch").exists())

    def test_a_timer_without_a_next_run_is_not_a_success(self) -> None:
        (self.state / "timer-elapsed").touch()
        self.assertIn("FAIL  the exit agent", self.run_script("check")[1])
        self.assertEqual(self.run_script("apply")[0], 1)

    def test_a_node_that_cannot_go_back_says_so(self) -> None:
        path = self.tmp / "bin" / "systemctl"
        path.write_text(path.read_text().replace("  restart) ", "  restart) exit 1; "))
        code, output = self.run_script("apply")
        self.assertEqual(code, 2, output)
        self.assertIn("by hand", output)

    def test_refusals_restart_nothing(self) -> None:
        (self.state / "agent-fails-26.3.27").touch()
        self.assertEqual(self.run_script("apply")[0], 1)
        (self.state / "agent-fails-26.3.27").unlink()
        self.config["remarks"] = "reject-me"
        self.config_path.write_text(json.dumps(self.config))
        self.assertEqual(self.run_script("apply")[0], 1)
        self.assertNotIn("restart", self.calls())
        self.assert_as_before()


if __name__ == "__main__":
    unittest.main()
