"""Google Cast video-only encoder & controller for ENGRAM browser-audio-bridge."""

from __future__ import annotations

import asyncio
import ipaddress
import json
import logging
import math
import os
import re
import shutil
import signal
import subprocess
import time
import uuid as uuid_mod
import xml.etree.ElementTree as ET
from collections import deque
from contextlib import suppress
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Callable

import aiohttp

logger = logging.getLogger("browser-audio-bridge.cast")


def default_cast_hls_dir() -> Path:
    shm_root = Path("/dev/shm")
    if shm_root.is_dir() and os.access(shm_root, os.W_OK | os.X_OK):
        return shm_root / "engram-cast-hls"
    return Path("/tmp/pulse-engram/cast-hls")


CAST_HLS_DIR = default_cast_hls_dir()
_HLS_FILENAME_RE = re.compile(r"^[A-Za-z0-9._-]+$")
_CAST_IDLE_TIMEOUT_SEC = 45.0
_HLS_TIME_BY_PRESET: dict[str, float] = {
    "ultra_low": 2.0,
    "balanced": 3.0,
    "compatible": 4.0,
}
_PROGRESS_KEYS = frozenset(
    {
        "frame",
        "fps",
        "bitrate",
        "total_size",
        "out_time_us",
        "out_time_ms",
        "out_time",
        "dup_frames",
        "drop_frames",
        "speed",
        "progress",
    }
)
_STATS_LINE_RE = re.compile(r"^frame=\s*\d+\s+fps=")


def _empty_encoder_stats() -> dict[str, Any]:
    return {
        "fps": None,
        "speed": None,
        "bitrate_kbps": None,
        "dropped_frames": 0,
        "dup_frames": 0,
        "updated_at": None,
    }


def _parse_optional_float(raw: str, *, strip_suffixes: tuple[str, ...] = ()) -> float | None:
    val = raw.strip()
    for suffix in strip_suffixes:
        if val.lower().endswith(suffix):
            val = val[: -len(suffix)].strip()
    if not val or val.lower() == "n/a":
        return None
    try:
        return float(val)
    except ValueError:
        return None


def parse_resolution_wh(resolution: str) -> tuple[int, int]:
    norm = (resolution or "1080p").strip().lower()
    if norm in {"720p", "1280x720", "hd"}:
        return (1280, 720)
    return (1920, 1080)


def parse_xvfb_dimensions(raw: str | None = None) -> tuple[int, int]:
    val = (raw or os.environ.get("XVFB_RESOLUTION", "1920x1080x24")).strip()
    parts = val.lower().split("x")
    if len(parts) >= 2:
        try:
            w = int(parts[0])
            h = int(parts[1])
            if w > 0 and h > 0:
                return (w, h)
        except ValueError:
            pass
    return (1920, 1080)


def compute_video_bitrate_kbps(resolution: str, fps: int) -> tuple[int, int, int]:
    """Return (bitrate_k, maxrate_k, bufsize_k) scaled sensibly for resolution & fps."""
    w, _ = parse_resolution_wh(resolution)
    clamped_fps = max(15, min(60, int(fps)))
    if w >= 1920:
        # 1080p: 30fps -> 4500k, 60fps -> 6500k
        if clamped_fps <= 30:
            bitrate = round(3500 + (clamped_fps - 15) * (1000 / 15))
        else:
            bitrate = round(4500 + (clamped_fps - 30) * (2000 / 30))
        maxrate = round(bitrate * 1.18)
        bufsize = bitrate * 2
        return (bitrate, maxrate, bufsize)
    # 720p: 30fps -> 2500k, 60fps -> 3500k
    if clamped_fps <= 30:
        bitrate = round(1800 + (clamped_fps - 15) * (700 / 15))
    else:
        bitrate = round(2500 + (clamped_fps - 30) * (1000 / 30))
    maxrate = round(bitrate * 1.2)
    bufsize = bitrate * 2
    return (bitrate, maxrate, bufsize)


def resolve_cast_transport(transport: str, latency_preset: str) -> str:
    t = (transport or "auto").strip().lower()
    if t in {"fmp4", "mp4"}:
        return "fmp4"
    if t in {"hls", "m3u8"}:
        return "hls"
    _ = latency_preset
    return "hls"


def is_valid_hls_filename(name: str) -> bool:
    if not name or len(name) > 128:
        return False
    if ".." in name or "/" in name or "\\" in name:
        return False
    if not _HLS_FILENAME_RE.match(name):
        return False
    return name.endswith((".m3u8", ".ts", ".m4s"))


def validate_rfc1918_ip(raw: str) -> str:
    ip = ipaddress.ip_address(raw.strip())
    if not isinstance(ip, ipaddress.IPv4Address) or not ip.is_private or ip.is_loopback or ip.is_link_local:
        raise ValueError(f"IP {raw!r} is not an RFC1918 LAN IPv4 address")
    # Extra check: Python's is_private includes 100.64.0.0/10 etc. in some versions; enforce strict RFC1918
    o = ip.packed
    if not (o[0] == 10 or (o[0] == 172 and 16 <= o[1] <= 31) or (o[0] == 192 and o[1] == 168)):
        raise ValueError(f"IP {raw!r} is not in RFC1918 ranges")
    return str(ip)


def validate_rfc1918_cidr24(raw: str) -> ipaddress.IPv4Network:
    net = ipaddress.ip_network(raw.strip(), strict=False)
    if not isinstance(net, ipaddress.IPv4Network) or net.prefixlen != 24:
        raise ValueError(f"Subnet {raw!r} must be an IPv4 /24 network")
    validate_rfc1918_ip(str(net.network_address))
    return net


def resolve_cast_audio_output(audio_output: str | None) -> str:
    norm = (audio_output or "station").strip().lower()
    if norm in {"station", "cast"}:
        return norm
    raise ValueError(f"Invalid audio_output {audio_output!r}: expected 'station' or 'cast'")


_GPU_DISABLED_VALUES = frozenset({"disabled", "0", "false", "off"})
_VAAPI_PROBE_CACHE: dict[str, bool] = {}


def detect_vaapi_render_node() -> str | None:
    """Return a readable+writable DRM render node path when GPU is not disabled, else None."""
    if os.environ.get("BROWSER_GPU", "auto").strip().lower() in _GPU_DISABLED_VALUES:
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


