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
        self.assertEqual(
            toolchains.required_component_keys(hybrid_all),
            ["rust", "node", "codex", "playwright-cli", "browser"],
        )

        hybrid_docker_browser = DeploymentConfig(mode="hybrid", core="host", browser="docker", ml_worker="docker")
        self.assertEqual(
            toolchains.required_component_keys(hybrid_docker_browser),
            ["rust", "node", "codex", "playwright-cli"],
        )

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

    def test_ensure_host_toolchains_prompts_and_dispatches(self) -> None:
        dep = DeploymentConfig(mode="hybrid", core="host", browser="host", ml_worker="docker")
        host = HostInfo(os_name="linux", arch="x86_64", docker_arch="amd64", is_ubuntu_debian=True)

        initial = [
            toolchains.ComponentStatus(key="rust", label="Rust (rustc/cargo)", state="outdated", installed_version=(1, 80, 0), target_version=(1, 85, 0)),
            toolchains.ComponentStatus(key="node", label="Node.js + npm", state="ok", installed_version=(22, 14, 0)),
            toolchains.ComponentStatus(key="codex", label="Codex CLI (@openai/codex)", state="missing"),
            toolchains.ComponentStatus(key="playwright-cli", label="Playwright CLI (@playwright/cli)", state="missing"),
            toolchains.ComponentStatus(key="browser", label="Browser (Chromium/Brave/Chrome)", state="missing"),
        ]

        # Approve Rust update (True), decline Codex install (False), approve Playwright CLI (True), approve Browser install (True)
        answers = iter([True, False, True, True])

        def fake_prompt_bool(_q: str, _d: bool) -> bool:
            return next(answers)

        def fake_prompt_choice(_t: str, _opts: list[tuple[str, str]], _d: str) -> str:
            return "brave"

        with mock.patch("deploy.cli.toolchains.inspect_host_toolchains", return_value=initial), \
             mock.patch("deploy.cli.toolchains.install_or_update_rust", return_value=True) as m_rust, \
             mock.patch("deploy.cli.toolchains.install_or_update_codex", return_value=True) as m_codex, \
             mock.patch("deploy.cli.toolchains.install_or_update_playwright_cli", return_value=True) as m_pw, \
             mock.patch("deploy.cli.toolchains.install_or_update_browser", return_value=True) as m_browser, \
             mock.patch("deploy.cli.toolchains.detect_rust_status", return_value=toolchains.ComponentStatus(key="rust", label="Rust (rustc/cargo)", state="ok", installed_version=(1, 93, 0))), \
             mock.patch("deploy.cli.toolchains.detect_playwright_cli_status", return_value=toolchains.ComponentStatus(key="playwright-cli", label="Playwright CLI (@playwright/cli)", state="ok", installed_version=(0, 2, 0))), \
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
        m_pw.assert_called_once_with(update=False)
        m_browser.assert_called_once_with(host, "brave", update=False)
        self.assertEqual([s.state for s in result], ["ok", "ok", "missing", "ok", "ok"])

    def test_is_remote_or_headless_and_codex_device_auth(self) -> None:
        linux_host = HostInfo(os_name="linux", arch="x86_64", docker_arch="amd64", is_ubuntu_debian=True)
        mac_host = HostInfo(os_name="darwin", arch="arm64", docker_arch="arm64", is_ubuntu_debian=False)

        with mock.patch.dict("os.environ", {"SSH_CONNECTION": "1.2.3.4 1234 5.6.7.8 22"}, clear=True):
            self.assertTrue(toolchains.is_remote_or_headless_session(mac_host))

        with mock.patch.dict("os.environ", {}, clear=True):
            self.assertTrue(toolchains.is_remote_or_headless_session(linux_host))
            self.assertFalse(toolchains.is_remote_or_headless_session(mac_host))

        seen_default: list[str] = []

        def fake_choice(_title: str, _opts: list[tuple[str, str]], default: str) -> str:
            seen_default.append(default)
            return default

        ok_res = mock.Mock(returncode=0)
        with mock.patch.dict("os.environ", {"SSH_TTY": "/dev/pts/0"}, clear=True), \
             mock.patch("deploy.cli.toolchains.run_cmd", return_value=ok_res) as m_run:
            self.assertTrue(toolchains.run_codex_login(linux_host, prompt_choice=fake_choice))
        self.assertEqual(seen_default, ["device"])
        m_run.assert_called_once_with(["codex", "login", "--device-auth"], check=False)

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
