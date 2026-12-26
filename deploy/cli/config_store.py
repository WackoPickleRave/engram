"""Configuration loading, deployment topology resolution, and YAML updates for ENGRAM CLI."""

from __future__ import annotations

import os
import platform
import re
import shutil
import socket
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

# Reuse the zero-dependency YAML loader from sync_compose_env.py
REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPTS_DIR = REPO_ROOT / "deploy" / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from sync_compose_env import extract_compose_env, load_yaml_file  # type: ignore[import-not-found]


VALID_MODES = ("hybrid", "docker")
VALID_TARGETS = ("host", "docker")
VALID_T3_MODES = ("auto", "host", "disabled")

DEFAULT_INFRA_DOCKER_SERVICES = (
    "music-assistant",
    "engram-qdrant",
    "engram-bark",
)


@dataclass
class HostInfo:
    os_name: str  # "linux" | "darwin" | other
    arch: str  # "x86_64" | "aarch64" | "arm64" | ...
    docker_arch: str  # "amd64" | "arm64"
    is_ubuntu_debian: bool

    @classmethod
    def detect(cls) -> "HostInfo":
        sys_name = platform.system().lower()
        raw_arch = platform.machine().lower()
        if raw_arch in {"x86_64", "amd64"}:
            docker_arch = "amd64"
        elif raw_arch in {"aarch64", "arm64"}:
            docker_arch = "arm64"
        else:
            docker_arch = raw_arch

        is_deb = False
        if sys_name == "linux":
            os_release = Path("/etc/os-release")
            if os_release.is_file():
                text = os_release.read_text(encoding="utf-8", errors="ignore").lower()
                is_deb = any(tok in text for tok in ("ubuntu", "debian"))
        return cls(
            os_name=sys_name,
            arch=raw_arch,
            docker_arch=docker_arch,
            is_ubuntu_debian=is_deb,
        )


def has_local_t3_cli() -> bool:
    """Return True if the `t3` CLI is installed locally on this host."""
    if shutil.which("t3"):
        return True
    home = Path.home()
    return (home / ".local" / "bin" / "t3").is_file() or (home / ".t3" / "bin" / "t3").is_file()


def has_dri_render_node() -> bool:
    """Return True if at least one Linux DRM render node (/dev/dri/renderD*) exists."""
    dri_dir = Path("/dev/dri")
    return dri_dir.is_dir() and any(dri_dir.glob("renderD*"))


@dataclass
class DeploymentConfig:
    mode: str = "hybrid"
    core: str = "host"
    browser: str = "host"
    ml_worker: str = "docker"
    t3_bridge: str = "auto"
    autostart: bool = False
    data_dir: str = ""
    browser_gpu: str = "auto"

    def resolved_data_dir(self) -> Path:
        if self.data_dir.strip():
            return Path(os.path.expanduser(self.data_dir.strip())).resolve()
        return (Path.home() / ".local" / "share" / "engram").resolve()

    def t3_bridge_enabled(self) -> bool:
        if self.t3_bridge == "host":
            return True
        if self.t3_bridge == "disabled":
            return False
        # auto: enable in Docker mode or whenever the `t3` CLI is installed locally on the host
        return self.effective_core() == "docker" or has_local_t3_cli()

    def effective_core(self) -> str:
        return "docker" if self.mode == "docker" else self.core

    def effective_browser(self) -> str:
        return "docker" if self.mode == "docker" else self.browser

    def effective_ml_worker(self) -> str:
        return "docker" if self.mode == "docker" else self.ml_worker

    def host_services(self) -> list[str]:
        services: list[str] = []
        if self.effective_ml_worker() == "host":
            services.append("ml-worker")
        if self.effective_browser() == "host":
            services.append("browser")
        if self.t3_bridge_enabled():
            services.append("t3-bridge")
        if self.effective_core() == "host":
            services.append("core")
        return services

    def docker_services(self) -> list[str]:
        services: list[str] = list(DEFAULT_INFRA_DOCKER_SERVICES)
        if self.effective_ml_worker() == "docker":
            services.append("engram-ml-worker")
        if self.effective_browser() == "docker":
            services.append("browser-audio-bridge")
        if self.effective_core() == "docker":
            services.append("engram-core")
        return services

    def compose_files(self, host: HostInfo) -> list[Path]:
        files = [REPO_ROOT / "docker-compose.yml"]
        if self.mode == "docker":
            if host.os_name == "linux":
                files.append(REPO_ROOT / "docker-compose.linux.yml")
        else:
            files.append(REPO_ROOT / "docker-compose.hybrid.yml")
            if host.os_name == "linux":
                files.append(REPO_ROOT / "docker-compose.hybrid.linux.yml")
        if (
            host.os_name == "linux"
            and self.effective_browser() == "docker"
            and self.browser_gpu != "disabled"
            and has_dri_render_node()
        ):
            files.append(REPO_ROOT / "docker-compose.gpu.yml")
        return files


