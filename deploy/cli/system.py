"""System helpers: build, host venvs, Docker Compose control, systemd/launchd, and process manager."""

from __future__ import annotations

import os
import platform
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Callable, IO, Iterable

from .config_store import DeploymentConfig, HostInfo, REPO_ROOT


RUST_CORE_BINS = (
    "engram-core",
    "engram-media-mcp",
    "engram-memory-mcp",
    "engram-tasks-mcp",
    "engram-t3",
)

BUILDABLE_DOCKER_SERVICES = (
    "engram-core",
    "browser-audio-bridge",
    "engram-ml-worker",
)

UBUNTU_CORE_APT_PKGS = (
    "build-essential",
    "pkg-config",
    "cmake",
    "libprotobuf-dev",
    "protobuf-compiler",
    "ffmpeg",
    "curl",
    "python3-venv",
    "python3-pip",
)

UBUNTU_BROWSER_APT_PKGS = (
    "tigervnc-standalone-server",
    "xvfb",
    "openbox",
    "x11vnc",
    "novnc",
    "pulseaudio",
    "pulseaudio-utils",
    "dbus-x11",
    "xsel",
    "x11-xkb-utils",
    "fonts-noto-color-emoji",
    "libgl1-mesa-dri",
    "libegl-mesa0",
    "libgbm1",
    "libvulkan1",
    "mesa-vulkan-drivers",
    "mesa-va-drivers",
    "va-driver-all",
    "vainfo",
    "ffmpeg",
    "python3-venv",
    "python3-pip",
)


def run_cmd(
    cmd: list[str],
    cwd: Path | None = None,
    check: bool = True,
    env: dict[str, str] | None = None,
    log_fp: IO[str] | None = None,
) -> subprocess.CompletedProcess[str]:
    if log_fp is not None:
        log_fp.write(f"\n$ {' '.join(cmd)}\n")
        log_fp.flush()
        return subprocess.run(
            cmd,
            cwd=str(cwd) if cwd else None,
            check=check,
            env=env,
            text=True,
            stdout=log_fp,
            stderr=subprocess.STDOUT,
        )
    return subprocess.run(cmd, cwd=str(cwd) if cwd else None, check=check, env=env, text=True)


def docker_pull(
    dep: DeploymentConfig,
    host: HostInfo,
    compose_env: Path,
    log_fp: IO[str] | None = None,
) -> None:
    services = dep.docker_services()
    if not services or not shutil.which("docker"):
        return
    cmd = docker_compose_base(dep, host, compose_env) + ["pull", "--ignore-buildable"] + services
    if log_fp is None:
        print(f"[docker] {' '.join(cmd)}")
    run_cmd(cmd, cwd=REPO_ROOT, check=False, log_fp=log_fp)


def docker_build(
    dep: DeploymentConfig,
    host: HostInfo,
    compose_env: Path,
    log_fp: IO[str] | None = None,
) -> None:
    services = [s for s in dep.docker_services() if s in BUILDABLE_DOCKER_SERVICES]
    if not services:
        return
    if not shutil.which("docker"):
        raise RuntimeError("docker is not installed; cannot build Docker services.")
    cmd = docker_compose_base(dep, host, compose_env) + ["build"] + services
    if log_fp is None:
        print(f"[docker] {' '.join(cmd)}")
    run_cmd(cmd, cwd=REPO_ROOT, check=True, log_fp=log_fp)


def which_any(*names: str) -> str | None:
    for name in names:
        found = shutil.which(name)
        if found:
            return found
    return None


def docker_compose_base(dep: DeploymentConfig, host: HostInfo, compose_env: Path) -> list[str]:
    cmd = ["docker", "compose", "--env-file", str(compose_env)]
    for f in dep.compose_files(host):
        cmd.extend(["-f", str(f)])
    return cmd


