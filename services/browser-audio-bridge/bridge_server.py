"""Browser Audio Bridge HTTP & Playwright service.

Streams browser audio captured from PulseAudio `engram_browser.monitor` via FFmpeg
as lossless 48 kHz stereo FLAC at `GET /stream.flac` (default) or 48 kHz stereo MP3
at `GET /stream.mp3` for Music Assistant -> Sendspin playback.
Shares the same browser instance (via CDP proxy on :9222) with playwright-cli.
"""

from __future__ import annotations

import asyncio
import base64
import hmac
import ipaddress
import json
import logging
import math
import os
import re
import shutil
import signal
import socket
import sys
import time
from collections import deque
from collections.abc import Awaitable, Callable, Mapping
from contextlib import suppress
from datetime import datetime, timezone
from pathlib import Path
from typing import Any
from urllib.parse import urlparse

import aiohttp
from aiohttp import WSMsgType, web

from cast_controller import (
    CastManager,
    discover_cast_devices,
    is_valid_hls_filename,
    probe_single_cast_ip,
    validate_rfc1918_ip,
)
from cdp_proxy import create_cdp_proxy_app
from credentials_vault import (
    CredentialFiller,
    create_entry,
    credential_error,
    delete_entry,
    find_credentials,
    list_entries,
    update_entry,
)
from config_yaml import apply_yaml_config

logger = logging.getLogger("browser_audio_bridge")

PulseHealthChecker = Callable[[], Awaitable[tuple[bool, str]]]
PulseSinkInputsChecker = Callable[[], Awaitable[int | None]]

_BLOCKED_HOSTNAMES = frozenset(
    {
        "localhost",
        "localhost.localdomain",
        "ip6-localhost",
        "ip6-loopback",
        "engram-core",
        "browser-audio-bridge",
        "music-assistant",
        "host.docker.internal",
        "metadata.google.internal",
    }
)


def _iso_utc() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


_TITLE_SUFFIX_RE = re.compile(
    r"\s*(?:[-–—|•·]\s*(?:YouTube(?:\s+Music)?|SoundCloud|VK\s*(?:Видео|Video|Музыка|Music)?|Twitch|RuTube|Dailymotion|Spotify|Яндекс\s+Музыка))\s*$",
    re.IGNORECASE,
)


def clean_media_title(title: str, doc_title: str = "") -> str:
    """Prefer MediaSession title; otherwise strip common player suffixes from document.title."""
    t = (title or "").strip()
    if t:
        return t
    raw = (doc_title or "").strip()
    if not raw:
        return ""
    return _TITLE_SUFFIX_RE.sub("", raw).strip()


_VALID_CONTROL_ACTIONS = frozenset({"pause", "resume", "toggle", "next", "previous"})
_VALID_DUCK_MODES = frozenset({"auto", "cast", "pulse"})
_PULSE_DUCK_LOCK = asyncio.Lock()


async def set_pulse_sink_ducking(active: bool, factor: float = 0.20) -> dict[str, Any]:
    """Adjust PulseAudio sink volume for non-pausing ducking without pausing media."""
    try:
        factor_val = float(factor)
    except (TypeError, ValueError, OverflowError):
        factor_val = 0.20
    if not math.isfinite(factor_val):
        factor_val = 0.20
    clamped_factor = max(0.05, min(0.80, factor_val))
    pulse_sink = os.environ.get("PULSE_SINK", "engram_browser").strip() or "engram_browser"
    pct = f"{int(round(clamped_factor * 100))}%" if active else "100%"
    async with _PULSE_DUCK_LOCK:
        pactl_bin = shutil.which("pactl")
        if pactl_bin is None:
            return {
                "ok": False,
                "ducked": False,
                "mode": "pulse",
                "sink": pulse_sink,
                "error": "pactl_not_found",
            }
        proc: asyncio.subprocess.Process | None = None
        try:
            proc = await asyncio.create_subprocess_exec(
                pactl_bin,
                "set-sink-volume",
                pulse_sink,
                pct,
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE,
            )
            _, stderr = await asyncio.wait_for(proc.communicate(), timeout=2.0)
        except asyncio.TimeoutError:
            if proc is not None:
                with suppress(ProcessLookupError):
                    proc.kill()
                with suppress(Exception):
                    await proc.wait()
            return {
                "ok": False,
                "ducked": False,
                "mode": "pulse",
                "sink": pulse_sink,
                "error": "pactl_timeout",
            }
        except Exception as exc:
            return {
                "ok": False,
                "ducked": False,
                "mode": "pulse",
                "sink": pulse_sink,
                "error": str(exc),
            }

        if proc.returncode != 0:
            err = (stderr or b"").decode("utf-8", errors="replace").strip()
            return {
                "ok": False,
                "ducked": False,
                "mode": "pulse",
                "sink": pulse_sink,
                "error": err or f"pactl exited {proc.returncode}",
            }
        return {
            "ok": True,
            "ducked": active,
            "mode": "pulse",
            "sink": pulse_sink,
            "volume": pct,
        }

_INSPECT_PAGE_JS = """() => {
  const ms = (typeof navigator !== 'undefined' && navigator.mediaSession)
    ? navigator.mediaSession
    : null;
  const meta = ms ? ms.metadata : null;
  const msState = (ms && typeof ms.playbackState === 'string') ? ms.playbackState : 'none';
  const msHasMedia = Boolean(
    (meta && (meta.title || meta.artist))
    || msState === 'playing'
    || msState === 'paused'
  );
  const lightEls = Array.from(document.querySelectorAll('video, audio'));
  let hasDomMedia = lightEls.length > 0;
  let domPlaying = lightEls.some(el => !el.paused && !el.ended);
  if (!domPlaying && msState !== 'playing') {
    const stack = [];
    for (const el of document.querySelectorAll('*')) {
      if (el.shadowRoot) stack.push(el.shadowRoot);
    }
    while (stack.length > 0 && !domPlaying) {
      const node = stack.pop();
      if (!node || typeof node.querySelectorAll !== 'function') continue;
      for (const el of node.querySelectorAll('video, audio')) {
        hasDomMedia = true;
        if (!el.paused && !el.ended) {
          domPlaying = true;
          break;
        }
      }
      if (!domPlaying) {
        for (const el of node.querySelectorAll('*')) {
          if (el.shadowRoot) stack.push(el.shadowRoot);
        }
      }
    }
  }
  const hasMedia = hasDomMedia || msHasMedia;
  const playing = domPlaying || msState === 'playing';
  return {
    has_media: hasMedia,
    playing: playing,
    paused: hasMedia ? !playing : null,
    title: (meta && meta.title) ? String(meta.title) : '',
    artist: (meta && meta.artist) ? String(meta.artist) : '',
    doc_title: (typeof document !== 'undefined' && document.title) ? String(document.title) : ''
  };
}"""

_PAUSE_ALL_MEDIA_JS = """() => {
  const queryAllDeep = (root, selector) => {
    const out = [];
    const stack = [root];
    while (stack.length > 0) {
      const node = stack.pop();
      if (!node || typeof node.querySelectorAll !== 'function') continue;
      for (const el of node.querySelectorAll(selector)) {
        out.push(el);
      }
      for (const el of node.querySelectorAll('*')) {
        if (el.shadowRoot) stack.push(el.shadowRoot);
      }
    }
    return out;
  };
  const mp = document.querySelector('#movie_player');
  if (mp && typeof mp.pauseVideo === 'function') {
    try { mp.pauseVideo(); } catch (_) {}
  }
  const els = queryAllDeep(document, 'video, audio');
  for (const el of els) {
    try { el.pause(); } catch (_) {}
  }
  return els.length > 0;
}"""

_RESUME_PRIMARY_MEDIA_JS = """async () => {
  const queryAllDeep = (root, selector) => {
    const out = [];
    const stack = [root];
    while (stack.length > 0) {
      const node = stack.pop();
      if (!node || typeof node.querySelectorAll !== 'function') continue;
      for (const el of node.querySelectorAll(selector)) {
        out.push(el);
      }
      for (const el of node.querySelectorAll('*')) {
        if (el.shadowRoot) stack.push(el.shadowRoot);
      }
    }
    return out;
  };
  const mp = document.querySelector('#movie_player');
  if (mp && typeof mp.playVideo === 'function') {
    try { mp.playVideo(); } catch (_) {}
  }
  const els = queryAllDeep(document, 'video, audio');
  if (els.length === 0) return false;
  const scored = els.slice().sort((a, b) => {
    const aSrc = (a.currentSrc || a.src) ? 1 : 0;
    const bSrc = (b.currentSrc || b.src) ? 1 : 0;
    if (bSrc !== aSrc) return bSrc - aSrc;
    return (b.readyState || 0) - (a.readyState || 0);
  });
  const primary = scored[0];
  if (!primary) return false;
  try {
    await Promise.resolve(primary.play());
    return !primary.paused;
  } catch (_) {
    return false;
  }
}"""

_PAUSE_SELECTORS = (
    "ytmusic-player-bar #play-pause-button",
    "#play-pause-button",
    ".ytp-play-button",
    ".player-controls__btn_pause",
    'button[data-testid="control-button-playpause"]',
    'button[aria-label*="Pause" i]',
    'button[aria-label*="Пауза" i]',
    'button[title*="Pause" i]',
    'button[title*="Пауза" i]',
    'tp-yt-paper-icon-button[aria-label*="Pause" i]',
    'tp-yt-paper-icon-button[aria-label*="Пауза" i]',
    '[role="button"][aria-label*="Pause" i]',
    '[role="button"][aria-label*="Пауза" i]',
)

_PLAY_SELECTORS = (
    "ytmusic-player-bar #play-pause-button",
    "#play-pause-button",
    ".ytp-play-button",
    ".player-controls__btn_play",
    'button[data-testid="control-button-playpause"]',
    'button[aria-label*="Play" i]',
    'button[aria-label*="Воспроизвести" i]',
    'button[title*="Play" i]',
    'button[title*="Воспроизвести" i]',
    'tp-yt-paper-icon-button[aria-label*="Play" i]',
    'tp-yt-paper-icon-button[aria-label*="Воспроизвести" i]',
    '[role="button"][aria-label*="Play" i]',
    '[role="button"][aria-label*="Воспроизвести" i]',
)

_NEXT_SELECTORS = (
    ".ytp-next-button",
    ".skipControl__next",
    '[aria-label*="Next" i]',
    '[title*="Следующий" i]',
)

_PREV_SELECTORS = (
    ".ytp-prev-button",
    ".skipControl__previous",
    '[aria-label*="Previous" i]',
    '[title*="Предыдущий" i]',
)

_CLICK_FIRST_SELECTOR_JS = """(selectors) => {
  const queryAllDeep = (root, selector) => {
    const out = [];
    const stack = [root];
    while (stack.length > 0) {
      const node = stack.pop();
      if (!node || typeof node.querySelectorAll !== 'function') continue;
      for (const el of node.querySelectorAll(selector)) {
        out.push(el);
      }
      for (const el of node.querySelectorAll('*')) {
        if (el.shadowRoot) stack.push(el.shadowRoot);
      }
    }
    return out;
  };
  for (const sel of selectors) {
    const els = queryAllDeep(document, sel);
    for (const el of els) {
      if (el.tagName === 'DIV' && el.getAttribute('role') !== 'button') continue;
      if (el.getAttribute('aria-label') === 'YouTube Video Player') continue;
      el.click();
      return true;
    }
  }
  return false;
}"""