def _dig(data: dict[str, Any], *keys: str, default: Any = None) -> Any:
    cur: Any = data
    for key in keys:
        if not isinstance(cur, dict) or key not in cur:
            return default
        cur = cur[key]
    return default if cur is None else cur


def parse_deployment_config(yaml_data: dict[str, Any]) -> DeploymentConfig:
    raw_gpu = str(_dig(yaml_data, "media", "browser_bridge", "gpu", default="auto") or "auto").strip().lower()
    browser_gpu = raw_gpu if raw_gpu in {"auto", "enabled", "disabled"} else "auto"

    dep = yaml_data.get("deployment")
    if not isinstance(dep, dict):
        return DeploymentConfig(browser_gpu=browser_gpu)

    mode = str(dep.get("mode") or "hybrid").strip().lower()
    if mode not in VALID_MODES:
        mode = "hybrid"

    svcs = dep.get("services") if isinstance(dep.get("services"), dict) else {}
    core = str(svcs.get("core") or ("docker" if mode == "docker" else "host")).strip().lower()
    browser = str(svcs.get("browser") or ("docker" if mode == "docker" else "host")).strip().lower()
    ml_worker = str(svcs.get("ml_worker") or "docker").strip().lower()
    t3_bridge = str(svcs.get("t3_bridge") or "auto").strip().lower()

    if core not in VALID_TARGETS:
        core = "host"
    if browser not in VALID_TARGETS:
        browser = "host"
    if ml_worker not in VALID_TARGETS:
        ml_worker = "docker"
    if t3_bridge not in VALID_T3_MODES:
        t3_bridge = "auto"

    autostart = bool(dep.get("autostart", False))
    data_dir = str(dep.get("data_dir") or "").strip()

    return DeploymentConfig(
        mode=mode,
        core=core,
        browser=browser,
        ml_worker=ml_worker,
        t3_bridge=t3_bridge,
        autostart=autostart,
        data_dir=data_dir,
        browser_gpu=browser_gpu,
    )


def render_deployment_yaml_block(cfg: DeploymentConfig) -> str:
    autostart_str = "true" if cfg.autostart else "false"
    data_dir_escaped = cfg.data_dir.replace('"', '\\"')
    return (
        "deployment:\n"
        "  # hybrid (host-first: engram-core + opencode on host, infra in Docker) | docker (full Docker stack)\n"
        f'  mode: "{cfg.mode}"\n'
        "  services:\n"
        f'    core: "{cfg.core}"            # host | docker\n'
        f'    browser: "{cfg.browser}"         # host | docker\n'
        f'    ml_worker: "{cfg.ml_worker}"     # host | docker\n'
        f'    t3_bridge: "{cfg.t3_bridge}"       # auto (on in docker mode or if local `t3` CLI is installed) | host | disabled\n'
        f"  autostart: {autostart_str}          # true = install/enable systemd (Linux) or launchd (macOS) units\n"
        f'  data_dir: "{data_dir_escaped}"              # empty = ~/.local/share/engram for host-mode state/logs/venvs\n'
    )


def upsert_deployment_section(config_path: Path, cfg: DeploymentConfig) -> None:
    """Update or append the top-level `deployment:` block while preserving comments in engram.yaml."""
    text = config_path.read_text(encoding="utf-8")
    new_block = render_deployment_yaml_block(cfg)

    # Match top-level `deployment:` through the next top-level key or EOF
    pattern = re.compile(r"(?ms)^deployment:[ \t]*\n(?:(?:[ \t]+.*|#.*)?\n)*")
    if pattern.search(text):
        updated = pattern.sub(new_block, text, count=1)
    else:
        sep = "\n" if text.endswith("\n") else "\n\n"
        updated = f"{text}{sep}{new_block}"
    config_path.write_text(updated, encoding="utf-8")


def detect_lan_ip() -> str:
    """Best-effort detection of the host's primary LAN IPv4 address (no network traffic sent)."""
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            sock.connect(("192.0.2.1", 80))
            ip = sock.getsockname()[0]
            if ip and not ip.startswith("127."):
                return ip
    except OSError:
        pass
    return ""


