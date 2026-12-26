"""Main CLI entrypoint for ENGRAM (`./engram`)."""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any

from .config_store import (
    DeploymentConfig,
    HostInfo,
    REPO_ROOT,
    VALID_MODES,
    VALID_T3_MODES,
    VALID_TARGETS,
    build_host_browser_env,
    build_host_core_env,
    build_host_ml_worker_env,
    build_host_t3_bridge_env,
    detect_lan_ip,
    detect_mac_for_host,
    has_legacy_config,
    load_yaml_file,
    migrate_legacy_config,
    parse_deployment_config,
    sync_compose_env_file,
    update_yaml_scalars,
    upsert_deployment_section,
)
from .system import (
    BackgroundSetupTask,
    RUST_CORE_BINS,
    UBUNTU_BROWSER_APT_PKGS,
    UBUNTU_CORE_APT_PKGS,
    build_rust_binaries,
    build_web_ui,
    configure_ufw_lan_ports,
    docker_build,
    docker_compose_base,
    docker_container_status,
    docker_down,
    docker_pull,
    docker_up,
    ensure_browser_venv,
    ensure_ml_worker_venv,
    install_launchd_agents,
    install_systemd_units,
    install_ubuntu_apt_packages,
    lan_subnet_for_ip,
    log_file_path,
    probe_http,
    probe_tcp,
    read_running_pid,
    remove_launchd_agents,
    remove_systemd_units,
    run_cmd,
    start_background_host_service,
    stop_background_host_service,
    systemd_service_state,
    systemd_unit_dir,
    systemd_unit_name,
    systemd_user_available,
    ufw_is_enabled,
    which_any,
)
from .station import (
    DEFAULT_SSH_PORT,
    DEFAULT_SSH_USER,
    cmd_station_camilladsp,
    cmd_station_harden_ssh,
    cmd_station_rollback,
    cmd_station_setup,
    cmd_station_status,
)
from .toolchains import (
    ensure_host_toolchains,
    has_opencode_api_key,
    inspect_host_toolchains,
)

COMPOSE_ENV_FILE = REPO_ROOT / ".engram.compose.env"


def _resolve_config_path(raw: str | None) -> Path:
    if raw:
        p = Path(raw)
        return p if p.is_absolute() else (REPO_ROOT / p)
    return REPO_ROOT / "engram.yaml"


def _load_config_or_example(config_path: Path, allow_example: bool = False) -> tuple[dict[str, Any], DeploymentConfig]:
    if config_path.is_file():
        data = load_yaml_file(config_path)
    elif allow_example and (REPO_ROOT / "engram.example.yaml").is_file():
        data = load_yaml_file(REPO_ROOT / "engram.example.yaml")
    else:
        raise FileNotFoundError(
            f"Config file not found: {config_path}\nRun `./engram setup` to initialize engram.yaml."
        )
    return data, parse_deployment_config(data)


def _safe_input(prompt: str) -> str:
    while True:
        try:
            raw = input(prompt)
        except UnicodeDecodeError:
            print("  Input decoding error (invalid UTF-8). Please try again.")
            continue
        if "\ufffd" in raw:
            print("  Input contained invalid UTF-8 bytes. Please try again.")
            continue
        return raw


def _prompt_choice(title: str, options: list[tuple[str, str]], default: str) -> str:
    print(f"\n{title}")
    default_idx = 1
    for idx, (key, desc) in enumerate(options, start=1):
        marker = " (default)" if key == default else ""
        if key == default:
            default_idx = idx
        print(f"  [{idx}] {key:<10} — {desc}{marker}")
    while True:
        raw = _safe_input(f"Select [1-{len(options)}] (default {default_idx}): ").strip().lower()
        if not raw:
            return default
        if raw.isdigit():
            pos = int(raw)
            if 1 <= pos <= len(options):
                return options[pos - 1][0]
        for key, _ in options:
            if raw == key:
                return key
        print("Invalid choice, please try again.")


def _prompt_bool(question: str, default: bool) -> bool:
    hint = "Y/n" if default else "y/N"
    while True:
        raw = _safe_input(f"{question} [{hint}]: ").strip().lower()
        if not raw:
            return default
        if raw in {"y", "yes", "д", "да"}:
            return True
        if raw in {"n", "no", "н", "нет"}:
            return False
        print("Please answer y or n.")


def _print_topology(dep: DeploymentConfig, host: HostInfo) -> None:
    print("\n--- ENGRAM Deployment Topology ---")
    print(f"Host:            {host.os_name} ({host.arch}, docker/{host.docker_arch})")
    print(f"Mode:            {dep.mode}")
    print(f"Host services:   {', '.join(dep.host_services()) or '(none)'}")
    print(f"Docker services: {', '.join(dep.docker_services()) or '(none)'}")
    print(f"Autostart:       {'enabled' if dep.autostart else 'disabled'}")
    print(f"Host data dir:   {dep.resolved_data_dir()}")
    print("----------------------------------")


def _find_rust_binary(name: str) -> Path | None:
    candidates = [
        REPO_ROOT / "target" / "release" / name,
        Path.home() / ".local" / "bin" / name,
    ]
    for c in candidates:
        if c.is_file() and os.access(c, os.X_OK):
            return c
    found = shutil.which(name)
    return Path(found) if found else None


def _build_required_host_components(dep: DeploymentConfig, host: HostInfo, install_apt: bool) -> None:
    host_svcs = dep.host_services()
    if not host_svcs:
        return

    if install_apt and host.is_ubuntu_debian:
        apt_pkgs: list[str] = []
        if "core" in host_svcs or "t3-bridge" in host_svcs:
            apt_pkgs.extend(UBUNTU_CORE_APT_PKGS)
        if "browser" in host_svcs:
            apt_pkgs.extend(UBUNTU_BROWSER_APT_PKGS)
        if apt_pkgs:
            install_ubuntu_apt_packages(apt_pkgs)

    rust_bins: list[str] = []
    if "core" in host_svcs:
        build_web_ui()
        rust_bins.extend(RUST_CORE_BINS)
    if "t3-bridge" in host_svcs:
        rust_bins.append("engram-t3-bridge")
    if rust_bins:
        build_rust_binaries(rust_bins)

    if "browser" in host_svcs:
        ensure_browser_venv(dep)
    if "ml-worker" in host_svcs:
        ensure_ml_worker_venv(dep)


def _dig_yaml(data: dict[str, Any], *keys: str, default: Any = "") -> Any:
    cur: Any = data
    for key in keys:
        if not isinstance(cur, dict) or key not in cur:
            return default
        cur = cur[key]
    return default if cur is None else cur


def _prompt_field(
    label: str,
    description: str,
    example: str,
    default: Any,
    *,
    kind: str = "str",
    choices: tuple[str, ...] | None = None,
    allow_clear: bool = False,
    secret: bool = False,
) -> Any:
    print(f"\n• {label}")
    print(f"  {description}")
    if example:
        print(f"  Example: {example}")
    if choices:
        print(f"  Options: {' | '.join(choices)}")
    clear_hint = ", '-' to clear" if allow_clear else ""
    if secret:
        default_display = "(configured)" if str(default) else "(empty)"
    else:
        default_display = str(default) if str(default) != "" else "(empty)"

    while True:
        raw = _safe_input(f"  Value [{default_display}{clear_hint}]: ").strip()
        if not raw:
            return default
        if allow_clear and raw == "-":
            return ""
        if kind == "int":
            try:
                val = int(raw)
                if 1 <= val <= 65535:
                    return val
            except ValueError:
                pass
            print("  Please enter a valid port number (1-65535).")
            continue
        if choices and raw not in choices:
            print(f"  Please choose one of: {', '.join(choices)}")
            continue
        return raw