def validate_target_url(url: str) -> tuple[bool, str]:
    """Allow only public/LAN http(s) URLs; block file://, loopback, link-local, and internal admin hosts."""
    raw = (url or "").strip()
    parsed = urlparse(raw)
    if parsed.scheme not in {"http", "https"}:
        return False, "URL must use http:// or https:// scheme"

    hostname = (parsed.hostname or "").strip().lower().rstrip(".")
    if not hostname:
        return False, "URL must include a valid hostname"

    if (
        hostname in _BLOCKED_HOSTNAMES
        or hostname.endswith(".localhost")
        or hostname.endswith(".internal")
    ):
        return False, f"Access to internal or loopback host '{hostname}' is blocked"

    try:
        ip = ipaddress.ip_address(hostname)
    except ValueError:
        return True, "ok"

    # Unwrap IPv4-mapped IPv6 addresses (e.g. ::ffff:127.0.0.1)
    if isinstance(ip, ipaddress.IPv6Address) and ip.ipv4_mapped is not None:
        ip = ip.ipv4_mapped

    if ip.is_loopback or ip.is_link_local or ip.is_unspecified or ip.is_multicast:
        return False, f"Access to restricted IP address '{hostname}' is blocked"

    return True, "ok"


async def default_pulse_health_checker() -> tuple[bool, str]:
    """Verify live PulseAudio unix socket and presence of `<PULSE_SINK>.monitor`."""
    pulse_sink = os.environ.get("PULSE_SINK", "engram_browser")
    monitor_source = f"{pulse_sink}.monitor"
    pulse_server = os.environ.get("PULSE_SERVER", "")

    if pulse_server.startswith("unix:"):
        sock_path = pulse_server[len("unix:") :]
    else:
        xdg = os.environ.get("XDG_RUNTIME_DIR", "/tmp/pulse-engram")
        sock_path = os.path.join(xdg, "native")

    if not os.path.exists(sock_path):
        return False, f"PulseAudio socket missing: {sock_path}"

    pactl_bin = shutil.which("pactl")
    if pactl_bin is None:
        return False, "pactl binary not installed"

    try:
        proc = await asyncio.create_subprocess_exec(
            pactl_bin,
            "list",
            "short",
            "sources",
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        stdout, stderr = await asyncio.wait_for(proc.communicate(), timeout=3.0)
    except Exception as exc:
        return False, f"pactl check failed: {exc}"

    if proc.returncode != 0:
        err = stderr.decode("utf-8", errors="replace").strip()
        return False, f"pactl returned {proc.returncode}: {err}"

    sources_text = stdout.decode("utf-8", errors="replace")
    if monitor_source not in sources_text:
        return False, f"PulseAudio monitor source '{monitor_source}' not found"

    return True, f"{monitor_source} active"


def parse_active_pulse_sink_inputs(
    sinks_short_output: str,
    sink_inputs_output: str,
    target_sink: str = "engram_browser",
) -> int:
    """Count non-corked PulseAudio sink-inputs routed to `target_sink`."""
    target_sink_idx: str | None = None
    for line in (sinks_short_output or "").splitlines():
        parts = line.strip().split("\t")
        if len(parts) < 2:
            parts = line.strip().split()
        if len(parts) >= 2 and parts[1].strip() == target_sink:
            target_sink_idx = parts[0].strip()
            break

    if target_sink_idx is None:
        return 0

    active_count = 0
    blocks = re.split(r"(?m)^Sink Input #\d+\s*$", sink_inputs_output or "")
    for block in blocks[1:]:
        sink_match = re.search(r"(?mi)^\s*Sink:\s*(\S+)", block)
        if sink_match is None or sink_match.group(1).strip() != target_sink_idx:
            continue
        corked_match = re.search(r"(?mi)^\s*Corked:\s*(\S+)", block)
        if corked_match is not None and corked_match.group(1).strip().lower() == "yes":
            continue
        active_count += 1
    return active_count


async def default_pulse_sink_inputs_checker() -> int | None:
    """Return active (non-corked) PulseAudio sink-input count for `PULSE_SINK`, or None on probe error."""
    pulse_sink = os.environ.get("PULSE_SINK", "engram_browser")
    pactl_bin = shutil.which("pactl")
    if pactl_bin is None:
        return None

    async def _run_pactl(*args: str) -> str | None:
        try:
            proc = await asyncio.create_subprocess_exec(
                pactl_bin,
                *args,
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE,
            )
            stdout, _ = await asyncio.wait_for(proc.communicate(), timeout=2.0)
        except Exception:
            return None
        if proc.returncode != 0:
            return None
        return stdout.decode("utf-8", errors="replace")

    sinks_out, inputs_out = await asyncio.gather(
        _run_pactl("list", "short", "sinks"),
        _run_pactl("list", "sink-inputs"),
    )
    if sinks_out is None or inputs_out is None:
        return None
    return parse_active_pulse_sink_inputs(sinks_out, inputs_out, target_sink=pulse_sink)


_ENGINE_SPECS: tuple[tuple[str, str, tuple[str, ...]], ...] = (
    ("chromium", "Chromium", ("CHROMIUM_BIN", "/usr/bin/chromium", "/usr/bin/chromium-browser")),
    ("brave", "Brave", ("BRAVE_BIN", "/usr/bin/brave-browser", "/usr/bin/brave")),
    ("chrome", "Google Chrome", ("CHROME_BIN", "/usr/bin/google-chrome", "/usr/bin/google-chrome-stable")),
)
_VALID_ENGINES = frozenset(spec[0] for spec in _ENGINE_SPECS)


def _resolve_engine_binary(
    engine_id: str,
    candidates: tuple[str, ...],
    overrides: dict[str, str | None] | None = None,
) -> str | None:
    if overrides is not None and engine_id in overrides:
        val = overrides[engine_id]
        return val if val and os.path.isfile(val) and os.access(val, os.X_OK) else None
    for item in candidates:
        path = os.environ.get(item, "").strip() if item.isupper() else item
        if path and os.path.isfile(path) and os.access(path, os.X_OK):
            return path
    return None


def discover_engines(overrides: dict[str, str | None] | None = None) -> list[dict[str, Any]]:
    """Discover installed Chromium-based browser engines."""
    result: list[dict[str, Any]] = []
    for engine_id, name, candidates in _ENGINE_SPECS:
        binary = _resolve_engine_binary(engine_id, candidates, overrides=overrides)
        result.append(
            {
                "id": engine_id,
                "name": name,
                "installed": binary is not None,
                "binary": binary,
            }
        )
    return result


async def _check_tcp_port(host: str, port: int, timeout: float = 0.5) -> bool:
    try:
        _, writer = await asyncio.wait_for(asyncio.open_connection(host, port), timeout=timeout)
        writer.close()
        with suppress(Exception):
            await writer.wait_closed()
        return True
    except Exception:
        return False


_GPU_DISABLED_VALUES = frozenset({"disabled", "0", "false", "off"})

_CHROMIUM_GPU_FLAGS: tuple[str, ...] = (
    "--ignore-gpu-blocklist",
    "--enable-gpu-rasterization",
    "--enable-zero-copy",
    "--use-gl=angle",
    "--use-angle=gl",
    "--enable-features=AcceleratedVideoDecodeLinuxGL,AcceleratedVideoDecodeLinuxZeroCopyGL,AcceleratedVideoEncoder,VaapiVideoDecoder,VaapiVideoEncoder,VaapiIgnoreDriverChecks,CanvasOopRasterization",
)


def detect_render_node() -> str | None:
    """Return a readable+writable DRM render node path when GPU and X11 DRI3 are enabled, else None."""
    if os.environ.get("BROWSER_GPU", "auto").strip().lower() in _GPU_DISABLED_VALUES:
        return None
    if os.environ.get("CHROMIUM_DRI3_ENABLED", "").strip().lower() in _GPU_DISABLED_VALUES:
        return None
    preferred = os.environ.get("BROWSER_RENDER_NODE", "").strip()
    if preferred and os.access(preferred, os.R_OK | os.W_OK):
        return preferred
    default_node = "/dev/dri/renderD128"
    if os.access(default_node, os.R_OK | os.W_OK):
        return default_node
    dri_dir = Path("/dev/dri")
    if dri_dir.is_dir():
        for candidate in sorted(dri_dir.glob("renderD*")):
            cand_str = str(candidate)
            if os.access(cand_str, os.R_OK | os.W_OK):
                return cand_str
    return None


async def _check_cdp_ready(internal_port: int, timeout: float = 1.0) -> bool:
    url = f"http://127.0.0.1:{internal_port}/json/version"
    try:
        async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=timeout)) as sess:
            async with sess.get(url) as resp:
                return resp.status == 200
    except Exception:
        return False


async def _fetch_cdp_pages(internal_port: int, timeout: float = 0.8) -> list[dict[str, Any]] | None:
    url = f"http://127.0.0.1:{internal_port}/json/list"
    try:
        async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=timeout)) as sess:
            async with sess.get(url) as resp:
                if resp.status != 200:
                    return None
                data = await resp.json(content_type=None)
                if not isinstance(data, list):
                    return None
                return [
                    item for item in data if isinstance(item, dict) and item.get("type") == "page"
                ]
    except Exception:
        return None


