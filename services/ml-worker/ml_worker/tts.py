"""Local CPU/ONNX Russian TTS adapters (Supertonic 3 default, plus Silero TTS and Piper ONNX)."""

from __future__ import annotations

import importlib.util
import io
import json
import logging
import math
import os
import shutil
import threading
import time
import urllib.request
import wave
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import numpy as np

logger = logging.getLogger(__name__)

SILERO_TTS_RU_V4_URL = "https://models.silero.ai/models/tts/ru/v4_ru.pt"
MAX_DEFAULT_TTS_SAMPLE_RATE = 44100
SILERO_SUPPORTED_SAMPLE_RATES = (8000, 24000, 48000)
PIPER_DEFAULT_SAMPLE_RATE = 22050

SUPERTONIC_DEFAULT_MODEL = "supertonic-3"
SUPERTONIC_VOICES = ("M1", "M2", "M3", "M4", "M5", "F1", "F2", "F3", "F4", "F5")
SUPERTONIC_DEFAULT_VOICE = "F4"
SUPERTONIC_DEFAULT_LANG = "ru"
SUPERTONIC_MIN_SPEED = 0.7
SUPERTONIC_MAX_SPEED = 2.0
SUPERTONIC_DEFAULT_SPEED = 1.05
SUPERTONIC_MIN_STEPS = 1
SUPERTONIC_MAX_STEPS = 100
SUPERTONIC_DEFAULT_STEPS = 7
SUPERTONIC_NATIVE_SAMPLE_RATE = 44100
SUPERTONIC_SUPPORTED_SAMPLE_RATES = (16000, 22050, 24000, 44100)
SILENCE_TRIM_THRESHOLD_MIN = 0.001
SILENCE_TRIM_THRESHOLD_MAX = 0.1
SILENCE_TRIM_THRESHOLD_DEFAULT = 0.008
SILENCE_TRIM_LEAD_PAD_MS_MIN = 0.0
SILENCE_TRIM_LEAD_PAD_MS_MAX = 200.0
SILENCE_TRIM_LEAD_PAD_MS_DEFAULT = 30.0
SILENCE_TRIM_TRAIL_PAD_MS_MIN = 0.0
SILENCE_TRIM_TRAIL_PAD_MS_MAX = 300.0
SILENCE_TRIM_TRAIL_PAD_MS_DEFAULT = 50.0
SILENCE_TRIM_FADE_MS_MIN = 0.0
SILENCE_TRIM_FADE_MS_MAX = 50.0
SILENCE_TRIM_FADE_MS_DEFAULT = 5.0


def _download_file_atomic(url: str, dest: Path, *, timeout_sec: float = 60.0) -> bool:
    tmp = dest.with_suffix(dest.suffix + ".tmp")
    try:
        dest.parent.mkdir(parents=True, exist_ok=True)
        with urllib.request.urlopen(url, timeout=timeout_sec) as resp, tmp.open("wb") as out:
            shutil.copyfileobj(resp, out)
        tmp.replace(dest)
        return True
    except Exception as exc:
        logger.warning("Failed to download %s -> %s: %s", url, dest, exc)
        tmp.unlink(missing_ok=True)
        return False


def best_tts_sample_rate(
    supported_rates: tuple[int, ...] | list[int],
    *,
    max_rate: int = MAX_DEFAULT_TTS_SAMPLE_RATE,
) -> int:
    """Pick the highest engine-supported sample rate up to `max_rate` Hz (default 44100 Hz)."""
    rates = sorted({int(r) for r in supported_rates if int(r) > 0})
    if not rates:
        raise ValueError("supported_rates must contain at least one positive sample rate")
    eligible = [r for r in rates if r <= max_rate]
    return eligible[-1] if eligible else rates[0]


def resolve_tts_num_threads() -> int:
    """Resolve CPU thread count for local TTS from TTS_NUM_THREADS or a safe auto-default."""
    raw = os.environ.get("TTS_NUM_THREADS", "").strip()
    if raw:
        try:
            val = int(raw)
            if val > 0:
                return val
        except ValueError:
            pass
    return max(1, min(4, os.cpu_count() or 2))


