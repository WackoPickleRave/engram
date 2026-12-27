"""Silero VAD (ONNX Runtime CPU, 16 kHz / 512 samples = 32 ms) with isolated per-session state."""

from __future__ import annotations

import logging
import shutil
import urllib.request
from collections import OrderedDict
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Any

import numpy as np

logger = logging.getLogger(__name__)

SILERO_VAD_ONNX_URL = (
    "https://github.com/snakers4/silero-vad/raw/master/src/silero_vad/data/silero_vad.onnx"
)

SAMPLE_RATE = 16000
FRAME_SAMPLES = 512  # 32 ms @ 16 kHz
FRAME_BYTES = FRAME_SAMPLES * 2  # 1024 bytes (s16le mono)
FRAME_MS = 32.0
# shortcut: fixed hysteresis/onset/early-word constants; expose via /v1/vad/reset if rooms need per-env tuning.
HYSTERESIS_DELTA = 0.15
HYSTERESIS_MIN_NEG_THRESHOLD = 0.15
ONSET_GRACE_MS = 64.0
EARLY_SPEECH_MS = 600.0
EARLY_SILENCE_FLOOR_MS = 1100


class VADState(str, Enum):
    WAITING_SPEECH = "waiting_speech"
    SPEAKING = "speaking"
    SPEECH_ENDED = "speech_ended"
    NO_SPEECH_TIMEOUT = "no_speech_timeout"
    MAX_DURATION_REACHED = "max_duration_reached"


@dataclass(frozen=True)
class VADDecision:
    state: VADState
    speech_prob: float
    should_finalize: bool = False
    reason: str = ""

    def to_dict(self) -> dict[str, Any]:
        return {
            "state": self.state.value,
            "speech_prob": round(float(self.speech_prob), 4),
            "should_finalize": bool(self.should_finalize),
            "reason": self.reason,
        }


class _SessionState:
    def __init__(
        self,
        *,
        has_onnx: bool,
        threshold: float,
        min_speech_ms: int,
        silence_end_ms: int,
        no_speech_timeout_ms: float,
    ) -> None:
        self.threshold = threshold
        self.min_speech_ms = min_speech_ms
        self.silence_end_ms = silence_end_ms
        self.no_speech_timeout_ms = no_speech_timeout_ms
        self.pending_pcm = bytearray()
        self.elapsed_ms = 0.0
        self.speech_accum_ms = 0.0
        self.onset_gap_ms = 0.0
        self.silence_accum_ms = 0.0
        self.speech_started = False
        self.finalized = False
        self.onnx_state: np.ndarray | None = (
            np.zeros((2, 1, 128), dtype=np.float32) if has_onnx else None
        )
        self.onnx_context: np.ndarray | None = (
            np.zeros((1, 64), dtype=np.float32) if has_onnx else None
        )
        self.onnx_h: np.ndarray | None = (
            np.zeros((2, 1, 64), dtype=np.float32) if has_onnx else None
        )
        self.onnx_c: np.ndarray | None = (
            np.zeros((2, 1, 64), dtype=np.float32) if has_onnx else None
        )