class BrowserSessionManager:
    """Manages browser engine lifecycle, persistent profiles, and Playwright CDP sessions."""

    def __init__(
        self,
        *,
        max_streams: int | None = None,
        pulse_checker: PulseHealthChecker | None = None,
        pulse_sink_inputs_checker: PulseSinkInputsChecker | None = None,
        profiles_dir: str | Path | None = None,
        engine_binaries: dict[str, str | None] | None = None,
        auto_start_browser: bool | None = None,
    ) -> None:
        self._playwright: Any | None = None
        self._browser: Any | None = None
        self._owns_browser: bool = True
        self._owns_context: bool = True
        self._context: Any | None = None
        self._page: Any | None = None
        self._cdp_playwright: Any | None = None
        self._cdp_browser: Any | None = None
        self._active_url: str = ""
        self._label: str = ""
        self._started_at: str | None = None
        self._active_streams: int = 0
        self._last_stream_ended_at: float | None = None
        self._max_streams: int = max(
            1,
            max_streams
            if max_streams is not None
            else int(os.environ.get("BRIDGE_MAX_STREAMS", "2")),
        )
        self._pulse_checker: PulseHealthChecker = pulse_checker or default_pulse_health_checker
        self._pulse_sink_inputs_checker: PulseSinkInputsChecker = (
            pulse_sink_inputs_checker or default_pulse_sink_inputs_checker
        )
        self._lock = asyncio.Lock()
        self._engine_lock = asyncio.Lock()
        self._cdp_lock = asyncio.Lock()
        self._profiles_dir = Path(
            profiles_dir
            if profiles_dir is not None
            else os.environ.get("BROWSER_PROFILES_DIR", "/var/lib/engram/browser-profiles")
        )
        self._engine_binaries = engine_binaries
        self._auto_start_browser = (
            auto_start_browser
            if auto_start_browser is not None
            else os.environ.get("BROWSER_AUTO_START", "0").strip().lower() in {"1", "true", "yes"}
        )
        self._active_engine: str | None = None
        self._browser_proc: asyncio.subprocess.Process | None = None
        self._browser_stderr_task: asyncio.Task[None] | None = None
        self._browser_stderr_tail: deque[str] = deque(maxlen=32)
        self._switching: bool = False

    @property
    def auto_start_browser(self) -> bool:
        return self._auto_start_browser

    def _state_file(self) -> Path:
        return self._profiles_dir / "state.json"

    def _load_saved_engine(self) -> str | None:
        path = self._state_file()
        if not path.is_file():
            return None
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
            engine = str(data.get("active_engine") or "").strip().lower()
            return engine if engine in _VALID_ENGINES else None
        except Exception as exc:
            logger.warning("Failed to read browser state %s: %s", path, exc)
            return None

    def _save_engine_state(self, engine_id: str) -> None:
        self._profiles_dir.mkdir(parents=True, exist_ok=True)
        with suppress(OSError):
            os.chmod(self._profiles_dir, 0o700)
        tmp_path = self._profiles_dir / f".state.{os.getpid()}.tmp"
        payload = json.dumps(
            {"active_engine": engine_id, "updated_at": _iso_utc()},
            indent=2,
        )
        tmp_path.write_text(payload + "\n", encoding="utf-8")
        os.replace(tmp_path, self._state_file())

    def _ensure_profile_dir(self, engine_id: str) -> Path:
        self._profiles_dir.mkdir(parents=True, exist_ok=True)
        with suppress(OSError):
            os.chmod(self._profiles_dir, 0o700)
        pdir = self._profiles_dir / engine_id
        pdir.mkdir(parents=True, exist_ok=True)
        os.chmod(pdir, 0o700)
        for lock_name in ("SingletonLock", "SingletonCookie", "SingletonSocket"):
            lock_path = pdir / lock_name
            if lock_path.exists() or lock_path.is_symlink():
                with suppress(OSError):
                    lock_path.unlink()
        return pdir

    def available_engines(self) -> list[dict[str, Any]]:
        return discover_engines(overrides=self._engine_binaries)

    def _resolve_initial_engine(self) -> str | None:
        engines = self.available_engines()
        installed = {e["id"]: e for e in engines if e["installed"]}
        saved = self._load_saved_engine()
        if saved and saved in installed:
            return saved
        for e in engines:
            if e["installed"]:
                return str(e["id"])
        return None

    async def ensure_browser_started(self) -> None:
        if not self._auto_start_browser:
            return
        async with self._engine_lock:
            if self._browser_proc is not None and self._browser_proc.returncode is None:
                return
            engine_id = self._resolve_initial_engine()
            if engine_id is None:
                logger.warning("No supported browser binary found; skipping auto-start")
                return
            await self._launch_engine_unlocked(engine_id, persist=True)

    async def shutdown(self) -> None:
        async with self._engine_lock:
            await self._stop_browser_proc_unlocked()

    async def _stop_browser_proc_unlocked(self) -> None:
        async with self._lock:
            await self._close_unlocked()
        if self._browser_proc is not None:
            proc = self._browser_proc
            self._browser_proc = None
            if proc.returncode is None:
                pid = proc.pid
                try:
                    os.killpg(pid, signal.SIGTERM)
                except (ProcessLookupError, PermissionError):
                    with suppress(ProcessLookupError):
                        proc.send_signal(signal.SIGTERM)
                try:
                    await asyncio.wait_for(proc.wait(), timeout=5.0)
                except asyncio.TimeoutError:
                    try:
                        os.killpg(pid, signal.SIGKILL)
                    except (ProcessLookupError, PermissionError):
                        with suppress(ProcessLookupError):
                            proc.kill()
                    with suppress(Exception):
                        await proc.wait()
        if self._browser_stderr_task is not None:
            task = self._browser_stderr_task
            self._browser_stderr_task = None
            task.cancel()
            with suppress(asyncio.CancelledError, Exception):
                await task

    async def _launch_engine_unlocked(self, engine_id: str, *, persist: bool) -> None:
        engines = {e["id"]: e for e in self.available_engines()}
        info = engines.get(engine_id)
        if info is None or not info["installed"] or not info["binary"]:
            raise ValueError(f"Browser engine '{engine_id}' is not installed")

        binary = str(info["binary"])
        profile_dir = self._ensure_profile_dir(engine_id)
        internal_port = int(os.environ.get("BROWSER_CDP_INTERNAL_PORT", "9223"))
        window_size = os.environ.get("BROWSER_WINDOW_SIZE", "1920,1080")
        no_sandbox = os.environ.get("BROWSER_NO_SANDBOX", "0").strip().lower() in {
            "1",
            "true",
            "yes",
        }

        render_node = detect_render_node()
        gpu_enabled = render_node is not None

        cmd = [
            binary,
            *(["--no-sandbox"] if no_sandbox else []),
            "--ozone-platform=x11",
            "--no-first-run",
            "--no-default-browser-check",
            "--password-store=basic",
            "--autoplay-policy=no-user-gesture-required",
            "--disable-background-timer-throttling",
            "--disable-renderer-backgrounding",
            "--remote-debugging-address=127.0.0.1",
            f"--remote-debugging-port={internal_port}",
            "--remote-allow-origins=*",
            f"--user-data-dir={profile_dir}",
            f"--window-size={window_size}",
            "--window-position=0,0",
            "--start-maximized",
            *(_CHROMIUM_GPU_FLAGS if gpu_enabled else ()),
            "about:blank",
        ]
        env = os.environ.copy()
        env.setdefault("DISPLAY", ":99")
        env.setdefault("PULSE_SINK", "engram_browser")
        env["DBUS_SESSION_BUS_ADDRESS"] = "disabled:"
        env["NO_AT_BRIDGE"] = "1"
        env.pop("WAYLAND_DISPLAY", None)
        env.pop("WAYLAND_SOCKET", None)
        env["XDG_SESSION_TYPE"] = "x11"
        env["OZONE_PLATFORM"] = "x11"
        os.environ["BROWSER_CDP_URL"] = f"http://127.0.0.1:{internal_port}"

        logger.info(
            "Launching browser engine '%s' (%s) with profile %s (gpu=%s, render_node=%s)",
            engine_id,
            binary,
            profile_dir,
            gpu_enabled,
            render_node or "none",
        )
        self._browser_stderr_tail.clear()
        proc = await asyncio.create_subprocess_exec(
            *cmd,
            env=env,
            stdout=asyncio.subprocess.DEVNULL,
            stderr=asyncio.subprocess.PIPE,
            start_new_session=True,
        )
        self._browser_proc = proc
        self._browser_stderr_task = asyncio.create_task(
            _drain_stderr(
                proc.stderr,
                self._browser_stderr_tail,
                label=f"browser-{engine_id}",
                log_warnings=False,
            ),
            name=f"browser-{engine_id}-stderr",
        )

        ready = False
        for _ in range(75):
            if proc.returncode is not None:
                if self._browser_stderr_task is not None:
                    with suppress(Exception):
                        await asyncio.wait_for(self._browser_stderr_task, timeout=1.0)
                err_text = "; ".join(self._browser_stderr_tail)[-400:]
                await self._stop_browser_proc_unlocked()
                raise RuntimeError(
                    f"Browser '{engine_id}' exited early (code={proc.returncode}): {err_text}"
                )
            if await _check_cdp_ready(internal_port, timeout=0.5):
                ready = True
                break
            await asyncio.sleep(0.2)

        if not ready:
            err_text = "; ".join(self._browser_stderr_tail)[-400:]
            await self._stop_browser_proc_unlocked()
            detail = f": {err_text}" if err_text else ""
            raise RuntimeError(
                f"Browser '{engine_id}' CDP at 127.0.0.1:{internal_port} not ready within 15s{detail}"
            )

        self._active_engine = engine_id
        if persist:
            self._save_engine_state(engine_id)

    async def select_engine(self, engine_id: str) -> dict[str, Any]:
        target = (engine_id or "").strip().lower()
        if target not in _VALID_ENGINES:
            raise ValueError(f"Unsupported browser engine '{engine_id}'")
        engines = {e["id"]: e for e in self.available_engines()}
        if not engines[target]["installed"]:
            raise ValueError(f"Browser engine '{target}' is not installed")

        async with self._engine_lock:
            self._switching = True
            try:
                await self._stop_browser_proc_unlocked()
                await self._launch_engine_unlocked(target, persist=True)
            finally:
                self._switching = False
        return await self.browser_status()

    async def restart_browser(self) -> dict[str, Any]:
        async with self._engine_lock:
            self._switching = True
            try:
                target = self._active_engine or self._resolve_initial_engine()
                if target is None:
                    raise RuntimeError("No installed browser engine available to restart")
                await self._stop_browser_proc_unlocked()
                await self._launch_engine_unlocked(target, persist=True)
            finally:
                self._switching = False
        return await self.browser_status()

    async def browser_status(self) -> dict[str, Any]:
        internal_port = int(os.environ.get("BROWSER_CDP_INTERNAL_PORT", "9223"))
        vnc_port = int(os.environ.get("BROWSER_VNC_PORT", "5900"))
        cdp_ready, vnc_ready = await asyncio.gather(
            _check_cdp_ready(internal_port, timeout=0.8),
            _check_tcp_port("127.0.0.1", vnc_port, timeout=0.5),
        )
        current_url = self._active_url
        tab_count = 0
        if cdp_ready and not self._switching:
            pages = await _fetch_cdp_pages(internal_port, timeout=0.8)
            if pages is not None:
                tab_count = len(pages)
                for item in pages:
                    url = str(item.get("url") or "").strip()
                    if url and url != "about:blank":
                        current_url = url
                        break
                else:
                    if pages and not current_url:
                        url = str(pages[0].get("url") or "").strip()
                        if url:
                            current_url = url
        active_engine = self._active_engine or self._load_saved_engine()
        render_node = detect_render_node()
        return {
            "active_engine": active_engine,
            "available_engines": self.available_engines(),
            "cdp_ready": cdp_ready,
            "vnc_ready": vnc_ready,
            "current_url": current_url,
            "tab_count": tab_count,
            "switching": self._switching,
            "gpu_enabled": render_node is not None,
            "render_node": render_node,
        }

    @property
    def active_streams(self) -> int:
        return self._active_streams

    @property
    def max_streams(self) -> int:
        return self._max_streams

    def try_acquire_stream(self) -> bool:
        if self._active_streams >= self._max_streams:
            return False
        self._active_streams += 1
        return True

    def release_stream(self) -> None:
        prev = self._active_streams
        self._active_streams = max(0, self._active_streams - 1)
        if prev > 0 and self._active_streams == 0:
            self._last_stream_ended_at = time.monotonic()

    async def check_pulse_health(self) -> tuple[bool, str]:
        return await self._pulse_checker()

    async def count_active_pulse_sink_inputs(self) -> int | None:
        try:
            return await self._pulse_sink_inputs_checker()
        except Exception as exc:
            logger.debug("PulseAudio sink-inputs probe failed: %s", exc)
            return None

    def status_dict(self) -> dict[str, Any]:
        last_stream_ended_age_sec: float | None = None
        if self._active_streams == 0 and self._last_stream_ended_at is not None:
            last_stream_ended_age_sec = round(
                max(0.0, time.monotonic() - self._last_stream_ended_at), 3
            )
        return {
            "status": "ok",
            "pulse_sink": os.environ.get("PULSE_SINK", "engram_browser"),
            "pulse_server": os.environ.get("PULSE_SERVER", ""),
            "cdp_url": os.environ.get("BROWSER_CDP_URL", ""),
            "browser_open": self._page is not None,
            "active_url": self._active_url,
            "label": self._label,
            "started_at": self._started_at,
            "streaming": self._active_streams > 0,
            "active_streams": self._active_streams,
            "last_stream_ended_age_sec": last_stream_ended_age_sec,
            "max_streams": self._max_streams,
            "ffmpeg_available": shutil.which("ffmpeg") is not None,
        }

    async def open_url(self, url: str, *, label: str = "") -> dict[str, Any]:
        ok, err = validate_target_url(url)
        if not ok:
            raise ValueError(err)

        cdp_url = os.environ.get("BROWSER_CDP_URL", "").strip()
        if not cdp_url or (self._auto_start_browser and (self._browser_proc is None or self._browser_proc.returncode is not None)):
            await self.ensure_browser_started()
            cdp_url = os.environ.get("BROWSER_CDP_URL", "").strip()

        if not cdp_url:
            raise RuntimeError("Shared RDP browser CDP is not available (BROWSER_CDP_URL is empty)")

        async with self._lock:
            await self._close_unlocked()
            from playwright.async_api import async_playwright

            try:
                self._playwright = await async_playwright().start()
                try:
                    self._browser = await self._playwright.chromium.connect_over_cdp(cdp_url)
                except Exception as exc:
                    raise RuntimeError(f"Shared RDP browser CDP unavailable at {cdp_url}: {exc}") from exc
                self._owns_browser = False
                self._preserve_interactive_dialogs(self._browser)
                contexts = getattr(self._browser, "contexts", None) or []
                if contexts:
                    self._context = contexts[0]
                    self._owns_context = False
                else:
                    self._context = await self._browser.new_context(
                        viewport={"width": 1920, "height": 1080},
                        locale="ru-RU",
                    )
                    self._owns_context = True
                    self._preserve_interactive_dialogs(self._browser)

                open_pages = [
                    p
                    for p in (getattr(self._context, "pages", None) or [])
                    if not (callable(getattr(p, "is_closed", None)) and p.is_closed())
                ]
                if len(open_pages) == 1 and str(getattr(open_pages[0], "url", "") or "") == "about:blank":
                    self._page = open_pages[0]
                else:
                    self._page = await self._context.new_page()

                await self._page.goto(url, wait_until="domcontentloaded", timeout=30000)
                bring_to_front = getattr(self._page, "bring_to_front", None)
                if callable(bring_to_front):
                    await bring_to_front()
                self._active_url = url
                self._label = label or url
                self._started_at = _iso_utc()
                logger.info("Opened browser audio session: %s", url)
                return self.status_dict()
            except Exception:
                await self._close_unlocked()
                raise

    @staticmethod
    def _preserve_interactive_dialogs(browser: Any) -> None:
        """Register a no-op 'dialog' listener on each BrowserContext so Playwright
        leaves native alert/confirm/prompt dialogs open for the interactive noVNC user
        instead of auto-dismissing them with false.
        """
        for ctx in getattr(browser, "contexts", None) or []:
            if getattr(ctx, "_engram_dialog_passthrough", False):
                continue
            on_fn = getattr(ctx, "on", None)
            if callable(on_fn):
                with suppress(Exception):
                    on_fn("dialog", lambda _dialog: None)
                    setattr(ctx, "_engram_dialog_passthrough", True)

    async def _get_cdp_browser(self) -> Any | None:
        async with self._cdp_lock:
            if self._browser is not None:
                is_conn = getattr(self._browser, "is_connected", None)
                if not callable(is_conn) or is_conn():
                    self._preserve_interactive_dialogs(self._browser)
                    return self._browser
            if self._cdp_browser is not None:
                is_conn = getattr(self._cdp_browser, "is_connected", None)
                if not callable(is_conn) or is_conn():
                    self._preserve_interactive_dialogs(self._cdp_browser)
                    return self._cdp_browser
                with suppress(Exception):
                    await self._cdp_browser.close()
                self._cdp_browser = None
            cdp_url = os.environ.get("BROWSER_CDP_URL", "").strip()
            if not cdp_url:
                return None
            from playwright.async_api import async_playwright

            if self._cdp_playwright is None:
                self._cdp_playwright = await async_playwright().start()
            self._cdp_browser = await self._cdp_playwright.chromium.connect_over_cdp(cdp_url)
            self._preserve_interactive_dialogs(self._cdp_browser)
            return self._cdp_browser

    async def _collect_pages(self) -> list[Any]:
        pages: list[Any] = []
        seen_ids: set[int] = set()
        browser = await self._get_cdp_browser()
        if browser is not None:
            for ctx in getattr(browser, "contexts", []) or []:
                for page in getattr(ctx, "pages", []) or []:
                    is_closed = getattr(page, "is_closed", None)
                    if callable(is_closed) and is_closed():
                        continue
                    pid = id(page)
                    if pid not in seen_ids:
                        seen_ids.add(pid)
                        pages.append(page)
        if self._page is not None:
            is_closed = getattr(self._page, "is_closed", None)
            if not (callable(is_closed) and is_closed()):
                pid = id(self._page)
                if pid not in seen_ids:
                    pages.append(self._page)
        return pages

    @staticmethod
    def _page_frames(page: Any) -> list[Any]:
        frames_attr = getattr(page, "frames", None)
        if not isinstance(frames_attr, (list, tuple)):
            return [page]
        main_frame = getattr(page, "main_frame", None)
        targets: list[Any] = [page]
        seen = {id(page)}
        if main_frame is not None:
            seen.add(id(main_frame))
        for frame in frames_attr:
            if frame is None or id(frame) in seen:
                continue
            is_detached = getattr(frame, "is_detached", None)
            if callable(is_detached):
                with suppress(Exception):
                    if is_detached():
                        continue
            seen.add(id(frame))
            targets.append(frame)
        return targets

    async def _inspect_page(self, page: Any) -> dict[str, Any]:
        url = str(getattr(page, "url", "") or "")
        frame_infos: list[dict[str, Any]] = []
        for target in self._page_frames(page):
            try:
                info = await asyncio.wait_for(target.evaluate(_INSPECT_PAGE_JS), timeout=0.6)
                frame_infos.append(info if isinstance(info, dict) else {})
            except Exception:
                frame_infos.append({})

        top_info = frame_infos[0] if frame_infos else {}
        title = clean_media_title(
            str(top_info.get("title") or ""),
            str(top_info.get("doc_title") or ""),
        )
        artist = str(top_info.get("artist") or "").strip()
        has_media = any(bool(i.get("has_media", False)) for i in frame_infos)
        playing = any(bool(i.get("playing", False)) for i in frame_infos)
        paused = (not playing) if has_media else None

        media_infos = [i for i in frame_infos if i.get("playing")] + [
            i for i in frame_infos if i.get("has_media") and not i.get("playing")
        ]
        if not title:
            for mi in media_infos:
                cand = clean_media_title(
                    str(mi.get("title") or ""),
                    str(mi.get("doc_title") or ""),
                )
                if cand:
                    title = cand
                    break
        if not artist:
            for mi in media_infos:
                cand = str(mi.get("artist") or "").strip()
                if cand:
                    artist = cand
                    break

        return {
            "page": page,
            "url": url,
            "has_media": has_media,
            "playing": playing,
            "paused": paused,
            "title": title,
            "artist": artist,
        }

    async def _select_active_tab(self) -> tuple[dict[str, Any] | None, list[dict[str, Any]]]:
        pages = await self._collect_pages()
        if not pages:
            return None, []
        inspected = [await self._inspect_page(p) for p in pages]
        # Priority 1: actively playing (<video>/<audio> with !paused && !ended)
        for item in reversed(inspected):
            if item["playing"]:
                return item, inspected
        # Priority 2: any <video>/<audio> element
        for item in reversed(inspected):
            if item["has_media"]:
                return item, inspected
        # Priority 3: latest non-about:blank page
        for item in reversed(inspected):
            url = item["url"]
            if url and url != "about:blank":
                return item, inspected
        return inspected[-1], inspected

    async def status_with_media(self) -> dict[str, Any]:
        st = self.status_dict()
        has_media = False
        media_paused: bool | None = None
        media_title = ""
        media_artist = ""
        active_url = st.get("active_url", "")

        async def _inspect_active_tab() -> dict[str, Any] | None:
            try:
                active, _ = await asyncio.wait_for(self._select_active_tab(), timeout=2.5)
                return active
            except Exception as exc:
                logger.debug("Media inspection in /status failed: %s", exc)
                return None

        active, pulse_active_sink_inputs = await asyncio.gather(
            _inspect_active_tab(),
            self.count_active_pulse_sink_inputs(),
        )
        if active is not None:
            has_media = active["has_media"]
            media_paused = active["paused"]
            media_title = active["title"]
            media_artist = active["artist"]
            if active["url"] and active["url"] != "about:blank":
                active_url = active["url"]
            st["browser_open"] = True
        dom_playing = has_media and (media_paused is False)
        if pulse_active_sink_inputs is not None:
            audio_active: bool | None = (pulse_active_sink_inputs > 0) or dom_playing
        elif dom_playing:
            audio_active = True
        elif has_media and (media_paused is True):
            audio_active = False
        else:
            audio_active = None

        st["has_media"] = has_media
        st["media_paused"] = media_paused
        st["media_title"] = media_title
        st["media_artist"] = media_artist
        st["active_url"] = active_url
        st["pulse_active_sink_inputs"] = pulse_active_sink_inputs
        st["audio_active"] = audio_active
        return st

    async def control_media(self, action: str) -> dict[str, Any]:
        act = (action or "").strip().lower()
        if act not in _VALID_CONTROL_ACTIONS:
            raise ValueError(f"Unsupported control action '{action}'")

        async def _run() -> dict[str, Any]:
            active, all_tabs = await self._select_active_tab()
            if active is None:
                return {
                    "ok": False,
                    "action": act,
                    "paused": None,
                    "title": "",
                    "artist": "",
                    "error": "No active browser tab",
                }

            effective_act = act
            if effective_act == "toggle":
                any_playing = any(t["playing"] for t in all_tabs)
                effective_act = "pause" if any_playing else "resume"

            ok = False
            if effective_act == "pause":
                # Pause the tab displayed in the player first, then any other playing tabs.
                targets: list[Any] = [active["page"]]
                for t in all_tabs:
                    if t["page"] is not active["page"] and (t["playing"] or t["has_media"]):
                        targets.append(t["page"])
                active_clicked = False
                for p in targets:
                    clicked = await self._pause_page_with_fallbacks(p)
                    if clicked and p is active["page"]:
                        active_clicked = True
            elif effective_act == "resume":
                page = active["page"]
                frames = self._page_frames(page)
                bring_to_front = getattr(page, "bring_to_front", None)
                if callable(bring_to_front):
                    with suppress(Exception):
                        await bring_to_front()
                for target in frames:
                    with suppress(Exception):
                        await target.evaluate(_RESUME_PRIMARY_MEDIA_JS)
                await asyncio.sleep(0.12)
                st = await self._inspect_page(page)
                if st["has_media"] and st["paused"] is not False:
                    for target in frames:
                        with suppress(Exception):
                            if await target.evaluate(
                                _CLICK_FIRST_SELECTOR_JS, list(_PLAY_SELECTORS)
                            ):
                                break
                    await asyncio.sleep(0.12)
                    st = await self._inspect_page(page)
                if st["has_media"] and st["paused"] is True:
                    kb = getattr(page, "keyboard", None)
                    if kb is not None:
                        with suppress(Exception):
                            await kb.press("MediaPlayPause")
                        await asyncio.sleep(0.12)
                        st = await self._inspect_page(page)
                if st["has_media"] and st["paused"] is not False:
                    host = (urlparse(active.get("url") or "").hostname or "").lower()
                    key = "k" if (host == "youtube.com" or host.endswith(".youtube.com")) else "Space"
                    kb = getattr(page, "keyboard", None)
                    if kb is not None:
                        with suppress(Exception):
                            await kb.press(key)
                        await asyncio.sleep(0.12)
            elif effective_act in {"next", "previous"}:
                selectors = list(_NEXT_SELECTORS if effective_act == "next" else _PREV_SELECTORS)
                with suppress(Exception):
                    ok = bool(await active["page"].evaluate(_CLICK_FIRST_SELECTOR_JS, selectors))
                if not ok:
                    key_combo = "Shift+N" if effective_act == "next" else "Shift+P"
                    kb = getattr(active["page"], "keyboard", None)
                    if kb is not None:
                        with suppress(Exception):
                            await kb.press(key_combo)
                            ok = True

            refreshed = await self._inspect_page(active["page"])
            if effective_act == "pause":
                ok = bool(
                    (refreshed["has_media"] and refreshed["paused"] is True)
                    or (not refreshed["has_media"] and active_clicked)
                )
            elif effective_act == "resume":
                ok = bool(refreshed["has_media"] and refreshed["paused"] is False)
            return {
                "ok": ok,
                "action": act,
                "paused": refreshed["paused"],
                "title": refreshed["title"],
                "artist": refreshed["artist"],
            }

        return await asyncio.wait_for(_run(), timeout=3.5)

    async def _pause_page_with_fallbacks(self, page: Any) -> bool:
        """Pause media in `page` (and its iframes) via JS, UI pause selectors, and media keys.

        Returns True when a pause UI selector was clicked.
        """
        frames = self._page_frames(page)
        for target in frames:
            with suppress(Exception):
                await target.evaluate(_PAUSE_ALL_MEDIA_JS)
        st = await self._inspect_page(page)
        if st["has_media"] and st["paused"] is False:
            await asyncio.sleep(0.1)
            st = await self._inspect_page(page)
        need_fallback = (st["has_media"] and st["paused"] is False) or (
            not st["has_media"]
            and bool(st.get("url"))
            and st.get("url") != "about:blank"
        )
        clicked = False
        if need_fallback:
            for target in frames:
                with suppress(Exception):
                    if await target.evaluate(_CLICK_FIRST_SELECTOR_JS, list(_PAUSE_SELECTORS)):
                        clicked = True
                        break
            if clicked:
                await asyncio.sleep(0.1)
                st = await self._inspect_page(page)
            if st["has_media"] and st["paused"] is False:
                bring_to_front = getattr(page, "bring_to_front", None)
                if callable(bring_to_front):
                    with suppress(Exception):
                        await bring_to_front()
                kb = getattr(page, "keyboard", None)
                if kb is not None:
                    with suppress(Exception):
                        await kb.press("MediaPlayPause")
                    await asyncio.sleep(0.12)
                    st = await self._inspect_page(page)
            if st["has_media"] and st["paused"] is False:
                host = (urlparse(st.get("url") or "").hostname or "").lower()
                key = (
                    "k"
                    if (host == "youtube.com" or host.endswith(".youtube.com"))
                    else "Space"
                )
                kb = getattr(page, "keyboard", None)
                if kb is not None:
                    with suppress(Exception):
                        await kb.press(key)
                    await asyncio.sleep(0.1)
        return clicked

    async def _pause_all_cdp_media_unlocked(self) -> None:
        with suppress(Exception):
            pages = await asyncio.wait_for(self._collect_pages(), timeout=1.5)
            for page in pages:
                with suppress(Exception):
                    await asyncio.wait_for(self._pause_page_with_fallbacks(page), timeout=2.0)

    async def stop(self) -> dict[str, Any]:
        async with self._lock:
            await self._pause_all_cdp_media_unlocked()
            await self._close_unlocked()
            return self.status_dict()

    async def _close_unlocked(self) -> None:
        close_page = True
        if self._page is not None and not self._owns_context:
            open_pages = [
                p
                for p in (getattr(self._context, "pages", None) or [])
                if not (callable(getattr(p, "is_closed", None)) and p.is_closed())
            ]
            if len(open_pages) <= 1:
                close_page = False
                with suppress(Exception):
                    await asyncio.wait_for(
                        self._page.evaluate(_PAUSE_ALL_MEDIA_JS),
                        timeout=1.0,
                    )
                with suppress(Exception):
                    await asyncio.wait_for(
                        self._page.goto("about:blank", wait_until="domcontentloaded"),
                        timeout=3.0,
                    )

        targets: list[Any] = [self._page] if close_page else []
        if self._owns_context:
            targets.append(self._context)
        if self._owns_browser:
            targets.append(self._browser)
        for obj in targets:
            if obj is not None:
                with suppress(Exception):
                    await obj.close()
        if self._playwright is not None:
            with suppress(Exception):
                await self._playwright.stop()
        async with self._cdp_lock:
            if self._cdp_browser is not None:
                with suppress(Exception):
                    await self._cdp_browser.close()
            if self._cdp_playwright is not None:
                with suppress(Exception):
                    await self._cdp_playwright.stop()
            self._browser = None
            self._cdp_browser = None
            self._cdp_playwright = None
        self._page = None
        self._context = None
        self._owns_browser = True
        self._owns_context = True
        self._playwright = None
        self._active_url = ""
        self._label = ""
        self._started_at = None


