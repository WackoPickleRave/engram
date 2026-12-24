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
