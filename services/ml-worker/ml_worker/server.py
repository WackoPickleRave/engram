"""Thin aiohttp HTTP server exposing local VAD, STT, and TTS on internal port :8093."""

from __future__ import annotations

import asyncio
import logging
import os
import sys
from pathlib import Path
from typing import Any

from aiohttp import web

from ml_worker.config_yaml import apply_yaml_config
from ml_worker.stt import create_stt_engine
from ml_worker.tts import (
    SUPERTONIC_DEFAULT_SPEED,
    SUPERTONIC_DEFAULT_STEPS,
    SUPERTONIC_DEFAULT_VOICE,
    create_tts_engine,
)
from ml_worker.vad import SileroVADEngine

logger = logging.getLogger(__name__)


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
    ) -> None:
        self.vad = vad
        self.stt = stt
        self.tts = tts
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
            threshold=_env_float("VAD_THRESHOLD", 0.5),
            min_speech_ms=_env_int("VAD_MIN_SPEECH_MS", 150),
            silence_end_ms=_env_int("VAD_SILENCE_END_MS", 700),
            no_speech_timeout_sec=_env_float("VAD_NO_SPEECH_TIMEOUT_SEC", 6.0),
            max_utterance_sec=_env_float("VAD_MAX_UTTERANCE_SEC", 45.0),
            max_sessions=_env_int("VAD_MAX_SESSIONS", 4),
        )
        stt = create_stt_engine(
            stt_engine=os.environ.get("STT_ENGINE", "gigaam_onnx"),
            stt_model=os.environ.get("STT_MODEL", "v2_ctc"),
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
            models_dir=models_dir,
        )
        return cls(vad=vad, stt=stt, tts=tts)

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