MANAGER_KEY: web.AppKey[BrowserSessionManager] = web.AppKey("manager", BrowserSessionManager)


_BENIGN_FFMPEG_STDERR_SUBSTRINGS = (
    "guessed channel layout",
    "unable to rewrite flac header",
)

_AUDIO_STREAM_PROFILES: dict[str, dict[str, Any]] = {
    "flac": {
        "content_type": "audio/flac",
        "read_size": 4096,
        "codec_args": (
            "-c:a",
            "flac",
            "-compression_level",
            "0",
            "-frame_size",
            "1152",
            "-flush_packets",
            "1",
            "-f",
            "flac",
        ),
    },
    "mp3": {
        "content_type": "audio/mpeg",
        "read_size": 1152,
        "codec_args": (
            "-c:a",
            "libmp3lame",
            "-b:a",
            "192k",
            "-write_xing",
            "0",
            "-flush_packets",
            "1",
            "-f",
            "mp3",
        ),
    },
}


def build_audio_stream_ffmpeg_cmd(ffmpeg_bin: str, monitor_source: str, fmt: str) -> list[str]:
    """Build low-latency FFmpeg capture command for PulseAudio monitor streaming."""
    if fmt not in _AUDIO_STREAM_PROFILES:
        raise ValueError(f"Unsupported audio stream format '{fmt}'")
    profile = _AUDIO_STREAM_PROFILES[fmt]
    return [
        ffmpeg_bin,
        "-hide_banner",
        "-loglevel",
        "warning",
        "-thread_queue_size",
        "512",
        "-f",
        "pulse",
        "-fragment_size",
        "3840",
        "-i",
        monitor_source,
        "-ac",
        "2",
        "-ar",
        "48000",
        *profile["codec_args"],
        "pipe:1",
    ]


