"""Optional YAML config loader for browser-audio-bridge.

Reads structured `engram.yaml` (mounted at `/etc/engram/engram.yaml` or via `ENGRAM_CONFIG`)
with precedence: built-in defaults < ENGRAM_DEFAULT_* < engram.yaml < explicit env vars.
"""

from __future__ import annotations

import os
import shlex
import sys
from pathlib import Path
from typing import Any, MutableMapping

import yaml

DEFAULT_YAML_CANDIDATES = ("/etc/engram/engram.yaml", "engram.yaml")


def _dig(data: Any, *keys: str) -> Any:
    cur = data
    for key in keys:
        if not isinstance(cur, dict) or key not in cur:
            return None
        cur = cur[key]
    return cur


def _resolve_yaml_path(env: MutableMapping[str, str]) -> Path | None:
    explicit = env.get("ENGRAM_CONFIG", "").strip()
    if explicit:
        p = Path(explicit)
        return p if p.is_file() else None
    for candidate in DEFAULT_YAML_CANDIDATES:
        p = Path(candidate)
        if p.is_file():
            return p
    return None


def _as_env_str(value: Any) -> str | None:
    if value is None:
        return None
    if isinstance(value, bool):
        return "1" if value else "0"
    if isinstance(value, list):
        items = [str(item).strip() for item in value if str(item).strip()]
        return ",".join(items) if items else None
    text = str(value).strip()
    return text if text else None


def resolve_bridge_yaml_values(env: MutableMapping[str, str] | None = None) -> tuple[dict[str, str], Path | None]:
    target = os.environ if env is None else env
    resolved: dict[str, str] = {}

    # 1. Compose topology defaults (ENGRAM_DEFAULT_*)
    for k, v in list(target.items()):
        if k.startswith("ENGRAM_DEFAULT_"):
            dst = k[len("ENGRAM_DEFAULT_") :]
            if dst and v.strip():
                resolved[dst] = v.strip()

    # 2. Structured engram.yaml
    path = _resolve_yaml_path(target)
    if path is not None:
        raw = yaml.safe_load(path.read_text(encoding="utf-8"))
        if isinstance(raw, dict):
            mapping: tuple[tuple[str, tuple[str, ...]], ...] = (
                ("BRIDGE_LOG_LEVEL", ("server", "log_level")),
                ("ENGRAM_ADMIN_TOKEN", ("server", "web", "admin_token")),
                ("BRIDGE_MAX_STREAMS", ("media", "browser_bridge", "max_streams")),
                ("XVFB_RESOLUTION", ("media", "browser_bridge", "xvfb_resolution")),
                ("BROWSER_WINDOW_SIZE", ("media", "browser_bridge", "window_size")),
                ("BROWSER_NO_SANDBOX", ("media", "browser_bridge", "no_sandbox")),
                ("BROWSER_GPU", ("media", "browser_bridge", "gpu")),
                ("BROWSER_CAST_ENCODER", ("media", "browser_bridge", "cast_encoder")),
            )
            for env_key, yaml_keys in mapping:
                rendered = _as_env_str(_dig(raw, *yaml_keys))
                if rendered is not None:
                    resolved[env_key] = rendered

    # 3. Never overwrite explicit non-empty OS env vars
    to_apply = {k: v for k, v in resolved.items() if not target.get(k, "").strip()}
    return to_apply, path


def apply_yaml_config(env: MutableMapping[str, str] | None = None) -> Path | None:
    target = os.environ if env is None else env
    to_apply, path = resolve_bridge_yaml_values(target)
    target.update(to_apply)
    return path


if __name__ == "__main__":
    if "--export-shell" in sys.argv[1:]:
        to_apply, _ = resolve_bridge_yaml_values()
        for key, value in sorted(to_apply.items()):
            print(f"export {key}={shlex.quote(value)}")
