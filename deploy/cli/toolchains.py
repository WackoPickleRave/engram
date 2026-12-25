"""Host toolchain detection, version checks, installation, and updates for hybrid mode."""

from __future__ import annotations

import hashlib
import os
import re
import shutil
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable

from .config_store import DeploymentConfig, HostInfo
from .system import run_cmd, which_any


Version = tuple[int, int, int]

MIN_RUST_VERSION: Version = (1, 85, 0)
MIN_NODE_VERSION: Version = (22, 0, 0)
MIN_BROWSER_VERSION: Version = (120, 0, 0)

AGENT_BROWSER_VERSION = "0.45.1"
AGENT_BROWSER_TARGET_VERSION: Version = (0, 45, 1)
AGENT_BROWSER_SHA256: dict[str, str] = {
    "linux-x64": "02a8212b11c45807eea77cee4dd3cd394f5b7574106d3b7f9d289fc23b934603",
    "linux-arm64": "dfb777dc8730ed24ddbb9f832265307d3027c302660a04bd6c83f60fc7dc78c3",
    "darwin-arm64": "2d066f18d715ef7e89eb5bd4026cd2a266e9532c9e1dcd07fe018bdf87183fc7",
    "darwin-x64": "8bedfd15ffc822f171ea835272d2afb0524489ecbf1204ea4d52d8c8dcf17e7b",
}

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
    key: str  # "rust" | "node" | "opencode" | "agent-browser" | "uv" | "browser"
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


def _ensure_dir_in_path(bin_dir: Path) -> None:
    bin_str = str(bin_dir)
    current = os.environ.get("PATH", "")
    parts = current.split(os.pathsep) if current else []
    if bin_str not in parts and bin_dir.is_dir():
        os.environ["PATH"] = f"{bin_str}{os.pathsep}{current}" if current else bin_str


def _ensure_cargo_in_path() -> None:
    _ensure_dir_in_path(Path.home() / ".cargo" / "bin")


def _ensure_local_bin_in_path() -> None:
    _ensure_dir_in_path(Path.home() / ".local" / "bin")


def _ensure_uv_in_path() -> None:
    _ensure_cargo_in_path()
    _ensure_local_bin_in_path()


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


def detect_opencode_status(*, check_remote: bool = True) -> ComponentStatus:
    return _detect_npm_cli_status(
        key="opencode",
        label="OpenCode CLI (@opencode/cli)",
        bin_name="opencode",
        npm_pkg="@opencode/cli",
        check_remote=check_remote,
    )


def _agent_browser_platform(host: HostInfo) -> str | None:
    mapping = {
        ("linux", "amd64"): "linux-x64",
        ("linux", "arm64"): "linux-arm64",
        ("darwin", "arm64"): "darwin-arm64",
        ("darwin", "amd64"): "darwin-x64",
    }
    return mapping.get((host.os_name, host.docker_arch))


def detect_agent_browser_status() -> ComponentStatus:
    _ensure_local_bin_in_path()
    cli_bin = shutil.which("agent-browser")
    if not cli_bin:
        return ComponentStatus(
            key="agent-browser",
            label="agent-browser",
            state="missing",
            target_version=AGENT_BROWSER_TARGET_VERSION,
            reason=f"not installed (pinned v{AGENT_BROWSER_VERSION})",
        )

    out = _capture_stdout([cli_bin, "--version"])
    ver = parse_version(out or "")
    if ver is not None and ver < AGENT_BROWSER_TARGET_VERSION:
        return ComponentStatus(
            key="agent-browser",
            label="agent-browser",
            state="outdated",
            installed_version=ver,
            target_version=AGENT_BROWSER_TARGET_VERSION,
            binary_path=cli_bin,
            reason=f"installed {format_version(ver)}, pinned v{AGENT_BROWSER_VERSION}",
        )

    return ComponentStatus(
        key="agent-browser",
        label="agent-browser",
        state="ok",
        installed_version=ver,
        binary_path=cli_bin,
    )