def _run_yaml_config_wizard(config_path: Path) -> None:
    """Interactive wizard that populates essential settings in engram.yaml with explanations & examples."""
    if migrate_legacy_config(config_path):
        print(f"\nMigrated legacy configuration to `opencode:` in {config_path}.")
    data = load_yaml_file(config_path)
    detected_ip = detect_lan_ip()

    cur_station_ip = str(_dig_yaml(data, "station", "ip", default=""))
    if "x.x" in cur_station_ip:
        cur_station_ip = ""
    cur_station_mac = str(_dig_yaml(data, "station", "mac", default=""))
    if cur_station_mac.upper() == "AA:BB:CC:DD:EE:FF":
        cur_station_mac = ""
    cur_room_corr_url = str(_dig_yaml(data, "station", "room_correction", "url", default="") or "").strip()
    cur_esphome_port = int(_dig_yaml(data, "station", "esphome_port", default=6053) or 6053)
    cur_noise_psk = str(_dig_yaml(data, "station", "noise_psk", default=""))

    cur_announce_host = str(_dig_yaml(data, "server", "announce", "public_host", default=""))
    if not cur_announce_host or "x.x" in cur_announce_host:
        cur_announce_host = detected_ip
    cur_tts_port = int(_dig_yaml(data, "server", "tts", "public_port", default=18095) or 18095)
    cur_web_port = int(_dig_yaml(data, "server", "web", "public_port", default=18099) or 18099)
    cur_admin_token = str(_dig_yaml(data, "server", "web", "admin_token", default=""))

    raw_pipeline_mode = str(_dig_yaml(data, "voice", "pipeline_mode", default="realtime") or "realtime")
    cur_pipeline_mode = raw_pipeline_mode if raw_pipeline_mode in {"realtime", "local"} else "realtime"
    cur_rt_model = str(
        _dig_yaml(data, "voice", "realtime", "model", default="qwen3.8-omni-flash-realtime")
        or "qwen3.8-omni-flash-realtime"
    )
    cur_rt_ws_url = str(_dig_yaml(data, "voice", "realtime", "ws_url", default="") or "")
    cur_rt_voice = str(_dig_yaml(data, "voice", "realtime", "voice", default="Tina") or "Tina")
    raw_rt_turn_detection = str(
        _dig_yaml(data, "voice", "realtime", "turn_detection", default="semantic_vad") or "semantic_vad"
    )
    cur_rt_turn_detection = (
        raw_rt_turn_detection if raw_rt_turn_detection in {"semantic_vad", "server_vad"} else "semantic_vad"
    )

    cur_api_key = str(_dig_yaml(data, "opencode", "api_key", default="") or "")
    cur_region = str(_dig_yaml(data, "opencode", "region", default="ap-southeast-1") or "ap-southeast-1")
    cur_workspace_id = str(_dig_yaml(data, "opencode", "workspace_id", default="") or "")
    cur_base_url = str(_dig_yaml(data, "opencode", "base_url", default="") or "")
    cur_working_model = str(
        _dig_yaml(data, "opencode", "working_model", default="qwen3.8-omni-flash") or "qwen3.8-omni-flash"
    )
    cur_front_model = str(_dig_yaml(data, "opencode", "front_model", default="") or "")
    raw_front_effort = str(_dig_yaml(data, "opencode", "front_effort", default="none") or "none").strip().lower()
    cur_front_effort = raw_front_effort if raw_front_effort in {"none", "low", "medium", "high"} else "none"
    cur_brain_model = str(_dig_yaml(data, "opencode", "brain_model", default="") or "")
    raw_background_effort = str(_dig_yaml(data, "opencode", "background_effort", default="low") or "low").strip().lower()
    cur_background_effort = raw_background_effort if raw_background_effort in {"none", "low", "medium", "high"} else "low"
    raw_brain_effort = str(
        _dig_yaml(data, "opencode", "brain_effort", default=cur_background_effort) or cur_background_effort
    ).strip().lower()
    cur_brain_effort = raw_brain_effort if raw_brain_effort in {"none", "low", "medium", "high"} else cur_background_effort
    raw_interactive_effort = str(_dig_yaml(data, "opencode", "interactive_effort", default="low") or "low").strip().lower()
    cur_interactive_effort = raw_interactive_effort if raw_interactive_effort in {"none", "low", "medium", "high"} else "low"
    cur_tool_choice = str(_dig_yaml(data, "opencode", "tool_choice", default="auto") or "auto")
    raw_permission_mode = str(_dig_yaml(data, "opencode", "permission_mode", default="allow") or "allow")
    cur_permission_mode = raw_permission_mode if raw_permission_mode in {"allow", "ask", "read-only"} else "allow"

    cur_player_name = str(_dig_yaml(data, "media", "music_assistant", "player_name", default="Яндекс Станция 2") or "Яндекс Станция 2")
    cur_playback_mode = str(_dig_yaml(data, "media", "playback_mode", default="link") or "link")
    cur_bark_key = str(_dig_yaml(data, "notifications", "bark", "device_key", default=""))

    print("\n============================================================")
    print("Core engram.yaml configuration")
    print("Press Enter to keep the default value shown in brackets.")
    print("============================================================")

    station_ip = _prompt_field(
        "Station 2 LAN IP or local hostname (station.ip)",
        "LAN IP address or local hostname of Station 2 running Pulsar.",
        "192.168.1.42 or station2.lan",
        cur_station_ip,
    )
    esphome_port = _prompt_field(
        "ESPHome Native API port (station.esphome_port)",
        "Port used to connect to Pulsar on Station 2.",
        "6053",
        cur_esphome_port,
        kind="int",
    )
    detected_mac = detect_mac_for_host(station_ip, esphome_port) if station_ip else ""
    if detected_mac:
        station_mac = detected_mac
        print(f"\n• Station 2 MAC address (station.mac): auto-detected {station_mac}")
    else:
        station_mac = cur_station_mac
    noise_psk = _prompt_field(
        "Noise PSK encryption key (station.noise_psk, optional)",
        "Base64 key if Noise encryption is enabled in Pulsar; leave empty for plaintext in LAN.",
        "leave empty for plaintext in LAN",
        cur_noise_psk,
        allow_clear=True,
    )

    announce_host = _prompt_field(
        "Server LAN IP or local hostname (server.announce.public_host)",
        "IP address or local hostname of this ENGRAM host reachable from Station 2 for TTS WAV playback.",
        f"{detected_ip or '192.168.1.10'} or engram.lan",
        cur_announce_host,
    )
    tts_port = _prompt_field(
        "Public LAN TTS port (server.tts.public_port)",
        "HTTP port serving TTS audio to Station 2 on the local network.",
        "18095",
        cur_tts_port,
        kind="int",
    )
    web_port = _prompt_field(
        "Web UI & API port (server.web.public_port)",
        "Unified port for the ENGRAM Web UI, API, and Bark reverse proxy.",
        "18099 (or 80 for access without a port)",
        cur_web_port,
        kind="int",
    )
    admin_token = _prompt_field(
        "Admin Bearer token (server.web.admin_token, optional)",
        "Protects mutating /api/* routes; can be left empty on a trusted home LAN.",
        "random string or empty",
        cur_admin_token,
        allow_clear=True,
    )

    pipeline_mode = _prompt_field(
        "Voice pipeline mode (voice.pipeline_mode)",
        "realtime — live Qwen3.8-Omni WebSocket speech-to-speech + OpenCode agent; local — local STT/TTS via ml-worker.",
        "realtime",
        cur_pipeline_mode,
        choices=("realtime", "local"),
    )
    rt_model = cur_rt_model
    rt_ws_url = cur_rt_ws_url
    rt_voice = cur_rt_voice
    rt_turn_detection = cur_rt_turn_detection
    if pipeline_mode == "realtime":
        rt_model = _prompt_field(
            "Realtime voice model (voice.realtime.model)",
            "Qwen3.8-Omni Realtime model used for speech-to-speech voice sessions.",
            "qwen3.8-omni-flash-realtime",
            cur_rt_model,
        )
        rt_ws_url = _prompt_field(
            "Realtime WebSocket URL override (voice.realtime.ws_url, optional)",
            "Optional custom WebSocket URL; leave empty to derive automatically from opencode.workspace_id + opencode.region (workspace_id is required unless ws_url is set).",
            "leave empty to derive from workspace_id + region",
            cur_rt_ws_url,
            allow_clear=True,
        )
        rt_voice = _prompt_field(
            "Realtime voice name (voice.realtime.voice)",
            "Voice persona used by Qwen3.8-Omni Realtime.",
            "Tina",
            cur_rt_voice,
        )
        rt_turn_detection = _prompt_field(
            "Realtime turn detection (voice.realtime.turn_detection)",
            "Turn-taking detector used on the realtime audio stream.",
            "semantic_vad",
            cur_rt_turn_detection,
            choices=("semantic_vad", "server_vad"),
        )

    api_key = _prompt_field(
        "OpenCode / Qwen provider API key (opencode.api_key)",
        "Alibaba Cloud Model Studio / DashScope API key (or leave empty to pass OPENCODE_PROVIDER_API_KEY via env).",
        "sk-... or leave empty to supply via env",
        cur_api_key,
        allow_clear=True,
        secret=True,
    )
    region = _prompt_field(
        "Qwen / Model Studio region (opencode.region)",
        "Alibaba Cloud Model Studio region for HTTP and Realtime endpoints.",
        "ap-southeast-1 (International/Singapore), cn-beijing (China), us-east-1 (US)",
        cur_region,
    )
    workspace_id = _prompt_field(
        "Alibaba Cloud workspace ID (opencode.workspace_id)",
        "Model Studio workspace ID — required to auto-derive default base_url and voice.realtime.ws_url from opencode.region (leave empty only if setting explicit URLs).",
        "Model Studio workspace ID (or empty if using explicit URLs)",
        cur_workspace_id,
        allow_clear=True,
    )
    base_url = _prompt_field(
        "Custom provider base URL (opencode.base_url, optional)",
        "Optional OpenAI-compatible endpoint override; leave empty to derive automatically from opencode.workspace_id + opencode.region (workspace_id is required unless base_url is set).",
        "leave empty to derive from workspace_id + region",
        cur_base_url,
        allow_clear=True,
    )
    working_model = _prompt_field(
        "OpenCode working model (opencode.working_model)",
        "Default model fallback used for voice front, brain worker, and memory consolidation.",
        "qwen3.8-omni-flash",
        cur_working_model,
    )
    front_model = _prompt_field(
        "Voice front model override (opencode.front_model, optional)",
        "Optional fast conversational front model; leave empty to use opencode.working_model.",
        "leave empty to use working_model",
        cur_front_model,
        allow_clear=True,
    )
    front_effort = _prompt_field(
        "Voice front reasoning effort (opencode.front_effort)",
        "Reasoning effort for the fast conversational voice front (none disables thinking for low latency).",
        "none",
        cur_front_effort,
        choices=("none", "low", "medium", "high"),
    )
    brain_model = _prompt_field(
        "Brain worker model override (opencode.brain_model, optional)",
        "Optional stronger model for autonomous OpenCode worker tasks; leave empty to use opencode.working_model.",
        "leave empty to use working_model",
        cur_brain_model,
        allow_clear=True,
    )
    brain_effort = _prompt_field(
        "Brain worker reasoning effort (opencode.brain_effort)",
        "Reasoning effort level for autonomous background brain worker tasks.",
        "low",
        cur_brain_effort,
        choices=("none", "low", "medium", "high"),
    )
    tool_choice = _prompt_field(
        "Tool choice mode (opencode.tool_choice)",
        "Controls how the model selects MCP and built-in tools.",
        "auto",
        cur_tool_choice,
        choices=("auto", "required", "none"),
    )
    permission_mode = _prompt_field(
        "OpenCode permission mode (opencode.permission_mode)",
        "WARNING: allow executes agent tools/commands without prompting. Set to ask or read-only to restrict.",
        "allow (or ask / read-only)",
        cur_permission_mode,
        choices=("allow", "ask", "read-only"),
    )

    player_name = _prompt_field(
        "Music Assistant player name (media.music_assistant.player_name)",
        "Name of the Station 2 player as shown in Music Assistant.",
        "Яндекс Станция 2",
        cur_player_name,
    )
    playback_mode = _prompt_field(
        "Music playback mode (media.playback_mode)",
        "link — via Music Assistant / direct links; browser — via browser-audio-bridge.",
        "link",
        cur_playback_mode,
        choices=("link", "browser"),
    )
    bark_key = _prompt_field(
        "iOS Bark device key (notifications.bark.device_key, optional)",
        "Device key from the Bark iOS app for phone push notifications.",
        "copy from Bark app or leave empty",
        cur_bark_key,
        allow_clear=True,
    )

    room_corr_url = cur_room_corr_url
    if not room_corr_url and station_ip and probe_tcp(station_ip, 1235, timeout=0.6):
        room_corr_url = f"http://{station_ip}:1235"
        print(f"• Station 2 room-calibrator (station.room_correction.url): auto-detected {room_corr_url}")

    updates: dict[tuple[str, ...], Any] = {
        ("station", "ip"): station_ip or "192.168.x.x",
        ("station", "esphome_port"): esphome_port,
        ("station", "mac"): station_mac or "AA:BB:CC:DD:EE:FF",
        ("station", "noise_psk"): noise_psk,
        ("station", "room_correction", "url"): room_corr_url,
        ("server", "announce", "public_host"): announce_host or "192.168.x.x",
        ("server", "announce", "public_port"): tts_port,
        ("server", "tts", "public_port"): tts_port,
        ("server", "web", "public_port"): web_port,
        ("server", "web", "admin_token"): admin_token,
        ("voice", "pipeline_mode"): pipeline_mode,
        ("voice", "realtime", "model"): rt_model,
        ("voice", "realtime", "ws_url"): rt_ws_url,
        ("voice", "realtime", "voice"): rt_voice,
        ("voice", "realtime", "turn_detection"): rt_turn_detection,
        ("opencode", "api_key"): api_key,
        ("opencode", "region"): region,
        ("opencode", "workspace_id"): workspace_id,
        ("opencode", "base_url"): base_url,
        ("opencode", "working_model"): working_model,
        ("opencode", "front_model"): front_model,
        ("opencode", "front_effort"): front_effort,
        ("opencode", "brain_model"): brain_model,
        ("opencode", "brain_effort"): brain_effort,
        ("opencode", "interactive_effort"): cur_interactive_effort,
        ("opencode", "background_effort"): brain_effort,
        ("opencode", "tool_choice"): tool_choice,
        ("opencode", "permission_mode"): permission_mode,
        ("media", "music_assistant", "player_name"): player_name,
        ("media", "playback_mode"): playback_mode,
        ("notifications", "bark", "device_key"): bark_key,
    }
    update_yaml_scalars(config_path, updates)
    print(f"\n✓ Settings saved to {config_path}")


