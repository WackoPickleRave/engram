import React, { useCallback, useEffect, useRef, useState } from "react";
import { Badge, Button, Card, IconButton, Input, Segmented, Select, Switch } from "@/andeus";
import { apiFetch, getStoredToken } from "@/lib/api";
import {
  SHORTCUT_KEYSYMS,
  canUseClipboardReadText,
  classifyBrowserShortcut,
  copyTextWithFallback,
  isMacPlatform,
  sendRemoteCtrlChord,
  type CtrlKeyCode,
} from "@/lib/browserClipboard";
import type {
  BrowserStatus,
  CastDevice,
  CastState,
  CastStreamSettings,
} from "@/types/engram";

const RFB_PRESETS: Record<
  CastStreamSettings["latency_preset"],
  { qualityLevel: number; compressionLevel: number }
> = {
  ultra_low: { qualityLevel: 6, compressionLevel: 1 },
  balanced: { qualityLevel: 7, compressionLevel: 4 },
  compatible: { qualityLevel: 5, compressionLevel: 6 },
};

const RECONNECT_DELAYS_MS = [1000, 2000, 4000, 8000];
const MAX_RECONNECT_ATTEMPTS = 8;

const DEFAULT_CAST_SETTINGS: CastStreamSettings = {
  resolution: "1080p",
  fps: 30,
  latency_preset: "ultra_low",
  transport: "auto",
  audio_output: "station",
};

interface RfbInstance {
  scaleViewport: boolean;
  resizeSession: boolean;
  clipViewport: boolean;
  qualityLevel: number;
  compressionLevel: number;
  disconnect: () => void;
  focus?: (options?: FocusOptions) => void;
  addEventListener: (ev: string, fn: (e: CustomEvent) => void) => void;
  sendKey: (keysym: number, code?: string | null, down?: boolean) => void;
}

