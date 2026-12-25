#!/usr/bin/env python3
"""Sync non-secret Docker Compose host bindings from `engram.yaml` into `.engram.compose.env`.

Docker Compose evaluates host port/volume interpolations (`ports:`, `volumes:`) before
containers start, so it cannot read `engram.yaml` natively. This script extracts ONLY the
small set of non-secret host-side topology settings (ports, bind host, volume/skills paths,
Music Assistant log level) from `engram.yaml` into `.engram.compose.env`.

Secrets and all application settings stay exclusively in `engram.yaml` (mounted read-only
into containers at `/etc/engram/engram.yaml`).
"""

from __future__ import annotations

import argparse
import stat
import sys
from pathlib import Path
from typing import Any


def _parse_scalar(raw: str) -> Any:
    val = raw.strip()
    if not val or val in {"null", "Null", "NULL", "~"}:
        return None
    if val in {"true", "True", "TRUE"}:
        return True
    if val in {"false", "False", "FALSE"}:
        return False
    if (val.startswith('"') and val.endswith('"')) or (val.startswith("'") and val.endswith("'")):
        return val[1:-1]
    if val == "[]":
        return []
    try:
        return int(val)
    except ValueError:
        pass
    try:
        return float(val)
    except ValueError:
        pass
    return val


def _strip_inline_comment(line: str) -> str:
    in_single = False
    in_double = False
    for idx, ch in enumerate(line):
        if ch == "'" and not in_double:
            in_single = not in_single
        elif ch == '"' and not in_single:
            in_double = not in_double
        elif ch == "#" and not in_single and not in_double:
            if idx == 0 or line[idx - 1].isspace():
                return line[:idx]
    return line


def _fallback_parse_yaml(text: str) -> dict[str, Any]:
    """Minimal indentation-based YAML mapping parser used only if PyYAML is absent on host."""
    root: dict[str, Any] = {}
    stack: list[tuple[int, dict[str, Any]]] = [(-1, root)]

    for raw_line in text.splitlines():
        cleaned = _strip_inline_comment(raw_line).rstrip()
        if not cleaned.strip():
            continue
        stripped = cleaned.lstrip(" ")
        if stripped.startswith("- "):
            # Host compose bindings never need list values; skip list items cleanly.
            continue
        if ":" not in stripped:
            continue
        indent = len(cleaned) - len(stripped)
        key, _, rest = stripped.partition(":")
        key = key.strip().strip('"').strip("'")
        val_raw = rest.strip()

        while len(stack) > 1 and indent <= stack[-1][0]:
            stack.pop()
        parent = stack[-1][1]

        if not val_raw:
            child: dict[str, Any] = {}
            parent[key] = child
            stack.append((indent, child))
        else:
            parent[key] = _parse_scalar(val_raw)

    return root


def load_yaml_file(path: Path) -> dict[str, Any]:
    text = path.read_text(encoding="utf-8")
    try:
        import yaml  # type: ignore[import-untyped]

        data = yaml.safe_load(text)
    except ImportError:
        data = _fallback_parse_yaml(text)
    return data if isinstance(data, dict) else {}


def _dig(data: dict[str, Any], *keys: str) -> Any:
    cur: Any = data
    for key in keys:
        if not isinstance(cur, dict) or key not in cur:
            return None
        cur = cur[key]
    return cur


_GPU_DISABLED_VALUES = frozenset({"disabled", "0", "false", "off"})


def _detect_dri_gpu(
    gpu_mode: str,
    dri_dir: Path = Path("/dev/dri"),
) -> tuple[bool, int | None, int | None]:
    """Return `(detected, video_gid, render_gid)` from host `/dev/dri` when GPU is not disabled.

    Never returns gid 0 (root) for `group_add`, and treats non-world-accessible root-only
    render nodes (e.g. `0600 root:root` or `0660 root:root`) as not GPU-accessible.
    """
    if (gpu_mode or "auto").strip().lower() in _GPU_DISABLED_VALUES:
        return (False, None, None)
    if not dri_dir.is_dir():
        return (False, None, None)
    render_nodes = sorted(dri_dir.glob("renderD*"))
    if not render_nodes:
        return (False, None, None)

    accessible = False
    render_gid: int | None = None
    for node in render_nodes:
        try:
            st = node.stat()
        except OSError:
            continue
        mode = stat.S_IMODE(st.st_mode)
        world_rw = (mode & 0o006) == 0o006
        group_rw = (mode & 0o060) == 0o060
        if group_rw and st.st_gid != 0:
            accessible = True
            render_gid = st.st_gid
            break
        if world_rw:
            accessible = True
            render_gid = st.st_gid if st.st_gid != 0 else None
            break

    if not accessible:
        return (False, None, None)

    card_nodes = sorted(dri_dir.glob("card*"))
    video_gid: int | None = None
    for card in card_nodes:
        try:
            gid = card.stat().st_gid
        except OSError:
            continue
        if gid != 0:
            video_gid = gid
            break
    return (True, video_gid, render_gid)