def _build_background_setup_steps(
    dep: DeploymentConfig,
    host: HostInfo,
) -> list[tuple[str, Any]]:
    steps: list[tuple[str, Any]] = []
    if dep.docker_services() and shutil.which("docker"):
        steps.append(
            (
                f"Pulling Docker images ({', '.join(dep.docker_services())})",
                lambda log_fp: docker_pull(dep, host, COMPOSE_ENV_FILE, log_fp=log_fp),
            )
        )
    host_svcs = dep.host_services()
    if "core" in host_svcs:
        steps.append(("Building Web UI (web/dist)", lambda log_fp: build_web_ui(log_fp=log_fp)))
    rust_bins: list[str] = []
    if "core" in host_svcs:
        rust_bins.extend(RUST_CORE_BINS)
    if "t3-bridge" in host_svcs:
        rust_bins.append("engram-t3-bridge")
    if rust_bins:
        steps.append(
            (
                f"Building Rust binaries ({', '.join(rust_bins)})",
                lambda log_fp, bins=rust_bins: build_rust_binaries(bins, log_fp=log_fp),
            )
        )
    if "browser" in host_svcs:
        steps.append(
            (
                "Setting up Python venv for browser-audio-bridge",
                lambda log_fp: ensure_browser_venv(dep, log_fp=log_fp),
            )
        )
    if "ml-worker" in host_svcs:
        steps.append(
            (
                "Setting up Python venv for ml-worker",
                lambda log_fp: ensure_ml_worker_venv(dep, log_fp=log_fp),
            )
        )
    return steps


def _offer_ufw_lan_ports(config_path: Path, host: HostInfo) -> None:
    if host.os_name != "linux" or not ufw_is_enabled():
        return
    data = load_yaml_file(config_path)
    tts_port = int(_dig_yaml(data, "server", "tts", "public_port", default=18095) or 18095)
    web_port = int(_dig_yaml(data, "server", "web", "public_port", default=18099) or 18099)
    # Linux runs music-assistant with network_mode: host (native port 8095).
    ma_port = 8095
    subnet = lan_subnet_for_ip(detect_lan_ip())
    ports = [
        (tts_port, "ENGRAM LAN TTS"),
        (web_port, "ENGRAM Web UI"),
        (ma_port, "ENGRAM Music Assistant"),
    ]
    ports_desc = ", ".join(f"{p}/tcp" for p, _ in ports)
    if _prompt_bool(
        f"UFW firewall is active. Open configured ENGRAM ports ({ports_desc}) for LAN ({subnet})?",
        default=True,
    ):
        configure_ufw_lan_ports(ports, subnet)


def cmd_configure(args: argparse.Namespace) -> int:
    host = HostInfo.detect()
    config_path = _resolve_config_path(args.config)
    if not config_path.is_file():
        example = REPO_ROOT / "engram.example.yaml"
        shutil.copyfile(example, config_path)
        print(f"Created {config_path} from {example.name}.")
    _run_yaml_config_wizard(config_path)
    sync_compose_env_file(config_path, COMPOSE_ENV_FILE)
    _offer_ufw_lan_ports(config_path, host)
    core_bin = _find_rust_binary("engram-core")
    if core_bin:
        res = subprocess.run([str(core_bin), "--check-config", str(config_path)], check=False)
        if res.returncode != 0:
            return res.returncode
    return 0


