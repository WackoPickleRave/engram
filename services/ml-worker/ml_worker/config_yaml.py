"""Optional YAML config loader for engram-ml-worker.

Reads structured `engram.yaml` (mounted at `/etc/engram/engram.yaml` or via `ENGRAM_CONFIG`)
and populates defaults for unset environment variables. Explicit process env vars always win.
"""

from __future__ import annotations

import os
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
        return "true" if value else "false"
    text = str(value).strip()
    return text if text else None


def apply_yaml_config(env: MutableMapping[str, str] | None = None) -> Path | None:
    """Populate unset env vars from `engram.yaml` and return the loaded path if any."""
    target = os.environ if env is None else env
    path = _resolve_yaml_path(target)
    if path is None:
        return None

    raw = yaml.safe_load(path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        return path

    mapping: tuple[tuple[str, tuple[str, ...]], ...] = (
        ("ENGRAM_LOG_LEVEL", ("server", "log_level")),
        ("ENGRAM_MODELS_DIR", ("voice", "models_dir")),
        ("STT_ENGINE", ("voice", "stt", "engine")),
        ("STT_MODEL", ("voice", "stt", "model")),
        ("STT_QUANTIZATION", ("voice", "stt", "quantization")),
        ("TTS_ENGINE", ("voice", "tts", "engine")),
        ("TTS_VOICE", ("voice", "tts", "voice")),
        ("TTS_SPEAKER", ("voice", "tts", "speaker")),
        ("TTS_SAMPLE_RATE", ("voice", "tts", "sample_rate")),
        ("TTS_SPEED", ("voice", "tts", "speed")),
        ("TTS_SUPERTONIC_STEPS", ("voice", "tts", "steps")),
        ("TTS_NUM_THREADS", ("voice", "tts", "num_threads")),
        ("TTS_SILENCE_THRESHOLD", ("voice", "tts", "silence_trim", "threshold")),
        ("TTS_SILENCE_LEAD_PAD_MS", ("voice", "tts", "silence_trim", "lead_pad_ms")),
        ("TTS_SILENCE_TRAIL_PAD_MS", ("voice", "tts", "silence_trim", "trail_pad_ms")),
        ("TTS_SILENCE_FADE_MS", ("voice", "tts", "silence_trim", "fade_ms")),
        ("VAD_THRESHOLD", ("voice", "vad", "threshold")),
        ("VAD_MIN_SPEECH_MS", ("voice", "vad", "min_speech_ms")),
        ("VAD_SILENCE_END_MS", ("voice", "vad", "silence_end_ms")),
        ("VAD_NO_SPEECH_TIMEOUT_SEC", ("voice", "vad", "no_speech_timeout_sec")),
        ("VAD_MAX_UTTERANCE_SEC", ("voice", "vad", "max_utterance_sec")),
        ("VAD_MAX_SESSIONS", ("voice", "vad", "max_sessions")),
        ("ML_WORKER_SKIP_WARMUP", ("voice", "ml_worker", "skip_warmup")),
    )

    for env_key, yaml_keys in mapping:
        if target.get(env_key, "").strip():
            continue
        rendered = _as_env_str(_dig(raw, *yaml_keys))
        if rendered is not None:
            target[env_key] = rendered

    return path