def docker_up(dep: DeploymentConfig, host: HostInfo, compose_env: Path, build: bool = False) -> None:
    services = dep.docker_services()
    if not services:
        return
    cmd = docker_compose_base(dep, host, compose_env) + ["up", "-d"]
    if build:
        cmd.append("--build")
    cmd.extend(services)
    print(f"[docker] {' '.join(cmd)}")
    run_cmd(cmd, cwd=REPO_ROOT, check=True)


def docker_down(dep: DeploymentConfig, host: HostInfo, compose_env: Path) -> None:
    cmd = docker_compose_base(dep, host, compose_env) + ["down"]
    print(f"[docker] {' '.join(cmd)}")
    run_cmd(cmd, cwd=REPO_ROOT, check=False)


def docker_container_status(container_name: str) -> str:
    if not shutil.which("docker"):
        return "docker-missing"
    res = subprocess.run(
        ["docker", "inspect", "-f", "{{.State.Status}}", container_name],
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode != 0:
        return "stopped"
    return res.stdout.strip() or "unknown"


# --- Build & Host Setup ---

def install_ubuntu_apt_packages(packages: Iterable[str]) -> bool:
    pkgs = sorted(set(packages))
    if not pkgs:
        return True
    if not shutil.which("apt-get"):
        print("Skipping apt install: apt-get not found.")
        return False
    prefix = [] if os.geteuid() == 0 else (["sudo"] if shutil.which("sudo") else [])
    print(f"[apt] Installing packages: {' '.join(pkgs)}")
    try:
        run_cmd(prefix + ["apt-get", "update"], check=True)
        run_cmd(prefix + ["apt-get", "install", "-y", "--no-install-recommends"] + pkgs, check=True)
        return True
    except subprocess.CalledProcessError as exc:
        print(f"[apt] Warning: package installation exited with {exc.returncode}", file=sys.stderr)
        return False


def ufw_is_enabled() -> bool:
    """Return True if UFW is installed and enabled in /etc/ufw/ufw.conf (no sudo required)."""
    if not shutil.which("ufw"):
        return False
    conf = Path("/etc/ufw/ufw.conf")
    if not conf.is_file():
        return False
    try:
        for line in conf.read_text(encoding="utf-8", errors="ignore").splitlines():
            if line.strip().lower() == "enabled=yes":
                return True
    except OSError:
        return False
    return False


def lan_subnet_for_ip(ip: str) -> str:
    parts = ip.strip().split(".")
    if len(parts) == 4 and all(p.isdigit() and 0 <= int(p) <= 255 for p in parts):
        return f"{parts[0]}.{parts[1]}.{parts[2]}.0/24"
    return "any"


def configure_ufw_lan_ports(ports: Iterable[tuple[int, str]], subnet: str) -> bool:
    """Open configured ENGRAM TCP ports in UFW for the local LAN subnet."""
    if not shutil.which("ufw"):
        return False
    prefix = [] if os.geteuid() == 0 else (["sudo"] if shutil.which("sudo") else [])
    ok = True
    seen: set[int] = set()
    for port, comment in ports:
        if port in seen or not (1 <= port <= 65535):
            continue
        seen.add(port)
        cmd = prefix + ["ufw", "allow"]
        if subnet and subnet != "any":
            cmd.extend(["from", subnet, "to", "any", "port", str(port), "proto", "tcp"])
        else:
            cmd.append(f"{port}/tcp")
        cmd.extend(["comment", comment])
        print(f"[ufw] {' '.join(cmd)}")
        res = run_cmd(cmd, check=False)
        if res.returncode != 0:
            ok = False
    return ok


def build_web_ui(log_fp: IO[str] | None = None) -> None:
    web_dir = REPO_ROOT / "web"
    if not (web_dir / "package.json").is_file():
        return
    if not shutil.which("npm"):
        raise RuntimeError("npm is not installed; install Node.js 22+ to build web UI.")
    if log_fp is None:
        print("[build] Building Web UI (web/dist)...")
    run_cmd(["npm", "install", "--no-audit", "--no-fund"], cwd=web_dir, check=True, log_fp=log_fp)
    run_cmd(["npm", "run", "build"], cwd=web_dir, check=True, log_fp=log_fp)


def build_rust_binaries(bins: Iterable[str], log_fp: IO[str] | None = None) -> None:
    bin_list = list(bins)
    if not bin_list:
        return
    cargo_bin_dir = Path.home() / ".cargo" / "bin"
    if cargo_bin_dir.is_dir():
        cur_path = os.environ.get("PATH", "")
        if str(cargo_bin_dir) not in cur_path.split(os.pathsep):
            os.environ["PATH"] = f"{cargo_bin_dir}{os.pathsep}{cur_path}" if cur_path else str(cargo_bin_dir)
    if not shutil.which("cargo"):
        raise RuntimeError("cargo is not installed; install Rust (https://rustup.rs) first.")
    cmd = ["cargo", "build", "--release", "--workspace"]
    for b in bin_list:
        cmd.extend(["--bin", b])
    if log_fp is None:
        print(f"[build] Building Rust release binaries: {', '.join(bin_list)}...")
    run_cmd(cmd, cwd=REPO_ROOT, check=True, log_fp=log_fp)


def _ensure_venv_with_pip(venv_dir: Path, label: str, log_fp: IO[str] | None = None) -> Path:
    py_bin = venv_dir / "bin" / "python"
    pip_bin = venv_dir / "bin" / "pip"
    if not py_bin.is_file() or not pip_bin.is_file():
        if venv_dir.exists():
            shutil.rmtree(venv_dir, ignore_errors=True)
        if log_fp is None:
            print(f"[venv] Creating {label} virtualenv at {venv_dir}...")
        venv_dir.parent.mkdir(parents=True, exist_ok=True)
        res = run_cmd([sys.executable, "-m", "venv", str(venv_dir)], check=False, log_fp=log_fp)
        if res.returncode != 0 or not pip_bin.is_file():
            shutil.rmtree(venv_dir, ignore_errors=True)
            raise RuntimeError(
                f"Failed to create Python virtualenv for {label} (missing ensurepip/pip). "
                "On Ubuntu/Debian run: sudo apt-get install -y python3-venv python3-pip"
            )
    return py_bin


def ensure_browser_venv(dep: DeploymentConfig, log_fp: IO[str] | None = None) -> Path:
    venv_dir = dep.resolved_data_dir() / "venvs" / "browser-bridge"
    py_bin = _ensure_venv_with_pip(venv_dir, "browser-audio-bridge", log_fp=log_fp)
    if log_fp is None:
        print("[venv] Installing browser-audio-bridge Python dependencies...")
    run_cmd(
        [
            str(py_bin),
            "-m",
            "pip",
            "install",
            "--upgrade",
            "aiohttp>=3.9,<4.0",
            "playwright>=1.48",
            "pychromecast>=14.0,<15.0",
            "pyyaml>=6.0,<7.0",
        ],
        check=True,
        log_fp=log_fp,
    )
    return py_bin


def ensure_ml_worker_venv(dep: DeploymentConfig, log_fp: IO[str] | None = None) -> Path:
    venv_dir = dep.resolved_data_dir() / "venvs" / "ml-worker"
    py_bin = _ensure_venv_with_pip(venv_dir, "ml-worker", log_fp=log_fp)
    if log_fp is None:
        print("[venv] Installing ml-worker Python dependencies (CPU PyTorch + voice stack)...")
    run_cmd(
        [
            str(py_bin),
            "-m",
            "pip",
            "install",
            "--extra-index-url",
            "https://download.pytorch.org/whl/cpu",
            "-e",
            f"{REPO_ROOT / 'services' / 'ml-worker'}[voice]",
        ],
        check=True,
        log_fp=log_fp,
    )
    return py_bin


class BackgroundSetupTask:
    """Runs Docker pulls and host builds in a background thread while the user configures engram.yaml."""

    def __init__(self, log_path: Path, steps: list[tuple[str, Callable[[IO[str]], None]]]) -> None:
        self.log_path = log_path
        self._steps = steps
        self.current_step: str = "initializing"
        self.completed: list[str] = []
        self.error: Exception | None = None
        self._done = threading.Event()
        self._thread = threading.Thread(target=self._run, name="engram-setup-build", daemon=True)

    def start(self) -> None:
        self.log_path.parent.mkdir(parents=True, exist_ok=True)
        self._thread.start()

    def is_done(self) -> bool:
        return self._done.is_set()

    def _run(self) -> None:
        try:
            with self.log_path.open("w", encoding="utf-8") as log_fp:
                for label, fn in self._steps:
                    self.current_step = label
                    log_fp.write(f"=== {label} ===\n")
                    log_fp.flush()
                    fn(log_fp)
                    self.completed.append(label)
            self.current_step = "done"
        except Exception as exc:  # noqa: BLE001
            self.error = exc
        finally:
            self._done.set()

    def wait_with_progress(self) -> None:
        if not self.is_done():
            print(f"\nWaiting for background download/build to finish (log: {self.log_path})...")
            last_shown = ""
            while not self.is_done():
                if self.current_step != last_shown:
                    print(f"  ... {self.current_step} ({len(self.completed)}/{len(self._steps)})")
                    last_shown = self.current_step
                self._done.wait(timeout=1.5)
        self._thread.join()
        if self.error is not None:
            tail = ""
            try:
                lines = self.log_path.read_text(encoding="utf-8", errors="replace").splitlines()
                if lines:
                    tail = "\n--- Last log lines ---\n" + "\n".join(lines[-20:])
            except OSError:
                pass
            raise RuntimeError(
                f"Background build/download failed at step '{self.current_step}': "
                f"{self.error}\nSee log for details: {self.log_path}{tail}"
            )
        print(f"  ✓ Background download and build finished ({len(self.completed)}/{len(self._steps)}).")


# --- Background PID process manager (when autostart/systemd is off) ---

def _pid_file(dep: DeploymentConfig, service: str) -> Path:
    run_dir = dep.resolved_data_dir() / "run"
    run_dir.mkdir(parents=True, exist_ok=True)
    return run_dir / f"{service}.pid"


def log_file_path(dep: DeploymentConfig, service: str) -> Path:
    log_dir = dep.resolved_data_dir() / "logs"
    log_dir.mkdir(parents=True, exist_ok=True)
    return log_dir / f"{service}.log"


def read_running_pid(dep: DeploymentConfig, service: str) -> int | None:
    pf = _pid_file(dep, service)
    if not pf.is_file():
        return None
    try:
        pid = int(pf.read_text(encoding="utf-8").strip())
        os.kill(pid, 0)
        return pid
    except (ValueError, ProcessLookupError, PermissionError):
        pf.unlink(missing_ok=True)
        return None


def start_background_host_service(dep: DeploymentConfig, service: str, config_path: Path) -> int:
    existing = read_running_pid(dep, service)
    if existing is not None:
        print(f"[host] {service} already running (pid {existing})")
        return existing

    engram_entry = REPO_ROOT / "engram"
    lf = log_file_path(dep, service)
    with lf.open("a", encoding="utf-8") as log_fp:
        proc = subprocess.Popen(
            [str(engram_entry), "--config", str(config_path), "run", service],
            cwd=str(REPO_ROOT),
            stdin=subprocess.DEVNULL,
            stdout=log_fp,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
    _pid_file(dep, service).write_text(f"{proc.pid}\n", encoding="utf-8")
    print(f"[host] Started {service} (pid {proc.pid}, log: {lf})")
    return proc.pid


def stop_background_host_service(dep: DeploymentConfig, service: str) -> None:
    pid = read_running_pid(dep, service)
    if pid is None:
        return
    print(f"[host] Stopping {service} (pid {pid})...")
    try:
        os.killpg(pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    except PermissionError:
        os.kill(pid, signal.SIGTERM)

    for _ in range(30):
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            break
        time.sleep(0.1)
    else:
        try:
            os.killpg(pid, signal.SIGKILL)
        except Exception:
            pass
    _pid_file(dep, service).unlink(missing_ok=True)


# --- systemd --user (Linux) & launchd (macOS) autostart ---

def systemd_user_available() -> bool:
    if platform.system().lower() != "linux" or not shutil.which("systemctl"):
        return False
    res = subprocess.run(
        ["systemctl", "--user", "show-environment"],
        capture_output=True,
        text=True,
        check=False,
    )
    return res.returncode == 0


def systemd_unit_name(service: str) -> str:
    return f"engram-{service}.service"


def systemd_unit_dir() -> Path:
    return Path.home() / ".config" / "systemd" / "user"


def render_systemd_unit(service: str, config_path: Path, dep: DeploymentConfig) -> str:
    engram_entry = REPO_ROOT / "engram"
    after = "network-online.target"
    if service == "core":
        after += " engram-docker.service"
    return (
        "[Unit]\n"
        f"Description=ENGRAM Host Service ({service})\n"
        f"After={after}\n"
        "Wants=network-online.target\n"
        "\n"
        "[Service]\n"
        "Type=simple\n"
        f"WorkingDirectory={REPO_ROOT}\n"
        f"ExecStart={engram_entry} --config {config_path.resolve()} run {service}\n"
        "Restart=on-failure\n"
        "RestartSec=5\n"
        f"StandardOutput=append:{log_file_path(dep, service)}\n"
        f"StandardError=append:{log_file_path(dep, service)}\n"
        "\n"
        "[Install]\n"
        "WantedBy=default.target\n"
    )


def render_systemd_docker_unit(config_path: Path) -> str:
    engram_entry = REPO_ROOT / "engram"
    return (
        "[Unit]\n"
        "Description=ENGRAM Docker Infrastructure Stack\n"
        "After=network-online.target\n"
        "Wants=network-online.target\n"
        "\n"
        "[Service]\n"
        "Type=oneshot\n"
        "RemainAfterExit=yes\n"
        f"WorkingDirectory={REPO_ROOT}\n"
        f"ExecStart={engram_entry} --config {config_path.resolve()} docker-up\n"
        f"ExecStop={engram_entry} --config {config_path.resolve()} docker-down\n"
        "TimeoutStartSec=300\n"
        "\n"
        "[Install]\n"
        "WantedBy=default.target\n"
    )


def install_systemd_units(dep: DeploymentConfig, config_path: Path) -> list[str]:
    unit_dir = systemd_unit_dir()
    unit_dir.mkdir(parents=True, exist_ok=True)
    installed: list[str] = []

    # Remove stale units from previous mode
    for svc in ("core", "browser", "ml-worker", "t3-bridge", "docker"):
        unit = systemd_unit_name(svc)
        if systemd_user_available():
            subprocess.run(["systemctl", "--user", "disable", "--now", unit], capture_output=True, check=False)
        (unit_dir / unit).unlink(missing_ok=True)

    if dep.docker_services():
        docker_unit = systemd_unit_name("docker")
        (unit_dir / docker_unit).write_text(render_systemd_docker_unit(config_path), encoding="utf-8")
        installed.append(docker_unit)

    for svc in dep.host_services():
        unit = systemd_unit_name(svc)
        (unit_dir / unit).write_text(render_systemd_unit(svc, config_path, dep), encoding="utf-8")
        installed.append(unit)

    if systemd_user_available():
        run_cmd(["systemctl", "--user", "daemon-reload"], check=True)
        for unit in installed:
            run_cmd(["systemctl", "--user", "enable", unit], check=True)
        # Enable linger so user services start on boot without interactive login
        user = os.environ.get("USER") or ""
        if user and shutil.which("loginctl"):
            res = subprocess.run(["loginctl", "enable-linger", user], capture_output=True, text=True, check=False)
            if res.returncode != 0:
                print(
                    f"[systemd] Note: run `sudo loginctl enable-linger {user}` so services start on boot before SSH login."
                )
    else:
        print(f"[systemd] Unit files written to {unit_dir} (systemd --user bus not active in this shell).")
    return installed


def remove_systemd_units() -> None:
    unit_dir = systemd_unit_dir()
    for svc in ("core", "browser", "ml-worker", "t3-bridge", "docker"):
        unit = systemd_unit_name(svc)
        if systemd_user_available():
            subprocess.run(["systemctl", "--user", "disable", "--now", unit], capture_output=True, check=False)
        (unit_dir / unit).unlink(missing_ok=True)
    if systemd_user_available():
        subprocess.run(["systemctl", "--user", "daemon-reload"], capture_output=True, check=False)


def systemd_service_state(service: str) -> str | None:
    unit = systemd_unit_name(service)
    if not (systemd_unit_dir() / unit).is_file() or not systemd_user_available():
        return None
    res = subprocess.run(
        ["systemctl", "--user", "is-active", unit],
        capture_output=True,
        text=True,
        check=False,
    )
    return res.stdout.strip() or "inactive"


# --- launchd (macOS) autostart ---

def launchd_plist_path(service: str) -> Path:
    return Path.home() / "Library" / "LaunchAgents" / f"com.engram.{service}.plist"


def render_launchd_plist(service: str, config_path: Path, dep: DeploymentConfig) -> str:
    engram_entry = REPO_ROOT / "engram"
    lf = log_file_path(dep, service)
    return (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" '
        '"http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n'
        '<plist version="1.0">\n'
        "<dict>\n"
        f"  <key>Label</key><string>com.engram.{service}</string>\n"
        "  <key>ProgramArguments</key>\n"
        "  <array>\n"
        f"    <string>{engram_entry}</string>\n"
        "    <string>--config</string>\n"
        f"    <string>{config_path.resolve()}</string>\n"
        "    <string>run</string>\n"
        f"    <string>{service}</string>\n"
        "  </array>\n"
        f"  <key>WorkingDirectory</key><string>{REPO_ROOT}</string>\n"
        "  <key>RunAtLoad</key><true/>\n"
        "  <key>KeepAlive</key><true/>\n"
        f"  <key>StandardOutPath</key><string>{lf}</string>\n"
        f"  <key>StandardErrorPath</key><string>{lf}</string>\n"
        "</dict>\n"
        "</plist>\n"
    )


def install_launchd_agents(dep: DeploymentConfig, config_path: Path) -> list[Path]:
    installed: list[Path] = []
    for svc in ("core", "browser", "ml-worker", "t3-bridge"):
        p = launchd_plist_path(svc)
        if p.is_file():
            subprocess.run(["launchctl", "unload", str(p)], capture_output=True, check=False)
            p.unlink(missing_ok=True)
    for svc in dep.host_services():
        p = launchd_plist_path(svc)
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(render_launchd_plist(svc, config_path, dep), encoding="utf-8")
        subprocess.run(["launchctl", "load", "-w", str(p)], capture_output=True, check=False)
        installed.append(p)
    return installed


def remove_launchd_agents() -> None:
    for svc in ("core", "browser", "ml-worker", "t3-bridge"):
        p = launchd_plist_path(svc)
        if p.is_file():
            subprocess.run(["launchctl", "unload", str(p)], capture_output=True, check=False)
            p.unlink(missing_ok=True)


# --- Health Probes ---

def probe_http(url: str, timeout: float = 1.5) -> bool:
    try:
        with urllib.request.urlopen(url, timeout=timeout) as resp:
            return 200 <= resp.status < 400
    except (urllib.error.URLError, TimeoutError, OSError):
        return False


def probe_tcp(host: str, port: int, timeout: float = 1.0) -> bool:
    try:
        with socket.create_connection((host, port), timeout=timeout):
            return True
    except OSError:
        return False
