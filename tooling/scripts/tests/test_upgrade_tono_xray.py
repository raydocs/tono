#!/usr/bin/env python3
"""upgrade-tono-xray.sh against stand-ins for Xray, systemd and the exit agent."""
from __future__ import annotations

import hashlib
import json
import unittest
import zipfile
from pathlib import Path

from fake_exit_node import FAKE_XRAY, FakeNode


class UpgradeTonoXray(FakeNode):
    def setUp(self) -> None:
        super().setUp()
        self.zip = self.tmp / "Xray-linux-64.zip"
        with zipfile.ZipFile(self.zip, "w") as archive:
            archive.writestr("xray", self.fake(FAKE_XRAY, "26.12.22"))
        digest = hashlib.sha256(self.zip.read_bytes()).hexdigest()
        self.paths |= {"SHA256_X86_64": digest}
        self.install_scripts("upgrade-tono-xray.sh")
        self.script = self.tmp / "upgrade-tono-xray.sh"

    def apply(self, *extra: str) -> tuple[int, str]:
        return self.run_script("apply", "--artifact", str(self.zip), "--clients-ready", *extra)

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

    def test_a_node_without_a_release_link_gets_one(self) -> None:
        (self.root / "current").unlink()
        self.old.rename(self.root / "current")
        code, output = self.apply()
        self.assertEqual(code, 0, output)
        self.assertEqual(self.run_script("rollback")[0], 0)
        self.assertEqual(self.current().name, "before-links")
        self.assertEqual(json.loads((self.current() / "config.json").read_text()), self.config)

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
