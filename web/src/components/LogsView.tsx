import React, { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Badge, Button, Card, Input, Screen, Segmented, Switch } from "@/andeus";
import { buildApiUrl, buildRequestHeaders } from "@/lib/api";
import {
  MAX_CLIENT_LOG_ENTRIES,
  appendLogEntry,
  compactLogTarget,
  filterLogEntries,
  formatLogTimestamp,
  formatLogsAsText,
  parseSseBuffer,
} from "@/lib/logs";
import type {
  LogEntry,
  LogLevelFilter,
  LogSnapshotPayload,
} from "@/types/engram";

type LogSource = "core" | "opencode";

type StreamStatus =
  | "connecting"
  | "live"
  | "demo"
  | "paused"
  | "reconnecting"
  | "unauthorized"
  | "error";

const LEVEL_STYLES: Record<string, { color: string; bg: string }> = {
  ERROR: { color: "#ff7b72", bg: "rgba(255, 123, 114, 0.14)" },
  WARN: { color: "#ff9b42", bg: "rgba(255, 155, 66, 0.14)" },
  INFO: { color: "#7ce38b", bg: "rgba(124, 227, 139, 0.12)" },
  DEBUG: { color: "#9ecbff", bg: "rgba(158, 203, 255, 0.11)" },
  TRACE: { color: "#9c968c", bg: "rgba(156, 150, 140, 0.12)" },
};

function renderHighlighted(text: string, query: string): React.ReactNode {
  const needle = query.trim();
  if (!needle) return text;
  const lowerText = text.toLowerCase();
  const lowerNeedle = needle.toLowerCase();
  const parts: React.ReactNode[] = [];
  let cursor = 0;
  let matchIdx = lowerText.indexOf(lowerNeedle, cursor);
  let key = 0;

  while (matchIdx !== -1) {
    if (matchIdx > cursor) {
      parts.push(text.slice(cursor, matchIdx));
    }
    parts.push(
      <mark
        key={key++}
        className="rounded-[2px] bg-[rgba(255,143,92,0.32)] px-0.5 text-[#fff5ee]"
      >
        {text.slice(matchIdx, matchIdx + needle.length)}
      </mark>
    );
    cursor = matchIdx + needle.length;
    matchIdx = lowerText.indexOf(lowerNeedle, cursor);
  }
  if (cursor < text.length) {
    parts.push(text.slice(cursor));
  }
  return parts.length > 0 ? parts : text;
}