def _is_benign_ffmpeg_stderr(line: str) -> bool:
    low = line.lower()
    return any(token in low for token in _BENIGN_FFMPEG_STDERR_SUBSTRINGS)


async def _drain_stderr(
    stream: asyncio.StreamReader | None,
    tail: deque[str],
    *,
    label: str = "ffmpeg",
    log_warnings: bool = False,
    rate_limit_window_sec: float = 10.0,
    rate_limit_burst: int = 5,
) -> None:
    if stream is None:
        return
    recent_warn_ts: deque[float] = deque()
    suppressed_count = 0
    try:
        while True:
            line = await stream.readline()
            if not line:
                break
            text = line.decode("utf-8", errors="replace").rstrip()
            if not text:
                continue
            tail.append(text)
            if not log_warnings or _is_benign_ffmpeg_stderr(text):
                logger.debug("[%s] %s", label, text)
                continue
            now = time.monotonic()
            while recent_warn_ts and (now - recent_warn_ts[0]) >= rate_limit_window_sec:
                recent_warn_ts.popleft()
            if len(recent_warn_ts) < rate_limit_burst:
                if suppressed_count > 0:
                    logger.warning(
                        "[%s] suppressed %d warning/error lines in last %.0fs",
                        label,
                        suppressed_count,
                        rate_limit_window_sec,
                    )
                    suppressed_count = 0
                recent_warn_ts.append(now)
                logger.warning("[%s] %s", label, text)
            else:
                suppressed_count += 1
                logger.debug("[%s] (rate-limited) %s", label, text)
    except asyncio.CancelledError:
        return
    finally:
        if log_warnings and suppressed_count > 0:
            logger.warning(
                "[%s] suppressed %d warning/error lines before stream close",
                label,
                suppressed_count,
            )


async def _terminate_proc(proc: asyncio.subprocess.Process) -> None:
    if proc.returncode is None:
        with suppress(ProcessLookupError):
            proc.send_signal(signal.SIGTERM)
        try:
            await asyncio.wait_for(proc.wait(), timeout=3.0)
        except asyncio.TimeoutError:
            with suppress(ProcessLookupError):
                proc.kill()
            with suppress(Exception):
                await proc.wait()


@web.middleware
async def _bridge_security_middleware(
    req: web.Request, handler: Callable[[web.Request], Awaitable[web.StreamResponse]]
) -> web.StreamResponse:
    path = req.path
    is_vnc = path == "/vnc" or path.startswith("/vnc/")
    is_browser_api = path.startswith("/browser/")
    is_cast_api = path == "/cast" or path.startswith("/cast/")
    is_browser_mutating = path in {"/browser/select", "/browser/restart"} or (
        path == "/browser/clipboard" and req.method == "POST"
    ) or (
        is_cast_api and req.method in {"POST", "PUT", "DELETE"}
    )

    if (is_vnc or is_browser_mutating) and req.headers.get("Origin", "").strip():
        return web.json_response({"ok": False, "error": "origin_forbidden"}, status=403)

    # Pages loaded in this very browser can reach the bridge on localhost, so the
    # credentials API refuses anything that carries an Origin header (even empty).
    is_credentials_api = path == "/browser/credentials" or path.startswith("/browser/credentials/")
    if is_credentials_api and "Origin" in req.headers:
        return web.json_response({"ok": False, "error": "origin_forbidden"}, status=403)

    if is_browser_api or is_vnc or is_cast_api:
        expected = os.environ.get("ENGRAM_ADMIN_TOKEN", "").strip()
        if expected:
            auth = req.headers.get("Authorization", "")
            provided = auth[len("Bearer ") :].strip() if auth.startswith("Bearer ") else ""
            if not provided or not hmac.compare_digest(
                provided.encode("utf-8"), expected.encode("utf-8")
            ):
                return web.json_response(
                    {"ok": False, "error": "unauthorized"},
                    status=401,
                    headers={"WWW-Authenticate": "Bearer"},
                )

    return await handler(req)