def _format_yaml_scalar(value: Any) -> str:
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return str(value)
    text = str(value).replace("\\", "\\\\").replace('"', '\\"')
    return f'"{text}"'


def _split_value_and_comment(raw: str) -> tuple[str, str]:
    in_single = False
    in_double = False
    for idx, ch in enumerate(raw):
        if ch == "'" and not in_double:
            in_single = not in_single
        elif ch == '"' and not in_single:
            in_double = not in_double
        elif ch == "#" and not in_single and not in_double:
            if idx == 0 or raw[idx - 1].isspace():
                # Preserve spacing before the inline comment
                val_part = raw[:idx].rstrip()
                comment_part = raw[len(val_part) :]
                return val_part, comment_part
    return raw.rstrip(), ""


def update_yaml_scalars(config_path: Path, updates: dict[tuple[str, ...], Any]) -> None:
    """Update nested scalar values in a YAML file while preserving all comments and formatting.

    Missing keys whose parent mapping already exists in the file are inserted at the end of that
    parent block so new schema fields are never silently dropped.
    """
    if not updates:
        return
    lines = config_path.read_text(encoding="utf-8").splitlines(keepends=True)
    stack: list[tuple[int, str]] = []
    out_lines: list[str] = []
    applied: set[tuple[str, ...]] = set()
    parent_insert_idx: dict[tuple[str, ...], int] = {}
    parent_child_indent: dict[tuple[str, ...], int] = {}

    for line in lines:
        stripped_nl = line.rstrip("\r\n")
        nl = line[len(stripped_nl) :]
        trimmed = stripped_nl.lstrip(" ")

        if not trimmed or trimmed.startswith("#") or trimmed.startswith("- "):
            out_lines.append(line)
            continue

        if ":" not in trimmed:
            out_lines.append(line)
            continue

        indent = len(stripped_nl) - len(trimmed)
        key_raw, _, rest = trimmed.partition(":")
        key = key_raw.strip().strip('"').strip("'")

        while stack and indent <= stack[-1][0]:
            stack.pop()
        parent = tuple(k for _, k in stack)
        path = parent + (key,)

        val_part, comment_part = _split_value_and_comment(rest)
        if not val_part.strip():
            # Nested mapping header
            stack.append((indent, key))
            out_lines.append(line)
            parent_insert_idx[path] = len(out_lines)
            parent_child_indent.setdefault(path, indent + 2)
            for depth in range(1, len(parent) + 1):
                parent_insert_idx[parent[:depth]] = len(out_lines)
            continue

        if path in updates:
            formatted = _format_yaml_scalar(updates[path])
            rebuilt = f"{' ' * indent}{key}: {formatted}{comment_part}{nl}"
            out_lines.append(rebuilt)
            applied.add(path)
        else:
            out_lines.append(line)

        if parent:
            parent_child_indent[parent] = indent
            for depth in range(1, len(parent) + 1):
                parent_insert_idx[parent[:depth]] = len(out_lines)

    pending_by_parent: dict[tuple[str, ...], list[tuple[str, Any]]] = {}
    for path, val in updates.items():
        if path in applied or len(path) < 2:
            continue
        parent = path[:-1]
        if parent in parent_insert_idx:
            pending_by_parent.setdefault(parent, []).append((path[-1], val))

    if pending_by_parent:
        for parent, entries in sorted(
            pending_by_parent.items(), key=lambda item: parent_insert_idx[item[0]], reverse=True
        ):
            idx = parent_insert_idx[parent]
            child_indent = parent_child_indent.get(parent, len(parent) * 2)
            if idx > 0 and not out_lines[idx - 1].endswith("\n"):
                out_lines[idx - 1] += "\n"
            inserted = [
                f"{' ' * child_indent}{leaf}: {_format_yaml_scalar(val)}\n" for leaf, val in entries
            ]
            out_lines[idx:idx] = inserted

    config_path.write_text("".join(out_lines), encoding="utf-8")


def has_legacy_config(yaml_data: dict[str, Any]) -> bool:
    """Return True if yaml_data contains a legacy `codex:` section or `codex_realtime` pipeline mode."""
    if isinstance(yaml_data.get("codex"), dict):
        return True
    pipeline_mode = _dig(yaml_data, "voice", "pipeline_mode")
    return isinstance(pipeline_mode, str) and pipeline_mode.strip() == "codex_realtime"


