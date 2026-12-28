import { useCallback, useEffect, useRef, useState } from "react";
import {
  apiFetch,
  type ApiResult,
  buildApiUrl,
  getStoredToken,
  interruptDialogueTurn,
  isInitialDemoFromUrl,
  resetDialogueThread,
  setStoredToken,
  syncDemoToUrl,
} from "@/lib/api";
import type {
  ActiveTurn,
  Approval,
  BackgroundTask,
  LedCatalogResponse,
  LedEffectCatalogEntry,
  LedEffectDeleteResponse,
  LedEffectSaveResponse,
  LedEffectSchemaControl,
  LedEffectVars,
  LedEffectVarsResponse,
  LedPanel,
  LedPanelPatch,
  MediaState,
  T3Watch,
  StatusSnapshot,
  ThinkingStep,
  TranscriptEntry,
  UserInputRequest,
} from "@/types/engram";

const POLL_MS = 2000;
const SLOW_POLL_MS = 9000;
const STALE_AFTER_MS = 8000;
// shortcut: fixed 150-entry live cap matching backend MAX_TRANSCRIPT_ENTRIES; upgrade to virtualized cross-thread feed if window grows much larger
const MAX_TRANSCRIPT = 150;
export const THREAD_DIVIDER_LABEL = "Новый тред";

export function isThreadDivider(entry: TranscriptEntry): boolean {
  return entry.kind === "thread_divider";
}

function collapseConsecutiveDividers(entries: TranscriptEntry[]): TranscriptEntry[] {
  const out: TranscriptEntry[] = [];
  for (const entry of entries) {
    if (isThreadDivider(entry)) {
      if (out.length === 0) continue;
      if (isThreadDivider(out[out.length - 1])) {
        out[out.length - 1] = entry;
        continue;
      }
    }
    out.push(entry);
  }
  return out;
}

function capTranscriptEntries(entries: TranscriptEntry[], maxCap: number): TranscriptEntry[] {
  let list = collapseConsecutiveDividers(entries);
  if (Number.isFinite(maxCap) && list.length > maxCap) {
    list = list.slice(-maxCap);
    while (list.length > 0 && isThreadDivider(list[0])) {
      list.shift();
    }
  }
  return list;
}

function findLastDividerIndex(entries: TranscriptEntry[]): number {
  for (let i = entries.length - 1; i >= 0; i--) {
    if (isThreadDivider(entries[i])) return i;
  }
  return -1;
}

export interface ApprovalFeedbackItem {
  kind: "confirmed" | "error";
  text: string;
  expiresAt: number;
}

export interface EngramLedRendererInstance {
  attachPreview: (canvas: HTMLCanvasElement) => void;
  detachPreview?: (canvas: HTMLCanvasElement) => void;
  previewCanvases?: Set<HTMLCanvasElement> | HTMLCanvasElement[];
  start: () => void;
  stop?: () => void;
  setState: (panel: Partial<LedPanel>) => void;
  setLiveActive: (active: boolean) => void;
  setLiveFrame: (bytes: Uint8Array) => void;
  clearLiveFrame: () => void;
  registerCatalogEffects?: (effects: LedEffectCatalogEntry | LedEffectCatalogEntry[]) => Record<string, string>;
  unregisterCatalogEffect?: (effectId: string) => void;
  setActiveEffectVars?: (effectId: string, vars: LedEffectVars) => void;
  getEffectError?: (effectId?: string) => string | null;
}

export interface EngramLedMeta {
  readonly i: number;
  readonly col: number;
  readonly row: number;
  readonly nx: number;
  readonly ny: number;
  readonly r: number;
  readonly angle: number;
  readonly s: number;
  readonly contour: number;
  readonly halo: number;
  readonly isLogo: boolean;
}

declare global {
  interface Window {
    EngramLedRenderer?: {
      PANEL_XY: number[][];
      LEDS?: readonly EngramLedMeta[];
      RGB_SUPPORTED_EFFECTS: readonly string[];
      FrostedLedRenderer: new (
        canvas: HTMLCanvasElement,
        options?: { onVisibilityResume?: () => void }
      ) => EngramLedRendererInstance;
      createSandboxWorkerSource?: () => string;
      createSandboxSrcdoc?: () => string;
      convertEffectVars?: (
        schema: Record<string, LedEffectSchemaControl>,
        rawVars?: LedEffectVars | null
      ) => Record<string, unknown>;
      registerCatalogEffects?: (
        effects: LedEffectCatalogEntry | LedEffectCatalogEntry[]
      ) => Record<string, string>;
      unregisterCatalogEffect?: (effectId: string) => void;
      clearCatalogEffects?: () => void;
      setActiveEffectVars?: (effectId: string, vars: LedEffectVars) => void;
      getEffectError?: (effectId: string) => string | null;
    };
  }
}

export function shouldApplyLedPanel(
  cur: LedPanel | null,
  next: LedPanel | null | undefined
): boolean {
  if (!next) return false;
  if (!cur) return true;
  if (next.source !== cur.source) return true;
  if ((next.seq || 0) >= (cur.seq || 0)) return true;
  const nextTs = Date.parse(next.updated_at || "");
  const curTs = Date.parse(cur.updated_at || "");
  if (Number.isFinite(nextTs) && Number.isFinite(curTs) && nextTs > curTs) {
    return true;
  }
  return false;
}

function mergeThinkingSteps(
  existing?: ThinkingStep[],
  incoming?: ThinkingStep[]
): ThinkingStep[] | undefined {
  if (!incoming || incoming.length === 0) return existing;
  if (!existing || existing.length === 0) return incoming;
  const byId = new Map<string, ThinkingStep>();
  for (const step of existing) {
    if (step.id) byId.set(step.id, step);
  }
  return incoming.map((step, idx) => {
    const prev = (step.id ? byId.get(step.id) : undefined) ?? existing[idx];
    if (!prev) return step;
    return {
      ...prev,
      ...step,
      args_json: step.args_json ?? prev.args_json,
      result_preview: step.result_preview ?? prev.result_preview,
      detail: step.detail ?? prev.detail,
    };
  });
}