@dataclass(frozen=True)
class TTSAudio:
    pcm16: bytes
    sample_rate: int
    engine: str
    latency_ms: float


def _synthetic_placeholder_pcm(text: str, sample_rate: int) -> bytes:
    """Short gentle tone fallback when TTS weights are absent in dev/test."""
    duration_sec = min(1.5, max(0.15, len(text) * 0.01))
    num_samples = int(sample_rate * duration_sec)
    t = np.linspace(0.0, duration_sec, num_samples, endpoint=False, dtype=np.float32)
    wave_data = (0.02 * np.sin(2.0 * np.pi * 440.0 * t) * 32767.0).astype(np.int16)
    return wave_data.tobytes()


class SileroTTS:
    """Silero TTS v4 `ru_RU` (speaker `baya` by default), CPU only."""

    def __init__(
        self,
        *,
        speaker: str = "baya",
        models_dir: Path | None = None,
        num_threads: int | None = None,
    ) -> None:
        self._speaker = speaker
        self._sample_rate = best_tts_sample_rate(SILERO_SUPPORTED_SAMPLE_RATES)
        self._models_dir = models_dir
        self._num_threads = (
            num_threads if (num_threads is not None and num_threads > 0) else resolve_tts_num_threads()
        )
        self._model: Any | None = None
        self._load_lock = threading.Lock()

    @property
    def name(self) -> str:
        return f"silero:{self._speaker}"

    @property
    def speaker(self) -> str:
        return self._speaker

    @property
    def sample_rate(self) -> int:
        return self._sample_rate

    def set_speaker(self, speaker: str) -> None:
        cleaned = speaker.strip()
        if not cleaned:
            raise ValueError("Silero speaker must be non-empty")
        with self._load_lock:
            self._speaker = cleaned

    def is_available(self) -> tuple[bool, str]:
        if importlib.util.find_spec("torch") is None:
            return (
                False,
                "PyTorch CPU is not installed for Silero TTS (install optional extra 'voice' or use TTS_ENGINE=piper).",
            )
        model_file = (self._models_dir / "v4_ru.pt") if self._models_dir else None
        if model_file and model_file.is_file():
            return True, f"loaded local weights ({model_file})"
        return True, f"ready (lazy load into {self._models_dir or 'torch hub cache'})"

    def _ensure_loaded(self) -> Any:
        if self._model is not None:
            return self._model
        with self._load_lock:
            if self._model is not None:
                return self._model
            import torch

            torch.set_num_threads(self._num_threads)
            if self._models_dir is not None:
                self._models_dir.mkdir(parents=True, exist_ok=True)
                local_pt = self._models_dir / "v4_ru.pt"
                if not local_pt.is_file():
                    logger.info("Downloading Silero TTS v4_ru weights to %s ...", local_pt)
                    _download_file_atomic(SILERO_TTS_RU_V4_URL, local_pt, timeout_sec=60.0)
                if local_pt.is_file():
                    self._model = torch.package.PackageImporter(str(local_pt)).load_pickle(
                        "tts_models", "model"
                    )
                    self._model.to(torch.device("cpu"))
                    return self._model
                torch.hub.set_dir(str(self._models_dir / "torch_hub"))
            model, _ = torch.hub.load(
                repo_or_dir="snakers4/silero-models",
                model="silero_tts",
                language="ru",
                speaker="v4_ru",
                trust_repo=True,
            )
            model.to(torch.device("cpu"))
            self._model = model
            return self._model

    def warmup(self) -> bool:
        ok, _ = self.is_available()
        if not ok:
            return False
        # Warm up both a short phrase and a typical first-sentence length so PyTorch JIT
        # traces kernels at startup instead of paying a ~400–1100 ms penalty on the first turn.
        self.synthesize_sync("Привет.")
        self.synthesize_sync("Проверяю состояние и настройки умного дома.")
        return True

    def synthesize_sync(self, text: str) -> TTSAudio:
        started = time.perf_counter()
        ok, _ = self.is_available()
        if not ok:
            logger.warning("Silero TTS weights/torch unavailable; emitting fallback PCM.")
            pcm = _synthetic_placeholder_pcm(text, self._sample_rate)
        else:
            model = self._ensure_loaded()
            try:
                audio_tensor = model.apply_tts(
                    text=text, speaker=self._speaker, sample_rate=self._sample_rate
                )
            except ValueError as exc:
                logger.warning(
                    "Silero TTS rejected text (len=%d, preview=%r): %s; returning 20 ms silence.",
                    len(text),
                    text[:80],
                    exc,
                )
                pcm = bytes(max(1, self._sample_rate // 50) * 2)
            else:
                arr = np.clip(audio_tensor.cpu().numpy(), -1.0, 1.0)
                pcm = (arr * 32767.0).astype(np.int16).tobytes()
        elapsed_ms = (time.perf_counter() - started) * 1000.0
        return TTSAudio(
            pcm16=pcm, sample_rate=self._sample_rate, engine=self.name, latency_ms=elapsed_ms
        )


class PiperOnnxTTS:
    """Piper ONNX CPU fallback for ultra-low-latency Russian TTS."""

    def __init__(
        self,
        *,
        voice_name: str = "ru_RU-dmitri-medium",
        models_dir: Path | None = None,
    ) -> None:
        self._voice_name = voice_name
        self._models_dir = models_dir
        self._sample_rate = best_tts_sample_rate((self._detect_model_sample_rate(),))
        self._voice: Any | None = None
        self._load_lock = threading.Lock()

    @property
    def name(self) -> str:
        return f"piper:{self._voice_name}"

    @property
    def speaker(self) -> str:
        return self._voice_name

    @property
    def sample_rate(self) -> int:
        return self._sample_rate

    def _model_path(self) -> Path | None:
        if self._models_dir is None:
            return None
        return self._models_dir / f"{self._voice_name}.onnx"

    def _detect_model_sample_rate(self) -> int:
        model_path = self._model_path()
        if model_path is None:
            return PIPER_DEFAULT_SAMPLE_RATE
        cfg_path = model_path.with_suffix(model_path.suffix + ".json")
        if not cfg_path.is_file():
            return PIPER_DEFAULT_SAMPLE_RATE
        try:
            data = json.loads(cfg_path.read_text(encoding="utf-8"))
            sr = int(data.get("audio", {}).get("sample_rate", 0))
            if sr > 0:
                return sr
        except Exception:
            pass
        return PIPER_DEFAULT_SAMPLE_RATE

    def is_available(self) -> tuple[bool, str]:
        if importlib.util.find_spec("piper") is None:
            return False, "Package 'piper-tts' is not installed."
        model_path = self._model_path()
        if model_path and not model_path.is_file():
            return False, f"Piper ONNX model not found at {model_path}."
        return True, f"ready ({model_path})"

    def _ensure_loaded(self) -> Any:
        if self._voice is not None:
            return self._voice
        with self._load_lock:
            if self._voice is not None:
                return self._voice
            ok, detail = self.is_available()
            if not ok:
                raise RuntimeError(detail)
            from piper.voice import PiperVoice

            model_path = self._model_path()
            assert model_path is not None
            self._voice = PiperVoice.load(str(model_path))
            cfg_sr = getattr(getattr(self._voice, "config", None), "sample_rate", None)
            if isinstance(cfg_sr, int) and cfg_sr > 0:
                self._sample_rate = cfg_sr
            return self._voice

    def warmup(self) -> bool:
        ok, _ = self.is_available()
        if not ok:
            return False
        self.synthesize_sync("Привет.")
        return True

    def synthesize_sync(self, text: str) -> TTSAudio:
        started = time.perf_counter()
        sample_rate = self._sample_rate
        if self._voice is not None:
            voice = self._voice
        else:
            ok, _ = self.is_available()
            if not ok:
                logger.warning("Piper ONNX unavailable; emitting fallback PCM.")
                pcm = _synthetic_placeholder_pcm(text, self._sample_rate)
                elapsed_ms = (time.perf_counter() - started) * 1000.0
                return TTSAudio(
                    pcm16=pcm, sample_rate=sample_rate, engine=self.name, latency_ms=elapsed_ms
                )
            voice = self._ensure_loaded()

        if hasattr(voice, "synthesize_wav"):
            buf = io.BytesIO()
            with wave.open(buf, "wb") as wav_writer:
                voice.synthesize_wav(text, wav_writer)
            buf.seek(0)
            with wave.open(buf, "rb") as wav_reader:
                sample_rate = wav_reader.getframerate() or self._sample_rate
                pcm = wav_reader.readframes(wav_reader.getnframes())
        elif hasattr(voice, "synthesize_stream_raw"):
            chunks = [bytes(raw) for raw in voice.synthesize_stream_raw(text)]
            pcm = b"".join(chunks)
        elif hasattr(voice, "synthesize"):
            chunks = []
            for chunk in voice.synthesize(text):
                if hasattr(chunk, "audio_int16_bytes"):
                    chunks.append(bytes(chunk.audio_int16_bytes))
                    if getattr(chunk, "sample_rate", None):
                        sample_rate = int(chunk.sample_rate)
                else:
                    chunks.append(bytes(chunk))
            pcm = b"".join(chunks)
        else:
            raise RuntimeError("Loaded PiperVoice does not expose synthesize_wav/synthesize/synthesize_stream_raw")

        if sample_rate > 0:
            self._sample_rate = sample_rate
        elapsed_ms = (time.perf_counter() - started) * 1000.0
        return TTSAudio(
            pcm16=pcm, sample_rate=sample_rate, engine=self.name, latency_ms=elapsed_ms
        )


def normalize_supertonic_voice(voice: str | None) -> str:
    """Validate Supertonic 3 preset voice (`M1`..`M5`, `F1`..`F5`), defaulting to `F4`."""
    raw = (voice or "").strip()
    if not raw:
        return SUPERTONIC_DEFAULT_VOICE
    upper = raw.upper()
    if upper in SUPERTONIC_VOICES:
        return upper
    logger.warning(
        "Unsupported Supertonic voice %r (expected one of %s); defaulting to %s.",
        raw,
        ", ".join(SUPERTONIC_VOICES),
        SUPERTONIC_DEFAULT_VOICE,
    )
    return SUPERTONIC_DEFAULT_VOICE


def clamp_supertonic_speed(speed: float) -> float:
    """Clamp Supertonic speech speed to [0.7, 2.0], falling back to 1.05 on non-finite values."""
    if not math.isfinite(speed):
        return SUPERTONIC_DEFAULT_SPEED
    return max(SUPERTONIC_MIN_SPEED, min(SUPERTONIC_MAX_SPEED, float(speed)))


def clamp_supertonic_steps(total_steps: int) -> int:
    """Clamp Supertonic diffusion steps to [1, 100]."""
    return max(SUPERTONIC_MIN_STEPS, min(SUPERTONIC_MAX_STEPS, int(total_steps)))


def clamp_silence_threshold(value: float) -> float:
    return max(SILENCE_TRIM_THRESHOLD_MIN, min(SILENCE_TRIM_THRESHOLD_MAX, float(value)))


def clamp_silence_lead_pad_ms(value: float) -> float:
    return max(SILENCE_TRIM_LEAD_PAD_MS_MIN, min(SILENCE_TRIM_LEAD_PAD_MS_MAX, float(value)))


def clamp_silence_trail_pad_ms(value: float) -> float:
    return max(SILENCE_TRIM_TRAIL_PAD_MS_MIN, min(SILENCE_TRIM_TRAIL_PAD_MS_MAX, float(value)))


def clamp_silence_fade_ms(value: float) -> float:
    return max(SILENCE_TRIM_FADE_MS_MIN, min(SILENCE_TRIM_FADE_MS_MAX, float(value)))


def trim_silence_f32(
    pcm: np.ndarray,
    sample_rate: int,
    threshold: float = SILENCE_TRIM_THRESHOLD_DEFAULT,
    lead_pad_ms: float = SILENCE_TRIM_LEAD_PAD_MS_DEFAULT,
    trail_pad_ms: float = SILENCE_TRIM_TRAIL_PAD_MS_DEFAULT,
    fade_ms: float = SILENCE_TRIM_FADE_MS_DEFAULT,
) -> np.ndarray:
    """Trim leading and trailing silence from a float32 waveform with short edge pads and fades."""
    arr = np.asarray(pcm, dtype=np.float32)
    if arr.ndim != 1:
        arr = arr.reshape(-1)
    if arr.size == 0 or sample_rate <= 0:
        return arr

    audible = np.flatnonzero(np.abs(arr) > threshold)
    if audible.size == 0:
        return arr

    lead_samples = max(0, int(round(sample_rate * lead_pad_ms / 1000.0)))
    trail_samples = max(0, int(round(sample_rate * trail_pad_ms / 1000.0)))
    start = max(0, int(audible[0]) - lead_samples)
    end = min(arr.size, int(audible[-1]) + 1 + trail_samples)

    trimmed = arr[start:end].copy()
    fade_samples = min(max(0, int(round(sample_rate * fade_ms / 1000.0))), trimmed.size // 2)
    if fade_samples > 0:
        ramp = np.linspace(0.0, 1.0, fade_samples, endpoint=False, dtype=np.float32)
        if start > 0:
            trimmed[:fade_samples] *= ramp
        if end < arr.size:
            trimmed[-fade_samples:] *= ramp[::-1]
    return trimmed


def _float32_to_pcm16(wav: np.ndarray, *, src_rate: int, dst_rate: int) -> bytes:
    """Convert mono float32 waveform (shape `(1, N)` or `(N,)`) to target-rate PCM16 LE bytes."""
    arr = np.asarray(wav, dtype=np.float32)
    if arr.ndim == 2 and arr.shape[0] == 1:
        arr = arr[0]
    elif arr.ndim == 2 and arr.shape[1] == 1:
        arr = arr[:, 0]
    elif arr.ndim != 1:
        arr = arr.reshape(-1)
    if arr.size == 0:
        return b""
    if not np.all(np.isfinite(arr)):
        arr = np.nan_to_num(arr, nan=0.0, posinf=1.0, neginf=-1.0)

    if src_rate > 0 and dst_rate > 0 and src_rate != dst_rate:
        n_src = arr.shape[0]
        n_dst = max(1, int(round(n_src * float(dst_rate) / float(src_rate))))
        if n_src == 1 or n_dst == 1:
            arr = np.full(n_dst, arr[0], dtype=np.float32)
        else:
            # shortcut: unwindowed FFT resample assumes near-silent TTS endpoints, upgrade to polyphase FIR if edge clicks appear
            spec = np.fft.rfft(arr.astype(np.float64, copy=False))
            n_bins = n_dst // 2 + 1
            if n_bins < spec.shape[0]:
                resized = spec[:n_bins].copy()
                if n_dst % 2 == 0:
                    resized[-1] = resized[-1].real
            else:
                resized = np.zeros(n_bins, dtype=np.complex128)
                resized[: spec.shape[0]] = spec
                if n_src % 2 == 0 and n_bins > spec.shape[0]:
                    resized[spec.shape[0] - 1] *= 0.5
            arr = (np.fft.irfft(resized, n=n_dst) * (float(n_dst) / float(n_src))).astype(
                np.float32
            )

    clipped = np.clip(arr, -1.0, 1.0)
    return np.rint(clipped * 32767.0).astype("<i2").tobytes()


class SupertonicTtsEngine:
    """Supertonic 3 ONNX CPU multilingual TTS (`Supertone/supertonic-3`, `lang="ru"`)."""

    def __init__(
        self,
        *,
        voice: str = SUPERTONIC_DEFAULT_VOICE,
        lang: str = SUPERTONIC_DEFAULT_LANG,
        speed: float = SUPERTONIC_DEFAULT_SPEED,
        total_steps: int = SUPERTONIC_DEFAULT_STEPS,
        silence_threshold: float = SILENCE_TRIM_THRESHOLD_DEFAULT,
        silence_lead_pad_ms: float = SILENCE_TRIM_LEAD_PAD_MS_DEFAULT,
        silence_trail_pad_ms: float = SILENCE_TRIM_TRAIL_PAD_MS_DEFAULT,
        silence_fade_ms: float = SILENCE_TRIM_FADE_MS_DEFAULT,
        models_dir: Path | None = None,
        num_threads: int | None = None,
        backend_loader: Callable[[], Any] | None = None,
    ) -> None:
        self._voice = normalize_supertonic_voice(voice)
        self._sample_rate = best_tts_sample_rate(SUPERTONIC_SUPPORTED_SAMPLE_RATES)
        self._lang = (lang or SUPERTONIC_DEFAULT_LANG).strip().lower() or SUPERTONIC_DEFAULT_LANG
        self._speed = clamp_supertonic_speed(speed)
        self._total_steps = clamp_supertonic_steps(total_steps)
        self._silence_threshold = clamp_silence_threshold(silence_threshold)
        self._silence_lead_pad_ms = clamp_silence_lead_pad_ms(silence_lead_pad_ms)
        self._silence_trail_pad_ms = clamp_silence_trail_pad_ms(silence_trail_pad_ms)
        self._silence_fade_ms = clamp_silence_fade_ms(silence_fade_ms)
        self._models_dir = models_dir
        if num_threads is not None and num_threads > 0:
            self._num_threads: int | None = num_threads
        elif os.environ.get("TTS_NUM_THREADS", "").strip():
            self._num_threads = resolve_tts_num_threads()
        elif os.environ.get("SUPERTONIC_INTRA_OP_THREADS", "").strip():
            self._num_threads = None
        else:
            self._num_threads = resolve_tts_num_threads()
        self._backend_loader = backend_loader
        self._tts: Any | None = None
        self._voice_style: Any | None = None
        self._load_lock = threading.Lock()

    @property
    def name(self) -> str:
        return f"supertonic:{self._voice}"

    @property
    def voice(self) -> str:
        return self._voice

    @property
    def speaker(self) -> str:
        return self._voice

    @property
    def sample_rate(self) -> int:
        return self._sample_rate

    @property
    def speed(self) -> float:
        return self._speed

    @property
    def total_steps(self) -> int:
        return self._total_steps

    @property
    def lang(self) -> str:
        return self._lang

    @property
    def silence_threshold(self) -> float:
        return self._silence_threshold

    @property
    def silence_lead_pad_ms(self) -> float:
        return self._silence_lead_pad_ms

    @property
    def silence_trail_pad_ms(self) -> float:
        return self._silence_trail_pad_ms

    @property
    def silence_fade_ms(self) -> float:
        return self._silence_fade_ms

    def update_params(
        self,
        voice: str | None = None,
        speed: float | None = None,
        total_steps: int | None = None,
        silence_threshold: float | None = None,
        silence_lead_pad_ms: float | None = None,
        silence_trail_pad_ms: float | None = None,
        silence_fade_ms: float | None = None,
    ) -> None:
        new_voice: str | None = None
        if voice is not None:
            cand = voice.strip().upper()
            if cand not in SUPERTONIC_VOICES:
                raise ValueError(
                    f"Unsupported Supertonic voice {voice!r} (expected one of {', '.join(SUPERTONIC_VOICES)})"
                )
            new_voice = cand
        new_speed = clamp_supertonic_speed(speed) if speed is not None else None
        new_steps = clamp_supertonic_steps(total_steps) if total_steps is not None else None
        new_threshold = (
            clamp_silence_threshold(silence_threshold) if silence_threshold is not None else None
        )
        new_lead = (
            clamp_silence_lead_pad_ms(silence_lead_pad_ms)
            if silence_lead_pad_ms is not None
            else None
        )
        new_trail = (
            clamp_silence_trail_pad_ms(silence_trail_pad_ms)
            if silence_trail_pad_ms is not None
            else None
        )
        new_fade = clamp_silence_fade_ms(silence_fade_ms) if silence_fade_ms is not None else None

        with self._load_lock:
            if new_voice is not None and new_voice != self._voice:
                if self._tts is not None:
                    self._voice_style = self._tts.get_voice_style(new_voice)
                else:
                    self._voice_style = None
                self._voice = new_voice
            if new_speed is not None:
                self._speed = new_speed
            if new_steps is not None:
                self._total_steps = new_steps
            if new_threshold is not None:
                self._silence_threshold = new_threshold
            if new_lead is not None:
                self._silence_lead_pad_ms = new_lead
            if new_trail is not None:
                self._silence_trail_pad_ms = new_trail
            if new_fade is not None:
                self._silence_fade_ms = new_fade

    def _resolve_model_dir(self) -> Path | None:
        env_dir = os.environ.get("SUPERTONIC_CACHE_DIR", "").strip()
        if env_dir:
            return Path(env_dir).expanduser()
        if self._models_dir is not None:
            return self._models_dir / "supertonic3"
        return None

    def is_available(self) -> tuple[bool, str]:
        if self._tts is not None or self._backend_loader is not None:
            return (
                True,
                f"ready (voice={self._voice}, steps={self._total_steps}, speed={self._speed:.2f})",
            )
        if importlib.util.find_spec("supertonic") is None:
            return (
                False,
                "Package 'supertonic' is not installed (install optional extra 'voice' or switch TTS_ENGINE=silero|piper).",
            )
        if importlib.util.find_spec("onnxruntime") is None:
            return (
                False,
                "Package 'onnxruntime' is not installed for Supertonic TTS.",
            )
        model_dir = self._resolve_model_dir()
        if model_dir is not None and (model_dir / "onnx" / "vocoder.onnx").is_file():
            return True, f"loaded local weights ({model_dir})"
        return True, f"ready (lazy download into {model_dir or 'supertonic cache'})"

    def _ensure_loaded(self) -> tuple[Any, Any]:
        if self._tts is not None and self._voice_style is not None:
            return self._tts, self._voice_style
        with self._load_lock:
            if self._tts is not None and self._voice_style is not None:
                return self._tts, self._voice_style
            if self._tts is None:
                if self._backend_loader is not None:
                    self._tts = self._backend_loader()
                else:
                    ok, detail = self.is_available()
                    if not ok:
                        raise RuntimeError(detail)
                    from supertonic import TTS

                    model_dir = self._resolve_model_dir()
                    if model_dir is not None:
                        model_dir.mkdir(parents=True, exist_ok=True)
                    logger.info(
                        "Loading Supertonic 3 ONNX TTS (voice=%s, lang=%s, steps=%d, speed=%.2f, dir=%s)...",
                        self._voice,
                        self._lang,
                        self._total_steps,
                        self._speed,
                        model_dir or "default cache",
                    )
                    self._tts = TTS(
                        model=SUPERTONIC_DEFAULT_MODEL,
                        model_dir=model_dir,
                        auto_download=True,
                        intra_op_num_threads=self._num_threads,
                        inter_op_num_threads=1,
                    )
            if self._voice_style is None:
                self._voice_style = self._tts.get_voice_style(self._voice)
            return self._tts, self._voice_style

    def warmup(self) -> bool:
        ok, _ = self.is_available()
        if not ok:
            return False
        self.synthesize_sync("Привет.")
        return True

    def synthesize_sync(self, text: str) -> TTSAudio:
        started = time.perf_counter()
        cleaned = text.strip()
        if not cleaned:
            elapsed_ms = (time.perf_counter() - started) * 1000.0
            return TTSAudio(
                pcm16=b"", sample_rate=self._sample_rate, engine=self.name, latency_ms=elapsed_ms
            )
        if self._tts is None and self._backend_loader is None:
            ok, _ = self.is_available()
            if not ok:
                logger.warning("Supertonic TTS unavailable; emitting fallback PCM.")
                pcm = _synthetic_placeholder_pcm(cleaned, self._sample_rate)
                elapsed_ms = (time.perf_counter() - started) * 1000.0
                return TTSAudio(
                    pcm16=pcm,
                    sample_rate=self._sample_rate,
                    engine=self.name,
                    latency_ms=elapsed_ms,
                )
        tts, style = self._ensure_loaded()
        wav, _duration = tts.synthesize(
            text=cleaned,
            voice_style=style,
            total_steps=self._total_steps,
            speed=self._speed,
            lang=self._lang,
        )
        src_sr = int(getattr(tts, "sample_rate", SUPERTONIC_NATIVE_SAMPLE_RATE))
        wav = trim_silence_f32(
            wav,
            src_sr,
            threshold=self._silence_threshold,
            lead_pad_ms=self._silence_lead_pad_ms,
            trail_pad_ms=self._silence_trail_pad_ms,
            fade_ms=self._silence_fade_ms,
        )
        pcm = _float32_to_pcm16(wav, src_rate=src_sr, dst_rate=self._sample_rate)
        elapsed_ms = (time.perf_counter() - started) * 1000.0
        return TTSAudio(
            pcm16=pcm, sample_rate=self._sample_rate, engine=self.name, latency_ms=elapsed_ms
        )


def create_tts_engine(
    *,
    tts_engine: str = "supertonic",
    tts_speaker: str = SUPERTONIC_DEFAULT_VOICE,
    tts_speed: float = SUPERTONIC_DEFAULT_SPEED,
    tts_total_steps: int = SUPERTONIC_DEFAULT_STEPS,
    tts_lang: str = SUPERTONIC_DEFAULT_LANG,
    tts_silence_threshold: float = SILENCE_TRIM_THRESHOLD_DEFAULT,
    tts_silence_lead_pad_ms: float = SILENCE_TRIM_LEAD_PAD_MS_DEFAULT,
    tts_silence_trail_pad_ms: float = SILENCE_TRIM_TRAIL_PAD_MS_DEFAULT,
    tts_silence_fade_ms: float = SILENCE_TRIM_FADE_MS_DEFAULT,
    models_dir: Path | None = None,
) -> SupertonicTtsEngine | SileroTTS | PiperOnnxTTS:
    engine = tts_engine.strip().lower()
    if engine == "piper":
        return PiperOnnxTTS(
            voice_name=tts_speaker if "ru_" in tts_speaker else "ru_RU-dmitri-medium",
            models_dir=models_dir,
        )
    if engine == "silero":
        primary = SileroTTS(
            speaker=tts_speaker.strip() or "baya",
            models_dir=models_dir,
        )
        ok, _ = primary.is_available()
        if not ok:
            fallback = PiperOnnxTTS(models_dir=models_dir)
            fb_ok, _ = fallback.is_available()
            if fb_ok:
                logger.warning("Silero TTS unavailable; falling back to Piper ONNX.")
                return fallback
        return primary
    if engine and engine != "supertonic":
        logger.warning("Unknown TTS_ENGINE %r; defaulting to 'supertonic'.", tts_engine)
    return SupertonicTtsEngine(
        voice=tts_speaker,
        lang=tts_lang,
        speed=tts_speed,
        total_steps=tts_total_steps,
        silence_threshold=tts_silence_threshold,
        silence_lead_pad_ms=tts_silence_lead_pad_ms,
        silence_trail_pad_ms=tts_silence_trail_pad_ms,
        silence_fade_ms=tts_silence_fade_ms,
        models_dir=models_dir,
    )
