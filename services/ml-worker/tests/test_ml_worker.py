"""Critical-logic tests for engram-ml-worker: VAD 512-sample chunking, session isolation, STT/TTS HTTP contract, and /readyz."""

from __future__ import annotations

import asyncio
import time
from typing import Any

import aiohttp
import numpy as np
import pytest
from aiohttp import web

from ml_worker.config_yaml import apply_yaml_config
from ml_worker.server import MLWorkerService
from ml_worker.stt import STTResult
from ml_worker.tts import (
    SILERO_SUPPORTED_SAMPLE_RATES,
    SUPERTONIC_SUPPORTED_SAMPLE_RATES,
    PiperOnnxTTS,
    SileroTTS,
    SupertonicTtsEngine,
    TTSAudio,
    best_tts_sample_rate,
    create_tts_engine,
    resolve_tts_num_threads,
    trim_silence_f32,
)
from ml_worker.vad import FRAME_BYTES, SAMPLE_RATE, SileroVADEngine


def _make_pcm16_tone(duration_ms: int, *, amplitude: int = 4000, sample_rate: int = SAMPLE_RATE) -> bytes:
    num_samples = int(sample_rate * duration_ms / 1000)
    if amplitude == 0:
        return b"\x00\x00" * num_samples
    t = np.arange(num_samples, dtype=np.float32) / float(sample_rate)
    return (amplitude * np.sin(2.0 * np.pi * 440.0 * t)).astype(np.int16).tobytes()


class _StubSTT:
    name = "gigaam_onnx:v2_rnnt"
    model_name = "v2_rnnt"

    def __init__(self, *, fail: bool = False, delay_sec: float = 0.0) -> None:
        self.fail = fail
        self.delay_sec = delay_sec
        self.received_rates: list[int] = []

    def is_available(self) -> tuple[bool, str]:
        return True, "ready"

    def transcribe_sync(self, pcm16: bytes, sample_rate: int = 16000) -> STTResult:
        if self.delay_sec:
            time.sleep(self.delay_sec)
        if self.fail:
            raise RuntimeError("stt backend failed")
        self.received_rates.append(sample_rate)
        return STTResult(text=f"ok:{len(pcm16)}", engine=self.name, latency_ms=12.5, language="ru")


class _StubTTS:
    name = "silero:baya"
    speaker = "baya"
    sample_rate = 24000

    def __init__(self, *, fail: bool = False) -> None:
        self.fail = fail

    def is_available(self) -> tuple[bool, str]:
        return True, "ready"

    def synthesize_sync(self, text: str) -> TTSAudio:
        if self.fail:
            raise RuntimeError("tts backend failed")
        return TTSAudio(
            pcm16=b"\x01\x02" * 120,
            sample_rate=self.sample_rate,
            engine=self.name,
            latency_ms=18.25,
        )


def test_vad_512_sample_buffering_and_session_isolation_lru() -> None:
    vad = SileroVADEngine(
        models_dir=None,
        threshold=0.45,
        min_speech_ms=150,
        silence_end_ms=900,
        no_speech_timeout_sec=6.0,
        max_utterance_sec=45.0,
        max_sessions=3,
    )

    # Arbitrary non-1024B chunk sizes keep remainder properly across calls.
    # Speech < 600ms activates the 1100ms early-word silence floor.
    speech = _make_pcm16_tone(256, amplitude=4000)
    short_silence = _make_pcm16_tone(928, amplitude=0)
    extra_silence = _make_pcm16_tone(256, amplitude=0)

    vad.reset("sess-1")
    vad.reset("sess-2")

    # Under 1100ms trailing silence must NOT finalize yet after < 600ms of speech.
    prefix = speech + short_silence
    for i in range(0, len(prefix), 300):
        dec = vad.process_frame(prefix[i : i + 300], session_id="sess-1")
        assert dec.should_finalize is False

    # Feeding remaining silence crosses the 1100ms floor in awkward 300B pieces and finalizes.
    finalized = False
    for i in range(0, len(extra_silence), 300):
        dec = vad.process_frame(extra_silence[i : i + 300], session_id="sess-1")
        if dec.should_finalize:
            finalized = True
            assert dec.state.value == "speech_ended"
            assert dec.reason == "silence_end"
            break
    assert finalized

    # sess-2 is completely untouched by sess-1 finalization (isolated state!)
    dec2 = vad.process_frame(b"\x00\x00" * 100, session_id="sess-2")
    assert dec2.should_finalize is False
    assert dec2.state.value == "waiting_speech"

    # LRU limit evicts oldest session when exceeding max_sessions=3
    vad.reset("sess-3")
    vad.reset("sess-4")
    assert len(vad.active_session_ids) == 3
    assert "sess-1" not in vad.active_session_ids