export function LogsView({
  demoMode,
  isDemoActive,
  token,
  onUnauthorized,
}: {
  demoMode: boolean;
  isDemoActive: boolean;
  token: string;
  onUnauthorized: () => void;
}) {
  const [logSource, setLogSource] = useState<LogSource>("core");
  const [entries, setEntries] = useState<LogEntry[]>([]);
  const [streamStatus, setStreamStatus] = useState<StreamStatus>("connecting");
  const [serverLogLevel, setServerLogLevel] = useState<string>("");
  const [serverCapacity, setServerCapacity] = useState<number>(MAX_CLIENT_LOG_ENTRIES);
  const [laggedCount, setLaggedCount] = useState(0);
  const [streamError, setStreamError] = useState("");
  const [reconnectSeq, setReconnectSeq] = useState(0);

  const [levelFilter, setLevelFilter] = useState<LogLevelFilter>("all");
  const [searchQuery, setSearchQuery] = useState("");
  const [paused, setPaused] = useState(false);
  const [pendingWhilePaused, setPendingWhilePaused] = useState<LogEntry[]>([]);
  const [autoScroll, setAutoScroll] = useState(true);
  const [wrapLines, setWrapLines] = useState(true);
  const [copyFeedback, setCopyFeedback] = useState("");

  const pausedRef = useRef(paused);
  pausedRef.current = paused;
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const copyTimerRef = useRef<number | null>(null);

  useEffect(() => {
    return () => {
      if (copyTimerRef.current !== null) {
        window.clearTimeout(copyTimerRef.current);
      }
    };
  }, []);

  // Stream /api/logs/stream over fetch() so Bearer token stays in Authorization header
  useEffect(() => {
    let closed = false;
    let backoffMs = 1000;
    let retryTimer: number | null = null;
    let activeAbort: AbortController | null = null;

    const connect = async () => {
      if (closed) return;
      activeAbort?.abort();
      const ctrl = new AbortController();
      activeAbort = ctrl;
      setStreamError("");
      setStreamStatus((prev) =>
        prev === "live" || prev === "reconnecting" ? "reconnecting" : "connecting"
      );

      try {
        const url = buildApiUrl(`/api/logs/stream?source=${logSource}&limit=500`, demoMode);
        const res = await fetch(url, {
          method: "GET",
          headers: buildRequestHeaders({ Accept: "text/event-stream" }, token),
          signal: ctrl.signal,
        });

        if (res.status === 401) {
          setStreamStatus("unauthorized");
          setStreamError(
            "Требуется Bearer-токен оператора (вкладка «Сервисы и Аккаунт»)."
          );
          onUnauthorized();
          return;
        }

        if (!res.ok || !res.body) {
          throw new Error(`HTTP ${res.status}`);
        }

        backoffMs = 1000;
        setStreamStatus(isDemoActive ? "demo" : "live");

        const reader = res.body.getReader();
        const decoder = new TextDecoder();
        let sseBuf = "";

        while (!closed) {
          const { value, done } = await reader.read();
          if (done) break;
          sseBuf += decoder.decode(value, { stream: true });
          const parsed = parseSseBuffer(sseBuf);
          sseBuf = parsed.rest;

          for (const ev of parsed.events) {
            if (ev.event === "snapshot") {
              try {
                const payload = JSON.parse(ev.data) as LogSnapshotPayload;
                if (payload.log_level) setServerLogLevel(payload.log_level);
                if (typeof payload.capacity === "number") {
                  setServerCapacity(payload.capacity);
                }
                if (Array.isArray(payload.entries)) {
                  setEntries(payload.entries.slice(-MAX_CLIENT_LOG_ENTRIES));
                  setPendingWhilePaused([]);
                  setLaggedCount(0);
                }
              } catch {
                // ignore malformed snapshot
              }
            } else if (ev.event === "log") {
              try {
                const item = JSON.parse(ev.data) as LogEntry;
                if (pausedRef.current) {
                  setPendingWhilePaused((cur) =>
                    appendLogEntry(cur, item, MAX_CLIENT_LOG_ENTRIES)
                  );
                } else {
                  setEntries((cur) =>
                    appendLogEntry(cur, item, MAX_CLIENT_LOG_ENTRIES)
                  );
                }
              } catch {
                // ignore malformed event
              }
            } else if (ev.event === "lagged") {
              try {
                const info = JSON.parse(ev.data) as { skipped?: number };
                if (typeof info.skipped === "number") {
                  setLaggedCount((c) => c + info.skipped!);
                }
              } catch {
                // ignore
              }
            }
          }
        }

        if (!closed && !ctrl.signal.aborted) {
          setStreamStatus("reconnecting");
          retryTimer = window.setTimeout(() => void connect(), backoffMs);
          backoffMs = Math.min(10000, backoffMs * 2);
        }
      } catch (err) {
        if (closed || ctrl.signal.aborted) return;
        const message = err instanceof Error ? err.message : "Поток логов недоступен";
        setStreamError(message);
        setStreamStatus("reconnecting");
        retryTimer = window.setTimeout(() => void connect(), backoffMs);
        backoffMs = Math.min(10000, backoffMs * 2);
      }
    };

    void connect();

    return () => {
      closed = true;
      if (retryTimer !== null) window.clearTimeout(retryTimer);
      activeAbort?.abort();
    };
  }, [demoMode, isDemoActive, token, onUnauthorized, reconnectSeq, logSource]);

  const filteredEntries = useMemo(
    () => filterLogEntries(entries, { minLevel: levelFilter, query: searchQuery }),
    [entries, levelFilter, searchQuery]
  );

  // Auto-scroll to bottom when new entries arrive
  useEffect(() => {
    if (!autoScroll || paused) return;
    const el = scrollRef.current;
    if (!el) return;
    el.scrollTop = el.scrollHeight;
  }, [filteredEntries, autoScroll, paused]);

  const handleScroll = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
    if (distanceFromBottom > 48 && autoScroll) {
      setAutoScroll(false);
    } else if (distanceFromBottom <= 16 && !autoScroll) {
      setAutoScroll(true);
    }
  }, [autoScroll]);

  const scrollToBottom = useCallback(() => {
    setAutoScroll(true);
    const el = scrollRef.current;
    if (el) {
      el.scrollTop = el.scrollHeight;
    }
  }, []);

  const togglePause = useCallback(() => {
    setPaused((wasPaused) => {
      if (wasPaused) {
        setPendingWhilePaused((queued) => {
          if (queued.length > 0) {
            setEntries((cur) => {
              let merged = cur;
              for (const item of queued) {
                merged = appendLogEntry(merged, item, MAX_CLIENT_LOG_ENTRIES);
              }
              return merged;
            });
          }
          return [];
        });
      }
      return !wasPaused;
    });
  }, []);

  const handleSourceChange = useCallback(
    (next: LogSource) => {
      if (next === logSource) return;
      setEntries([]);
      setPendingWhilePaused([]);
      setLaggedCount(0);
      setStreamError("");
      setPaused(false);
      setStreamStatus("connecting");
      setLogSource(next);
    },
    [logSource]
  );

  const handleClearLocal = useCallback(() => {
    setEntries([]);
    setPendingWhilePaused([]);
    setLaggedCount(0);
  }, []);

  const handleReload = useCallback(() => {
    setPaused(false);
    setPendingWhilePaused([]);
    setLaggedCount(0);
    setReconnectSeq((n) => n + 1);
  }, []);

  const handleCopy = useCallback(async () => {
    const text = formatLogsAsText(filteredEntries);
    if (!text) return;
    try {
      await navigator.clipboard.writeText(text);
      setCopyFeedback(`Скопировано (${filteredEntries.length})`);
    } catch {
      setCopyFeedback("Не удалось скопировать");
    }
    if (copyTimerRef.current !== null) window.clearTimeout(copyTimerRef.current);
    copyTimerRef.current = window.setTimeout(() => setCopyFeedback(""), 2200);
  }, [filteredEntries]);

  const handleDownload = useCallback(() => {
    const text = formatLogsAsText(filteredEntries);
    if (!text) return;
    const stamp = new Date().toISOString().replace(/[:.]/g, "-").slice(0, 19);
    const blob = new Blob([text + "\n"], { type: "text/plain;charset=utf-8" });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = `engram-${logSource}-${stamp}.log`;
    document.body.appendChild(a);
    a.click();
    a.remove();
    URL.revokeObjectURL(url);
  }, [filteredEntries, logSource]);

  const statusBadge = useMemo(() => {
    if (streamStatus === "unauthorized") {
      return { tone: "negative" as const, label: "Нет доступа" };
    }
    if (paused) {
      return {
        tone: "neutral" as const,
        label:
          pendingWhilePaused.length > 0
            ? `Пауза (+${pendingWhilePaused.length})`
            : "Пауза",
      };
    }
    if (streamStatus === "demo") {
      return { tone: "accent" as const, label: "Demo" };
    }
    if (streamStatus === "live") {
      return { tone: "positive" as const, label: "Live" };
    }
    if (streamStatus === "reconnecting") {
      return { tone: "accent" as const, label: "Переподключение…" };
    }
    return { tone: "neutral" as const, label: "Подключение…" };
  }, [streamStatus, paused, pendingWhilePaused.length]);

  const errorCount = useMemo(
    () => entries.filter((e) => e.level === "ERROR").length,
    [entries]
  );
  const warnCount = useMemo(
    () => entries.filter((e) => e.level === "WARN").length,
    [entries]
  );

  return (
    <div className="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden">
      <Card
        title={logSource === "opencode" ? "Логи OpenCode" : "Логи engram-core"}
        style={{
          flex: 1,
          minHeight: 0,
          height: "100%",
          overflow: "hidden",
          paddingBottom: 8,
        }}
        action={
        <div className="flex flex-wrap items-center gap-1.5 sm:gap-2">
          {serverLogLevel && (
            <Badge tone="ink">LEVEL: {serverLogLevel.toUpperCase()}</Badge>
          )}
          <Badge tone={statusBadge.tone} led>
            {statusBadge.label}
          </Badge>
        </div>
      }
    >
      {/* Controls Bar */}
      <div className="flex shrink-0 flex-wrap items-start gap-x-3 gap-y-2">
        <div className="order-1 flex max-w-full shrink-0 flex-wrap items-start gap-2 overflow-x-auto">
          <Segmented
            label="Источник"
            size="s"
            value={logSource}
            onChange={(v) => handleSourceChange(v as LogSource)}
            options={[
              { value: "core", label: "Core" },
              { value: "opencode", label: "OpenCode" },
            ]}
          />
          <Segmented
            label="Уровень"
            size="s"
            value={levelFilter}
            onChange={(v) => setLevelFilter(v as LogLevelFilter)}
            options={[
              { value: "all", label: "Все" },
              { value: "info", label: "INFO+" },
              {
                value: "warn",
                label: warnCount > 0 ? `WARN+ (${warnCount})` : "WARN+",
              },
              {
                value: "error",
                label: errorCount > 0 ? `ERROR (${errorCount})` : "ERROR",
              },
            ]}
          />
        </div>

        <div className="order-3 min-w-0 basis-full sm:order-2 sm:w-64 sm:flex-none sm:basis-auto">
          <Input
            label="Поиск"
            size="s"
            icon="search"
            value={searchQuery}
            onChange={setSearchQuery}
            placeholder="Текст, модуль (fsm, opencode, media)…"
          />
        </div>

        <div className="order-4 flex flex-wrap items-center gap-1.5 sm:order-3">
          <Button
            variant={paused ? "primary" : "secondary"}
            size="s"
            icon={paused ? "play" : "pause"}
            onClick={togglePause}
          >
            {paused
              ? pendingWhilePaused.length > 0
                ? `Продолжить (+${pendingWhilePaused.length})`
                : "Продолжить"
              : "Пауза"}
          </Button>
          <Button
            variant="secondary"
            size="s"
            icon="reload"
            onClick={handleReload}
          >
            Обновить
          </Button>
          <Button
            variant="secondary"
            size="s"
            icon="copy"
            disabled={filteredEntries.length === 0}
            onClick={() => void handleCopy()}
          >
            Копировать
          </Button>
          <Button
            variant="secondary"
            size="s"
            icon="download"
            disabled={filteredEntries.length === 0}
            onClick={handleDownload}
          >
            .log
          </Button>
          <Button
            variant="secondary"
            size="s"
            icon="trash"
            disabled={entries.length === 0}
            onClick={handleClearLocal}
          >
            Очистить
          </Button>
        </div>

        <div className="order-2 ml-auto flex shrink-0 items-start gap-3 pt-[2px] sm:order-4">
          <div className="hidden md:block">
            <Switch
              label="Перенос строк"
              checked={wrapLines}
              onChange={setWrapLines}
            />
          </div>
          <Switch
            label="Автопрокрутка"
            checked={autoScroll}
            onChange={(next) => {
              setAutoScroll(next);
              if (next) scrollToBottom();
            }}
          />
        </div>
      </div>

      {/* Auto-fit Terminal Screen + compact footer */}
      <div className="flex min-h-0 flex-1 flex-col gap-1">
        <div className="relative flex min-h-0 flex-1 flex-col">
          <Screen width="100%" height="100%" padding={0}>
            <div
              ref={scrollRef}
              onScroll={handleScroll}
              className="min-h-0 flex-1 overflow-auto overscroll-contain px-2 py-2 font-mono text-[11px] leading-[1.5] text-[var(--screen-ink)] sm:px-3 sm:py-2.5 sm:text-[11.5px] sm:leading-[1.55]"
            >
              {streamStatus === "unauthorized" ? (
                <div className="flex h-full items-center justify-center text-center text-xs text-[#ff7b72]">
                  Нет доступа к /api/logs/stream — введите Bearer-токен во вкладке «Сервисы и Аккаунт».
                </div>
              ) : filteredEntries.length === 0 ? (
                <div className="flex h-full items-center justify-center text-center text-xs text-[#8c877d]">
                  {entries.length === 0
                    ? streamStatus === "connecting"
                      ? logSource === "opencode"
                        ? "Подключение к журналу OpenCode…"
                        : "Подключение к журналу engram-core…"
                      : "Журнал пуст — новые события появятся автоматически."
                    : "Нет записей, подходящих под текущий фильтр."}
                </div>
              ) : (
                <div className={`space-y-0.5 ${wrapLines ? "max-md:w-max max-md:min-w-full" : "w-max min-w-full"}`}>
                  {filteredEntries.map((entry) => {
                    const lvlStyle = LEVEL_STYLES[entry.level] || LEVEL_STYLES.INFO;
                    const shortTarget = compactLogTarget(entry.target);
                    return (
                      <div
                        key={entry.seq}
                        className={`group flex items-baseline gap-1.5 rounded-[3px] px-1 py-0.5 hover:bg-white/[0.04] sm:gap-2 sm:px-1.5 ${
                          wrapLines ? "whitespace-pre md:whitespace-pre-wrap md:break-words" : "whitespace-pre"
                        }`}
                      >
                        <span className="tabular shrink-0 select-none text-[10px] text-[#7c776e] sm:text-[10.5px]">
                          {formatLogTimestamp(entry.timestamp)}
                        </span>
                        <span
                          className="shrink-0 rounded-[3px] px-1 py-[1px] text-[9.5px] font-semibold tracking-wide sm:px-1.5 sm:text-[10px]"
                          style={{
                            color: lvlStyle.color,
                            backgroundColor: lvlStyle.bg,
                          }}
                        >
                          {entry.level.padEnd(5, " ")}
                        </span>
                        <button
                          type="button"
                          title={`Фильтровать по модулю: ${entry.target}`}
                          onClick={() => setSearchQuery(shortTarget)}
                          className="shrink-0 cursor-pointer text-left text-[10.5px] text-[#9ecbff]/80 hover:text-[#9ecbff] hover:underline sm:text-[11px]"
                        >
                          [{renderHighlighted(shortTarget, searchQuery)}]
                        </button>
                        <span className={`text-[#ece9e2] ${wrapLines ? "shrink-0 md:min-w-0 md:flex-1" : "shrink-0"}`}>
                          {renderHighlighted(entry.message, searchQuery)}
                        </span>
                      </div>
                    );
                  })}
                </div>
              )}
            </div>
          </Screen>

          {!autoScroll && filteredEntries.length > 0 && (
            <div className="absolute right-4 bottom-4">
              <Button
                variant="primary"
                size="s"
                icon="arrow-down"
                onClick={scrollToBottom}
              >
                К новым
              </Button>
            </div>
          )}
        </div>

        {/* Status Footer */}
        <div className="flex shrink-0 flex-wrap items-center gap-x-2.5 gap-y-0.5 text-[10px] leading-tight text-[var(--text-3)] sm:text-[11px]">
          <span className="tabular">
            Показано <strong className="text-[var(--text-1)]">{filteredEntries.length}</strong> из{" "}
            {entries.length} (буфер {serverCapacity})
          </span>
          {laggedCount > 0 && (
            <span className="font-medium text-[var(--signal-orange)]">
              Пропущено при переполнении потока: {laggedCount}
            </span>
          )}
          {copyFeedback && (
            <span className="font-medium text-[var(--positive)]">{copyFeedback}</span>
          )}
          {streamError && streamStatus !== "live" && (
            <span className="font-medium text-[var(--negative)]">{streamError}</span>
          )}
        </div>
      </div>
    </Card>
    </div>
  );
}