def _render_migrated_opencode_block(legacy: dict[str, Any]) -> str:
    """Map compatible fields from a legacy `codex:` block into canonical `opencode:` YAML."""
    raw_transport = str(legacy.get("transport") or "").strip().lower()
    transport = "http" if raw_transport == "http" else "managed"

    raw_bin = str(legacy.get("bin") or "").strip()
    bin_name = raw_bin if (raw_bin and Path(raw_bin).name.lower() != "codex") else "opencode"

    workdir = str(legacy.get("workdir") or "/workspace").strip() or "/workspace"
    raw_home = str(legacy.get("home") or "").strip()
    home = "/var/lib/engram/opencode" if (not raw_home or raw_home == "/var/lib/engram/codex") else raw_home

    skills_host_dir = str(legacy.get("skills_host_dir") or "./data/skills").strip() or "./data/skills"
    skills_dir = str(legacy.get("skills_dir") or "/var/lib/engram/skills").strip() or "/var/lib/engram/skills"

    raw_model = str(legacy.get("working_model") or "").strip()
    working_model = raw_model if raw_model.lower().startswith("qwen") else "qwen3.8-omni-flash"

    raw_effort = str(legacy.get("interactive_effort") or "low").strip().lower()
    interactive_effort = raw_effort if raw_effort in {"none", "low", "medium", "high"} else "low"
    raw_bg_effort = str(legacy.get("background_effort") or "low").strip().lower()
    background_effort = raw_bg_effort if raw_bg_effort in {"none", "low", "medium", "high"} else "low"

    raw_reasoning = str(legacy.get("reasoning_summary") or "concise").strip().lower()
    reasoning_summary = raw_reasoning if raw_reasoning in {"none", "concise", "auto", "detailed"} else "concise"

    raw_approval = str(legacy.get("approval_policy") or "").strip().lower()
    permission_mode = "ask" if raw_approval in {"on-request", "untrusted"} else "allow"

    tool_progress = legacy.get("tool_progress_feedback_sec")
    tool_progress_val = float(tool_progress) if isinstance(tool_progress, (int, float)) and not isinstance(tool_progress, bool) else 3.0
    approval_timeout = legacy.get("approval_timeout_sec")
    approval_timeout_val = float(approval_timeout) if isinstance(approval_timeout, (int, float)) and not isinstance(approval_timeout, bool) else 30.0

    mock_mode = bool(legacy.get("mock_mode", False))
    raw_ab = legacy.get("agent_browser_enabled")
    if raw_ab is None:
        raw_ab = legacy.get("playwright_cli_enabled", True)
    agent_browser_enabled = bool(raw_ab)

    legacy_vt = legacy.get("voice_thread") if isinstance(legacy.get("voice_thread"), dict) else {}
    vt_defaults: list[tuple[str, Any]] = [
        ("compact_tokens", 160000),
        ("compact_turns", 40),
        ("rotate_max_tokens", 320000),
        ("rotate_max_turns", 100),
        ("rotate_max_age_hours", 24),
        ("maintenance_idle_sec", 15.0),
    ]
    vt_lines: list[str] = []
    seen_vt: set[str] = set()
    for k, default_v in vt_defaults:
        v = legacy_vt.get(k, default_v)
        vt_lines.append(f"    {k}: {_format_yaml_scalar(default_v if v is None else v)}\n")
        seen_vt.add(k)
    for k, v in legacy_vt.items():
        if k not in seen_vt and v is not None and not isinstance(v, (dict, list)):
            vt_lines.append(f"    {k}: {_format_yaml_scalar(v)}\n")

    lines = [
        "opencode:\n",
        f"  transport: {_format_yaml_scalar(transport)}        # managed | http\n",
        f"  bin: {_format_yaml_scalar(bin_name)}\n",
        "  port: 4096\n",
        '  server_url: ""\n',
        '  server_password: ""\n',
        f"  workdir: {_format_yaml_scalar(workdir)}\n",
        f"  home: {_format_yaml_scalar(home)}\n",
        f"  skills_host_dir: {_format_yaml_scalar(skills_host_dir)}\n",
        f"  skills_dir: {_format_yaml_scalar(skills_dir)}\n",
        '  provider: "qwen"\n',
        '  api_key: ""\n',
        '  region: "ap-southeast-1"\n',
        '  workspace_id: ""\n',
        '  base_url: ""\n',
        f"  working_model: {_format_yaml_scalar(working_model)}\n",
        '  front_model: ""\n',
        '  front_effort: "none"\n',
        '  brain_model: ""\n',
        f"  brain_effort: {_format_yaml_scalar(background_effort)}\n",
        f"  interactive_effort: {_format_yaml_scalar(interactive_effort)}\n",
        f"  background_effort: {_format_yaml_scalar(background_effort)}\n",
        '  tool_choice: "auto"\n',
        f"  reasoning_summary: {_format_yaml_scalar(reasoning_summary)} # none | concise | auto | detailed\n",
        f"  permission_mode: {_format_yaml_scalar(permission_mode)} # allow | ask | read-only\n",
        f"  tool_progress_feedback_sec: {_format_yaml_scalar(tool_progress_val)}\n",
        f"  approval_timeout_sec: {_format_yaml_scalar(approval_timeout_val)}\n",
        f"  mock_mode: {_format_yaml_scalar(mock_mode)}\n",
        f"  agent_browser_enabled: {_format_yaml_scalar(agent_browser_enabled)}\n",
        "  voice_thread:\n",
        *vt_lines,
    ]
    return "".join(lines)