def cmd_setup(args: argparse.Namespace) -> int:
    host = HostInfo.detect()
    config_path = _resolve_config_path(args.config)

    if not config_path.is_file():
        example = REPO_ROOT / "engram.example.yaml"
        shutil.copyfile(example, config_path)
        print(f"Created {config_path} from {example.name}.")

    data = load_yaml_file(config_path)
    current = parse_deployment_config(data)

    if args.non_interactive:
        mode = args.mode or current.mode
        core = "docker" if mode == "docker" else (args.core or current.core)
        browser = "docker" if mode == "docker" else (args.browser or current.browser)
        ml_worker = "docker" if mode == "docker" else (args.ml_worker or current.ml_worker)
        t3_bridge = args.t3_bridge or current.t3_bridge
        autostart = current.autostart if args.autostart is None else args.autostart
        data_dir = args.data_dir if args.data_dir is not None else current.data_dir
        dep = DeploymentConfig(
            mode=mode,
            core=core,
            browser=browser,
            ml_worker=ml_worker,
            t3_bridge=t3_bridge,
            autostart=autostart,
            data_dir=data_dir,
            browser_gpu=current.browser_gpu,
        )
    else:
        print(f"ENGRAM Interactive Setup ({host.os_name}/{host.arch})")
        mode = _prompt_choice(
            "Choose deployment mode:",
            [
                ("hybrid", "Host-first: engram-core (web/API/MCP) + local OpenCode on host; infra in Docker"),
                ("docker", "Full Docker stack (engram-core + OpenCode inside Docker + optional t3-bridge on host)"),
            ],
            default=current.mode,
        )
        if mode == "hybrid":
            core = "host"
            browser = _prompt_choice(
                "Where should browser-audio-bridge (Chromium + Xvfb + PulseAudio) run?",
                [
                    ("host", "Locally on host (no Docker browser container)"),
                    ("docker", "Inside Docker container (isolated Xvfb/PulseAudio)"),
                ],
                default=current.browser if current.browser in VALID_TARGETS else "host",
            )
            ml_worker = _prompt_choice(
                "Where should ml-worker (Python local VAD/STT/TTS) run?",
                [
                    ("docker", "Inside Docker container (recommended: keeps PyTorch/ONNX isolated)"),
                    ("host", "Locally on host inside a Python virtualenv"),
                ],
                default=current.ml_worker if current.ml_worker in VALID_TARGETS else "docker",
            )
            t3_bridge = "auto"
        else:
            core = "docker"
            browser = "docker"
            ml_worker = "docker"
            t3_bridge = _prompt_choice(
                "Enable engram-t3-bridge on host (lets Docker OpenCode call local `t3` CLI)?",
                [
                    ("auto", "Auto-enable in Docker mode"),
                    ("disabled", "Disable t3-bridge"),
                ],
                default="auto" if current.t3_bridge != "disabled" else "disabled",
            )

        autostart_label = "systemd --user" if host.os_name == "linux" else "launchd"
        autostart = _prompt_bool(
            f"Enable automatic start after reboot ({autostart_label})?",
            default=current.autostart,
        )
        dep = DeploymentConfig(
            mode=mode,
            core=core,
            browser=browser,
            ml_worker=ml_worker,
            t3_bridge=t3_bridge,
            autostart=autostart,
            data_dir=current.data_dir,
            browser_gpu=current.browser_gpu,
        )

    upsert_deployment_section(config_path, dep)
    sync_compose_env_file(config_path, COMPOSE_ENV_FILE)
    _print_topology(dep, host)
    print(f"Saved deployment configuration to {config_path}")

    if dep.mode == "hybrid" and dep.host_services():
        ensure_host_toolchains(
            dep,
            host,
            prompt_bool=_prompt_bool,
            prompt_choice=_prompt_choice,
            non_interactive=args.non_interactive,
            yaml_data=data,
        )

    bg_task: BackgroundSetupTask | None = None
    if not args.skip_build:
        if args.non_interactive:
            _build_required_host_components(dep, host, install_apt=False)
        else:
            do_build = _prompt_bool(
                "Pull Docker images and build host components in the background while configuring engram.yaml?",
                default=True,
            )
            if do_build:
                if host.is_ubuntu_debian and dep.host_services():
                    if _prompt_bool(
                        "Install Ubuntu/Debian system packages via apt-get before building (may prompt for sudo)?",
                        default=False,
                    ):
                        apt_pkgs: list[str] = []
                        if "core" in dep.host_services() or "t3-bridge" in dep.host_services():
                            apt_pkgs.extend(UBUNTU_CORE_APT_PKGS)
                        if "browser" in dep.host_services():
                            apt_pkgs.extend(UBUNTU_BROWSER_APT_PKGS)
                        install_ubuntu_apt_packages(apt_pkgs)

                steps = _build_background_setup_steps(dep, host)
                if steps:
                    build_log = dep.resolved_data_dir() / "logs" / "setup-build.log"
                    bg_task = BackgroundSetupTask(build_log, steps)
                    bg_task.start()
                    print(f"\nBackground download and build started ({len(steps)} steps, log: {build_log}).")
                    print("While everything downloads and builds, let's configure engram.yaml!")

    if not args.non_interactive and not args.skip_configure:
        if _prompt_bool("Configure core engram.yaml settings now (Station IP, ports, OpenCode/Qwen)?", default=True):
            _run_yaml_config_wizard(config_path)
            sync_compose_env_file(config_path, COMPOSE_ENV_FILE)
            _offer_ufw_lan_ports(config_path, host)

    if bg_task is not None:
        bg_task.wait_with_progress()

    if dep.autostart:
        if host.os_name == "linux":
            units = install_systemd_units(dep, config_path)
            print(f"[autostart] Installed systemd user units: {', '.join(units)}")
        elif host.os_name == "darwin":
            plists = install_launchd_agents(dep, config_path)
            print(f"[autostart] Installed launchd agents: {', '.join(p.name for p in plists)}")
    else:
        if host.os_name == "linux":
            remove_systemd_units()
        elif host.os_name == "darwin":
            remove_launchd_agents()

    if not args.non_interactive:
        if _prompt_bool("Install `~/.local/bin/engram` symlink to run `engram` from any directory?", default=True):
            _install_cli_symlink()

    core_bin = _find_rust_binary("engram-core")
    if core_bin:
        print("\nValidating engram.yaml with engram-core --check-config...")
        subprocess.run([str(core_bin), "--check-config", str(config_path)], check=False)

    print("\nSetup complete! Next steps:")
    print("  1. Prepare Station 2 (if not configured yet): `./engram station setup`")
    print("  2. Verify environment:                        `./engram doctor`")
    print("  3. Start ENGRAM:                              `./engram up`")
    return 0


def _install_cli_symlink() -> None:
    bin_dir = Path.home() / ".local" / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    target = bin_dir / "engram"
    source = REPO_ROOT / "engram"
    if target.is_symlink() or target.exists():
        target.unlink()
    target.symlink_to(source)
    print(f"[cli] Linked {target} -> {source}")


def cmd_install_cli(_args: argparse.Namespace) -> int:
    _install_cli_symlink()
    return 0


def cmd_build(args: argparse.Namespace) -> int:
    host = HostInfo.detect()
    config_path = _resolve_config_path(args.config)
    yaml_data, dep = _load_config_or_example(config_path, allow_example=True)
    if dep.mode == "hybrid" and dep.host_services():
        ensure_host_toolchains(
            dep,
            host,
            prompt_bool=_prompt_bool,
            prompt_choice=_prompt_choice,
            non_interactive=not sys.stdin.isatty(),
            yaml_data=yaml_data,
        )
    _build_required_host_components(dep, host, install_apt=args.install_apt)
    return 0


def cmd_docker_up(args: argparse.Namespace) -> int:
    host = HostInfo.detect()
    config_path = _resolve_config_path(args.config)
    _, dep = _load_config_or_example(config_path)
    sync_compose_env_file(config_path, COMPOSE_ENV_FILE)
    docker_up(dep, host, COMPOSE_ENV_FILE, build=args.build)
    return 0


def cmd_docker_down(args: argparse.Namespace) -> int:
    host = HostInfo.detect()
    config_path = _resolve_config_path(args.config)
    _, dep = _load_config_or_example(config_path, allow_example=True)
    sync_compose_env_file(config_path, COMPOSE_ENV_FILE, allow_example=True)
    docker_down(dep, host, COMPOSE_ENV_FILE)
    return 0


def cmd_up(args: argparse.Namespace) -> int:
    host = HostInfo.detect()
    config_path = _resolve_config_path(args.config)
    _, dep = _load_config_or_example(config_path)
    sync_compose_env_file(config_path, COMPOSE_ENV_FILE)
    _print_topology(dep, host)

    # 1. Start Docker services first so loopback infra is available
    docker_up(dep, host, COMPOSE_ENV_FILE, build=args.build)

    # 2. Start host services
    host_svcs = dep.host_services()
    if not host_svcs:
        return 0

    use_systemd = (
        host.os_name == "linux"
        and dep.autostart
        and systemd_user_available()
        and all((systemd_unit_dir() / systemd_unit_name(s)).is_file() for s in host_svcs)
    )
    if use_systemd:
        for svc in host_svcs:
            unit = systemd_unit_name(svc)
            print(f"[systemd] Starting {unit}...")
            run_cmd(["systemctl", "--user", "restart", unit], check=True)
    else:
        for svc in host_svcs:
            start_background_host_service(dep, svc, config_path)
    return 0


def cmd_down(args: argparse.Namespace) -> int:
    host = HostInfo.detect()
    config_path = _resolve_config_path(args.config)
    _, dep = _load_config_or_example(config_path, allow_example=True)
    sync_compose_env_file(config_path, COMPOSE_ENV_FILE, allow_example=True)

    for svc in reversed(("ml-worker", "browser", "t3-bridge", "core")):
        if host.os_name == "linux" and systemd_user_available():
            unit = systemd_unit_name(svc)
            if (systemd_unit_dir() / unit).is_file():
                subprocess.run(["systemctl", "--user", "stop", unit], capture_output=True, check=False)
        stop_background_host_service(dep, svc)

    docker_down(dep, host, COMPOSE_ENV_FILE)
    return 0


