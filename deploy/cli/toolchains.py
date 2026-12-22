"""Host toolchain detection, version checks, installation, and updates for hybrid mode."""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import Callable

from .config_store import DeploymentConfig, HostInfo
from .system import run_cmd, which_any


Version = tuple[int, int, int]

MIN_RUST_VERSION: Version = (1, 85, 0)
MIN_NODE_VERSION: Version = (22, 0, 0)
MIN_BROWSER_VERSION: Version = (120, 0, 0)

MACOS_BROWSER_BINS: tuple[tuple[str, str], ...] = (
    ("chrome", "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
    ("brave", "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"),
    ("chromium", "/Applications/Chromium.app/Contents/MacOS/Chromium"),
)

_SEMVER_RE = re.compile(r"(\d+)\.(\d+)(?:\.(\d+))?")
_RUSTUP_UPDATE_RE = re.compile(
    r"Update available\s*:\s*(\d+\.\d+(?:\.\d+)?)\s*(?:\([^)]*\))?\s*->\s*(\d+\.\d+(?:\.\d+)?)",
    re.IGNORECASE,
)


@dataclass
class ComponentStatus:
    key: str  # "rust" | "node" | "codex" | "playwright-cli" | "browser"
    label: str
    state: str  # "ok" | "missing" | "outdated"
    installed_version: Version | None = None
    target_version: Version | None = None
    binary_path: str | None = None
    browser_kind: str | None = None  # "chromium" | "brave" | "chrome"
    reason: str = ""

    def installed_str(self) -> str:
        return format_version(self.installed_version) if self.installed_version else "not installed"

    def target_str(self) -> str:
        return format_version(self.target_version) if self.target_version else "latest"


def parse_version(text: str) -> Version | None:
    match = _SEMVER_RE.search(text or "")
    if not match:
        return None
    major = int(match.group(1))
    minor = int(match.group(2))
    patch = int(match.group(3) or 0)
    return (major, minor, patch)


def format_version(ver: Version) -> str:
    return f"{ver[0]}.{ver[1]}.{ver[2]}"


def _ensure_cargo_in_path() -> None:
    cargo_bin = str(Path.home() / ".cargo" / "bin")
    current = os.environ.get("PATH", "")
    parts = current.split(os.pathsep) if current else []
    if cargo_bin not in parts and Path(cargo_bin).is_dir():
        os.environ["PATH"] = f"{cargo_bin}{os.pathsep}{current}" if current else cargo_bin


def _capture_stdout(cmd: list[str], timeout: float = 5.0) -> str | None:
    try:
        res = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    if res.returncode != 0:
        return None
    return (res.stdout or res.stderr or "").strip()


def _sudo_prefix() -> list[str]:
    if os.geteuid() == 0:
        return []
    return ["sudo"] if shutil.which("sudo") else []


def _find_browser_binary(host: HostInfo) -> tuple[str | None, str | None]:
    cli_candidates: tuple[tuple[str, str], ...] = (
        ("chromium", "chromium"),
        ("chromium", "chromium-browser"),
        ("brave", "brave-browser"),
        ("chrome", "google-chrome"),
    )
    for kind, name in cli_candidates:
        found = shutil.which(name)
        if found:
            return kind, found
    if host.os_name == "darwin":
        for kind, path_str in MACOS_BROWSER_BINS:
            if Path(path_str).is_file():
                return kind, path_str
    return None, None


def _check_rustup_latest_stable() -> Version | None:
    _ensure_cargo_in_path()
    rustup_bin = shutil.which("rustup")
    if not rustup_bin:
        return None
    out = _capture_stdout([rustup_bin, "check"], timeout=6.0)
    if not out:
        return None
    for line in out.splitlines():
        if line.strip().lower().startswith("stable"):
            m = _RUSTUP_UPDATE_RE.search(line)
            if m:
                return parse_version(m.group(2))
    return None


def _check_npm_latest_version(pkg: str) -> Version | None:
    npm_bin = shutil.which("npm")
    if not npm_bin:
        return None
    out = _capture_stdout([npm_bin, "view", pkg, "version"], timeout=6.0)
    return parse_version(out) if out else None


def detect_rust_status(*, check_remote: bool = True) -> ComponentStatus:
    _ensure_cargo_in_path()
    rustc_bin = shutil.which("rustc")
    cargo_bin = shutil.which("cargo")
    if not rustc_bin or not cargo_bin:
        return ComponentStatus(
            key="rust",
            label="Rust (rustc/cargo)",
            state="missing",
            target_version=MIN_RUST_VERSION,
            reason=f"requires >= {format_version(MIN_RUST_VERSION)}",
        )

    out = _capture_stdout([rustc_bin, "--version"])
    ver = parse_version(out or "")
    if ver is None:
        return ComponentStatus(
            key="rust",
            label="Rust (rustc/cargo)",
            state="ok",
            binary_path=rustc_bin,
            reason="version unrecognized",
        )

    if ver < MIN_RUST_VERSION:
        return ComponentStatus(
            key="rust",
            label="Rust (rustc/cargo)",
            state="outdated",
            installed_version=ver,
            target_version=MIN_RUST_VERSION,
            binary_path=rustc_bin,
            reason=f"installed {format_version(ver)}, requires >= {format_version(MIN_RUST_VERSION)}",
        )

    if check_remote:
        latest = _check_rustup_latest_stable()
        if latest and latest > ver:
            return ComponentStatus(
                key="rust",
                label="Rust (rustc/cargo)",
                state="outdated",
                installed_version=ver,
                target_version=latest,
                binary_path=rustc_bin,
                reason=f"rustup update available: {format_version(ver)} -> {format_version(latest)}",
            )

    return ComponentStatus(
        key="rust",
        label="Rust (rustc/cargo)",
        state="ok",
        installed_version=ver,
        binary_path=rustc_bin,
    )


def detect_node_status() -> ComponentStatus:
    node_bin = shutil.which("node")
    npm_bin = shutil.which("npm")
    if not node_bin or not npm_bin:
        return ComponentStatus(
            key="node",
            label="Node.js + npm",
            state="missing",
            target_version=MIN_NODE_VERSION,
            reason=f"requires Node.js >= {format_version(MIN_NODE_VERSION)} and npm",
        )

    out = _capture_stdout([node_bin, "--version"])
    ver = parse_version(out or "")
    if ver is not None and ver < MIN_NODE_VERSION:
        return ComponentStatus(
            key="node",
            label="Node.js + npm",
            state="outdated",
            installed_version=ver,
            target_version=MIN_NODE_VERSION,
            binary_path=node_bin,
            reason=f"installed {format_version(ver)}, requires >= {format_version(MIN_NODE_VERSION)}",
        )

    return ComponentStatus(
        key="node",
        label="Node.js + npm",
        state="ok",
        installed_version=ver,
        binary_path=node_bin,
    )


def _detect_npm_cli_status(
    *,
    key: str,
    label: str,
    bin_name: str,
    npm_pkg: str,
    check_remote: bool = True,
) -> ComponentStatus:
    cli_bin = shutil.which(bin_name)
    if not cli_bin:
        return ComponentStatus(
            key=key,
            label=label,
            state="missing",
            reason=f"not installed ({npm_pkg})",
        )

    out = _capture_stdout([cli_bin, "--version"])
    ver = parse_version(out or "")
    if check_remote and ver is not None:
        latest = _check_npm_latest_version(npm_pkg)
        if latest and latest > ver:
            return ComponentStatus(
                key=key,
                label=label,
                state="outdated",
                installed_version=ver,
                target_version=latest,
                binary_path=cli_bin,
                reason=f"newer version available: {format_version(ver)} -> {format_version(latest)}",
            )

    return ComponentStatus(
        key=key,
        label=label,
        state="ok",
        installed_version=ver,
        binary_path=cli_bin,
    )


def detect_codex_status(*, check_remote: bool = True) -> ComponentStatus:
    return _detect_npm_cli_status(
        key="codex",
        label="Codex CLI (@openai/codex)",
        bin_name="codex",
        npm_pkg="@openai/codex",
        check_remote=check_remote,
    )


def detect_playwright_cli_status(*, check_remote: bool = True) -> ComponentStatus:
    return _detect_npm_cli_status(
        key="playwright-cli",
        label="Playwright CLI (@playwright/cli)",
        bin_name="playwright-cli",
        npm_pkg="@playwright/cli",
        check_remote=check_remote,
    )


def detect_browser_status(host: HostInfo) -> ComponentStatus:
    kind, bin_path = _find_browser_binary(host)
    if not bin_path:
        return ComponentStatus(
            key="browser",
            label="Browser (Chromium/Brave/Chrome)",
            state="missing",
            target_version=MIN_BROWSER_VERSION,
            reason="not found (chromium / brave-browser / google-chrome)",
        )

    out = _capture_stdout([bin_path, "--version"])
    ver = parse_version(out or "")
    label = f"Browser ({kind})"
    if ver is not None and ver < MIN_BROWSER_VERSION:
        return ComponentStatus(
            key="browser",
            label=label,
            state="outdated",
            installed_version=ver,
            target_version=MIN_BROWSER_VERSION,
            binary_path=bin_path,
            browser_kind=kind,
            reason=f"installed {format_version(ver)}, recommended >= {format_version(MIN_BROWSER_VERSION)}",
        )

    return ComponentStatus(
        key="browser",
        label=label,
        state="ok",
        installed_version=ver,
        binary_path=bin_path,
        browser_kind=kind,
    )


def required_component_keys(dep: DeploymentConfig) -> list[str]:
    host_svcs = dep.host_services()
    keys: list[str] = []
    if "core" in host_svcs or "t3-bridge" in host_svcs:
        keys.append("rust")
    if "core" in host_svcs:
        keys.append("node")
        keys.append("codex")
        # shortcut: always checked for host core regardless of codex.playwright_cli_enabled; plumb yaml flag if callers pass config
        keys.append("playwright-cli")
    if "browser" in host_svcs:
        keys.append("browser")
    return keys


def inspect_host_toolchains(
    dep: DeploymentConfig,
    host: HostInfo,
    *,
    check_remote: bool = True,
) -> list[ComponentStatus]:
    statuses: list[ComponentStatus] = []
    for key in required_component_keys(dep):
        if key == "rust":
            statuses.append(detect_rust_status(check_remote=check_remote))
        elif key == "node":
            statuses.append(detect_node_status())
        elif key == "codex":
            statuses.append(detect_codex_status(check_remote=check_remote))
        elif key == "playwright-cli":
            statuses.append(detect_playwright_cli_status(check_remote=check_remote))
        elif key == "browser":
            statuses.append(detect_browser_status(host))
    return statuses


# --- Installers & Updaters ---

def install_or_update_rust(host: HostInfo, *, update: bool) -> bool:
    _ensure_cargo_in_path()
    rustup_bin = shutil.which("rustup")
    if update and rustup_bin:
        print("[toolchain] Updating Rust via `rustup update stable`...")
        res = run_cmd([rustup_bin, "update", "stable"], check=False)
        return res.returncode == 0

    if update and host.os_name == "darwin" and shutil.which("brew"):
        print("[toolchain] Updating Rust via Homebrew (`brew upgrade rust`)...")
        res = run_cmd(["brew", "upgrade", "rust"], check=False)
        if res.returncode == 0:
            return True

    if not shutil.which("curl") and host.is_ubuntu_debian and shutil.which("apt-get"):
        run_cmd(_sudo_prefix() + ["apt-get", "update"], check=False)
        run_cmd(_sudo_prefix() + ["apt-get", "install", "-y", "--no-install-recommends", "curl", "ca-certificates"], check=False)

    if not shutil.which("curl"):
        print("[toolchain] Error: `curl` not found, please install Rust manually from https://rustup.rs", file=sys.stderr)
        return False

    print("[toolchain] Installing Rust (stable) via rustup...")
    cmd = [
        "sh",
        "-c",
        "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable --profile minimal",
    ]
    res = run_cmd(cmd, check=False)
    _ensure_cargo_in_path()
    return res.returncode == 0


def install_or_update_node(host: HostInfo, *, update: bool) -> bool:
    action = "Updating" if update else "Installing"
    if host.is_ubuntu_debian and shutil.which("apt-get"):
        if not shutil.which("curl"):
            run_cmd(_sudo_prefix() + ["apt-get", "update"], check=False)
            run_cmd(_sudo_prefix() + ["apt-get", "install", "-y", "curl", "ca-certificates"], check=False)
        print(f"[toolchain] {action} Node.js 22 LTS via NodeSource APT...")
        sudo = "sudo -E " if os.geteuid() != 0 and shutil.which("sudo") else ""
        res = run_cmd(
            ["bash", "-c", f"curl -fsSL https://deb.nodesource.com/setup_22.x | {sudo}bash -"],
            check=False,
        )
        if res.returncode != 0:
            return False
        res = run_cmd(_sudo_prefix() + ["apt-get", "install", "-y", "nodejs"], check=False)
        return res.returncode == 0

    if host.os_name == "darwin" and shutil.which("brew"):
        brew_cmd = ["brew", "upgrade", "node"] if update else ["brew", "install", "node"]
        print(f"[toolchain] {action} Node.js via Homebrew (`{' '.join(brew_cmd)}`)...")
        res = run_cmd(brew_cmd, check=False)
        return res.returncode == 0

    print(
        "[toolchain] Automatic Node.js 22+ installation is supported on Ubuntu/Debian and macOS (Homebrew).\n"
        "            Please install Node.js 22+ manually (e.g. via nvm: https://github.com/nvm-sh/nvm).",
        file=sys.stderr,
    )
    return False


def _npm_global_needs_sudo() -> bool:
    if os.geteuid() == 0:
        return False
    npm_bin = shutil.which("npm")
    if not npm_bin:
        return False
    prefix = _capture_stdout([npm_bin, "prefix", "-g"])
    if not prefix:
        return False
    lib_dir = Path(prefix) / "lib" / "node_modules"
    target = lib_dir if lib_dir.exists() else Path(prefix)
    return not os.access(target, os.W_OK)


def _install_or_update_npm_cli(
    label: str,
    pkg_spec: str,
    *,
    update: bool,
    extra_env: dict[str, str] | None = None,
) -> bool:
    npm_bin = shutil.which("npm")
    if not npm_bin:
        print("[toolchain] Error: `npm` not found. Please install Node.js first.", file=sys.stderr)
        return False

    action = "Updating" if update else "Installing"
    if _npm_global_needs_sudo():
        prefix = [*_sudo_prefix()]
        if extra_env:
            prefix.extend(["env", *(f"{k}={v}" for k, v in extra_env.items())])
        cmd = [*prefix, npm_bin, "install", "-g", pkg_spec]
        run_env = None
    else:
        cmd = [npm_bin, "install", "-g", pkg_spec]
        run_env = {**os.environ, **extra_env} if extra_env else None
    print(f"[toolchain] {action} {label} (`{' '.join(cmd)}`)...")
    res = run_cmd(cmd, check=False, env=run_env) if run_env is not None else run_cmd(cmd, check=False)
    return res.returncode == 0


def install_or_update_codex(*, update: bool) -> bool:
    return _install_or_update_npm_cli("Codex CLI", "@openai/codex@latest", update=update)


def install_or_update_playwright_cli(*, update: bool) -> bool:
    return _install_or_update_npm_cli(
        "Playwright CLI",
        "@playwright/cli@latest",
        update=update,
        extra_env={"PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD": "1"},
    )


def _install_browser_ubuntu(browser_kind: str, host: HostInfo, *, update: bool) -> bool:
    prefix = _sudo_prefix()
    if browser_kind == "chromium":
        run_cmd(prefix + ["apt-get", "update"], check=False)
        pkgs = ["chromium"]
        if update:
            res = run_cmd(prefix + ["apt-get", "install", "-y", "--only-upgrade"] + pkgs, check=False)
            if res.returncode == 0:
                return True
        res = run_cmd(prefix + ["apt-get", "install", "-y", "--no-install-recommends", "chromium"], check=False)
        if res.returncode != 0:
            res = run_cmd(prefix + ["apt-get", "install", "-y", "--no-install-recommends", "chromium-browser"], check=False)
        return res.returncode == 0

    if browser_kind == "brave":
        arch = "arm64" if host.docker_arch == "arm64" else "amd64"
        keyring = "/usr/share/keyrings/brave-browser-archive-keyring.gpg"
        sources = "/etc/apt/sources.list.d/brave-browser-release.list"
        if not shutil.which("curl"):
            run_cmd(prefix + ["apt-get", "update"], check=False)
            run_cmd(prefix + ["apt-get", "install", "-y", "--no-install-recommends", "curl", "ca-certificates"], check=False)
        run_cmd(prefix + ["mkdir", "-p", "/usr/share/keyrings"], check=False)
        dl_key = run_cmd(
            prefix + [
                "curl",
                "-fsSLo",
                keyring,
                "https://brave-browser-apt-release.s3.brave.com/brave-browser-archive-keyring.gpg",
            ],
            check=False,
        )
        if dl_key.returncode != 0:
            print("[toolchain] Failed to download Brave GPG keyring.", file=sys.stderr)
            return False
        repo_line = (
            f"deb [signed-by={keyring} arch={arch}] "
            "https://brave-browser-apt-release.s3.brave.com/ stable main\n"
        )
        write_src = subprocess.run(
            prefix + ["tee", sources],
            input=repo_line,
            text=True,
            stdout=subprocess.DEVNULL,
            check=False,
        )
        if write_src.returncode != 0:
            print(f"[toolchain] Failed to write {sources}.", file=sys.stderr)
            return False
        upd = run_cmd(prefix + ["apt-get", "update"], check=False)
        if upd.returncode != 0:
            return False
        flags = ["--only-upgrade"] if update else ["--no-install-recommends"]
        res = run_cmd(prefix + ["apt-get", "install", "-y", *flags, "brave-browser"], check=False)
        return res.returncode == 0

    if browser_kind == "chrome":
        if host.docker_arch != "amd64":
            print(
                f"[toolchain] Google Chrome .deb is only available for amd64 (current arch: {host.arch}). "
                "Please choose chromium or brave.",
                file=sys.stderr,
            )
            return False
        chrome_url = "https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb"
        with tempfile.TemporaryDirectory() as tmpdir:
            deb_path = Path(tmpdir) / "google-chrome.deb"
            dl = run_cmd(["curl", "-fsSL", "-o", str(deb_path), chrome_url], check=False)
            if dl.returncode != 0:
                return False
            run_cmd(prefix + ["apt-get", "update"], check=False)
            res = run_cmd(prefix + ["apt-get", "install", "-y", "--no-install-recommends", str(deb_path)], check=False)
            return res.returncode == 0

    return False


def install_or_update_browser(host: HostInfo, browser_kind: str, *, update: bool) -> bool:
    action = "Updating" if update else "Installing"
    if host.is_ubuntu_debian and shutil.which("apt-get"):
        print(f"[toolchain] {action} browser {browser_kind} via APT...")
        return _install_browser_ubuntu(browser_kind, host, update=update)

    if host.os_name == "darwin" and shutil.which("brew"):
        cask_map = {
            "chromium": "chromium",
            "brave": "brave-browser",
            "chrome": "google-chrome",
        }
        cask = cask_map.get(browser_kind, "chromium")
        verb = "upgrade" if update else "install"
        print(f"[toolchain] {action} browser {browser_kind} via Homebrew (`brew {verb} --cask {cask}`)...")
        res = run_cmd(["brew", verb, "--cask", cask], check=False)
        return res.returncode == 0

    print(
        f"[toolchain] Automatic {browser_kind} installation is supported on Ubuntu/Debian and macOS (Homebrew).\n"
        "            Please install Chromium, Brave, or Google Chrome manually.",
        file=sys.stderr,
    )
    return False


def is_remote_or_headless_session(host: HostInfo) -> bool:
    """Detect SSH or headless Linux sessions where localhost browser OAuth redirects won't reach the client."""
    if any(os.environ.get(var) for var in ("SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY")):
        return True
    if host.os_name == "linux" and not os.environ.get("DISPLAY") and not os.environ.get("WAYLAND_DISPLAY"):
        return True
    return False


def run_codex_login(
    host: HostInfo,
    *,
    prompt_choice: Callable[[str, list[tuple[str, str]], str], str],
) -> bool:
    remote = is_remote_or_headless_session(host)
    default_mode = "device" if remote else "browser"
    hint = " (SSH/headless session detected — device code auth recommended)" if remote else ""
    mode = prompt_choice(
        f"Codex auth (~/.codex/auth.json) not found. Choose login method:{hint}",
        [
            ("device", "Device code (`codex login --device-auth`, works over SSH without localhost redirect)"),
            ("browser", "Local browser (`codex login`, only if a browser is available on this machine)"),
            ("skip", "Skip for now (you can log in later or via ENGRAM Web UI)"),
        ],
        default_mode,
    )
    if mode == "skip":
        return False
    cmd = ["codex", "login", "--device-auth"] if mode == "device" else ["codex", "login"]
    res = run_cmd(cmd, check=False)
    return res.returncode == 0


def ensure_host_toolchains(
    dep: DeploymentConfig,
    host: HostInfo,
    *,
    prompt_bool: Callable[[str, bool], bool],
    prompt_choice: Callable[[str, list[tuple[str, str]], str], str],
    non_interactive: bool = False,
) -> list[ComponentStatus]:
    """Check host toolchains for hybrid mode and interactively install/update missing or outdated ones."""
    keys = required_component_keys(dep)
    if not keys:
        return []

    print("\nChecking host components (Rust, Node.js, Codex, Playwright CLI, browser)...")
    statuses = inspect_host_toolchains(dep, host, check_remote=True)

    for st in statuses:
        tag = {"ok": "OK", "missing": "MISS", "outdated": "OLD"}.get(st.state, st.state.upper())
        ver_info = st.installed_str()
        extra = f" — {st.reason}" if st.reason else ""
        print(f"  [{tag:<4}] {st.label:<32} {ver_info}{extra}")

    if non_interactive:
        return statuses

    # Process in dependency order (node before npm CLIs so npm is available)
    updated_statuses: list[ComponentStatus] = []
    node_installed_now = False
    for st in statuses:
        # If node was just installed/updated, re-detect npm CLIs before deciding
        if st.key == "codex" and node_installed_now:
            st = detect_codex_status(check_remote=True)
        elif st.key == "playwright-cli" and node_installed_now:
            st = detect_playwright_cli_status(check_remote=True)

        if st.state == "ok":
            updated_statuses.append(st)
            continue

        if st.state == "missing":
            if not prompt_bool(f"{st.label} is missing. Install now?", True):
                updated_statuses.append(st)
                continue
            ok = False
            if st.key == "rust":
                ok = install_or_update_rust(host, update=False)
                st = detect_rust_status(check_remote=False) if ok else st
            elif st.key == "node":
                ok = install_or_update_node(host, update=False)
                node_installed_now = ok
                st = detect_node_status() if ok else st
            elif st.key == "codex":
                ok = install_or_update_codex(update=False)
                st = detect_codex_status(check_remote=False) if ok else st
            elif st.key == "playwright-cli":
                ok = install_or_update_playwright_cli(update=False)
                st = detect_playwright_cli_status(check_remote=False) if ok else st
            elif st.key == "browser":
                choice = prompt_choice(
                    "Which browser would you like to install for browser-audio-bridge?",
                    [
                        ("chromium", "Chromium (open-source, works on x86_64 and ARM64)"),
                        ("brave", "Brave Browser (built-in ad blocker)"),
                        ("chrome", "Google Chrome (x86_64 only on Linux / universal on macOS)"),
                    ],
                    "chromium",
                )
                ok = install_or_update_browser(host, choice, update=False)
                st = detect_browser_status(host) if ok else st
            if not ok:
                print(f"[toolchain] Failed to install {st.label}. You can install it manually and re-run `./engram build`.", file=sys.stderr)
            updated_statuses.append(st)
            continue

        if st.state == "outdated":
            question = (
                f"Update {st.label} ({st.installed_str()} -> {st.target_str()})?"
            )
            if not prompt_bool(question, True):
                updated_statuses.append(st)
                continue
            ok = False
            if st.key == "rust":
                ok = install_or_update_rust(host, update=True)
                st = detect_rust_status(check_remote=False) if ok else st
            elif st.key == "node":
                ok = install_or_update_node(host, update=True)
                node_installed_now = ok
                st = detect_node_status() if ok else st
            elif st.key == "codex":
                ok = install_or_update_codex(update=True)
                st = detect_codex_status(check_remote=False) if ok else st
            elif st.key == "playwright-cli":
                ok = install_or_update_playwright_cli(update=True)
                st = detect_playwright_cli_status(check_remote=False) if ok else st
            elif st.key == "browser":
                kind = st.browser_kind or "chromium"
                ok = install_or_update_browser(host, kind, update=True)
                st = detect_browser_status(host) if ok else st
            if not ok:
                print(f"[toolchain] Failed to update {st.label}. Continuing with the current version.", file=sys.stderr)
            updated_statuses.append(st)

    # If Codex is present on host and not logged in yet, offer `codex login` (SSH-safe --device-auth default)
    if "core" in dep.host_services() and shutil.which("codex"):
        codex_auth = Path.home() / ".codex" / "auth.json"
        if not codex_auth.is_file():
            run_codex_login(host, prompt_choice=prompt_choice)

    return updated_statuses
