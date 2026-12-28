"""Thin aiohttp HTTP server exposing local VAD, STT, and TTS on internal port :8093."""

from __future__ import annotations

import asyncio
import logging
import math
import os
import sys
from pathlib import Path
from typing import Any

from aiohttp import web

from ml_worker.config_yaml import apply_yaml_config
from ml_worker.stt import (
    DEFAULT_GIGAAM_MODEL,
    FasterWhisperSTT,
    GigaAMOnnxSTT,
    create_stt_engine,
    is_gigaam_model,
)
from ml_worker.tts import (
    SILENCE_TRIM_FADE_MS_DEFAULT,
    SILENCE_TRIM_LEAD_PAD_MS_DEFAULT,
    SILENCE_TRIM_THRESHOLD_DEFAULT,
    SILENCE_TRIM_TRAIL_PAD_MS_DEFAULT,
    SUPERTONIC_DEFAULT_SPEED,
    SUPERTONIC_DEFAULT_STEPS,
    SUPERTONIC_DEFAULT_VOICE,
    SUPERTONIC_VOICES,
    PiperOnnxTTS,
    SileroTTS,
    SupertonicTtsEngine,
    clamp_silence_fade_ms,
    clamp_silence_lead_pad_ms,
    clamp_silence_threshold,
    clamp_silence_trail_pad_ms,
    clamp_supertonic_speed,
    clamp_supertonic_steps,
    create_tts_engine,
)
from ml_worker.vad import SileroVADEngine

logger = logging.getLogger(__name__)

_VALID_STT_ENGINES = {"gigaam_onnx", "faster_whisper"}
_VALID_STT_QUANTIZATIONS = {"int8", "none", "", "fp32"}
_VALID_TTS_ENGINES = {"supertonic", "silero", "piper"}
_VALID_TTS_SAMPLE_RATES = {16000, 22050, 24000, 44100}


def _normalize_quant(raw: str | None) -> str | None:
    norm = (raw or "").strip().lower()
    return None if norm in {"", "none", "fp32", "off", "false"} else norm


def _has_control_chars(value: str) -> bool:
    return any(ord(ch) < 32 or ord(ch) == 127 for ch in value)


def _current_stt_identity(stt: Any) -> tuple[str, str, str | None]:
    if isinstance(stt, GigaAMOnnxSTT):
        return "gigaam_onnx", stt.model_name, stt.quantization
    if isinstance(stt, FasterWhisperSTT):
        return "faster_whisper", stt.model_name, None
    parts = str(getattr(stt, "name", "")).split(":")
    engine = parts[0].strip().lower() if parts else ""
    model = getattr(stt, "model_name", parts[1] if len(parts) > 1 else "")
    quant = _normalize_quant(parts[2]) if len(parts) > 2 else None
    return engine, str(model), quant


def _current_tts_kind(tts: Any) -> str:
    if isinstance(tts, SupertonicTtsEngine):
        return "supertonic"
    if isinstance(tts, SileroTTS):
        return "silero"
    if isinstance(tts, PiperOnnxTTS):
        return "piper"
    return str(getattr(tts, "name", "")).split(":", 1)[0].strip().lower()


def _env_float(name: str, default: float) -> float:
    raw = os.environ.get(name, "").strip()
    if not raw:
        return default
    try:
        return float(raw)
    except ValueError:
        return default


def _env_int(name: str, default: int) -> int:
    raw = os.environ.get(name, "").strip()
    if not raw:
        return default
    try:
        return int(raw)
    except ValueError:
        return default