def migrate_legacy_config(config_path: Path) -> bool:
    """Migrate a legacy `codex:` section and `codex_realtime` pipeline mode to `opencode:` in-place.

    Returns True if any changes were written to `config_path`, False otherwise.
    """
    data = load_yaml_file(config_path)
    if not has_legacy_config(data):
        return False

    raw = config_path.read_text(encoding="utf-8")
    working = raw if raw.endswith("\n") else f"{raw}\n"

    legacy_section = data.get("codex")
    has_opencode = isinstance(data.get("opencode"), dict)
    if isinstance(legacy_section, dict):
        codex_pattern = re.compile(r"(?m)^codex:[ \t]*\n(?:(?:[ \t]+[^\n]*|#[^\n]*)\n|\n(?=[ \t]))*")
        replacement = "" if has_opencode else _render_migrated_opencode_block(legacy_section)
        working = codex_pattern.sub(replacement, working, count=1)

    working = working.replace("# local | codex_realtime", "# local | realtime")
    config_path.write_text(working, encoding="utf-8")

    scalar_updates: dict[tuple[str, ...], Any] = {}
    if _dig(data, "voice", "pipeline_mode") == "codex_realtime":
        scalar_updates[("voice", "pipeline_mode")] = "realtime"

    rt = _dig(data, "voice", "realtime")
    if isinstance(rt, dict):
        if "model" not in rt or not str(rt.get("model") or "").strip():
            scalar_updates[("voice", "realtime", "model")] = "qwen3.8-omni-flash-realtime"
        if "ws_url" not in rt:
            scalar_updates[("voice", "realtime", "ws_url")] = ""
        if str(rt.get("turn_detection") or "").strip() not in {"semantic_vad", "server_vad"}:
            scalar_updates[("voice", "realtime", "turn_detection")] = "semantic_vad"
        if str(rt.get("voice") or "").strip() in {"", "marin"}:
            scalar_updates[("voice", "realtime", "voice")] = "Tina"

    if scalar_updates:
        update_yaml_scalars(config_path, scalar_updates)

    return True


def sync_compose_env_file(config_path: Path, output_path: Path, allow_example: bool = False) -> Path:
    selected = config_path
    if not selected.is_file():
        example = REPO_ROOT / "engram.example.yaml"
        if allow_example and example.is_file():
            selected = example
        else:
            raise FileNotFoundError(
                f"{config_path} not found. Run `./engram setup` first or copy engram.example.yaml."
            )

    data = load_yaml_file(selected)
    try:
        rel = selected.resolve().relative_to(REPO_ROOT.resolve())
        config_ref = f"./{rel.as_posix()}"
    except ValueError:
        config_ref = str(selected.resolve())

    env_map = extract_compose_env(data, config_ref)
    lines = [
        "# Auto-generated from engram.yaml by `./engram` (non-secret Docker host bindings only).",
    ]
    for key in sorted(env_map):
        lines.append(f"{key}={env_map[key]}")
    output_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return output_path


def _is_container_default_path(value: Any, prefixes: tuple[str, ...]) -> bool:
    if not isinstance(value, str):
        return True
    trimmed = value.strip()
    if not trimmed:
        return True
    return any(trimmed == p or trimmed.startswith(p + "/") for p in prefixes)