def cmd_restart(args: argparse.Namespace) -> int:
    cmd_down(args)
    return cmd_up(args)


_SEMVER_TAG_RE = re.compile(r"^v?(\d+)\.(\d+)\.(\d+)(?:-(.+))?$")


def parse_semver_tag(tag: str) -> tuple[int, int, int, str] | None:
    """Parse a release tag like `v0.2.1` or `0.2.1-rc1` into (major, minor, patch, prerelease)."""
    m = _SEMVER_TAG_RE.match(tag.strip())
    if not m:
        return None
    return (int(m.group(1)), int(m.group(2)), int(m.group(3)), m.group(4) or "")


def select_latest_release_tag(tags: list[str]) -> str | None:
    """Return the highest stable semver tag (preferring non-prerelease tags)."""
    stable: list[tuple[tuple[int, int, int], str]] = []
    prerelease: list[tuple[tuple[int, int, int, str], str]] = []
    for raw in tags:
        tag = raw.strip()
        parsed = parse_semver_tag(tag)
        if not parsed:
            continue
        major, minor, patch, pre = parsed
        if not pre:
            stable.append(((major, minor, patch), tag))
        else:
            prerelease.append(((major, minor, patch, pre), tag))
    if stable:
        stable.sort(key=lambda item: item[0])
        return stable[-1][1]
    if prerelease:
        prerelease.sort(key=lambda item: item[0])
        return prerelease[-1][1]
    return None


def resolve_requested_tag(requested: str, tags: list[str]) -> str | None:
    """Match a user-supplied release version (`0.2.0` or `v0.2.0`) against available git tags."""
    cleaned = requested.strip()
    if not cleaned:
        return None
    tag_set = {t.strip() for t in tags if t.strip()}
    if cleaned in tag_set:
        return cleaned
    if not cleaned.startswith("v") and f"v{cleaned}" in tag_set:
        return f"v{cleaned}"
    if cleaned.startswith("v") and cleaned[1:] in tag_set:
        return cleaned[1:]
    return None


def _git_output(git_args: list[str], *, cwd: Path = REPO_ROOT) -> tuple[int, str]:
    res = subprocess.run(
        ["git", *git_args],
        cwd=str(cwd),
        capture_output=True,
        text=True,
        check=False,
    )
    return res.returncode, res.stdout.strip()


def _git_head_sha(*, cwd: Path = REPO_ROOT) -> str | None:
    rc, out = _git_output(["rev-parse", "HEAD"], cwd=cwd)
    return out if rc == 0 and out else None


def _git_is_dirty(*, cwd: Path = REPO_ROOT) -> bool:
    rc, out = _git_output(["status", "--porcelain"], cwd=cwd)
    return rc == 0 and bool(out)


def _git_default_branch(*, cwd: Path = REPO_ROOT) -> str:
    rc, ref = _git_output(["symbolic-ref", "--short", "refs/remotes/origin/HEAD"], cwd=cwd)
    if rc == 0 and ref:
        return ref.removeprefix("origin/")
    for candidate in ("main", "master"):
        rc_c, _ = _git_output(["show-ref", "--verify", "--quiet", f"refs/remotes/origin/{candidate}"], cwd=cwd)
        if rc_c == 0:
            return candidate
    return "main"


def _git_update_checkout(
    *,
    version: str | None = None,
    nightly: bool = False,
    cwd: Path = REPO_ROOT,
) -> tuple[int, str]:
    """Fetch origin and switch repo to latest release tag, specific release tag, or nightly branch.

    Returns (exit_code, human_label).
    """
    if _git_is_dirty(cwd=cwd):
        print(
            "ERROR: Working tree has uncommitted changes. Commit or stash them first, "
            "or re-run with `--no-pull`.",
            file=sys.stderr,
        )
        return 1, ""

    print("[update] Fetching tags and branches from origin...")
    res = run_cmd(["git", "fetch", "--tags", "--prune", "origin"], cwd=cwd, check=False)
    if res.returncode != 0:
        print("ERROR: `git fetch --tags --prune origin` failed.", file=sys.stderr)
        return res.returncode, ""

    if nightly:
        branch = _git_default_branch(cwd=cwd)
        remote_ref = f"origin/{branch}"
        print(f"[update] Switching to nightly ({remote_ref})...")
        rc_local, _ = _git_output(["show-ref", "--verify", "--quiet", f"refs/heads/{branch}"], cwd=cwd)
        if rc_local == 0:
            res = run_cmd(["git", "checkout", branch], cwd=cwd, check=False)
            if res.returncode != 0:
                return res.returncode, ""
            res = run_cmd(["git", "merge", "--ff-only", remote_ref], cwd=cwd, check=False)
            if res.returncode != 0:
                print(
                    f"ERROR: Cannot fast-forward `{branch}` to `{remote_ref}`. "
                    "Resolve branch divergence or re-run with `--no-pull`.",
                    file=sys.stderr,
                )
                return res.returncode, ""
        else:
            res = run_cmd(["git", "checkout", "-B", branch, remote_ref], cwd=cwd, check=False)
            if res.returncode != 0:
                return res.returncode, ""
        return 0, f"nightly ({remote_ref})"

    rc_tags, raw_tags = _git_output(["tag", "-l"], cwd=cwd)
    tags = [line.strip() for line in raw_tags.splitlines() if line.strip()] if rc_tags == 0 else []

    if version:
        target_tag = resolve_requested_tag(version, tags)
        if not target_tag:
            recent = sorted(
                (t for t in tags if parse_semver_tag(t) is not None),
                key=lambda t: parse_semver_tag(t) or (0, 0, 0, ""),
                reverse=True,
            )[:5]
            hint = f" Available releases: {', '.join(recent)}" if recent else ""
            print(f"ERROR: Release tag `{version}` not found.{hint}", file=sys.stderr)
            return 1, ""
        label = f"release {target_tag}"
    else:
        target_tag = select_latest_release_tag(tags)
        if not target_tag:
            print(
                "ERROR: No release tags found in repository. Use `./engram update --nightly` "
                "to track the default branch.",
                file=sys.stderr,
            )
            return 1, ""
        label = f"latest release {target_tag}"

    print(f"[update] Checking out {label}...")
    res = run_cmd(["git", "checkout", "--detach", f"refs/tags/{target_tag}"], cwd=cwd, check=False)
    if res.returncode != 0:
        return res.returncode, ""
    return 0, label


def cmd_update(args: argparse.Namespace) -> int:
    if not args.no_pull:
        if not shutil.which("git"):
            print("ERROR: `git` is not installed. Run with `--no-pull` to skip git update.", file=sys.stderr)
            return 1
        if not (REPO_ROOT / ".git").exists():
            print(f"ERROR: {REPO_ROOT} is not a git repository. Run with `--no-pull` to skip git update.", file=sys.stderr)
            return 1

        old_head = _git_head_sha()
        rc, label = _git_update_checkout(
            version=getattr(args, "version", None),
            nightly=bool(getattr(args, "nightly", False)),
            cwd=REPO_ROOT,
        )
        if rc != 0:
            return rc

        new_head = _git_head_sha()
        if old_head and new_head and old_head != new_head:
            print(f"[update] Updated to {label} ({old_head[:7]} -> {new_head[:7]}); reloading CLI...")
            reexec_argv = [sys.executable, str(REPO_ROOT / "engram")]
            if args.config:
                reexec_argv.extend(["--config", args.config])
            reexec_argv.extend(["update", "--no-pull"])
            if args.no_build:
                reexec_argv.append("--no-build")
            if args.no_restart:
                reexec_argv.append("--no-restart")
            if args.install_apt:
                reexec_argv.append("--install-apt")
            if args.pull_images:
                reexec_argv.append("--pull-images")
            os.execv(sys.executable, reexec_argv)
        elif new_head:
            print(f"[update] Already on {label} ({new_head[:7]}).")

    host = HostInfo.detect()
    config_path = _resolve_config_path(args.config)
    yaml_data, dep = _load_config_or_example(config_path)
    _print_topology(dep, host)

    if not args.no_build:
        if dep.mode == "hybrid" and dep.host_services():
            ensure_host_toolchains(
                dep,
                host,
                prompt_bool=_prompt_bool,
                prompt_choice=_prompt_choice,
                non_interactive=not sys.stdin.isatty(),
                yaml_data=yaml_data,
            )
        _build_required_host_components(dep, host, install_apt=args.install_apt)

        if dep.docker_services():
            sync_compose_env_file(config_path, COMPOSE_ENV_FILE)
            if args.pull_images:
                docker_pull(dep, host, COMPOSE_ENV_FILE)
            docker_build(dep, host, COMPOSE_ENV_FILE)

    if not args.no_restart:
        restart_args = argparse.Namespace(config=args.config, build=False)
        return cmd_restart(restart_args)

    print("[update] Done (restart skipped via --no-restart).")
    return 0


