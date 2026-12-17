"""Unit tests for Station 2 provisioning helpers (`deploy/cli/station.py`)."""

from __future__ import annotations

import subprocess
import unittest

from deploy.cli.station import (
    HOOK_END,
    HOOK_START,
    STAT_SHIM_SCRIPT,
    build_openwrt_wan_block_snippet,
    patch_pulsar_boot_sh,
    patch_pulsar_supervise_sh,
    select_pulsar_asset,
    set_state_conf_key,
    unpatch_pulsar_boot_sh,
    unpatch_pulsar_supervise_sh,
)


class StationHelpersTests(unittest.TestCase):
    def test_patch_and_unpatch_boot_sh_is_idempotent(self) -> None:
        orig = "#!/bin/sh\nset -e\n/data/pulsar/supervise.sh &\n"
        once = patch_pulsar_boot_sh(orig)
        twice = patch_pulsar_boot_sh(once)
        self.assertEqual(once, twice)
        self.assertIn(HOOK_START, once)
        self.assertIn("/data/camilladsp/watchdog.sh", once)
        self.assertTrue(once.startswith("#!/bin/sh\n"))

        restored = unpatch_pulsar_boot_sh(once)
        self.assertNotIn(HOOK_START, restored)
        self.assertNotIn(HOOK_END, restored)
        self.assertIn("/data/pulsar/supervise.sh &", restored)

    def test_patch_and_unpatch_supervise_sh_is_idempotent(self) -> None:
        orig = "#!/bin/sh\nexec /data/pulsar/pulsar\n"
        once = patch_pulsar_supervise_sh(orig)
        twice = patch_pulsar_supervise_sh(once)
        self.assertEqual(once, twice)
        self.assertIn("ALSA_CONFIG_PATH=/data/camilladsp/asound.conf", once)
        self.assertIn("exec /data/pulsar/pulsar", once)

        restored = unpatch_pulsar_supervise_sh(once)
        self.assertNotIn("ALSA_CONFIG_PATH", restored)
        self.assertIn("exec /data/pulsar/pulsar", restored)

    def test_set_state_conf_key_inserts_and_updates(self) -> None:
        added = set_state_conf_key("volume=40\n", "auto_update", "0")
        self.assertEqual(added, "volume=40\nauto_update=0\n")

        replaced = set_state_conf_key("volume=40\nauto_update=1\nfoo=bar\n", "auto_update", "0")
        self.assertEqual(replaced, "volume=40\nauto_update=0\nfoo=bar\n")

    def test_select_pulsar_asset_matches_host_arch(self) -> None:
        assets = [
            {"name": "pulsar-macos-arm64.tar.gz", "browser_download_url": "https://example.com/mac-arm64.tar.gz"},
            {"name": "pulsar-linux-amd64.tar.gz", "browser_download_url": "https://example.com/linux-amd64.tar.gz"},
            {"name": "pulsar-linux-arm64.tar.gz", "browser_download_url": "https://example.com/linux-arm64.tar.gz"},
            {"name": "checksums.txt", "browser_download_url": "https://example.com/checksums.txt"},
        ]
        self.assertEqual(
            select_pulsar_asset(assets, "darwin", "arm64"),
            ("pulsar-macos-arm64.tar.gz", "https://example.com/mac-arm64.tar.gz"),
        )
        self.assertEqual(
            select_pulsar_asset(assets, "linux", "x86_64"),
            ("pulsar-linux-amd64.tar.gz", "https://example.com/linux-amd64.tar.gz"),
        )
        self.assertEqual(
            select_pulsar_asset(assets, "linux", "aarch64"),
            ("pulsar-linux-arm64.tar.gz", "https://example.com/linux-arm64.tar.gz"),
        )

    def test_openwrt_snippet_uses_uppercase_mac(self) -> None:
        snippet = build_openwrt_wan_block_snippet("aa:bb:cc:dd:ee:ff")
        self.assertIn("src_mac='AA:BB:CC:DD:EE:FF'", snippet)
        self.assertIn("ENGRAM-Station-Block-WAN", snippet)

    def test_stat_shim_is_valid_posix_sh(self) -> None:
        res = subprocess.run(["sh", "-n"], input=STAT_SHIM_SCRIPT, text=True, capture_output=True, check=False)
        self.assertEqual(res.returncode, 0, msg=res.stderr)


if __name__ == "__main__":
    unittest.main()