def build_host_core_env(
    config_path: Path,
    yaml_data: dict[str, Any],
    dep: DeploymentConfig,
    host: HostInfo | None = None,
) -> dict[str, str]:
    """Build environment variables for running `engram-core` natively on the host."""
    if host is None:
        host = HostInfo.detect()
    is_linux = host.os_name == "linux"
    env = os.environ.copy()
    data_dir = dep.resolved_data_dir()
    state_dir = data_dir / "data"
    models_dir = data_dir / "models"
    vault_dir = data_dir / "vault"
    workspace_dir = data_dir / "workspace"
    media_cache_dir = state_dir / "media_cache"
    music_knowledge_dir = state_dir / "music_knowledge_cache"
    opencode_home = data_dir / "opencode"

    for p in (
        data_dir,
        state_dir,
        models_dir / "hf",
        models_dir / "xdg",
        vault_dir,
        workspace_dir,
        media_cache_dir,
        music_knowledge_dir,
        opencode_home,
    ):
        p.mkdir(parents=True, exist_ok=True)

    # Prepend compiled Rust binaries & ~/.local/bin so OpenCode MCP servers resolve cleanly
    extra_bins = [
        str(REPO_ROOT / "target" / "release"),
        str(Path.home() / ".local" / "bin"),
    ]
    current_path = env.get("PATH", "")
    env["PATH"] = os.pathsep.join(extra_bins + ([current_path] if current_path else []))

    env["ENGRAM_CONFIG"] = str(config_path.resolve())
    env["ENGRAM_LINUX_HOST_NET"] = "1"

    tts_port = int(_dig(yaml_data, "server", "tts", "public_port", default=18095))
    web_port = int(_dig(yaml_data, "server", "web", "public_port", default=18099))
    web_bind = str(_dig(yaml_data, "server", "web", "bind_host", default="0.0.0.0"))
    ma_port = int(_dig(yaml_data, "media", "music_assistant", "host_port", default=8096))
    browser_port = int(_dig(yaml_data, "media", "browser_bridge", "host_port", default=18098))
    bark_port = int(_dig(yaml_data, "notifications", "bark", "host_port", default=8085))

    # Topology defaults (used only when the corresponding URL in engram.yaml is empty)
    env.setdefault("ENGRAM_DEFAULT_ENGRAM_ADMIN_HOST", web_bind)
    env.setdefault("ENGRAM_DEFAULT_ENGRAM_PUBLIC_PORT", str(tts_port))
    env.setdefault("ENGRAM_DEFAULT_ENGRAM_ADMIN_PUBLIC_PORT", str(web_port))
    env.setdefault("ENGRAM_DEFAULT_ML_WORKER_URL", "http://127.0.0.1:8093")
    env.setdefault("ENGRAM_DEFAULT_QDRANT_URL", "http://127.0.0.1:6333")
    # Linux hybrid runs music-assistant with network_mode: host (native port 8095);
    # macOS hybrid keeps bridge mode on configured host_port (default 8096).
    if is_linux:
        ma_url = "http://127.0.0.1:8095"
        stream_url = f"http://127.0.0.1:{browser_port}/stream.mp3"
        media_cache_url = f"http://127.0.0.1:{tts_port}"
    else:
        ma_url = f"http://127.0.0.1:{ma_port}"
        stream_url = (
            "http://browser-audio-bridge:8098/stream.mp3"
            if dep.effective_browser() == "docker"
            else f"http://host.docker.internal:{browser_port}/stream.mp3"
        )
        media_cache_url = f"http://host.docker.internal:{tts_port}"
    env.setdefault("ENGRAM_DEFAULT_MUSIC_ASSISTANT_URL", ma_url)
    env.setdefault("ENGRAM_DEFAULT_BROWSER_AUDIO_BRIDGE_URL", f"http://127.0.0.1:{browser_port}")
    if not env.get("ENGRAM_DEFAULT_BROWSER_AUDIO_STREAM_URL", "").strip():
        env["ENGRAM_DEFAULT_BROWSER_AUDIO_STREAM_URL"] = stream_url
    env.setdefault("ENGRAM_DEFAULT_BROWSER_CDP_ENDPOINT", "http://127.0.0.1:9222")
    env.setdefault("ENGRAM_DEFAULT_BARK_SERVER_URL", f"http://127.0.0.1:{bark_port}")
    env.setdefault("ENGRAM_DEFAULT_T3_BRIDGE_URL", "http://127.0.0.1:18100")
    env.setdefault("ENGRAM_DEFAULT_MEDIA_CACHE_BASE_URL", media_cache_url)
    env.setdefault("ENGRAM_CORE_INTERNAL_URL", f"http://127.0.0.1:{web_port}")

    # Remap container-only default paths (/var/lib/engram, /workspace) to writable host paths
    if _is_container_default_path(_dig(yaml_data, "opencode", "home"), ("/var/lib/engram",)):
        env["OPENCODE_HOME"] = str(opencode_home)
    if _is_container_default_path(_dig(yaml_data, "opencode", "workdir"), ("/workspace",)):
        env["OPENCODE_WORKDIR"] = str(workspace_dir)
    if _is_container_default_path(_dig(yaml_data, "voice", "models_dir"), ("/var/lib/engram",)):
        env["ENGRAM_MODELS_DIR"] = str(models_dir)
    if _is_container_default_path(_dig(yaml_data, "memory", "obsidian_vault_path"), ("/var/lib/engram",)):
        env["OBSIDIAN_VAULT_PATH"] = str(vault_dir)
    if _is_container_default_path(_dig(yaml_data, "media", "music_assistant", "auth_file"), ("/var/lib/engram",)):
        env["MUSIC_ASSISTANT_AUTH_FILE"] = str(state_dir / "ma_auth.json")
    if _is_container_default_path(_dig(yaml_data, "media", "cache", "dir"), ("/var/lib/engram",)):
        env["MEDIA_CACHE_DIR"] = str(media_cache_dir)
    if _is_container_default_path(_dig(yaml_data, "media", "discovery", "cache_dir"), ("/var/lib/engram",)):
        env["MUSIC_KNOWLEDGE_CACHE_DIR"] = str(music_knowledge_dir)

    skills_cfg = _dig(yaml_data, "opencode", "skills_host_dir", default="./data/skills")
    skills_path = Path(str(skills_cfg))
    if not skills_path.is_absolute():
        skills_path = (REPO_ROOT / skills_path).resolve()
    skills_path.mkdir(parents=True, exist_ok=True)
    env.setdefault("OPENCODE_SKILLS_HOST_DIR", str(skills_path))
    if _is_container_default_path(_dig(yaml_data, "opencode", "skills_dir"), ("/var/lib/engram",)):
        env.setdefault("OPENCODE_SKILLS_DIR", str(skills_path))
        env.setdefault("ENGRAM_SKILLS_DIR", str(skills_path))
    env.setdefault("HF_HOME", str(models_dir / "hf"))
    env.setdefault("XDG_CACHE_HOME", str(models_dir / "xdg"))
    env.setdefault("VOICE_SETTINGS_FILE", str(state_dir / "voice_settings.json"))
    env.setdefault("MEDIA_SETTINGS_FILE", str(state_dir / "media_settings.json"))
    env.setdefault("BROWSER_CAST_FILE", str(state_dir / "browser_cast.json"))
    env.setdefault("DIALOGUE_SETTINGS_FILE", str(state_dir / "dialogue_settings.json"))
    if not env.get("VOICE_THREAD_FILE", "").strip() and _is_container_default_path(
        _dig(yaml_data, "opencode", "voice_thread", "file"), ("/var/lib/engram",)
    ):
        env.setdefault("OPENCODE_VOICE_THREAD_FILE", str(state_dir / "voice_thread.json"))
    if not env.get("SEMANTIC_MEMORY_CACHE_FILE", "").strip() and _is_container_default_path(
        _dig(yaml_data, "memory", "semantic_cache_file"), ("/var/lib/engram",)
    ):
        env.setdefault("MEMORY_SEMANTIC_CACHE_FILE", str(state_dir / "semantic_memory_cache.json"))
    if not env.get("ENGRAM_DB_PATH", "").strip() and _is_container_default_path(
        _dig(yaml_data, "memory", "db_path"), ("/var/lib/engram",)
    ):
        env["ENGRAM_DB_PATH"] = str(state_dir / "engram.db")

    return env