def test_vad_dual_threshold_hysteresis_and_onset_grace(monkeypatch: pytest.MonkeyPatch) -> None:
    vad = SileroVADEngine(
        models_dir=None,
        threshold=0.45,
        min_speech_ms=150,
        silence_end_ms=900,
        no_speech_timeout_sec=6.0,
        max_utterance_sec=45.0,
        max_sessions=4,
    )
    probs: list[float] = []
    monkeypatch.setattr(vad, "_score_exact_frame", lambda _st, _frame: probs.pop(0))
    dummy_frame = b"\x00" * FRAME_BYTES

    # 1. Transient onset dip <= 64ms (2 frames) must NOT reset speech_accum_ms:
    #    3 speech frames (96ms) + 2 dip frames (64ms) + 2 speech frames (64ms -> 160ms >= 150ms) => SPEAKING.
    vad.reset("onset-ok")
    probs[:] = [0.60, 0.60, 0.60, 0.10, 0.10, 0.60, 0.60]
    decisions = [vad.process_frame(dummy_frame, session_id="onset-ok") for _ in range(7)]
    assert [d.state.value for d in decisions[:-1]] == ["waiting_speech"] * 6
    assert decisions[-1].state.value == "speaking"

    # 2. Longer onset gap > 64ms (3 frames = 96ms) DOES reset speech_accum_ms:
    vad.reset("onset-reset")
    probs[:] = [0.60, 0.60, 0.60, 0.10, 0.10, 0.10, 0.60, 0.60]
    decisions_reset = [vad.process_frame(dummy_frame, session_id="onset-reset") for _ in range(8)]
    assert all(d.state.value == "waiting_speech" for d in decisions_reset)

    # 3. Dual-threshold hysteresis: neg_threshold = max(0.15, 0.45 - 0.15) = 0.30.
    #    After speech_started, frames at 0.35 (below 0.45 but >= 0.30) keep SPEAKING and reset silence.
    vad.reset("hysteresis")
    # 20 frames >= 0.45 -> 640ms speech (>= 600ms, so silence_end_ms=900 applies directly).
    probs[:] = [0.70] * 20
    for _ in range(20):
        dec = vad.process_frame(dummy_frame, session_id="hysteresis")
        assert dec.should_finalize is False
    # 25 frames of silence (800ms < 900ms), then a soft 0.35 frame (>= 0.30) resets silence_accum_ms!
    probs[:] = [0.10] * 25 + [0.35] + [0.10] * 25
    for _ in range(51):
        dec = vad.process_frame(dummy_frame, session_id="hysteresis")
        assert dec.state.value == "speaking"
        assert dec.should_finalize is False
    # 4 more silent frames (total 29 * 32ms = 928ms >= 900ms) finalize.
    probs[:] = [0.10] * 4
    final_dec = None
    for _ in range(4):
        final_dec = vad.process_frame(dummy_frame, session_id="hysteresis")
        if final_dec.should_finalize:
            break
    assert final_dec is not None
    assert final_dec.should_finalize is True
    assert final_dec.state.value == "speech_ended"
    assert final_dec.reason == "silence_end"


