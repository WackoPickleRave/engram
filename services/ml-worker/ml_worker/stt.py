"""Local CPU/ONNX STT adapters: GigaAM ONNX (default) and faster-whisper int8 fallback."""

from __future__ import annotations

import importlib.util
import logging
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import numpy as np

logger = logging.getLogger(__name__)


DEFAULT_GIGAAM_MODEL = "v4_e2e_ctc"


def is_gigaam_model(model_name: str) -> bool:
    """Return True if *model_name* looks like a GigaAM model identifier."""
    norm = model_name.strip().lower().replace("-", "_")
    return norm.startswith(("gigaam", "v2_", "v3_", "v4_"))


@dataclass(frozen=True)
class STTResult:
    text: str
    engine: str
    latency_ms: float
    language: str = "ru"


class GigaAMOnnxSTT:
    """GigaAM (`v4_e2e_ctc` / `v2_ctc` / `v2_rnnt`) via `onnx-asr` on CPU (aarch64/Apple Silicon)."""

    def __init__(
        self,
        *,
        model_name: str = DEFAULT_GIGAAM_MODEL,
        quantization: str | None = "int8",
        models_dir: Path | None = None,
    ) -> None:
        self._model_name = model_name
        norm_q = (quantization or "").strip().lower()
        self._quantization: str | None = (
            None if norm_q in {"", "none", "fp32", "off", "false"} else norm_q
        )
        self._models_dir = models_dir
        self._model: Any | None = None
        self._load_lock = threading.Lock()

    @property
    def name(self) -> str:
        if self._quantization:
            return f"gigaam_onnx:{self._model_name}:{self._quantization}"
        return f"gigaam_onnx:{self._model_name}"

    @property
    def model_name(self) -> str:
        return self._model_name

    @property
    def quantization(self) -> str | None:
        return self._quantization

    def is_available(self) -> tuple[bool, str]:
        if importlib.util.find_spec("onnx_asr") is None:
            return (
                False,
                "Package 'onnx-asr' is not installed (install optional extra 'voice' or switch STT_ENGINE=faster_whisper).",
            )
        return True, f"ready (lazy download into {self._models_dir or 'default cache'})"

    def _ensure_loaded(self) -> Any:
        if self._model is not None:
            return self._model
        with self._load_lock:
            if self._model is not None:
                return self._model
            ok, detail = self.is_available()
            if not ok:
                raise RuntimeError(detail)
            import onnx_asr

            norm = self._model_name.strip().lower().replace("_", "-")
            onnx_model_id = norm if norm.startswith("gigaam") else f"gigaam-{norm}"
            if self._models_dir is not None:
                self._models_dir.mkdir(parents=True, exist_ok=True)
            logger.info(
                "Loading GigaAM ONNX model '%s' (quantization=%s) on CPU...",
                onnx_model_id,
                self._quantization or "fp32",
            )
            load_kwargs: dict[str, Any] = {"providers": ["CPUExecutionProvider"]}
            if self._quantization:
                load_kwargs["quantization"] = self._quantization
            try:
                self._model = onnx_asr.load_model(onnx_model_id, **load_kwargs)
            except Exception as exc:
                if self._quantization:
                    logger.warning(
                        "Failed to load '%s' with quantization=%s (%s); falling back to default precision.",
                        onnx_model_id,
                        self._quantization,
                        exc,
                    )
                    self._quantization = None
                    try:
                        self._model = onnx_asr.load_model(
                            onnx_model_id, providers=["CPUExecutionProvider"]
                        )
                    except TypeError:
                        self._model = onnx_asr.load_model(onnx_model_id)
                elif isinstance(exc, TypeError):
                    self._model = onnx_asr.load_model(onnx_model_id)
                else:
                    raise
            return self._model

    def warmup(self) -> bool:
        ok, _ = self.is_available()
        if not ok:
            return False
        self._ensure_loaded().recognize(np.zeros(8000, dtype=np.float32), sample_rate=16000)
        return True

    def transcribe_sync(self, pcm16: bytes, sample_rate: int = 16000) -> STTResult:
        started = time.perf_counter()
        model = self._ensure_loaded()
        audio = np.frombuffer(pcm16, dtype=np.int16).astype(np.float32) / 32768.0
        if audio.size == 0 or not np.any(audio):
            text = ""
        else:
            result = model.recognize(audio, sample_rate=sample_rate)
            text = str(result).strip()
        elapsed_ms = (time.perf_counter() - started) * 1000.0
        return STTResult(text=text, engine=self.name, latency_ms=elapsed_ms, language="ru")