function timestampsClose(a?: string, b?: string, maxDiffMs = 2000): boolean {
  if (!a || !b) return false;
  if (a === b) return true;
  const pa = Date.parse(a);
  const pb = Date.parse(b);
  return Number.isFinite(pa) && Number.isFinite(pb) && Math.abs(pa - pb) <= maxDiffMs;
}

function isSameTranscriptEntry(a: TranscriptEntry, b: TranscriptEntry): boolean {
  if (a.id === b.id) return true;
  if (isThreadDivider(a) || isThreadDivider(b)) return false;
  return (
    a.role === b.role &&
    a.text.trim() === b.text.trim() &&
    timestampsClose(a.timestamp, b.timestamp)
  );
}

function mergeTranscriptPair(prev: TranscriptEntry, incoming: TranscriptEntry): TranscriptEntry {
  return {
    ...prev,
    ...incoming,
    seq: incoming.seq ?? prev.seq,
    channel: incoming.channel ?? prev.channel,
    reasoning_summary: incoming.reasoning_summary?.trim()
      ? incoming.reasoning_summary
      : prev.reasoning_summary,
    thinking: mergeThinkingSteps(prev.thinking, incoming.thinking),
  };
}

function isSupersededInterrupted(item: TranscriptEntry, finalized: TranscriptEntry): boolean {
  if (!item.interrupted || finalized.role !== "assistant") return false;
  if (finalized.turn_id && item.turn_id && item.turn_id === finalized.turn_id) {
    return true;
  }
  const normItem = (item.text || "").trim();
  const normEntry = (finalized.text || "").trim();
  return Boolean(normItem && (normEntry === normItem || normEntry.startsWith(normItem)));
}

export function upsertTranscriptEntry(
  prev: TranscriptEntry[],
  entry: TranscriptEntry,
  maxCap: number = MAX_TRANSCRIPT
): TranscriptEntry[] {
  let list = [...prev];
  if (isThreadDivider(entry)) {
    if (list.length === 0) return list;
    const idx = list.findIndex((x) => x.id === entry.id);
    if (idx >= 0) {
      list[idx] = mergeTranscriptPair(list[idx], entry);
    } else if (isThreadDivider(list[list.length - 1])) {
      list[list.length - 1] = entry;
    } else {
      list.push(entry);
    }
    return capTranscriptEntries(list, maxCap);
  }
  if (entry.role === "assistant") {
    list = list.filter((item) => !isSupersededInterrupted(item, entry));
  }
  const idx = list.findIndex((x) => x.id === entry.id);
  if (idx >= 0) {
    list[idx] = mergeTranscriptPair(list[idx], entry);
  } else {
    list.push(entry);
  }
  return capTranscriptEntries(list, maxCap);
}

/**
 * Reconciles an incoming live-transcript snapshot (from /api/status or SSE reconnect)
 * without wiping prior threads, older paginated pages, or transiently blanking the feed
 * across rotations/restarts. Consecutive thread dividers are collapsed cleanly.
 */
export function mergeLiveTranscript(
  prev: TranscriptEntry[],
  incoming: TranscriptEntry[],
  opts: { threadChanged?: boolean; keepOlderLoaded?: boolean } = {}
): TranscriptEntry[] {
  const { keepOlderLoaded = false } = opts;
  if (incoming.length === 0) {
    return prev;
  }
  if (prev.length === 0) {
    return capTranscriptEntries(incoming, MAX_TRANSCRIPT);
  }

  const incomingById = new Map<string, TranscriptEntry>();
  for (const entry of incoming) {
    incomingById.set(entry.id, entry);
  }
  const incomingAssistants = incoming.filter((e) => e.role === "assistant");

  const merged: TranscriptEntry[] = [];
  const seenIds = new Set<string>();

  for (const old of prev) {
    const updated = incomingById.get(old.id);
    if (updated) {
      merged.push(mergeTranscriptPair(old, updated));
      seenIds.add(old.id);
    } else if (
      old.interrupted &&
      incomingAssistants.some((fin) => isSupersededInterrupted(old, fin))
    ) {
      continue;
    } else {
      merged.push(old);
      seenIds.add(old.id);
    }
  }

  for (const inc of incoming) {
    if (seenIds.has(inc.id)) continue;
    const dupIdx = merged.findIndex((m) => isSameTranscriptEntry(m, inc));
    if (dupIdx >= 0) {
      merged[dupIdx] = mergeTranscriptPair(merged[dupIdx], inc);
      seenIds.add(inc.id);
    } else {
      merged.push(inc);
      seenIds.add(inc.id);
    }
  }

  return capTranscriptEntries(merged, keepOlderLoaded ? Infinity : MAX_TRANSCRIPT);
}

/**
 * Merges a page of SQLite-backed entries for the active thread into the live transcript without
 * duplicating messages that already arrived via SSE/status (matching by ID first, then
 * role+text+timestamp<=2s). Inserts missing active-thread messages after the last thread divider
 * so previous threads stay above the divider.
 */
export function enrichLiveTranscriptEntries(
  cur: TranscriptEntry[],
  dbEntries: TranscriptEntry[]
): TranscriptEntry[] {
  if (dbEntries.length === 0) return cur;
  if (cur.length === 0) return dbEntries;

  const dbById = new Map(dbEntries.map((e) => [e.id, e]));
  const matchedDbIds = new Set<string>();

  const enrichedExisting = cur.map((entry) => {
    if (isThreadDivider(entry)) return entry;
    let dbMatch = dbById.get(entry.id);
    if (!dbMatch) {
      dbMatch = dbEntries.find(
        (d) => !matchedDbIds.has(d.id) && isSameTranscriptEntry(entry, d)
      );
    }
    if (dbMatch) {
      matchedDbIds.add(dbMatch.id);
      return mergeTranscriptPair(entry, dbMatch);
    }
    return entry;
  });

  const missingPrefix = dbEntries.filter((e) => !matchedDbIds.has(e.id));
  if (missingPrefix.length === 0) return enrichedExisting;
  const lastDividerIdx = findLastDividerIndex(enrichedExisting);
  if (lastDividerIdx >= 0) {
    return [
      ...enrichedExisting.slice(0, lastDividerIdx + 1),
      ...missingPrefix,
      ...enrichedExisting.slice(lastDividerIdx + 1),
    ];
  }
  return [...missingPrefix, ...enrichedExisting];
}

