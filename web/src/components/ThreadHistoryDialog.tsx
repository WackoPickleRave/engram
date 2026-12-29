import React, { useCallback, useEffect, useRef, useState } from "react";
import { Badge, Button, Dialog, Icon, Input } from "@/andeus";
import { fetchThreads, searchThreads } from "@/lib/api";
import type { ThreadSearchHit, ThreadSummary } from "@/types/engram";

const CLOSE_REASON_LABELS: Record<string, string> = {
  manual_web_reset: "Новый диалог",
  manual_reset: "Сброшен",
  idle_accumulated: "По простою",
  stale_idle: "Долгий простой",
  max_tokens: "Лимит токенов",
  max_turns: "Лимит ходов",
  max_age_hours: "По возрасту",
  compact_cooldown_escalated: "Ротация",
  compact_failed: "Ротация",
  compaction_interrupted: "Ротация",
};

export function formatCloseReason(reason?: string | null): string {
  if (!reason) return "Закрыт";
  const key = reason.trim().toLowerCase();
  for (const [k, label] of Object.entries(CLOSE_REASON_LABELS)) {
    if (key === k || key.startsWith(k)) return label;
  }
  return reason;
}

export function formatCompactTokens(tokens?: number | null): string {
  if (!tokens || tokens <= 0) return "0 ток.";
  if (tokens < 1000) return `${tokens} ток.`;
  const k = tokens / 1000;
  return k >= 10 ? `${Math.round(k)}k ток.` : `${k.toFixed(1)}k ток.`;
}