class FasterWhisperSTT:
    """`faster-whisper` int8 CPU fallback (zero CUDA, ARM64 + Apple Silicon)."""

    def __init__(self, *, model_name: str = "small", models_dir: Path | None = None) -> None:
        self._model_name = model_name
        self._models_dir = models_dir
        self._model: Any | None = None
        self._load_lock = threading.Lock()

    @property
    def name(self) -> str:
        return f"faster_whisper:{self._model_name}"

    @property
    def model_name(self) -> str:
        return self._model_name

    def is_available(self) -> tuple[bool, str]:
        if importlib.util.find_spec("faster_whisper") is None:
            return (
                False,
                "Package 'faster-whisper' is not installed (install optional extra 'voice').",
            )
        return True, f"ready int8 CPU (cache: {self._models_dir or 'default'})"

    def _ensure_loaded(self) -> Any:
        if self._model is not None:
            return self._model
        with self._load_lock:
            if self._model is not None:
                return self._model
            ok, detail = self.is_available()
            if not ok:
                raise RuntimeError(detail)
            from faster_whisper import WhisperModel

            download_root = str(self._models_dir) if self._models_dir else None
            if self._models_dir is not None:
                self._models_dir.mkdir(parents=True, exist_ok=True)
            logger.info("Loading faster-whisper '%s' (int8, cpu)...", self._model_name)
            self._model = WhisperModel(
                self._model_name,
                device="cpu",
                compute_type="int8",
                download_root=download_root,
            )
            return self._model

    def warmup(self) -> bool:
        ok, _ = self.is_available()
        if not ok:
            return False
        silence_pcm = b"\x00\x00" * 8000
        self.transcribe_sync(silence_pcm, sample_rate=16000)
        return True

    def transcribe_sync(self, pcm16: bytes, sample_rate: int = 16000) -> STTResult:
        started = time.perf_counter()
        model = self._ensure_loaded()
        audio = np.frombuffer(pcm16, dtype=np.int16).astype(np.float32) / 32768.0
        if audio.size == 0:
            text = ""
        else:
            segments, _ = model.transcribe(audio, language="ru", vad_filter=False)
            text = " ".join(seg.text.strip() for seg in segments).strip()
        elapsed_ms = (time.perf_counter() - started) * 1000.0
        return STTResult(text=text, engine=self.name, latency_ms=elapsed_ms, language="ru")


def create_stt_engine(
    *,
    stt_engine: str = "gigaam_onnx",
    stt_model: str = DEFAULT_GIGAAM_MODEL,
    stt_quantization: str | None = "int8",
    models_dir: Path | None = None,
) -> GigaAMOnnxSTT | FasterWhisperSTT:
    engine = stt_engine.strip().lower()
    stt_model = (stt_model or "").strip()
    if engine == "faster_whisper":
        model = "small" if not stt_model or is_gigaam_model(stt_model) else stt_model
        return FasterWhisperSTT(model_name=model, models_dir=models_dir)
    primary = GigaAMOnnxSTT(
        model_name=stt_model or DEFAULT_GIGAAM_MODEL,
        quantization=stt_quantization,
        models_dir=models_dir,
    )
    ok, _ = primary.is_available()
    if not ok:
        fallback = FasterWhisperSTT(model_name="small", models_dir=models_dir)
        fb_ok, _ = fallback.is_available()
        if fb_ok:
            logger.warning("GigaAM ONNX unavailable; falling back to faster-whisper int8 CPU.")
            return fallback
    return primary