def cmd_run(args: argparse.Namespace) -> int:
    config_path = _resolve_config_path(args.config)
    yaml_data, dep = _load_config_or_example(config_path)
    service = args.service

    os.chdir(REPO_ROOT)

    if service == "core":
        bin_path = _find_rust_binary("engram-core")
        if not bin_path:
            print("ERROR: `engram-core` binary not found. Run `./engram build` first.", file=sys.stderr)
            return 1
        env = build_host_core_env(config_path, yaml_data, dep, host=HostInfo.detect())
        os.execvpe(str(bin_path), [str(bin_path)], env)

    if service == "browser":
        entrypoint = REPO_ROOT / "services" / "browser-audio-bridge" / "entrypoint.sh"
        env = build_host_browser_env(config_path, yaml_data, dep)
        os.execvpe("bash", ["bash", str(entrypoint)], env)

    if service == "ml-worker":
        venv_py = dep.resolved_data_dir() / "venvs" / "ml-worker" / "bin" / "python"
        py_bin = str(venv_py) if venv_py.is_file() else sys.executable
        env = build_host_ml_worker_env(config_path, yaml_data, dep)
        os.chdir(REPO_ROOT / "services" / "ml-worker")
        os.execvpe(py_bin, [py_bin, "-m", "ml_worker.server"], env)

    if service == "t3-bridge":
        bin_path = _find_rust_binary("engram-t3-bridge")
        if not bin_path:
            print("ERROR: `engram-t3-bridge` binary not found. Run `./engram build` first.", file=sys.stderr)
            return 1
        env = build_host_t3_bridge_env(yaml_data)
        os.execvpe(str(bin_path), [str(bin_path)], env)

    print(f"Unknown host service: {service}", file=sys.stderr)
    return 1


def _host_service_status(dep: DeploymentConfig, service: str, health_url: str | None = None) -> str:
    sd = systemd_service_state(service)
    pid = read_running_pid(dep, service)
    if sd == "active":
        base = "running (systemd)"
    elif pid is not None:
        base = f"running (pid {pid})"
    else:
        base = "stopped"
    if health_url and probe_http(health_url):
        return f"{base} [healthy]"
    return base


def cmd_status(args: argparse.Namespace) -> int:
    host = HostInfo.detect()
    config_path = _resolve_config_path(args.config)
    yaml_data, dep = _load_config_or_example(config_path, allow_example=True)
    _print_topology(dep, host)

    web_port = int(yaml_data.get("server", {}).get("web", {}).get("public_port", 18099) or 18099)
    tts_port = int(yaml_data.get("server", {}).get("tts", {}).get("public_port", 18095) or 18095)
    browser_port = int(yaml_data.get("media", {}).get("browser_bridge", {}).get("host_port", 18098) or 18098)
    ma_port = (
        8095
        if host.os_name == "linux"
        else int(yaml_data.get("media", {}).get("music_assistant", {}).get("host_port", 8096) or 8096)
    )
    bark_port = int(yaml_data.get("notifications", {}).get("bark", {}).get("host_port", 8085) or 8085)

    rows: list[tuple[str, str, str, str]] = [
        (
            "engram-core",
            dep.effective_core(),
            _host_service_status(dep, "core", f"http://127.0.0.1:{tts_port}/healthz")
            if dep.effective_core() == "host"
            else docker_container_status("engram-core"),
            f"http://127.0.0.1:{web_port}",
        ),
        (
            "browser-audio-bridge",
            dep.effective_browser(),
            _host_service_status(dep, "browser", f"http://127.0.0.1:{browser_port}/healthz")
            if dep.effective_browser() == "host"
            else docker_container_status("engram-browser-audio-bridge"),
            f"http://127.0.0.1:{browser_port}",
        ),
        (
            "engram-ml-worker",
            dep.effective_ml_worker(),
            _host_service_status(dep, "ml-worker", "http://127.0.0.1:8093/healthz")
            if dep.effective_ml_worker() == "host"
            else docker_container_status("engram-ml-worker"),
            "http://127.0.0.1:8093",
        ),
        (
            "music-assistant",
            "docker",
            docker_container_status("engram-music-assistant"),
            f"http://127.0.0.1:{ma_port}",
        ),
        (
            "engram-qdrant",
            "docker",
            docker_container_status("engram-qdrant"),
            "http://127.0.0.1:6333",
        ),
        (
            "engram-bark",
            "docker",
            docker_container_status("engram-bark"),
            f"http://127.0.0.1:{bark_port}",
        ),
        (
            "engram-t3-bridge",
            "host" if dep.t3_bridge_enabled() else "disabled",
            _host_service_status(dep, "t3-bridge") if dep.t3_bridge_enabled() else "disabled",
            "http://127.0.0.1:18100" if dep.t3_bridge_enabled() else "-",
        ),
    ]

    print(f"\n{'SERVICE':<22} {'WHERE':<10} {'STATUS':<28} {'ENDPOINT'}")
    print("-" * 82)
    for name, where, status, endpoint in rows:
        print(f"{name:<22} {where:<10} {status:<28} {endpoint}")

    oc_transport = str(_dig_yaml(yaml_data, "opencode", "transport", default="managed") or "managed")
    oc_model = str(_dig_yaml(yaml_data, "opencode", "working_model", default="qwen3.8-omni-flash") or "qwen3.8-omni-flash")
    oc_front_model = str(_dig_yaml(yaml_data, "opencode", "front_model", default="") or "").strip() or oc_model
    oc_front_effort = str(_dig_yaml(yaml_data, "opencode", "front_effort", default="none") or "none").strip().lower()
    oc_brain_model = str(_dig_yaml(yaml_data, "opencode", "brain_model", default="") or "").strip() or oc_model
    oc_bg_effort = str(_dig_yaml(yaml_data, "opencode", "background_effort", default="low") or "low").strip().lower()
    oc_brain_effort = str(_dig_yaml(yaml_data, "opencode", "brain_effort", default=oc_bg_effort) or oc_bg_effort).strip().lower()
    oc_region = str(_dig_yaml(yaml_data, "opencode", "region", default="ap-southeast-1") or "ap-southeast-1")
    pipeline_mode = str(_dig_yaml(yaml_data, "voice", "pipeline_mode", default="realtime") or "realtime")
    api_key_state = "configured" if has_opencode_api_key(yaml_data) else "missing"
    print(
        f"\nOpenCode: transport={oc_transport}, model={oc_model}, "
        f"front={oc_front_model}#{oc_front_effort}, brain={oc_brain_model}#{oc_brain_effort}, "
        f"region={oc_region}, api_key={api_key_state}, voice.pipeline_mode={pipeline_mode}"
    )
    return 0


def cmd_logs(args: argparse.Namespace) -> int:
    host = HostInfo.detect()
    config_path = _resolve_config_path(args.config)
    _, dep = _load_config_or_example(config_path, allow_example=True)
    sync_compose_env_file(config_path, COMPOSE_ENV_FILE, allow_example=True)

    target = args.service
    if target in {"core", "browser", "ml-worker", "t3-bridge"} and target in dep.host_services():
        lf = log_file_path(dep, target)
        if not lf.is_file():
            print(f"Log file not found yet: {lf}")
            return 1
        cmd = ["tail", "-n", str(args.tail)]
        if args.follow:
            cmd.append("-f")
        cmd.append(str(lf))
        return subprocess.call(cmd)

    cmd = docker_compose_base(dep, host, COMPOSE_ENV_FILE) + ["logs", f"--tail={args.tail}"]
    if args.follow:
        cmd.append("-f")
    if target:
        cmd.append(target)
    else:
        cmd.extend(dep.docker_services())
    return subprocess.call(cmd, cwd=str(REPO_ROOT))


