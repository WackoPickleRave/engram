import { useCallback, useEffect, useRef, useState } from "react";
import { apiFetch, buildRequestHeaders, getStoredToken } from "@/lib/api";
import {
  addHoldSource,
  clearHoldSources,
  removeHoldSource,
  removeHoldSourcesMatching,
} from "@/lib/ptt";
import {
  getCachedTtsChunkerSettings,
  setCachedTtsChunkerSettings,
  splitTextForTts,
} from "@/lib/ttsChunker";
import type { VoiceLocalSettings } from "@/types/engram";

export type WebVoiceStatus =
  | "idle"
  | "connecting"
  | "listening"
  | "thinking"
  | "speaking";

const PLAYBACK_FULL_GAIN = 1.0;
const PLAYBACK_DUCKED_GAIN = 0.2;
const DUCK_RAMP_TIME_CONSTANT_SEC = 0.03;
const SILENCE_INTERVAL_MS = 20;
// 20 ms of 16 kHz mono PCM16 silence (320 samples = 640 zero bytes), sent after release so backend VAD finalizes naturally.
const SILENT_PCM16_FRAME = new Int16Array(320).buffer;
// shortcut: fixed PCM16 peak gate (500/32768) for browser-side barge-in; tune or replace with VAD if real mic gain or speaker bleed false-triggers.
const BARGE_IN_MIN_PEAK = 500;
const BARGE_IN_MIN_LOUD_SAMPLES = 960; // 60 ms @ 16 kHz (works for both 20 ms AudioWorklet and ScriptProcessor chunks)
const BARGE_IN_PREROLL_MAX_FRAMES = 15; // ~300 ms ring buffer at 20 ms/frame

function pcm16Peak(buf: ArrayBuffer): number {
  const samples = new Int16Array(buf, 0, buf.byteLength >> 1);
  let peak = 0;
  for (let i = 0; i < samples.length; i++) {
    const abs = Math.abs(samples[i]);
    if (abs > peak) peak = abs;
  }
  return peak;
}

