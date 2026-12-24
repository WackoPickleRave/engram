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
        self.assertEqual(toolchains.parse_version("opencode 1.2.3"), (1, 2, 3))
        self.assertEqual(toolchains.parse_version("Chromium 135.0.7049.52"), (135, 0, 7049))
        self.assertEqual(toolchains.parse_version("Brave Browser 135.1.77.95"), (135, 1, 77))
        self.assertEqual(toolchains.parse_version("Google Chrome 134.0"), (134, 0, 0))
        self.assertEqual(toolchains.parse_version("uv 0.6.14 (a1b2c3d 2025-04-01)"), (0, 6, 14))
        self.assertIsNone(toolchains.parse_version("no version here"))

    def test_required_component_keys_by_topology(self) -> None:
        hybrid_all = DeploymentConfig(mode="hybrid", core="host", browser="host", ml_worker="docker")
        self.assertEqual(
            toolchains.required_component_keys(hybrid_all),
            ["rust", "node", "opencode", "playwright-cli", "uv", "browser"],
        )

        hybrid_docker_browser = DeploymentConfig(mode="hybrid", core="host", browser="docker", ml_worker="docker")
        self.assertEqual(
            toolchains.required_component_keys(hybrid_docker_browser),
            ["rust", "node", "opencode", "playwright-cli", "uv"],
        )

        hybrid_ml_only = DeploymentConfig(mode="hybrid", core="docker", browser="docker", ml_worker="host", t3_bridge="disabled")
        self.assertEqual(toolchains.required_component_keys(hybrid_ml_only), ["uv"])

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

    def test_detect_opencode_status_remote_update(self) -> None:
        with mock.patch("deploy.cli.toolchains.shutil.which", return_value="/usr/local/bin/opencode"), \
             mock.patch("deploy.cli.toolchains._capture_stdout", return_value="opencode 0.30.0"), \
             mock.patch("deploy.cli.toolchains._check_npm_latest_version", return_value=(0, 35, 2)):
            st = toolchains.detect_opencode_status(check_remote=True)
            self.assertEqual(st.key, "opencode")
            self.assertEqual(st.state, "outdated")
            self.assertEqual(st.installed_version, (0, 30, 0))
            self.assertEqual(st.target_version, (0, 35, 2))

    def test_detect_playwright_cli_status_missing_and_outdated(self) -> None:
        with mock.patch("deploy.cli.toolchains.shutil.which", return_value=None):
            st = toolchains.detect_playwright_cli_status(check_remote=True)
            self.assertEqual(st.state, "missing")
            self.assertEqual(st.key, "playwright-cli")

        with mock.patch("deploy.cli.toolchains.shutil.which", return_value="/usr/local/bin/playwright-cli"), \
             mock.patch("deploy.cli.toolchains._capture_stdout", return_value="0.1.0"), \
             mock.patch("deploy.cli.toolchains._check_npm_latest_version", return_value=(0, 2, 0)):
            st = toolchains.detect_playwright_cli_status(check_remote=True)
            self.assertEqual(st.state, "outdated")
            self.assertEqual(st.installed_version, (0, 1, 0))
            self.assertEqual(st.target_version, (0, 2, 0))

    def test_install_or_update_playwright_cli_skips_browser_download(self) -> None:
        ok_res = mock.Mock(returncode=0)
        with mock.patch("deploy.cli.toolchains.shutil.which", return_value="/usr/bin/npm"), \
             mock.patch("deploy.cli.toolchains._npm_global_needs_sudo", return_value=False), \
             mock.patch("deploy.cli.toolchains.run_cmd", return_value=ok_res) as m_run:
            self.assertTrue(toolchains.install_or_update_playwright_cli(update=False))
        m_run.assert_called_once()
        self.assertEqual(m_run.call_args.args[0], ["/usr/bin/npm", "install", "-g", "@playwright/cli@latest"])
        self.assertEqual(m_run.call_args.kwargs["env"]["PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD"], "1")

        with mock.patch("deploy.cli.toolchains.shutil.which", return_value="/usr/bin/npm"), \
             mock.patch("deploy.cli.toolchains._npm_global_needs_sudo", return_value=True), \
             mock.patch("deploy.cli.toolchains._sudo_prefix", return_value=["sudo"]), \
             mock.patch("deploy.cli.toolchains.run_cmd", return_value=ok_res) as m_run:
            self.assertTrue(toolchains.install_or_update_playwright_cli(update=True))
        m_run.assert_called_once_with(
            ["sudo", "env", "PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1", "/usr/bin/npm", "install", "-g", "@playwright/cli@latest"],
            check=False,
        )

    def test_detect_uv_status_missing_and_ok(self) -> None:
        with mock.patch("deploy.cli.toolchains._ensure_uv_in_path"), \
             mock.patch("deploy.cli.toolchains.shutil.which", return_value=None):
            st = toolchains.detect_uv_status()
            self.assertEqual(st.key, "uv")
            self.assertEqual(st.state, "missing")

        with mock.patch("deploy.cli.toolchains._ensure_uv_in_path"), \
             mock.patch("deploy.cli.toolchains.shutil.which", return_value="/home/user/.local/bin/uv"), \
             mock.patch("deploy.cli.toolchains._capture_stdout", return_value="uv 0.6.14 (a1b2c3d 2025-04-01)"):
            st = toolchains.detect_uv_status()
            self.assertEqual(st.key, "uv")
            self.assertEqual(st.state, "ok")
            self.assertEqual(st.installed_version, (0, 6, 14))
            self.assertEqual(st.binary_path, "/home/user/.local/bin/uv")

    def test_ensure_uv_in_path_adds_local_and_cargo_bins(self) -> None:
        import os
        import tempfile
        from pathlib import Path

        with tempfile.TemporaryDirectory() as tmp:
            fake_home = Path(tmp)
            local_bin = fake_home / ".local" / "bin"
            cargo_bin = fake_home / ".cargo" / "bin"
            local_bin.mkdir(parents=True)
            cargo_bin.mkdir(parents=True)
            with mock.patch("deploy.cli.toolchains.Path.home", return_value=fake_home), \
                 mock.patch.dict("os.environ", {"PATH": "/usr/bin"}, clear=False):
                toolchains._ensure_uv_in_path()
                parts = os.environ["PATH"].split(os.pathsep)
                self.assertEqual(parts[0], str(local_bin))
                self.assertEqual(parts[1], str(cargo_bin))
                self.assertIn("/usr/bin", parts)

    def test_install_or_update_uv_commands(self) -> None:
        linux_host = HostInfo(os_name="linux", arch="x86_64", docker_arch="amd64", is_ubuntu_debian=True)
        mac_host = HostInfo(os_name="darwin", arch="arm64", docker_arch="arm64", is_ubuntu_debian=False)
        ok_res = mock.Mock(returncode=0)
        fail_res = mock.Mock(returncode=1)

        with mock.patch("deploy.cli.toolchains._ensure_uv_in_path"), \
             mock.patch("deploy.cli.toolchains.shutil.which", side_effect=lambda x: "/usr/bin/curl" if x == "curl" else None), \
             mock.patch("deploy.cli.toolchains.run_cmd", return_value=ok_res) as m_run:
            self.assertTrue(toolchains.install_or_update_uv(linux_host, update=False))
        m_run.assert_called_once_with(
            ["sh", "-c", "curl -LsSf https://astral.sh/uv/install.sh | sh"],
            check=False,
        )

        with mock.patch("deploy.cli.toolchains._ensure_uv_in_path"), \
             mock.patch("deploy.cli.toolchains.shutil.which", side_effect=lambda x: "/home/user/.local/bin/uv" if x == "uv" else None), \
             mock.patch("deploy.cli.toolchains.run_cmd", return_value=ok_res) as m_run:
            self.assertTrue(toolchains.install_or_update_uv(linux_host, update=True))
        m_run.assert_called_once_with(["/home/user/.local/bin/uv", "self", "update"], check=False)

        with mock.patch("deploy.cli.toolchains._ensure_uv_in_path"), \
             mock.patch("deploy.cli.toolchains.shutil.which", side_effect=lambda x: f"/opt/homebrew/bin/{x}" if x in {"uv", "brew"} else None), \
             mock.patch("deploy.cli.toolchains.run_cmd", side_effect=[fail_res, ok_res]) as m_run:
            self.assertTrue(toolchains.install_or_update_uv(mac_host, update=True))
        self.assertEqual(
            [c.args[0] for c in m_run.call_args_list],
            [["/opt/homebrew/bin/uv", "self", "update"], ["brew", "upgrade", "uv"]],
        )

    def test_ensure_host_toolchains_prompts_and_dispatches(self) -> None:
        dep = DeploymentConfig(mode="hybrid", core="host", browser="host", ml_worker="docker")
        host = HostInfo(os_name="linux", arch="x86_64", docker_arch="amd64", is_ubuntu_debian=True)

        initial = [
            toolchains.ComponentStatus(key="rust", label="Rust (rustc/cargo)", state="outdated", installed_version=(1, 80, 0), target_version=(1, 85, 0)),
            toolchains.ComponentStatus(key="node", label="Node.js + npm", state="ok", installed_version=(22, 14, 0)),
            toolchains.ComponentStatus(key="opencode", label="OpenCode CLI (@opencode/cli)", state="missing"),
            toolchains.ComponentStatus(key="playwright-cli", label="Playwright CLI (@playwright/cli)", state="missing"),
            toolchains.ComponentStatus(key="uv", label="uv (Python package manager)", state="missing"),
            toolchains.ComponentStatus(key="browser", label="Browser (Chromium/Brave/Chrome)", state="missing"),
        ]

        # Approve Rust update (True), decline OpenCode install (False), approve Playwright CLI (True), approve uv (True), approve Browser install (True)
        answers = iter([True, False, True, True, True])

        def fake_prompt_bool(_q: str, _d: bool) -> bool:
            return next(answers)

        def fake_prompt_choice(_t: str, _opts: list[tuple[str, str]], _d: str) -> str:
            return "brave"

        with mock.patch("deploy.cli.toolchains.inspect_host_toolchains", return_value=initial), \
             mock.patch("deploy.cli.toolchains.install_or_update_rust", return_value=True) as m_rust, \
             mock.patch("deploy.cli.toolchains.install_or_update_opencode", return_value=True) as m_opencode, \
             mock.patch("deploy.cli.toolchains.install_or_update_playwright_cli", return_value=True) as m_pw, \
             mock.patch("deploy.cli.toolchains.install_or_update_uv", return_value=True) as m_uv, \
             mock.patch("deploy.cli.toolchains.install_or_update_browser", return_value=True) as m_browser, \
             mock.patch("deploy.cli.toolchains.detect_rust_status", return_value=toolchains.ComponentStatus(key="rust", label="Rust (rustc/cargo)", state="ok", installed_version=(1, 93, 0))), \
             mock.patch("deploy.cli.toolchains.detect_playwright_cli_status", return_value=toolchains.ComponentStatus(key="playwright-cli", label="Playwright CLI (@playwright/cli)", state="ok", installed_version=(0, 2, 0))), \
             mock.patch("deploy.cli.toolchains.detect_uv_status", return_value=toolchains.ComponentStatus(key="uv", label="uv (Python package manager)", state="ok", installed_version=(0, 6, 14))), \
             mock.patch("deploy.cli.toolchains.detect_browser_status", return_value=toolchains.ComponentStatus(key="browser", label="Browser (brave)", state="ok", installed_version=(135, 1, 77), browser_kind="brave")), \
             mock.patch.dict("os.environ", {"OPENCODE_PROVIDER_API_KEY": "test-key"}, clear=True):
            result = toolchains.ensure_host_toolchains(
                dep,
                host,
                prompt_bool=fake_prompt_bool,
                prompt_choice=fake_prompt_choice,
                non_interactive=False,
            )

        m_rust.assert_called_once_with(host, update=True)
        m_opencode.assert_not_called()
        m_pw.assert_called_once_with(update=False)
        m_uv.assert_called_once_with(host, update=False)
        m_browser.assert_called_once_with(host, "brave", update=False)
        self.assertEqual([s.state for s in result], ["ok", "ok", "missing", "ok", "ok", "ok"])

    def test_has_opencode_api_key_checks_env_and_yaml(self) -> None:
        with mock.patch.dict("os.environ", {}, clear=True):
            self.assertFalse(toolchains.has_opencode_api_key({}))
            self.assertFalse(toolchains.has_opencode_api_key({"opencode": {"api_key": "   "}}))
            self.assertTrue(toolchains.has_opencode_api_key({"opencode": {"api_key": "sk-test"}}))

        with mock.patch.dict("os.environ", {"OPENCODE_API_KEY": "sk-oc"}, clear=True):
            self.assertTrue(toolchains.has_opencode_api_key({}))

        with mock.patch.dict("os.environ", {"OPENCODE_API_KEY": "   "}, clear=True):
            self.assertFalse(toolchains.has_opencode_api_key({}))

        with mock.patch.dict("os.environ", {"OPENCODE_PROVIDER_API_KEY": "sk-env"}, clear=True):
            self.assertTrue(toolchains.has_opencode_api_key({}))

        with mock.patch.dict("os.environ", {"DASHSCOPE_API_KEY": "sk-dash"}, clear=True):
            self.assertTrue(toolchains.has_opencode_api_key({}))

    def test_brave_apt_repo_writes_real_newline(self) -> None:
        host = HostInfo(os_name="linux", arch="x86_64", docker_arch="amd64", is_ubuntu_debian=True)
        ok_res = mock.Mock(returncode=0)
        with mock.patch("deploy.cli.toolchains.shutil.which", return_value="/usr/bin/curl"), \
             mock.patch("deploy.cli.toolchains._sudo_prefix", return_value=["sudo"]), \
             mock.patch("deploy.cli.toolchains.run_cmd", return_value=ok_res), \
             mock.patch("deploy.cli.toolchains.subprocess.run", return_value=ok_res) as m_sub:
            self.assertTrue(toolchains._install_browser_ubuntu("brave", host, update=False))
        m_sub.assert_called_once()
        written = m_sub.call_args.kwargs["input"]
        self.assertTrue(written.startswith("deb [signed-by="))
        self.assertTrue(written.endswith(" stable main\n"))
        self.assertNotIn("\\n", written)


if __name__ == "__main__":
    unittest.main()