export function useEngramCore(options: {
  onUnauthorized?: () => void;
}) {
  const { onUnauthorized } = options;
  const [demoMode, setDemoMode] = useState<boolean>(() => isInitialDemoFromUrl());
  const [token, setTokenState] = useState<string>(() => getStoredToken());
  const [authRequiredBanner, setAuthRequiredBanner] = useState(false);
  const [authFeedback, setAuthFeedback] = useState("");

  const [statusSnap, setStatusSnap] = useState<StatusSnapshot | null>(null);
  const [activeThreadId, setActiveThreadId] = useState<string | null>(null);
  const [ledPanel, setLedPanel] = useState<LedPanel | null>(null);
  const [transcript, setTranscript] = useState<TranscriptEntry[]>([]);
  const [activeTurn, setActiveTurn] = useState<ActiveTurn | null>(null);
  const [approvals, setApprovals] = useState<Approval[]>([]);
  const [userInputs, setUserInputs] = useState<UserInputRequest[]>([]);
  const [userInputsInFlight, setUserInputsInFlight] = useState<Record<string, boolean>>({});
  const [chatSending, setChatSending] = useState(false);
  const [chatError, setChatError] = useState("");
  const [tasks, setTasks] = useState<BackgroundTask[]>([]);
  const [t3Watches, setT3Watches] = useState<T3Watch[]>([]);
  const [media, setMedia] = useState<MediaState | null>(null);

  const [stale, setStale] = useState(false);
  const [activitySseConnected, setActivitySseConnected] = useState(false);
  const [activitySseDisconnectedBanner, setActivitySseDisconnectedBanner] = useState(false);

  const [approvalsInFlight, setApprovalsInFlight] = useState<Record<string, boolean>>({});
  const [approvalFeedback, setApprovalFeedback] = useState<Record<string, ApprovalFeedbackItem>>({});
  const [ledCmdStatus, setLedCmdStatus] = useState("");

  // Mutable refs for race-free async coordination
  const demoModeRef = useRef(demoMode);
  demoModeRef.current = demoMode;
  const rendererRef = useRef<EngramLedRendererInstance | null>(null);
  const ledPanelRef = useRef<LedPanel | null>(null);
  ledPanelRef.current = ledPanel;
  const activeTurnRef = useRef<ActiveTurn | null>(null);
  activeTurnRef.current = activeTurn;
  const transcriptRef = useRef<TranscriptEntry[]>([]);
  transcriptRef.current = transcript;
  const activeThreadIdRef = useRef<string | null>(null);
  const hasOlderLoadedRef = useRef(false);

  const lastSuccessAtRef = useRef(0);
  const consecutiveFailuresRef = useRef(0);
  const wasStaleRef = useRef(false);
  const activitySseSeqRef = useRef(0);
  const activitySseConnectedRef = useRef(false);
  const activitySseWasDisconnectedRef = useRef(false);
  const ledEditingUntilRef = useRef(0);
  const ledDebounceTimerRef = useRef<number | null>(null);
  const ledPendingPatchRef = useRef<LedPanelPatch>({});
  const mediaVolSeqRef = useRef(0);
  const mediaVolInFlightRef = useRef(0);
  const sseReconnectTriggerRef = useRef(0);
  const [sseEpoch, setSseEpoch] = useState(0);

  const isDemoActive = demoMode || Boolean(statusSnap?.demo_mode);

  const handleUnauthorized = useCallback(() => {
    setAuthRequiredBanner(true);
    setAuthFeedback(
      "Неверный или отсутствующий Bearer-токен. Введите токен и повторите действие."
    );
    onUnauthorized?.();
  }, [onUnauthorized]);

  const applyLedPanel = useCallback((next: LedPanel | null | undefined, force = false) => {
    if (!next) return;
    if (!force && Date.now() < ledEditingUntilRef.current) return;
    if (!force && !shouldApplyLedPanel(ledPanelRef.current, next)) return;
    ledPanelRef.current = next;
    setLedPanel(next);
    rendererRef.current?.setState(next);
  }, []);

  const applyIncomingTranscript = useCallback(
    (incoming: TranscriptEntry[], incomingThreadId?: string | null) => {
      const normalizedTid = incomingThreadId?.trim() || null;
      const prevTid = activeThreadIdRef.current;
      const threadChanged = Boolean(prevTid && normalizedTid && prevTid !== normalizedTid);
      if (normalizedTid && normalizedTid !== prevTid) {
        activeThreadIdRef.current = normalizedTid;
        setActiveThreadId(normalizedTid);
      }
      setTranscript((cur) =>
        mergeLiveTranscript(cur, incoming, {
          threadChanged,
          keepOlderLoaded: hasOlderLoadedRef.current,
        })
      );
    },
    []
  );

  const fetchStatus = useCallback(
    async (opts?: { forceActivity?: boolean }) => {
      const seqBefore = activitySseSeqRef.current;
      try {
        const res = await apiFetch<StatusSnapshot>("/api/status", {
          demoMode: demoModeRef.current,
        });
        if (!res.ok || !res.data) {
          throw new Error(res.error || "status failed");
        }
        const snap = res.data;
        lastSuccessAtRef.current = Date.now();
        consecutiveFailuresRef.current = 0;

        if (wasStaleRef.current) {
          wasStaleRef.current = false;
          setStale(false);
          ledPanelRef.current = null;
        }

        setStatusSnap(snap);
        const snapThreadId = snap.dialogue?.voice_thread_id?.trim() || null;
        const threadChanged = Boolean(
          activeThreadIdRef.current && snapThreadId && activeThreadIdRef.current !== snapThreadId
        );
        if (snapThreadId && snapThreadId !== activeThreadIdRef.current) {
          activeThreadIdRef.current = snapThreadId;
          setActiveThreadId(snapThreadId);
        }
        if (snap.admin_auth_required && !getStoredToken()) {
          setAuthRequiredBanner(true);
        }

        if (snap.station?.led_panel) {
          applyLedPanel(snap.station.led_panel);
        }

        if (snap.media) {
          setMedia((prev) => {
            if (mediaVolInFlightRef.current > 0 && prev && typeof prev.volume === "number") {
              return { ...snap.media, volume: prev.volume };
            }
            return snap.media || null;
          });
        }

        const sseAdvanced = activitySseSeqRef.current !== seqBefore;
        const shouldApplyActivity =
          opts?.forceActivity ||
          threadChanged ||
          (!sseAdvanced && (!activitySseConnectedRef.current || activitySseSeqRef.current === 0));

        if (shouldApplyActivity) {
          if (Array.isArray(snap.approvals)) setApprovals(snap.approvals);
          if (Array.isArray(snap.user_inputs)) setUserInputs(snap.user_inputs);
          if (snap.dialogue && "active_turn" in snap.dialogue) {
            setActiveTurn(snap.dialogue.active_turn ?? null);
          }
          if (Array.isArray(snap.dialogue?.transcript)) {
            setTranscript((cur) =>
              mergeLiveTranscript(cur, snap.dialogue!.transcript!, {
                threadChanged,
                keepOlderLoaded: hasOlderLoadedRef.current,
              })
            );
          }
          const nextTasks = snap.opencode?.tasks ?? snap.tasks;
          if (Array.isArray(nextTasks)) {
            setTasks(nextTasks);
          }
          if (Array.isArray(snap.t3_watches)) {
            setT3Watches(snap.t3_watches);
          }
        }
      } catch {
        consecutiveFailuresRef.current += 1;
        const now = Date.now();
        const isNowStale =
          (lastSuccessAtRef.current > 0 && now - lastSuccessAtRef.current > STALE_AFTER_MS) ||
          (lastSuccessAtRef.current === 0 && consecutiveFailuresRef.current >= 3);
        if (isNowStale) {
          wasStaleRef.current = true;
          setStale(true);
        }
      }
    },
    [applyLedPanel]
  );

  // /api/status dynamic polling (2s when SSE down, 9s when SSE up)
  useEffect(() => {
    void fetchStatus({ forceActivity: true });
    const intervalMs = activitySseConnected ? SLOW_POLL_MS : POLL_MS;
    const id = window.setInterval(() => {
      void fetchStatus();
    }, intervalMs);
    return () => window.clearInterval(id);
  }, [fetchStatus, activitySseConnected, demoMode, sseEpoch]);

  // /api/activity/stream SSE
  useEffect(() => {
    let closed = false;
    let es: EventSource | null = null;
    let backoff = 1000;
    let timer: number | null = null;

    const connect = () => {
      if (closed) return;
      es = new EventSource(buildApiUrl("/api/activity/stream", demoModeRef.current));

      es.onopen = () => {
        backoff = 1000;
        activitySseConnectedRef.current = true;
        setActivitySseConnected(true);
        setActivitySseDisconnectedBanner(false);
        if (activitySseWasDisconnectedRef.current) {
          activitySseWasDisconnectedRef.current = false;
          void fetchStatus({ forceActivity: true });
        }
      };

      es.addEventListener("snapshot", (ev) => {
        activitySseSeqRef.current += 1;
        backoff = 1000;
        try {
          const data = JSON.parse((ev as MessageEvent).data);
          if (data.dialogue) {
            if ("active_turn" in data.dialogue) {
              setActiveTurn(data.dialogue.active_turn ?? null);
            }
            if (Array.isArray(data.dialogue.transcript)) {
              applyIncomingTranscript(
                data.dialogue.transcript,
                data.dialogue.voice_thread_id
              );
            }
          }
          if (Array.isArray(data.approvals)) setApprovals(data.approvals);
          if (Array.isArray(data.user_inputs)) setUserInputs(data.user_inputs);
          if (Array.isArray(data.tasks)) setTasks(data.tasks);
          if (Array.isArray(data.t3_watches)) setT3Watches(data.t3_watches);
        } catch {
          // ignore malformed payload
        }
      });

      es.addEventListener("active_turn", (ev) => {
        activitySseSeqRef.current += 1;
        backoff = 1000;
        try {
          const nextTurn = JSON.parse((ev as MessageEvent).data) as ActiveTurn | null;
          const prevTurn = activeTurnRef.current;
          if (prevTurn && !nextTurn && prevTurn.partial_reply?.trim()) {
            const alreadyFinalized = transcriptRef.current.some(
              (item) =>
                item.role === "assistant" &&
                ((prevTurn.turn_id && item.turn_id === prevTurn.turn_id) ||
                  item.text.trim() === prevTurn.partial_reply!.trim())
            );
            if (!alreadyFinalized) {
              const interruptedEntry: TranscriptEntry = {
                id: `interrupted-${prevTurn.turn_id || Date.now()}`,
                role: "assistant",
                text: prevTurn.partial_reply,
                timestamp: new Date().toISOString(),
                turn_id: prevTurn.turn_id,
                interrupted: true,
                thinking: prevTurn.steps,
                reasoning_summary: prevTurn.reasoning_text,
              };
              setTranscript((cur) =>
                upsertTranscriptEntry(
                  cur,
                  interruptedEntry,
                  hasOlderLoadedRef.current ? Infinity : MAX_TRANSCRIPT
                )
              );
            }
          }
          setActiveTurn(nextTurn);
        } catch {
          // ignore
        }
      });

      es.addEventListener("transcript_append", (ev) => {
        activitySseSeqRef.current += 1;
        backoff = 1000;
        try {
          const entry = JSON.parse((ev as MessageEvent).data) as TranscriptEntry;
          setTranscript((cur) =>
            upsertTranscriptEntry(
              cur,
              entry,
              hasOlderLoadedRef.current ? Infinity : MAX_TRANSCRIPT
            )
          );
          if (entry.role === "assistant") {
            const curTurn = activeTurnRef.current;
            if (
              curTurn &&
              ((entry.turn_id && curTurn.turn_id === entry.turn_id) ||
                Boolean(curTurn.partial_reply?.trim()))
            ) {
              setActiveTurn(null);
            }
          }
        } catch {
          // ignore
        }
      });

      es.addEventListener("tasks", (ev) => {
        activitySseSeqRef.current += 1;
        backoff = 1000;
        try {
          const list = JSON.parse((ev as MessageEvent).data);
          if (Array.isArray(list)) setTasks(list);
        } catch {
          // ignore
        }
      });

      es.addEventListener("t3_watches", (ev) => {
        activitySseSeqRef.current += 1;
        backoff = 1000;
        try {
          const list = JSON.parse((ev as MessageEvent).data);
          if (Array.isArray(list)) setT3Watches(list);
        } catch {
          // ignore
        }
      });

      es.addEventListener("approvals", (ev) => {
        activitySseSeqRef.current += 1;
        backoff = 1000;
        try {
          const list = JSON.parse((ev as MessageEvent).data);
          if (Array.isArray(list)) setApprovals(list);
        } catch {
          // ignore
        }
      });

      es.addEventListener("user_inputs", (ev) => {
        activitySseSeqRef.current += 1;
        backoff = 1000;
        try {
          const list = JSON.parse((ev as MessageEvent).data);
          if (Array.isArray(list)) setUserInputs(list);
        } catch {
          // ignore
        }
      });

      es.addEventListener("resync", () => {
        activitySseSeqRef.current += 1;
        void fetchStatus({ forceActivity: true });
      });

      es.onerror = () => {
        es?.close();
        es = null;
        activitySseConnectedRef.current = false;
        activitySseWasDisconnectedRef.current = true;
        setActivitySseConnected(false);
        setActivitySseDisconnectedBanner(true);
        if (!closed) {
          timer = window.setTimeout(connect, backoff);
          backoff = Math.min(16000, backoff * 2);
        }
      };
    };

    connect();
    return () => {
      closed = true;
      if (timer !== null) window.clearTimeout(timer);
      es?.close();
    };
  }, [demoMode, sseEpoch, fetchStatus, applyIncomingTranscript]);

  // /api/led/stream SSE (pauses when tab hidden)
  useEffect(() => {
    let closed = false;
    let es: EventSource | null = null;
    let backoff = 1000;
    let timer: number | null = null;

    const disconnect = () => {
      if (timer !== null) {
        window.clearTimeout(timer);
        timer = null;
      }
      es?.close();
      es = null;
      rendererRef.current?.clearLiveFrame();
    };

    const connect = () => {
      if (closed || document.hidden) return;
      disconnect();
      es = new EventSource(buildApiUrl("/api/led/stream", demoModeRef.current));

      es.addEventListener("led_state", (ev) => {
        backoff = 1000;
        try {
          const panel = JSON.parse((ev as MessageEvent).data) as LedPanel;
          applyLedPanel(panel);
        } catch {
          // ignore
        }
      });

      es.addEventListener("led_live", (ev) => {
        backoff = 1000;
        try {
          const data = JSON.parse((ev as MessageEvent).data);
          rendererRef.current?.setLiveActive(Boolean(data?.active));
        } catch {
          // ignore
        }
      });

      es.addEventListener("led_frame", (ev) => {
        backoff = 1000;
        try {
          const raw = (ev as MessageEvent).data as string;
          const bin = atob(raw);
          if (bin.length === 264) {
            const bytes = new Uint8Array(264);
            for (let i = 0; i < 264; i++) bytes[i] = bin.charCodeAt(i);
            rendererRef.current?.setLiveFrame(bytes);
          }
        } catch {
          // ignore
        }
      });

      es.onerror = () => {
        es?.close();
        es = null;
        rendererRef.current?.setLiveActive(false);
        if (!closed && !document.hidden) {
          timer = window.setTimeout(connect, backoff);
          backoff = Math.min(16000, backoff * 2);
        }
      };
    };

    const onVisibility = () => {
      if (document.hidden) {
        disconnect();
      } else {
        void fetchStatus();
        connect();
      }
    };

    connect();
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      closed = true;
      document.removeEventListener("visibilitychange", onVisibility);
      disconnect();
    };
  }, [demoMode, sseEpoch, applyLedPanel, fetchStatus]);

  // Expire approval confirmed feedback after 6s
  useEffect(() => {
    const id = window.setInterval(() => {
      const now = Date.now();
      setApprovalFeedback((prev) => {
        let changed = false;
        const next: Record<string, ApprovalFeedbackItem> = {};
        for (const [k, v] of Object.entries(prev)) {
          if (v.expiresAt > now) {
            next[k] = v;
          } else {
            changed = true;
          }
        }
        return changed ? next : prev;
      });
    }, 1000);
    return () => window.clearInterval(id);
  }, []);

  const toggleDemoMode = useCallback(() => {
    const next = !demoModeRef.current;
    demoModeRef.current = next;
    setDemoMode(next);
    syncDemoToUrl(next);
    ledPanelRef.current = null;
    setLedPanel(null);
    setStatusSnap(null);
    activeThreadIdRef.current = null;
    setActiveThreadId(null);
    hasOlderLoadedRef.current = false;
    setTranscript([]);
    consecutiveFailuresRef.current = 0;
    wasStaleRef.current = false;
    setStale(false);
    setApprovalFeedback({});
    sseReconnectTriggerRef.current += 1;
    setSseEpoch(sseReconnectTriggerRef.current);
  }, []);

  const saveToken = useCallback(
    (nextToken: string) => {
      setStoredToken(nextToken);
      setTokenState(nextToken.trim());
      setAuthRequiredBanner(false);
      setAuthFeedback(nextToken.trim() ? "Токен сохранён в текущей сессии." : "Токен очищен.");
      void fetchStatus({ forceActivity: true });
    },
    [fetchStatus]
  );

  const sendMediaControl = useCallback(
    async (
      payload:
        | { action: "previous" | "next" | "pause" | "resume" }
        | { action: "volume"; volume: number }
    ) => {
      if (isDemoActive) return;
      const isVol = payload.action === "volume";
      let seq = 0;
      if (isVol) {
        seq = ++mediaVolSeqRef.current;
        mediaVolInFlightRef.current += 1;
        setMedia((prev) => (prev ? { ...prev, volume: payload.volume } : prev));
      }
      try {
        const res = await apiFetch<{ ok?: boolean; media?: MediaState }>("/api/media/control", {
          method: "POST",
          body: payload,
          demoMode: demoModeRef.current,
          onUnauthorized: handleUnauthorized,
        });
        if (res.ok && res.data?.media) {
          if (!isVol || seq === mediaVolSeqRef.current) {
            setMedia(res.data.media);
          }
        }
      } finally {
        if (isVol) {
          mediaVolInFlightRef.current = Math.max(0, mediaVolInFlightRef.current - 1);
        }
      }
    },
    [isDemoActive, handleUnauthorized]
  );

  const resolveApproval = useCallback(
    async (approvalId: string, approved: boolean, withResolvedBy = false) => {
      if (isDemoActive) {
        setApprovalFeedback((prev) => ({
          ...prev,
          [approvalId]: {
            kind: "confirmed",
            text: approved ? "Demo: действие подтверждено" : "Demo: действие отклонено",
            expiresAt: Date.now() + 4000,
          },
        }));
        return;
      }
      setApprovalsInFlight((prev) => ({ ...prev, [approvalId]: true }));
      try {
        const action = approved ? "approve" : "deny";
        const res = await apiFetch<{
          ok?: boolean;
          status?: string;
          resolved_by?: string;
          error?: string;
        }>(`/api/approvals/${encodeURIComponent(approvalId)}/${action}`, {
          method: "POST",
          body: withResolvedBy ? { resolved_by: "web_admin" } : undefined,
          onUnauthorized: handleUnauthorized,
        });
        if (res.ok && res.data?.ok !== false) {
          const label = res.data?.status || (approved ? "approved" : "denied");
          const by = res.data?.resolved_by ? ` · ${res.data.resolved_by}` : "";
          setApprovalFeedback((prev) => ({
            ...prev,
            [approvalId]: {
              kind: "confirmed",
              text: `Подтверждено сервером: ${label}${by}`,
              expiresAt: Date.now() + 6000,
            },
          }));
          void fetchStatus({ forceActivity: true });
        } else {
          setApprovalFeedback((prev) => ({
            ...prev,
            [approvalId]: {
              kind: "error",
              text: res.error || "Ошибка подтверждения",
              expiresAt: Date.now() + 8000,
            },
          }));
        }
      } finally {
        setApprovalsInFlight((prev) => {
          const copy = { ...prev };
          delete copy[approvalId];
          return copy;
        });
      }
    },
    [isDemoActive, handleUnauthorized, fetchStatus]
  );

  const sendLedPatch = useCallback(
    (patch: LedPanelPatch, debounce = false) => {
      if (isDemoActive) return;
      ledEditingUntilRef.current = Date.now() + 900;
      const { vars, ...panelFields } = patch;
      if (Object.keys(panelFields).length > 0) {
        setLedPanel((prev) => (prev ? { ...prev, ...panelFields } : prev));
        rendererRef.current?.setState(panelFields);
      }
      if (vars) {
        const targetEffect = patch.effect || ledPanelRef.current?.effect || "None";
        window.EngramLedRenderer?.setActiveEffectVars?.(targetEffect, vars);
      }

      const flush = async (body: LedPanelPatch) => {
        setLedCmdStatus("Отправка…");
        const res = await apiFetch<{ ok?: boolean; led_panel?: LedPanel; error?: string }>(
          "/api/station/led",
          {
            method: "POST",
            body,
            demoMode: demoModeRef.current,
            onUnauthorized: handleUnauthorized,
          }
        );
        if (res.ok && res.data?.ok !== false) {
          setLedCmdStatus("Сохранено");
          if (res.data?.led_panel) {
            applyLedPanel(res.data.led_panel, true);
          }
        } else {
          setLedCmdStatus(res.error || "Ошибка LED");
        }
      };

      const mergePatches = (prev: LedPanelPatch, next: LedPanelPatch): LedPanelPatch => {
        const merged: LedPanelPatch = { ...prev, ...next };
        if (prev.vars || next.vars) {
          merged.vars = { ...(prev.vars || {}), ...(next.vars || {}) };
        }
        return merged;
      };

      if (!debounce) {
        if (ledDebounceTimerRef.current !== null) {
          window.clearTimeout(ledDebounceTimerRef.current);
          ledDebounceTimerRef.current = null;
        }
        const merged = mergePatches(ledPendingPatchRef.current, patch);
        ledPendingPatchRef.current = {};
        void flush(merged);
      } else {
        ledPendingPatchRef.current = mergePatches(ledPendingPatchRef.current, patch);
        if (ledDebounceTimerRef.current !== null) {
          window.clearTimeout(ledDebounceTimerRef.current);
        }
        ledDebounceTimerRef.current = window.setTimeout(() => {
          ledDebounceTimerRef.current = null;
          const merged = { ...ledPendingPatchRef.current };
          ledPendingPatchRef.current = {};
          void flush(merged);
        }, 140);
      }
    },
    [isDemoActive, handleUnauthorized, applyLedPanel]
  );

  const fetchLedCatalog = useCallback(
    async (includeSource = true): Promise<ApiResult<LedCatalogResponse>> => {
      const qs = includeSource ? "include_source=true" : "include_source=false";
      const res = await apiFetch<LedCatalogResponse>(`/api/station/led/catalog?${qs}`, {
        demoMode: demoModeRef.current,
        onUnauthorized: handleUnauthorized,
      });
      if (res.ok && res.data) {
        if (Array.isArray(res.data.effects) && res.data.effects.length > 0) {
          window.EngramLedRenderer?.registerCatalogEffects?.(res.data.effects);
        }
        if (res.data.led_panel) {
          applyLedPanel(res.data.led_panel);
        }
      }
      return res;
    },
    [handleUnauthorized, applyLedPanel]
  );

  const updateLedEffectVars = useCallback(
    async (
      effectId: string,
      vars: LedEffectVars
    ): Promise<ApiResult<LedEffectVarsResponse>> => {
      if (isDemoActive) {
        return {
          ok: false,
          status: 409,
          unauthorized: false,
          data: null,
          error: "demo_mode",
        };
      }
      window.EngramLedRenderer?.setActiveEffectVars?.(effectId, vars);
      setLedCmdStatus("Отправка…");
      const res = await apiFetch<LedEffectVarsResponse>(
        `/api/station/led/effects/${encodeURIComponent(effectId)}/vars`,
        {
          method: "PUT",
          body: vars,
          demoMode: demoModeRef.current,
          onUnauthorized: handleUnauthorized,
        }
      );
      if (res.ok && res.data?.ok !== false) {
        setLedCmdStatus("Сохранено");
        if (res.data?.vars) {
          window.EngramLedRenderer?.setActiveEffectVars?.(effectId, res.data.vars);
        }
      } else {
        setLedCmdStatus(res.error || "Ошибка LED");
      }
      return res;
    },
    [isDemoActive, handleUnauthorized]
  );

  const resetLedEffectVars = useCallback(
    async (effectId: string): Promise<ApiResult<LedEffectVarsResponse>> => {
      if (isDemoActive) {
        return {
          ok: false,
          status: 409,
          unauthorized: false,
          data: null,
          error: "demo_mode",
        };
      }
      setLedCmdStatus("Сброс…");
      const res = await apiFetch<LedEffectVarsResponse>(
        `/api/station/led/effects/${encodeURIComponent(effectId)}/vars`,
        {
          method: "DELETE",
          demoMode: demoModeRef.current,
          onUnauthorized: handleUnauthorized,
        }
      );
      if (res.ok && res.data?.ok !== false) {
        setLedCmdStatus("Настройки сброшены");
        if (res.data?.vars) {
          window.EngramLedRenderer?.setActiveEffectVars?.(effectId, res.data.vars);
        }
      } else {
        setLedCmdStatus(res.error || "Ошибка LED");
      }
      return res;
    },
    [isDemoActive, handleUnauthorized]
  );

  const saveLedEffectSource = useCallback(
    async (
      effectId: string,
      source: string
    ): Promise<ApiResult<LedEffectSaveResponse>> => {
      if (isDemoActive) {
        return {
          ok: false,
          status: 409,
          unauthorized: false,
          data: null,
          error: "demo_mode",
        };
      }
      setLedCmdStatus("Сохранение скрипта…");
      const res = await apiFetch<LedEffectSaveResponse>(
        `/api/station/led/effects/${encodeURIComponent(effectId)}`,
        {
          method: "PUT",
          body: { source },
          demoMode: demoModeRef.current,
          onUnauthorized: handleUnauthorized,
        }
      );
      if (res.ok && res.data?.ok !== false) {
        setLedCmdStatus("Эффект сохранён");
        if (res.data?.effect) {
          window.EngramLedRenderer?.registerCatalogEffects?.(res.data.effect);
        }
        if (res.data?.led_panel) {
          applyLedPanel(res.data.led_panel, true);
        }
      } else {
        setLedCmdStatus(res.error || "Ошибка сохранения скрипта");
      }
      return res;
    },
    [isDemoActive, handleUnauthorized, applyLedPanel]
  );

  const deleteLedEffect = useCallback(
    async (effectId: string): Promise<ApiResult<LedEffectDeleteResponse>> => {
      if (isDemoActive) {
        return {
          ok: false,
          status: 409,
          unauthorized: false,
          data: null,
          error: "demo_mode",
        };
      }
      setLedCmdStatus("Удаление эффекта…");
      const res = await apiFetch<LedEffectDeleteResponse>(
        `/api/station/led/effects/${encodeURIComponent(effectId)}`,
        {
          method: "DELETE",
          demoMode: demoModeRef.current,
          onUnauthorized: handleUnauthorized,
        }
      );
      if (res.ok && res.data?.ok !== false) {
        setLedCmdStatus("Эффект удалён");
        window.EngramLedRenderer?.unregisterCatalogEffect?.(effectId);
        if (res.data?.led_panel) {
          applyLedPanel(res.data.led_panel, true);
        }
      } else {
        setLedCmdStatus(res.error || "Ошибка удаления эффекта");
      }
      return res;
    },
    [isDemoActive, handleUnauthorized, applyLedPanel]
  );

  const sendChatMessage = useCallback(
    async (text: string, speak = false): Promise<boolean> => {
      const cleaned = text.trim();
      if (!cleaned) return false;
      setChatError("");

      if (isDemoActive) {
        const nowIso = new Date().toISOString();
        setTranscript((cur) =>
          upsertTranscriptEntry(cur, {
            id: `demo-user-${Date.now()}`,
            role: "user",
            text: cleaned,
            timestamp: nowIso,
          })
        );
        window.setTimeout(() => {
          setTranscript((cur) =>
            upsertTranscriptEntry(cur, {
              id: `demo-assistant-${Date.now()}`,
              role: "assistant",
              text: `Demo-ответ на «${cleaned}». Выберите, как продолжить:`,
              timestamp: new Date().toISOString(),
              choices: {
                question: "Какой вариант подходит?",
                allow_custom: true,
                options: [
                  { label: "Краткая сводка", description: "Только главные пункты" },
                  { label: "Подробный разбор", description: "С деталями и шагами" },
                ],
              },
            })
          );
        }, 350);
        return true;
      }

      setChatSending(true);
      try {
        const res = await apiFetch<{ ok?: boolean; error?: string }>("/api/dialogue/send", {
          method: "POST",
          body: { text: cleaned, speak },
          demoMode: demoModeRef.current,
          onUnauthorized: handleUnauthorized,
        });
        if (!res.ok || res.data?.ok === false) {
          setChatError(res.error || res.data?.error || "Не удалось отправить сообщение");
          return false;
        }
        return true;
      } finally {
        setChatSending(false);
      }
    },
    [isDemoActive, handleUnauthorized]
  );

  const respondUserInput = useCallback(
    async (requestId: string, answers: Record<string, string[]>): Promise<boolean> => {
      if (isDemoActive) return false;
      setUserInputsInFlight((prev) => ({ ...prev, [requestId]: true }));
      try {
        const res = await apiFetch<{ ok?: boolean; error?: string }>(
          `/api/dialogue/input/${encodeURIComponent(requestId)}/respond`,
          {
            method: "POST",
            body: { answers },
            demoMode: demoModeRef.current,
            onUnauthorized: handleUnauthorized,
          }
        );
        if (res.ok && res.data?.ok !== false) {
          void fetchStatus({ forceActivity: true });
          return true;
        }
        setChatError(res.error || res.data?.error || "Не удалось отправить выбор");
        return false;
      } finally {
        setUserInputsInFlight((prev) => {
          const copy = { ...prev };
          delete copy[requestId];
          return copy;
        });
      }
    },
    [isDemoActive, handleUnauthorized, fetchStatus]
  );

  const prependOlderTranscript = useCallback((older: TranscriptEntry[]) => {
    if (older.length === 0) return;
    hasOlderLoadedRef.current = true;
    setTranscript((cur) => {
      const existingById = new Map(cur.map((e) => [e.id, e]));
      const prefix: TranscriptEntry[] = [];
      const seen = new Set<string>();
      for (const item of older) {
        if (seen.has(item.id)) continue;
        seen.add(item.id);
        const existing = existingById.get(item.id);
        if (!existing) {
          prefix.push(item);
        }
      }
      const updatedCur = cur.map((item) => {
        const match = older.find((o) => o.id === item.id);
        return match ? mergeTranscriptPair(item, match) : item;
      });
      const lastDividerIdx = findLastDividerIndex(updatedCur);
      if (lastDividerIdx >= 0) {
        return [
          ...updatedCur.slice(0, lastDividerIdx + 1),
          ...prefix,
          ...updatedCur.slice(lastDividerIdx + 1),
        ];
      }
      return [...prefix, ...updatedCur];
    });
  }, []);

  const enrichLiveTranscript = useCallback((dbEntries: TranscriptEntry[]) => {
    if (dbEntries.length === 0) return;
    setTranscript((cur) => enrichLiveTranscriptEntries(cur, dbEntries));
  }, []);

  const resetDialogue = useCallback(
    async (clearHandoff = true): Promise<{ ok: boolean; threadId?: string; error?: string }> => {
      if (isDemoActive) {
        setTranscript((cur) =>
          upsertTranscriptEntry(
            cur,
            {
              id: `divider-demo-${Date.now()}`,
              role: "system",
              kind: "thread_divider",
              text: THREAD_DIVIDER_LABEL,
              timestamp: new Date().toISOString(),
            },
            hasOlderLoadedRef.current ? Infinity : MAX_TRANSCRIPT
          )
        );
        setActiveTurn(null);
        return { ok: true };
      }
      const res = await resetDialogueThread({
        clearHandoff,
        demoMode: demoModeRef.current,
        onUnauthorized: handleUnauthorized,
      });
      if (!res.ok || !res.data?.ok) {
        const err = res.error || res.data?.error || "Не удалось начать новый диалог";
        setChatError(err);
        return { ok: false, error: err };
      }
      const nextTid = res.data.thread_id || null;
      activeThreadIdRef.current = nextTid;
      setActiveThreadId(nextTid);
      const dividerTs =
        typeof res.data.created_at_ms === "number"
          ? new Date(res.data.created_at_ms).toISOString()
          : new Date().toISOString();
      setTranscript((cur) =>
        upsertTranscriptEntry(
          cur,
          {
            id: nextTid ? `divider-${nextTid}` : `divider-${Date.now()}`,
            role: "system",
            kind: "thread_divider",
            text: THREAD_DIVIDER_LABEL,
            timestamp: dividerTs,
          },
          hasOlderLoadedRef.current ? Infinity : MAX_TRANSCRIPT
        )
      );
      setActiveTurn(null);
      setChatError("");
      void fetchStatus({ forceActivity: true });
      return { ok: true, threadId: nextTid ?? undefined };
    },
    [isDemoActive, handleUnauthorized, fetchStatus]
  );

  const interruptDialogue = useCallback(async (): Promise<{
    ok: boolean;
    interrupted?: boolean;
    error?: string;
  }> => {
    if (isDemoActive) {
      setActiveTurn(null);
      return { ok: true, interrupted: false };
    }
    const res = await interruptDialogueTurn({
      demoMode: demoModeRef.current,
      onUnauthorized: handleUnauthorized,
    });
    if (!res.ok || res.data?.ok === false) {
      const err = res.error || res.data?.error || "Не удалось остановить ответ";
      setChatError(err);
      return { ok: false, error: err };
    }
    setActiveTurn(null);
    setChatError("");
    void fetchStatus({ forceActivity: true });
    return { ok: true, interrupted: Boolean(res.data?.interrupted) };
  }, [isDemoActive, handleUnauthorized, fetchStatus]);

  const registerRenderer = useCallback((instance: EngramLedRendererInstance | null) => {
    rendererRef.current = instance;
    if (instance && ledPanelRef.current) {
      instance.setState(ledPanelRef.current);
    }
  }, []);

  return {
    demoMode,
    isDemoActive,
    toggleDemoMode,
    token,
    saveToken,
    authRequiredBanner,
    authFeedback,
    handleUnauthorized,
    statusSnap,
    activeThreadId,
    ledPanel,
    transcript,
    activeTurn,
    approvals,
    userInputs,
    userInputsInFlight,
    chatSending,
    chatError,
    tasks,
    t3Watches,
    media,
    stale,
    activitySseConnected,
    activitySseDisconnectedBanner,
    approvalsInFlight,
    approvalFeedback,
    ledCmdStatus,
    fetchStatus,
    sendMediaControl,
    resolveApproval,
    sendChatMessage,
    respondUserInput,
    sendLedPatch,
    fetchLedCatalog,
    updateLedEffectVars,
    resetLedEffectVars,
    saveLedEffectSource,
    deleteLedEffect,
    prependOlderTranscript,
    enrichLiveTranscript,
    resetDialogue,
    interruptDialogue,
    registerRenderer,
    rendererRef,
  };
}