def detect_uv_status() -> ComponentStatus:
    _ensure_uv_in_path()
    uv_bin = shutil.which("uv")
    if not uv_bin:
        return ComponentStatus(
            key="uv",
            label="uv (Python package manager)",
            state="missing",
            reason="not installed (https://astral.sh/uv)",
        )

    out = _capture_stdout([uv_bin, "--version"])
    ver = parse_version(out or "")
    return ComponentStatus(
        key="uv",
        label="uv (Python package manager)",
        state="ok",
        installed_version=ver,
        binary_path=uv_bin,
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
        keys.append("opencode")
        # shortcut: always checked for host core regardless of opencode.agent_browser_enabled; plumb yaml flag if callers pass config
        keys.append("agent-browser")
    if "core" in host_svcs or "browser" in host_svcs or "ml-worker" in host_svcs:
        keys.append("uv")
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
        elif key == "opencode":
            statuses.append(detect_opencode_status(check_remote=check_remote))
        elif key == "agent-browser":
            statuses.append(detect_agent_browser_status())
        elif key == "uv":
            statuses.append(detect_uv_status())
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


def install_or_update_opencode(*, update: bool) -> bool:
    return _install_or_update_npm_cli("OpenCode CLI", "@opencode/cli@latest", update=update)


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fp:
        for chunk in iter(lambda: fp.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def install_or_update_agent_browser(host: HostInfo, *, update: bool) -> bool:
    plat = _agent_browser_platform(host)
    if not plat or plat not in AGENT_BROWSER_SHA256:
        print(
            f"[toolchain] Unsupported host platform for agent-browser: {host.os_name}/{host.arch}",
            file=sys.stderr,
        )
        return False

    asset = f"agent-browser-{plat}"
    expected_sha = AGENT_BROWSER_SHA256[plat]
    url = f"https://github.com/vercel-labs/agent-browser/releases/download/v{AGENT_BROWSER_VERSION}/{asset}"
    target_dir = Path.home() / ".local" / "bin"
    target_dir.mkdir(parents=True, exist_ok=True)
    target_path = target_dir / "agent-browser"
    action = "Updating" if update else "Installing"
    print(f"[toolchain] {action} agent-browser v{AGENT_BROWSER_VERSION} ({asset}) -> {target_path}...")

    tmp_path: Path | None = None
    try:
        fd, tmp_name = tempfile.mkstemp(prefix=".agent-browser.", dir=str(target_dir))
        os.close(fd)
        tmp_path = Path(tmp_name)

        curl_bin = shutil.which("curl")
        if curl_bin:
            res = run_cmd([curl_bin, "-fsSL", "-o", str(tmp_path), url], check=False)
            if res.returncode != 0:
                print(f"[toolchain] Failed to download {url}", file=sys.stderr)
                return False
        else:
            try:
                with urllib.request.urlopen(url, timeout=120) as resp, tmp_path.open("wb") as out_fp:
                    shutil.copyfileobj(resp, out_fp)
            except (urllib.error.URLError, OSError) as exc:
                print(f"[toolchain] Failed to download {url}: {exc}", file=sys.stderr)
                return False

        actual_sha = _sha256_file(tmp_path)
        if actual_sha != expected_sha:
            print(
                f"[toolchain] SHA-256 mismatch for {asset}: expected {expected_sha}, got {actual_sha}",
                file=sys.stderr,
            )
            return False

        os.chmod(tmp_path, 0o755)
        os.replace(tmp_path, target_path)
        tmp_path = None
    finally:
        if tmp_path is not None:
            tmp_path.unlink(missing_ok=True)

    if host.os_name == "darwin" and shutil.which("xattr"):
        subprocess.run(
            ["xattr", "-d", "com.apple.quarantine", str(target_path)],
            capture_output=True,
            check=False,
        )

    _ensure_local_bin_in_path()
    ver_out = _capture_stdout([str(target_path), "--version"])
    if not ver_out:
        print(f"[toolchain] Installed {target_path}, but `agent-browser --version` failed.", file=sys.stderr)
        return False
    return True


def install_or_update_uv(host: HostInfo, *, update: bool) -> bool:
    _ensure_uv_in_path()
    uv_bin = shutil.which("uv")
    if update and uv_bin:
        print("[toolchain] Updating uv via `uv self update`...")
        res = run_cmd([uv_bin, "self", "update"], check=False)
        if res.returncode == 0:
            return True

    if update and host.os_name == "darwin" and shutil.which("brew"):
        print("[toolchain] Updating uv via Homebrew (`brew upgrade uv`)...")
        res = run_cmd(["brew", "upgrade", "uv"], check=False)
        if res.returncode == 0:
            return True

    if not shutil.which("curl") and host.is_ubuntu_debian and shutil.which("apt-get"):
        run_cmd(_sudo_prefix() + ["apt-get", "update"], check=False)
        run_cmd(_sudo_prefix() + ["apt-get", "install", "-y", "--no-install-recommends", "curl", "ca-certificates"], check=False)

    if not shutil.which("curl"):
        print(
            "[toolchain] Error: `curl` not found, please install uv manually from https://docs.astral.sh/uv/getting-started/installation/",
            file=sys.stderr,
        )
        return False

    print("[toolchain] Installing uv via official Astral installer...")
    res = run_cmd(["sh", "-c", "curl -LsSf https://astral.sh/uv/install.sh | sh"], check=False)
    _ensure_uv_in_path()
    return res.returncode == 0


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


def has_opencode_api_key(yaml_data: dict[str, Any] | None = None) -> bool:
    """Return True if an OpenCode/Qwen provider API key is configured in env or engram.yaml."""
    if any(
        os.environ.get(var, "").strip()
        for var in ("OPENCODE_API_KEY", "OPENCODE_PROVIDER_API_KEY", "DASHSCOPE_API_KEY")
    ):
        return True
    if isinstance(yaml_data, dict):
        oc = yaml_data.get("opencode")
        if isinstance(oc, dict) and str(oc.get("api_key") or "").strip():
            return True
    return False


def ensure_host_toolchains(
    dep: DeploymentConfig,
    host: HostInfo,
    *,
    prompt_bool: Callable[[str, bool], bool],
    prompt_choice: Callable[[str, list[tuple[str, str]], str], str],
    non_interactive: bool = False,
    yaml_data: dict[str, Any] | None = None,
) -> list[ComponentStatus]:
    """Check host toolchains for hybrid mode and interactively install/update missing or outdated ones."""
    keys = required_component_keys(dep)
    if not keys:
        return []

    print("\nChecking host components (Rust, Node.js, OpenCode, agent-browser, uv, browser)...")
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
        if st.key == "opencode" and node_installed_now:
            st = detect_opencode_status(check_remote=True)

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
            elif st.key == "opencode":
                ok = install_or_update_opencode(update=False)
                st = detect_opencode_status(check_remote=False) if ok else st
            elif st.key == "agent-browser":
                ok = install_or_update_agent_browser(host, update=False)
                st = detect_agent_browser_status() if ok else st
            elif st.key == "uv":
                ok = install_or_update_uv(host, update=False)
                st = detect_uv_status() if ok else st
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
            elif st.key == "opencode":
                ok = install_or_update_opencode(update=True)
                st = detect_opencode_status(check_remote=False) if ok else st
            elif st.key == "agent-browser":
                ok = install_or_update_agent_browser(host, update=True)
                st = detect_agent_browser_status() if ok else st
            elif st.key == "uv":
                ok = install_or_update_uv(host, update=True)
                st = detect_uv_status() if ok else st
            elif st.key == "browser":
                kind = st.browser_kind or "chromium"
                ok = install_or_update_browser(host, kind, update=True)
                st = detect_browser_status(host) if ok else st
            if not ok:
                print(f"[toolchain] Failed to update {st.label}. Continuing with the current version.", file=sys.stderr)
            updated_statuses.append(st)

    if "core" in dep.host_services() and not has_opencode_api_key(yaml_data):
        print(
            "[toolchain] Note: OpenCode provider API key is not configured yet.\n"
            "            Set `opencode.api_key` via `./engram configure` or export `OPENCODE_PROVIDER_API_KEY`."
        )

    return updated_statuses
