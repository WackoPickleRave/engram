#!/usr/bin/env python3
"""Benchmark local CPU/ONNX VAD, STT, and TTS latencies against the <= 3.5 s ENGRAM gate.

Runs cleanly on Linux aarch64 CPU servers and macOS Apple Silicon without CUDA.
Exits non-zero if the latency gate fails or if any voice component runs on a synthetic/fallback backend.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import statistics
import sys
import time
from pathlib import Path

import numpy as np

# Allow running directly from repo root without editable install
_ROOT = Path(__file__).resolve().parents[2]
_ML_DIR = _ROOT / "services" / "ml-worker"
if str(_ML_DIR) not in sys.path:
    sys.path.insert(0, str(_ML_DIR))

from ml_worker.stt import create_stt_engine
from ml_worker.tts import create_tts_engine
from ml_worker.vad import FRAME_SAMPLES, SAMPLE_RATE, SileroVADEngine

GATE_TOTAL_MS = 3500.0
DEFAULT_VAD_EOU_MS = 700.0
DEFAULT_ESTIMATED_LLM_FIRST_TOKEN_MS = 1100.0


def _percentile(values: list[float], pct: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    idx = min(len(ordered) - 1, max(0, int(round((pct / 100.0) * (len(ordered) - 1)))))
    return round(ordered[idx], 2)


def _generate_test_pcm(seconds: float = 2.0) -> bytes:
    t = np.linspace(0.0, seconds, int(SAMPLE_RATE * seconds), endpoint=False, dtype=np.float32)
    sig = 0.25 * np.sin(2.0 * np.pi * 220.0 * t) * (0.5 + 0.5 * np.sin(2.0 * np.pi * 3.0 * t))
    return (sig * 32767.0).astype(np.int16).tobytes()


def run_benchmark(iterations: int, llm_budget_ms: float) -> dict[str, object]:
    models_dir = Path(os.environ.get("ENGRAM_MODELS_DIR", "/var/lib/engram/models"))
    vad = SileroVADEngine(
        models_dir=models_dir,
        threshold=float(os.environ.get("VAD_THRESHOLD", "0.5")),
    )
    stt = create_stt_engine(
        stt_engine=os.environ.get("STT_ENGINE", "gigaam_onnx"),
        stt_model=os.environ.get("STT_MODEL", "v4_e2e_ctc"),
        models_dir=models_dir,
    )
    tts_engine = os.environ.get("TTS_ENGINE", "supertonic").strip() or "supertonic"
    env_voice = os.environ.get("TTS_VOICE", "").strip()
    env_speaker = os.environ.get("TTS_SPEAKER", "").strip()
    tts_speaker = (
        (env_voice or env_speaker or "F1")
        if tts_engine.lower() == "supertonic"
        else (env_speaker or env_voice or "baya")
    )
    tts = create_tts_engine(
        tts_engine=tts_engine,
        tts_speaker=tts_speaker,
        tts_sample_rate=int(os.environ.get("TTS_SAMPLE_RATE", "24000")),
        tts_speed=float(os.environ.get("TTS_SPEED", "1.05")),
        tts_total_steps=int(os.environ.get("TTS_SUPERTONIC_STEPS", "5")),
        models_dir=models_dir,
    )

    pcm_2s = _generate_test_pcm(2.0)
    frame_bytes = FRAME_SAMPLES * 2
    frames = [pcm_2s[i : i + frame_bytes] for i in range(0, len(pcm_2s), frame_bytes)]

    # 1. VAD per-frame latency
    vad_real = vad.backend == "silero_onnx"
    vad_frame_ms: list[float] = []
    for _ in range(iterations):
        vad.reset("bench")
        for fr in frames[:20]:
            t0 = time.perf_counter()
            vad.process_frame(fr, session_id="bench")
            vad_frame_ms.append((time.perf_counter() - t0) * 1000.0)

    # 2. STT latency
    stt_ok, stt_detail = stt.is_available()
    stt_ms: list[float] = []
    stt_note = stt_detail
    if stt_ok:
        try:
            for _ in range(iterations):
                res = stt.transcribe_sync(pcm_2s, sample_rate=SAMPLE_RATE)
                stt_ms.append(res.latency_ms)
        except Exception as exc:
            stt_ok = False
            stt_note = f"runtime unavailable: {exc}"

    # 3. TTS first-phrase latency
    tts_ok, tts_detail = tts.is_available()
    tts_ms: list[float] = []
    sample_phrase = "Привет, локальный голосовой контур ENGRAM готов к работе."
    for _ in range(iterations):
        audio = tts.synthesize_sync(sample_phrase)
        tts_ms.append(audio.latency_ms)

    vad_p50 = _percentile(vad_frame_ms, 50)
    vad_p95 = _percentile(vad_frame_ms, 95)
    stt_p50 = _percentile(stt_ms, 50) if stt_ms else None
    stt_p95 = _percentile(stt_ms, 95) if stt_ms else None
    tts_p50 = _percentile(tts_ms, 50)
    tts_p95 = _percentile(tts_ms, 95)

    estimated_total_p50 = (
        round(DEFAULT_VAD_EOU_MS + (stt_p50 or 0.0) + llm_budget_ms + tts_p50, 2)
        if stt_p50 is not None
        else None
    )
    estimated_total_p95 = (
        round(DEFAULT_VAD_EOU_MS + (stt_p95 or 0.0) + llm_budget_ms + tts_p95, 2)
        if stt_p95 is not None
        else None
    )
    all_real = vad_real and stt_ok and tts_ok
    gate_passed = (
        all_real
        and estimated_total_p95 is not None
        and estimated_total_p95 <= GATE_TOTAL_MS
    )

    return {
        "platform": platform.platform(),
        "machine": platform.machine(),
        "iterations": iterations,
        "gate_total_ms": GATE_TOTAL_MS,
        "all_real_backends": all_real,
        "vad": {
            "backend": vad.backend,
            "mode": "real" if vad_real else "synthetic",
            "frame_p50_ms": vad_p50,
            "frame_p95_ms": vad_p95,
            "mean_ms": round(statistics.fmean(vad_frame_ms), 2) if vad_frame_ms else 0.0,
        },
        "stt": {
            "engine": stt.name,
            "mode": "real" if stt_ok else "synthetic",
            "available": stt_ok,
            "note": stt_note,
            "p50_ms": stt_p50,
            "p95_ms": stt_p95,
        },
        "tts": {
            "engine": tts.name,
            "mode": "real" if tts_ok else "synthetic",
            "available": tts_ok,
            "note": tts_detail,
            "p50_ms": tts_p50,
            "p95_ms": tts_p95,
        },
        "total_pipeline_estimate_ms": {
            "vad_eou_ms": DEFAULT_VAD_EOU_MS,
            "llm_first_token_budget_ms": llm_budget_ms,
            "p50_ms": estimated_total_p50,
            "p95_ms": estimated_total_p95,
            "gate_passed": gate_passed,
        },
    }


def tts_ok_label(tts: dict[str, object]) -> str:
    return "yes (real)" if tts.get("available") else f"no (synthetic: {tts.get('note')})"


def main() -> None:
    parser = argparse.ArgumentParser(description="Benchmark ENGRAM local voice latencies (CPU/ONNX)")
    parser.add_argument("--iterations", type=int, default=3, help="Number of measurement iterations")
    parser.add_argument(
        "--llm-budget-ms",
        type=float,
        default=DEFAULT_ESTIMATED_LLM_FIRST_TOKEN_MS,
        help="Assumed OpenCode/LLM first-token latency budget (ms) for total E2E estimate",
    )
    parser.add_argument("--json", action="store_true", help="Output raw JSON")
    args = parser.parse_args()

    report = run_benchmark(args.iterations, args.llm_budget_ms)
    tot = report["total_pipeline_estimate_ms"]
    assert isinstance(tot, dict)
    passed = bool(tot.get("gate_passed"))

    if args.json:
        print(json.dumps(report, indent=2, ensure_ascii=False))
        sys.exit(0 if passed else 1)

    print("=== ENGRAM Voice Pipeline CPU/ONNX Benchmark ===")
    print(f"Host: {report['platform']} ({report['machine']})")
    vad = report["vad"]
    stt = report["stt"]
    tts = report["tts"]
    assert isinstance(vad, dict) and isinstance(stt, dict) and isinstance(tts, dict)
    print(
        f"VAD ({vad['backend']}, mode={vad['mode']}): "
        f"frame p50={vad['frame_p50_ms']} ms, p95={vad['frame_p95_ms']} ms"
    )
    print(
        f"STT ({stt['engine']}, mode={stt['mode']}): "
        f"available={stt['available']}, p50={stt['p50_ms']} ms, p95={stt['p95_ms']} ms ({stt['note']})"
    )
    print(
        f"TTS ({tts['engine']}, mode={tts['mode']}): "
        f"available={tts_ok_label(tts)}, p50={tts['p50_ms']} ms, p95={tts['p95_ms']} ms"
    )
    print(
        f"Total estimate (EOU 700ms + STT + LLM {tot['llm_first_token_budget_ms']}ms + TTS): "
        f"p50={tot['p50_ms']} ms, p95={tot['p95_ms']} ms | "
        f"Real backends={report['all_real_backends']} | Gate <= {GATE_TOTAL_MS} ms: "
        f"{'PASS' if passed else 'FAIL'}"
    )
    sys.exit(0 if passed else 1)


if __name__ == "__main__":
    main()
