"""Unit tests for deploy.cli.toolchains (detection, version comparison, interactive install/update)."""

from __future__ import annotations

import unittest
from unittest import mock

from deploy.cli.config_store import DeploymentConfig, HostInfo
from deploy.cli import toolchains


class ToolchainTests(unittest.TestCase):
    def test_parse_version_variants(self) -> None:
        self.assertEqual(toolchains.parse_version("rustc 1.93.0 (254b59607 2026-01-19)"), (1, 93, 0))
        self.assertEqual(toolchains.parse_version("v22.14.0"), (22, 14, 0))
        self.assertEqual(toolchains.parse_version("codex-cli 0.42.1"), (0, 42, 1))
        self.assertEqual(toolchains.parse_version("Chromium 135.0.7049.52"), (135, 0, 7049))
        self.assertEqual(toolchains.parse_version("Brave Browser 135.1.77.95"), (135, 1, 77))
        self.assertEqual(toolchains.parse_version("Google Chrome 134.0"), (134, 0, 0))
        self.assertIsNone(toolchains.parse_version("no version here"))

    def test_required_component_keys_by_topology(self) -> None:
        hybrid_all = DeploymentConfig(mode="hybrid", core="host", browser="host", ml_worker="docker")
        self.assertEqual(toolchains.required_component_keys(hybrid_all), ["rust", "node", "codex", "browser"])

        hybrid_docker_browser = DeploymentConfig(mode="hybrid", core="host", browser="docker", ml_worker="docker")
        self.assertEqual(toolchains.required_component_keys(hybrid_docker_browser), ["rust", "node", "codex"])

        docker_full = DeploymentConfig(mode="docker", core="docker", browser="docker", ml_worker="docker", t3_bridge="disabled")
        self.assertEqual(toolchains.required_component_keys(docker_full), [])

    def test_detect_node_status_outdated_and_ok(self) -> None:
        with mock.patch("deploy.cli.toolchains.shutil.which", side_effect=lambda x: f"/usr/bin/{x}"), \
             mock.patch("deploy.cli.toolchains._capture_stdout", return_value="v20.11.1"):
            st = toolchains.detect_node_status()
            self.assertEqual(st.state, "outdated")
            self.assertEqual(st.installed_version, (20, 11, 1))
            self.assertEqual(st.target_version, (22, 0, 0))

        with mock.patch("deploy.cli.toolchains.shutil.which", side_effect=lambda x: f"/usr/bin/{x}"), \
             mock.patch("deploy.cli.toolchains._capture_stdout", return_value="v22.15.0"):
            st = toolchains.detect_node_status()
            self.assertEqual(st.state, "ok")
            self.assertEqual(st.installed_version, (22, 15, 0))

    def test_detect_codex_status_remote_update(self) -> None:
        with mock.patch("deploy.cli.toolchains.shutil.which", return_value="/usr/local/bin/codex"), \
             mock.patch("deploy.cli.toolchains._capture_stdout", return_value="codex-cli 0.30.0"), \
             mock.patch("deploy.cli.toolchains._check_npm_latest_version", return_value=(0, 35, 2)):
            st = toolchains.detect_codex_status(check_remote=True)
            self.assertEqual(st.state, "outdated")
            self.assertEqual(st.installed_version, (0, 30, 0))
            self.assertEqual(st.target_version, (0, 35, 2))

    def test_ensure_host_toolchains_prompts_and_dispatches(self) -> None:
        dep = DeploymentConfig(mode="hybrid", core="host", browser="host", ml_worker="docker")
        host = HostInfo(os_name="linux", arch="x86_64", docker_arch="amd64", is_ubuntu_debian=True)

        initial = [
            toolchains.ComponentStatus(key="rust", label="Rust (rustc/cargo)", state="outdated", installed_version=(1, 80, 0), target_version=(1, 85, 0)),
            toolchains.ComponentStatus(key="node", label="Node.js + npm", state="ok", installed_version=(22, 14, 0)),
            toolchains.ComponentStatus(key="codex", label="Codex CLI (@openai/codex)", state="missing"),
            toolchains.ComponentStatus(key="browser", label="Browser (Chromium/Brave/Chrome)", state="missing"),
        ]

        # Approve Rust update (True), decline Codex install (False), approve Browser install (True)
        answers = iter([True, False, True])

        def fake_prompt_bool(_q: str, _d: bool) -> bool:
            return next(answers)

        def fake_prompt_choice(_t: str, _opts: list[tuple[str, str]], _d: str) -> str:
            return "brave"

        with mock.patch("deploy.cli.toolchains.inspect_host_toolchains", return_value=initial), \
             mock.patch("deploy.cli.toolchains.install_or_update_rust", return_value=True) as m_rust, \
             mock.patch("deploy.cli.toolchains.install_or_update_codex", return_value=True) as m_codex, \
             mock.patch("deploy.cli.toolchains.install_or_update_browser", return_value=True) as m_browser, \
             mock.patch("deploy.cli.toolchains.detect_rust_status", return_value=toolchains.ComponentStatus(key="rust", label="Rust (rustc/cargo)", state="ok", installed_version=(1, 93, 0))), \
             mock.patch("deploy.cli.toolchains.detect_browser_status", return_value=toolchains.ComponentStatus(key="browser", label="Browser (brave)", state="ok", installed_version=(135, 1, 77), browser_kind="brave")), \
             mock.patch("deploy.cli.toolchains.shutil.which", return_value=None):
            result = toolchains.ensure_host_toolchains(
                dep,
                host,
                prompt_bool=fake_prompt_bool,
                prompt_choice=fake_prompt_choice,
                non_interactive=False,
            )

        m_rust.assert_called_once_with(host, update=True)
        m_codex.assert_not_called()
        m_browser.assert_called_once_with(host, "brave", update=False)
        self.assertEqual([s.state for s in result], ["ok", "ok", "missing", "ok"])


if __name__ == "__main__":
    unittest.main()
