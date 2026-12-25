import React, { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Badge, Button, Card, Icon, IconButton, Metric, Screen, Slider, Switch } from "@/andeus";
import { SimpleMarkdown } from "@/components/ui/markdown";
import { LedPreviewCanvas } from "@/components/LedBackground";
import { BackgroundTasksPanel } from "@/components/BackgroundTasksPanel";
import { LightSettingsDialog } from "@/components/LightSettingsDialog";
import { VoiceCallPanel } from "@/components/VoiceCallPanel";
import { useWebVoiceChat } from "@/hooks/useWebVoiceChat";
import type {
  ApprovalFeedbackItem,
  EngramLedRendererInstance,
} from "@/hooks/useEngramCore";
import {
  fmtDuration,
  formatClock,
  formatCountdown,
  pluralSteps,
  resolveVoiceMeta,
} from "@/lib/format";
import type {
  ActiveTurn,
  Approval,
  BackgroundTask,
  LedPanel,
  MediaState,
  T3Watch,
  StatusSnapshot,
  TranscriptEntry,
  UserInputRequest,
} from "@/types/engram";

function VolumeSvg({ muted = false, size = 15 }: { muted?: boolean; size?: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth={2} strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5" />
      {muted ? (
        <>
          <line x1="23" y1="9" x2="17" y2="15" />
          <line x1="17" y1="9" x2="23" y2="15" />
        </>
      ) : (
        <>
          <path d="M15.54 8.46a5 5 0 0 1 0 7.07" />
          <path d="M19.07 4.93a10 10 0 0 1 0 14.14" />
        </>
      )}
    </svg>
  );
}

function SpinnerSvg({ size = 12 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth={2.5}
      strokeLinecap="round"
      className="animate-spin"
      aria-hidden="true"
    >
      <circle cx="12" cy="12" r="9" opacity={0.25} />
      <path d="M21 12a9 9 0 0 0-9-9" />
    </svg>
  );
}

function StopSvg({ size = 12 }: { size?: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
      <rect x="6" y="6" width="12" height="12" rx="2" />
    </svg>
  );
}