def create_app(
    manager: BrowserSessionManager | None = None,
    *,
    pulse_checker: PulseHealthChecker | None = None,
    pulse_sink_inputs_checker: PulseSinkInputsChecker | None = None,
    novnc_dir: str | Path | None = None,
    cast_manager: CastManager | None = None,
) -> web.Application:
    mgr = manager or BrowserSessionManager(
        pulse_checker=pulse_checker,
        pulse_sink_inputs_checker=pulse_sink_inputs_checker,
    )
    cast_mgr = cast_manager or CastManager()
    credential_filler = CredentialFiller(browser_getter=mgr._get_cdp_browser)
    app = web.Application(
        middlewares=[_bridge_security_middleware],
        client_max_size=2 * 1024 * 1024,
    )
    app[MANAGER_KEY] = mgr
    app["cast_manager"] = cast_mgr
    novnc_root = Path(
        novnc_dir if novnc_dir is not None else os.environ.get("NOVNC_WEB_DIR", "/usr/share/novnc")
    )

    def _credentials_response(status: int, result: dict) -> web.Response:
        return web.json_response(result, status=status, headers={"Cache-Control": "no-store"})

    async def _credentials_json_body(req: web.Request) -> tuple[object, web.Response | None]:
        # JSON-only bodies block HTML-form CSRF (forms cannot send application/json).
        if req.content_type != "application/json":
            return None, _credentials_response(*credential_error(415, "unsupported_media_type"))
        try:
            return await req.json(), None
        except (ValueError, LookupError):
            return None, _credentials_response(*credential_error(400, "invalid_request"))

    async def handle_credentials_match(req: web.Request) -> web.Response:
        return _credentials_response(*find_credentials(req.query.get("url", "")))

    async def handle_credentials_fill(req: web.Request) -> web.Response:
        body, error = await _credentials_json_body(req)
        if error is not None:
            return error
        entry_id = body.get("id") if isinstance(body, dict) else None
        field_name = body.get("field") if isinstance(body, dict) else None
        if not isinstance(entry_id, str) or not entry_id or field_name not in ("login", "password"):
            return _credentials_response(*credential_error(400, "invalid_request"))
        return _credentials_response(*await credential_filler.fill(entry_id, field_name))

    async def handle_credentials_list(_req: web.Request) -> web.Response:
        return _credentials_response(*list_entries())

    async def handle_credentials_create(req: web.Request) -> web.Response:
        body, error = await _credentials_json_body(req)
        return error or _credentials_response(*create_entry(body))

    async def handle_credentials_update(req: web.Request) -> web.Response:
        body, error = await _credentials_json_body(req)
        return error or _credentials_response(*update_entry(req.match_info["entry_id"], body))

    async def handle_credentials_delete(req: web.Request) -> web.Response:
        return _credentials_response(*delete_entry(req.match_info["entry_id"]))

    async def handle_healthz(_req: web.Request) -> web.Response:
        ok, detail = await mgr.check_pulse_health()
        return web.json_response(
            {
                "status": "ok" if ok else "unhealthy",
                "service": "browser-audio-bridge",
                "pulse": detail,
            },
            status=200 if ok else 503,
        )

    async def handle_status(_req: web.Request) -> web.Response:
        (ok, detail), st = await asyncio.gather(
            mgr.check_pulse_health(),
            mgr.status_with_media(),
        )
        cast_st = cast_mgr.status_dict()
        st["pulse_ready"] = ok
        st["pulse_detail"] = detail
        st["cast_active"] = bool(cast_st.get("active", False))
        st["cast_audio_output"] = str(cast_st.get("audio_output") or "")
        return web.json_response(st)

    async def handle_open(req: web.Request) -> web.Response:
        body = await req.json()
        url = str(body.get("url") or "").strip()
        ok, err = validate_target_url(url)
        if not ok:
            return web.json_response({"ok": False, "error": err}, status=400)
        label = str(body.get("label") or "")
        try:
            st = await mgr.open_url(url, label=label)
            return web.json_response({"ok": True, **st})
        except ValueError as exc:
            return web.json_response({"ok": False, "error": str(exc)}, status=400)
        except RuntimeError as exc:
            logger.warning("Shared RDP browser unavailable for /session/open: %s", exc)
            return web.json_response({"ok": False, "error": str(exc)}, status=503)
        except Exception as exc:
            logger.exception("Failed to open browser URL: %s", exc)
            return web.json_response({"ok": False, "error": str(exc)}, status=500)

    async def handle_stop(_req: web.Request) -> web.Response:
        st = await mgr.stop()
        return web.json_response({"ok": True, **st})

    async def handle_control(req: web.Request) -> web.Response:
        try:
            body = await req.json()
        except Exception:
            return web.json_response({"ok": False, "error": "Invalid JSON"}, status=400)
        if not isinstance(body, dict):
            return web.json_response({"ok": False, "error": "JSON object required"}, status=400)
        action = str(body.get("action") or "").strip().lower()
        if action not in _VALID_CONTROL_ACTIONS:
            return web.json_response(
                {"ok": False, "error": f"Unsupported action '{action}'"},
                status=400,
            )
        try:
            res = await mgr.control_media(action)
            return web.json_response(res)
        except asyncio.TimeoutError:
            return web.json_response(
                {"ok": False, "action": action, "error": "Control timed out"},
                status=504,
            )
        except Exception as exc:
            logger.exception("Browser control failed: %s", exc)
            return web.json_response({"ok": False, "action": action, "error": str(exc)}, status=500)

    pulse_duck_lock = asyncio.Lock()
    pulse_ducked = False

    async def _apply_pulse_duck(active: bool, factor: float) -> dict[str, Any]:
        nonlocal pulse_ducked
        async with pulse_duck_lock:
            res = await set_pulse_sink_ducking(active, factor)
            if active:
                if res.get("ok"):
                    pulse_ducked = True
            else:
                if res.get("ok"):
                    pulse_ducked = False
            return res

    async def handle_duck(req: web.Request) -> web.Response:
        try:
            body = await req.json()
        except Exception:
            return web.json_response({"ok": False, "error": "Invalid JSON"}, status=400)
        if not isinstance(body, dict):
            return web.json_response({"ok": False, "error": "JSON object required"}, status=400)

        active = body.get("active")
        if not isinstance(active, bool):
            return web.json_response({"ok": False, "error": "'active' must be a boolean"}, status=400)

        raw_factor = body.get("factor", 0.20)
        if raw_factor is None:
            raw_factor = 0.20
        if isinstance(raw_factor, bool) or not isinstance(raw_factor, (int, float)):
            return web.json_response({"ok": False, "error": "'factor' must be a number"}, status=400)
        try:
            factor_val = float(raw_factor)
        except (TypeError, ValueError, OverflowError):
            return web.json_response({"ok": False, "error": "'factor' must be a finite number"}, status=400)
        if not math.isfinite(factor_val):
            return web.json_response({"ok": False, "error": "'factor' must be finite"}, status=400)
        clamped_factor = max(0.05, min(0.80, factor_val))

        raw_mode = body.get("mode", "auto")
        mode = str(raw_mode if raw_mode is not None else "auto").strip().lower()
        if mode not in _VALID_DUCK_MODES:
            return web.json_response(
                {"ok": False, "error": f"Unsupported ducking mode '{mode}'"},
                status=400,
            )

        cast_st = cast_mgr.status_dict()
        cast_active = bool(cast_st.get("active", False))
        cast_audio_output = str(cast_st.get("audio_output") or "").strip().lower()
        cast_audio_active = cast_active and cast_audio_output == "cast"

        if mode == "cast":
            res = await cast_mgr.set_ducking(active, clamped_factor)
            return web.json_response(res)

        if mode == "pulse":
            res = await _apply_pulse_duck(active, clamped_factor)
            return web.json_response(res)

        # mode == "auto"
        if active:
            if cast_audio_active:
                res = await cast_mgr.set_ducking(True, clamped_factor)
                return web.json_response(res)
            if mgr.active_streams == 0 and not cast_active:
                res = await _apply_pulse_duck(True, clamped_factor)
                return web.json_response(res)
            return web.json_response(
                {
                    "ok": True,
                    "ducked": False,
                    "mode": "noop",
                    "reason": "station_native_ducking",
                }
            )

        # mode == "auto", active == False:
        # Always restore Pulse sink if previously ducked, even if streaming or Cast started mid-duck.
        pulse_res: dict[str, Any] | None = None
        if pulse_ducked:
            pulse_res = await _apply_pulse_duck(False, clamped_factor)

        if cast_audio_active or cast_mgr.is_ducked():
            cast_res = await cast_mgr.set_ducking(False, clamped_factor)
            if pulse_res is not None:
                cast_res = {**cast_res, "pulse_restored": bool(pulse_res.get("ok"))}
            return web.json_response(cast_res)

        if pulse_res is not None:
            return web.json_response(pulse_res)

        if mgr.active_streams == 0 and not cast_active:
            res = await _apply_pulse_duck(False, clamped_factor)
            return web.json_response(res)

        return web.json_response(
            {
                "ok": True,
                "ducked": False,
                "mode": "noop",
                "reason": "station_native_ducking",
            }
        )

    async def _handle_audio_stream(req: web.Request, *, fmt: str) -> web.StreamResponse:
        ffmpeg_bin = shutil.which("ffmpeg")
        if ffmpeg_bin is None:
            return web.Response(status=503, text="ffmpeg not installed")

        if not mgr.try_acquire_stream():
            return web.Response(
                status=429,
                text=f"Too many concurrent audio streams (max={mgr.max_streams})",
            )

        profile = _AUDIO_STREAM_PROFILES[fmt]
        content_type = str(profile["content_type"])
        read_size = int(profile["read_size"])
        pulse_sink = os.environ.get("PULSE_SINK", "engram_browser")
        monitor_source = f"{pulse_sink}.monitor"
        first_byte_timeout = float(os.environ.get("BRIDGE_FFMPEG_START_TIMEOUT_SEC", "5.0"))
        cmd = build_audio_stream_ffmpeg_cmd(ffmpeg_bin, monitor_source, fmt)

        proc: asyncio.subprocess.Process | None = None
        stderr_task: asyncio.Task[None] | None = None
        stderr_tail: deque[str] = deque(maxlen=16)
        resp: web.StreamResponse | None = None

        try:
            proc = await asyncio.create_subprocess_exec(
                *cmd,
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE,
            )
            stderr_task = asyncio.create_task(
                _drain_stderr(
                    proc.stderr,
                    stderr_tail,
                    label=f"ffmpeg-{fmt}",
                    log_warnings=True,
                ),
                name=f"bridge-ffmpeg-{fmt}-stderr",
            )

            assert proc.stdout is not None
            try:
                first_chunk = await asyncio.wait_for(
                    proc.stdout.read(read_size), timeout=first_byte_timeout
                )
            except asyncio.TimeoutError:
                logger.warning(
                    "FFmpeg (%s) produced no audio bytes within %.1fs", fmt, first_byte_timeout
                )
                return web.Response(status=503, text="Timed out waiting for FFmpeg audio stream")

            if not first_chunk:
                err_summary = "; ".join(stderr_tail) or "ffmpeg exited before emitting audio"
                logger.warning("FFmpeg (%s) exited prematurely: %s", fmt, err_summary)
                return web.Response(status=503, text=f"FFmpeg stream unavailable: {err_summary}")

            resp = web.StreamResponse(
                status=200,
                headers={
                    "Content-Type": content_type,
                    "Cache-Control": "no-store",
                    "Transfer-Encoding": "chunked",
                },
            )
            await resp.prepare(req)
            await resp.write(first_chunk)

            while True:
                chunk = await proc.stdout.read(read_size)
                if not chunk:
                    break
                await resp.write(chunk)
        except (ConnectionResetError, asyncio.CancelledError):
            pass
        finally:
            mgr.release_stream()
            if proc is not None:
                await _terminate_proc(proc)
            if stderr_task is not None:
                stderr_task.cancel()
                with suppress(asyncio.CancelledError):
                    await stderr_task
            if resp is not None:
                with suppress(Exception):
                    await resp.write_eof()

        assert resp is not None
        return resp

    async def handle_stream_flac(req: web.Request) -> web.StreamResponse:
        return await _handle_audio_stream(req, fmt="flac")

    async def handle_stream_mp3(req: web.Request) -> web.StreamResponse:
        return await _handle_audio_stream(req, fmt="mp3")

    async def handle_browser_status(_req: web.Request) -> web.Response:
        return web.json_response(await mgr.browser_status())

    async def handle_browser_select(req: web.Request) -> web.Response:
        try:
            body = await req.json()
        except Exception:
            return web.json_response({"ok": False, "error": "Invalid JSON"}, status=400)
        if not isinstance(body, dict):
            return web.json_response({"ok": False, "error": "JSON object required"}, status=400)
        engine = str(body.get("engine") or "").strip().lower()
        if not engine:
            return web.json_response({"ok": False, "error": "Missing 'engine'"}, status=400)
        try:
            st = await mgr.select_engine(engine)
            return web.json_response({"ok": True, **st})
        except ValueError as exc:
            return web.json_response({"ok": False, "error": str(exc)}, status=400)
        except RuntimeError as exc:
            logger.exception("Failed to switch browser engine: %s", exc)
            return web.json_response({"ok": False, "error": str(exc)}, status=500)
        except Exception as exc:
            logger.exception("Failed to switch browser engine: %s", exc)
            return web.json_response({"ok": False, "error": str(exc)}, status=500)

    async def handle_browser_restart(_req: web.Request) -> web.Response:
        try:
            st = await mgr.restart_browser()
            return web.json_response({"ok": True, **st})
        except Exception as exc:
            logger.exception("Failed to restart browser: %s", exc)
            return web.json_response({"ok": False, "error": str(exc)}, status=500)

    MAX_CLIPBOARD_BYTES = 262144
    CLIPBOARD_TIMEOUT_SEC = 2.0
    clipboard_lock = asyncio.Lock()

    def _clipboard_json(payload: dict[str, Any], status: int = 200) -> web.Response:
        return web.json_response(
            payload,
            status=status,
            headers={"Cache-Control": "no-store"},
        )

    def _truncate_utf8_bytes(data: bytes, max_bytes: int) -> tuple[str, bool]:
        if len(data) <= max_bytes:
            return data.decode("utf-8", errors="replace"), False
        cut = data[:max_bytes]
        while cut and (cut[-1] & 0xC0) == 0x80:
            cut = cut[:-1]
        if cut:
            b = cut[-1]
            seq_len = 1
            if (b & 0xE0) == 0xC0:
                seq_len = 2
            elif (b & 0xF0) == 0xE0:
                seq_len = 3
            elif (b & 0xF8) == 0xF0:
                seq_len = 4
            if max_bytes - (len(cut) - 1) < seq_len:
                cut = cut[:-1]
        return cut.decode("utf-8", errors="replace"), True

    def _clipboard_env() -> dict[str, str]:
        env = os.environ.copy()
        env["DISPLAY"] = os.environ.get("DISPLAY", ":99")
        return env

    async def _kill_and_wait(proc: asyncio.subprocess.Process) -> None:
        with suppress(ProcessLookupError):
            proc.kill()
        with suppress(Exception):
            await asyncio.wait_for(proc.wait(), timeout=1.0)

    async def handle_browser_clipboard_get(_req: web.Request) -> web.Response:
        xsel_bin = os.environ.get("XSEL_BIN", "xsel")
        # Reads stay outside clipboard_lock so a hanging selection owner cannot block POST writes.
        try:
            proc = await asyncio.create_subprocess_exec(
                xsel_bin,
                "-b",
                "-o",
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE,
                env=_clipboard_env(),
            )
        except FileNotFoundError:
            return _clipboard_json({"ok": False, "error": "xsel_not_found"}, status=503)
        except OSError as exc:
            logger.warning("Failed to spawn xsel for clipboard read: %s", exc)
            return _clipboard_json({"ok": False, "error": "clipboard_unavailable"}, status=503)

        try:
            stdout, stderr = await asyncio.wait_for(
                proc.communicate(), timeout=CLIPBOARD_TIMEOUT_SEC
            )
        except asyncio.TimeoutError:
            await _kill_and_wait(proc)
            return _clipboard_json({"ok": False, "error": "clipboard_timeout"}, status=504)
        except asyncio.CancelledError:
            await _kill_and_wait(proc)
            raise

        if proc.returncode != 0:
            err_low = (stderr or b"").lower()
            if b"display" in err_low:
                return _clipboard_json({"ok": False, "error": "clipboard_unavailable"}, status=503)
            if not stdout and not stderr:
                return _clipboard_json({"ok": True, "text": "", "truncated": False})
            return _clipboard_json({"ok": False, "error": "clipboard_read_failed"}, status=503)

        text, truncated = _truncate_utf8_bytes(stdout or b"", MAX_CLIPBOARD_BYTES)
        return _clipboard_json({"ok": True, "text": text, "truncated": truncated})

    async def handle_browser_clipboard_post(req: web.Request) -> web.Response:
        try:
            body = await req.json()
        except web.HTTPRequestEntityTooLarge:
            return _clipboard_json({"ok": False, "error": "payload_too_large"}, status=413)
        except Exception:
            return _clipboard_json({"ok": False, "error": "invalid_json"}, status=400)

        if not isinstance(body, dict) or not isinstance(body.get("text"), str):
            return _clipboard_json({"ok": False, "error": "text_must_be_string"}, status=400)

        raw_bytes = body["text"].encode("utf-8")
        if len(raw_bytes) > MAX_CLIPBOARD_BYTES:
            return _clipboard_json({"ok": False, "error": "payload_too_large"}, status=413)

        xsel_bin = os.environ.get("XSEL_BIN", "xsel")
        async with clipboard_lock:
            if not raw_bytes:
                try:
                    proc = await asyncio.create_subprocess_exec(
                        xsel_bin,
                        "-b",
                        "-c",
                        stdout=asyncio.subprocess.DEVNULL,
                        stderr=asyncio.subprocess.DEVNULL,
                        env=_clipboard_env(),
                    )
                except FileNotFoundError:
                    return _clipboard_json({"ok": False, "error": "xsel_not_found"}, status=503)
                except OSError as exc:
                    logger.warning("Failed to spawn xsel for clipboard clear: %s", exc)
                    return _clipboard_json({"ok": False, "error": "clipboard_unavailable"}, status=503)

                try:
                    rc = await asyncio.wait_for(proc.wait(), timeout=CLIPBOARD_TIMEOUT_SEC)
                except asyncio.TimeoutError:
                    await _kill_and_wait(proc)
                    return _clipboard_json({"ok": False, "error": "clipboard_timeout"}, status=504)
                except asyncio.CancelledError:
                    await _kill_and_wait(proc)
                    raise
            else:
                try:
                    proc = await asyncio.create_subprocess_exec(
                        xsel_bin,
                        "-b",
                        "-i",
                        stdin=asyncio.subprocess.PIPE,
                        stdout=asyncio.subprocess.DEVNULL,
                        stderr=asyncio.subprocess.DEVNULL,
                        env=_clipboard_env(),
                    )
                except FileNotFoundError:
                    return _clipboard_json({"ok": False, "error": "xsel_not_found"}, status=503)
                except OSError as exc:
                    logger.warning("Failed to spawn xsel for clipboard write: %s", exc)
                    return _clipboard_json({"ok": False, "error": "clipboard_unavailable"}, status=503)

                try:
                    await asyncio.wait_for(
                        proc.communicate(input=raw_bytes), timeout=CLIPBOARD_TIMEOUT_SEC
                    )
                    rc = proc.returncode
                except asyncio.TimeoutError:
                    await _kill_and_wait(proc)
                    return _clipboard_json({"ok": False, "error": "clipboard_timeout"}, status=504)
                except asyncio.CancelledError:
                    await _kill_and_wait(proc)
                    raise

            if rc != 0:
                return _clipboard_json({"ok": False, "error": "clipboard_write_failed"}, status=503)

            return _clipboard_json({"ok": True, "bytes": len(raw_bytes)})

    async def handle_vnc_ws(req: web.Request) -> web.WebSocketResponse:
        vnc_host = os.environ.get("BROWSER_VNC_HOST", "127.0.0.1")
        vnc_port = int(os.environ.get("BROWSER_VNC_PORT", "5900"))
        ws = web.WebSocketResponse(protocols=("binary",), max_msg_size=0)
        await ws.prepare(req)

        reader: asyncio.StreamReader | None = None
        writer: asyncio.StreamWriter | None = None
        try:
            reader, writer = await asyncio.wait_for(
                asyncio.open_connection(vnc_host, vnc_port), timeout=5.0
            )
            with suppress(OSError, AttributeError):
                sock = writer.get_extra_info("socket")
                if sock is not None:
                    sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)

            async def ws_to_tcp() -> None:
                assert writer is not None
                async for msg in ws:
                    if msg.type == WSMsgType.BINARY:
                        writer.write(msg.data)
                        await writer.drain()
                    elif msg.type == WSMsgType.TEXT:
                        writer.write(msg.data.encode("utf-8"))
                        await writer.drain()
                    elif msg.type in {WSMsgType.CLOSE, WSMsgType.CLOSED, WSMsgType.ERROR}:
                        break

            async def tcp_to_ws() -> None:
                assert reader is not None
                while True:
                    chunk = await reader.read(65536)
                    if not chunk:
                        break
                    await ws.send_bytes(chunk)

            t_up = asyncio.create_task(ws_to_tcp(), name="vnc-ws-to-tcp")
            t_down = asyncio.create_task(tcp_to_ws(), name="vnc-tcp-to-ws")
            done, pending = await asyncio.wait(
                {t_up, t_down}, return_when=asyncio.FIRST_COMPLETED
            )
            for task in pending:
                task.cancel()
                with suppress(asyncio.CancelledError, Exception):
                    await task
            for task in done:
                with suppress(asyncio.CancelledError, Exception):
                    await task
        except Exception as exc:
            logger.warning("VNC WebSocket proxy error (%s:%s): %s", vnc_host, vnc_port, exc)
        finally:
            if writer is not None:
                writer.close()
                with suppress(Exception):
                    await writer.wait_closed()
            if not ws.closed:
                with suppress(Exception):
                    await ws.close()
        return ws

    async def handle_vnc_static(req: web.Request) -> web.StreamResponse:
        rel_raw = req.match_info.get("path", "")
        if "\x00" in rel_raw or "\\" in rel_raw:
            return web.Response(status=403, text="Forbidden")
        rel = rel_raw.lstrip("/") or "vnc.html"
        if ".." in Path(rel).parts:
            return web.Response(status=403, text="Forbidden")
        try:
            base = novnc_root.resolve(strict=True)
        except OSError:
            return web.Response(status=404, text="noVNC assets not installed")
        target = (base / rel).resolve()
        if not target.is_relative_to(base):
            return web.Response(status=403, text="Forbidden")
        if target.is_dir():
            target = (target / "vnc.html").resolve()
            if not target.is_relative_to(base):
                return web.Response(status=403, text="Forbidden")
        if not target.is_file():
            return web.Response(status=404, text="Not found")
        return web.FileResponse(target)

    cdp_runner: web.AppRunner | None = None

    async def on_startup(_app: web.Application) -> None:
        nonlocal cdp_runner
        await mgr.ensure_browser_started()
        if os.environ.get("BROWSER_CDP_PROXY_ENABLED", "1").strip().lower() in {
            "0",
            "false",
            "no",
        }:
            return
        cdp_host = os.environ.get("BROWSER_CDP_HOST", "0.0.0.0")
        cdp_port = int(os.environ.get("BROWSER_CDP_PORT", "9222"))
        cdp_internal_port = int(os.environ.get("BROWSER_CDP_INTERNAL_PORT", "9223"))
        cdp_app = create_cdp_proxy_app(
            upstream_host="127.0.0.1",
            upstream_port=cdp_internal_port,
            default_public_host=f"browser-audio-bridge:{cdp_port}",
        )
        cdp_runner = web.AppRunner(cdp_app, access_log=None)
        await cdp_runner.setup()
        site = web.TCPSite(cdp_runner, cdp_host, cdp_port)
        await site.start()
        logger.info(
            "CDP reverse proxy listening on %s:%s -> 127.0.0.1:%s",
            cdp_host,
            cdp_port,
            cdp_internal_port,
        )

    async def handle_cast_discover(req: web.Request) -> web.Response:
        try:
            body = await req.json() if req.can_read_body else {}
        except Exception:
            body = {}
        subnet_cidr = body.get("subnet_cidr") if isinstance(body, dict) else None
        hint_ip = body.get("hint_ip") if isinstance(body, dict) else None
        try:
            devices = await discover_cast_devices(
                subnet_cidr=subnet_cidr,
                hint_ip=hint_ip,
            )
            return web.json_response({"ok": True, "devices": devices})
        except ValueError as exc:
            return web.json_response({"ok": False, "error": str(exc)}, status=400)
        except Exception as exc:
            return web.json_response({"ok": False, "error": str(exc)}, status=500)

    async def handle_cast_probe(req: web.Request) -> web.Response:
        try:
            body = await req.json()
        except Exception:
            return web.json_response({"ok": False, "error": "invalid_json"}, status=400)
        host = str(body.get("host") or "").strip() if isinstance(body, dict) else ""
        port = int(body.get("port") or 8009) if isinstance(body, dict) else 8009
        try:
            validate_rfc1918_ip(host)
        except ValueError as exc:
            return web.json_response({"ok": False, "error": str(exc)}, status=400)
        info = await probe_single_cast_ip(host, port=port)
        if info is None:
            return web.json_response(
                {"ok": False, "error": "cast_device_unreachable"},
                status=404,
            )
        return web.json_response({"ok": True, "device": info})

    async def handle_cast_start(req: web.Request) -> web.Response:
        try:
            body = await req.json()
        except Exception:
            return web.json_response({"ok": False, "error": "invalid_json"}, status=400)
        if not isinstance(body, dict):
            return web.json_response({"ok": False, "error": "invalid_json"}, status=400)
        host = str(body.get("host") or "").strip()
        media_url = str(body.get("media_url") or "").strip()
        if not host or not media_url:
            return web.json_response(
                {"ok": False, "error": "host and media_url are required"},
                status=400,
            )
        try:
            status = await cast_mgr.start(
                host=host,
                port=int(body.get("port") or 8009),
                uuid=body.get("uuid"),
                model=body.get("model"),
                name=body.get("name"),
                media_url=media_url,
                transport=str(body.get("transport") or "hls"),
                resolution=str(body.get("resolution") or "1080p"),
                fps=int(body.get("fps") or 30),
                latency_preset=str(body.get("latency_preset") or "ultra_low"),
                audio_output=str(body.get("audio_output") or "station"),
                silent_audio_fallback=bool(body.get("silent_audio_fallback", False)),
            )
            return web.json_response({"ok": True, **status})
        except ValueError as exc:
            return web.json_response({"ok": False, "error": str(exc)}, status=400)
        except Exception as exc:
            return web.json_response({"ok": False, "error": str(exc)}, status=502)

    async def handle_cast_stop(_req: web.Request) -> web.Response:
        status = await cast_mgr.stop()
        return web.json_response({"ok": True, **status})

    async def handle_cast_status(_req: web.Request) -> web.Response:
        return web.json_response({"ok": True, **cast_mgr.status_dict()})

    async def handle_cast_stream_mp4(req: web.Request) -> web.StreamResponse:
        if req.method == "HEAD":
            st = cast_mgr.status_dict()
            if not st.get("active") or st.get("transport") != "fmp4":
                return web.Response(status=404, text="Not found")
            cast_mgr.touch_http_read()
            return web.Response(
                status=200,
                headers={
                    "Content-Type": "video/mp4",
                    "Cache-Control": "no-store",
                },
            )
        try:
            init_segment, q = await cast_mgr.subscribe_fmp4()
        except Exception as exc:
            return web.json_response({"ok": False, "error": str(exc)}, status=404)

        resp = web.StreamResponse(
            status=200,
            headers={
                "Content-Type": "video/mp4",
                "Cache-Control": "no-store",
            },
        )
        await resp.prepare(req)
        try:
            await resp.write(init_segment)
            cast_mgr.touch_http_read()
            while True:
                chunk = await q.get()
                if chunk is None:
                    break
                cast_mgr.touch_http_read()
                await resp.write(chunk)
        except (asyncio.CancelledError, ConnectionResetError):
            pass
        finally:
            cast_mgr.unsubscribe_fmp4(q)
        return resp

    async def handle_cast_hls_file(req: web.Request) -> web.StreamResponse:
        file_name = req.match_info.get("file_name", "")
        if not is_valid_hls_filename(file_name):
            return web.Response(status=404, text="Not found")
        hls_root = cast_mgr.hls_dir.resolve()
        target = (hls_root / file_name).resolve()
        if target.parent != hls_root:
            return web.Response(status=404, text="Not found")
        content_type = (
            "application/vnd.apple.mpegurl"
            if file_name.endswith(".m3u8")
            else "video/iso.segment"
            if file_name.endswith(".m4s")
            else "video/mp2t"
        )
        base_headers = {
            "Content-Type": content_type,
            "Cache-Control": "no-store",
            "Access-Control-Allow-Origin": "*",
            "Access-Control-Allow-Methods": "GET, HEAD, OPTIONS",
        }
        if req.method == "HEAD":
            def _head_size() -> int | None:
                if not target.is_file():
                    return None
                return target.stat().st_size

            try:
                st_size = await asyncio.to_thread(_head_size)
            except OSError:
                return web.Response(status=404, text="Not found")
            if st_size is None:
                return web.Response(status=404, text="Not found")
            cast_mgr.touch_http_read()
            return web.Response(
                status=200,
                headers={**base_headers, "Content-Length": str(st_size)},
            )

        def _read_segment() -> bytes | None:
            if not target.is_file():
                return None
            return target.read_bytes()

        try:
            data = await asyncio.to_thread(_read_segment)
        except OSError:
            return web.Response(status=404, text="Not found")
        if data is None:
            return web.Response(status=404, text="Not found")
        cast_mgr.touch_http_read()
        return web.Response(
            status=200,
            body=data,
            headers=base_headers,
        )

    async def on_cleanup(_app: web.Application) -> None:
        if cdp_runner is not None:
            await cdp_runner.cleanup()
        await cast_mgr.stop()
        await mgr.shutdown()

    app.on_startup.append(on_startup)
    app.on_cleanup.append(on_cleanup)
    app.router.add_get("/healthz", handle_healthz)
    app.router.add_get("/status", handle_status)
    app.router.add_get("/browser/status", handle_browser_status)
    app.router.add_post("/browser/select", handle_browser_select)
    app.router.add_post("/browser/restart", handle_browser_restart)
    app.router.add_get("/browser/clipboard", handle_browser_clipboard_get)
    app.router.add_post("/browser/clipboard", handle_browser_clipboard_post)
    app.router.add_get("/browser/credentials/match", handle_credentials_match)
    app.router.add_post("/browser/credentials/fill", handle_credentials_fill)
    app.router.add_get("/browser/credentials/entries", handle_credentials_list)
    app.router.add_post("/browser/credentials/entries", handle_credentials_create)
    app.router.add_put("/browser/credentials/entries/{entry_id}", handle_credentials_update)
    app.router.add_delete("/browser/credentials/entries/{entry_id}", handle_credentials_delete)
    app.router.add_get("/vnc/ws", handle_vnc_ws)
    app.router.add_get("/vnc", handle_vnc_static)
    app.router.add_get("/vnc/", handle_vnc_static)
    app.router.add_get("/vnc/{path:.*}", handle_vnc_static)
    app.router.add_post("/session/open", handle_open)
    app.router.add_post("/session/stop", handle_stop)
    app.router.add_post("/session/control", handle_control)
    app.router.add_post("/session/duck", handle_duck)
    app.router.add_get("/stream.flac", handle_stream_flac)
    app.router.add_get("/stream.mp3", handle_stream_mp3)
    app.router.add_post("/cast/discover", handle_cast_discover)
    app.router.add_post("/cast/probe", handle_cast_probe)
    app.router.add_post("/cast/start", handle_cast_start)
    app.router.add_post("/cast/stop", handle_cast_stop)
    app.router.add_get("/cast/status", handle_cast_status)
    app.router.add_get("/cast/stream.mp4", handle_cast_stream_mp4)
    app.router.add_get("/cast/hls/{file_name}", handle_cast_hls_file)
    return app


def main() -> None:
    loaded_yaml = apply_yaml_config()
    logging.basicConfig(
        level=os.environ.get("BRIDGE_LOG_LEVEL", "INFO"),
        format="%(asctime)s %(levelname)s [%(name)s] %(message)s",
        stream=sys.stdout,
    )
    if loaded_yaml is not None:
        logger.info("Loaded YAML config from %s", loaded_yaml)
    host = os.environ.get("BRIDGE_HOST", "0.0.0.0")
    port = int(os.environ.get("BRIDGE_PORT", "8098"))
    web.run_app(create_app(), host=host, port=port, access_log=None)


if __name__ == "__main__":
    main()