function formatThreadDate(ms?: number | null): string {
  if (!ms) return "—";
  const d = new Date(ms);
  if (Number.isNaN(d.getTime())) return "—";
  return d.toLocaleString("ru-RU", {
    day: "2-digit",
    month: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
}

export const FTS_SNIPPET_HIGHLIGHT_START = "\uE000";
export const FTS_SNIPPET_HIGHLIGHT_END = "\uE001";

export function parseHighlightedSnippet(
  snippet: string
): Array<{ text: string; highlighted: boolean }> {
  const segments: Array<{ text: string; highlighted: boolean }> = [];
  let idx = 0;
  while (idx < snippet.length) {
    const start = snippet.indexOf(FTS_SNIPPET_HIGHLIGHT_START, idx);
    if (start === -1) {
      segments.push({ text: snippet.slice(idx), highlighted: false });
      break;
    }
    const end = snippet.indexOf(FTS_SNIPPET_HIGHLIGHT_END, start + 1);
    if (end === -1) {
      segments.push({ text: snippet.slice(idx), highlighted: false });
      break;
    }
    if (start > idx) {
      segments.push({ text: snippet.slice(idx, start), highlighted: false });
    }
    segments.push({ text: snippet.slice(start + 1, end), highlighted: true });
    idx = end + 1;
  }
  return segments;
}

function renderHighlightedSnippet(snippet: string): React.ReactNode {
  let key = 0;
  return parseHighlightedSnippet(snippet).map((seg) =>
    seg.highlighted ? (
      <mark
        key={`m-${key++}`}
        className="rounded-[2px] px-0.5 font-semibold"
        style={{
          background: "rgba(255, 106, 43, 0.24)",
          color: "var(--text-1)",
        }}
      >
        {seg.text}
      </mark>
    ) : (
      <React.Fragment key={`t-${key++}`}>{seg.text}</React.Fragment>
    )
  );
}

export function ThreadHistoryDialog({
  open,
  onClose,
  demoMode,
  activeThreadId,
  viewingThreadId,
  onSelectThread,
  onSelectSearchHit,
  onReturnToLive,
  onUnauthorized,
}: {
  open: boolean;
  onClose: () => void;
  demoMode: boolean;
  activeThreadId?: string | null;
  viewingThreadId?: string | null;
  onSelectThread: (thread: ThreadSummary) => void;
  onSelectSearchHit: (hit: ThreadSearchHit) => void;
  onReturnToLive: () => void;
  onUnauthorized?: () => void;
}) {
  const [threads, setThreads] = useState<ThreadSummary[]>([]);
  const [hasMore, setHasMore] = useState(false);
  const [loadingThreads, setLoadingThreads] = useState(false);
  const [loadingMore, setLoadingMore] = useState(false);
  const [threadsError, setThreadsError] = useState("");

  const [query, setQuery] = useState("");
  const [searchResults, setSearchResults] = useState<ThreadSearchHit[]>([]);
  const [searching, setSearching] = useState(false);
  const [searchError, setSearchError] = useState("");

  const searchAbortRef = useRef<AbortController | null>(null);

  const loadThreads = useCallback(
    async (offset = 0, append = false) => {
      if (demoMode) {
        setThreads([]);
        setHasMore(false);
        setThreadsError("История диалогов недоступна в демо-режиме.");
        return;
      }
      if (append) {
        setLoadingMore(true);
      } else {
        setLoadingThreads(true);
      }
      setThreadsError("");
      try {
        const res = await fetchThreads({
          limit: 30,
          offset,
          demoMode,
          onUnauthorized,
        });
        if (!res.ok || !res.data?.ok) {
          setThreadsError(res.error || "Не удалось загрузить историю тредов.");
          return;
        }
        setHasMore(Boolean(res.data.has_more));
        setThreads((prev) =>
          append ? [...prev, ...res.data!.threads] : res.data!.threads
        );
      } catch {
        setThreadsError("Ошибка сети при загрузке истории.");
      } finally {
        setLoadingThreads(false);
        setLoadingMore(false);
      }
    },
    [demoMode, onUnauthorized]
  );

  const runSearch = useCallback(
    async (raw: string) => {
      const cleaned = raw.trim();
      searchAbortRef.current?.abort();
      if (!cleaned) {
        setSearchResults([]);
        setSearchError("");
        setSearching(false);
        return;
      }
      if (demoMode) {
        setSearchResults([]);
        setSearchError("Поиск недоступен в демо-режиме.");
        return;
      }
      const ac = new AbortController();
      searchAbortRef.current = ac;
      setSearching(true);
      setSearchError("");
      try {
        const res = await searchThreads(cleaned, {
          limit: 20,
          demoMode,
          onUnauthorized,
          signal: ac.signal,
        });
        if (ac.signal.aborted) return;
        if (!res.ok || !res.data?.ok) {
          setSearchError(res.error || "Ошибка поиска по истории.");
          return;
        }
        setSearchResults(res.data.results || []);
      } catch (err) {
        if ((err as { name?: string })?.name === "AbortError") return;
        setSearchError("Ошибка сети при поиске.");
      } finally {
        if (!ac.signal.aborted) setSearching(false);
      }
    },
    [demoMode, onUnauthorized]
  );

  useEffect(() => {
    if (!open) return;
    void loadThreads(0, false);
    return () => {
      searchAbortRef.current?.abort();
    };
  }, [open, loadThreads]);

  useEffect(() => {
    if (!open) return;
    const cleaned = query.trim();
    if (!cleaned) {
      setSearchResults([]);
      setSearchError("");
      setSearching(false);
      return;
    }
    const timer = window.setTimeout(() => {
      void runSearch(cleaned);
    }, 280);
    return () => window.clearTimeout(timer);
  }, [open, query, runSearch]);

  if (!open) return null;

  const isSearchingMode = query.trim().length > 0;
  const isViewingPast = Boolean(viewingThreadId && viewingThreadId !== activeThreadId);

  return (
    <Dialog
      open={open}
      onClose={onClose}
      title="ИСТОРИЯ И ПОИСК ДИАЛОГОВ"
      width={620}
      actions={
        <div className="flex w-full items-center justify-between gap-2">
          <div>
            {isViewingPast && (
              <Button
                variant="primary"
                size="s"
                icon="arrow-right"
                onClick={() => {
                  onReturnToLive();
                  onClose();
                }}
              >
                К текущему треду
              </Button>
            )}
          </div>
          <Button variant="secondary" size="s" onClick={onClose}>
            Закрыть
          </Button>
        </div>
      }
    >
      <div className="flex max-h-[70vh] w-full flex-col gap-3">
        <form
          onSubmit={(e) => {
            e.preventDefault();
            void runSearch(query);
          }}
          className="flex items-center gap-2"
        >
          <div className="min-w-0 flex-1">
            <Input
              icon="search"
              type="search"
              value={query}
              onChange={(val) => setQuery(val)}
              placeholder="Поиск по сообщениям (FTS5)…"
              aria-label="Поиск по истории диалогов"
            />
          </div>
          {query && (
            <Button
              type="button"
              variant="secondary"
              size="s"
              onClick={() => setQuery("")}
            >
              Сброс
            </Button>
          )}
        </form>

        <div className="-mx-2.5 -my-1.5 min-h-[240px] flex-1 space-y-2 overflow-y-auto py-1.5 pl-2.5 pr-3">
          {isSearchingMode ? (
            <>
              {searching && (
                <div className="py-6 text-center text-xs text-[var(--text-3)]">
                  Поиск по истории…
                </div>
              )}
              {searchError && (
                <div className="rounded-[6px] border border-[var(--negative)] bg-[var(--negative-tint)] p-2.5 text-xs text-[var(--negative)]">
                  {searchError}
                </div>
              )}
              {!searching && !searchError && searchResults.length === 0 && (
                <div className="py-8 text-center text-xs text-[var(--text-3)]">
                  По запросу «{query.trim()}» ничего не найдено.
                </div>
              )}
              {searchResults.map((hit) => {
                const isLiveHit = hit.thread_id === activeThreadId;
                return (
                  <button
                    key={`${hit.thread_id}-${hit.seq}`}
                    type="button"
                    onClick={() => {
                      onSelectSearchHit(hit);
                      onClose();
                    }}
                    className="flex w-full cursor-pointer flex-col gap-1 rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-2.5 text-left transition-colors hover:border-[var(--signal-orange)]"
                  >
                    <div className="flex flex-wrap items-center justify-between gap-1.5">
                      <span className="truncate text-xs font-semibold text-[var(--text-1)]">
                        {hit.thread_title?.trim() || "Без названия"}
                      </span>
                      <div className="flex shrink-0 items-center gap-1.5">
                        <Badge tone={isLiveHit ? "positive" : "neutral"}>
                          {isLiveHit ? "Текущий" : "Архив"}
                        </Badge>
                        <span className="tabular text-[10px] text-[var(--text-3)]">
                          {formatThreadDate(hit.created_at_ms)}
                        </span>
                      </div>
                    </div>
                    <div className="text-xs leading-relaxed text-[var(--text-2)]">
                      <span className="mr-1.5 font-semibold text-[var(--text-3)]">
                        {hit.role === "user"
                          ? "Вы:"
                          : hit.role === "system"
                            ? "Система:"
                            : "ENGRAM:"}
                      </span>
                      {renderHighlightedSnippet(hit.snippet || hit.content)}
                    </div>
                  </button>
                );
              })}
            </>
          ) : (
            <>
              {loadingThreads && (
                <div className="py-6 text-center text-xs text-[var(--text-3)]">
                  Загрузка тредов…
                </div>
              )}
              {threadsError && (
                <div className="rounded-[6px] border border-[var(--negative)] bg-[var(--negative-tint)] p-2.5 text-xs text-[var(--negative)]">
                  {threadsError}
                </div>
              )}
              {!loadingThreads && !threadsError && threads.length === 0 && (
                <div className="py-8 text-center text-xs text-[var(--text-3)]">
                  История диалогов пока пуста.
                </div>
              )}
              {threads.map((thr) => {
                const isActive = thr.id === activeThreadId || thr.status === "active";
                const isSelected =
                  (viewingThreadId && viewingThreadId === thr.id) ||
                  (!viewingThreadId && isActive);
                return (
                  <button
                    key={thr.id}
                    type="button"
                    onClick={() => {
                      if (isActive) {
                        onReturnToLive();
                      } else {
                        onSelectThread(thr);
                      }
                      onClose();
                    }}
                    className="flex w-full cursor-pointer flex-col gap-1 rounded-[6px] border p-2.5 text-left transition-colors hover:border-[var(--signal-orange)]"
                    style={{
                      background: isSelected
                        ? "var(--accent-tint)"
                        : "var(--surface-panel)",
                      borderColor: isSelected
                        ? "var(--signal-orange)"
                        : "var(--border-hair)",
                    }}
                  >
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <span className="flex min-w-0 items-center gap-1.5 text-xs font-semibold text-[var(--text-1)]">
                        {isActive && (
                          <Icon name="clock" size={12} color="var(--positive)" />
                        )}
                        <span className="truncate">
                          {thr.title?.trim() || "Без названия"}
                        </span>
                      </span>
                      <div className="flex shrink-0 items-center gap-1.5">
                        <Badge tone={isActive ? "positive" : "neutral"} led={isActive}>
                          {isActive
                            ? "Активный"
                            : formatCloseReason(thr.close_reason)}
                        </Badge>
                      </div>
                    </div>
                    <div className="flex flex-wrap items-center justify-between gap-2 text-[11px] text-[var(--text-3)]">
                      <span className="tabular">
                        {thr.dialogue_turns} ход.
                        {thr.effective_tokens > 0
                          ? ` · ${formatCompactTokens(thr.effective_tokens)}`
                          : ""}
                      </span>
                      <span className="tabular">
                        {formatThreadDate(
                          thr.last_user_turn_at_ms || thr.created_at_ms
                        )}
                      </span>
                    </div>
                  </button>
                );
              })}

              {hasMore && (
                <div className="pt-1 text-center">
                  <Button
                    variant="secondary"
                    size="s"
                    disabled={loadingMore}
                    onClick={() => void loadThreads(threads.length, true)}
                  >
                    {loadingMore ? "Загрузка…" : "Показать ещё"}
                  </Button>
                </div>
              )}
            </>
          )}
        </div>
      </div>
    </Dialog>
  );
}
