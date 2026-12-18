"""Local CPU/ONNX Russian TTS adapters (Silero TTS `baya` + Piper ONNX fallback)."""

from __future__ import annotations

import importlib.util
import io
import logging
import os
import shutil
import threading
import time
import urllib.request
import wave
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import numpy as np

logger = logging.getLogger(__name__)

SILERO_TTS_RU_V4_URL = "https://models.silero.ai/models/tts/ru/v4_ru.pt"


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


def resolve_tts_num_threads() -> int:
    """Resolve CPU thread count for Silero TTS from TTS_NUM_THREADS or a safe auto-default."""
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
        sample_rate: int = 24000,
        models_dir: Path | None = None,
        num_threads: int | None = None,
    ) -> None:
        self._speaker = speaker
        self._sample_rate = sample_rate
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
            audio_tensor = model.apply_tts(
                text=text, speaker=self._speaker, sample_rate=self._sample_rate
            )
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
        sample_rate: int = 22050,
        models_dir: Path | None = None,
    ) -> None:
        self._voice_name = voice_name
        self._sample_rate = sample_rate
        self._models_dir = models_dir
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

        elapsed_ms = (time.perf_counter() - started) * 1000.0
        return TTSAudio(
            pcm16=pcm, sample_rate=sample_rate, engine=self.name, latency_ms=elapsed_ms
        )


def create_tts_engine(
    *,
    tts_engine: str = "silero",
    tts_speaker: str = "baya",
    tts_sample_rate: int = 24000,
    models_dir: Path | None = None,
) -> SileroTTS | PiperOnnxTTS:
    engine = tts_engine.strip().lower()
    if engine == "piper":
        return PiperOnnxTTS(
            voice_name=tts_speaker if "ru_" in tts_speaker else "ru_RU-dmitri-medium",
            sample_rate=tts_sample_rate,
            models_dir=models_dir,
        )
    primary = SileroTTS(speaker=tts_speaker, sample_rate=tts_sample_rate, models_dir=models_dir)
    ok, _ = primary.is_available()
    if not ok:
        fallback = PiperOnnxTTS(models_dir=models_dir)
        fb_ok, _ = fallback.is_available()
        if fb_ok:
            logger.warning("Silero TTS unavailable; falling back to Piper ONNX.")
            return fallback
    return primary