def build_host_browser_env(
    config_path: Path,
    yaml_data: dict[str, Any],
    dep: DeploymentConfig,
) -> dict[str, str]:
    env = os.environ.copy()
    data_dir = dep.resolved_data_dir()
    profiles_dir = data_dir / "browser-profiles"
    runtime_dir = data_dir / "pulse-engram"
    profiles_dir.mkdir(parents=True, exist_ok=True)
    runtime_dir.mkdir(parents=True, exist_ok=True)

    browser_port = int(_dig(yaml_data, "media", "browser_bridge", "host_port", default=18098))

    env["ENGRAM_CONFIG"] = str(config_path.resolve())
    env["BRIDGE_HOST"] = "127.0.0.1"
    env["BRIDGE_PORT"] = str(browser_port)
    env["BROWSER_CDP_PORT"] = "9222"
    env["BROWSER_CDP_INTERNAL_PORT"] = "9223"
    env["BROWSER_PROFILES_DIR"] = str(profiles_dir)
    env["XDG_RUNTIME_DIR"] = str(runtime_dir)
    env["PULSE_SINK"] = "engram_browser"
    env["DISPLAY"] = ":99"
    # Force Chromium/Brave onto Xvfb X11 even when systemd --user runs inside a Wayland desktop session
    env.pop("WAYLAND_DISPLAY", None)
    env.pop("WAYLAND_SOCKET", None)
    env["XDG_SESSION_TYPE"] = "x11"
    env["OZONE_PLATFORM"] = "x11"

    venv_py = data_dir / "venvs" / "browser-bridge" / "bin" / "python"
    if venv_py.is_file():
        env["PYTHON_BIN"] = str(venv_py)

    return env


