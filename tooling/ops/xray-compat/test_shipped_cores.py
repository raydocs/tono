"""The compatibility list must name every core the current builds pin."""
import re
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]
PINS = {
    "tooling/scripts/prepare-macos-sing-box.sh": r"candidates/(v[\w.-]+)\.json",
    "tooling/scripts/prepare-windows-sing-box.sh": r"candidates/(v[\w.-]+)\.json",
    "apps/android/supply-chain/sing-box/sing-box.pin": r"(?m)^SING_BOX_TAG=(\S+)",
    "apps/ios/supply-chain/sing-box.pin": r"(?m)^SING_BOX_TAG=(\S+)",
}


class ShippedCores(unittest.TestCase):
    def test_every_pinned_core_is_listed(self) -> None:
        lines = (REPO / "tooling/ops/xray-compat/shipped-cores.txt").read_text().splitlines()
        listed = {line for line in lines if line and not line.startswith("#")}
        for path, pattern in PINS.items():
            found = set(re.findall(pattern, (REPO / path).read_text()))
            self.assertTrue(found, f"no core version found in {path}")
            self.assertLessEqual(found, listed, f"{path} ships a core missing from shipped-cores.txt")


if __name__ == "__main__":
    unittest.main()