class SileroVADEngine:
    """Silero VAD ONNX CPU engine with LRU-bounded per-`session_id` isolation."""

    def __init__(
        self,
        *,
        models_dir: Path | None = None,
        threshold: float = 0.45,
        min_speech_ms: int = 150,
        silence_end_ms: int = 900,
        no_speech_timeout_sec: float = 6.0,
        max_utterance_sec: float = 45.0,
        max_sessions: int = 4,
        auto_download: bool = True,
    ) -> None:
        self._models_dir = models_dir
        self._threshold = threshold
        self._min_speech_ms = min_speech_ms
        self._silence_end_ms = silence_end_ms
        self._no_speech_timeout_ms = no_speech_timeout_sec * 1000.0
        self._max_utterance_ms = max_utterance_sec * 1000.0
        self._max_sessions = max(1, max_sessions)
        self._auto_download = auto_download

        self._session: Any | None = None
        self._input_names: set[str] = set()
        self._backend: str = "energy_fallback"
        self._load_onnx_if_present()

        self._sessions: OrderedDict[str, _SessionState] = OrderedDict()

    @property
    def backend(self) -> str:
        return self._backend

    @property
    def active_session_ids(self) -> list[str]:
        return list(self._sessions.keys())

    def _load_onnx_if_present(self) -> None:
        if self._models_dir is None:
            return
        model_path = self._models_dir / "silero_vad.onnx"
        if not model_path.is_file() and self._auto_download:
            tmp_path = model_path.with_suffix(".onnx.tmp")
            try:
                model_path.parent.mkdir(parents=True, exist_ok=True)
                logger.info("Downloading Silero VAD ONNX weights to %s ...", model_path)
                with (
                    urllib.request.urlopen(SILERO_VAD_ONNX_URL, timeout=30.0) as resp,
                    tmp_path.open("wb") as out,
                ):
                    shutil.copyfileobj(resp, out)
                tmp_path.replace(model_path)
            except Exception as exc:
                logger.warning("Failed to download Silero VAD ONNX (%s); using energy fallback.", exc)
                tmp_path.unlink(missing_ok=True)
        if not model_path.is_file():
            logger.info(
                "Silero VAD ONNX weights not found at %s; using RMS energy fallback.",
                model_path,
            )
            return
        try:
            import onnxruntime as ort

            opts = ort.SessionOptions()
            opts.intra_op_num_threads = 1
            opts.inter_op_num_threads = 1
            self._session = ort.InferenceSession(
                str(model_path), sess_options=opts, providers=["CPUExecutionProvider"]
            )
            self._input_names = {i.name for i in self._session.get_inputs()}
            self._backend = "silero_onnx"
            logger.info("Loaded Silero VAD ONNX model from %s", model_path)
        except Exception as exc:
            logger.warning("Failed to load Silero VAD ONNX (%s); using energy fallback.", exc)
            self._session = None
            self._backend = "energy_fallback"

    def _get_or_create_session(self, session_id: str) -> _SessionState:
        sid = session_id or "default"
        if sid in self._sessions:
            self._sessions.move_to_end(sid)
            return self._sessions[sid]
        while len(self._sessions) >= self._max_sessions:
            self._sessions.popitem(last=False)
        st = _SessionState(
            has_onnx=self._session is not None,
            threshold=self._threshold,
            min_speech_ms=self._min_speech_ms,
            silence_end_ms=self._silence_end_ms,
            no_speech_timeout_ms=self._no_speech_timeout_ms,
        )
        self._sessions[sid] = st
        return st

    def reset(
        self,
        session_id: str = "default",
        *,
        threshold: float | None = None,
        min_speech_ms: int | None = None,
        silence_end_ms: int | None = None,
        no_speech_timeout_sec: float | None = None,
    ) -> None:
        sid = session_id or "default"
        if sid in self._sessions:
            self._sessions.pop(sid, None)
        while len(self._sessions) >= self._max_sessions:
            self._sessions.popitem(last=False)
        eff_threshold = (
            max(0.05, min(0.99, float(threshold)))
            if threshold is not None
            else self._threshold
        )
        eff_min_speech_ms = (
            max(0, int(min_speech_ms))
            if min_speech_ms is not None
            else self._min_speech_ms
        )
        eff_silence_end_ms = (
            max(100, int(silence_end_ms))
            if silence_end_ms is not None
            else self._silence_end_ms
        )
        eff_no_speech_timeout_ms = (
            max(0.5, float(no_speech_timeout_sec)) * 1000.0
            if no_speech_timeout_sec is not None
            else self._no_speech_timeout_ms
        )
        self._sessions[sid] = _SessionState(
            has_onnx=self._session is not None,
            threshold=eff_threshold,
            min_speech_ms=eff_min_speech_ms,
            silence_end_ms=eff_silence_end_ms,
            no_speech_timeout_ms=eff_no_speech_timeout_ms,
        )

    def _score_exact_frame(self, st: _SessionState, pcm16_frame: bytes) -> float:
        samples = np.frombuffer(pcm16_frame, dtype=np.int16).astype(np.float32) / 32768.0
        if samples.size == 0:
            return 0.0

        if self._session is not None:
            if samples.size < FRAME_SAMPLES:
                samples = np.pad(samples, (0, FRAME_SAMPLES - samples.size))
            elif samples.size > FRAME_SAMPLES:
                samples = samples[:FRAME_SAMPLES]
            inp = samples.reshape(1, FRAME_SAMPLES)
            if "state" in self._input_names:
                if st.onnx_state is None:
                    st.onnx_state = np.zeros((2, 1, 128), dtype=np.float32)
                if st.onnx_context is None:
                    st.onnx_context = np.zeros((1, 64), dtype=np.float32)
                x = np.concatenate([st.onnx_context, inp], axis=1)
                out, st.onnx_state = self._session.run(
                    None,
                    {
                        "input": x,
                        "state": st.onnx_state,
                        "sr": np.array(SAMPLE_RATE, dtype=np.int64),
                    },
                )
                st.onnx_context = inp[:, -64:]
                return float(np.squeeze(out))
            # Silero VAD v4 signature: separate h and c tensors of shape (2, 1, 64)
            if st.onnx_h is None:
                st.onnx_h = np.zeros((2, 1, 64), dtype=np.float32)
            if st.onnx_c is None:
                st.onnx_c = np.zeros((2, 1, 64), dtype=np.float32)
            out, h_new, c_new = self._session.run(
                None,
                {
                    "input": inp,
                    "sr": np.array(SAMPLE_RATE, dtype=np.int64),
                    "h": st.onnx_h,
                    "c": st.onnx_c,
                },
            )
            st.onnx_h = h_new
            st.onnx_c = c_new
            return float(np.squeeze(out))

        # Deterministic RMS energy fallback when ONNX weights are absent
        rms = float(np.sqrt(np.mean(samples * samples)))
        return min(1.0, rms / 0.03)

    def _process_exact_frame(self, st: _SessionState, pcm16_frame: bytes) -> VADDecision:
        st.elapsed_ms += FRAME_MS
        prob = self._score_exact_frame(st, pcm16_frame)
        active_threshold = (
            min(st.threshold, max(HYSTERESIS_MIN_NEG_THRESHOLD, st.threshold - HYSTERESIS_DELTA))
            if st.speech_started
            else st.threshold
        )
        is_speech = prob >= active_threshold

        if not st.speech_started:
            if is_speech:
                st.onset_gap_ms = 0.0
                st.speech_accum_ms += FRAME_MS
                if st.speech_accum_ms >= st.min_speech_ms:
                    st.speech_started = True
                    st.silence_accum_ms = 0.0
                    return VADDecision(state=VADState.SPEAKING, speech_prob=prob)
            elif st.speech_accum_ms > 0.0:
                st.onset_gap_ms += FRAME_MS
                if st.onset_gap_ms > ONSET_GRACE_MS:
                    st.speech_accum_ms = 0.0
                    st.onset_gap_ms = 0.0

            if st.elapsed_ms >= st.no_speech_timeout_ms:
                st.finalized = True
                return VADDecision(
                    state=VADState.NO_SPEECH_TIMEOUT,
                    speech_prob=prob,
                    should_finalize=True,
                    reason="no_speech_timeout",
                )
            return VADDecision(state=VADState.WAITING_SPEECH, speech_prob=prob)

        if is_speech:
            st.speech_accum_ms += FRAME_MS
            st.silence_accum_ms = 0.0
        else:
            st.silence_accum_ms += FRAME_MS

        effective_silence_end_ms = (
            max(st.silence_end_ms, EARLY_SILENCE_FLOOR_MS)
            if st.speech_accum_ms < EARLY_SPEECH_MS
            else st.silence_end_ms
        )
        if st.silence_accum_ms >= effective_silence_end_ms:
            st.finalized = True
            return VADDecision(
                state=VADState.SPEECH_ENDED,
                speech_prob=prob,
                should_finalize=True,
                reason="silence_end",
            )

        if st.elapsed_ms >= self._max_utterance_ms:
            st.finalized = True
            return VADDecision(
                state=VADState.MAX_DURATION_REACHED,
                speech_prob=prob,
                should_finalize=True,
                reason="max_utterance_limit",
            )

        return VADDecision(state=VADState.SPEAKING, speech_prob=prob)

    def process_frame(self, pcm16_frame: bytes, *, session_id: str = "default") -> VADDecision:
        st = self._get_or_create_session(session_id)
        if st.finalized:
            return VADDecision(
                state=VADState.SPEECH_ENDED,
                speech_prob=0.0,
                should_finalize=True,
                reason="already_finalized",
            )

        if pcm16_frame:
            st.pending_pcm.extend(pcm16_frame)

        if len(st.pending_pcm) < FRAME_BYTES:
            return VADDecision(
                state=VADState.SPEAKING if st.speech_started else VADState.WAITING_SPEECH,
                speech_prob=0.0,
            )

        offset = 0
        decision: VADDecision | None = None
        total_len = len(st.pending_pcm)
        while total_len - offset >= FRAME_BYTES:
            chunk = bytes(st.pending_pcm[offset : offset + FRAME_BYTES])
            offset += FRAME_BYTES
            decision = self._process_exact_frame(st, chunk)
            if decision.should_finalize:
                st.pending_pcm.clear()
                return decision

        del st.pending_pcm[:offset]
        assert decision is not None
        return decision