def cmd_doctor(args: argparse.Namespace) -> int:
    host = HostInfo.detect()
    config_path = _resolve_config_path(args.config)
    ok_all = True

    def check(label: str, passed: bool, detail: str = "", required: bool = True) -> None:
        nonlocal ok_all
        tag = "OK" if passed else ("WARN" if not required else "FAIL")
        if not passed and required:
            ok_all = False
        suffix = f" — {detail}" if detail else ""
        print(f"  [{tag:<4}] {label}{suffix}")

    print(f"ENGRAM Doctor ({host.os_name}/{host.arch}, docker/{host.docker_arch})")

    has_cfg = config_path.is_file()
    check("engram.yaml", has_cfg, str(config_path) if has_cfg else "run `./engram setup`")
    yaml_data, dep = _load_config_or_example(config_path, allow_example=True)
    _print_topology(dep, host)

    print("\nChecks:")
    docker_bin = shutil.which("docker")
    check("docker", bool(docker_bin), docker_bin or "install Docker Engine")
    if docker_bin:
        compose_ok = subprocess.run(["docker", "compose", "version"], capture_output=True, check=False).returncode == 0
        check("docker compose", compose_ok, "v2 plugin" if compose_ok else "install docker-compose-plugin")

    if dep.mode == "hybrid" and dep.host_services():
        tc_statuses = inspect_host_toolchains(dep, host, check_remote=False)
        for st in tc_statuses:
            if st.state == "ok":
                detail = f"{st.installed_str()} ({st.binary_path})" if st.binary_path else st.installed_str()
                check(st.label, True, detail)
            elif st.state == "outdated":
                check(st.label, False, f"{st.reason} — run `./engram setup` to update", required=False)
            else:
                check(st.label, False, f"{st.reason} — run `./engram setup` to install")

    if has_legacy_config(yaml_data):
        check("engram.yaml schema", False, "legacy configuration detected — run `./engram configure` to migrate", required=False)

    has_api_key = has_opencode_api_key(yaml_data)
    check(
        "OpenCode provider API key",
        has_api_key,
        "configured" if has_api_key else "set opencode.api_key via `./engram configure` or OPENCODE_PROVIDER_API_KEY",
        required=False,
    )

    if "core" in dep.host_services():
        check("engram-core binary", _find_rust_binary("engram-core") is not None, "run `./engram build`")
        check("web/dist", (REPO_ROOT / "web" / "dist" / "index.html").is_file(), "run `./engram build`")
        check("ripgrep (rg)", bool(shutil.which("rg")), shutil.which("rg") or "install ripgrep", required=False)
        check("ffmpeg", bool(shutil.which("ffmpeg")), shutil.which("ffmpeg") or "install ffmpeg")
        check("yt-dlp", bool(shutil.which("yt-dlp")), shutil.which("yt-dlp") or "optional for media search", required=False)

    if "browser" in dep.host_services():
        xtigervnc = shutil.which("Xtigervnc")
        xvfb = shutil.which("Xvfb")
        x11vnc = shutil.which("x11vnc")
        openbox = shutil.which("openbox")
        if xtigervnc:
            check("X11/VNC server (Xtigervnc)", True, xtigervnc)
        else:
            has_legacy_x11_vnc = bool(xvfb and x11vnc)
            detail = (
                f"{xvfb}, {x11vnc}"
                if has_legacy_x11_vnc
                else "apt install tigervnc-standalone-server (or xvfb x11vnc)"
            )
            check("X11/VNC server (Xtigervnc or Xvfb+x11vnc)", has_legacy_x11_vnc, detail)
        check("openbox", bool(openbox), openbox or "apt install openbox")
        check("pulseaudio", bool(shutil.which("pulseaudio")), shutil.which("pulseaudio") or "apt install pulseaudio")
        venv_py = dep.resolved_data_dir() / "venvs" / "browser-bridge" / "bin" / "python"
        check("browser-bridge venv", venv_py.is_file(), str(venv_py) if venv_py.is_file() else "run `./engram build`")

    if host.os_name == "linux":
        dri_dir = Path("/dev/dri")
        render_nodes = sorted(str(p) for p in dri_dir.glob("renderD*")) if dri_dir.is_dir() else []
        if render_nodes:
            check("GPU (/dev/dri)", True, f"available ({', '.join(render_nodes)})", required=False)
        else:
            check(
                "GPU (/dev/dri)",
                False,
                "no /dev/dri/renderD* device found (software rendering fallback)",
                required=False,
            )

    if "ml-worker" in dep.host_services():
        venv_py = dep.resolved_data_dir() / "venvs" / "ml-worker" / "bin" / "python"
        check("ml-worker venv", venv_py.is_file(), str(venv_py) if venv_py.is_file() else "run `./engram build`")

    if "t3-bridge" in dep.host_services():
        check("engram-t3-bridge binary", _find_rust_binary("engram-t3-bridge") is not None, "run `./engram build`")
        check("t3 CLI", bool(shutil.which("t3")), shutil.which("t3") or "install t3 CLI", required=False)

    station_ip = str(yaml_data.get("station", {}).get("ip") or "").strip()
    station_port = int(yaml_data.get("station", {}).get("esphome_port") or 6053)
    if station_ip and "x.x" not in station_ip:
        reachable = probe_tcp(station_ip, station_port, timeout=1.0)
        check(f"Station 2 ({station_ip}:{station_port})", reachable, "ESPHome Native API", required=False)

    return 0 if ok_all else 1


