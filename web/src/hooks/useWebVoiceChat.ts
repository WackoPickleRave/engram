import { useCallback, useEffect, useRef, useState } from "react";
import { apiFetch, buildRequestHeaders, getStoredToken } from "@/lib/api";

export type WebVoiceStatus =
  | "idle"
  | "connecting"
  | "listening"
  | "thinking"
  | "speaking";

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
  onUnauthorized,
  onCompleted,
}: {
  disabled: boolean;
  onUnauthorized?: () => void;
  onCompleted?: () => void;
}) {
  const [status, setStatus] = useState<WebVoiceStatus>("idle");
  const [isLive, setIsLive] = useState(false);
  const [error, setError] = useState("");
  const [playingEntryId, setPlayingEntryId] = useState<string | null>(null);

  // Live full-duplex WebSocket voice refs
  const isLiveRef = useRef(false);
  const wsRef = useRef<WebSocket | null>(null);
  const streamRef = useRef<MediaStream | null>(null);
  const sourceNodeRef = useRef<MediaStreamAudioSourceNode | null>(null);
  const workletNodeRef = useRef<AudioWorkletNode | null>(null);
  const scriptNodeRef = useRef<ScriptProcessorNode | null>(null);
  const muteGainRef = useRef<GainNode | null>(null);
  const workletLoadedCtxRef = useRef<WeakSet<AudioContext>>(new WeakSet());
  const liveSessionGenRef = useRef(0);

  // Streaming PCM16 playback queue refs (used during live WebSocket session)
  const streamSampleRateRef = useRef(24000);
  const nextPlayTimeRef = useRef(0);
  const scheduledSourcesRef = useRef<Set<AudioBufferSourceNode>>(new Set());
  const audioEndPendingRef = useRef(false);

  // One-shot TTS playback refs (used for "Озвучить" button on chat messages)
  const audioElRef = useRef<HTMLAudioElement | null>(null);
  const blobUrlRef = useRef<string | null>(null);
  const playbackGenRef = useRef(0);
  const audioCtxRef = useRef<AudioContext | null>(null);
  const activeOneShotSourceRef = useRef<AudioBufferSourceNode | null>(null);
  const clipUrlCacheRef = useRef<Map<string, string>>(new Map());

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
    setPlayingEntryId(null);
    setStatus((prev) => (!isLiveRef.current && prev === "speaking" ? "idle" : prev));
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

  const stopLiveMic = useCallback(() => {
    liveSessionGenRef.current += 1;
    const ws = wsRef.current;
    wsRef.current = null;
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
    setAudioSessionType("playback");
    isLiveRef.current = false;
    setIsLive(false);
    setStatus("idle");
  }, [cleanupLiveCapture, stopStreamPlayback]);

  const sendPlaybackDone = useCallback((ws: WebSocket | null) => {
    if (ws && ws.readyState === WebSocket.OPEN) {
      try {
        ws.send(JSON.stringify({ type: "playback_done" }));
      } catch {
        // ignore
      }
    }
    onCompleted?.();
  }, [onCompleted]);

  const enqueuePcm16Chunk = useCallback(
    (rawBuffer: ArrayBuffer, ws: WebSocket) => {
      const ctx = ensureAudioContext();
      if (!ctx || rawBuffer.byteLength < 2) return;
      if ((ctx.state as string) !== "running") {
        void ctx.resume().catch(() => {});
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
      src.connect(ctx.destination);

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
    [ensureAudioContext, sendPlaybackDone]
  );

  const startLiveMic = useCallback(async () => {
    if (disabled || isLiveRef.current) return;
    setError("");
    stopOneShotPlayback();
    unlockAudio("play-and-record");

    if (!isSecureContext) {
      setError("Микрофон в браузере требует HTTPS (например, https://engram.server.lan).");
      return;
    }
    if (!isSupported) {
      setError("Ваш браузер не поддерживает потоковую передачу с микрофона.");
      return;
    }

    const gen = ++liveSessionGenRef.current;
    isLiveRef.current = true;
    setIsLive(true);
    setStatus("connecting");

    try {
      const stream = await navigator.mediaDevices.getUserMedia({
        audio: {
          echoCancellation: true,
          noiseSuppression: true,
          autoGainControl: true,
          channelCount: 1,
        },
      });
      if (gen !== liveSessionGenRef.current) {
        for (const t of stream.getTracks()) t.stop();
        return;
      }
      streamRef.current = stream;

      const ctx = ensureAudioContext();
      if (!ctx) {
        throw new Error("AudioContext недоступен");
      }
      await resumeContextWithTimeout(ctx, 1000);
      if (gen !== liveSessionGenRef.current) {
        cleanupLiveCapture();
        return;
      }

      // Register AudioWorklet module at most once per AudioContext BEFORE opening WebSocket
      // so we neither re-register the same processor name nor miss early WS events.
      const useWorklet = Boolean(ctx.audioWorklet && typeof AudioWorkletNode !== "undefined");
      if (useWorklet && !workletLoadedCtxRef.current.has(ctx)) {
        const blob = new Blob([PCM16_CAPTURE_WORKLET_CODE], {
          type: "application/javascript",
        });
        const workletUrl = URL.createObjectURL(blob);
        try {
          await ctx.audioWorklet.addModule(workletUrl);
          workletLoadedCtxRef.current.add(ctx);
        } finally {
          URL.revokeObjectURL(workletUrl);
        }
        if (gen !== liveSessionGenRef.current) {
          cleanupLiveCapture();
          return;
        }
      }

      const ws = new WebSocket(buildVoiceWsUrl());
      ws.binaryType = "arraybuffer";
      wsRef.current = ws;

      const sendAudioBuf = (buf: ArrayBuffer) => {
        if (gen !== liveSessionGenRef.current) return;
        if (ws.readyState === WebSocket.OPEN) {
          ws.send(buf);
        }
      };

      ws.onopen = () => {
        if (gen !== liveSessionGenRef.current) return;
        setStatus("listening");
      };

      ws.onmessage = (ev) => {
        if (gen !== liveSessionGenRef.current) return;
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
                  setStatus("listening");
                } else if (st === "thinking") {
                  setStatus("thinking");
                } else if (st === "speaking") {
                  setStatus("speaking");
                } else if (st === "idle") {
                  onCompleted?.();
                  setStatus("listening");
                }
                break;
              }
              case "audio_start": {
                stopStreamPlayback();
                streamSampleRateRef.current = msg.sample_rate || 24000;
                audioEndPendingRef.current = false;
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
                break;
              }
            }
          } catch {
            // ignore malformed JSON
          }
        }
      };

      ws.onerror = () => {
        if (gen !== liveSessionGenRef.current) return;
        setError("Ошибка соединения голосового канала.");
      };

      ws.onclose = (ev) => {
        if (gen !== liveSessionGenRef.current) return;
        cleanupLiveCapture();
        stopStreamPlayback();
        wsRef.current = null;
        isLiveRef.current = false;
        setIsLive(false);
        setStatus("idle");
        if (ev.code === 1008 || ev.code === 4401) {
          onUnauthorized?.();
          setError("Требуется авторизация (Admin Token)");
        }
        onCompleted?.();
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
    } catch (err) {
      if (gen !== liveSessionGenRef.current) return;
      stopLiveMic();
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
    enqueuePcm16Chunk,
    ensureAudioContext,
    isSecureContext,
    isSupported,
    onCompleted,
    onUnauthorized,
    sendPlaybackDone,
    stopLiveMic,
    stopOneShotPlayback,
    stopStreamPlayback,
    unlockAudio,
  ]);

  const toggleLiveMic = useCallback(() => {
    if (isLive) {
      stopLiveMic();
    } else {
      void startLiveMic();
    }
  }, [isLive, startLiveMic, stopLiveMic]);

  const interruptLive = useCallback(() => {
    stopStreamPlayback();
    const ws = wsRef.current;
    if (ws && ws.readyState === WebSocket.OPEN) {
      try {
        ws.send(JSON.stringify({ type: "interrupt" }));
      } catch {
        // ignore
      }
    }
    setStatus("listening");
  }, [stopStreamPlayback]);

  // One-shot clip playback for the "Озвучить" button on individual chat messages.
  const playClipUrl = useCallback(
    async (clipUrl: string, entryId?: string | null) => {
      stopOneShotPlayback();
      const gen = ++playbackGenRef.current;
      setAudioSessionType("playback");

      const headers = buildRequestHeaders({ Accept: "audio/wav" });
      const res = await fetch(clipUrl, { headers });
      if (gen !== playbackGenRef.current) return;
      if (res.status === 401) {
        onUnauthorized?.();
        throw new Error("unauthorized");
      }
      if (!res.ok) {
        throw new Error(`HTTP ${res.status}`);
      }
      const arrBuf = await res.arrayBuffer();
      if (gen !== playbackGenRef.current) return;

      let primaryErr: unknown = null;
      const el = ensureAudioElement();
      if (el) {
        const objectUrl = URL.createObjectURL(new Blob([arrBuf], { type: "audio/wav" }));
        revokeBlobUrl();
        blobUrlRef.current = objectUrl;
        el.onended = () => {
          if (gen !== playbackGenRef.current) return;
          revokeBlobUrl();
          setPlayingEntryId(null);
          setStatus((prev) => (!isLiveRef.current && prev === "speaking" ? "idle" : prev));
        };
        el.onerror = () => {
          if (gen !== playbackGenRef.current) return;
          revokeBlobUrl();
          setPlayingEntryId(null);
          setStatus((prev) => (!isLiveRef.current && prev === "speaking" ? "idle" : prev));
        };
        el.src = objectUrl;
        el.currentTime = 0;
        if (!isLiveRef.current) setStatus("speaking");
        if (entryId) setPlayingEntryId(entryId);
        try {
          await el.play();
          return;
        } catch (err) {
          primaryErr = err;
          el.onended = null;
          el.onerror = null;
          revokeBlobUrl();
          setPlayingEntryId(null);
          setStatus((prev) => (!isLiveRef.current && prev === "speaking" ? "idle" : prev));
        }
      }

      const ctx = ensureAudioContext();
      if (!ctx) {
        throw primaryErr ?? new Error("audio_playback_unsupported");
      }
      if ((ctx.state as string) !== "running") {
        await resumeContextWithTimeout(ctx, 800);
      }
      if (gen !== playbackGenRef.current) return;
      if ((ctx.state as string) !== "running") {
        throw primaryErr ?? new DOMException("Audio playback blocked", "NotAllowedError");
      }

      const audioBuf = await ctx.decodeAudioData(arrBuf.slice(0));
      if (gen !== playbackGenRef.current) return;

      const src = ctx.createBufferSource();
      src.buffer = audioBuf;
      src.connect(ctx.destination);
      activeOneShotSourceRef.current = src;
      if (!isLiveRef.current) setStatus("speaking");
      if (entryId) setPlayingEntryId(entryId);

      src.onended = () => {
        if (activeOneShotSourceRef.current === src) {
          activeOneShotSourceRef.current = null;
          setPlayingEntryId(null);
          setStatus((prev) => (!isLiveRef.current && prev === "speaking" ? "idle" : prev));
        }
      };
      src.start(0);
    },
    [ensureAudioContext, ensureAudioElement, onUnauthorized, revokeBlobUrl, stopOneShotPlayback]
  );

  const speakEntryText = useCallback(
    async (entryId: string, text: string) => {
      if (disabled) return;
      unlockAudio("playback");
      if (playingEntryId === entryId) {
        stopOneShotPlayback();
        return;
      }
      setError("");
      try {
        const cached = clipUrlCacheRef.current.get(entryId);
        if (cached) {
          try {
            await playClipUrl(cached, entryId);
            return;
          } catch {
            clipUrlCacheRef.current.delete(entryId);
          }
        }
        const res = await apiFetch<{ ok?: boolean; audio_url?: string; error?: string }>(
          "/api/dialogue/tts",
          {
            method: "POST",
            body: { text },
            onUnauthorized,
          }
        );
        if (!res.ok || !res.data?.audio_url) {
          setError(`Не удалось озвучить: ${res.error || "TTS недоступен"}`);
          return;
        }
        clipUrlCacheRef.current.set(entryId, res.data.audio_url);
        await playClipUrl(res.data.audio_url, entryId);
      } catch (err) {
        setError(
          `Ошибка воспроизведения: ${err instanceof Error ? err.message : String(err)}`
        );
      }
    },
    [disabled, onUnauthorized, playClipUrl, playingEntryId, stopOneShotPlayback, unlockAudio]
  );

  // Unmount-only cleanup (empty deps so toggling isLive never triggers teardown).
  useEffect(() => {
    return () => {
      liveSessionGenRef.current += 1;
      isLiveRef.current = false;
      const ws = wsRef.current;
      wsRef.current = null;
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
      if (audioCtxRef.current && audioCtxRef.current.state !== "closed") {
        void audioCtxRef.current.close().catch(() => {});
      }
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  return {
    status,
    isLive,
    error,
    clearError: () => setError(""),
    playingEntryId,
    isSupported,
    isSecureContext,
    toggleLiveMic,
    startLiveMic,
    stopLiveMic,
    interruptLive,
    stopPlayback,
    speakEntryText,
  };
}
