import { useCallback, useEffect, useRef, useState } from "react";
import { apiFetch, buildRequestHeaders } from "@/lib/api";

export type WebVoiceStatus = "idle" | "recording" | "processing" | "speaking";

export interface WebVoiceResponse {
  ok: boolean;
  user_text?: string;
  reply_text?: string;
  audio_url?: string | null;
  tts_error?: string | null;
  error?: string;
}

const REPLY_AUDIO_STORAGE_KEY = "engram_web_voice_reply_audio";

function pickRecorderMimeType(): string {
  if (typeof MediaRecorder === "undefined") return "";
  const candidates = [
    "audio/webm;codecs=opus",
    "audio/webm",
    "audio/mp4",
    "audio/ogg;codecs=opus",
  ];
  for (const mime of candidates) {
    if (typeof MediaRecorder.isTypeSupported === "function" && MediaRecorder.isTypeSupported(mime)) {
      return mime;
    }
  }
  return "";
}

function getAudioContextCtor(): typeof AudioContext | null {
  if (typeof window === "undefined") return null;
  return (
    window.AudioContext ||
    (window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext ||
    null
  );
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
  const [elapsedSec, setElapsedSec] = useState(0);
  const [error, setError] = useState("");
  const [playingEntryId, setPlayingEntryId] = useState<string | null>(null);
  const [replyAudioEnabled, setReplyAudioEnabled] = useState<boolean>(() => {
    try {
      const saved = localStorage.getItem(REPLY_AUDIO_STORAGE_KEY);
      return saved === null ? true : saved !== "false";
    } catch {
      return true;
    }
  });

  const recorderRef = useRef<MediaRecorder | null>(null);
  const streamRef = useRef<MediaStream | null>(null);
  const chunksRef = useRef<Blob[]>([]);
  const cancelledRef = useRef(false);
  const timerRef = useRef<number | null>(null);
  const audioCtxRef = useRef<AudioContext | null>(null);
  const activeSourceRef = useRef<AudioBufferSourceNode | null>(null);
  const clipUrlCacheRef = useRef<Map<string, string>>(new Map());
  const replyAudioRef = useRef(replyAudioEnabled);
  replyAudioRef.current = replyAudioEnabled;

  const isSupported =
    typeof window !== "undefined" &&
    typeof navigator !== "undefined" &&
    Boolean(navigator.mediaDevices?.getUserMedia) &&
    typeof MediaRecorder !== "undefined";

  const isSecureContext =
    typeof window === "undefined" ? true : Boolean(window.isSecureContext);

  const toggleReplyAudio = useCallback(() => {
    setReplyAudioEnabled((prev) => {
      const next = !prev;
      try {
        localStorage.setItem(REPLY_AUDIO_STORAGE_KEY, String(next));
      } catch {
        // ignore storage errors
      }
      return next;
    });
  }, []);

  /** Synchronously create/resume AudioContext inside a user gesture (required by iOS Safari). */
  const unlockAudio = useCallback(() => {
    const Ctor = getAudioContextCtor();
    if (!Ctor) return;
    if (!audioCtxRef.current || audioCtxRef.current.state === "closed") {
      audioCtxRef.current = new Ctor();
    }
    const ctx = audioCtxRef.current;
    if (ctx.state === "suspended") {
      void ctx.resume().catch(() => {});
    }
    // Play a 1-sample silent buffer to unlock iOS Safari audio output for later async playback
    try {
      const buf = ctx.createBuffer(1, 1, 22050);
      const src = ctx.createBufferSource();
      src.buffer = buf;
      src.connect(ctx.destination);
      src.start(0);
    } catch {
      // ignore
    }
  }, []);

  const stopPlayback = useCallback(() => {
    if (activeSourceRef.current) {
      try {
        activeSourceRef.current.stop();
      } catch {
        // already stopped
      }
      activeSourceRef.current.disconnect();
      activeSourceRef.current = null;
    }
    setPlayingEntryId(null);
    setStatus((prev) => (prev === "speaking" ? "idle" : prev));
  }, []);

  const playClipUrl = useCallback(
    async (clipUrl: string, entryId?: string | null) => {
      stopPlayback();
      const Ctor = getAudioContextCtor();
      if (!Ctor) return;
      if (!audioCtxRef.current || audioCtxRef.current.state === "closed") {
        audioCtxRef.current = new Ctor();
      }
      const ctx = audioCtxRef.current;
      if (ctx.state === "suspended") {
        await ctx.resume().catch(() => {});
      }

      const headers = buildRequestHeaders({ Accept: "audio/wav" });
      const res = await fetch(clipUrl, { headers });
      if (res.status === 401) {
        onUnauthorized?.();
        throw new Error("unauthorized");
      }
      if (!res.ok) {
        throw new Error(`HTTP ${res.status}`);
      }
      const arrBuf = await res.arrayBuffer();
      const audioBuf = await ctx.decodeAudioData(arrBuf.slice(0));

      const src = ctx.createBufferSource();
      src.buffer = audioBuf;
      src.connect(ctx.destination);
      activeSourceRef.current = src;
      setStatus("speaking");
      if (entryId) setPlayingEntryId(entryId);

      src.onended = () => {
        if (activeSourceRef.current === src) {
          activeSourceRef.current = null;
          setPlayingEntryId(null);
          setStatus((prev) => (prev === "speaking" ? "idle" : prev));
        }
      };
      src.start(0);
    },
    [onUnauthorized, stopPlayback]
  );

  const cleanupRecorder = useCallback(() => {
    if (timerRef.current !== null) {
      window.clearInterval(timerRef.current);
      timerRef.current = null;
    }
    if (streamRef.current) {
      for (const track of streamRef.current.getTracks()) {
        track.stop();
      }
      streamRef.current = null;
    }
    recorderRef.current = null;
    setElapsedSec(0);
  }, []);

  const uploadRecording = useCallback(
    async (blob: Blob) => {
      setStatus("processing");
      setError("");
      try {
        const headers = buildRequestHeaders({
          "Content-Type": blob.type || "application/octet-stream",
        });
        const url = `/api/dialogue/voice?reply_audio=${replyAudioRef.current ? "true" : "false"}`;
        const res = await fetch(url, {
          method: "POST",
          headers,
          body: blob,
        });
        if (res.status === 401) {
          onUnauthorized?.();
          setError("Требуется авторизация (Admin Token)");
          setStatus("idle");
          return;
        }
        const data = (await res.json().catch(() => null)) as WebVoiceResponse | null;
        if (!res.ok || !data?.ok) {
          const code = data?.error || `HTTP ${res.status}`;
          if (code === "empty_transcript") {
            setError("Речь не распознана — попробуйте сказать чуть громче.");
          } else if (code === "audio_too_short") {
            setError("Запись слишком короткая.");
          } else {
            setError(`Ошибка голосового запроса: ${code}`);
          }
          setStatus("idle");
          onCompleted?.();
          return;
        }

        onCompleted?.();

        if (data.audio_url && replyAudioRef.current) {
          try {
            await playClipUrl(data.audio_url, null);
          } catch (playErr) {
            setError(
              `Ответ получен, но не удалось воспроизвести звук: ${
                playErr instanceof Error ? playErr.message : String(playErr)
              }`
            );
            setStatus("idle");
          }
        } else {
          if (data.tts_error && replyAudioRef.current) {
            setError(`Ответ получен текстом (TTS недоступен: ${data.tts_error})`);
          }
          setStatus("idle");
        }
      } catch (err) {
        setError(
          `Ошибка сети: ${err instanceof Error ? err.message : String(err)}`
        );
        setStatus("idle");
      }
    },
    [onCompleted, onUnauthorized, playClipUrl]
  );

  const startRecording = useCallback(async () => {
    if (disabled || status === "recording" || status === "processing") return;
    setError("");
    unlockAudio();
    stopPlayback();

    if (!isSecureContext) {
      setError("Микрофон в браузере требует HTTPS (например, https://engram.lan).");
      return;
    }
    if (!isSupported) {
      setError("Ваш браузер не поддерживает запись с микрофона.");
      return;
    }

    try {
      const stream = await navigator.mediaDevices.getUserMedia({
        audio: {
          echoCancellation: true,
          noiseSuppression: true,
          autoGainControl: true,
        },
      });
      streamRef.current = stream;
      chunksRef.current = [];
      cancelledRef.current = false;

      const mimeType = pickRecorderMimeType();
      const recorder = mimeType
        ? new MediaRecorder(stream, { mimeType })
        : new MediaRecorder(stream);
      recorderRef.current = recorder;

      recorder.ondataavailable = (ev) => {
        if (ev.data && ev.data.size > 0) {
          chunksRef.current.push(ev.data);
        }
      };

      recorder.onstop = () => {
        const wasCancelled = cancelledRef.current;
        const mime = recorder.mimeType || mimeType || "audio/webm";
        const blob = new Blob(chunksRef.current, { type: mime });
        chunksRef.current = [];
        cleanupRecorder();
        if (wasCancelled || blob.size === 0) {
          setStatus("idle");
          return;
        }
        void uploadRecording(blob);
      };

      recorder.start(250);
      setStatus("recording");
      setElapsedSec(0);
      const startedAt = Date.now();
      timerRef.current = window.setInterval(() => {
        setElapsedSec(Math.floor((Date.now() - startedAt) / 1000));
      }, 250);
    } catch (err) {
      cleanupRecorder();
      setStatus("idle");
      const name = err instanceof DOMException ? err.name : "";
      if (name === "NotAllowedError" || name === "PermissionDeniedError") {
        setError("Доступ к микрофону запрещён в настройках браузера.");
      } else {
        setError(
          `Не удалось открыть микрофон: ${err instanceof Error ? err.message : String(err)}`
        );
      }
    }
  }, [
    cleanupRecorder,
    disabled,
    isSecureContext,
    isSupported,
    status,
    stopPlayback,
    unlockAudio,
    uploadRecording,
  ]);

  const stopAndSend = useCallback(() => {
    const rec = recorderRef.current;
    if (rec && rec.state !== "inactive") {
      cancelledRef.current = false;
      rec.stop();
    }
  }, []);

  const cancelRecording = useCallback(() => {
    cancelledRef.current = true;
    const rec = recorderRef.current;
    if (rec && rec.state !== "inactive") {
      rec.stop();
    } else {
      cleanupRecorder();
      setStatus("idle");
    }
  }, [cleanupRecorder]);

  const speakEntryText = useCallback(
    async (entryId: string, text: string) => {
      if (disabled) return;
      unlockAudio();
      if (playingEntryId === entryId && status === "speaking") {
        stopPlayback();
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
    [disabled, onUnauthorized, playClipUrl, playingEntryId, status, stopPlayback, unlockAudio]
  );

  useEffect(() => {
    return () => {
      cancelledRef.current = true;
      cleanupRecorder();
      stopPlayback();
      if (audioCtxRef.current && audioCtxRef.current.state !== "closed") {
        void audioCtxRef.current.close().catch(() => {});
      }
    };
  }, [cleanupRecorder, stopPlayback]);

  return {
    status,
    elapsedSec,
    error,
    clearError: () => setError(""),
    replyAudioEnabled,
    toggleReplyAudio,
    playingEntryId,
    isSupported,
    isSecureContext,
    startRecording,
    stopAndSend,
    cancelRecording,
    stopPlayback,
    speakEntryText,
  };
}