def _format_cli_help() -> str:
    return (
        "ENGRAM CLI — unified setup, update, and service management tool.\n"
        "\n"
        "Usage:\n"
        "  ./engram [--config PATH] <command> [options]\n"
        "  ./engram help [command]\n"
        "\n"
        "Setup & Configuration:\n"
        "  setup          Interactive deployment wizard (hybrid/Docker, autostart, build)\n"
        "  configure      Interactive engram.yaml wizard (Station IP, ports, OpenCode/Qwen)\n"
        "  install-cli    Symlink ./engram -> ~/.local/bin/engram\n"
        "\n"
        "Service Management:\n"
        "  up             Start Docker infrastructure and configured host services\n"
        "  down           Stop host services and Docker infrastructure\n"
        "  restart        Restart all ENGRAM services\n"
        "  status         Show status and endpoints of all host and Docker services\n"
        "  logs [svc]     View logs for a service (core, browser, ml-worker, t3-bridge, or Docker)\n"
        "  docker-up      Start only the Docker subset for the current mode\n"
        "  docker-down    Stop only the Docker subset for the current mode\n"
        "  run <svc>      Run a single host service in the foreground (for systemd/launchd)\n"
        "\n"
        "Updates & Releases:\n"
        "  update                         Update to the latest stable release (tag vX.Y.Z)\n"
        "  update --version <vX.Y.Z>      Install a specific release version (`v` prefix optional)\n"
        "  update --nightly               Install latest nightly build from main/master\n"
        "    Extra flags: --no-pull, --no-build, --no-restart, --install-apt, --pull-images\n"
        "\n"
        "Build & Diagnostics:\n"
        "  build          Build Rust binaries, Web UI (web/dist), and host Python venvs\n"
        "  doctor         Check dependencies, config, binaries, and Station 2 connectivity\n"
        "\n"
        "Yandex Station 2 (over SSH):\n"
        "  station setup       Provisioning wizard (backup, stat shim, Pulsar, CamillaDSP, SSH)\n"
        "  station status      Inspect firmware, OTA guard, Pulsar, CamillaDSP, and LAN ports\n"
        "  station camilladsp  Build and deploy CamillaDSP + room-calibrator onto Station 2\n"
        "  station harden-ssh  Check or remove Dropbear -B (blank password) flag\n"
        "  station rollback    Roll back Station 2 changes (--camilladsp / --pulsar / --stat-shim)\n"
        "\n"
        "Help:\n"
        "  help [command] Show this overview or detailed flags for a specific command\n"
        "\n"
        "Examples:\n"
        "  ./engram status\n"
        "  ./engram update\n"
        "  ./engram update --version 0.2.0\n"
        "  ./engram update --nightly\n"
        "  ./engram logs core -f\n"
        "  ./engram help update\n"
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="engram",
        description="ENGRAM unified CLI: interactive setup, hybrid/Docker orchestration, and host runners.",
    )
    parser.add_argument("--config", default=None, help="Path to engram.yaml (default: ./engram.yaml)")
    sub = parser.add_subparsers(dest="command", required=False)

    p_help = sub.add_parser("help", help="Show overview of all commands or detailed help for one command")
    p_help.add_argument("topic", nargs="?", default=None, help="Optional command name (e.g. update, station, setup)")
    p_help.set_defaults(func=lambda a: _cmd_help(parser, sub, getattr(a, "topic", None)))

    p_setup = sub.add_parser("setup", help="Interactive setup wizard (hybrid vs Docker, autostart, build)")
    p_setup.add_argument("--non-interactive", action="store_true", help="Apply CLI flags without prompting")
    p_setup.add_argument("--mode", choices=VALID_MODES, help="Deployment mode")
    p_setup.add_argument("--core", choices=VALID_TARGETS, help="Where engram-core runs (hybrid mode)")
    p_setup.add_argument("--browser", choices=VALID_TARGETS, help="Where browser-audio-bridge runs (hybrid mode)")
    p_setup.add_argument("--ml-worker", dest="ml_worker", choices=VALID_TARGETS, help="Where ml-worker runs")
    p_setup.add_argument("--t3-bridge", dest="t3_bridge", choices=VALID_T3_MODES, help="t3-bridge mode")
    p_setup.add_argument("--autostart", action=argparse.BooleanOptionalAction, default=None, help="Enable/disable autostart")
    p_setup.add_argument("--data-dir", dest="data_dir", default=None, help="Host runtime data directory")
    p_setup.add_argument("--skip-build", action="store_true", help="Skip building Rust/Web/venv components and Docker pull")
    p_setup.add_argument("--skip-configure", action="store_true", help="Skip interactive engram.yaml settings wizard")
    p_setup.set_defaults(func=cmd_setup)

    p_cfg = sub.add_parser("configure", help="Interactive wizard to configure engram.yaml (Station IP, ports, OpenCode/Qwen, etc.)")
    p_cfg.set_defaults(func=cmd_configure)

    p_up = sub.add_parser("up", help="Start Docker infrastructure and configured host services")
    p_up.add_argument("--build", action="store_true", help="Pass --build to docker compose up")
    p_up.set_defaults(func=cmd_up)

    p_down = sub.add_parser("down", help="Stop host services and Docker infrastructure")
    p_down.set_defaults(func=cmd_down)

    p_restart = sub.add_parser("restart", help="Restart all ENGRAM services")
    p_restart.add_argument("--build", action="store_true", help="Pass --build to docker compose up")
    p_restart.set_defaults(func=cmd_restart)

    p_update = sub.add_parser(
        "update",
        help="Update to the latest release (or --version / --nightly), rebuild components, and restart services",
    )
    target_group = p_update.add_mutually_exclusive_group()
    target_group.add_argument(
        "--version",
        "-v",
        default=None,
        help="Install a specific release tag (e.g. v0.2.0 or 0.2.0)",
    )
    target_group.add_argument(
        "--nightly",
        "--main",
        "--master",
        dest="nightly",
        action="store_true",
        help="Install latest nightly build from the default branch (origin/main or origin/master)",
    )
    p_update.add_argument("--no-pull", action="store_true", help="Skip fetching/checking out from git")
    p_update.add_argument("--no-build", action="store_true", help="Skip rebuilding host binaries, Web UI, and Docker images")
    p_update.add_argument("--no-restart", action="store_true", help="Skip restarting services after update/build")
    p_update.add_argument("--install-apt", action="store_true", help="Also install Ubuntu/Debian apt prerequisites before building")
    p_update.add_argument("--pull-images", action="store_true", help="Also pull prebuilt Docker images (qdrant, music-assistant, bark)")
    p_update.set_defaults(func=cmd_update)

    p_status = sub.add_parser("status", help="Show status of all host and Docker services")
    p_status.set_defaults(func=cmd_status)

    p_logs = sub.add_parser("logs", help="View logs for a host service or Docker container")
    p_logs.add_argument("service", nargs="?", default=None, help="Service name (core, browser, ml-worker, t3-bridge, or docker service)")
    p_logs.add_argument("-f", "--follow", action="store_true", help="Follow log output")
    p_logs.add_argument("--tail", type=int, default=100, help="Lines to show")
    p_logs.set_defaults(func=cmd_logs)

    p_build = sub.add_parser("build", help="Build required local binaries, Web UI, and host Python venvs")
    p_build.add_argument("--install-apt", action="store_true", help="Also install Ubuntu/Debian apt prerequisites")
    p_build.set_defaults(func=cmd_build)

    p_doctor = sub.add_parser("doctor", help="Check host dependencies, config, and connectivity")
    p_doctor.set_defaults(func=cmd_doctor)

    p_run = sub.add_parser("run", help="Run a single host service in the foreground (used by systemd/launchd)")
    p_run.add_argument("service", choices=("core", "browser", "ml-worker", "t3-bridge"))
    p_run.set_defaults(func=cmd_run)

    p_dup = sub.add_parser("docker-up", help="Start only the Docker subset for the current mode")
    p_dup.add_argument("--build", action="store_true")
    p_dup.set_defaults(func=cmd_docker_up)

    p_ddown = sub.add_parser("docker-down", help="Stop only the Docker subset for the current mode")
    p_ddown.set_defaults(func=cmd_docker_down)

    p_icli = sub.add_parser("install-cli", help="Symlink ./engram into ~/.local/bin/engram")
    p_icli.set_defaults(func=cmd_install_cli)

    p_station = sub.add_parser(
        "station",
        help="Yandex Station 2 provisioning over SSH (stat shim, Pulsar, CamillaDSP, SSH hardening, rollback)",
    )
    station_sub = p_station.add_subparsers(dest="station_command", required=True)

    def _add_station_conn_args(sp: argparse.ArgumentParser) -> None:
        sp.add_argument("--ip", default=None, help="Station 2 LAN IP (default: station.ip from engram.yaml)")
        sp.add_argument("--ssh-port", type=int, default=None, help=f"Station 2 SSH port (default: {DEFAULT_SSH_PORT})")
        sp.add_argument("--ssh-user", default=DEFAULT_SSH_USER, help=f"Station 2 SSH user (default: {DEFAULT_SSH_USER})")

    p_st_setup = station_sub.add_parser(
        "setup",
        help="Interactive Station 2 setup wizard (backup, /usr/bin/stat, Pulsar, CamillaDSP, SSH hardening, OpenWrt snippet)",
    )
    _add_station_conn_args(p_st_setup)
    p_st_setup.add_argument("--skip-pulsar", action="store_true", help="Skip Pulsar installation step")
    p_st_setup.add_argument("--skip-camilladsp", action="store_true", help="Skip CamillaDSP + room-calibrator step")
    p_st_setup.add_argument("--skip-ssh-hardening", action="store_true", help="Skip Dropbear SSH hardening check")
    p_st_setup.add_argument("--pulsar-installer", default=None, help="Path to local pulsar-install binary (skip GitHub download)")
    p_st_setup.add_argument("--bin-dir", default="/tmp/engram_camilladsp_out", help="Directory for cross-compiled CamillaDSP binaries")
    p_st_setup.add_argument("--rebuild", action="store_true", help="Force cross-compilation of camilladsp and room-calibrator")
    p_st_setup.set_defaults(func=lambda a: cmd_station_setup(a, _resolve_config_path(a.config)))

    p_st_status = station_sub.add_parser("status", help="Inspect Station 2 firmware, OTA guard, Pulsar, CamillaDSP, and LAN ports")
    _add_station_conn_args(p_st_status)
    p_st_status.set_defaults(func=lambda a: cmd_station_status(a, _resolve_config_path(a.config)))

    p_st_dsp = station_sub.add_parser("camilladsp", help="Build, deploy, and hook CamillaDSP + room-calibrator into Pulsar")
    _add_station_conn_args(p_st_dsp)
    p_st_dsp.add_argument("--bin-dir", default="/tmp/engram_camilladsp_out", help="Directory for cross-compiled binaries")
    p_st_dsp.add_argument("--rebuild", action="store_true", help="Force Docker armhf rebuild")
    p_st_dsp.add_argument("--force-config", action="store_true", help="Overwrite /data/camilladsp/config.yml on Station")
    p_st_dsp.set_defaults(func=lambda a: cmd_station_camilladsp(a, _resolve_config_path(a.config)))

    p_st_ssh = station_sub.add_parser("harden-ssh", help="Check or remove Dropbear -B (blank password) flag on Station 2")
    _add_station_conn_args(p_st_ssh)
    p_st_ssh.add_argument("--apply", action="store_true", help="Apply hardening (requires --confirm-key-login-tested)")
    p_st_ssh.add_argument(
        "--confirm-key-login-tested",
        action="store_true",
        help="Confirm you verified key-only SSH login before removing -B",
    )
    p_st_ssh.set_defaults(func=lambda a: cmd_station_harden_ssh(a, _resolve_config_path(a.config)))

    p_st_rb = station_sub.add_parser("rollback", help="Safely roll back CamillaDSP hooks, /usr/bin/stat shim, or Pulsar")
    _add_station_conn_args(p_st_rb)
    p_st_rb.add_argument("--camilladsp", action="store_true", help="Remove CamillaDSP hooks from Pulsar and stop DSP processes")
    p_st_rb.add_argument("--pulsar", action="store_true", help="Disable and remove Pulsar (restore stock maind)")
    p_st_rb.add_argument("--stat-shim", action="store_true", help="Remove /usr/bin/stat shim")
    p_st_rb.add_argument("--reboot", action="store_true", help="Reboot Station 2 after --pulsar rollback")
    p_st_rb.add_argument("-y", "--yes", action="store_true", help="Skip interactive confirmation prompts")
    p_st_rb.set_defaults(func=lambda a: cmd_station_rollback(a, _resolve_config_path(a.config)))

    return parser


def _configure_interactive_stdin() -> None:
    try:
        import readline  # noqa: F401  # enables proper UTF-8 backspace & arrow keys in SSH TTYs
    except Exception:
        pass
    try:
        if hasattr(sys.stdin, "reconfigure"):
            sys.stdin.reconfigure(encoding="utf-8", errors="replace")
    except Exception:
        pass


def _cmd_help(
    parser: argparse.ArgumentParser,
    subparsers_action: argparse._SubParsersAction,
    topic: str | None,
) -> int:
    if topic:
        target = subparsers_action.choices.get(topic)
        if target is None:
            print(f"ERROR: Unknown command `{topic}`.\n", file=sys.stderr)
            print(_format_cli_help(), end="")
            return 1
        target.print_help()
        return 0
    print(_format_cli_help(), end="")
    return 0


def main(argv: list[str] | None = None) -> int:
    _configure_interactive_stdin()
    parser = build_parser()
    args = parser.parse_args(argv)
    if not getattr(args, "command", None):
        print(_format_cli_help(), end="")
        return 0
    try:
        return int(args.func(args))
    except KeyboardInterrupt:
        print("\nInterrupted.", file=sys.stderr)
        return 130
    except Exception as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