def extract_compose_env(data: dict[str, Any], config_file: str) -> dict[str, str]:
    out: dict[str, str] = {"ENGRAM_CONFIG_FILE": config_file}

    mapping: tuple[tuple[str, tuple[str, ...]], ...] = (
        ("ENGRAM_PUBLIC_PORT", ("server", "tts", "public_port")),
        ("ENGRAM_ADMIN_BIND_HOST", ("server", "web", "bind_host")),
        ("ENGRAM_ADMIN_PUBLIC_PORT", ("server", "web", "public_port")),
        ("ANNOUNCE_PUBLIC_HOST", ("server", "announce", "public_host")),
        ("BARK_HOST_PORT", ("notifications", "bark", "host_port")),
        ("OPENCODE_SKILLS_HOST_DIR", ("opencode", "skills_host_dir")),
        ("MUSIC_ASSISTANT_HOST_PORT", ("media", "music_assistant", "host_port")),
        ("MUSIC_ASSISTANT_LOG_LEVEL", ("media", "music_assistant", "log_level")),
        ("BROWSER_BRIDGE_HOST_PORT", ("media", "browser_bridge", "host_port")),
        ("OBSIDIAN_VAULT_VOLUME", ("memory", "obsidian_vault_volume")),
    )

    for env_key, yaml_keys in mapping:
        val = _dig(data, *yaml_keys)
        if val is None or isinstance(val, (dict, list, bool)):
            continue
        text = str(val).strip()
        if text:
            out[env_key] = text

    raw_shm = _dig(data, "media", "browser_bridge", "shm_size")
    shm_size = (
        str(raw_shm).strip()
        if raw_shm is not None and not isinstance(raw_shm, (dict, list, bool)) and str(raw_shm).strip()
        else "2g"
    )
    out["BROWSER_SHM_SIZE"] = shm_size

    raw_gpu = _dig(data, "media", "browser_bridge", "gpu")
    if raw_gpu is False:
        gpu_mode = "disabled"
    elif isinstance(raw_gpu, str) and raw_gpu.strip():
        gpu_mode = raw_gpu.strip().lower()
    else:
        gpu_mode = "auto"

    detected, video_gid, render_gid = _detect_dri_gpu(gpu_mode)
    out["BROWSER_GPU_DETECTED"] = "1" if detected else "0"
    out["BROWSER_DRI_VIDEO_GID"] = str(video_gid if video_gid is not None else 44)
    out["BROWSER_DRI_RENDER_GID"] = str(render_gid if render_gid is not None else 105)

    return out


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", default="engram.yaml", help="Path to engram.yaml")
    parser.add_argument(
        "--example",
        default="engram.example.yaml",
        help="Fallback example YAML when --allow-example is set",
    )
    parser.add_argument(
        "--output",
        default=".engram.compose.env",
        help="Output env-file path for docker compose --env-file",
    )
    parser.add_argument(
        "--allow-example",
        action="store_true",
        help="Fall back to --example if --config does not exist (useful for `make config`)",
    )
    args = parser.parse_args()

    cfg_path = Path(args.config)
    if cfg_path.is_file():
        selected = cfg_path
    elif args.allow_example and Path(args.example).is_file():
        selected = Path(args.example)
    else:
        print(
            f"ERROR: {cfg_path} not found.\n"
            f"Create it first:\n"
            f"  ./engram setup\n"
            f"Or copy the example:\n"
            f"  cp engram.example.yaml engram.yaml",
            file=sys.stderr,
        )
        return 1

    data = load_yaml_file(selected)
    rel_config = str(selected) if str(selected).startswith(("./", "/")) else f"./{selected}"
    env_map = extract_compose_env(data, rel_config)

    lines = [
        "# Auto-generated from engram.yaml by deploy/scripts/sync_compose_env.py (non-secret Docker host bindings only).",
    ]
    for key in sorted(env_map):
        lines.append(f"{key}={env_map[key]}")

    out_path = Path(args.output)
    out_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