def build_host_ml_worker_env(
    config_path: Path,
    yaml_data: dict[str, Any],
    dep: DeploymentConfig,
) -> dict[str, str]:
    env = os.environ.copy()
    data_dir = dep.resolved_data_dir()
    models_dir = data_dir / "models"
    (models_dir / "hf").mkdir(parents=True, exist_ok=True)

    env["ENGRAM_CONFIG"] = str(config_path.resolve())
    env["ML_WORKER_HOST"] = "127.0.0.1"
    env["ML_WORKER_PORT"] = "8093"
    if _is_container_default_path(_dig(yaml_data, "voice", "models_dir"), ("/var/lib/engram",)):
        env["ENGRAM_MODELS_DIR"] = str(models_dir)
    env["HF_HOME"] = str(models_dir / "hf")
    return env


def build_host_t3_bridge_env(yaml_data: dict[str, Any]) -> dict[str, str]:
    env = os.environ.copy()
    token = str(_dig(yaml_data, "integrations", "t3", "bridge_token", default="") or "").strip()
    if token:
        env["T3_BRIDGE_TOKEN"] = token
    env.setdefault("T3_BRIDGE_HOST", "127.0.0.1")
    env.setdefault("T3_BRIDGE_PORT", "18100")
    return env


_MAC_RE = re.compile(r"\b([0-9a-fA-F]{1,2}(?::[0-9a-fA-F]{1,2}){5})\b")


def _normalize_mac(raw: str) -> str:
    parts = [p.zfill(2).upper() for p in raw.strip().split(":")]
    if len(parts) != 6:
        return ""
    mac = ":".join(parts)
    if mac in {"00:00:00:00:00:00", "FF:FF:FF:FF:FF:FF"}:
        return ""
    return mac


def detect_mac_for_host(host: str, port: int = 6053) -> str:
    """Resolve LAN host/IP to its MAC address via OS neighbor/ARP table (best-effort)."""
    cleaned = host.strip()
    if not cleaned or "x.x" in cleaned:
        return ""
    try:
        ip = socket.gethostbyname(cleaned)
    except OSError:
        return ""

    # Trigger a quick neighbor/ARP entry for the target IP
    try:
        with socket.create_connection((ip, port), timeout=0.6):
            pass
    except OSError:
        pass

    # 1. Linux /proc/net/arp (zero subprocesses)
    proc_arp = Path("/proc/net/arp")
    if proc_arp.is_file():
        try:
            for line in proc_arp.read_text(encoding="utf-8", errors="ignore").splitlines()[1:]:
                cols = line.split()
                if len(cols) >= 4 and cols[0] == ip:
                    mac = _normalize_mac(cols[3])
                    if mac:
                        return mac
        except OSError:
            pass

    # 2. `ip neigh show <ip>` (Linux) or `arp -n <ip>` (macOS/Linux)
    cmds: list[list[str]] = []
    if shutil.which("ip"):
        cmds.append(["ip", "neigh", "show", ip])
    if shutil.which("arp"):
        cmds.append(["arp", "-n", ip])

    for cmd in cmds:
        try:
            res = subprocess.run(cmd, capture_output=True, text=True, timeout=2.0, check=False)
            if res.returncode == 0 and res.stdout:
                m = _MAC_RE.search(res.stdout)
                if m:
                    mac = _normalize_mac(m.group(1))
                    if mac:
                        return mac
        except (OSError, subprocess.SubprocessError):
            continue
    return ""