def probe_vaapi_h264(render_node: str) -> bool:
    """Run a cached one-time 1-frame FFmpeg VA-API H.264 encode probe on `render_node`."""
    cached = _VAAPI_PROBE_CACHE.get(render_node)
    if cached is not None:
        return cached
    ffmpeg_bin = shutil.which("ffmpeg")
    if not ffmpeg_bin or not os.access(render_node, os.R_OK | os.W_OK):
        _VAAPI_PROBE_CACHE[render_node] = False
        return False
    try:
        res = subprocess.run(
            [
                ffmpeg_bin,
                "-hide_banner",
                "-loglevel",
                "error",
                "-init_hw_device",
                f"vaapi=va:{render_node}",
                "-filter_hw_device",
                "va",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=256x144:d=0.1",
                "-vf",
                "format=nv12,hwupload",
                "-c:v",
                "h264_vaapi",
                "-frames:v",
                "1",
                "-f",
                "null",
                "-",
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=3.0,
            check=False,
        )
        ok = res.returncode == 0
    except Exception:
        ok = False
    _VAAPI_PROBE_CACHE[render_node] = ok
    return ok


def resolve_video_encoder(
    requested: str | None = None,
    *,
    render_node: str | None = None,
) -> tuple[str, str | None]:
    """Return `(encoder_name, vaapi_device)` where encoder_name is `'h264_vaapi'` or `'libx264'`."""
    if requested is not None:
        raw_mode = requested
    else:
        raw_mode = os.environ.get("BROWSER_CAST_ENCODER", "").strip() or os.environ.get(
            "CAST_VIDEO_ENCODER", "auto"
        )
    mode = raw_mode.strip().lower()
    if mode in {"libx264", "x264", "cpu", "software"}:
        return ("libx264", None)
    if mode in {"", "auto", "vaapi", "h264_vaapi"}:
        node = render_node if render_node is not None else detect_vaapi_render_node()
        if node and os.access(node, os.R_OK | os.W_OK) and probe_vaapi_h264(node):
            return ("h264_vaapi", node)
    return ("libx264", None)


def build_ffmpeg_cast_command(
    *,
    display: str = ":99",
    capture_size: tuple[int, int] | None = None,
    resolution: str = "1080p",
    fps: int = 30,
    latency_preset: str = "ultra_low",
    transport: str = "hls",
    audio_output: str = "station",
    silent_audio_fallback: bool = False,
    hls_dir: Path = CAST_HLS_DIR,
    encoder: str = "libx264",
    vaapi_device: str | None = None,
) -> list[str]:
    """Build ffmpeg x11grab command for Cast streaming (video-only on 'station', or with PulseAudio on 'cast')."""
    cap_w, cap_h = capture_size or parse_xvfb_dimensions()
    out_w, out_h = parse_resolution_wh(resolution)
    clamped_fps = max(15, min(60, int(fps)))
    resolved_transport = resolve_cast_transport(transport, latency_preset)
    resolved_audio_output = resolve_cast_audio_output(audio_output)
    bitrate_k, maxrate_k, bufsize_k = compute_video_bitrate_kbps(resolution, clamped_fps)
    disp = display if "+" in display else f"{display}+0,0"
    use_vaapi = (encoder or "libx264").strip().lower() in {"vaapi", "h264_vaapi"}

    lp_norm = (latency_preset or "ultra_low").strip().lower()
    hls_time_val = _HLS_TIME_BY_PRESET.get(lp_norm, 2.0)
    gop = max(1, round(hls_time_val * clamped_fps)) if resolved_transport == "hls" else clamped_fps

    cmd: list[str] = [
        "ffmpeg",
        "-hide_banner",
        "-loglevel",
        "warning",
        "-nostats",
        "-stats_period",
        "2",
        "-progress",
        "pipe:2",
    ]
    if use_vaapi:
        device = vaapi_device or detect_vaapi_render_node() or "/dev/dri/renderD128"
        cmd.extend(["-vaapi_device", device])
    cmd.extend(
        [
            "-fflags",
            "nobuffer",
            "-flags",
            "low_delay",
            "-use_wallclock_as_timestamps",
            "1",
            "-probesize",
            "32M",
            "-analyzeduration",
            "0",
            "-thread_queue_size",
            "256",
            "-f",
            "x11grab",
            "-draw_mouse",
            "1",
            "-framerate",
            str(clamped_fps),
            "-video_size",
            f"{cap_w}x{cap_h}",
            "-i",
            disp,
        ]
    )

    if resolved_audio_output == "cast":
        pulse_sink = os.environ.get("PULSE_SINK", "engram_browser").strip() or "engram_browser"
        monitor_source = f"{pulse_sink}.monitor"
        cmd.extend(["-thread_queue_size", "1024", "-f", "pulse", "-i", monitor_source])
    elif silent_audio_fallback:
        cmd.extend(["-re", "-f", "lavfi", "-i", "anullsrc=r=44100:cl=stereo"])

    if use_vaapi:
        vf = (
            f"format=nv12,hwupload,scale_vaapi=w={out_w}:h={out_h}:format=nv12"
            if (cap_w, cap_h) != (out_w, out_h)
            else "format=nv12,hwupload"
        )
        cmd.extend(
            [
                "-vf",
                vf,
                "-c:v",
                "h264_vaapi",
                "-bf",
                "0",
                "-g",
                str(gop),
                "-fps_mode",
                "cfr",
                "-profile:v",
                "high",
                "-level",
                "4.1",
                "-b:v",
                f"{bitrate_k}k",
                "-maxrate",
                f"{maxrate_k}k",
                "-bufsize",
                f"{bufsize_k}k",
            ]
        )
    else:
        if (cap_w, cap_h) != (out_w, out_h):
            cmd.extend(["-vf", f"scale={out_w}:{out_h}"])

        x264_threads = str(min(4, os.cpu_count() or 2))
        cmd.extend(
            [
                "-c:v",
                "libx264",
                "-threads",
                x264_threads,
                "-preset",
                "superfast",
            ]
        )
        if resolved_transport != "hls":
            cmd.extend(["-tune", "zerolatency"])
        cmd.extend(
            [
                "-bf",
                "0",
                "-g",
                str(gop),
                "-keyint_min",
                str(gop),
                "-sc_threshold",
                "0",
                "-fps_mode",
                "cfr",
                "-pix_fmt",
                "yuv420p",
                "-profile:v",
                "high",
                "-level",
                "4.1",
                "-b:v",
                f"{bitrate_k}k",
                "-maxrate",
                f"{maxrate_k}k",
                "-bufsize",
                f"{bufsize_k}k",
            ]
        )

    if resolved_audio_output == "cast":
        cmd.extend(
            [
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-c:a",
                "aac",
                "-b:a",
                "128k",
                "-ac",
                "2",
                "-ar",
                "48000",
                "-af",
                "aresample=async=1:first_pts=0",
            ]
        )
    elif silent_audio_fallback:
        cmd.extend(
            [
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-c:a",
                "aac",
                "-b:a",
                "16k",
                "-af",
                "aresample=async=1:first_pts=0",
            ]
        )
    else:
        cmd.append("-an")

    if resolved_transport == "hls":
        hls_time = f"{hls_time_val:.1f}"
        playlist_path = str(hls_dir / "index.m3u8")
        seg_pattern = str(hls_dir / "seg_%05d.ts")
        cmd.extend(
            [
                "-f",
                "hls",
                "-hls_time",
                hls_time,
                "-hls_list_size",
                "6",
                "-hls_delete_threshold",
                "3",
                "-hls_flags",
                "delete_segments+independent_segments+omit_endlist+temp_file",
                "-hls_segment_filename",
                seg_pattern,
                playlist_path,
            ]
        )
    else:
        cmd.extend(
            [
                "-movflags",
                "frag_keyframe+empty_moov+default_base_moof",
                "-f",
                "mp4",
                "pipe:1",
            ]
        )

    return cmd


def parse_eureka_info(data: dict[str, Any], host: str) -> dict[str, Any]:
    name = (
        data.get("name")
        or data.get("device_info", {}).get("name")
        or f"Chromecast ({host})"
    )
    model = (
        data.get("model_name")
        or data.get("device_info", {}).get("model_name")
        or "Chromecast"
    )
    uuid_val = (
        data.get("ssdp_udn")
        or data.get("uuid")
        or data.get("device_info", {}).get("ssdp_udn")
    )
    if isinstance(uuid_val, str) and uuid_val.lower().startswith("uuid:"):
        uuid_val = uuid_val[5:]
    return {
        "host": host,
        "port": 8009,
        "name": str(name).strip(),
        "model": str(model).strip(),
        "uuid": str(uuid_val).strip() if uuid_val else None,
    }


def parse_ssdp_device_desc(xml_text: str, host: str) -> dict[str, Any]:
    root = ET.fromstring(xml_text)
    ns = ""
    if root.tag.startswith("{"):
        ns = root.tag.split("}", 1)[0] + "}"
    device_el = root.find(f"{ns}device") or root
    friendly = device_el.findtext(f"{ns}friendlyName") or f"Chromecast ({host})"
    model = device_el.findtext(f"{ns}modelName") or "Chromecast"
    udn = device_el.findtext(f"{ns}UDN")
    if udn and udn.lower().startswith("uuid:"):
        udn = udn[5:]
    return {
        "host": host,
        "port": 8009,
        "name": friendly.strip(),
        "model": model.strip(),
        "uuid": udn.strip() if udn else None,
    }


def merge_discovered_devices(
    mdns_devices: list[dict[str, Any]],
    scan_devices: list[dict[str, Any]],
) -> list[dict[str, Any]]:
    """Merge and deduplicate mDNS and TCP-scanned Cast devices by UUID or host."""
    merged: list[dict[str, Any]] = []
    by_uuid: dict[str, int] = {}
    by_host: dict[str, int] = {}

    for raw in [*mdns_devices, *scan_devices]:
        host = str(raw.get("host") or "").strip()
        if not host:
            continue
        port = int(raw.get("port") or 8009)
        uuid_str = str(raw.get("uuid")).strip().lower() if raw.get("uuid") else None
        name = str(raw.get("name") or f"Chromecast ({host})").strip()
        model = str(raw.get("model") or "").strip() or None
        source = str(raw.get("source") or "unknown")

        idx = None
        if uuid_str and uuid_str in by_uuid:
            idx = by_uuid[uuid_str]
        elif host in by_host:
            idx = by_host[host]

        if idx is not None:
            existing = merged[idx]
            if not existing.get("uuid") and uuid_str:
                existing["uuid"] = uuid_str
                by_uuid[uuid_str] = idx
            if not existing.get("model") and model:
                existing["model"] = model
            if existing.get("name", "").startswith("Chromecast (") and not name.startswith("Chromecast ("):
                existing["name"] = name
            sources = set(existing.get("sources") or [])
            sources.add(source)
            existing["sources"] = sorted(sources)
        else:
            entry = {
                "host": host,
                "port": port,
                "name": name,
                "model": model,
                "uuid": uuid_str,
                "sources": [source],
            }
            idx = len(merged)
            merged.append(entry)
            by_host[host] = idx
            if uuid_str:
                by_uuid[uuid_str] = idx

    return merged


async def _fetch_cast_http_metadata(
    session: aiohttp.ClientSession,
    host: str,
) -> dict[str, Any]:
    try:
        async with session.get(
            f"http://{host}:8008/setup/eureka_info?options=detail",
            timeout=aiohttp.ClientTimeout(total=1.0),
        ) as resp:
            if resp.status == 200:
                data = await resp.json(content_type=None)
                if isinstance(data, dict):
                    info = parse_eureka_info(data, host)
                    info["source"] = "tcp_scan"
                    return info
    except Exception:
        pass

    try:
        async with session.get(
            f"http://{host}:8008/ssdp/device-desc.xml",
            timeout=aiohttp.ClientTimeout(total=1.0),
        ) as resp:
            if resp.status == 200:
                text = await resp.text()
                info = parse_ssdp_device_desc(text, host)
                info["source"] = "tcp_scan"
                return info
    except Exception:
        pass

    return {
        "host": host,
        "port": 8009,
        "name": f"Chromecast ({host})",
        "model": None,
        "uuid": None,
        "source": "tcp_scan",
    }


async def probe_single_cast_ip(host: str, port: int = 8009) -> dict[str, Any] | None:
    valid_ip = validate_rfc1918_ip(host)
    try:
        _, writer = await asyncio.wait_for(
            asyncio.open_connection(valid_ip, port),
            timeout=0.5,
        )
        writer.close()
        with suppress(Exception):
            await writer.wait_closed()
    except Exception:
        return None

    async with aiohttp.ClientSession() as session:
        info = await _fetch_cast_http_metadata(session, valid_ip)
        info["port"] = port
        return info


async def scan_subnet_for_cast(
    subnet: ipaddress.IPv4Network,
    *,
    concurrency: int = 64,
    tcp_timeout: float = 0.35,
) -> list[dict[str, Any]]:
    sem = asyncio.Semaphore(concurrency)
    open_hosts: list[str] = []

    async def probe_host(ip_str: str) -> None:
        async with sem:
            try:
                _, writer = await asyncio.wait_for(
                    asyncio.open_connection(ip_str, 8009),
                    timeout=tcp_timeout,
                )
                writer.close()
                with suppress(Exception):
                    await writer.wait_closed()
                open_hosts.append(ip_str)
            except Exception:
                pass

    await asyncio.gather(*(probe_host(str(h)) for h in subnet.hosts()))
    if not open_hosts:
        return []

    async with aiohttp.ClientSession() as session:
        tasks = [_fetch_cast_http_metadata(session, ip_str) for ip_str in open_hosts]
        return list(await asyncio.gather(*tasks))


def _mdns_discover_sync(timeout: float = 2.5) -> list[dict[str, Any]]:
    try:
        import pychromecast
    except ImportError:
        return []

    devices: list[dict[str, Any]] = []
    browser = None
    try:
        chromecasts, browser = pychromecast.get_chromecasts(timeout=timeout)
        for cc in chromecasts:
            ci = cc.cast_info
            devices.append(
                {
                    "host": str(ci.host),
                    "port": int(ci.port or 8009),
                    "name": str(ci.friendly_name or f"Chromecast ({ci.host})"),
                    "model": str(ci.model_name) if ci.model_name else None,
                    "uuid": str(ci.uuid) if ci.uuid else None,
                    "source": "mdns",
                }
            )
    except Exception as exc:
        logger.debug("mDNS cast discovery failed: %s", exc)
    finally:
        if browser is not None:
            with suppress(Exception):
                browser.stop_discovery()
    return devices


async def discover_cast_devices(
    *,
    subnet_cidr: str | None = None,
    hint_ip: str | None = None,
) -> list[dict[str, Any]]:
    target_net: ipaddress.IPv4Network | None = None
    if subnet_cidr and subnet_cidr.strip():
        target_net = validate_rfc1918_cidr24(subnet_cidr)
    elif hint_ip and hint_ip.strip():
        try:
            ip = validate_rfc1918_ip(hint_ip)
            target_net = ipaddress.ip_network(f"{ip}/24", strict=False)  # type: ignore[assignment]
        except ValueError:
            target_net = None

    mdns_task = asyncio.to_thread(_mdns_discover_sync, 2.5)
    if target_net is not None:
        mdns_res, scan_res = await asyncio.gather(
            mdns_task,
            scan_subnet_for_cast(target_net),
        )
    else:
        mdns_res = await mdns_task
        scan_res = []

    return merge_discovered_devices(mdns_res, scan_res)


@dataclass
class CastSessionState:
    active: bool = False
    host: str | None = None
    port: int = 8009
    name: str | None = None
    uuid: str | None = None
    model: str | None = None
    media_url: str | None = None
    transport: str = "hls"
    resolution: str = "1080p"
    fps: int = 30
    latency_preset: str = "ultra_low"
    audio_output: str = "station"
    silent_audio_fallback: bool = False
    video_encoder: str = "libx264"
    started_at: float | None = None
    last_error: str | None = None


class CastManager:
    """Manages on-demand ffmpeg x11grab video stream + pychromecast session."""

    def __init__(
        self,
        *,
        hls_dir: Path | None = None,
        idle_timeout_sec: float = _CAST_IDLE_TIMEOUT_SEC,
        hls_ready_timeout_sec: float = 6.0,
        fmp4_ready_timeout_sec: float = 5.0,
        process_factory: Callable[..., Any] | None = None,
    ) -> None:
        self.hls_dir = hls_dir if hls_dir is not None else default_cast_hls_dir()
        self.idle_timeout_sec = idle_timeout_sec
        self.hls_ready_timeout_sec = hls_ready_timeout_sec
        self.fmp4_ready_timeout_sec = fmp4_ready_timeout_sec
        self._process_factory = process_factory
        self._lock = asyncio.Lock()
        self._session_gen: int = 0
        self._state = CastSessionState()
        self._proc: asyncio.subprocess.Process | None = None
        self._stderr_lines: deque[str] = deque(maxlen=64)
        self._encoder_stats: dict[str, Any] = _empty_encoder_stats()
        self._stderr_task: asyncio.Task[None] | None = None
        self._stdout_task: asyncio.Task[None] | None = None
        self._proc_watch_task: asyncio.Task[None] | None = None
        self._watchdog_task: asyncio.Task[None] | None = None
        self._stopping: bool = False
        self._init_segment: bytes | None = None
        self._init_ready = asyncio.Event()
        self._subscribers: set[asyncio.Queue[bytes | None]] = set()
        self._last_http_read_ts: float = 0.0
        self._cast_device: Any = None
        self._loop: asyncio.AbstractEventLoop | None = None
        self._duck_saved_volume: float | None = None
        self._duck_applied_volume: float | None = None

    @staticmethod
    def _read_cast_volume(cast: Any) -> float | None:
        status = getattr(cast, "status", None)
        raw = getattr(status, "volume_level", None)
        if raw is None or isinstance(raw, bool):
            return None
        try:
            val = float(raw)
        except (TypeError, ValueError):
            return None
        if not math.isfinite(val):
            return None
        return max(0.0, min(1.0, val))

    @staticmethod
    def _is_cast_muted(cast: Any) -> bool:
        status = getattr(cast, "status", None)
        return bool(getattr(status, "volume_muted", False))

    @staticmethod
    def _should_skip_restore_manual_change(
        cur: float | None, saved: float, applied: float | None
    ) -> bool:
        return (
            cur is not None
            and applied is not None
            and abs(cur - applied) > 0.06
            and abs(cur - saved) > 0.03
        )

    def is_ducked(self) -> bool:
        return self._duck_saved_volume is not None

    async def set_ducking(self, active: bool, factor: float = 0.20) -> dict[str, Any]:
        try:
            factor_val = float(factor)
        except (TypeError, ValueError, OverflowError):
            factor_val = 0.20
        if not math.isfinite(factor_val):
            factor_val = 0.20
        clamped_factor = max(0.05, min(0.80, factor_val))

        # Fast path: do not block /session/duck behind CastManager.start() holding self._lock
        # while self._cast_device is still None.
        if self._cast_device is None and (active or self._duck_saved_volume is None):
            if active:
                return {
                    "ok": True,
                    "ducked": False,
                    "mode": "cast",
                    "skipped": True,
                    "reason": "cast_audio_inactive",
                }
            return {
                "ok": True,
                "ducked": False,
                "mode": "cast",
                "restored": False,
                "reason": "not_ducked",
            }

        async with self._lock:
            if active:
                if (
                    not self._state.active
                    or self._state.audio_output != "cast"
                    or self._cast_device is None
                ):
                    return {
                        "ok": True,
                        "ducked": False,
                        "mode": "cast",
                        "skipped": True,
                        "reason": "cast_audio_inactive",
                    }
                if self._duck_saved_volume is not None:
                    return {
                        "ok": True,
                        "ducked": True,
                        "mode": "cast",
                        "already_ducked": True,
                        "saved_volume": self._duck_saved_volume,
                        "applied_volume": self._duck_applied_volume,
                    }
                cast = self._cast_device
                if self._is_cast_muted(cast):
                    return {
                        "ok": True,
                        "ducked": False,
                        "mode": "cast",
                        "skipped": True,
                        "reason": "tv_muted",
                    }
                cur = self._read_cast_volume(cast)
                if cur is None:
                    return {
                        "ok": True,
                        "ducked": False,
                        "mode": "cast",
                        "skipped": True,
                        "reason": "volume_unavailable",
                    }
                target = min(cur, max(0.05, round(cur * clamped_factor, 3)))
                if cur <= 0.0 or target >= cur - 1e-4:
                    return {
                        "ok": True,
                        "ducked": False,
                        "mode": "cast",
                        "skipped": True,
                        "reason": "volume_already_low",
                        "current_volume": cur,
                    }
                self._duck_saved_volume = cur
                try:
                    await asyncio.to_thread(cast.set_volume, target)
                except Exception as exc:
                    self._duck_saved_volume = None
                    self._duck_applied_volume = None
                    logger.warning("Failed to duck Cast volume to %.3f: %s", target, exc)
                    return {
                        "ok": False,
                        "ducked": False,
                        "mode": "cast",
                        "error": str(exc),
                    }
                self._duck_applied_volume = target
                return {
                    "ok": True,
                    "ducked": True,
                    "mode": "cast",
                    "saved_volume": cur,
                    "applied_volume": target,
                    "factor": clamped_factor,
                }

            if self._duck_saved_volume is None:
                self._duck_applied_volume = None
                return {
                    "ok": True,
                    "ducked": False,
                    "mode": "cast",
                    "restored": False,
                    "reason": "not_ducked",
                }

            saved = self._duck_saved_volume
            applied = self._duck_applied_volume
            self._duck_saved_volume = None
            self._duck_applied_volume = None

            cast = self._cast_device
            if cast is None:
                return {
                    "ok": True,
                    "ducked": False,
                    "mode": "cast",
                    "restored": False,
                    "reason": "cast_device_gone",
                    "saved_volume": saved,
                }

            if self._is_cast_muted(cast):
                logger.info("Skipping Cast ducking restore: TV is muted (saved=%.3f)", saved)
                return {
                    "ok": True,
                    "ducked": False,
                    "mode": "cast",
                    "restored": False,
                    "reason": "tv_muted",
                    "saved_volume": saved,
                }

            cur = self._read_cast_volume(cast)
            if self._should_skip_restore_manual_change(cur, saved, applied):
                logger.info(
                    "Skipping Cast ducking restore: volume changed manually "
                    "(applied=%.3f, current=%.3f, saved=%.3f)",
                    applied,
                    cur,
                    saved,
                )
                return {
                    "ok": True,
                    "ducked": False,
                    "mode": "cast",
                    "restored": False,
                    "user_changed_volume": True,
                    "current_volume": cur,
                    "applied_volume": applied,
                    "saved_volume": saved,
                }

            try:
                await asyncio.to_thread(cast.set_volume, saved)
            except Exception as exc:
                logger.warning("Failed to restore Cast volume to %.3f: %s", saved, exc)
                return {
                    "ok": False,
                    "ducked": False,
                    "mode": "cast",
                    "restored": False,
                    "saved_volume": saved,
                    "error": str(exc),
                }
            return {
                "ok": True,
                "ducked": False,
                "mode": "cast",
                "restored": True,
                "saved_volume": saved,
            }

    def status_dict(self) -> dict[str, Any]:
        return {
            "active": self._state.active,
            "host": self._state.host,
            "port": self._state.port,
            "name": self._state.name,
            "uuid": self._state.uuid,
            "model": self._state.model,
            "transport": self._state.transport,
            "resolution": self._state.resolution,
            "fps": self._state.fps,
            "latency_preset": self._state.latency_preset,
            "audio_output": self._state.audio_output,
            "silent_audio_fallback": self._state.silent_audio_fallback,
            "video_encoder": self._state.video_encoder,
            "uptime_sec": int(max(0.0, time.monotonic() - self._state.started_at))
            if self._state.active and self._state.started_at
            else 0,
            "last_error": self._state.last_error,
            "ffmpeg_running": self._proc is not None and self._proc.returncode is None,
            "ffmpeg_stderr_tail": list(self._stderr_lines)[-10:],
            "encoder_stats": dict(self._encoder_stats),
        }

    def touch_http_read(self) -> None:
        self._last_http_read_ts = time.monotonic()

    async def start(
        self,
        *,
        host: str,
        port: int = 8009,
        uuid: str | None = None,
        model: str | None = None,
        name: str | None = None,
        media_url: str,
        transport: str = "hls",
        resolution: str = "1080p",
        fps: int = 30,
        latency_preset: str = "ultra_low",
        audio_output: str = "station",
        silent_audio_fallback: bool = False,
    ) -> dict[str, Any]:
        valid_host = validate_rfc1918_ip(host)
        resolved_transport = resolve_cast_transport(transport, latency_preset)
        resolved_audio_output = resolve_cast_audio_output(audio_output)

        async with self._lock:
            self._loop = asyncio.get_running_loop()
            target_port = int(port or 8009)
            prev_target = (
                (self._state.host, self._state.port)
                if (self._state.active or self._cast_device is not None) and self._state.host
                else None
            )
            switching_tv = prev_target is not None and prev_target != (valid_host, target_port)
            await self._stop_unlocked(stop_cast_app=switching_tv)

            encoder_name, vaapi_device = await asyncio.to_thread(resolve_video_encoder)
            attempts: list[tuple[str, str | None]] = [(encoder_name, vaapi_device)]
            if encoder_name == "h264_vaapi":
                attempts.append(("libx264", None))

            current_gen = self._session_gen
            try:
                for attempt_idx, (attempt_encoder, attempt_vaapi_device) in enumerate(attempts):
                    self._session_gen += 1
                    current_gen = self._session_gen
                    self._init_segment = None
                    self._init_ready = asyncio.Event()
                    self._stderr_lines.clear()
                    self._encoder_stats = _empty_encoder_stats()
                    self._last_http_read_ts = time.monotonic()

                    if resolved_transport == "hls":
                        shutil.rmtree(self.hls_dir, ignore_errors=True)
                        self.hls_dir.mkdir(parents=True, exist_ok=True)

                    cmd = build_ffmpeg_cast_command(
                        display=os.environ.get("DISPLAY", ":99"),
                        resolution=resolution,
                        fps=fps,
                        latency_preset=latency_preset,
                        transport=resolved_transport,
                        audio_output=resolved_audio_output,
                        silent_audio_fallback=silent_audio_fallback,
                        hls_dir=self.hls_dir,
                        encoder=attempt_encoder,
                        vaapi_device=attempt_vaapi_device,
                    )

                    stdout_mode = asyncio.subprocess.PIPE if resolved_transport == "fmp4" else asyncio.subprocess.DEVNULL
                    if self._process_factory is not None:
                        self._proc = await self._process_factory(
                            *cmd,
                            stdout=stdout_mode,
                            stderr=asyncio.subprocess.PIPE,
                            start_new_session=True,
                        )
                    else:
                        self._proc = await asyncio.create_subprocess_exec(
                            *cmd,
                            stdout=stdout_mode,
                            stderr=asyncio.subprocess.PIPE,
                            start_new_session=True,
                        )

                    self._stderr_task = asyncio.create_task(self._drain_stderr(self._proc))
                    if resolved_transport == "fmp4" and self._proc.stdout is not None:
                        self._stdout_task = asyncio.create_task(self._fanout_fmp4(self._proc.stdout))
                    self._proc_watch_task = asyncio.create_task(
                        self._watch_ffmpeg_exit(self._proc, current_gen)
                    )

                    self._state = CastSessionState(
                        active=True,
                        host=valid_host,
                        port=target_port,
                        name=name or f"Chromecast ({valid_host})",
                        uuid=uuid,
                        model=model,
                        media_url=media_url,
                        transport=resolved_transport,
                        resolution=resolution,
                        fps=fps,
                        latency_preset=latency_preset,
                        audio_output=resolved_audio_output,
                        silent_audio_fallback=silent_audio_fallback,
                        video_encoder=attempt_encoder,
                        started_at=time.monotonic(),
                        last_error=None,
                    )
                    self._watchdog_task = asyncio.create_task(self._idle_watchdog())

                    try:
                        if resolved_transport == "hls":
                            await self._wait_for_hls_ready()
                        else:
                            await self._wait_for_fmp4_ready()
                        break
                    except Exception as exc:
                        if (
                            attempt_encoder == "h264_vaapi"
                            and attempt_idx + 1 < len(attempts)
                        ):
                            if attempt_vaapi_device:
                                _VAAPI_PROBE_CACHE[attempt_vaapi_device] = False
                            logger.warning(
                                "Cast h264_vaapi failed before first segment; retrying once with libx264: %s",
                                exc,
                            )
                            await self._stop_unlocked(stop_cast_app=False)
                            continue
                        raise

                cast_dev = await asyncio.to_thread(
                    self._launch_cast_playback_sync,
                    valid_host,
                    target_port,
                    uuid,
                    model,
                    self._state.name or valid_host,
                    media_url,
                    resolved_transport,
                    current_gen,
                )
                self._cast_device = cast_dev
            except Exception as exc:
                err_msg = str(exc)
                logger.warning("Cast playback launch failed: %s", err_msg)
                await self._stop_unlocked(stop_cast_app=False)
                self._state.last_error = err_msg
                raise RuntimeError(err_msg) from exc

            return self.status_dict()

    async def stop(self) -> dict[str, Any]:
        async with self._lock:
            await self._stop_unlocked(stop_cast_app=True)
            return self.status_dict()

    async def stop_if_generation(
        self,
        gen: int,
        *,
        error_message: str | None = None,
    ) -> dict[str, Any]:
        async with self._lock:
            if self._session_gen != gen:
                return self.status_dict()
            await self._stop_unlocked(stop_cast_app=True)
            if error_message:
                self._state.last_error = error_message
            return self.status_dict()

    def _stderr_tail_str(self) -> str:
        if not self._stderr_lines:
            return "(no ffmpeg stderr)"
        return " | ".join(list(self._stderr_lines)[-5:])

    async def _wait_for_hls_ready(self) -> None:
        deadline = time.monotonic() + self.hls_ready_timeout_sec
        playlist = self.hls_dir / "index.m3u8"
        while True:
            if self._proc is not None and self._proc.returncode is not None:
                await asyncio.sleep(0.01)
                raise RuntimeError(
                    f"ffmpeg exited early (code={self._proc.returncode}): {self._stderr_tail_str()}"
                )
            if playlist.is_file():
                try:
                    if playlist.stat().st_size > 0:
                        text = playlist.read_text(encoding="utf-8", errors="replace")
                        for raw_line in text.splitlines():
                            line = raw_line.strip()
                            if not line or line.startswith("#"):
                                continue
                            if line.endswith((".ts", ".m4s")) and is_valid_hls_filename(line):
                                seg_path = self.hls_dir / line
                                if seg_path.is_file() and seg_path.stat().st_size > 0:
                                    return
                except OSError:
                    pass
            if time.monotonic() >= deadline:
                raise RuntimeError(
                    f"HLS playlist/segment not ready within {self.hls_ready_timeout_sec:.1f}s: {self._stderr_tail_str()}"
                )
            await asyncio.sleep(0.05)

    async def _wait_for_fmp4_ready(self) -> None:
        deadline = time.monotonic() + self.fmp4_ready_timeout_sec
        while True:
            if self._init_segment:
                return
            if self._proc is not None and self._proc.returncode is not None:
                await asyncio.sleep(0.01)
                raise RuntimeError(
                    f"ffmpeg exited early (code={self._proc.returncode}): {self._stderr_tail_str()}"
                )
            if self._init_ready.is_set() and not self._init_segment:
                raise RuntimeError(
                    f"fMP4 init segment unavailable: {self._stderr_tail_str()}"
                )
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise RuntimeError(
                    f"fMP4 init segment not ready within {self.fmp4_ready_timeout_sec:.1f}s: {self._stderr_tail_str()}"
                )
            try:
                await asyncio.wait_for(self._init_ready.wait(), timeout=min(0.05, remaining))
            except asyncio.TimeoutError:
                pass

    async def _watch_ffmpeg_exit(
        self,
        proc: asyncio.subprocess.Process,
        gen: int,
    ) -> None:
        try:
            rc = await proc.wait()
            if self._stderr_task is not None:
                with suppress(asyncio.TimeoutError, asyncio.CancelledError, Exception):
                    await asyncio.wait_for(asyncio.shield(self._stderr_task), timeout=0.2)
            tail = self._stderr_tail_str()
            logger.warning("Cast ffmpeg (gen=%s) exited with code=%s: %s", gen, rc, tail)
            async with self._lock:
                if self._session_gen != gen or self._stopping:
                    return
                err_msg = f"ffmpeg exited unexpectedly (code={rc}): {tail}"
                await self._stop_unlocked(stop_cast_app=True)
                self._state.last_error = err_msg
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            logger.debug("ffmpeg watcher (gen=%s) ended: %s", gen, exc)

    async def _stop_unlocked(self, *, stop_cast_app: bool) -> None:
        self._stopping = True
        try:
            self._session_gen += 1
            cur = asyncio.current_task()
            for task in (
                self._watchdog_task,
                self._proc_watch_task,
                self._stdout_task,
                self._stderr_task,
            ):
                if task is not None and task is not cur:
                    task.cancel()
                    with suppress(asyncio.CancelledError, Exception):
                        await task
            self._watchdog_task = None
            self._proc_watch_task = None
            self._stdout_task = None
            self._stderr_task = None

            if self._proc is not None:
                proc = self._proc
                self._proc = None
                if proc.returncode is None:
                    with suppress(ProcessLookupError, PermissionError):
                        os.killpg(proc.pid, signal.SIGTERM)
                    try:
                        await asyncio.wait_for(proc.wait(), timeout=2.0)
                    except asyncio.TimeoutError:
                        with suppress(ProcessLookupError, PermissionError):
                            os.killpg(proc.pid, signal.SIGKILL)
                        with suppress(asyncio.TimeoutError, Exception):
                            await asyncio.wait_for(proc.wait(), timeout=2.0)

            for q in list(self._subscribers):
                with suppress(asyncio.QueueFull):
                    q.put_nowait(None)
            self._subscribers.clear()
            self._init_segment = None
            self._init_ready.set()

            saved_duck_vol = self._duck_saved_volume
            applied_duck_vol = self._duck_applied_volume
            self._duck_saved_volume = None
            self._duck_applied_volume = None

            if self._cast_device is not None:
                dev = self._cast_device
                self._cast_device = None
                if saved_duck_vol is not None and not self._is_cast_muted(dev):
                    cur_vol = self._read_cast_volume(dev)
                    if not self._should_skip_restore_manual_change(
                        cur_vol, saved_duck_vol, applied_duck_vol
                    ):
                        try:
                            await asyncio.to_thread(dev.set_volume, saved_duck_vol)
                        except Exception as exc:
                            logger.warning(
                                "Best-effort Cast volume restore on stop failed: %s", exc
                            )
                if stop_cast_app:
                    with suppress(Exception):
                        await asyncio.to_thread(self._stop_cast_device_sync, dev)
                else:
                    with suppress(Exception):
                        await asyncio.to_thread(self._disconnect_cast_device_sync, dev)

            shutil.rmtree(self.hls_dir, ignore_errors=True)
            self._state.active = False
            self._state.started_at = None
            self._encoder_stats = _empty_encoder_stats()
        finally:
            self._stopping = False

    def _consume_stderr_line(self, text: str, pending_progress: dict[str, str]) -> None:
        if _STATS_LINE_RE.match(text):
            fps_m = re.search(r"\bfps=\s*([^\s]+)", text)
            speed_m = re.search(r"\bspeed=\s*([^\s]+)", text)
            bitrate_m = re.search(r"\bbitrate=\s*([^\s]+)", text)
            drop_m = re.search(r"\bdrop=\s*(\d+)", text)
            dup_m = re.search(r"\bdup=\s*(\d+)", text)
            self._encoder_stats = {
                "fps": _parse_optional_float(fps_m.group(1)) if fps_m else None,
                "speed": _parse_optional_float(speed_m.group(1), strip_suffixes=("x",))
                if speed_m
                else None,
                "bitrate_kbps": _parse_optional_float(
                    bitrate_m.group(1), strip_suffixes=("kbits/s", "kbps")
                )
                if bitrate_m
                else None,
                "dropped_frames": int(drop_m.group(1)) if drop_m else 0,
                "dup_frames": int(dup_m.group(1)) if dup_m else 0,
                "updated_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
            }
            return

        key, sep, val = text.partition("=")
        if sep == "=" and (key in _PROGRESS_KEYS or key.startswith("stream_")):
            pending_progress[key] = val.strip()
            if key == "progress":
                drop_raw = pending_progress.get("drop_frames", "0")
                dup_raw = pending_progress.get("dup_frames", "0")
                try:
                    dropped_frames = int(drop_raw)
                except ValueError:
                    dropped_frames = 0
                try:
                    dup_frames = int(dup_raw)
                except ValueError:
                    dup_frames = 0
                self._encoder_stats = {
                    "fps": _parse_optional_float(pending_progress.get("fps", "")),
                    "speed": _parse_optional_float(
                        pending_progress.get("speed", ""), strip_suffixes=("x",)
                    ),
                    "bitrate_kbps": _parse_optional_float(
                        pending_progress.get("bitrate", ""),
                        strip_suffixes=("kbits/s", "kbps"),
                    ),
                    "dropped_frames": dropped_frames,
                    "dup_frames": dup_frames,
                    "updated_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
                }
                pending_progress.clear()
            return

        self._stderr_lines.append(text)

    async def _drain_stderr(self, proc: asyncio.subprocess.Process) -> None:
        if proc.stderr is None:
            return
        buf = bytearray()
        pending_progress: dict[str, str] = {}
        try:
            while True:
                chunk = await proc.stderr.read(4096)
                if not chunk:
                    break
                buf.extend(chunk)
                while True:
                    cr_idx = buf.find(b"\r")
                    lf_idx = buf.find(b"\n")
                    if cr_idx == -1 and lf_idx == -1:
                        break
                    if cr_idx == -1:
                        sep_idx = lf_idx
                    elif lf_idx == -1:
                        sep_idx = cr_idx
                    else:
                        sep_idx = min(cr_idx, lf_idx)
                    raw_line = bytes(buf[:sep_idx])
                    del buf[: sep_idx + 1]
                    text = raw_line.decode("utf-8", errors="replace").strip()
                    if text:
                        self._consume_stderr_line(text, pending_progress)
            if buf:
                text = bytes(buf).decode("utf-8", errors="replace").strip()
                if text:
                    self._consume_stderr_line(text, pending_progress)
        except asyncio.CancelledError:
            raise
        except Exception:
            pass

    @staticmethod
    def _parse_next_bmff_box(buf: bytearray) -> tuple[bytes, bytes] | None:
        if len(buf) < 8:
            return None
        size32 = int.from_bytes(buf[0:4], "big")
        box_type = bytes(buf[4:8])
        if size32 == 1:
            if len(buf) < 16:
                return None
            box_size = int.from_bytes(buf[8:16], "big")
            if box_size < 16:
                raise ValueError(f"Invalid 64-bit ISO-BMFF box size: {box_size}")
        else:
            box_size = size32
            if box_size < 8:
                raise ValueError(f"Invalid ISO-BMFF box size: {box_size}")
        if len(buf) < box_size:
            return None
        box_bytes = bytes(buf[:box_size])
        del buf[:box_size]
        return box_type, box_bytes

    async def _fanout_fmp4(self, stdout: asyncio.StreamReader) -> None:
        """Parse fMP4 ISO-BMFF boxes so init (ftyp+moov) and moof+mdat fragments stay box-aligned."""
        buf = bytearray()
        init_boxes = bytearray()
        frag_buf = bytearray()
        init_done = False
        saw_moof = False

        try:
            while True:
                chunk = await stdout.read(32768)
                if not chunk:
                    break
                buf.extend(chunk)

                while True:
                    parsed = self._parse_next_bmff_box(buf)
                    if parsed is None:
                        break
                    box_type, box_bytes = parsed

                    if not init_done:
                        init_boxes.extend(box_bytes)
                        if box_type == b"moov" or box_type not in {b"ftyp", b"free", b"skip"}:
                            self._init_segment = bytes(init_boxes)
                            self._init_ready.set()
                            init_done = True
                    else:
                        frag_buf.extend(box_bytes)
                        if box_type == b"moof":
                            saw_moof = True
                        elif box_type == b"mdat" and saw_moof:
                            self._broadcast_chunk(bytes(frag_buf))
                            frag_buf.clear()
                            saw_moof = False
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            logger.debug("fMP4 fanout ended: %s", exc)
        finally:
            self._init_ready.set()
            for q in list(self._subscribers):
                with suppress(asyncio.QueueFull):
                    q.put_nowait(None)

    def _broadcast_chunk(self, data: bytes) -> None:
        if not data:
            return
        for q in list(self._subscribers):
            if q.full():
                with suppress(asyncio.QueueEmpty):
                    q.get_nowait()
            with suppress(asyncio.QueueFull):
                q.put_nowait(data)

    async def subscribe_fmp4(self) -> tuple[bytes, asyncio.Queue[bytes | None]]:
        if not self._state.active or self._proc is None or self._proc.returncode is not None:
            raise RuntimeError("cast_session_inactive")
        self.touch_http_read()
        await asyncio.wait_for(self._init_ready.wait(), timeout=6.0)
        if not self._state.active or self._proc is None or self._proc.returncode is not None:
            raise RuntimeError("cast_session_inactive")
        if not self._init_segment:
            raise RuntimeError("fmp4_init_segment_unavailable")
        q: asyncio.Queue[bytes | None] = asyncio.Queue(maxsize=64)
        self._subscribers.add(q)
        return self._init_segment, q

    def unsubscribe_fmp4(self, q: asyncio.Queue[bytes | None]) -> None:
        self._subscribers.discard(q)

    async def _idle_watchdog(self) -> None:
        try:
            while self._state.active:
                await asyncio.sleep(5.0)
                if not self._state.active:
                    break
                if (time.monotonic() - self._last_http_read_ts) > self.idle_timeout_sec:
                    logger.info("Cast stream idle for >%ss; stopping encoder", self.idle_timeout_sec)
                    await self.stop()
                    break
        except asyncio.CancelledError:
            raise

    def _launch_cast_playback_sync(
        self,
        host: str,
        port: int,
        uuid_str: str | None,
        model: str | None,
        name: str,
        media_url: str,
        transport: str,
        session_gen: int,
    ) -> Any:
        import pychromecast

        uuid_obj = None
        if uuid_str:
            with suppress(Exception):
                uuid_obj = uuid_mod.UUID(uuid_str)

        cast = pychromecast.get_chromecast_from_host(
            (host, port, uuid_obj, model, name),
            timeout=6.0,
        )
        cast.wait(timeout=6.0)

        listener = self._make_media_listener(session_gen, media_url)
        mc = cast.media_controller
        mc.register_status_listener(listener)
        content_type = "application/vnd.apple.mpegurl" if transport == "hls" else "video/mp4"
        listener.mark_play_sent()
        mc.play_media(
            media_url,
            content_type,
            title="ENGRAM Browser",
            stream_type="LIVE",
        )
        mc.block_until_active(timeout=8.0)
        return cast

    def _make_media_listener(self, session_gen: int, media_url: str) -> Any:
        loop = self._loop
        manager_ref = self

        class _MediaListener:
            def __init__(self, gen: int, expected_url: str) -> None:
                self._gen = gen
                self._expected_url = expected_url
                self._saw_playing = False
                self._play_sent = False

            def mark_play_sent(self) -> None:
                self._play_sent = True

            def new_media_status(self, status: Any) -> None:
                ps = getattr(status, "player_state", None)
                idle_reason = getattr(status, "idle_reason", None)
                content_id = getattr(status, "content_id", None)
                if ps in {"PLAYING", "BUFFERING"}:
                    self._saw_playing = True
                elif ps == "IDLE" and idle_reason in {"ERROR", "CANCELLED", "INTERRUPTED"}:
                    if (
                        not self._saw_playing
                        and not self._play_sent
                        and content_id is not None
                        and content_id != self._expected_url
                    ):
                        return
                    err_msg = f"Cast receiver playback {str(idle_reason).lower()} (player_state={ps})"
                    if loop is not None and not loop.is_closed():
                        asyncio.run_coroutine_threadsafe(
                            manager_ref.stop_if_generation(self._gen, error_message=err_msg),
                            loop,
                        )
                elif self._saw_playing and ps in {"IDLE", "UNKNOWN"}:
                    if loop is not None and not loop.is_closed():
                        asyncio.run_coroutine_threadsafe(
                            manager_ref.stop_if_generation(self._gen),
                            loop,
                        )

        return _MediaListener(session_gen, media_url)

    @staticmethod
    def _disconnect_cast_device_sync(cast: Any) -> None:
        with suppress(Exception):
            cast.disconnect(timeout=2.0)

    @staticmethod
    def _stop_cast_device_sync(cast: Any) -> None:
        with suppress(Exception):
            cast.media_controller.stop()
        with suppress(Exception):
            cast.quit_app()
        with suppress(Exception):
            cast.disconnect(timeout=2.0)