export function ConsoleView({
  statusSnap,
  ledPanel,
  ledCmdStatus,
  transcript,
  activeTurn,
  approvals,
  approvalsInFlight,
  approvalFeedback,
  userInputs,
  userInputsInFlight,
  chatSending,
  chatError,
  tasks,
  t3Watches,
  media,
  isDemoActive,
  rendererRef,
  onSendLedPatch,
  onOpenTasks,
  onOpenAccount,
  onSendMedia,
  onResolveApproval,
  onSendChatMessage,
  onRespondUserInput,
  onCancelTask,
  onUnauthorized,
  onVoiceCompleted,
  mobileTab: controlledMobileTab,
  onMobileTabChange,
}: {
  statusSnap: StatusSnapshot | null;
  ledPanel: LedPanel | null;
  ledCmdStatus: string;
  transcript: TranscriptEntry[];
  activeTurn: ActiveTurn | null;
  approvals: Approval[];
  approvalsInFlight: Record<string, boolean>;
  approvalFeedback: Record<string, ApprovalFeedbackItem>;
  userInputs: UserInputRequest[];
  userInputsInFlight: Record<string, boolean>;
  chatSending: boolean;
  chatError: string;
  tasks: BackgroundTask[];
  t3Watches: T3Watch[];
  media: MediaState | null;
  isDemoActive: boolean;
  rendererRef: React.MutableRefObject<EngramLedRendererInstance | null>;
  onSendLedPatch: (patch: Partial<LedPanel>, debounce?: boolean) => void;
  onOpenTasks: () => void;
  onOpenAccount: () => void;
  onSendMedia: (
    payload:
      | { action: "previous" | "next" | "pause" | "resume" }
      | { action: "volume"; volume: number }
  ) => void;
  onResolveApproval: (id: string, approved: boolean, withResolvedBy?: boolean) => void;
  onSendChatMessage: (text: string, speak?: boolean) => Promise<boolean>;
  onRespondUserInput: (
    requestId: string,
    answers: Record<string, string[]>
  ) => Promise<boolean>;
  onCancelTask: (taskId: string) => void;
  onUnauthorized?: () => void;
  onVoiceCompleted?: () => void;
  mobileTab?: "chat" | "media";
  onMobileTabChange?: (tab: "chat" | "media") => void;
}) {
  const [innerMobileTab, setInnerMobileTab] = useState<"chat" | "media">("chat");
  const mobileTab = controlledMobileTab ?? innerMobileTab;
  const setMobileTab = (next: "chat" | "media") => {
    setInnerMobileTab(next);
    onMobileTabChange?.(next);
  };
  const [lightDialogOpen, setLightDialogOpen] = useState(false);
  const [expandedThinking, setExpandedThinking] = useState<Record<string, boolean>>({});
  const [showActiveReasoning, setShowActiveReasoning] = useState(false);
  const [showScrollBottom, setShowScrollBottom] = useState(false);
  const [highlightedTaskId, setHighlightedTaskId] = useState<string | null>(null);
  const [chatDraft, setChatDraft] = useState("");
  const [customChoiceDrafts, setCustomChoiceDrafts] = useState<Record<string, string>>({});
  const [answeredEntryChoices, setAnsweredEntryChoices] = useState<Record<string, string>>({});
  const [userInputDrafts, setUserInputDrafts] = useState<Record<string, Record<string, string>>>({});
  const [, setCountdownTick] = useState(0);

  const webVoice = useWebVoiceChat({
    disabled: isDemoActive,
    outputGain: statusSnap?.voice?.realtime_output_gain,
    onUnauthorized,
    onCompleted: onVoiceCompleted,
  });

  const feedRef = useRef<HTMLDivElement | null>(null);
  const feedContentRef = useRef<HTMLDivElement | null>(null);
  const lastTranscriptLenRef = useRef(0);
  const lastMessageIdRef = useRef<string | null>(null);
  const isNearBottomRef = useRef(true);
  const isSmoothScrollingRef = useRef(false);

  const voiceState = useMemo(() => {
    if (ledPanel) {
      if (ledPanel.source === "offline") return "offline";
      if (ledPanel.mic_muted) return "red_muted";
      return ledPanel.voice_state || "idle";
    }
    return statusSnap?.station?.led_state || "idle";
  }, [ledPanel, statusSnap]);

  const vm = resolveVoiceMeta(voiceState);
  const badgeTone =
    vm.tone === "ok"
      ? "positive"
      : vm.tone === "error"
        ? "negative"
        : vm.tone === "warn" || vm.tone === "accent"
          ? "accent"
          : "neutral";

  const subtitle =
    voiceState === "offline" && ledPanel?.updated_at
      ? `Последнее состояние: ${formatClock(ledPanel.updated_at)}.`
      : vm.subtitle;

  const ledLocked =
    isDemoActive || !ledPanel || ledPanel.source === "offline" || ledPanel.source === "demo";
  const brightnessPct = Math.round((ledPanel?.brightness ?? 0.75) * 100);

  const opencodeNeedsAttention =
    Boolean(statusSnap?.opencode) &&
    (statusSnap?.opencode?.authenticated === false ||
      statusSnap?.opencode?.connected === false) &&
    !isDemoActive;

  const visibleApprovals = useMemo(() => {
    const out: Approval[] = [];
    const seen = new Set<string>();
    for (const a of approvals) {
      const id = a.approval_id || a.id || "";
      if (!id) continue;
      if (a.status === "pending" || approvalsInFlight[id] || approvalFeedback[id]) {
        out.push(a);
        seen.add(id);
      }
    }
    for (const [id, fb] of Object.entries(approvalFeedback)) {
      if (!seen.has(id) && fb.kind === "confirmed") {
        out.push({ approval_id: id, status: "resolved", title: id });
      }
    }
    return out;
  }, [approvals, approvalsInFlight, approvalFeedback]);

  const pendingUserInputs = useMemo(
    () => userInputs.filter((u) => u.status === "pending"),
    [userInputs]
  );

  const handleChatSubmit = async (e?: React.FormEvent) => {
    e?.preventDefault();
    const trimmed = chatDraft.trim();
    if (!trimmed || chatSending) return;
    setChatDraft("");
    isNearBottomRef.current = true;
    const ok = await onSendChatMessage(trimmed, false);
    if (!ok) {
      setChatDraft(trimmed);
    }
  };

  const handleSelectEntryChoice = async (entryId: string, answerText: string) => {
    const cleaned = answerText.trim();
    if (!cleaned || chatSending) return;
    setAnsweredEntryChoices((prev) => ({ ...prev, [entryId]: cleaned }));
    setCustomChoiceDrafts((prev) => {
      const next = { ...prev };
      delete next[entryId];
      return next;
    });
    isNearBottomRef.current = true;
    const ok = await onSendChatMessage(cleaned, false);
    if (!ok) {
      setAnsweredEntryChoices((prev) => {
        const next = { ...prev };
        delete next[entryId];
        return next;
      });
    }
  };

  const handleSubmitUserInput = async (
    req: UserInputRequest,
    overrideAnswers?: Record<string, string[]>
  ) => {
    if (userInputsInFlight[req.request_id]) return;
    const answers: Record<string, string[]> = {};
    if (overrideAnswers) {
      Object.assign(answers, overrideAnswers);
    } else {
      const drafts = userInputDrafts[req.request_id] || {};
      for (const q of req.questions) {
        const val = (drafts[q.id] || "").trim();
        if (val) {
          answers[q.id] = [val];
        }
      }
    }
    if (Object.keys(answers).length === 0) return;
    isNearBottomRef.current = true;
    const ok = await onRespondUserInput(req.request_id, answers);
    if (ok) {
      setUserInputDrafts((prev) => {
        const next = { ...prev };
        delete next[req.request_id];
        return next;
      });
    }
  };

  useEffect(() => {
    if (visibleApprovals.length === 0 && pendingUserInputs.length === 0) return;
    const id = window.setInterval(() => setCountdownTick((t) => t + 1), 1000);
    return () => window.clearInterval(id);
  }, [visibleApprovals.length, pendingUserInputs.length]);

  const BOTTOM_THRESHOLD_PX = 48;

  useLayoutEffect(() => {
    const el = feedRef.current;
    if (!el) return;
    const latestId = transcript.length > 0 ? transcript[transcript.length - 1].id : null;
    const isInitial = lastTranscriptLenRef.current === 0 && transcript.length > 0;
    const hasNewMessage =
      transcript.length > lastTranscriptLenRef.current ||
      (latestId !== null && latestId !== lastMessageIdRef.current);

    if (isInitial || isNearBottomRef.current) {
      isSmoothScrollingRef.current = false;
      el.scrollTop = el.scrollHeight;
      setShowScrollBottom(false);
    } else if (hasNewMessage) {
      setShowScrollBottom(true);
    }

    lastTranscriptLenRef.current = transcript.length;
    lastMessageIdRef.current = latestId;
  }, [transcript, activeTurn, pendingUserInputs.length]);

  useLayoutEffect(() => {
    if (mobileTab !== "chat") return;
    const el = feedRef.current;
    if (!el) return;
    if (isNearBottomRef.current) {
      el.scrollTop = el.scrollHeight;
      setShowScrollBottom(false);
    }
  }, [mobileTab]);

  useEffect(() => {
    const el = feedRef.current;
    const contentEl = feedContentRef.current;
    if (!el || !contentEl || typeof ResizeObserver === "undefined") return;

    const observer = new ResizeObserver(() => {
      if (isNearBottomRef.current && !isSmoothScrollingRef.current) {
        el.scrollTop = el.scrollHeight;
      }
    });
    observer.observe(el);
    observer.observe(contentEl);
    return () => observer.disconnect();
  }, []);

  const handleFeedUserInteraction = () => {
    isSmoothScrollingRef.current = false;
  };

  const handleFeedScroll = () => {
    const el = feedRef.current;
    if (!el) return;
    const near = el.scrollHeight - el.scrollTop - el.clientHeight <= BOTTOM_THRESHOLD_PX;
    if (isSmoothScrollingRef.current) {
      if (near) {
        isSmoothScrollingRef.current = false;
        isNearBottomRef.current = true;
        setShowScrollBottom(false);
      }
      return;
    }
    isNearBottomRef.current = near;
    if (near) setShowScrollBottom(false);
  };

  const scrollToBottom = () => {
    const el = feedRef.current;
    if (!el) return;
    isNearBottomRef.current = true;
    isSmoothScrollingRef.current = true;
    el.scrollTo({ top: el.scrollHeight, behavior: "smooth" });
    setShowScrollBottom(false);
  };

  const jumpToTaskOrHistory = (taskId: string) => {
    const isActiveInPanel = tasks.some(
      (t) =>
        t.task_id === taskId &&
        (t.status === "running" || t.status === "waiting_approval")
    );
    if (isActiveInPanel) {
      setHighlightedTaskId(taskId);
      window.setTimeout(() => setHighlightedTaskId(null), 2400);
    } else {
      onOpenTasks();
    }
  };

  const isIdleMedia =
    !media ||
    media.playback_state === "idle" ||
    media.playback_state === "off" ||
    media.playback_state === "";

  const hasActiveMedia = Boolean(
    media &&
      !isIdleMedia &&
      (media.playback_state === "playing" ||
        media.playback_state === "paused" ||
        Boolean(media.track_title) ||
        Boolean(media.artist) ||
        Boolean(media.browser_streaming && media.browser_active_url) ||
        (media.source && media.source !== "none"))
  );

  const mediaTrack = useMemo(() => {
    if (!media) return "Нет активного воспроизведения";
    const combined = [media.artist, media.track_title].filter(Boolean).join(" — ");
    if (combined) return combined;
    if (media.browser_streaming && media.browser_active_url) {
      return media.browser_active_url;
    }
    return "Нет активного воспроизведения";
  }, [media]);

  const isPlaying = media?.playback_state === "playing";
  const mediaDisabled =
    isDemoActive ||
    !(media?.music_assistant_connected || media?.browser_bridge_connected);
  const currentVolume = typeof media?.volume === "number" ? media.volume : null;

  const latencies = statusSnap?.dialogue?.latencies;
  const ttsChunkMs = latencies?.tts_chunk_ms ?? latencies?.tts_first_audio_ms;
  const totalMs = latencies?.total_ms;
  const totalLabel =
    typeof totalMs === "number" ? `${(totalMs / 1000).toFixed(2)} с` : "—";
  const latencyTone =
    typeof totalMs === "number" ? (totalMs <= 3500 ? "positive" : "negative") : "neutral";

  const showMediaWrapper = hasActiveMedia || mobileTab === "media";
  const mediaWrapperClass =
    mobileTab === "media"
      ? hasActiveMedia
        ? "min-h-0 overflow-y-auto lg:col-start-1 lg:row-start-2 lg:overflow-visible"
        : "min-h-0 overflow-y-auto lg:hidden"
      : "hidden lg:block lg:col-start-1 lg:row-start-2";

  return (
    <div className="flex min-h-0 flex-1 flex-col gap-[var(--page-gap)]">
      {/* Mobile 2-Tab Switcher: Chat | Media (compact segmented toggle) */}
      <div
        role="tablist"
        aria-label="Разделы пульта"
        className="mx-auto grid w-full max-w-[200px] shrink-0 grid-cols-2 overflow-hidden rounded-[5px] border lg:hidden"
        style={{
          borderColor: "var(--border-ink)",
          boxShadow: "0 1px 0 rgba(27,26,24,.18)",
        }}
      >
        {(
          [
            { id: "chat" as const, label: "Чат" },
            { id: "media" as const, label: "Медиа" },
          ] as const
        ).map((tab, idx) => {
          const active = mobileTab === tab.id;
          const showMediaPlayingDot = tab.id === "media" && isPlaying;
          const showChatActivityDot =
            tab.id === "chat" &&
            !active &&
            (Boolean(activeTurn) ||
              visibleApprovals.length > 0 ||
              pendingUserInputs.length > 0);
          return (
            <button
              key={tab.id}
              type="button"
              role="tab"
              aria-selected={active}
              onClick={() => setMobileTab(tab.id)}
              className="relative flex h-[26px] cursor-pointer items-center justify-center gap-1.5 px-2 text-[11px] transition-colors"
              style={{
                fontWeight: active ? 600 : 500,
                color: "var(--text-1)",
                borderLeft: idx > 0 ? "1px solid var(--border-ink)" : undefined,
                background: active ? "var(--platinum-300)" : "var(--surface-raised)",
                boxShadow: active
                  ? "var(--shadow-control-press)"
                  : "inset 0 1px 0 rgba(255,255,255,.75)",
              }}
            >
              <span>{tab.label}</span>
              {showMediaPlayingDot && (
                <span
                  className="h-1.5 w-1.5 rounded-full"
                  style={{ background: "var(--positive)" }}
                  aria-hidden="true"
                />
              )}
              {showChatActivityDot && (
                <span
                  className="h-1.5 w-1.5 animate-pulse rounded-full"
                  style={{ background: "var(--signal-orange)" }}
                  aria-hidden="true"
                />
              )}
              {active && (
                <span
                  aria-hidden="true"
                  style={{
                    position: "absolute",
                    top: 3,
                    right: 3,
                    width: 4,
                    height: 4,
                    borderRadius: 4,
                    background: "var(--signal-orange)",
                  }}
                />
              )}
            </button>
          );
        })}
      </div>

      {/* Compact Background Tasks Strip (Desktop only; mobile uses bottom Tasks tab) */}
      <div className="hidden shrink-0 lg:block">
        <BackgroundTasksPanel
          tasks={tasks}
          t3Watches={t3Watches}
          approvals={approvals}
          isDemoActive={isDemoActive}
          highlightedTaskId={highlightedTaskId}
          onResolveApproval={(id, approved) => onResolveApproval(id, approved, true)}
          onCancelTask={onCancelTask}
          onOpenHistory={onOpenTasks}
        />
      </div>

      {/* Responsive Layout:
          Mobile (< lg): 2 exclusive tabs — Chat (full-height Dialogue) OR Media (Media only)
          Desktop (>= lg): 2-col — Left (Station -> Media -> Latency) | Right (Dialogue full-height) */}
      <div className="flex min-h-0 flex-1 flex-col gap-[var(--page-gap)] lg:grid lg:grid-cols-[340px_1fr] lg:grid-rows-[auto_auto_1fr] lg:items-start">
        {/* 1. Media Hardware Deck (Mobile: exclusive Media tab; Desktop: hidden when idle) */}
        {showMediaWrapper && (
          <div className={mediaWrapperClass}>
            <Card
              title="Медиа"
              action={
                <div className="flex items-center gap-1.5">
                  {media?.ducking_active && <Badge tone="accent">Ducking</Badge>}
                  <Badge tone={isPlaying ? "positive" : "neutral"} led={isPlaying}>
                    {media?.source || "none"}
                  </Badge>
                </div>
              }
            >
              <Screen width="100%" padding={10}>
                <div className="truncate text-[13px] font-medium text-[var(--screen-ink)]">
                  {mediaTrack}
                </div>
                <div className="mt-0.5 text-[11px] text-[var(--screen-dim)]">
                  Источник: {media?.source || "none"}
                  {media?.playback_mode ? ` · ${media.playback_mode}` : ""}
                </div>
              </Screen>

              <div className="flex flex-wrap items-center justify-between gap-1.5 pt-0.5 sm:gap-2 sm:pt-1">
                <div className="flex items-center gap-1.5 sm:gap-2" role="group" aria-label="Транспорт">
                  <IconButton
                    icon="arrow-left"
                    label="Предыдущий трек"
                    round
                    size="m"
                    disabled={mediaDisabled}
                    onClick={() => onSendMedia({ action: "previous" })}
                  />
                  <IconButton
                    icon={isPlaying ? "pause" : "play"}
                    label={isPlaying ? "Пауза" : "Воспроизведение"}
                    variant="ink"
                    round
                    size="l"
                    disabled={mediaDisabled}
                    onClick={() =>
                      onSendMedia({ action: isPlaying ? "pause" : "resume" })
                    }
                  />
                  <IconButton
                    icon="arrow-right"
                    label="Следующий трек"
                    round
                    size="m"
                    disabled={mediaDisabled}
                    onClick={() => onSendMedia({ action: "next" })}
                  />
                </div>

                <div className="flex items-center gap-1.5 sm:gap-2" role="group" aria-label="Громкость">
                  <IconButton
                    icon="minus"
                    label="Тише"
                    round
                    size="m"
                    disabled={mediaDisabled}
                    onClick={() =>
                      onSendMedia({
                        action: "volume",
                        volume: Math.max(0, (currentVolume ?? 40) - 5),
                      })
                    }
                  />
                  <span className="tabular min-w-[36px] text-center text-xs font-semibold text-[var(--text-1)]">
                    {currentVolume !== null ? `${currentVolume}%` : "—"}
                  </span>
                  <IconButton
                    icon="plus"
                    label="Громче"
                    round
                    size="m"
                    disabled={mediaDisabled}
                    onClick={() =>
                      onSendMedia({
                        action: "volume",
                        volume: Math.min(100, (currentVolume ?? 40) + 5),
                      })
                    }
                  />
                </div>
              </div>
            </Card>
          </div>
        )}

        {/* 2. Station 2 Instrument Card (Desktop only: Left Top) */}
        <div className="hidden lg:block lg:col-start-1 lg:row-start-1">
          <Card
            title="Станция"
            action={
              <Badge tone={badgeTone} led>
                <span className="tabular">
                  {vm.label} · {fmtDuration(statusSnap?.dialogue?.fsm_duration_sec)}
                </span>
              </Badge>
            }
          >
            {/* 88-LED Panel Preview */}
            <div
              onClick={() => setLightDialogOpen(true)}
              role="button"
              tabIndex={0}
              onKeyDown={(e) => {
                if (e.key === "Enter" || e.key === " ") setLightDialogOpen(true);
              }}
              className="cursor-pointer"
              title="Открыть все настройки 88-LED панели"
            >
              <LedPreviewCanvas
                rendererRef={rendererRef}
                width={750}
                height={600}
                className="aspect-[5/4] w-full rounded-none border-0 bg-transparent shadow-none"
              />
            </div>

            {/* Quick LED Controls */}
            <div className="space-y-2.5 rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-3">
              <div className="flex items-center justify-between gap-2">
                <Switch
                  label="Подсветка"
                  checked={Boolean(ledPanel?.on)}
                  disabled={ledLocked}
                  onChange={(on) => onSendLedPatch({ on }, false)}
                />
                <Button
                  variant="secondary"
                  size="s"
                  icon="sliders"
                  onClick={() => setLightDialogOpen(true)}
                >
                  Все настройки
                </Button>
              </div>
              <Slider
                label="Яркость"
                width="100%"
                min={0}
                max={100}
                step={1}
                value={brightnessPct}
                format={(v) => `${Math.round(v)}%`}
                onChange={(pct) => {
                  if (!ledLocked) onSendLedPatch({ brightness: pct / 100 }, true);
                }}
              />
            </div>

            {opencodeNeedsAttention && (
              <div
                className="flex items-center justify-between gap-3 rounded-[6px] border p-3"
                style={{
                  background: "var(--accent-tint)",
                  borderColor: "var(--signal-orange)",
                }}
              >
                <div className="min-w-0">
                  <div className="text-xs font-semibold text-[var(--text-1)]">
                    {statusSnap?.opencode?.authenticated === false
                      ? "OpenCode не авторизован"
                      : "OpenCode не подключён"}
                  </div>
                  <div className="text-[11px] text-[var(--text-2)]">
                    Проверьте API-ключ и статус Qwen Omni
                  </div>
                </div>
                <Button variant="primary" size="s" icon="lock" onClick={onOpenAccount}>
                  Настроить
                </Button>
              </div>
            )}
          </Card>
        </div>

        {/* 3. Latency Statistics Card (Desktop only: Left Bottom) */}
        <div
          className={`hidden lg:block lg:col-start-1 ${
            hasActiveMedia ? "lg:row-start-3" : "lg:row-start-2"
          }`}
        >
          <Card
            title="Задержка"
            action={
              <Badge tone={latencyTone === "negative" ? "accent" : latencyTone}>
                Цель ≤ 3.5 с
              </Badge>
            }
          >
            <div className="grid grid-cols-2 gap-2.5">
              <Metric
                label="Итого"
                value={totalLabel}
                tone={latencyTone}
              />
              <Metric
                label="STT"
                value={
                  typeof latencies?.stt_ms === "number"
                    ? `${Math.round(latencies.stt_ms)} мс`
                    : "—"
                }
              />
              <Metric
                label="LLM"
                value={
                  typeof latencies?.llm_first_token_ms === "number"
                    ? `${Math.round(latencies.llm_first_token_ms)} мс`
                    : "—"
                }
              />
              <Metric
                label="TTS (кусок)"
                value={
                  typeof ttsChunkMs === "number"
                    ? `${Math.round(ttsChunkMs)} мс`
                    : "—"
                }
              />
            </div>
            <div className="truncate text-[11px] text-[var(--text-3)]">
              {statusSnap?.voice?.pipeline_mode === "realtime" &&
              typeof latencies?.stt_ms !== "number" &&
              typeof latencies?.llm_first_token_ms !== "number" &&
              typeof ttsChunkMs !== "number" ? (
                <>
                  Qwen Omni Realtime · WebSocket: {statusSnap?.voice?.realtime_status || "inactive"}
                  {statusSnap?.voice?.realtime_voice
                    ? ` · голос: ${statusSnap.voice.realtime_voice}`
                    : ""}
                </>
              ) : (
                <>
                  {statusSnap?.voice?.pipeline_mode === "realtime" ? "Fallback · " : ""}
                  VAD: {statusSnap?.voice?.vad_backend || "—"} · STT:{" "}
                  {statusSnap?.voice?.stt_engine || "—"} · TTS:{" "}
                  {statusSnap?.voice?.tts_engine || "—"}
                </>
              )}
            </div>
          </Card>
        </div>

        {/* 4. Dialogue Card (Mobile: exclusive Chat tab full-height; Desktop: Right Full-Height) */}
        <div
          className={`${
            mobileTab === "chat" ? "flex" : "hidden"
          } min-h-0 min-w-0 flex-1 flex-col lg:col-start-2 lg:row-start-1 lg:row-span-3 lg:flex lg:h-full lg:min-h-0`}
        >
          <Card
            title="Диалог"
            style={{ flex: 1, minHeight: 0, height: "100%", overflow: "hidden" }}
            action={
              <Badge tone={isDemoActive ? "accent" : "positive"} led>
                {isDemoActive ? "Demo" : "Live"}
              </Badge>
            }
          >

            {/* Urgent Approvals Bar */}
            {visibleApprovals.length > 0 && (
              <div
                aria-label="Срочные подтверждения"
                className="max-h-[40%] shrink-0 space-y-2 overflow-y-auto"
              >
                {visibleApprovals.map((a) => {
                  const id = a.approval_id || a.id || "";
                  const fb = approvalFeedback[id];
                  const inFlight = Boolean(approvalsInFlight[id]);
                  const isPending = a.status === "pending";

                  return (
                    <div
                      key={id}
                      className="flex items-center justify-between gap-2 rounded-[6px] border p-2.5 sm:flex-wrap sm:gap-3 sm:p-3"
                      style={{
                        background: "var(--accent-tint)",
                        borderColor: "var(--signal-orange)",
                      }}
                    >
                      <div className="min-w-0 flex-1">
                        <div className="flex flex-wrap items-center gap-1.5 sm:gap-2">
                          <Icon name="warning-box" size={16} color="var(--signal-orange)" />
                          <span className="truncate text-sm font-semibold text-[var(--text-1)]">
                            {a.title || a.tool_name || "Требуется подтверждение"}
                          </span>
                          {a.expires_at && isPending && (
                            <Badge tone="ink">
                              <span className="tabular">{formatCountdown(a.expires_at)}</span>
                            </Badge>
                          )}
                        </div>
                        {(a.summary || a.command || a.reason) && (
                          <div className="mt-1 text-xs text-[var(--text-2)]">
                            {a.summary || a.command || a.reason}
                          </div>
                        )}
                        {fb && (
                          <div
                            className="mt-1 text-xs font-medium"
                            style={{
                              color:
                                fb.kind === "confirmed"
                                  ? "var(--positive)"
                                  : "var(--negative)",
                            }}
                          >
                            {fb.text}
                          </div>
                        )}
                      </div>

                      {isPending && (
                        <>
                          {/* Mobile: compact icon-only buttons */}
                          <div className="flex shrink-0 items-center gap-1.5 sm:hidden">
                            <Button
                              variant="primary"
                              size="m"
                              icon="check"
                              aria-label="Подтвердить"
                              title="Подтвердить"
                              disabled={inFlight}
                              onClick={() => onResolveApproval(id, true, false)}
                              style={{ width: 34, padding: 0 }}
                            />
                            <Button
                              variant="secondary"
                              size="m"
                              icon="close"
                              aria-label="Отклонить"
                              title="Отклонить"
                              disabled={inFlight}
                              onClick={() => onResolveApproval(id, false, false)}
                              style={{ width: 34, padding: 0 }}
                            />
                          </div>
                          {/* Desktop: full labeled buttons */}
                          <div className="hidden shrink-0 items-center gap-2 sm:flex">
                            <Button
                              variant="primary"
                              size="m"
                              icon="check"
                              disabled={inFlight}
                              onClick={() => onResolveApproval(id, true, false)}
                            >
                              Подтвердить
                            </Button>
                            <Button
                              variant="secondary"
                              size="m"
                              icon="close"
                              disabled={inFlight}
                              onClick={() => onResolveApproval(id, false, false)}
                            >
                              Отклонить
                            </Button>
                          </div>
                        </>
                      )}
                    </div>
                  );
                })}
              </div>
            )}

            {/* Auto-fit Black-glass Recessed Transcript Screen (adapts to viewport height on mobile & desktop) */}
            <div className="relative flex min-h-0 flex-1 flex-col">
              <Screen width="100%" height="100%" padding={0}>
                <div
                  ref={feedRef}
                  onScroll={handleFeedScroll}
                  onWheel={handleFeedUserInteraction}
                  onTouchStart={handleFeedUserInteraction}
                  onPointerDown={handleFeedUserInteraction}
                  role="log"
                  aria-live="off"
                  className="flex min-h-0 flex-1 flex-col overflow-y-auto overscroll-contain p-2 sm:p-5"
                >
                  <div ref={feedContentRef} className="flex flex-1 flex-col gap-2.5 sm:gap-3.5">
                  {transcript.length === 0 && !activeTurn && pendingUserInputs.length === 0 && (
                    <div className="m-auto max-w-sm text-center text-sm text-[var(--screen-dim)]">
                      Диалог пока пуст. Скажите слово активации на Станции 2 или напишите сообщение ниже.
                    </div>
                  )}

                  {transcript.map((entry, entryIdx) => {
                    if (entry.kind === "task_event" || entry.kind === "t3_watch") {
                      const st = entry.task_ref?.status || "";
                      return (
                        <div
                          key={entry.id}
                          className="flex items-center justify-between gap-3 rounded-[4px] border border-[var(--screen-grid)] bg-white/[0.03] px-3 py-2 text-xs text-[var(--screen-ink)]"
                        >
                          <div className="flex min-w-0 items-center gap-2">
                            <span
                              className="h-2 w-2 shrink-0 rounded-full"
                              style={{
                                background:
                                  st === "completed" || st === "replied"
                                    ? "var(--screen-green)"
                                    : st === "failed" || st === "error"
                                      ? "var(--screen-red)"
                                      : "var(--screen-orange)",
                              }}
                            />
                            <span className="truncate">{entry.text}</span>
                          </div>
                          {entry.task_ref?.task_id && (
                            <button
                              type="button"
                              onClick={() => jumpToTaskOrHistory(entry.task_ref!.task_id)}
                              className="shrink-0 cursor-pointer font-semibold text-[var(--screen-orange)] hover:underline"
                            >
                              Подробнее →
                            </button>
                          )}
                        </div>
                      );
                    }

                    const isUser = entry.role === "user";
                    const isSystem = entry.role === "system";
                    const hasThinking =
                      Boolean(entry.reasoning_summary) ||
                      (Array.isArray(entry.thinking) && entry.thinking.length > 0);
                    const defaultExpanded =
                      isDemoActive && entryIdx === transcript.length - 1 && hasThinking;
                    const thinkingOpen =
                      expandedThinking[entry.id] !== undefined
                        ? Boolean(expandedThinking[entry.id])
                        : defaultExpanded;

                    return (
                      <div
                        key={entry.id}
                        className={`flex flex-col ${
                          isUser ? "items-end" : isSystem ? "items-center" : "items-start"
                        }`}
                      >
                        <div
                          className="max-w-[95%] rounded-[5px] border px-2.5 py-1.5 text-[13px] leading-relaxed sm:max-w-[90%] sm:px-3.5 sm:py-2.5 sm:text-sm"
                          style={
                            isUser
                              ? {
                                  background: "rgba(255, 106, 43, 0.14)",
                                  borderColor: "rgba(255, 106, 43, 0.42)",
                                  color: "var(--screen-ink)",
                                }
                              : isSystem
                                ? {
                                    background: "rgba(255,255,255,0.04)",
                                    borderColor: "var(--screen-grid)",
                                    color: "var(--screen-dim)",
                                    fontSize: "12px",
                                  }
                                : {
                                    background: "rgba(255, 255, 255, 0.055)",
                                    borderColor: "var(--screen-grid)",
                                    color: "var(--screen-ink)",
                                  }
                          }
                        >
                          {hasThinking && (
                            <div className="mb-2.5 border-b border-white/10 pb-2">
                              <button
                                type="button"
                                onClick={() =>
                                  setExpandedThinking((p) => ({
                                    ...p,
                                    [entry.id]: !thinkingOpen,
                                  }))
                                }
                                className="inline-flex cursor-pointer items-center gap-1.5 text-[11px] font-medium text-[var(--screen-dim)] transition-colors hover:text-[var(--screen-ink)]"
                              >
                                <Icon
                                  name={thinkingOpen ? "chevron-down" : "chevron-right"}
                                  size={12}
                                />
                                <span>
                                  Думал
                                  {entry.thinking?.length
                                    ? ` · ${pluralSteps(entry.thinking.length)}`
                                    : ""}
                                  {typeof entry.latency_ms === "number"
                                    ? ` · ${(entry.latency_ms / 1000).toFixed(1)} с`
                                    : ""}
                                </span>
                              </button>

                              {thinkingOpen && (
                                <div className="mt-2.5 ml-1.5 space-y-2 border-l border-white/15 pl-3 text-xs text-[var(--screen-dim)]">
                                  {entry.thinking?.map((step, idx) => (
                                    <div
                                      key={step.id || idx}
                                      className="flex items-start justify-between gap-2"
                                    >
                                      <span className="flex items-center gap-1.5 text-[var(--screen-ink)]/85">
                                        <Icon
                                          name={
                                            step.status === "failed"
                                              ? "alert"
                                              : "check"
                                          }
                                          size={12}
                                          color={
                                            step.status === "failed"
                                              ? "var(--screen-red)"
                                              : "var(--screen-green)"
                                          }
                                        />
                                        <span>{step.label}</span>
                                      </span>
                                      {typeof step.duration_ms === "number" && (
                                        <span className="tabular shrink-0 text-[10px] opacity-70">
                                          {step.duration_ms} мс
                                        </span>
                                      )}
                                    </div>
                                  ))}
                                  {entry.reasoning_summary && (
                                    <p className="rounded-[4px] bg-white/[0.03] px-2.5 py-2 text-[11px] leading-relaxed italic text-[var(--screen-dim)]">
                                      {entry.reasoning_summary}
                                    </p>
                                  )}
                                </div>
                              )}
                            </div>
                          )}

                          {entry.text && <SimpleMarkdown text={entry.text} />}

                          {/* Interactive Choices attached to Assistant Reply */}
                          {!isUser &&
                            !isSystem &&
                            entry.choices &&
                            entry.choices.options.length > 0 && (() => {
                              const nextUserMsg = transcript
                                .slice(entryIdx + 1)
                                .find((e) => e.role === "user");
                              const chosenText =
                                answeredEntryChoices[entry.id] || nextUserMsg?.text?.trim() || "";
                              const isInteractive = !chosenText && !activeTurn;
                              const customDraft = customChoiceDrafts[entry.id] || "";

                              return (
                                <div className="mt-3 space-y-2 border-t border-white/10 pt-2.5">
                                  {entry.choices.question && (
                                    <div className="text-xs font-semibold text-[var(--screen-ink)]">
                                      {entry.choices.question}
                                    </div>
                                  )}
                                  <div className="flex flex-col gap-1.5">
                                    {entry.choices.options.map((opt, optIdx) => {
                                      const isSelected =
                                        Boolean(chosenText) &&
                                        chosenText.toLowerCase() === opt.label.trim().toLowerCase();
                                      return (
                                        <button
                                          key={`${entry.id}-opt-${optIdx}`}
                                          type="button"
                                          disabled={!isInteractive || chatSending}
                                          onClick={() =>
                                            void handleSelectEntryChoice(entry.id, opt.label)
                                          }
                                          className="flex min-h-[38px] w-full flex-col items-start justify-center rounded-[5px] border px-3 py-2 text-left transition-colors disabled:cursor-default"
                                          style={{
                                            borderColor: isSelected
                                              ? "var(--screen-orange)"
                                              : isInteractive
                                                ? "rgba(255, 106, 43, 0.35)"
                                                : "rgba(255, 255, 255, 0.1)",
                                            background: isSelected
                                              ? "rgba(255, 106, 43, 0.2)"
                                              : isInteractive
                                                ? "rgba(255, 255, 255, 0.05)"
                                                : "rgba(255, 255, 255, 0.02)",
                                            opacity: !isInteractive && !isSelected ? 0.55 : 1,
                                            cursor: isInteractive ? "pointer" : "default",
                                          }}
                                        >
                                          <span className="flex items-center gap-1.5 text-[13px] font-medium text-[var(--screen-ink)]">
                                            {isSelected && (
                                              <Icon
                                                name="check"
                                                size={13}
                                                color="var(--screen-orange)"
                                              />
                                            )}
                                            <span>{opt.label}</span>
                                          </span>
                                          {opt.description && (
                                            <span className="mt-0.5 text-[11px] text-[var(--screen-dim)]">
                                              {opt.description}
                                            </span>
                                          )}
                                        </button>
                                      );
                                    })}
                                  </div>

                                  {isInteractive && entry.choices.allow_custom !== false && (
                                    <form
                                      onSubmit={(e) => {
                                        e.preventDefault();
                                        void handleSelectEntryChoice(entry.id, customDraft);
                                      }}
                                      className="flex items-center gap-1.5 pt-0.5"
                                    >
                                      <input
                                        type="text"
                                        value={customDraft}
                                        onChange={(e) =>
                                          setCustomChoiceDrafts((prev) => ({
                                            ...prev,
                                            [entry.id]: e.target.value,
                                          }))
                                        }
                                        placeholder="Или напишите свой вариант…"
                                        disabled={chatSending}
                                        enterKeyHint="send"
                                        className="min-w-0 flex-1 rounded-[5px] border border-white/15 bg-black/35 px-2.5 py-1.5 text-[16px] text-[var(--screen-ink)] placeholder:text-[var(--screen-dim)] focus:border-[var(--screen-orange)] focus:outline-none sm:text-xs"
                                      />
                                      <Button
                                        type="submit"
                                        variant="primary"
                                        size="s"
                                        disabled={!customDraft.trim() || chatSending}
                                      >
                                        Отправить
                                      </Button>
                                    </form>
                                  )}

                                  {chosenText && (
                                    <div className="text-[11px] text-[var(--screen-dim)]">
                                      Выбрано: <span className="text-[var(--screen-ink)]">{chosenText}</span>
                                    </div>
                                  )}
                                </div>
                              );
                            })()}

                          <div className="mt-1.5 flex items-center justify-between gap-3 text-[10px] text-[var(--screen-dim)]">
                            <span className="tabular">{formatClock(entry.timestamp)}</span>
                            <div className="flex items-center gap-2">
                              {entry.interrupted && (
                                <span className="font-semibold text-[var(--screen-orange)]">
                                  Ответ прерван
                                </span>
                              )}
                              {!isUser && !isSystem && !isDemoActive && entry.text.trim().length > 0 && (() => {
                                const isEntryLoading = webVoice.loadingEntryId === entry.id;
                                const isEntryPlaying = webVoice.playingEntryId === entry.id;
                                const label = isEntryLoading
                                  ? "Отменить подготовку озвучки"
                                  : isEntryPlaying
                                    ? "Остановить озвучку"
                                    : "Прослушать на этом устройстве";
                                return (
                                  <button
                                    type="button"
                                    onClick={() => void webVoice.speakEntryText(entry.id, entry.text)}
                                    title={label}
                                    aria-label={label}
                                    aria-busy={isEntryLoading || undefined}
                                    className="inline-flex cursor-pointer items-center gap-1 rounded px-1 py-0.5 text-[10px] transition-colors hover:bg-white/10 hover:text-[var(--screen-ink)]"
                                    style={{
                                      color:
                                        isEntryLoading || isEntryPlaying
                                          ? "var(--screen-orange)"
                                          : undefined,
                                    }}
                                  >
                                    {isEntryLoading ? (
                                      <SpinnerSvg size={12} />
                                    ) : isEntryPlaying ? (
                                      <StopSvg size={12} />
                                    ) : (
                                      <VolumeSvg size={12} />
                                    )}
                                    <span>
                                      {isEntryLoading
                                        ? "Подготовка…"
                                        : isEntryPlaying
                                          ? "Стоп"
                                          : "Озвучить"}
                                    </span>
                                  </button>
                                );
                              })()}
                            </div>
                          </div>
                        </div>
                      </div>
                    );
                  })}

                  {/* OpenCode-style Active Thinking & Streaming Block */}
                  {activeTurn && (
                    <div className="flex flex-col items-start">
                      <div className="w-full max-w-[92%] rounded-[6px] border border-white/15 bg-white/[0.045] px-4 py-3.5 text-sm text-[var(--screen-ink)]">
                        {/* Shimmering OpenCode Phase Header */}
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <div className="flex items-center gap-2">
                            <span className="relative flex h-2.5 w-2.5">
                              <span className="absolute inline-flex h-full w-full animate-ping rounded-full bg-[var(--screen-orange)] opacity-75" />
                              <span className="relative inline-flex h-2.5 w-2.5 rounded-full bg-[var(--screen-orange)]" />
                            </span>
                            <span className="opencode-shimmer text-xs font-semibold tracking-wide">
                              {activeTurn.phase === "calling_tool"
                                ? "OpenCode вызывает инструмент…"
                                : activeTurn.phase === "waiting_approval"
                                  ? "OpenCode ждёт подтверждения…"
                                  : activeTurn.phase === "waiting_input"
                                    ? "OpenCode ждёт вашего выбора…"
                                    : activeTurn.phase === "responding"
                                      ? "OpenCode отвечает…"
                                      : "OpenCode думает…"}
                            </span>
                          </div>

                          {activeTurn.reasoning_text && (
                            <button
                              type="button"
                              onClick={() => setShowActiveReasoning((v) => !v)}
                              className="inline-flex cursor-pointer items-center gap-1 text-[11px] text-[var(--screen-dim)] hover:text-[var(--screen-ink)]"
                            >
                              <Icon
                                name={showActiveReasoning ? "chevron-down" : "chevron-right"}
                                size={12}
                              />
                              {showActiveReasoning ? "Скрыть мысли" : "Показать мысли"}
                            </button>
                          )}
                        </div>

                        {/* Vertical OpenCode Steps Timeline */}
                        {activeTurn.steps && activeTurn.steps.length > 0 && (
                          <div className="mt-2.5 ml-1 space-y-1.5 border-l border-white/15 pl-3 text-xs">
                            {activeTurn.steps.slice(-8).map((s, idx) => {
                              const isRunning = s.status === "running";
                              return (
                                <div
                                  key={s.id || idx}
                                  className="flex items-center justify-between gap-2"
                                >
                                  <span
                                    className={`flex items-center gap-2 ${
                                      isRunning
                                        ? "opencode-shimmer font-medium"
                                        : "text-[var(--screen-dim)]"
                                    }`}
                                  >
                                    {s.status === "completed" ? (
                                      <Icon name="check" size={12} color="var(--screen-green)" />
                                    ) : s.status === "failed" ? (
                                      <Icon name="alert" size={12} color="var(--screen-red)" />
                                    ) : (
                                      <span className="h-1.5 w-1.5 animate-pulse rounded-full bg-[var(--screen-orange)]" />
                                    )}
                                    <span>{s.label}</span>
                                  </span>
                                  {typeof s.duration_ms === "number" && (
                                    <span className="tabular text-[10px] text-[var(--screen-dim)]">
                                      {s.duration_ms} мс
                                    </span>
                                  )}
                                </div>
                              );
                            })}
                          </div>
                        )}

                        {showActiveReasoning && activeTurn.reasoning_text && (
                          <div className="mt-2.5 rounded-[4px] border border-white/10 bg-black/30 px-3 py-2 text-xs leading-relaxed italic text-[var(--screen-dim)]">
                            {activeTurn.reasoning_text}
                          </div>
                        )}

                        {activeTurn.partial_reply && (
                          <div className="mt-3 border-t border-white/10 pt-3">
                            <SimpleMarkdown text={activeTurn.partial_reply} />
                            <span className="ml-1 inline-block h-3.5 w-1.5 animate-pulse bg-[var(--screen-orange)] align-middle" />
                          </div>
                        )}
                      </div>
                    </div>
                  )}

                  {/* Mid-turn OpenCode Interactive User Input Requests (item/tool/requestUserInput) */}
                  {pendingUserInputs.map((req) => {
                    const inFlight = Boolean(userInputsInFlight[req.request_id]);
                    const drafts = userInputDrafts[req.request_id] || {};
                    const isSingle = req.questions.length === 1;
                    const canSubmitAll = req.questions.some(
                      (q) => (drafts[q.id] || "").trim().length > 0
                    );

                    return (
                      <div key={req.request_id} className="flex flex-col items-start">
                        <div
                          className="w-full max-w-[95%] space-y-3 rounded-[6px] border px-3.5 py-3 text-sm text-[var(--screen-ink)]"
                          style={{
                            background: "rgba(255, 106, 43, 0.08)",
                            borderColor: "rgba(255, 106, 43, 0.55)",
                          }}
                        >
                          <div className="flex flex-wrap items-center justify-between gap-2">
                            <span className="flex items-center gap-1.5 text-xs font-semibold text-[var(--screen-orange)]">
                              <Icon name="info-box" size={14} color="var(--screen-orange)" />
                              Нужен ваш выбор
                            </span>
                            {req.expires_at && (
                              <Badge tone="ink">
                                <span className="tabular">{formatCountdown(req.expires_at)}</span>
                              </Badge>
                            )}
                          </div>

                          {req.questions.map((q) => {
                            const curVal = drafts[q.id] || "";
                            return (
                              <div key={q.id} className="space-y-2">
                                {q.header && (
                                  <div className="text-[10px] font-semibold tracking-wider uppercase text-[var(--screen-dim)]">
                                    {q.header}
                                  </div>
                                )}
                                <div className="text-[13px] font-medium text-[var(--screen-ink)]">
                                  {q.question}
                                </div>

                                {q.options.length > 0 && (
                                  <div className="flex flex-col gap-1.5">
                                    {q.options.map((opt, idx) => {
                                      const selected = curVal === opt.label;
                                      return (
                                        <button
                                          key={`${q.id}-opt-${idx}`}
                                          type="button"
                                          disabled={inFlight}
                                          onClick={() => {
                                            if (isSingle) {
                                              void handleSubmitUserInput(req, {
                                                [q.id]: [opt.label],
                                              });
                                            } else {
                                              setUserInputDrafts((prev) => ({
                                                ...prev,
                                                [req.request_id]: {
                                                  ...(prev[req.request_id] || {}),
                                                  [q.id]: opt.label,
                                                },
                                              }));
                                            }
                                          }}
                                          className="flex min-h-[38px] w-full cursor-pointer flex-col items-start justify-center rounded-[5px] border px-3 py-2 text-left transition-colors disabled:opacity-50"
                                          style={{
                                            borderColor: selected
                                              ? "var(--screen-orange)"
                                              : "rgba(255, 106, 43, 0.35)",
                                            background: selected
                                              ? "rgba(255, 106, 43, 0.22)"
                                              : "rgba(255, 255, 255, 0.05)",
                                          }}
                                        >
                                          <span className="flex items-center gap-1.5 text-[13px] font-medium text-[var(--screen-ink)]">
                                            {selected && (
                                              <Icon
                                                name="check"
                                                size={13}
                                                color="var(--screen-orange)"
                                              />
                                            )}
                                            <span>{opt.label}</span>
                                          </span>
                                          {opt.description && (
                                            <span className="mt-0.5 text-[11px] text-[var(--screen-dim)]">
                                              {opt.description}
                                            </span>
                                          )}
                                        </button>
                                      );
                                    })}
                                  </div>
                                )}

                                {q.allow_custom !== false && (
                                  <form
                                    onSubmit={(e) => {
                                      e.preventDefault();
                                      if (isSingle && curVal.trim()) {
                                        void handleSubmitUserInput(req, {
                                          [q.id]: [curVal.trim()],
                                        });
                                      }
                                    }}
                                    className="flex items-center gap-1.5"
                                  >
                                    <input
                                      type={q.is_secret ? "password" : "text"}
                                      value={curVal}
                                      onChange={(e) =>
                                        setUserInputDrafts((prev) => ({
                                          ...prev,
                                          [req.request_id]: {
                                            ...(prev[req.request_id] || {}),
                                            [q.id]: e.target.value,
                                          },
                                        }))
                                      }
                                      placeholder="Свой ответ…"
                                      disabled={inFlight}
                                      enterKeyHint="send"
                                      className="min-w-0 flex-1 rounded-[5px] border border-white/15 bg-black/35 px-2.5 py-1.5 text-[16px] text-[var(--screen-ink)] placeholder:text-[var(--screen-dim)] focus:border-[var(--screen-orange)] focus:outline-none sm:text-xs"
                                    />
                                    {isSingle && (
                                      <Button
                                        type="submit"
                                        variant="primary"
                                        size="s"
                                        disabled={!curVal.trim() || inFlight}
                                      >
                                        Отправить
                                      </Button>
                                    )}
                                  </form>
                                )}
                              </div>
                            );
                          })}

                          {!isSingle && (
                            <div className="flex justify-end pt-1">
                              <Button
                                type="button"
                                variant="primary"
                                size="s"
                                disabled={!canSubmitAll || inFlight}
                                onClick={() => void handleSubmitUserInput(req)}
                              >
                                Отправить ответы
                              </Button>
                            </div>
                          )}
                        </div>
                      </div>
                    );
                  })}
                  </div>
                </div>
              </Screen>

              {showScrollBottom && (
                <div className="absolute right-4 bottom-4">
                  <Button variant="primary" size="s" icon="arrow-down" onClick={scrollToBottom}>
                    Новые сообщения
                  </Button>
                </div>
              )}
            </div>

            {/* Text & Push-to-Talk Voice Chat Composer */}
            <div className="shrink-0 space-y-1.5">
              {(chatError || (!webVoice.isCallOpen && webVoice.error)) && (
                <div className="flex items-center justify-between gap-2 text-xs font-medium text-[var(--negative)]">
                  <span>{chatError || webVoice.error}</span>
                  {!webVoice.isCallOpen && webVoice.error && (
                    <button
                      type="button"
                      onClick={webVoice.clearError}
                      className="cursor-pointer text-[11px] underline opacity-80 hover:opacity-100"
                    >
                      Скрыть
                    </button>
                  )}
                </div>
              )}

              {webVoice.isCallOpen ? (
                <VoiceCallPanel
                  open={webVoice.isCallOpen}
                  status={webVoice.status}
                  isPttPressed={webVoice.isPttPressed}
                  isTransmitting={webVoice.isTransmitting}
                  error={webVoice.error}
                  onClearError={webVoice.clearError}
                  onClose={webVoice.closeVoiceCall}
                  onPressPtt={webVoice.pressPtt}
                  onReleasePtt={webVoice.releasePtt}
                  onReleasePttMatching={webVoice.releasePttMatching}
                  onCancelPttHold={webVoice.cancelPttHold}
                  isPttSourceHeld={webVoice.isPttSourceHeld}
                />
              ) : (
                <form
                  onSubmit={(e) => void handleChatSubmit(e)}
                  className="flex items-stretch gap-1.5 sm:gap-2"
                >
                  {webVoice.playingEntryId || webVoice.loadingEntryId ? (
                    <Button
                      type="button"
                      variant="secondary"
                      size="s"
                      onClick={webVoice.stopPlayback}
                      aria-label={
                        webVoice.loadingEntryId
                          ? "Отменить подготовку озвучки"
                          : "Остановить озвучку"
                      }
                      style={{ height: "auto" }}
                      className="shrink-0 min-h-[38px] sm:min-h-[40px]"
                    >
                      Стоп
                    </Button>
                  ) : (
                    <button
                      type="button"
                      disabled={isDemoActive || chatSending}
                      onClick={webVoice.openVoiceCall}
                      title="Голосовой режим (удерживайте кнопку или Пробел, чтобы говорить)"
                      aria-label="Открыть голосовой режим"
                      className="flex h-[38px] w-[38px] shrink-0 cursor-pointer items-center justify-center rounded-[6px] border transition-colors hover:border-[var(--signal-orange)] hover:text-[var(--signal-orange)] disabled:cursor-not-allowed disabled:opacity-50 sm:h-[40px] sm:w-[40px]"
                      style={{
                        background: "var(--surface-raised)",
                        borderColor: "var(--border-ink)",
                        color: "var(--text-1)",
                        boxShadow: "var(--shadow-control)",
                      }}
                    >
                      <Icon name="mic" size={16} />
                    </button>
                  )}

                  <input
                    type="text"
                    value={chatDraft}
                    onChange={(e) => setChatDraft(e.target.value)}
                    placeholder="Написать ENGRAM…"
                    disabled={chatSending}
                    enterKeyHint="send"
                    aria-label="Сообщение в чат"
                    className="andeus-field h-[38px] flex-1 !py-0 !text-[16px] sm:h-[40px] sm:!text-[14px]"
                  />
                  <Button
                    type="submit"
                    variant="primary"
                    size="m"
                    icon="arrow-up"
                    disabled={!chatDraft.trim() || chatSending}
                    aria-label="Отправить сообщение"
                    style={{ height: "auto" }}
                    className="shrink-0 min-h-[38px] sm:min-h-[40px]"
                  >
                    <span className="hidden sm:inline">Отправить</span>
                  </Button>
                </form>
              )}
            </div>
          </Card>
        </div>
      </div>

      {/* Full 88-LED Light Settings Dialog */}
      <LightSettingsDialog
        open={lightDialogOpen}
        onClose={() => setLightDialogOpen(false)}
        ledPanel={ledPanel}
        ledCmdStatus={ledCmdStatus}
        isDemoActive={isDemoActive}
        rendererRef={rendererRef}
        onSendLedPatch={onSendLedPatch}
      />
    </div>
  );
}