function getAudioContextCtor(): typeof AudioContext | null {
  if (typeof window === "undefined") return null;
  return (
    window.AudioContext ||
    (window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext ||
    null
  );
}

// 46-byte valid 1-sample silent WAV (8 kHz, mono, PCM16) used to unlock HTMLAudioElement inside user gestures.
const SILENT_WAV_DATA_URI =
  "data:audio/wav;base64,UklGRiYAAABXQVZFZm10IBAAAAABAAEAQB8AAIA+AAACABAAZGF0YQIAAAAAAA==";

/** Hint iOS 17+ Safari to route audio to the media loudspeaker (and play even in Silent mode). */
function setAudioSessionType(sessionType: "playback" | "play-and-record") {
  try {
    const nav = navigator as Navigator & { audioSession?: { type: string } };
    if (nav.audioSession) {
      nav.audioSession.type = sessionType;
    }
  } catch {
    // unsupported browser or restricted context
  }
}

async function resumeContextWithTimeout(ctx: AudioContext, timeoutMs: number): Promise<void> {
  if ((ctx.state as string) === "running") return;
  await Promise.race([
    ctx.resume().catch(() => {}),
    new Promise<void>((resolve) => window.setTimeout(resolve, timeoutMs)),
  ]);
}

function buildVoiceWsUrl(): string {
  const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
  const base = `${proto}//${window.location.host}/api/dialogue/voice/ws`;
  const token = getStoredToken();
  return token ? `${base}?token=${encodeURIComponent(token)}` : base;
}

// Inline AudioWorklet that resamples browser native sample rate -> 16 kHz mono PCM16 LE
// and emits 20 ms frames (320 samples = 640 bytes) to match Pulsar / DialogueFsm.
const PCM16_CAPTURE_WORKLET_CODE = `
class EngramPcm16CaptureProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this.targetRate = 16000;
    this.ratio = sampleRate / this.targetRate;
    this.phase = 0;
    this.prevSample = 0;
    this.frameSamples = 320;
    this.outBuf = new Int16Array(this.frameSamples);
    this.outIdx = 0;
  }

  process(inputs) {
    const input = inputs[0];
    if (!input || !input[0] || input[0].length === 0) return true;
    const ch = input[0];
    let pos = this.phase;
    while (pos < ch.length) {
      const idx = Math.floor(pos);
      const frac = pos - idx;
      const s0 = idx === 0 && pos < 1 ? this.prevSample : ch[idx];
      const s1 = idx + 1 < ch.length ? ch[idx + 1] : ch[ch.length - 1];
      const sample = s0 + (s1 - s0) * frac;
      const clamped = sample < -1 ? -1 : sample > 1 ? 1 : sample;
      this.outBuf[this.outIdx++] = clamped < 0 ? Math.round(clamped * 32768) : Math.round(clamped * 32767);
      if (this.outIdx >= this.frameSamples) {
        const copy = new Int16Array(this.outBuf);
        this.port.postMessage(copy.buffer, [copy.buffer]);
        this.outIdx = 0;
      }
      pos += this.ratio;
    }
    this.prevSample = ch[ch.length - 1];
    this.phase = pos - ch.length;
    return true;
  }
}
registerProcessor("engram-pcm16-capture", EngramPcm16CaptureProcessor);
`;

function downsampleFloat32ToPcm16(
  input: Float32Array,
  inputRate: number,
  targetRate = 16000
): ArrayBuffer {
  const ratio = inputRate / targetRate;
  const outLen = Math.max(1, Math.floor(input.length / ratio));
  const out = new Int16Array(outLen);
  for (let i = 0; i < outLen; i++) {
    const pos = i * ratio;
    const idx = Math.floor(pos);
    const frac = pos - idx;
    const s0 = input[idx] ?? 0;
    const s1 = input[Math.min(idx + 1, input.length - 1)] ?? s0;
    const sample = s0 + (s1 - s0) * frac;
    const clamped = sample < -1 ? -1 : sample > 1 ? 1 : sample;
    out[i] = clamped < 0 ? Math.round(clamped * 32768) : Math.round(clamped * 32767);
  }
  return out.buffer;
}

export function useWebVoiceChat({
  disabled,
  outputGain,
  onUnauthorized,
  onCompleted,
}: {
  disabled: boolean;
  outputGain?: number;
  onUnauthorized?: () => void;
  onCompleted?: () => void;
}) {
  const [status, setStatus] = useState<WebVoiceStatus>("idle");
  const [isCallOpen, setIsCallOpen] = useState(false);
  const [isPttPressed, setIsPttPressed] = useState(false);
  const [isTransmitting, setIsTransmitting] = useState(false);
  const [error, setError] = useState("");
  const [loadingEntryId, setLoadingEntryId] = useState<string | null>(null);
  const [playingEntryId, setPlayingEntryId] = useState<string | null>(null);

  // Voice WebSocket & Push-to-Talk refs
  const isCallOpenRef = useRef(false);
  const serverStateRef = useRef<WebVoiceStatus>("idle");
  const wsRef = useRef<WebSocket | null>(null);
  const wsOpenPromiseRef = useRef<Promise<boolean> | null>(null);
  const resolveWsOpenRef = useRef<((ok: boolean) => void) | null>(null);
  const callGenRef = useRef(0);
  const pttGenRef = useRef(0);
  const holdSourcesRef = useRef<Set<string>>(new Set());
  const isHoldingRef = useRef(false);
  const pttHoldSentRef = useRef(false);
  const hadTransmittedRef = useRef(false);
  const silenceTimerRef = useRef<number | null>(null);
  const preRollFramesRef = useRef<ArrayBuffer[]>([]);
  const bargeInLoudSamplesRef = useRef(0);
  const interruptedThisHoldRef = useRef(false);

  // Active mic capture refs (only populated while PTT is held)
  const streamRef = useRef<MediaStream | null>(null);
  const sourceNodeRef = useRef<MediaStreamAudioSourceNode | null>(null);
  const workletNodeRef = useRef<AudioWorkletNode | null>(null);
  const scriptNodeRef = useRef<ScriptProcessorNode | null>(null);
  const muteGainRef = useRef<GainNode | null>(null);
  const workletLoadedCtxRef = useRef<WeakMap<AudioContext, Promise<void>>>(new WeakMap());

  // Streaming PCM16 playback queue refs
  const streamSampleRateRef = useRef(24000);
  const nextPlayTimeRef = useRef(0);
  const scheduledSourcesRef = useRef<Set<AudioBufferSourceNode>>(new Set());
  const audioEndPendingRef = useRef(false);
  const playbackGainRef = useRef<{ ctx: AudioContext; node: GainNode; ducked: boolean } | null>(null);

  // One-shot TTS playback refs (used for "Озвучить" button on chat messages)
  const audioElRef = useRef<HTMLAudioElement | null>(null);
  const blobUrlRef = useRef<string | null>(null);
  const playbackGenRef = useRef(0);
  const oneShotAbortRef = useRef<AbortController | null>(null);
  const audioCtxRef = useRef<AudioContext | null>(null);
  const activeOneShotSourceRef = useRef<AudioBufferSourceNode | null>(null);
  const clipUrlCacheRef = useRef<Map<string, string[]>>(new Map());
  const outputGainRef = useRef<number | undefined>(outputGain);
  outputGainRef.current = outputGain;

  useEffect(() => {
    if (disabled) return;
    const controller = new AbortController();
    void apiFetch<{ ok?: boolean; settings?: VoiceLocalSettings }>("/api/voice/local-settings", {
      onUnauthorized,
      signal: controller.signal,
    })
      .then((res) => {
        if (!controller.signal.aborted && res.ok && res.data?.settings?.tts?.chunker) {
          setCachedTtsChunkerSettings(res.data.settings.tts.chunker);
        }
      })
      .catch(() => {});
    return () => controller.abort();
  }, [disabled, onUnauthorized]);

  const isSupported =
    typeof window !== "undefined" &&
    typeof navigator !== "undefined" &&
    Boolean(navigator.mediaDevices?.getUserMedia) &&
    Boolean(getAudioContextCtor()) &&
    typeof WebSocket !== "undefined";

  const isSecureContext =
    typeof window === "undefined" ? true : Boolean(window.isSecureContext);

  const ensureAudioElement = useCallback((): HTMLAudioElement | null => {
    if (typeof Audio === "undefined") return null;
    if (!audioElRef.current) {
      const el = new Audio();
      el.preload = "auto";
      el.setAttribute("playsinline", "");
      (el as HTMLAudioElement & { playsInline?: boolean }).playsInline = true;
      audioElRef.current = el;
    }
    return audioElRef.current;
  }, []);

  const ensureAudioContext = useCallback((): AudioContext | null => {
    const Ctor = getAudioContextCtor();
    if (!Ctor) return null;
    if (!audioCtxRef.current || audioCtxRef.current.state === "closed") {
      audioCtxRef.current = new Ctor();
    }
    return audioCtxRef.current;
  }, []);

  const getPlaybackDestination = useCallback((ctx: AudioContext): AudioNode => {
    if (playbackGainRef.current?.ctx === ctx) {
      return playbackGainRef.current.node;
    }
    if (typeof ctx.createGain === "function") {
      const node = ctx.createGain();
      const ducked = isHoldingRef.current;
      node.gain.value = ducked ? PLAYBACK_DUCKED_GAIN : PLAYBACK_FULL_GAIN;
      node.connect(ctx.destination);
      playbackGainRef.current = { ctx, node, ducked };
      return node;
    }
    return ctx.destination;
  }, []);

  const setPlaybackDucked = useCallback((ducked: boolean) => {
    const entry = playbackGainRef.current;
    if (!entry || (entry.ctx.state as string) === "closed") return;
    entry.ducked = ducked;
    const target = ducked ? PLAYBACK_DUCKED_GAIN : PLAYBACK_FULL_GAIN;
    const param = entry.node.gain;
    if (typeof param.setTargetAtTime === "function") {
      param.cancelScheduledValues?.(entry.ctx.currentTime);
      param.setTargetAtTime(target, entry.ctx.currentTime, DUCK_RAMP_TIME_CONSTANT_SEC);
    } else {
      param.value = target;
    }
  }, []);

  const stopSilenceFrames = useCallback(() => {
    if (silenceTimerRef.current !== null) {
      window.clearInterval(silenceTimerRef.current);
      silenceTimerRef.current = null;
    }
  }, []);

  const resetBargeIn = useCallback(() => {
    preRollFramesRef.current = [];
    bargeInLoudSamplesRef.current = 0;
    interruptedThisHoldRef.current = false;
  }, []);

  const startSilenceFrames = useCallback(() => {
    if (
      silenceTimerRef.current !== null ||
      !hadTransmittedRef.current ||
      !isCallOpenRef.current ||
      isHoldingRef.current ||
      serverStateRef.current !== "listening"
    ) {
      return;
    }
    silenceTimerRef.current = window.setInterval(() => {
      const ws = wsRef.current;
      if (
        !isCallOpenRef.current ||
        isHoldingRef.current ||
        !hadTransmittedRef.current ||
        serverStateRef.current !== "listening" ||
        !ws ||
        ws.readyState !== WebSocket.OPEN
      ) {
        stopSilenceFrames();
        return;
      }
      try {
        ws.send(SILENT_PCM16_FRAME);
      } catch {
        stopSilenceFrames();
      }
    }, SILENCE_INTERVAL_MS);
  }, [stopSilenceFrames]);

  const revokeBlobUrl = useCallback(() => {
    if (blobUrlRef.current) {
      URL.revokeObjectURL(blobUrlRef.current);
      blobUrlRef.current = null;
    }
  }, []);

  const stopStreamPlayback = useCallback(() => {
    audioEndPendingRef.current = false;
    nextPlayTimeRef.current = 0;
    for (const src of scheduledSourcesRef.current) {
      src.onended = null;
      try {
        src.stop();
      } catch {
        // already stopped
      }
      try {
        src.disconnect();
      } catch {
        // ignore
      }
    }
    scheduledSourcesRef.current.clear();
  }, []);

  const stopOneShotPlayback = useCallback(() => {
    playbackGenRef.current += 1;
    if (oneShotAbortRef.current) {
      oneShotAbortRef.current.abort();
      oneShotAbortRef.current = null;
    }
    const el = audioElRef.current;
    if (el) {
      el.onended = null;
      el.onerror = null;
      try {
        el.pause();
      } catch {
        // ignore
      }
    }
    revokeBlobUrl();
    if (activeOneShotSourceRef.current) {
      try {
        activeOneShotSourceRef.current.stop();
      } catch {
        // already stopped
      }
      activeOneShotSourceRef.current.disconnect();
      activeOneShotSourceRef.current = null;
    }
    setLoadingEntryId(null);
    setPlayingEntryId(null);
    setStatus((prev) => (!isCallOpenRef.current && prev === "speaking" ? "idle" : prev));
  }, [revokeBlobUrl]);

  const stopPlayback = useCallback(() => {
    stopStreamPlayback();
    stopOneShotPlayback();
  }, [stopOneShotPlayback, stopStreamPlayback]);

  /** Synchronously unlock AudioContext & HTMLAudioElement inside a user gesture. */
  const unlockAudio = useCallback(
    (sessionType: "playback" | "play-and-record" = "playback") => {
      setAudioSessionType(sessionType);

      const el = ensureAudioElement();
      if (el) {
        el.onended = null;
        el.onerror = null;
        try {
          el.src = SILENT_WAV_DATA_URI;
          const p = el.play();
          if (p) {
            void p.catch(() => {});
          }
        } catch {
          // ignore
        }
      }

      const ctx = ensureAudioContext();
      if (ctx) {
        if ((ctx.state as string) !== "running") {
          void ctx.resume().catch(() => {});
        }
        try {
          const buf = ctx.createBuffer(1, 1, 22050);
          const src = ctx.createBufferSource();
          src.buffer = buf;
          src.connect(ctx.destination);
          src.start(0);
        } catch {
          // ignore
        }
      }
    },
    [ensureAudioContext, ensureAudioElement]
  );

  const cleanupLiveCapture = useCallback(() => {
    if (workletNodeRef.current) {
      workletNodeRef.current.port.onmessage = null;
      try {
        workletNodeRef.current.disconnect();
      } catch {
        // ignore
      }
      workletNodeRef.current = null;
    }
    if (scriptNodeRef.current) {
      scriptNodeRef.current.onaudioprocess = null;
      try {
        scriptNodeRef.current.disconnect();
      } catch {
        // ignore
      }
      scriptNodeRef.current = null;
    }
    if (sourceNodeRef.current) {
      try {
        sourceNodeRef.current.disconnect();
      } catch {
        // ignore
      }
      sourceNodeRef.current = null;
    }
    if (muteGainRef.current) {
      try {
        muteGainRef.current.disconnect();
      } catch {
        // ignore
      }
      muteGainRef.current = null;
    }
    if (streamRef.current) {
      for (const track of streamRef.current.getTracks()) {
        track.stop();
      }
      streamRef.current = null;
    }
  }, []);

  const sendPttHold = useCallback((ws: WebSocket | null, active: boolean) => {
    if (active) {
      if (pttHoldSentRef.current) return;
      if (ws && ws.readyState === WebSocket.OPEN) {
        try {
          ws.send(JSON.stringify({ type: "ptt_hold", active: true }));
          pttHoldSentRef.current = true;
        } catch {
          // ignore
        }
      }
      return;
    }
    if (!pttHoldSentRef.current) return;
    pttHoldSentRef.current = false;
    if (ws && ws.readyState === WebSocket.OPEN) {
      try {
        ws.send(JSON.stringify({ type: "ptt_hold", active: false }));
      } catch {
        // ignore
      }
    }
  }, []);

  const sendPlaybackDone = useCallback(
    (ws: WebSocket | null) => {
      if (ws && ws.readyState === WebSocket.OPEN) {
        try {
          ws.send(JSON.stringify({ type: "playback_done" }));
        } catch {
          // ignore
        }
      }
      onCompleted?.();
    },
    [onCompleted]
  );

  const enqueuePcm16Chunk = useCallback(
    (rawBuffer: ArrayBuffer, ws: WebSocket) => {
      const ctx = ensureAudioContext();
      if (!ctx || rawBuffer.byteLength < 2) return;
      if ((ctx.state as string) !== "running") {
        void ctx.resume().catch(() => {});
      }
      const dest = getPlaybackDestination(ctx);
      if (
        playbackGainRef.current?.ctx === ctx &&
        playbackGainRef.current.ducked !== isHoldingRef.current
      ) {
        setPlaybackDucked(isHoldingRef.current);
      }

      const byteLen = rawBuffer.byteLength - (rawBuffer.byteLength % 2);
      const pcm16 = new Int16Array(rawBuffer, 0, byteLen / 2);
      if (pcm16.length === 0) return;

      const float32 = new Float32Array(pcm16.length);
      for (let i = 0; i < pcm16.length; i++) {
        float32[i] = pcm16[i] / 32768;
      }

      const sr = streamSampleRateRef.current || 24000;
      const audioBuf = ctx.createBuffer(1, float32.length, sr);
      audioBuf.copyToChannel(float32, 0);

      const src = ctx.createBufferSource();
      src.buffer = audioBuf;
      src.connect(dest);

      const now = ctx.currentTime;
      const startAt = Math.max(now + 0.015, nextPlayTimeRef.current);
      nextPlayTimeRef.current = startAt + audioBuf.duration;

      scheduledSourcesRef.current.add(src);
      src.onended = () => {
        scheduledSourcesRef.current.delete(src);
        try {
          src.disconnect();
        } catch {
          // ignore
        }
        if (audioEndPendingRef.current && scheduledSourcesRef.current.size === 0) {
          audioEndPendingRef.current = false;
          nextPlayTimeRef.current = 0;
          sendPlaybackDone(ws);
        }
      };

      try {
        src.start(startAt);
      } catch {
        scheduledSourcesRef.current.delete(src);
      }
    },
    [ensureAudioContext, getPlaybackDestination, sendPlaybackDone, setPlaybackDucked]
  );

  const closeVoiceCall = useCallback(() => {
    callGenRef.current += 1;
    pttGenRef.current += 1;
    stopSilenceFrames();
    resetBargeIn();
    holdSourcesRef.current.clear();
    isHoldingRef.current = false;
    hadTransmittedRef.current = false;
    resolveWsOpenRef.current?.(false);
    resolveWsOpenRef.current = null;
    wsOpenPromiseRef.current = null;

    const ws = wsRef.current;
    wsRef.current = null;
    sendPttHold(ws, false);
    if (ws) {
      ws.onopen = null;
      ws.onmessage = null;
      ws.onerror = null;
      ws.onclose = null;
      if (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING) {
        try {
          ws.close();
        } catch {
          // ignore
        }
      }
    }
    cleanupLiveCapture();
    stopStreamPlayback();
    setPlaybackDucked(false);
    setAudioSessionType("playback");
    isCallOpenRef.current = false;
    serverStateRef.current = "idle";
    setIsCallOpen(false);
    setIsPttPressed(false);
    setIsTransmitting(false);
    setStatus("idle");
  }, [cleanupLiveCapture, resetBargeIn, sendPttHold, setPlaybackDucked, stopSilenceFrames, stopStreamPlayback]);

  const openVoiceCall = useCallback(() => {
    if (disabled || isCallOpenRef.current) return;
    setError("");
    stopOneShotPlayback();

    if (!isSecureContext) {
      setError("Микрофон в браузере требует HTTPS (например, https://engram.server.lan).");
      return;
    }
    if (!isSupported) {
      setError("Ваш браузер не поддерживает потоковую передачу с микрофона.");
      return;
    }

    unlockAudio("play-and-record");

    const gen = ++callGenRef.current;
    isCallOpenRef.current = true;
    pttHoldSentRef.current = false;
    hadTransmittedRef.current = false;
    serverStateRef.current = "connecting";
    setIsCallOpen(true);
    setStatus("connecting");

    const ws = new WebSocket(buildVoiceWsUrl());
    ws.binaryType = "arraybuffer";
    wsRef.current = ws;

    let resolvedOpen = false;
    const finishOpenWait = (ok: boolean) => {
      if (resolvedOpen) return;
      resolvedOpen = true;
      resolveWsOpenRef.current = null;
      openResolve(ok);
    };
    let openResolve: (ok: boolean) => void = () => {};
    wsOpenPromiseRef.current = new Promise<boolean>((resolve) => {
      openResolve = resolve;
    });
    resolveWsOpenRef.current = finishOpenWait;

    ws.onopen = () => {
      finishOpenWait(true);
      if (gen !== callGenRef.current) return;
      if (isHoldingRef.current) {
        sendPttHold(ws, true);
      }
      if (serverStateRef.current === "connecting") {
        serverStateRef.current = "listening";
        setStatus("listening");
      }
    };

    ws.onmessage = (ev) => {
      if (gen !== callGenRef.current) return;
      if (ev.data instanceof ArrayBuffer) {
        enqueuePcm16Chunk(ev.data, ws);
        return;
      }
      if (typeof ev.data === "string") {
        try {
          const msg = JSON.parse(ev.data) as {
            type?: string;
            state?: string;
            sample_rate?: number;
          };
          switch (msg.type) {
            case "state": {
              const st = (msg.state || "").toLowerCase();
              if (st === "listening" || st === "follow_up") {
                serverStateRef.current = "listening";
                if (preRollFramesRef.current.length > 0) {
                  if (
                    isHoldingRef.current &&
                    bargeInLoudSamplesRef.current > 0 &&
                    ws.readyState === WebSocket.OPEN
                  ) {
                    for (const frame of preRollFramesRef.current) ws.send(frame);
                    hadTransmittedRef.current = true;
                  }
                  preRollFramesRef.current = [];
                  bargeInLoudSamplesRef.current = 0;
                }
                setStatus("listening");
                if (hadTransmittedRef.current && !isHoldingRef.current) {
                  startSilenceFrames();
                }
              } else if (st === "thinking") {
                serverStateRef.current = "thinking";
                hadTransmittedRef.current = false;
                stopSilenceFrames();
                setStatus("thinking");
              } else if (st === "speaking") {
                serverStateRef.current = "speaking";
                hadTransmittedRef.current = false;
                stopSilenceFrames();
                setStatus("speaking");
              } else if (st === "idle") {
                serverStateRef.current = "idle";
                hadTransmittedRef.current = false;
                preRollFramesRef.current = [];
                bargeInLoudSamplesRef.current = 0;
                stopSilenceFrames();
                onCompleted?.();
                setStatus("idle");
              }
              break;
            }
            case "audio_start": {
              stopStreamPlayback();
              streamSampleRateRef.current = msg.sample_rate || 24000;
              audioEndPendingRef.current = false;
              serverStateRef.current = "speaking";
              if (!interruptedThisHoldRef.current) hadTransmittedRef.current = false;
              stopSilenceFrames();
              setStatus("speaking");
              break;
            }
            case "audio_end": {
              audioEndPendingRef.current = true;
              if (scheduledSourcesRef.current.size === 0) {
                audioEndPendingRef.current = false;
                nextPlayTimeRef.current = 0;
                sendPlaybackDone(ws);
              }
              break;
            }
            case "audio_abort": {
              stopStreamPlayback();
              if (!isHoldingRef.current) {
                setPlaybackDucked(false);
              }
              break;
            }
          }
        } catch {
          // ignore malformed JSON
        }
      }
    };

    ws.onerror = () => {
      if (gen !== callGenRef.current) return;
      setError("Ошибка соединения голосового канала.");
    };

    ws.onclose = (ev) => {
      finishOpenWait(false);
      if (gen !== callGenRef.current) return;
      stopSilenceFrames();
      resetBargeIn();
      pttGenRef.current += 1;
      holdSourcesRef.current.clear();
      isHoldingRef.current = false;
      pttHoldSentRef.current = false;
      hadTransmittedRef.current = false;
      cleanupLiveCapture();
      stopStreamPlayback();
      setPlaybackDucked(false);
      setAudioSessionType("playback");
      wsRef.current = null;
      wsOpenPromiseRef.current = null;
      isCallOpenRef.current = false;
      serverStateRef.current = "idle";
      setIsCallOpen(false);
      setIsPttPressed(false);
      setIsTransmitting(false);
      setStatus("idle");
      if (ev.code === 1008 || ev.code === 4401) {
        onUnauthorized?.();
        setError("Требуется авторизация (Admin Token)");
      }
      onCompleted?.();
    };
  }, [
    cleanupLiveCapture,
    disabled,
    enqueuePcm16Chunk,
    isSecureContext,
    isSupported,
    onCompleted,
    onUnauthorized,
    resetBargeIn,
    sendPlaybackDone,
    sendPttHold,
    setPlaybackDucked,
    startSilenceFrames,
    stopOneShotPlayback,
    stopSilenceFrames,
    stopStreamPlayback,
    unlockAudio,
  ]);

  const startTransmission = useCallback(async () => {
    if (disabled || !isCallOpenRef.current) return;
    setError("");
    stopSilenceFrames();
    resetBargeIn();
    stopOneShotPlayback();

    const gen = ++pttGenRef.current;
    isHoldingRef.current = true;
    setIsPttPressed(true);
    setPlaybackDucked(true);

    try {
      const ws = wsRef.current;
      if (!ws) {
        throw new Error("Голосовое соединение закрыто");
      }
      if (ws.readyState === WebSocket.CONNECTING && wsOpenPromiseRef.current) {
        const opened = await wsOpenPromiseRef.current;
        if (gen !== pttGenRef.current || !isHoldingRef.current || !isCallOpenRef.current) {
          return;
        }
        if (!opened) {
          throw new Error("Голосовое соединение не установлено");
        }
      }
      if (wsRef.current !== ws || ws.readyState !== WebSocket.OPEN) {
        throw new Error("Голосовое соединение не установлено");
      }
      sendPttHold(ws, true);

      const stream = await navigator.mediaDevices.getUserMedia({
        audio: {
          echoCancellation: true,
          noiseSuppression: true,
          autoGainControl: true,
          channelCount: 1,
        },
      });
      if (gen !== pttGenRef.current || !isHoldingRef.current || !isCallOpenRef.current) {
        for (const t of stream.getTracks()) t.stop();
        return;
      }
      streamRef.current = stream;

      const ctx = ensureAudioContext();
      if (!ctx) {
        throw new Error("AudioContext недоступен");
      }
      await resumeContextWithTimeout(ctx, 1000);
      if (gen !== pttGenRef.current || !isHoldingRef.current || !isCallOpenRef.current) {
        cleanupLiveCapture();
        return;
      }

      const useWorklet = Boolean(ctx.audioWorklet && typeof AudioWorkletNode !== "undefined");
      if (useWorklet) {
        let loadPromise = workletLoadedCtxRef.current.get(ctx);
        if (!loadPromise) {
          const blob = new Blob([PCM16_CAPTURE_WORKLET_CODE], {
            type: "application/javascript",
          });
          const workletUrl = URL.createObjectURL(blob);
          loadPromise = ctx.audioWorklet!
            .addModule(workletUrl)
            .catch((err) => {
              workletLoadedCtxRef.current.delete(ctx);
              throw err;
            })
            .finally(() => {
              URL.revokeObjectURL(workletUrl);
            });
          workletLoadedCtxRef.current.set(ctx, loadPromise);
        }
        await loadPromise;
        if (gen !== pttGenRef.current || !isHoldingRef.current || !isCallOpenRef.current) {
          cleanupLiveCapture();
          return;
        }
      }

      const sendAudioBuf = (buf: ArrayBuffer) => {
        const activeWs = wsRef.current;
        if (
          gen !== pttGenRef.current ||
          !isHoldingRef.current ||
          !activeWs ||
          activeWs.readyState !== WebSocket.OPEN
        ) {
          return;
        }

        const isAssistantBusy =
          serverStateRef.current === "speaking" || serverStateRef.current === "thinking";
        if (isAssistantBusy && !interruptedThisHoldRef.current) {
          const preRoll = preRollFramesRef.current;
          preRoll.push(buf);
          if (preRoll.length > BARGE_IN_PREROLL_MAX_FRAMES) {
            preRoll.shift();
          }
          if (pcm16Peak(buf) >= BARGE_IN_MIN_PEAK) {
            bargeInLoudSamplesRef.current += buf.byteLength >> 1;
          } else {
            bargeInLoudSamplesRef.current = 0;
          }
          if (bargeInLoudSamplesRef.current >= BARGE_IN_MIN_LOUD_SAMPLES) {
            interruptedThisHoldRef.current = true;
            bargeInLoudSamplesRef.current = 0;
            hadTransmittedRef.current = true;
            const frames = preRollFramesRef.current;
            preRollFramesRef.current = [];
            activeWs.send(JSON.stringify({ type: "interrupt" }));
            for (const frame of frames) {
              activeWs.send(frame);
            }
          }
          return;
        }

        hadTransmittedRef.current = true;
        activeWs.send(buf);
      };

      const sourceNode = ctx.createMediaStreamSource(stream);
      sourceNodeRef.current = sourceNode;
      const muteGain = ctx.createGain();
      muteGain.gain.value = 0;
      muteGainRef.current = muteGain;

      if (useWorklet) {
        const workletNode = new AudioWorkletNode(ctx, "engram-pcm16-capture");
        workletNode.port.onmessage = (ev) => {
          if (ev.data instanceof ArrayBuffer) {
            sendAudioBuf(ev.data);
          }
        };
        workletNodeRef.current = workletNode;
        sourceNode.connect(workletNode);
        workletNode.connect(muteGain);
        muteGain.connect(ctx.destination);
      } else {
        // Fallback for older browsers without AudioWorklet
        const scriptNode = ctx.createScriptProcessor(2048, 1, 1);
        scriptNode.onaudioprocess = (ev) => {
          const input = ev.inputBuffer.getChannelData(0);
          sendAudioBuf(downsampleFloat32ToPcm16(input, ctx.sampleRate, 16000));
        };
        scriptNodeRef.current = scriptNode;
        sourceNode.connect(scriptNode);
        scriptNode.connect(muteGain);
        muteGain.connect(ctx.destination);
      }

      hadTransmittedRef.current = true;
      setIsTransmitting(true);
    } catch (err) {
      if (gen !== pttGenRef.current) return;
      cleanupLiveCapture();
      resetBargeIn();
      holdSourcesRef.current.clear();
      isHoldingRef.current = false;
      sendPttHold(wsRef.current, false);
      setIsPttPressed(false);
      setIsTransmitting(false);
      setPlaybackDucked(false);
      const name = err instanceof DOMException ? err.name : "";
      if (name === "NotAllowedError" || name === "PermissionDeniedError") {
        setError("Доступ к микрофону запрещён в настройках браузера.");
      } else {
        setError(
          `Не удалось включить микрофон: ${err instanceof Error ? err.message : String(err)}`
        );
      }
    }
  }, [
    cleanupLiveCapture,
    disabled,
    ensureAudioContext,
    resetBargeIn,
    sendPttHold,
    setPlaybackDucked,
    stopOneShotPlayback,
    stopSilenceFrames,
  ]);

  const stopTransmission = useCallback(() => {
    pttGenRef.current += 1;
    isHoldingRef.current = false;
    sendPttHold(wsRef.current, false);
    setIsPttPressed(false);
    setIsTransmitting(false);
    const didInterrupt = interruptedThisHoldRef.current;
    resetBargeIn();
    cleanupLiveCapture();
    setPlaybackDucked(false);
    if (
      !didInterrupt &&
      (serverStateRef.current === "thinking" || serverStateRef.current === "speaking")
    ) {
      hadTransmittedRef.current = false;
    }
    startSilenceFrames();
  }, [cleanupLiveCapture, resetBargeIn, sendPttHold, setPlaybackDucked, startSilenceFrames]);

  const pressPtt = useCallback(
    (sourceId: string) => {
      if (disabled || !isCallOpenRef.current) return;
      const { started } = addHoldSource(holdSourcesRef.current, sourceId);
      if (started) {
        void startTransmission();
      }
    },
    [disabled, startTransmission]
  );

  const releasePtt = useCallback(
    (sourceId: string) => {
      const { stopped } = removeHoldSource(holdSourcesRef.current, sourceId);
      if (stopped) {
        stopTransmission();
      }
    },
    [stopTransmission]
  );

  const releasePttMatching = useCallback(
    (predicate: (sourceId: string) => boolean) => {
      const { stopped } = removeHoldSourcesMatching(holdSourcesRef.current, predicate);
      if (stopped) {
        stopTransmission();
      }
    },
    [stopTransmission]
  );

  const cancelPttHold = useCallback(() => {
    const { stopped } = clearHoldSources(holdSourcesRef.current);
    if (stopped || isHoldingRef.current) {
      stopTransmission();
    }
  }, [stopTransmission]);

  const isPttSourceHeld = useCallback((sourceId: string) => {
    return holdSourcesRef.current.has(sourceId);
  }, []);

  const clearError = useCallback(() => setError(""), []);

  // One-shot clip playback for the "Озвучить" button on individual chat messages.
  const fetchClipBytes = useCallback(
    async (clipUrl: string, signal: AbortSignal): Promise<ArrayBuffer> => {
      const headers = buildRequestHeaders({ Accept: "audio/wav" });
      const res = await fetch(clipUrl, { headers, signal });
      if (res.status === 401) {
        onUnauthorized?.();
        throw new Error("unauthorized");
      }
      if (!res.ok) {
        throw new Error(`HTTP ${res.status}`);
      }
      return res.arrayBuffer();
    },
    [onUnauthorized]
  );

  const playWavBuffer = useCallback(
    async (
      arrBuf: ArrayBuffer,
      entryId: string,
      gen: number,
      signal: AbortSignal
    ): Promise<void> => {
      if (gen !== playbackGenRef.current || signal.aborted) return;
      setAudioSessionType("playback");

      let primaryErr: unknown = null;
      const el = ensureAudioElement();
      if (el) {
        const objectUrl = URL.createObjectURL(new Blob([arrBuf], { type: "audio/wav" }));
        revokeBlobUrl();
        blobUrlRef.current = objectUrl;

        let settlePlayback: (() => void) | null = null;
        let failPlayback: ((err: Error) => void) | null = null;
        const endedPromise = new Promise<void>((resolve, reject) => {
          settlePlayback = resolve;
          failPlayback = reject;
        });
        endedPromise.catch(() => {});

        el.onended = () => {
          if (gen !== playbackGenRef.current) return;
          settlePlayback?.();
        };
        el.onerror = () => {
          if (gen !== playbackGenRef.current) return;
          failPlayback?.(new Error("audio_element_error"));
        };
        el.src = objectUrl;
        el.currentTime = 0;

        let started = false;
        try {
          await el.play();
          started = true;
        } catch (err) {
          primaryErr = err;
          el.onended = null;
          el.onerror = null;
          revokeBlobUrl();
        }

        if (started) {
          if (gen !== playbackGenRef.current || signal.aborted) {
            el.onended = null;
            el.onerror = null;
            try {
              el.pause();
            } catch {
              // ignore
            }
            revokeBlobUrl();
            return;
          }
          if (!isCallOpenRef.current) setStatus("speaking");
          setLoadingEntryId(null);
          setPlayingEntryId(entryId);

          const onAbort = () => settlePlayback?.();
          signal.addEventListener("abort", onAbort, { once: true });
          try {
            await endedPromise;
          } finally {
            signal.removeEventListener("abort", onAbort);
            if (gen === playbackGenRef.current) {
              el.onended = null;
              el.onerror = null;
              revokeBlobUrl();
            }
          }
          return;
        }
      }

      const ctx = ensureAudioContext();
      if (!ctx) {
        throw primaryErr ?? new Error("audio_playback_unsupported");
      }
      if ((ctx.state as string) !== "running") {
        await resumeContextWithTimeout(ctx, 800);
      }
      if (gen !== playbackGenRef.current || signal.aborted) return;
      if ((ctx.state as string) !== "running") {
        throw primaryErr ?? new DOMException("Audio playback blocked", "NotAllowedError");
      }

      const audioBuf = await ctx.decodeAudioData(arrBuf.slice(0));
      if (gen !== playbackGenRef.current || signal.aborted) return;

      const src = ctx.createBufferSource();
      src.buffer = audioBuf;
      src.connect(ctx.destination);
      activeOneShotSourceRef.current = src;

      let settleSource: (() => void) | null = null;
      const sourceEnded = new Promise<void>((resolve) => {
        settleSource = resolve;
      });
      src.onended = () => {
        if (activeOneShotSourceRef.current === src) {
          activeOneShotSourceRef.current = null;
        }
        settleSource?.();
      };

      src.start(0);
      if (!isCallOpenRef.current) setStatus("speaking");
      setLoadingEntryId(null);
      setPlayingEntryId(entryId);

      const onAbort = () => settleSource?.();
      signal.addEventListener("abort", onAbort, { once: true });
      try {
        await sourceEnded;
      } finally {
        signal.removeEventListener("abort", onAbort);
      }
    },
    [ensureAudioContext, ensureAudioElement, revokeBlobUrl]
  );

  const speakEntryText = useCallback(
    async (entryId: string, text: string) => {
      if (disabled) return;
      if (playingEntryId === entryId || loadingEntryId === entryId) {
        stopOneShotPlayback();
        return;
      }
      const chunks = splitTextForTts(text, getCachedTtsChunkerSettings() ?? undefined);
      if (chunks.length === 0) return;
      const gainKey =
        typeof outputGainRef.current === "number" && Number.isFinite(outputGainRef.current)
          ? outputGainRef.current.toFixed(1)
          : "";
      const cacheKey = `${entryId}\0${gainKey}\0${chunks.join("\0")}`;

      unlockAudio("playback");
      stopOneShotPlayback();
      const gen = ++playbackGenRef.current;
      const controller = new AbortController();
      oneShotAbortRef.current = controller;
      setError("");
      setLoadingEntryId(entryId);

      let notifiedCompleted = false;
      const prepareChunk = async (index: number): Promise<ArrayBuffer | null> => {
        if (controller.signal.aborted || gen !== playbackGenRef.current) return null;
        const cachedList = clipUrlCacheRef.current.get(cacheKey);
        const cachedUrl = cachedList?.length === chunks.length ? cachedList[index] : undefined;
        if (cachedUrl) {
          try {
            const buf = await fetchClipBytes(cachedUrl, controller.signal);
            if (controller.signal.aborted || gen !== playbackGenRef.current) return null;
            return buf;
          } catch {
            if (controller.signal.aborted || gen !== playbackGenRef.current) return null;
            if (cachedList) cachedList[index] = "";
          }
        }

        const res = await apiFetch<{
          ok?: boolean;
          audio_url?: string;
          tts_synth_ms?: number;
          error?: string;
        }>("/api/dialogue/tts", {
          method: "POST",
          body: { text: chunks[index] },
          onUnauthorized,
          signal: controller.signal,
        });
        if (controller.signal.aborted || gen !== playbackGenRef.current) return null;
        if (!res.ok || !res.data?.audio_url) {
          throw new Error(`TTS_UNAVAILABLE:${res.error || "TTS недоступен"}`);
        }

        let list = clipUrlCacheRef.current.get(cacheKey);
        if (!list || list.length !== chunks.length) {
          list = new Array<string>(chunks.length).fill("");
          clipUrlCacheRef.current.set(cacheKey, list);
        }
        list[index] = res.data.audio_url;
        if (!notifiedCompleted) {
          notifiedCompleted = true;
          onCompleted?.();
        }

        const buf = await fetchClipBytes(res.data.audio_url, controller.signal);
        if (controller.signal.aborted || gen !== playbackGenRef.current) return null;
        return buf;
      };

      try {
        const chunkPromises: Array<Promise<ArrayBuffer | null>> = [];
        for (let i = 0; i < chunks.length; i++) {
          const p: Promise<ArrayBuffer | null> =
            i === 0
              ? prepareChunk(0)
              : chunkPromises[i - 1].then(
                  (prev) =>
                    prev && !controller.signal.aborted && gen === playbackGenRef.current
                      ? prepareChunk(i)
                      : null,
                  () => null
                );
          // Suppress unhandled rejections if playback is aborted or an earlier chunk fails.
          p.catch(() => {});
          chunkPromises.push(p);
        }

        for (let i = 0; i < chunks.length; i++) {
          const arrBuf = await chunkPromises[i];
          if (!arrBuf || controller.signal.aborted || gen !== playbackGenRef.current) return;

          await playWavBuffer(arrBuf, entryId, gen, controller.signal);
          if (controller.signal.aborted || gen !== playbackGenRef.current) return;
        }

        setLoadingEntryId(null);
        setPlayingEntryId(null);
        setStatus((prev) => (!isCallOpenRef.current && prev === "speaking" ? "idle" : prev));
      } catch (err) {
        if (controller.signal.aborted || gen !== playbackGenRef.current) return;
        setLoadingEntryId(null);
        setPlayingEntryId(null);
        setStatus((prev) => (!isCallOpenRef.current && prev === "speaking" ? "idle" : prev));
        const rawMsg = err instanceof Error ? err.message : String(err);
        if (rawMsg.startsWith("TTS_UNAVAILABLE:")) {
          setError(`Не удалось озвучить: ${rawMsg.slice("TTS_UNAVAILABLE:".length)}`);
        } else {
          setError(`Ошибка воспроизведения: ${rawMsg}`);
        }
      } finally {
        if (oneShotAbortRef.current === controller) {
          oneShotAbortRef.current = null;
        }
      }
    },
    [
      disabled,
      fetchClipBytes,
      loadingEntryId,
      onCompleted,
      onUnauthorized,
      playWavBuffer,
      playingEntryId,
      stopOneShotPlayback,
      unlockAudio,
    ]
  );

  // Unmount-only cleanup (empty deps so toggling call state never triggers teardown).
  useEffect(() => {
    return () => {
      callGenRef.current += 1;
      pttGenRef.current += 1;
      stopSilenceFrames();
      resetBargeIn();
      holdSourcesRef.current.clear();
      isHoldingRef.current = false;
      hadTransmittedRef.current = false;
      isCallOpenRef.current = false;
      serverStateRef.current = "idle";
      resolveWsOpenRef.current?.(false);
      resolveWsOpenRef.current = null;
      const ws = wsRef.current;
      wsRef.current = null;
      sendPttHold(ws, false);
      if (ws) {
        try {
          ws.close();
        } catch {
          // ignore
        }
      }
      cleanupLiveCapture();
      stopStreamPlayback();
      stopOneShotPlayback();
      playbackGainRef.current = null;
      if (audioCtxRef.current && audioCtxRef.current.state !== "closed") {
        void audioCtxRef.current.close().catch(() => {});
      }
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  return {
    status,
    isCallOpen,
    isLive: isCallOpen,
    isPttPressed,
    isTransmitting,
    error,
    clearError,
    loadingEntryId,
    playingEntryId,
    isSupported,
    isSecureContext,
    openVoiceCall,
    closeVoiceCall,
    pressPtt,
    releasePtt,
    releasePttMatching,
    cancelPttHold,
    isPttSourceHeld,
    stopPlayback,
    speakEntryText,
  };
}