export function BrowserView({
  demoMode,
  isDemoActive,
  onUnauthorized,
}: {
  demoMode: boolean;
  isDemoActive: boolean;
  onUnauthorized: () => void;
}) {
  const [status, setStatus] = useState<BrowserStatus | null>(null);
  const [castState, setCastState] = useState<CastState | null>(null);
  const [castSettings, setCastSettings] = useState<CastStreamSettings>(DEFAULT_CAST_SETTINGS);
  const [castSettingsFeedback, setCastSettingsFeedback] = useState("");
  const [castDevicesFeedback, setCastDevicesFeedback] = useState("");
  const [discovered, setDiscovered] = useState<CastDevice[]>([]);
  const [discoverBusy, setDiscoverBusy] = useState(false);

  const [bindHost, setBindHost] = useState("");
  const [bindName, setBindName] = useState("");
  const [bindAliases, setBindAliases] = useState("");
  const [bindDefault, setBindDefault] = useState(false);

  const [vncStateText, setVncStateText] = useState("Ожидание подключения…");
  const [clipboardOpen, setClipboardOpen] = useState(false);
  const [clipboardText, setClipboardText] = useState("");
  const [clipboardStatus, setClipboardStatus] = useState("");
  const [clipboardHasPending, setClipboardHasPending] = useState(false);
  const [isFullscreen, setIsFullscreen] = useState(false);

  const shellRef = useRef<HTMLDivElement | null>(null);
  const screenRef = useRef<HTMLDivElement | null>(null);
  const pasteSinkRef = useRef<HTMLTextAreaElement | null>(null);
  const rfbRef = useRef<RfbInstance | null>(null);
  const rfbRetryRef = useRef(0);
  const connectSeqRef = useRef(0);
  const manualDisconnectRef = useRef(false);
  const unmountedRef = useRef(false);
  const reconnectTimerRef = useRef<number | null>(null);
  const reconnectAttemptRef = useRef(0);
  const pasteFocusTimerRef = useRef<number | null>(null);
  const pullTimersRef = useRef<Set<number>>(new Set());
  const heldCtrlRef = useRef<Set<CtrlKeyCode>>(new Set());
  const lastSentClipRef = useRef<{ text: string; at: number }>({ text: "", at: 0 });
  const castSettingsRef = useRef(castSettings);
  castSettingsRef.current = castSettings;
  const statusRef = useRef(status);
  statusRef.current = status;
  const isDemoActiveRef = useRef(isDemoActive);
  isDemoActiveRef.current = isDemoActive;
  const connectVncRef = useRef<() => Promise<void>>(async () => {});

  const clearReconnectTimer = useCallback(() => {
    if (reconnectTimerRef.current !== null) {
      window.clearTimeout(reconnectTimerRef.current);
      reconnectTimerRef.current = null;
    }
  }, []);

  const clearPullTimers = useCallback(() => {
    for (const id of pullTimersRef.current) {
      window.clearTimeout(id);
    }
    pullTimersRef.current.clear();
  }, []);

  const releaseRemoteModifiers = useCallback((rfb: RfbInstance) => {
    // noVNC maps macOS Left Cmd (MetaLeft) to XK_Alt_L (0xffe9) and Right Cmd to XK_Super_L (0xffeb).
    rfb.sendKey(0xffeb, null, false);
    rfb.sendKey(0xffec, null, false);
    rfb.sendKey(0xffe7, null, false);
    rfb.sendKey(0xffe8, null, false);
    rfb.sendKey(0xffe9, null, false);
  }, []);

  const releaseRemoteControl = useCallback((rfb: RfbInstance | null) => {
    heldCtrlRef.current.clear();
    if (!rfb) return;
    rfb.sendKey(0xffe3, "ControlLeft", false);
    rfb.sendKey(0xffe4, "ControlRight", false);
  }, []);

  const focusVnc = useCallback(() => {
    if (rfbRef.current?.focus) {
      rfbRef.current.focus({ preventScroll: true });
    } else {
      screenRef.current?.focus({ preventScroll: true });
    }
  }, []);

  const disconnectVnc = useCallback(() => {
    connectSeqRef.current += 1;
    manualDisconnectRef.current = true;
    heldCtrlRef.current.clear();
    clearReconnectTimer();
    const prev = rfbRef.current;
    if (prev) {
      rfbRef.current = null;
      try {
        prev.disconnect();
      } catch {
        // ignore
      }
    }
  }, [clearReconnectTimer]);

  const pullRemoteClipboard = useCallback(
    async (opts?: { fromRfbEvent?: boolean }) => {
      if (isDemoActive || unmountedRef.current) return;
      let res: Awaited<ReturnType<typeof apiFetch<{ ok?: boolean; text?: string; error?: string }>>>;
      try {
        res = await apiFetch<{ ok?: boolean; text?: string; error?: string }>(
          "/api/browser/clipboard",
          { demoMode, onUnauthorized }
        );
      } catch {
        if (!opts?.fromRfbEvent && !unmountedRef.current) {
          setClipboardStatus("Не удалось прочитать буфер браузера");
        }
        return;
      }
      if (unmountedRef.current) return;
      if (!res.ok || !res.data || typeof res.data.text !== "string") {
        if (!opts?.fromRfbEvent) {
          setClipboardStatus(res.error || "Не удалось прочитать буфер браузера");
        }
        return;
      }
      const txt = res.data.text;
      if (
        opts?.fromRfbEvent &&
        txt === lastSentClipRef.current.text &&
        Date.now() - lastSentClipRef.current.at < 2000
      ) {
        return;
      }
      setClipboardText(txt);
      const copied = await copyTextWithFallback(txt);
      if (unmountedRef.current) return;
      if (copied) {
        setClipboardHasPending(false);
        if (!opts?.fromRfbEvent) setClipboardStatus("Скопировано в локальный буфер");
      } else {
        setClipboardHasPending(true);
        if (!opts?.fromRfbEvent) setClipboardStatus("Текст загружен — нажмите «Копировать здесь»");
      }
    },
    [demoMode, isDemoActive, onUnauthorized]
  );

  const schedulePullRemoteClipboard = useCallback(
    (delayMs: number, opts?: { fromRfbEvent?: boolean }) => {
      const id = window.setTimeout(() => {
        pullTimersRef.current.delete(id);
        if (unmountedRef.current) return;
        void pullRemoteClipboard(opts);
      }, delayMs);
      pullTimersRef.current.add(id);
    },
    [pullRemoteClipboard]
  );

  const sendRemoteClipboard = useCallback(
    async (text: string, alsoPaste: boolean) => {
      if (isDemoActive || unmountedRef.current) return;
      lastSentClipRef.current = { text, at: Date.now() };
      // Wait for xsel UTF-8 write to finish before synthesizing Ctrl+V (never use RFB Latin-1 ClientCutText).
      let res: Awaited<ReturnType<typeof apiFetch<{ ok?: boolean; error?: string }>>>;
      try {
        res = await apiFetch<{ ok?: boolean; error?: string }>(
          "/api/browser/clipboard",
          {
            method: "POST",
            body: { text },
            demoMode,
            onUnauthorized,
          }
        );
      } catch {
        if (!unmountedRef.current) {
          setClipboardStatus("Ошибка отправки буфера");
        }
        return;
      }
      if (unmountedRef.current) return;
      if (!res.ok || res.data?.ok === false) {
        setClipboardStatus(res.error || "Ошибка отправки буфера");
        return;
      }
      if (alsoPaste && rfbRef.current) {
        releaseRemoteModifiers(rfbRef.current);
        sendRemoteCtrlChord(rfbRef.current, 0x0076, "KeyV", heldCtrlRef.current);
        setClipboardOpen(false);
        focusVnc();
      }
      setClipboardStatus(alsoPaste ? "Отправлено и вставлено" : "Отправлено в буфер браузера");
    },
    [demoMode, focusVnc, isDemoActive, onUnauthorized, releaseRemoteModifiers]
  );

  const connectVnc = useCallback(async () => {
    if (isDemoActive || !screenRef.current) return;
    clearReconnectTimer();
    disconnectVnc();
    const seq = ++connectSeqRef.current;
    manualDisconnectRef.current = false;
    setVncStateText("Подключение к экрану…");

    try {
      const importUrl =
        rfbRetryRef.current > 0
          ? `/assets/novnc/core/rfb.js?retry=${rfbRetryRef.current}`
          : "/assets/novnc/core/rfb.js";
      const mod = await import(/* @vite-ignore */ importUrl);
      if (
        unmountedRef.current ||
        isDemoActiveRef.current ||
        !screenRef.current ||
        connectSeqRef.current !== seq ||
        manualDisconnectRef.current
      ) {
        return;
      }
      const RFB = mod.default || mod;
      const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
      const tok = getStoredToken();
      const wsUrl = `${proto}//${window.location.host}/api/browser/vnc/ws${
        tok ? `?token=${encodeURIComponent(tok)}` : ""
      }`;

      const rfb: RfbInstance = new RFB(screenRef.current, wsUrl);
      const preset = RFB_PRESETS[castSettingsRef.current.latency_preset] || RFB_PRESETS.ultra_low;
      rfb.scaleViewport = true;
      rfb.resizeSession = false;
      rfb.clipViewport = false;
      rfb.qualityLevel = preset.qualityLevel;
      rfb.compressionLevel = preset.compressionLevel;

      rfb.addEventListener("connect", () => {
        if (rfbRef.current !== rfb) return;
        reconnectAttemptRef.current = 0;
        clearReconnectTimer();
        setVncStateText("Подключено");
      });
      rfb.addEventListener("disconnect", () => {
        if (rfbRef.current !== rfb) return;
        rfbRef.current = null;
        heldCtrlRef.current.clear();
        if (unmountedRef.current || isDemoActiveRef.current) return;
        if (manualDisconnectRef.current) {
          setVncStateText("Отключено");
          return;
        }
        if (reconnectAttemptRef.current >= MAX_RECONNECT_ATTEMPTS) {
          setVncStateText("Связь потеряна — нажмите ↻");
          return;
        }
        const delay =
          RECONNECT_DELAYS_MS[
            Math.min(reconnectAttemptRef.current, RECONNECT_DELAYS_MS.length - 1)
          ];
        reconnectAttemptRef.current += 1;
        setVncStateText(`Переподключение через ${Math.round(delay / 1000)} с…`);
        clearReconnectTimer();
        reconnectTimerRef.current = window.setTimeout(() => {
          reconnectTimerRef.current = null;
          if (unmountedRef.current || isDemoActiveRef.current || rfbRef.current) return;
          if (statusRef.current?.vnc_ready !== false) {
            void connectVncRef.current();
          }
        }, delay);
      });
      rfb.addEventListener("securityfailure", () => {
        if (rfbRef.current !== rfb) return;
        setVncStateText("Ошибка авторизации VNC");
      });
      rfb.addEventListener("clipboard", () => {
        if (rfbRef.current !== rfb) return;
        schedulePullRemoteClipboard(100, { fromRfbEvent: true });
      });

      rfbRef.current = rfb;
    } catch {
      if (connectSeqRef.current !== seq || unmountedRef.current) return;
      rfbRetryRef.current += 1;
      reconnectAttemptRef.current += 1;
      setVncStateText("Не удалось загрузить noVNC клиент");
    }
  }, [clearReconnectTimer, disconnectVnc, isDemoActive, schedulePullRemoteClipboard]);

  connectVncRef.current = connectVnc;

  useEffect(() => {
    const rfb = rfbRef.current;
    if (!rfb) return;
    const preset = RFB_PRESETS[castSettings.latency_preset] || RFB_PRESETS.ultra_low;
    rfb.qualityLevel = preset.qualityLevel;
    rfb.compressionLevel = preset.compressionLevel;
  }, [castSettings.latency_preset]);

  const refreshCastState = useCallback(async () => {
    const res = await apiFetch<CastState>("/api/cast/state", { onUnauthorized });
    if (res.ok && res.data) {
      setCastState(res.data);
      if (res.data.stream_settings) {
        setCastSettings((prev) => ({ ...prev, ...res.data!.stream_settings }));
      }
    }
  }, [onUnauthorized]);

  const refreshBrowserStatus = useCallback(
    async (opts?: { connectIfReady?: boolean }) => {
      const res = await apiFetch<BrowserStatus>("/api/browser/status", {
        demoMode,
        onUnauthorized,
      });
      if (res.ok && res.data) {
        setStatus(res.data);
        const canAutoRecover =
          !manualDisconnectRef.current &&
          reconnectTimerRef.current === null &&
          reconnectAttemptRef.current < MAX_RECONNECT_ATTEMPTS;
        if (
          res.data.vnc_ready &&
          !rfbRef.current &&
          !isDemoActive &&
          (opts?.connectIfReady || canAutoRecover)
        ) {
          void connectVnc();
        }
      }
      void refreshCastState();
    },
    [demoMode, isDemoActive, onUnauthorized, connectVnc, refreshCastState]
  );

  useEffect(() => {
    unmountedRef.current = false;
    void refreshBrowserStatus({ connectIfReady: true });
    const id = window.setInterval(() => void refreshBrowserStatus(), 4000);
    return () => {
      unmountedRef.current = true;
      window.clearInterval(id);
      if (pasteFocusTimerRef.current !== null) {
        window.clearTimeout(pasteFocusTimerRef.current);
        pasteFocusTimerRef.current = null;
      }
      clearPullTimers();
      clearReconnectTimer();
      disconnectVnc();
    };
  }, [clearPullTimers, clearReconnectTimer, refreshBrowserStatus, disconnectVnc]);

  useEffect(() => {
    const isCtrlCode = (code: string): code is CtrlKeyCode =>
      code === "ControlLeft" || code === "ControlRight";

    const onKeyUp = (e: KeyboardEvent) => {
      if (isCtrlCode(e.code)) {
        heldCtrlRef.current.delete(e.code);
      }
    };

    const onBlur = () => {
      heldCtrlRef.current.clear();
    };

    const onKeyDown = (e: KeyboardEvent) => {
      const screen = screenRef.current;
      if (!screen || !rfbRef.current) return;
      if (!screen.contains(document.activeElement) && document.activeElement !== screen) return;

      if (isCtrlCode(e.code)) {
        heldCtrlRef.current.add(e.code);
        return;
      }

      const shortcut = classifyBrowserShortcut(e, {
        isMac: isMacPlatform(),
        canReadClipboard: canUseClipboardReadText(),
        activeElement: document.activeElement,
      });
      if (!shortcut) return;

      if (shortcut.action === "v") {
        if (shortcut.pasteMode === "sink") {
          // LAN HTTP (!isSecureContext): focus hidden sink synchronously without preventDefault
          // so the browser dispatches native onPaste during this exact user gesture.
          e.stopPropagation();
          releaseRemoteControl(rfbRef.current);
          pasteSinkRef.current?.focus({ preventScroll: true });
          if (pasteFocusTimerRef.current !== null) {
            window.clearTimeout(pasteFocusTimerRef.current);
          }
          pasteFocusTimerRef.current = window.setTimeout(() => {
            pasteFocusTimerRef.current = null;
            if (document.activeElement === pasteSinkRef.current) {
              releaseRemoteControl(rfbRef.current);
              focusVnc();
            }
          }, 150);
          return;
        }

        e.preventDefault();
        e.stopPropagation();
        navigator.clipboard
          .readText()
          .then((txt) => {
            if (txt) {
              void sendRemoteClipboard(txt, true);
            } else {
              releaseRemoteControl(rfbRef.current);
            }
          })
          .catch(() => {
            releaseRemoteControl(rfbRef.current);
            setClipboardStatus("Браузер запретил чтение буфера — вставьте текст сюда");
            setClipboardOpen(true);
          });
        return;
      }

      e.preventDefault();
      e.stopPropagation();

      const [sym, code] = SHORTCUT_KEYSYMS[shortcut.action];
      releaseRemoteModifiers(rfbRef.current);
      sendRemoteCtrlChord(rfbRef.current, sym, code, heldCtrlRef.current);
      if (shortcut.action === "c" || shortcut.action === "x") {
        schedulePullRemoteClipboard(160);
      }
    };

    window.addEventListener("keydown", onKeyDown, true);
    window.addEventListener("keyup", onKeyUp, true);
    window.addEventListener("blur", onBlur);
    return () => {
      window.removeEventListener("keydown", onKeyDown, true);
      window.removeEventListener("keyup", onKeyUp, true);
      window.removeEventListener("blur", onBlur);
    };
  }, [
    focusVnc,
    releaseRemoteControl,
    releaseRemoteModifiers,
    schedulePullRemoteClipboard,
    sendRemoteClipboard,
  ]);

  const toggleFullscreen = async () => {
    const el = shellRef.current;
    if (!el) return;
    if (isFullscreen) {
      if (document.fullscreenElement) {
        try {
          await document.exitFullscreen();
        } catch {
          // ignore
        }
      }
      setIsFullscreen(false);
      requestAnimationFrame(() => window.dispatchEvent(new Event("resize")));
      return;
    }
    try {
      if (el.requestFullscreen) await el.requestFullscreen();
    } catch {
      // CSS fallback
    }
    setIsFullscreen(true);
    requestAnimationFrame(() => window.dispatchEvent(new Event("resize")));
  };

  useEffect(() => {
    const onFsChange = () => {
      if (!document.fullscreenElement) setIsFullscreen(false);
      requestAnimationFrame(() => window.dispatchEvent(new Event("resize")));
    };
    document.addEventListener("fullscreenchange", onFsChange);
    return () => document.removeEventListener("fullscreenchange", onFsChange);
  }, []);

  const selectEngine = async (engine: string) => {
    if (isDemoActive) return;
    disconnectVnc();
    const res = await apiFetch<BrowserStatus>("/api/browser/select", {
      method: "POST",
      body: { engine },
      onUnauthorized,
    });
    reconnectAttemptRef.current = 0;
    manualDisconnectRef.current = false;
    if (res.ok && res.data) {
      setStatus(res.data);
      if (res.data.vnc_ready) void connectVnc();
    }
  };

  const restartBrowser = async () => {
    if (isDemoActive) return;
    disconnectVnc();
    const res = await apiFetch<BrowserStatus>("/api/browser/restart", {
      method: "POST",
      onUnauthorized,
    });
    reconnectAttemptRef.current = 0;
    manualDisconnectRef.current = false;
    if (res.ok && res.data) {
      setStatus(res.data);
      if (res.data.vnc_ready) void connectVnc();
    }
  };

  const updateCastSetting = async (patch: Partial<CastStreamSettings>) => {
    const next = { ...castSettings, ...patch };
    setCastSettings(next);
    if (isDemoActive) return;
    setCastSettingsFeedback("Применение…");
    const res = await apiFetch<CastState & { ok?: boolean; error?: string }>(
      "/api/cast/settings",
      { method: "POST", body: patch, onUnauthorized }
    );
    if (res.ok && res.data?.ok !== false) {
      if (res.data?.stream_settings) {
        setCastSettings((p) => ({ ...p, ...res.data!.stream_settings }));
      }
      setCastSettingsFeedback("Настройки обновлены");
      void refreshCastState();
    } else {
      setCastSettingsFeedback(res.error || "Ошибка сохранения");
    }
  };

  const discoverCast = async () => {
    if (isDemoActive || discoverBusy) return;
    setDiscoverBusy(true);
    setCastDevicesFeedback("Поиск устройств в локальной сети…");
    const res = await apiFetch<{ ok?: boolean; devices?: CastDevice[]; error?: string }>(
      "/api/cast/discover",
      { method: "POST", body: {}, onUnauthorized }
    );
    setDiscoverBusy(false);
    if (res.ok && res.data?.ok !== false) {
      const list = res.data?.devices || [];
      setDiscovered(list);
      setCastDevicesFeedback(
        list.length ? `Найдено устройств: ${list.length}` : "Устройства не найдены"
      );
    } else {
      setCastDevicesFeedback(res.error || "Ошибка поиска");
    }
  };

  const bindDevice = async (dev: {
    id?: string;
    name: string;
    host: string;
    port?: number;
    aliases?: string[];
    uuid?: string;
    model?: string;
    is_default: boolean;
  }) => {
    if (isDemoActive) return;
    const res = await apiFetch<{ ok?: boolean; error?: string }>("/api/cast/devices", {
      method: "POST",
      body: dev,
      onUnauthorized,
    });
    if (res.ok && res.data?.ok !== false) {
      setCastDevicesFeedback("Устройство сохранено");
      void refreshCastState();
    } else {
      setCastDevicesFeedback(res.error || "Не удалось привязать устройство");
    }
  };

  const handleManualBind = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!bindHost.trim() || !bindName.trim()) return;
    const aliases = bindAliases
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
    await bindDevice({
      host: bindHost.trim(),
      name: bindName.trim(),
      aliases,
      is_default: bindDefault,
    });
    setBindHost("");
    setBindName("");
    setBindAliases("");
    setBindDefault(false);
  };

  const deleteDevice = async (id: string) => {
    if (isDemoActive) return;
    await apiFetch(`/api/cast/devices/${encodeURIComponent(id)}`, {
      method: "DELETE",
      onUnauthorized,
    });
    void refreshCastState();
  };

  const startCast = async (deviceId?: string) => {
    if (isDemoActive) return;
    const res = await apiFetch<{ ok?: boolean; error?: string }>("/api/cast/start", {
      method: "POST",
      body: deviceId ? { device: deviceId } : {},
      onUnauthorized,
    });
    if (!res.ok || res.data?.ok === false) {
      setCastDevicesFeedback(res.error || "Не удалось запустить трансляцию");
    }
    void refreshCastState();
  };

  const stopCast = async () => {
    if (isDemoActive) return;
    await apiFetch("/api/cast/stop", { method: "POST", body: {}, onUnauthorized });
    void refreshCastState();
  };

  const castActive = Boolean(castState?.session?.active || castState?.bridge_cast?.active);

  return (
    <div className="flex flex-col gap-[var(--page-gap)]">
      {/* noVNC Monitor */}
      <div
        ref={shellRef}
        className={
          isFullscreen
            ? "vnc-shell-fullscreen flex flex-col bg-[var(--surface-screen)]"
            : ""
        }
      >
        <div
          className={
            isFullscreen
              ? "flex h-full min-h-0 flex-1 flex-col gap-0 rounded-none border-0 bg-[var(--surface-screen)] p-0 shadow-none"
              : "flex flex-col gap-[var(--card-gap,12px)] rounded-[var(--card-radius,var(--radius-4))] border border-[var(--border-hair)] bg-[var(--surface-raised)] px-[var(--card-pad,16px)] pt-[var(--card-pad,16px)] pb-2 shadow-[0_1px_0_rgba(27,26,24,.12)]"
          }
        >
          <div
            className={
              isFullscreen
                ? "grid shrink-0 grid-cols-3 items-center gap-2 border-b border-[var(--border-hair)] bg-[var(--surface-raised)] px-2.5 py-1"
                : "grid grid-cols-3 items-center gap-2"
            }
          >
            <div className="flex items-center gap-2 justify-self-start">
              <IconButton
                icon="reload"
                label="Переподключить экран"
                round
                size="s"
                disabled={isDemoActive}
                onClick={() => {
                  reconnectAttemptRef.current = 0;
                  void connectVnc();
                }}
              />
              {(!isFullscreen || !status?.vnc_ready) && (
                <Badge
                  tone={status?.vnc_ready ? "positive" : "neutral"}
                  led={Boolean(status?.vnc_ready)}
                >
                  {vncStateText}
                </Badge>
              )}
            </div>

            <div className="justify-self-center">
              <Button
                variant={clipboardHasPending ? "primary" : "secondary"}
                size="s"
                icon="copy"
                disabled={isDemoActive}
                onClick={() => {
                  setClipboardOpen((v) => !v);
                  if (isFullscreen) {
                    requestAnimationFrame(() => window.dispatchEvent(new Event("resize")));
                  }
                }}
              >
                Буфер
              </Button>
            </div>

            <div className="justify-self-end">
              <IconButton
                icon={isFullscreen ? "close" : "fullscreen"}
                label={isFullscreen ? "Выйти" : "На весь экран"}
                round
                size="s"
                variant="ink"
                onClick={() => void toggleFullscreen()}
              />
            </div>
          </div>

          {clipboardOpen && (
            <div
              className={
                isFullscreen
                  ? "shrink-0 space-y-2.5 border-b border-[var(--border-hair)] bg-[var(--surface-panel)] px-3 py-2.5"
                  : "space-y-2.5 rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-3"
              }
            >
              <textarea
                rows={3}
                className="andeus-field"
                value={clipboardText}
                onChange={(e) => setClipboardText(e.target.value)}
                placeholder="Текст для обмена с браузером…"
              />
              <div className="flex flex-wrap items-center gap-2">
                <Button
                  variant="primary"
                  size="s"
                  onClick={() => void sendRemoteClipboard(clipboardText, true)}
                >
                  Отправить и вставить
                </Button>
                <Button
                  variant="secondary"
                  size="s"
                  onClick={() => void sendRemoteClipboard(clipboardText, false)}
                >
                  Только в буфер
                </Button>
                <Button
                  variant="secondary"
                  size="s"
                  onClick={() => void pullRemoteClipboard()}
                >
                  Забрать из браузера
                </Button>
                <Button
                  variant="secondary"
                  size="s"
                  onClick={async () => {
                    const copied = await copyTextWithFallback(clipboardText);
                    if (copied) {
                      setClipboardHasPending(false);
                      setClipboardStatus("Скопировано здесь");
                    } else {
                      setClipboardStatus("Не удалось скопировать");
                    }
                  }}
                >
                  Копировать здесь
                </Button>
                {clipboardStatus && (
                  <span className="text-xs text-[var(--text-3)]">{clipboardStatus}</span>
                )}
              </div>
            </div>
          )}

          <textarea
            ref={pasteSinkRef}
            tabIndex={-1}
            aria-hidden="true"
            onPaste={(e) => {
              if (pasteFocusTimerRef.current !== null) {
                window.clearTimeout(pasteFocusTimerRef.current);
                pasteFocusTimerRef.current = null;
              }
              e.preventDefault();
              const txt = e.clipboardData?.getData("text");
              e.currentTarget.value = "";
              if (txt) {
                focusVnc();
                void sendRemoteClipboard(txt, true);
              } else {
                releaseRemoteControl(rfbRef.current);
                focusVnc();
              }
            }}
            className="sr-only"
          />

          <div className={isFullscreen ? "flex min-h-0 flex-1 flex-col" : "flex flex-col gap-1"}>
            <div
              className={
                isFullscreen
                  ? "flex min-h-0 flex-1 flex-col bg-transparent p-0 shadow-none"
                  : "rounded-[var(--screen-bezel-radius,8px)] bg-[var(--surface-inset)] p-[var(--screen-bezel-pad,5px)] shadow-[var(--shadow-bezel)]"
              }
            >
              <div
                className={
                  isFullscreen
                    ? "relative flex min-h-0 flex-1 flex-col overflow-hidden rounded-none bg-[var(--surface-screen)] text-[var(--screen-ink)] shadow-none"
                    : "relative overflow-hidden rounded-[3px] text-[var(--screen-ink)] shadow-[var(--shadow-screen)]"
                }
                style={
                  isFullscreen
                    ? undefined
                    : {
                        background:
                          "var(--screen-glass), var(--screen-pixels), var(--surface-screen)",
                      }
                }
              >
                <div
                  ref={screenRef}
                  tabIndex={0}
                  className={
                    isFullscreen
                      ? "h-full w-full flex-1 overflow-hidden focus:outline-none"
                      : "aspect-video max-h-[520px] w-full overflow-hidden focus:outline-none"
                  }
                />
              </div>
            </div>

            {!isFullscreen && (
              <div className="flex flex-wrap items-center justify-between gap-2 text-[10px] leading-tight text-[var(--text-3)] sm:text-[11px]">
                <span className="font-medium tracking-[0.04em] text-[var(--text-label)]">
                  УДАЛЁННЫЙ БРАУЗЕР (noVNC)
                </span>
                <span className="tabular">
                  Cast: {castSettings.resolution} · {castSettings.fps} fps · VNC/Cast:{" "}
                  {castSettings.latency_preset}
                </span>
              </div>
            )}
          </div>
        </div>
      </div>

      {/* Bottom 2-column Grid: Engine & Stream + Google Cast */}
      <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
        <Card
          label="ДВИЖОК И СТРИМ"
          title="Браузер и трансляция"
          action={
            <Badge tone={status?.cdp_ready ? "positive" : "accent"} led>
              {status?.switching ? "Переключение…" : status?.cdp_ready ? "CDP готов" : "Ожидание"}
            </Badge>
          }
        >
          {status?.available_engines && status.available_engines.length > 0 && (
            <Segmented
              label="Движок"
              value={status.active_engine || status.available_engines[0].id}
              onChange={(eng) => void selectEngine(eng)}
              options={status.available_engines.map((e) => ({
                value: e.id,
                label: e.name,
                disabled: !e.installed || isDemoActive || Boolean(status.switching),
              }))}
            />
          )}

          <div className="flex flex-wrap gap-2">
            <Button
              variant="secondary"
              size="s"
              icon="repeat"
              disabled={isDemoActive}
              onClick={() => void restartBrowser()}
            >
              Перезапустить браузер
            </Button>
            <Button
              variant="secondary"
              size="s"
              icon="reload"
              disabled={isDemoActive}
              onClick={() => {
                reconnectAttemptRef.current = 0;
                void connectVnc();
              }}
            >
              Переподключить экран
            </Button>
          </div>

          <div className="grid grid-cols-2 gap-3 pt-1">
            <Select
              label="Разрешение Cast"
              disabled={isDemoActive}
              value={castSettings.resolution}
              options={[
                { value: "1080p", label: "1080p (1920×1080)" },
                { value: "720p", label: "720p (1280×720)" },
              ]}
              onChange={(e) =>
                void updateCastSetting({ resolution: e.target.value as "1080p" | "720p" })
              }
            />
            <Select
              label="FPS Cast"
              disabled={isDemoActive}
              value={String(castSettings.fps)}
              options={[
                { value: "24", label: "24 fps" },
                { value: "30", label: "30 fps" },
                { value: "60", label: "60 fps" },
              ]}
              onChange={(e) =>
                void updateCastSetting({ fps: Number(e.target.value) as 24 | 30 | 60 })
              }
            />
            <Select
              label="Задержка (VNC / Cast)"
              disabled={isDemoActive}
              value={castSettings.latency_preset}
              options={[
                { value: "ultra_low", label: "Минимальная" },
                { value: "balanced", label: "Сбалансированная" },
                { value: "compatible", label: "Совместимость (HLS)" },
              ]}
              onChange={(e) =>
                void updateCastSetting({
                  latency_preset: e.target.value as CastStreamSettings["latency_preset"],
                })
              }
            />
            <Select
              label="Транспорт Cast"
              disabled={isDemoActive}
              value={castSettings.transport}
              options={[
                { value: "auto", label: "Авто" },
                { value: "fmp4", label: "fMP4" },
                { value: "hls", label: "HLS" },
              ]}
              onChange={(e) =>
                void updateCastSetting({
                  transport: e.target.value as CastStreamSettings["transport"],
                })
              }
            />
            <div className="col-span-2">
              <Select
                label="Вывод звука"
                disabled={isDemoActive}
                value={castSettings.audio_output}
                options={[
                  { value: "station", label: "Станция" },
                  { value: "cast", label: "Трансляция" },
                ]}
                onChange={(e) =>
                  void updateCastSetting({ audio_output: e.target.value as "station" | "cast" })
                }
              />
            </div>
          </div>
          {castSettingsFeedback && (
            <div className="text-xs text-[var(--text-3)]">{castSettingsFeedback}</div>
          )}
        </Card>

        <Card
          label="ВНЕШНИЙ ЭКРАН"
          title="Google Cast"
          action={
            <Badge tone={castActive ? "positive" : "neutral"} led={castActive}>
              {castActive ? "Активна" : "Остановлена"}
            </Badge>
          }
        >
          <div className="flex flex-wrap items-center gap-2">
            <Button
              variant="secondary"
              size="s"
              disabled={isDemoActive || discoverBusy}
              onClick={() => void discoverCast()}
            >
              Найти устройства в сети
            </Button>
            {castActive && (
              <Button
                variant="primary"
                size="s"
                icon="close"
                disabled={isDemoActive}
                onClick={() => void stopCast()}
              >
                Остановить
              </Button>
            )}
          </div>

          {discovered.length > 0 && (
            <div className="space-y-1.5">
              {discovered.map((d, i) => (
                <div
                  key={`${d.host}-${i}`}
                  className="flex items-center justify-between rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] px-3 py-2 text-xs"
                >
                  <div>
                    <div className="font-semibold text-[var(--text-1)]">{d.name}</div>
                    <div className="text-[var(--text-3)]">{d.host}</div>
                  </div>
                  <Button
                    variant="primary"
                    size="s"
                    disabled={isDemoActive}
                    onClick={() => void bindDevice({ ...d, is_default: false })}
                  >
                    Привязать
                  </Button>
                </div>
              ))}
            </div>
          )}

          <form onSubmit={handleManualBind} className="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
            <Input
              value={bindHost}
              onChange={setBindHost}
              placeholder="IP (192.168.1.50)"
              disabled={isDemoActive}
              required
            />
            <Input
              value={bindName}
              onChange={setBindName}
              placeholder="Название (Гостиная)"
              disabled={isDemoActive}
              required
            />
            <div className="sm:col-span-2">
              <Input
                value={bindAliases}
                onChange={setBindAliases}
                placeholder="Синонимы (проектор, телевизор)"
                disabled={isDemoActive}
              />
            </div>
            <div className="flex items-center justify-between sm:col-span-2">
              <Switch
                label="По умолчанию"
                checked={bindDefault}
                disabled={isDemoActive}
                onChange={setBindDefault}
              />
              <Button type="submit" variant="primary" size="s" disabled={isDemoActive}>
                Привязать
              </Button>
            </div>
          </form>

          {castState?.devices && castState.devices.length > 0 && (
            <div className="space-y-2 pt-1">
              {castState.devices.map((dev) => (
                <div
                  key={dev.id || dev.host}
                  className="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] px-3 py-2 text-xs"
                >
                  <div>
                    <div className="flex items-center gap-1.5 font-semibold text-[var(--text-1)]">
                      {dev.name}
                      {dev.is_default && <Badge tone="accent">Основной</Badge>}
                    </div>
                    <div className="text-[var(--text-3)]">{dev.host}</div>
                  </div>
                  <div className="flex items-center gap-1.5">
                    <Button
                      variant="primary"
                      size="s"
                      icon="play"
                      disabled={isDemoActive}
                      onClick={() => void startCast(dev.id)}
                    >
                      Cast
                    </Button>
                    {dev.id && (
                      <IconButton
                        icon="trash"
                        label="Удалить устройство"
                        round
                        size="s"
                        disabled={isDemoActive}
                        onClick={() => void deleteDevice(dev.id!)}
                      />
                    )}
                  </div>
                </div>
              ))}
            </div>
          )}

          {castDevicesFeedback && (
            <div className="text-xs text-[var(--text-3)]">{castDevicesFeedback}</div>
          )}
        </Card>
      </div>
    </div>
  );
}