class MLWorkerService:
    """Hosts VAD, STT, and TTS with per-subsystem locks and thread-offloaded inference."""

    def __init__(
        self,
        *,
        vad: SileroVADEngine,
        stt: Any,
        tts: Any,
        models_dir: Path | None = None,
    ) -> None:
        self.vad = vad
        self.stt = stt
        self.tts = tts
        self._models_dir = models_dir
        self._vad_lock = asyncio.Lock()
        self._stt_lock = asyncio.Lock()
        self._tts_lock = asyncio.Lock()
        self._warmup_task: asyncio.Task[None] | None = None
        self._stt_warmed_up = False
        self._tts_warmed_up = False

    @classmethod
    def from_env(cls) -> MLWorkerService:
        models_dir = Path(os.environ.get("ENGRAM_MODELS_DIR", "/var/lib/engram/models"))
        vad = SileroVADEngine(
            models_dir=models_dir,
            threshold=_env_float("VAD_THRESHOLD", 0.45),
            min_speech_ms=_env_int("VAD_MIN_SPEECH_MS", 150),
            silence_end_ms=_env_int("VAD_SILENCE_END_MS", 900),
            no_speech_timeout_sec=_env_float("VAD_NO_SPEECH_TIMEOUT_SEC", 6.0),
            max_utterance_sec=_env_float("VAD_MAX_UTTERANCE_SEC", 45.0),
            max_sessions=_env_int("VAD_MAX_SESSIONS", 4),
        )
        stt = create_stt_engine(
            stt_engine=os.environ.get("STT_ENGINE", "gigaam_onnx"),
            stt_model=os.environ.get("STT_MODEL", "").strip() or DEFAULT_GIGAAM_MODEL,
            stt_quantization=os.environ.get("STT_QUANTIZATION", "int8"),
            models_dir=models_dir,
        )
        tts_engine = os.environ.get("TTS_ENGINE", "supertonic").strip() or "supertonic"
        env_voice = os.environ.get("TTS_VOICE", "").strip()
        env_speaker = os.environ.get("TTS_SPEAKER", "").strip()
        if tts_engine.lower() == "supertonic":
            tts_speaker = env_voice or env_speaker or SUPERTONIC_DEFAULT_VOICE
        else:
            tts_speaker = env_speaker or env_voice or "baya"
        tts = create_tts_engine(
            tts_engine=tts_engine,
            tts_speaker=tts_speaker,
            tts_sample_rate=_env_int("TTS_SAMPLE_RATE", 24000),
            tts_speed=_env_float("TTS_SPEED", SUPERTONIC_DEFAULT_SPEED),
            tts_total_steps=_env_int("TTS_SUPERTONIC_STEPS", SUPERTONIC_DEFAULT_STEPS),
            tts_silence_threshold=_env_float(
                "TTS_SILENCE_THRESHOLD", SILENCE_TRIM_THRESHOLD_DEFAULT
            ),
            tts_silence_lead_pad_ms=_env_float(
                "TTS_SILENCE_LEAD_PAD_MS", SILENCE_TRIM_LEAD_PAD_MS_DEFAULT
            ),
            tts_silence_trail_pad_ms=_env_float(
                "TTS_SILENCE_TRAIL_PAD_MS", SILENCE_TRIM_TRAIL_PAD_MS_DEFAULT
            ),
            tts_silence_fade_ms=_env_float("TTS_SILENCE_FADE_MS", SILENCE_TRIM_FADE_MS_DEFAULT),
            models_dir=models_dir,
        )
        return cls(vad=vad, stt=stt, tts=tts, models_dir=models_dir)

    def readiness_payload(self) -> dict[str, Any]:
        vad_real = self.vad.backend == "silero_onnx"
        stt_ok, stt_detail = self.stt.is_available()
        tts_ok, tts_detail = self.tts.is_available()
        ready = bool(vad_real and stt_ok and tts_ok)
        tts_meta: dict[str, Any] = {
            "engine": self.tts.name,
            "speaker": getattr(self.tts, "speaker", ""),
            "voice": getattr(self.tts, "voice", getattr(self.tts, "speaker", "")),
            "sample_rate": int(self.tts.sample_rate),
            "available": tts_ok,
            "warmed_up": self._tts_warmed_up,
            "detail": tts_detail,
        }
        if hasattr(self.tts, "speed"):
            tts_meta["speed"] = float(self.tts.speed)
        if hasattr(self.tts, "total_steps"):
            tts_meta["total_steps"] = int(self.tts.total_steps)
        if hasattr(self.tts, "silence_threshold"):
            tts_meta["silence_trim"] = {
                "threshold": float(self.tts.silence_threshold),
                "lead_pad_ms": float(self.tts.silence_lead_pad_ms),
                "trail_pad_ms": float(self.tts.silence_trail_pad_ms),
                "fade_ms": float(self.tts.silence_fade_ms),
            }
        return {
            "ready": ready,
            "status": "ok" if ready else "degraded",
            "vad": {
                "backend": self.vad.backend,
                "ready": vad_real,
                "detail": "Silero ONNX loaded" if vad_real else "RMS energy fallback",
            },
            "stt": {
                "engine": self.stt.name,
                "model": getattr(self.stt, "model_name", ""),
                "available": stt_ok,
                "warmed_up": self._stt_warmed_up,
                "detail": stt_detail,
            },
            "tts": tts_meta,
        }

    async def warmup(self) -> None:
        async def _warm_stt() -> None:
            warmup_fn = getattr(self.stt, "warmup", None)
            if not callable(warmup_fn):
                return
            try:
                async with self._stt_lock:
                    ok = await asyncio.to_thread(warmup_fn)
                self._stt_warmed_up = bool(ok)
                if ok:
                    logger.info("STT warmup completed (%s)", self.stt.name)
            except Exception as exc:
                logger.warning("STT warmup failed (will retry lazily on first request): %s", exc)

        async def _warm_tts() -> None:
            warmup_fn = getattr(self.tts, "warmup", None)
            if not callable(warmup_fn):
                return
            try:
                async with self._tts_lock:
                    ok = await asyncio.to_thread(warmup_fn)
                self._tts_warmed_up = bool(ok)
                if ok:
                    logger.info("TTS warmup completed (%s)", self.tts.name)
            except Exception as exc:
                logger.warning("TTS warmup failed (will retry lazily on first request): %s", exc)

        await asyncio.gather(_warm_stt(), _warm_tts())

    async def _on_startup(self, _app: web.Application) -> None:
        skip = os.environ.get("ML_WORKER_SKIP_WARMUP", "").strip().lower() in {"1", "true", "yes"}
        if skip:
            return
        self._warmup_task = asyncio.create_task(self.warmup(), name="ml-worker-warmup")

    async def _on_cleanup(self, _app: web.Application) -> None:
        if self._warmup_task is not None and not self._warmup_task.done():
            self._warmup_task.cancel()
            try:
                await self._warmup_task
            except asyncio.CancelledError:
                pass

    def build_app(self) -> web.Application:
        app = web.Application(client_max_size=32 * 1024 * 1024)
        app.on_startup.append(self._on_startup)
        app.on_cleanup.append(self._on_cleanup)
        app.router.add_get("/healthz", self._handle_healthz)
        app.router.add_get("/readyz", self._handle_readyz)
        app.router.add_post("/v1/vad/reset", self._handle_vad_reset)
        app.router.add_post("/v1/vad/frame", self._handle_vad_frame)
        app.router.add_post("/v1/stt/transcribe", self._handle_stt_transcribe)
        app.router.add_post("/v1/tts/synthesize", self._handle_tts_synthesize)
        app.router.add_post("/v1/config/reload", self._handle_config_reload)
        return app

    async def _handle_healthz(self, _req: web.Request) -> web.Response:
        return web.json_response({"status": "ok", "service": "engram-ml-worker"})

    async def _handle_readyz(self, _req: web.Request) -> web.Response:
        payload = self.readiness_payload()
        return web.json_response(
            payload,
            status=200 if payload["ready"] else 503,
            headers={"Cache-Control": "no-store"},
        )

    async def _handle_vad_reset(self, req: web.Request) -> web.Response:
        try:
            body = await req.json()
        except Exception:
            body = {}
        session_id = str(body.get("session_id") or "default")
        try:
            threshold = float(body["threshold"]) if body.get("threshold") is not None else None
            min_speech_ms = (
                int(body["min_speech_ms"]) if body.get("min_speech_ms") is not None else None
            )
            silence_end_ms = (
                int(body["silence_end_ms"]) if body.get("silence_end_ms") is not None else None
            )
            no_speech_timeout_sec = (
                float(body["no_speech_timeout_sec"])
                if body.get("no_speech_timeout_sec") is not None
                else None
            )
        except (TypeError, ValueError):
            return web.json_response({"ok": False, "error": "invalid_vad_options"}, status=400)

        async with self._vad_lock:
            await asyncio.to_thread(
                lambda: self.vad.reset(
                    session_id,
                    threshold=threshold,
                    min_speech_ms=min_speech_ms,
                    silence_end_ms=silence_end_ms,
                    no_speech_timeout_sec=no_speech_timeout_sec,
                )
            )
        return web.json_response({"ok": True, "session_id": session_id})

    async def _handle_vad_frame(self, req: web.Request) -> web.Response:
        session_id = req.query.get("session_id") or "default"
        pcm16 = await req.read()
        async with self._vad_lock:
            decision = await asyncio.to_thread(
                self.vad.process_frame, pcm16, session_id=session_id
            )
        return web.json_response(decision.to_dict())

    async def _handle_stt_transcribe(self, req: web.Request) -> web.Response:
        raw_sr = req.headers.get("X-Sample-Rate", "16000")
        try:
            sample_rate = int(raw_sr)
        except ValueError:
            sample_rate = 16000
        pcm16 = await req.read()
        try:
            async with self._stt_lock:
                res = await asyncio.to_thread(self.stt.transcribe_sync, pcm16, sample_rate)
            return web.json_response(
                {
                    "text": res.text,
                    "engine": res.engine,
                    "latency_ms": round(float(res.latency_ms), 2),
                    "language": res.language,
                }
            )
        except Exception as exc:
            logger.exception("STT transcribe error: %s", exc)
            return web.json_response({"ok": False, "error": str(exc)}, status=500)

    async def _handle_tts_synthesize(self, req: web.Request) -> web.Response:
        try:
            body = await req.json()
        except Exception:
            return web.json_response({"ok": False, "error": "invalid_json"}, status=400)
        text = str(body.get("text") or "").strip()
        if not text:
            return web.json_response({"ok": False, "error": "empty_text"}, status=400)
        try:
            async with self._tts_lock:
                audio = await asyncio.to_thread(self.tts.synthesize_sync, text)
            return web.Response(
                body=audio.pcm16,
                content_type="application/octet-stream",
                headers={
                    "X-Sample-Rate": str(audio.sample_rate),
                    "X-Engine": audio.engine,
                    "X-Latency-Ms": f"{audio.latency_ms:.2f}",
                    "Cache-Control": "no-store",
                },
            )
        except Exception as exc:
            logger.exception("TTS synthesize error: %s", exc)
            return web.json_response({"ok": False, "error": str(exc)}, status=500)

    async def _handle_config_reload(self, req: web.Request) -> web.Response:
        try:
            body = await req.json()
        except Exception:
            return web.json_response({"ok": False, "error": "invalid_json"}, status=400)
        if not isinstance(body, dict):
            return web.json_response({"ok": False, "error": "invalid_json"}, status=400)

        stt_raw = body.get("stt")
        tts_raw = body.get("tts")

        stt_update: tuple[str, str, str | None] | None = None
        if stt_raw is not None:
            if not isinstance(stt_raw, dict):
                return web.json_response({"ok": False, "error": "invalid_stt_config"}, status=400)
            cur_engine, cur_model, cur_quant = _current_stt_identity(self.stt)
            if "engine" in stt_raw and stt_raw["engine"] is not None:
                if not isinstance(stt_raw["engine"], str):
                    return web.json_response({"ok": False, "error": "invalid_stt_engine"}, status=400)
                stt_engine = stt_raw["engine"].strip().lower()
                if stt_engine not in _VALID_STT_ENGINES:
                    return web.json_response({"ok": False, "error": "invalid_stt_engine"}, status=400)
            else:
                stt_engine = cur_engine or "gigaam_onnx"

            if "model" in stt_raw and stt_raw["model"] is not None:
                if not isinstance(stt_raw["model"], str):
                    return web.json_response({"ok": False, "error": "invalid_stt_model"}, status=400)
                stt_model = stt_raw["model"].strip()
                if not stt_model or _has_control_chars(stt_model):
                    return web.json_response({"ok": False, "error": "invalid_stt_model"}, status=400)
            else:
                stt_model = cur_model or (
                    "small" if stt_engine == "faster_whisper" else DEFAULT_GIGAAM_MODEL
                )

            if "quantization" in stt_raw and stt_raw["quantization"] is not None:
                if not isinstance(stt_raw["quantization"], str):
                    return web.json_response(
                        {"ok": False, "error": "invalid_stt_quantization"}, status=400
                    )
                raw_q = stt_raw["quantization"].strip().lower()
                if raw_q not in _VALID_STT_QUANTIZATIONS:
                    return web.json_response(
                        {"ok": False, "error": "invalid_stt_quantization"}, status=400
                    )
                stt_quant = _normalize_quant(raw_q)
            else:
                stt_quant = cur_quant
            stt_update = (stt_engine, stt_model, stt_quant)

        tts_update: (
            tuple[
                str,
                str | None,
                str | None,
                float | None,
                int | None,
                int,
                float | None,
                float | None,
                float | None,
                float | None,
            ]
            | None
        ) = None
        if tts_raw is not None:
            if not isinstance(tts_raw, dict):
                return web.json_response({"ok": False, "error": "invalid_tts_config"}, status=400)
            cur_tts_engine = _current_tts_kind(self.tts)
            if "engine" in tts_raw and tts_raw["engine"] is not None:
                if not isinstance(tts_raw["engine"], str):
                    return web.json_response({"ok": False, "error": "invalid_tts_engine"}, status=400)
                tts_engine = tts_raw["engine"].strip().lower()
                if tts_engine not in _VALID_TTS_ENGINES:
                    return web.json_response({"ok": False, "error": "invalid_tts_engine"}, status=400)
            else:
                tts_engine = cur_tts_engine or "supertonic"

            tts_voice: str | None = None
            if "voice" in tts_raw and tts_raw["voice"] is not None:
                if not isinstance(tts_raw["voice"], str):
                    return web.json_response({"ok": False, "error": "invalid_tts_voice"}, status=400)
                cand_voice = tts_raw["voice"].strip().upper()
                if tts_engine == "supertonic" and cand_voice not in SUPERTONIC_VOICES:
                    return web.json_response({"ok": False, "error": "invalid_tts_voice"}, status=400)
                tts_voice = cand_voice

            tts_speaker: str | None = None
            if "speaker" in tts_raw and tts_raw["speaker"] is not None:
                if not isinstance(tts_raw["speaker"], str):
                    return web.json_response({"ok": False, "error": "invalid_tts_speaker"}, status=400)
                cand_speaker = tts_raw["speaker"].strip()
                if not cand_speaker or _has_control_chars(cand_speaker):
                    return web.json_response({"ok": False, "error": "invalid_tts_speaker"}, status=400)
                tts_speaker = cand_speaker

            tts_speed: float | None = None
            if "speed" in tts_raw and tts_raw["speed"] is not None:
                raw_speed = tts_raw["speed"]
                if (
                    isinstance(raw_speed, bool)
                    or not isinstance(raw_speed, (int, float))
                    or not math.isfinite(float(raw_speed))
                ):
                    return web.json_response({"ok": False, "error": "invalid_tts_speed"}, status=400)
                tts_speed = clamp_supertonic_speed(float(raw_speed))

            tts_steps: int | None = None
            if "steps" in tts_raw and tts_raw["steps"] is not None:
                raw_steps = tts_raw["steps"]
                if isinstance(raw_steps, bool) or not isinstance(raw_steps, int):
                    return web.json_response({"ok": False, "error": "invalid_tts_steps"}, status=400)
                tts_steps = clamp_supertonic_steps(raw_steps)

            if "sample_rate" in tts_raw and tts_raw["sample_rate"] is not None:
                raw_sr = tts_raw["sample_rate"]
                if (
                    isinstance(raw_sr, bool)
                    or not isinstance(raw_sr, int)
                    or raw_sr not in _VALID_TTS_SAMPLE_RATES
                ):
                    return web.json_response(
                        {"ok": False, "error": "invalid_tts_sample_rate"}, status=400
                    )
                tts_sample_rate = raw_sr
            else:
                tts_sample_rate = int(self.tts.sample_rate)

            silence_threshold: float | None = None
            silence_lead_pad_ms: float | None = None
            silence_trail_pad_ms: float | None = None
            silence_fade_ms: float | None = None
            trim_raw = tts_raw.get("silence_trim")
            if trim_raw is not None:
                if not isinstance(trim_raw, dict):
                    return web.json_response(
                        {"ok": False, "error": "invalid_tts_silence_trim"}, status=400
                    )
                for key in ("threshold", "lead_pad_ms", "trail_pad_ms", "fade_ms"):
                    if key in trim_raw and trim_raw[key] is not None:
                        raw_val = trim_raw[key]
                        if (
                            isinstance(raw_val, bool)
                            or not isinstance(raw_val, (int, float))
                            or not math.isfinite(float(raw_val))
                        ):
                            return web.json_response(
                                {"ok": False, "error": f"invalid_tts_silence_{key}"}, status=400
                            )
                        val = float(raw_val)
                        if key == "threshold":
                            silence_threshold = clamp_silence_threshold(val)
                        elif key == "lead_pad_ms":
                            silence_lead_pad_ms = clamp_silence_lead_pad_ms(val)
                        elif key == "trail_pad_ms":
                            silence_trail_pad_ms = clamp_silence_trail_pad_ms(val)
                        elif key == "fade_ms":
                            silence_fade_ms = clamp_silence_fade_ms(val)

            tts_update = (
                tts_engine,
                tts_voice,
                tts_speaker,
                tts_speed,
                tts_steps,
                tts_sample_rate,
                silence_threshold,
                silence_lead_pad_ms,
                silence_trail_pad_ms,
                silence_fade_ms,
            )

        if stt_update is not None:
            stt_engine, stt_model, stt_quant = stt_update
            effective_model = (
                "small"
                if stt_engine == "faster_whisper" and is_gigaam_model(stt_model)
                else stt_model
            )
            async with self._stt_lock:
                cur_engine, cur_model, cur_quant = _current_stt_identity(self.stt)
                cur_key = (cur_engine, cur_model, cur_quant if cur_engine == "gigaam_onnx" else None)
                next_key = (
                    stt_engine,
                    effective_model,
                    stt_quant if stt_engine == "gigaam_onnx" else None,
                )
                if next_key != cur_key:
                    models_dir = self._models_dir or getattr(self.stt, "_models_dir", None)
                    self.stt = create_stt_engine(
                        stt_engine=stt_engine,
                        stt_model=stt_model,
                        stt_quantization=stt_quant,
                        models_dir=models_dir,
                    )
                    self._stt_warmed_up = False
                    logger.info("Hot-reloaded STT engine -> %s", self.stt.name)

        if tts_update is not None:
            (
                tts_engine,
                tts_voice,
                tts_speaker,
                tts_speed,
                tts_steps,
                tts_sample_rate,
                silence_threshold,
                silence_lead_pad_ms,
                silence_trail_pad_ms,
                silence_fade_ms,
            ) = tts_update
            async with self._tts_lock:
                if (
                    isinstance(self.tts, SupertonicTtsEngine)
                    and tts_engine == "supertonic"
                    and tts_sample_rate == self.tts.sample_rate
                ):
                    await asyncio.to_thread(
                        self.tts.update_params,
                        voice=tts_voice,
                        speed=tts_speed,
                        total_steps=tts_steps,
                        silence_threshold=silence_threshold,
                        silence_lead_pad_ms=silence_lead_pad_ms,
                        silence_trail_pad_ms=silence_trail_pad_ms,
                        silence_fade_ms=silence_fade_ms,
                    )
                    logger.info(
                        "Hot-reloaded Supertonic TTS params in place -> %s (speed=%.2f, steps=%d, trim_lead=%.0fms, trim_trail=%.0fms, fade=%.0fms, thr=%.3f)",
                        self.tts.name,
                        self.tts.speed,
                        self.tts.total_steps,
                        self.tts.silence_lead_pad_ms,
                        self.tts.silence_trail_pad_ms,
                        self.tts.silence_fade_ms,
                        self.tts.silence_threshold,
                    )
                elif (
                    isinstance(self.tts, SileroTTS)
                    and tts_engine == "silero"
                    and tts_sample_rate == self.tts.sample_rate
                ):
                    if tts_speaker is not None and tts_speaker != self.tts.speaker:
                        self.tts.set_speaker(tts_speaker)
                        logger.info("Hot-reloaded Silero TTS speaker in place -> %s", self.tts.name)
                elif (
                    isinstance(self.tts, PiperOnnxTTS)
                    and tts_engine == "piper"
                    and tts_sample_rate == self.tts.sample_rate
                ):
                    desired_voice = (
                        tts_speaker
                        if (tts_speaker is not None and "ru_" in tts_speaker)
                        else self.tts.speaker
                    )
                    if desired_voice != self.tts.speaker:
                        models_dir = self._models_dir or getattr(self.tts, "_models_dir", None)
                        self.tts = create_tts_engine(
                            tts_engine="piper",
                            tts_speaker=desired_voice,
                            tts_sample_rate=tts_sample_rate,
                            models_dir=models_dir,
                        )
                        self._tts_warmed_up = False
                        logger.info("Hot-reloaded Piper TTS engine -> %s", self.tts.name)
                else:
                    models_dir = self._models_dir or getattr(self.tts, "_models_dir", None)
                    if tts_engine == "supertonic":
                        chosen_speaker = tts_voice or SUPERTONIC_DEFAULT_VOICE
                    elif tts_engine == "piper":
                        chosen_speaker = tts_speaker or "ru_RU-dmitri-medium"
                    else:
                        chosen_speaker = tts_speaker or "baya"
                    self.tts = create_tts_engine(
                        tts_engine=tts_engine,
                        tts_speaker=chosen_speaker,
                        tts_sample_rate=tts_sample_rate,
                        tts_speed=(
                            tts_speed
                            if tts_speed is not None
                            else getattr(self.tts, "speed", SUPERTONIC_DEFAULT_SPEED)
                        ),
                        tts_total_steps=(
                            tts_steps
                            if tts_steps is not None
                            else getattr(self.tts, "total_steps", SUPERTONIC_DEFAULT_STEPS)
                        ),
                        tts_silence_threshold=(
                            silence_threshold
                            if silence_threshold is not None
                            else getattr(
                                self.tts, "silence_threshold", SILENCE_TRIM_THRESHOLD_DEFAULT
                            )
                        ),
                        tts_silence_lead_pad_ms=(
                            silence_lead_pad_ms
                            if silence_lead_pad_ms is not None
                            else getattr(
                                self.tts, "silence_lead_pad_ms", SILENCE_TRIM_LEAD_PAD_MS_DEFAULT
                            )
                        ),
                        tts_silence_trail_pad_ms=(
                            silence_trail_pad_ms
                            if silence_trail_pad_ms is not None
                            else getattr(
                                self.tts,
                                "silence_trail_pad_ms",
                                SILENCE_TRIM_TRAIL_PAD_MS_DEFAULT,
                            )
                        ),
                        tts_silence_fade_ms=(
                            silence_fade_ms
                            if silence_fade_ms is not None
                            else getattr(self.tts, "silence_fade_ms", SILENCE_TRIM_FADE_MS_DEFAULT)
                        ),
                        models_dir=models_dir,
                    )
                    self._tts_warmed_up = False
                    logger.info(
                        "Hot-reloaded TTS engine -> %s (sample_rate=%d)",
                        self.tts.name,
                        self.tts.sample_rate,
                    )

        payload = self.readiness_payload()
        return web.json_response(
            {
                "ok": True,
                "stt": payload["stt"],
                "tts": payload["tts"],
            },
            headers={"Cache-Control": "no-store"},
        )


def cli() -> None:
    loaded_yaml = apply_yaml_config()
    level_name = os.environ.get("ENGRAM_LOG_LEVEL", "INFO").upper()
    logging.basicConfig(
        level=getattr(logging, level_name, logging.INFO),
        format="%(asctime)s %(levelname)s [%(name)s] %(message)s",
        stream=sys.stdout,
    )
    if loaded_yaml is not None:
        logger.info("Loaded YAML config from %s", loaded_yaml)
    host = os.environ.get("ML_WORKER_HOST", "0.0.0.0")
    port = _env_int("ML_WORKER_PORT", 8093)
    service = MLWorkerService.from_env()
    logger.info("Starting engram-ml-worker on http://%s:%d", host, port)
    web.run_app(service.build_app(), host=host, port=port, access_log=None)


if __name__ == "__main__":
    cli()