def test_vad_early_word_silence_floor_drops_after_600ms_speech(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    vad = SileroVADEngine(
        models_dir=None,
        threshold=0.45,
        min_speech_ms=150,
        silence_end_ms=900,
    )
    probs: list[float] = []
    monkeypatch.setattr(vad, "_score_exact_frame", lambda _st, _frame: probs.pop(0))
    dummy_frame = b"\x00" * FRAME_BYTES

    # Short utterance: 6 frames = 192ms (< 600ms) -> 34 silent frames (1088ms) do NOT finalize; 35th (1120ms) DOES.
    vad.reset("short")
    probs[:] = [0.80] * 6 + [0.05] * 35
    for _ in range(6 + 34):
        assert vad.process_frame(dummy_frame, session_id="short").should_finalize is False
    dec_short = vad.process_frame(dummy_frame, session_id="short")
    assert dec_short.should_finalize is True
    assert dec_short.state.value == "speech_ended"

    # Longer utterance: 19 frames = 608ms (>= 600ms) -> 28 silent frames (896ms) do NOT finalize; 29th (928ms) DOES.
    vad.reset("long")
    probs[:] = [0.80] * 19 + [0.05] * 29
    for _ in range(19 + 28):
        assert vad.process_frame(dummy_frame, session_id="long").should_finalize is False
    dec_long = vad.process_frame(dummy_frame, session_id="long")
    assert dec_long.should_finalize is True
    assert dec_long.state.value == "speech_ended"


@pytest.mark.asyncio
async def test_ml_worker_http_contract_readyz_and_non_blocking_healthz() -> None:
    vad = SileroVADEngine(models_dir=None, min_speech_ms=150, silence_end_ms=700)
    stt = _StubSTT(delay_sec=0.12)
    tts = _StubTTS()
    svc = MLWorkerService(vad=vad, stt=stt, tts=tts)

    runner = web.AppRunner(svc.build_app())
    await runner.setup()
    site = web.TCPSite(runner, "127.0.0.1", 0)
    await site.start()
    port = site._server.sockets[0].getsockname()[1]  # type: ignore[union-attr]
    base = f"http://127.0.0.1:{port}"

    try:
        async with aiohttp.ClientSession() as session:
            # 1. /healthz
            async with session.get(f"{base}/healthz") as r:
                assert r.status == 200
                assert (await r.json()) == {"status": "ok", "service": "engram-ml-worker"}

            # 2. /readyz (503 while VAD is energy_fallback; exact fields present)
            async with session.get(f"{base}/readyz") as r:
                assert r.status == 503
                rd: dict[str, Any] = await r.json()
                assert rd["ready"] is False
                assert rd["status"] == "degraded"
                assert rd["vad"]["backend"] == "energy_fallback"
                assert rd["stt"]["engine"] == "gigaam_onnx:v2_rnnt"
                assert rd["stt"]["model"] == "v2_rnnt"
                assert rd["tts"]["speaker"] == "baya"
                assert rd["tts"]["sample_rate"] == 24000

            # 3. /v1/vad/reset & /v1/vad/frame?session_id=...
            async with session.post(f"{base}/v1/vad/reset", json={"session_id": "turn-A"}) as r:
                assert r.status == 200
                assert (await r.json()) == {"ok": True, "session_id": "turn-A"}

            async with session.post(
                f"{base}/v1/vad/frame?session_id=turn-A", data=b"\x00" * FRAME_BYTES
            ) as r:
                assert r.status == 200
                vd = await r.json()
                assert vd["state"] == "waiting_speech"
                assert vd["should_finalize"] is False

            # 4. /v1/stt/transcribe runs in worker thread and does NOT block /healthz
            stt_task = asyncio.create_task(
                session.post(
                    f"{base}/v1/stt/transcribe",
                    headers={"X-Sample-Rate": "16000"},
                    data=b"\x01\x00" * 512,
                )
            )
            await asyncio.sleep(0.02)
            t0 = time.perf_counter()
            async with session.get(f"{base}/healthz") as rh:
                assert rh.status == 200
                assert (time.perf_counter() - t0) < 0.08
            async with await stt_task as rs:
                assert rs.status == 200
                sd = await rs.json()
                assert sd["text"] == "ok:1024"
                assert sd["language"] == "ru"
                assert stt.received_rates == [16000]

            # 5. /v1/tts/synthesize returns raw PCM16 + headers
            async with session.post(f"{base}/v1/tts/synthesize", json={"text": "Привет"}) as rt:
                assert rt.status == 200
                assert rt.headers["X-Sample-Rate"] == "24000"
                assert rt.headers["X-Engine"] == "silero:baya"
                assert float(rt.headers["X-Latency-Ms"]) > 0
                pcm = await rt.read()
                assert len(pcm) == 240

            # 6. TTS error returns 500 JSON
            tts.fail = True
            async with session.post(f"{base}/v1/tts/synthesize", json={"text": "Привет"}) as re:
                assert re.status == 500
                err = await re.json()
                assert err["ok"] is False
                assert "tts backend failed" in err["error"]
    finally:
        await runner.cleanup()


def test_piper_1_8_synthesize_wav_and_legacy_fallback() -> None:
    expected_pcm = b"\x01\x00\x02\x00\x03\x00\x04\x00" * 16

    class _FakePiperV18Voice:
        def synthesize_wav(self, text: str, wav_file: Any) -> None:
            assert text == "Привет"
            wav_file.setnchannels(1)
            wav_file.setsampwidth(2)
            wav_file.setframerate(22050)
            wav_file.writeframes(expected_pcm)

    piper_v18 = PiperOnnxTTS()
    piper_v18._voice = _FakePiperV18Voice()
    audio = piper_v18.synthesize_sync("Привет")
    assert audio.pcm16 == expected_pcm
    assert audio.sample_rate == 22050

    class _FakePiperLegacyVoice:
        def synthesize_stream_raw(self, text: str) -> list[bytes]:
            assert text == "Тест"
            return [expected_pcm[:16], expected_pcm[16:]]

    piper_legacy = PiperOnnxTTS()
    piper_legacy._voice = _FakePiperLegacyVoice()
    audio_legacy = piper_legacy.synthesize_sync("Тест")
    assert audio_legacy.pcm16 == expected_pcm
    assert audio_legacy.sample_rate == 22050


def test_silero_vad_v4_hc_tensor_shape_and_v5_state_shape() -> None:
    # 1. Silero VAD v4: separate h and c tensors of shape (2, 1, 64)
    v4_calls: list[dict[str, Any]] = []

    class _FakeV4Session:
        def run(self, _outputs: Any, feeds: dict[str, Any]) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
            v4_calls.append(
                {
                    "input_shape": feeds["input"].shape,
                    "h_shape": feeds["h"].shape,
                    "c_shape": feeds["c"].shape,
                    "h_dtype": feeds["h"].dtype,
                    "c_dtype": feeds["c"].dtype,
                    "h_sum": float(np.sum(feeds["h"])),
                }
            )
            h_next = np.ones((2, 1, 64), dtype=np.float32) * (len(v4_calls))
            c_next = np.ones((2, 1, 64), dtype=np.float32) * (len(v4_calls))
            return np.array([[0.85]], dtype=np.float32), h_next, c_next

    vad_v4 = SileroVADEngine(models_dir=None, min_speech_ms=32, silence_end_ms=700)
    vad_v4._session = _FakeV4Session()
    vad_v4._input_names = {"input", "sr", "h", "c"}
    vad_v4.reset("v4-sess")

    dec1 = vad_v4.process_frame(b"\x00" * FRAME_BYTES, session_id="v4-sess")
    dec2 = vad_v4.process_frame(b"\x00" * FRAME_BYTES, session_id="v4-sess")
    assert dec1.speech_prob == pytest.approx(0.85, abs=1e-4)
    assert dec2.state.value == "speaking"
    assert len(v4_calls) == 2
    for c in v4_calls:
        assert c["input_shape"] == (1, 512)
        assert c["h_shape"] == (2, 1, 64)
        assert c["c_shape"] == (2, 1, 64)
        assert c["h_dtype"] == np.float32
        assert c["c_dtype"] == np.float32
    assert v4_calls[0]["h_sum"] == 0.0
    assert v4_calls[1]["h_sum"] == pytest.approx(128.0)

    # 2. Silero VAD v5: combined state tensor of shape (2, 1, 128)
    v5_calls: list[dict[str, Any]] = []

    class _FakeV5Session:
        def run(self, _outputs: Any, feeds: dict[str, Any]) -> tuple[np.ndarray, np.ndarray]:
            v5_calls.append(
                {
                    "input_shape": feeds["input"].shape,
                    "state_shape": feeds["state"].shape,
                }
            )
            return np.array([[0.9]], dtype=np.float32), np.zeros((2, 1, 128), dtype=np.float32)

    vad_v5 = SileroVADEngine(models_dir=None, min_speech_ms=32, silence_end_ms=700)
    vad_v5._session = _FakeV5Session()
    vad_v5._input_names = {"input", "sr", "state"}
    vad_v5.reset("v5-sess")

    dec_v5 = vad_v5.process_frame(b"\x00" * FRAME_BYTES, session_id="v5-sess")
    assert dec_v5.speech_prob == pytest.approx(0.9, abs=1e-4)
    assert v5_calls[0]["input_shape"] == (1, 576)
    assert v5_calls[0]["state_shape"] == (2, 1, 128)


@pytest.mark.asyncio
async def test_ml_worker_startup_warmup_and_non_blocking_healthz(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv("ML_WORKER_SKIP_WARMUP", raising=False)

    class _WarmupSTT(_StubSTT):
        def __init__(self) -> None:
            super().__init__()
            self.warmup_calls = 0

        def warmup(self) -> bool:
            time.sleep(0.08)
            self.warmup_calls += 1
            return True

    class _WarmupTTS(_StubTTS):
        def __init__(self) -> None:
            super().__init__()
            self.warmup_calls = 0

        def warmup(self) -> bool:
            self.warmup_calls += 1
            return True

    vad = SileroVADEngine(models_dir=None)
    stt = _WarmupSTT()
    tts = _WarmupTTS()
    svc = MLWorkerService(vad=vad, stt=stt, tts=tts)

    runner = web.AppRunner(svc.build_app())
    await runner.setup()
    site = web.TCPSite(runner, "127.0.0.1", 0)
    await site.start()
    port = site._server.sockets[0].getsockname()[1]  # type: ignore[union-attr]

    try:
        async with aiohttp.ClientSession() as sess:
            # /healthz responds immediately without waiting for background warmup
            t0 = time.perf_counter()
            async with sess.get(f"http://127.0.0.1:{port}/healthz") as resp:
                assert resp.status == 200
            assert (time.perf_counter() - t0) < 0.05

            # Wait for background warmup task to finish
            assert svc._warmup_task is not None
            await asyncio.wait_for(svc._warmup_task, timeout=2.0)
            assert stt.warmup_calls == 1
            assert tts.warmup_calls == 1

            payload = svc.readiness_payload()
            assert payload["stt"]["warmed_up"] is True
            assert payload["tts"]["warmed_up"] is True
    finally:
        await runner.cleanup()


def test_tts_num_threads_env_parsing(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("TTS_NUM_THREADS", "6")
    assert resolve_tts_num_threads() == 6
    assert SileroTTS()._num_threads == 6

    for bad in ("", "0", "-3", "not-a-number"):
        monkeypatch.setenv("TTS_NUM_THREADS", bad)
        resolved = resolve_tts_num_threads()
        assert 1 <= resolved <= 4


@pytest.mark.asyncio
async def test_vad_reset_per_session_overrides_and_backward_compat() -> None:
    vad = SileroVADEngine(
        models_dir=None,
        threshold=0.5,
        min_speech_ms=150,
        silence_end_ms=700,
        no_speech_timeout_sec=6.0,
    )
    svc = MLWorkerService(vad=vad, stt=_StubSTT(), tts=_StubTTS())

    runner = web.AppRunner(svc.build_app())
    await runner.setup()
    site = web.TCPSite(runner, "127.0.0.1", 0)
    await site.start()
    port = site._server.sockets[0].getsockname()[1]  # type: ignore[union-attr]
    base = f"http://127.0.0.1:{port}"

    try:
        async with aiohttp.ClientSession() as session:
            # Backward-compatible reset without optional fields
            async with session.post(f"{base}/v1/vad/reset", json={"session_id": "compat"}) as r:
                assert r.status == 200
                assert (await r.json()) == {"ok": True, "session_id": "compat"}

            # Per-session override with short no_speech_timeout_sec=0.5s (~16 frames of 32ms)
            async with session.post(
                f"{base}/v1/vad/reset",
                json={
                    "session_id": "followup-short",
                    "threshold": 0.6,
                    "min_speech_ms": 220,
                    "silence_end_ms": 850,
                    "no_speech_timeout_sec": 0.5,
                },
            ) as r:
                assert r.status == 200

            silence_frame = b"\x00" * FRAME_BYTES
            final_state = None
            for _ in range(20):
                async with session.post(
                    f"{base}/v1/vad/frame?session_id=followup-short",
                    data=silence_frame,
                ) as r:
                    assert r.status == 200
                    vd = await r.json()
                    if vd["should_finalize"]:
                        final_state = vd["state"]
                        break
            assert final_state == "no_speech_timeout"

            # Meanwhile, "compat" session still uses default 6.0s timeout (not timed out after 20 frames)
            for _ in range(20):
                async with session.post(
                    f"{base}/v1/vad/frame?session_id=compat",
                    data=silence_frame,
                ) as r:
                    assert r.status == 200
                    vd = await r.json()
                    assert vd["should_finalize"] is False
    finally:
        await runner.cleanup()


def test_gigaam_onnx_stt_defaults_and_quantization_fallback(monkeypatch: pytest.MonkeyPatch) -> None:
    import sys
    import types
    from ml_worker.stt import FasterWhisperSTT, GigaAMOnnxSTT, create_stt_engine

    stt = GigaAMOnnxSTT()
    assert stt.model_name == "v4_e2e_ctc"
    assert stt.name == "gigaam_onnx:v4_e2e_ctc:int8"

    calls: list[dict[str, Any]] = []

    class _FakeModel:
        def recognize(self, _audio: Any, sample_rate: int = 16000) -> str:
            return f"ok:{sample_rate}"

    fake_onnx_asr = types.ModuleType("onnx_asr")

    def _fake_load_model(model_id: str, **kwargs: Any) -> Any:
        calls.append({"model_id": model_id, **kwargs})
        if kwargs.get("quantization") == "int8":
            raise RuntimeError("int8 unavailable")
        return _FakeModel()

    fake_onnx_asr.load_model = _fake_load_model  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "onnx_asr", fake_onnx_asr)
    monkeypatch.setattr(stt, "is_available", lambda: (True, "ready"))

    res = stt.transcribe_sync(b"\x01\x00" * 160, sample_rate=16000)
    assert res.text == "ok:16000"
    assert stt.name == "gigaam_onnx:v4_e2e_ctc"
    assert len(calls) == 2
    assert calls[0]["model_id"] == "gigaam-v4-e2e-ctc"
    assert calls[0]["quantization"] == "int8"
    assert "quantization" not in calls[1]

    for gigaam_name in ("v4_e2e_ctc", "v2_ctc", "v2_rnnt", "gigaam-v4-e2e-ctc"):
        fw = create_stt_engine(stt_engine="faster_whisper", stt_model=gigaam_name)
        assert isinstance(fw, FasterWhisperSTT)
        assert fw.model_name == "small"

    fw_custom = create_stt_engine(stt_engine="faster_whisper", stt_model="medium")
    assert isinstance(fw_custom, FasterWhisperSTT)
    assert fw_custom.model_name == "medium"


def test_gigaam_silence_short_circuit_warmup_and_model_normalization(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import sys
    import types
    from ml_worker.stt import (
        DEFAULT_GIGAAM_MODEL,
        FasterWhisperSTT,
        GigaAMOnnxSTT,
        create_stt_engine,
    )

    recognize_calls: list[tuple[int, int]] = []

    class _FakeModel:
        def recognize(self, audio: Any, sample_rate: int = 16000) -> str:
            recognize_calls.append((len(audio), sample_rate))
            return "Д."

    stt = GigaAMOnnxSTT()
    stt._model = _FakeModel()
    monkeypatch.setattr(stt, "is_available", lambda: (True, "ready"))

    # All-zero digital silence short-circuits without calling model.recognize
    silent = stt.transcribe_sync(b"\x00\x00" * 160, sample_rate=16000)
    assert silent.text == ""
    assert recognize_calls == []

    # Warmup still runs model.recognize directly on a short silence buffer
    assert stt.warmup() is True
    assert recognize_calls == [(8000, 16000)]

    # Empty/whitespace stt_model falls back to defaults
    for blank in ("", "   "):
        fw = create_stt_engine(stt_engine="faster_whisper", stt_model=blank)
        assert isinstance(fw, FasterWhisperSTT)
        assert fw.model_name == "small"
        monkeypatch.setattr(GigaAMOnnxSTT, "is_available", lambda _self: (True, "ready"))
        giga = create_stt_engine(stt_engine="gigaam_onnx", stt_model=blank)
        assert isinstance(giga, GigaAMOnnxSTT)
        assert giga.model_name == DEFAULT_GIGAAM_MODEL

    # onnx_model_id normalization for mixed case and underscores
    loaded_ids: list[str] = []
    fake_onnx_asr = types.ModuleType("onnx_asr")

    def _fake_load_model(model_id: str, **_kwargs: Any) -> Any:
        loaded_ids.append(model_id)
        return _FakeModel()

    fake_onnx_asr.load_model = _fake_load_model  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "onnx_asr", fake_onnx_asr)

    for raw in ("GigaAM-v4-e2e-ctc", "gigaam_v4_e2e_ctc"):
        eng = GigaAMOnnxSTT(model_name=raw)
        eng._ensure_loaded()
    assert loaded_ids == ["gigaam-v4-e2e-ctc", "gigaam-v4-e2e-ctc"]


def test_supertonic_voice_validation_speed_and_steps_clamping() -> None:
    default_tts = SupertonicTtsEngine()
    assert default_tts.voice == "F4"
    assert default_tts.speaker == "F4"
    assert default_tts.name == "supertonic:F4"
    assert default_tts.lang == "ru"
    assert default_tts.sample_rate == 44100
    assert default_tts.speed == pytest.approx(1.05)
    assert default_tts.total_steps == 7

    # Case-insensitive valid voices
    assert SupertonicTtsEngine(voice="m3").voice == "M3"
    assert SupertonicTtsEngine(voice=" f5 ").voice == "F5"

    # Legacy/invalid/empty voices fall back to F4
    assert SupertonicTtsEngine(voice="baya").voice == "F4"
    assert SupertonicTtsEngine(voice="invalid-voice").voice == "F4"
    assert SupertonicTtsEngine(voice="").voice == "F4"

    # Speed clamping to [0.7, 2.0] and non-finite fallback to 1.05
    assert SupertonicTtsEngine(speed=0.2).speed == pytest.approx(0.7)
    assert SupertonicTtsEngine(speed=3.5).speed == pytest.approx(2.0)
    assert SupertonicTtsEngine(speed=float("nan")).speed == pytest.approx(1.05)
    assert SupertonicTtsEngine(speed=float("inf")).speed == pytest.approx(1.05)

    # Diffusion step clamping to [1, 100]
    assert SupertonicTtsEngine(total_steps=0).total_steps == 1
    assert SupertonicTtsEngine(total_steps=250).total_steps == 100


def test_supertonic_resample_44100_to_24000_pcm16_and_empty_text() -> None:
    calls: list[dict[str, Any]] = []

    class _FakeSupertonic:
        sample_rate = 44100

        def get_voice_style(self, voice_name: str) -> dict[str, str]:
            return {"style": voice_name}

        def synthesize(
            self,
            *,
            text: str,
            voice_style: Any,
            total_steps: int,
            speed: float,
            lang: str,
        ) -> tuple[np.ndarray, np.ndarray]:
            calls.append(
                {
                    "text": text,
                    "voice_style": voice_style,
                    "total_steps": total_steps,
                    "speed": speed,
                    "lang": lang,
                }
            )
            # 0.1s 440 Hz sine wave at 44.1 kHz, shape (1, 4410)
            n = 4410
            t = np.arange(n, dtype=np.float32) / 44100.0
            wav = (0.5 * np.sin(2.0 * np.pi * 440.0 * t)).astype(np.float32).reshape(1, n)
            return wav, np.array([0.1], dtype=np.float32)

    tts = SupertonicTtsEngine(
        voice="M2",
        speed=1.15,
        total_steps=6,
        backend_loader=_FakeSupertonic,
    )
    ok, _ = tts.is_available()
    assert ok is True

    # Empty / whitespace text short-circuits without calling backend
    empty_audio = tts.synthesize_sync("   ")
    assert empty_audio.pcm16 == b""
    assert empty_audio.sample_rate == 44100
    assert empty_audio.engine == "supertonic:M2"
    assert calls == []

    # Real synthesis preserves native 44.1 kHz (4410 PCM16 samples = 8820 bytes)
    audio = tts.synthesize_sync("Привет, мир!")
    assert audio.sample_rate == 44100
    assert audio.engine == "supertonic:M2"
    assert len(audio.pcm16) == 4410 * 2
    samples = np.frombuffer(audio.pcm16, dtype="<i2")
    peak = int(np.max(np.abs(samples)))
    assert 15000 <= peak <= 17000
    assert len(calls) == 1
    assert calls[0] == {
        "text": "Привет, мир!",
        "voice_style": {"style": "M2"},
        "total_steps": 6,
        "speed": pytest.approx(1.15),
        "lang": "ru",
    }

    # Default F1 engine also outputs native 44.1 kHz
    tts_native = SupertonicTtsEngine(voice="F1", backend_loader=_FakeSupertonic)
    native_audio = tts_native.synthesize_sync("Тест")
    assert native_audio.sample_rate == 44100
    assert len(native_audio.pcm16) == 4410 * 2


def test_trim_silence_f32_trims_lead_and_trail_and_keeps_all_silent() -> None:
    sr = 24000
    pad_300ms = np.zeros(int(sr * 0.300), dtype=np.float32)
    tone_len = int(sr * 0.100)
    t = np.arange(tone_len, dtype=np.float32) / float(sr)
    tone = (0.5 * np.sin(2.0 * np.pi * 440.0 * t)).astype(np.float32)
    clip = np.concatenate([pad_300ms, tone, pad_300ms])

    trimmed = trim_silence_f32(clip, sr, threshold=0.008, lead_pad_ms=20.0, trail_pad_ms=40.0, fade_ms=5.0)
    audible = np.flatnonzero(np.abs(trimmed) > 0.008)
    assert audible.size > 0
    lead_ms = audible[0] * 1000.0 / sr
    trail_ms = (trimmed.size - 1 - audible[-1]) * 1000.0 / sr
    assert lead_ms == pytest.approx(20.0, abs=1.0)
    assert trail_ms == pytest.approx(40.0, abs=1.0)
    assert trimmed[0] == pytest.approx(0.0)
    assert trimmed[-1] == pytest.approx(0.0)

    # All-silent clip is returned untouched (never dropped)
    silent = np.full(int(sr * 0.25), 0.001, dtype=np.float32)
    untouched = trim_silence_f32(silent, sr)
    assert untouched.shape == silent.shape
    assert np.array_equal(untouched, silent)

    # Empty clip does not crash
    empty = np.array([], dtype=np.float32)
    assert trim_silence_f32(empty, sr).size == 0

    # SupertonicTtsEngine stores and updates silence trim params in place
    eng = SupertonicTtsEngine()
    assert eng.silence_threshold == pytest.approx(0.008)
    assert eng.silence_lead_pad_ms == pytest.approx(30.0)
    assert eng.silence_trail_pad_ms == pytest.approx(50.0)
    assert eng.silence_fade_ms == pytest.approx(5.0)
    eng.update_params(
        silence_threshold=0.015,
        silence_lead_pad_ms=10.0,
        silence_trail_pad_ms=25.0,
        silence_fade_ms=8.0,
    )
    assert eng.silence_threshold == pytest.approx(0.015)
    assert eng.silence_lead_pad_ms == pytest.approx(10.0)
    assert eng.silence_trail_pad_ms == pytest.approx(25.0)
    assert eng.silence_fade_ms == pytest.approx(8.0)


def test_create_tts_engine_selection_and_yaml_env_wiring(
    tmp_path: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    default_eng = create_tts_engine()
    assert isinstance(default_eng, SupertonicTtsEngine)
    assert default_eng.name == "supertonic:F4"
    assert default_eng.sample_rate == 44100

    silero_eng = create_tts_engine(tts_engine="silero", tts_speaker="xenia")
    assert isinstance(silero_eng, SileroTTS)
    assert silero_eng.name == "silero:xenia"

    piper_eng = create_tts_engine(tts_engine="piper", tts_speaker="ru_RU-dmitri-medium")
    assert isinstance(piper_eng, PiperOnnxTTS)
    assert piper_eng.name == "piper:ru_RU-dmitri-medium"

    unknown_eng = create_tts_engine(tts_engine="unknown_engine", tts_speaker="M4")
    assert isinstance(unknown_eng, SupertonicTtsEngine)
    assert unknown_eng.voice == "M4"

    # YAML config -> env vars -> MLWorkerService.from_env()
    cfg_file = tmp_path / "engram.yaml"
    cfg_file.write_text(
        "voice:\n"
        "  tts:\n"
        "    engine: supertonic\n"
        "    voice: F3\n"
        "    speed: 1.2\n"
        "    steps: 7\n",
        encoding="utf-8",
    )
    env: dict[str, str] = {"ENGRAM_CONFIG": str(cfg_file)}
    assert apply_yaml_config(env) == cfg_file
    assert env["TTS_ENGINE"] == "supertonic"
    assert env["TTS_VOICE"] == "F3"
    assert env["TTS_SPEED"] == "1.2"
    assert env["TTS_SUPERTONIC_STEPS"] == "7"

    for k in ("TTS_ENGINE", "TTS_VOICE", "TTS_SPEAKER", "TTS_SPEED", "TTS_SUPERTONIC_STEPS"):
        monkeypatch.delenv(k, raising=False)
    for k, v in env.items():
        if k != "ENGRAM_CONFIG":
            monkeypatch.setenv(k, v)
    svc = MLWorkerService.from_env()
    assert isinstance(svc.tts, SupertonicTtsEngine)
    assert svc.tts.voice == "F3"
    assert svc.tts.speed == pytest.approx(1.2)
    assert svc.tts.total_steps == 7
    rd = svc.readiness_payload()
    assert rd["tts"]["engine"] == "supertonic:F3"
    assert rd["tts"]["voice"] == "F3"
    assert rd["tts"]["speaker"] == "F3"
    assert rd["tts"]["speed"] == pytest.approx(1.2)
    assert rd["tts"]["total_steps"] == 7


@pytest.mark.asyncio
async def test_config_reload_supertonic_in_place_and_engine_switch(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv("ML_WORKER_SKIP_WARMUP", "1")
    loader_calls = 0
    style_calls: list[str] = []
    synth_calls: list[dict[str, Any]] = []

    class _FakeSupertonicBackend:
        sample_rate = 44100

        def get_voice_style(self, voice_name: str) -> dict[str, str]:
            style_calls.append(voice_name)
            return {"style": voice_name}

        def synthesize(
            self,
            *,
            text: str,
            voice_style: Any,
            total_steps: int,
            speed: float,
            lang: str,
        ) -> tuple[np.ndarray, np.ndarray]:
            synth_calls.append(
                {
                    "text": text,
                    "voice_style": voice_style,
                    "total_steps": total_steps,
                    "speed": speed,
                    "lang": lang,
                }
            )
            return np.zeros((1, 441), dtype=np.float32), np.array([0.01], dtype=np.float32)

    def _load_backend() -> _FakeSupertonicBackend:
        nonlocal loader_calls
        loader_calls += 1
        return _FakeSupertonicBackend()

    vad = SileroVADEngine(models_dir=None)
    stt = _StubSTT()
    tts = SupertonicTtsEngine(
        voice="F1",
        speed=1.05,
        total_steps=5,
        backend_loader=_load_backend,
    )
    # Prime the backend so ONNX is already loaded
    tts.synthesize_sync("Привет")
    assert loader_calls == 1
    assert style_calls == ["F1"]

    svc = MLWorkerService(vad=vad, stt=stt, tts=tts)
    runner = web.AppRunner(svc.build_app())
    await runner.setup()
    site = web.TCPSite(runner, "127.0.0.1", 0)
    await site.start()
    port = site._server.sockets[0].getsockname()[1]  # type: ignore[union-attr]
    base = f"http://127.0.0.1:{port}"

    try:
        async with aiohttp.ClientSession() as session:
            # 1. Invalid voice returns 400 and leaves engine untouched
            async with session.post(
                f"{base}/v1/config/reload",
                json={"tts": {"engine": "supertonic", "voice": "Z9"}},
            ) as resp:
                assert resp.status == 400
                err = await resp.json()
                assert err["ok"] is False
                assert err["error"] == "invalid_tts_voice"
            assert svc.tts is tts
            assert tts.voice == "F1"

            # 2. In-place Supertonic hot-reload updates voice/speed/steps with ZERO ONNX reload
            async with session.post(
                f"{base}/v1/config/reload",
                json={
                    "tts": {
                        "engine": "supertonic",
                        "voice": "m3",
                        "speed": 1.35,
                        "steps": 12,
                    }
                },
            ) as resp:
                assert resp.status == 200
                data = await resp.json()
                assert data["ok"] is True
                assert data["tts"]["engine"] == "supertonic:M3"
                assert data["tts"]["voice"] == "M3"
                assert data["tts"]["speed"] == pytest.approx(1.35)
                assert data["tts"]["total_steps"] == 12
                assert data["tts"]["sample_rate"] == 44100

            assert svc.tts is tts
            assert loader_calls == 1
            assert style_calls == ["F1", "M3"]

            async with session.post(f"{base}/v1/tts/synthesize", json={"text": "Тест"}) as rt:
                assert rt.status == 200
                assert rt.headers["X-Engine"] == "supertonic:M3"
            assert synth_calls[-1]["voice_style"] == {"style": "M3"}
            assert synth_calls[-1]["total_steps"] == 12
            assert synth_calls[-1]["speed"] == pytest.approx(1.35)

            # 3. Switching TTS engine and STT engine replaces engines cleanly
            async with session.post(
                f"{base}/v1/config/reload",
                json={
                    "stt": {
                        "engine": "faster_whisper",
                        "model": "small",
                        "quantization": "none",
                    },
                    "tts": {
                        "engine": "silero",
                        "speaker": "xenia",
                    },
                },
            ) as resp:
                assert resp.status == 200
                data = await resp.json()
                assert data["ok"] is True
                assert data["stt"]["engine"] == "faster_whisper:small"
                assert data["stt"]["model"] == "small"
                assert data["tts"]["engine"] == "silero:xenia"
                assert data["tts"]["speaker"] == "xenia"
            assert svc.tts is not tts
            assert isinstance(svc.tts, SileroTTS)

            # 4. Silero speaker update keeps same SileroTTS instance
            silero_inst = svc.tts
            async with session.post(
                f"{base}/v1/config/reload",
                json={"tts": {"engine": "silero", "speaker": "baya"}},
            ) as resp:
                assert resp.status == 200
                data = await resp.json()
                assert data["tts"]["engine"] == "silero:baya"
            assert svc.tts is silero_inst
    finally:
        await runner.cleanup()


def test_silero_tts_returns_silent_pcm_on_value_error(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    class _FailingSileroModel:
        def apply_tts(self, *, text: str, speaker: str, sample_rate: int) -> Any:
            raise ValueError(f"unsupported text: {text!r}")

    tts = SileroTTS(speaker="baya")
    monkeypatch.setattr(tts, "is_available", lambda: (True, "ready"))
    tts._model = _FailingSileroModel()

    with caplog.at_level("WARNING", logger="ml_worker.tts"):
        audio = tts.synthesize_sync("OK!")
    expected_len = (24000 // 50) * 2
    assert len(audio.pcm16) == expected_len
    assert audio.pcm16 == b"\x00" * expected_len
    assert audio.sample_rate == 24000
    assert audio.engine == "silero:baya"
    assert any(
        rec.levelname == "WARNING" and "unsupported text" in rec.message
        for rec in caplog.records
    )


def test_auto_best_tts_sample_rate_per_engine(tmp_path: Any) -> None:
    # Picks highest supported rate <= 44100 Hz (or minimum if all exceed 44100 Hz)
    assert best_tts_sample_rate(SILERO_SUPPORTED_SAMPLE_RATES) == 24000
    assert best_tts_sample_rate(SUPERTONIC_SUPPORTED_SAMPLE_RATES) == 44100
    assert best_tts_sample_rate((48000,)) == 48000

    # Each local engine picks its best supported rate automatically
    st = create_tts_engine(tts_engine="supertonic", tts_speaker="F4")
    assert isinstance(st, SupertonicTtsEngine)
    assert st.sample_rate == 44100

    silero = create_tts_engine(tts_engine="silero", tts_speaker="baya")
    assert isinstance(silero, SileroTTS)
    assert silero.sample_rate == 24000

    # Piper defaults to 22050 when no .onnx.json exists, and reads native rate when present
    piper_default = create_tts_engine(tts_engine="piper", tts_speaker="ru_RU-dmitri-medium")
    assert isinstance(piper_default, PiperOnnxTTS)
    assert piper_default.sample_rate == 22050

    (tmp_path / "ru_RU-custom-high.onnx.json").write_text(
        '{"audio": {"sample_rate": 24000}}', encoding="utf-8"
    )
    piper_native = create_tts_engine(
        tts_engine="piper", tts_speaker="ru_RU-custom-high", models_dir=tmp_path
    )
    assert isinstance(piper_native, PiperOnnxTTS)
    assert piper_native.sample_rate == 24000


@pytest.mark.asyncio
async def test_config_reload_auto_sample_rate_on_engine_switch(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv("ML_WORKER_SKIP_WARMUP", "1")
    svc = MLWorkerService(
        vad=SileroVADEngine(models_dir=None),
        stt=_StubSTT(),
        tts=SupertonicTtsEngine(voice="F4"),
    )
    runner = web.AppRunner(svc.build_app())
    await runner.setup()
    site = web.TCPSite(runner, "127.0.0.1", 0)
    await site.start()
    port = site._server.sockets[0].getsockname()[1]  # type: ignore[union-attr]
    base = f"http://127.0.0.1:{port}"

    try:
        async with aiohttp.ClientSession() as session:
            # Switching Supertonic -> Silero automatically selects 24000 Hz (and ignores any legacy sample_rate key)
            async with session.post(
                f"{base}/v1/config/reload",
                json={"tts": {"engine": "silero", "speaker": "baya", "sample_rate": 44100}},
            ) as resp:
                assert resp.status == 200
                data = await resp.json()
                assert data["ok"] is True
                assert data["tts"]["engine"] == "silero:baya"
                assert data["tts"]["sample_rate"] == 24000
            assert isinstance(svc.tts, SileroTTS)
            assert svc.tts.sample_rate == 24000

            # Updating Silero speaker stays in-place at 24000 Hz
            silero_inst = svc.tts
            async with session.post(
                f"{base}/v1/config/reload",
                json={"tts": {"engine": "silero", "speaker": "xenia"}},
            ) as resp:
                assert resp.status == 200
                data = await resp.json()
                assert data["tts"]["engine"] == "silero:xenia"
                assert data["tts"]["sample_rate"] == 24000
            assert svc.tts is silero_inst

            # Switching Silero -> Piper automatically selects native/22050 Hz
            async with session.post(
                f"{base}/v1/config/reload",
                json={"tts": {"engine": "piper", "speaker": "ru_RU-dmitri-medium"}},
            ) as resp:
                assert resp.status == 200
                data = await resp.json()
                assert data["tts"]["engine"] == "piper:ru_RU-dmitri-medium"
                assert data["tts"]["sample_rate"] == 22050
            assert isinstance(svc.tts, PiperOnnxTTS)
            assert svc.tts.sample_rate == 22050

            # Switching Piper -> Supertonic automatically selects 44100 Hz
            async with session.post(
                f"{base}/v1/config/reload",
                json={"tts": {"engine": "supertonic", "voice": "F4"}},
            ) as resp:
                assert resp.status == 200
                data = await resp.json()
                assert data["tts"]["engine"] == "supertonic:F4"
                assert data["tts"]["sample_rate"] == 44100
            assert isinstance(svc.tts, SupertonicTtsEngine)
            assert svc.tts.sample_rate == 44100
    finally:
        await runner.cleanup()
