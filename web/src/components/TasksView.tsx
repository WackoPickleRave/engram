import React, { useEffect, useMemo, useRef, useState } from "react";
import { Badge, Button, Card, Icon, IconButton, Input } from "@/andeus";
import { apiFetch } from "@/lib/api";
import { formatClock } from "@/lib/format";
import type {
  BackgroundTask,
  T3Watch,
  TasksListResponse,
  ThinkingStep,
} from "@/types/engram";

export const TASKS_PAGE_SIZE = 10;

export function isShellStep(step: ThinkingStep): boolean {
  if (step.kind === "command") return true;
  const lbl = (step.label || "").trim().toLowerCase();
  return (
    lbl === "shell" ||
    lbl === "bash" ||
    lbl === "command" ||
    lbl === "commandexecution" ||
    lbl.startsWith("agent-browser")
  );
}

export function extractStepCommand(step: ThinkingStep): string | null {
  if (step.command?.trim()) return step.command.trim();
  if (step.args_json?.trim()) {
    try {
      const parsed = JSON.parse(step.args_json) as unknown;
      if (typeof parsed === "string" && parsed.trim()) return parsed.trim();
      if (parsed && typeof parsed === "object") {
        const obj = parsed as Record<string, unknown>;
        for (const key of ["command", "cmd", "script"]) {
          const val = obj[key];
          if (typeof val === "string" && val.trim()) return val.trim();
          if (Array.isArray(val)) {
            const joined = val
              .filter((x): x is string => typeof x === "string")
              .map((s) => s.trim())
              .filter(Boolean)
              .join(" ");
            if (joined) return joined;
          }
        }
      }
    } catch {
      // ignore malformed args_json
    }
  }
  if (step.detail?.trim()) return step.detail.trim();
  return null;
}

function formatCommandPreview(cmd: string): string {
  const firstLine = cmd
    .split(/\r?\n/)
    .map((line) => line.trim())
    .find((line) => line.length > 0);
  return firstLine || cmd.trim();
}

function isTimestampAtLeast(a?: string, b?: string): boolean {
  if (!a) return false;
  if (!b) return true;
  const ta = Date.parse(a);
  const tb = Date.parse(b);
  if (!Number.isNaN(ta) && !Number.isNaN(tb)) return ta >= tb;
  if (Number.isNaN(ta) && !Number.isNaN(tb)) return false;
  if (!Number.isNaN(ta) && Number.isNaN(tb)) return true;
  return a >= b;
}

function mergeLiveTask(fetched: BackgroundTask, live?: BackgroundTask): BackgroundTask {
  if (!live) return fetched;
  if (!isTimestampAtLeast(live.updated_at, fetched.updated_at)) return fetched;
  const fetchedSteps = fetched.steps ?? [];
  const liveSteps = live.steps ?? [];
  return {
    ...fetched,
    ...live,
    steps: liveSteps.length >= fetchedSteps.length ? liveSteps : fetchedSteps,
  };
}

export function TasksView({
  tasks,
  t3Watches,
  isDemoActive,
  onUnauthorized,
  onRefresh,
}: {
  tasks: BackgroundTask[];
  t3Watches: T3Watch[];
  isDemoActive: boolean;
  onUnauthorized: () => void;
  onRefresh: () => void;
}) {
  const [title, setTitle] = useState("");
  const [prompt, setPrompt] = useState("");
  const [spawnBusy, setSpawnBusy] = useState(false);
  const [spawnFeedback, setSpawnFeedback] = useState("");
  const [steerDrafts, setSteerDrafts] = useState<Record<string, string>>({});
  const [steerBusy, setSteerBusy] = useState<Record<string, boolean>>({});
  const [steerFeedback, setSteerFeedback] = useState<Record<string, string>>({});
  const [cancelError, setCancelError] = useState<Record<string, string>>({});
  const [expandedTaskIds, setExpandedTaskIds] = useState<Record<string, boolean>>({});
  const [expandedStepIds, setExpandedStepIds] = useState<Record<string, boolean>>({});

  const [page, setPage] = useState(1);
  const [refreshTick, setRefreshTick] = useState(0);
  const [fetchedPage, setFetchedPage] = useState<{
    page: number;
    tasks: BackgroundTask[];
    total: number;
  } | null>(null);
  const [loadingPage, setLoadingPage] = useState(false);
  const [pageError, setPageError] = useState("");
  const reqSeqRef = useRef(0);

  const liveById = useMemo(
    () => new Map(tasks.map((t) => [t.task_id, t])),
    [tasks]
  );

  // Trigger a page re-fetch only when task membership or status changes, not on every streaming tick.
  const liveListKey = useMemo(
    () => tasks.map((t) => `${t.task_id}:${t.status}`).join("|"),
    [tasks]
  );

  useEffect(() => {
    if (isDemoActive) {
      setFetchedPage(null);
      setLoadingPage(false);
      setPageError("");
      return;
    }

    const reqId = ++reqSeqRef.current;
    let cancelled = false;
    setLoadingPage(true);

    const offset = (page - 1) * TASKS_PAGE_SIZE;
    void apiFetch<TasksListResponse>(
      `/api/tasks?include_completed=1&limit=${TASKS_PAGE_SIZE}&offset=${offset}`,
      { onUnauthorized }
    )
      .then((res) => {
        if (cancelled || reqId !== reqSeqRef.current) return;
        setLoadingPage(false);
        if (res.ok && res.data?.ok !== false && Array.isArray(res.data?.tasks)) {
          const nextTotal =
            typeof res.data.total === "number"
              ? res.data.total
              : res.data.tasks.length;
          const maxPage = Math.max(1, Math.ceil(nextTotal / TASKS_PAGE_SIZE));
          if (page > maxPage) {
            setPage(maxPage);
            return;
          }
          setFetchedPage({ page, tasks: res.data.tasks, total: nextTotal });
          setPageError("");
        } else {
          setPageError(res.error || "Ошибка ответа сервера");
        }
      })
      .catch((err: unknown) => {
        if (cancelled || reqId !== reqSeqRef.current) return;
        setLoadingPage(false);
        setPageError(
          err instanceof Error && err.message
            ? err.message
            : "Ошибка сети при загрузке задач"
        );
      });

    return () => {
      cancelled = true;
    };
  }, [page, refreshTick, liveListKey, isDemoActive, onUnauthorized]);

  const useFallbackList = isDemoActive || fetchedPage === null;
  const totalCount = useFallbackList ? tasks.length : fetchedPage.total;
  const totalPages = Math.max(1, Math.ceil(totalCount / TASKS_PAGE_SIZE));
  const safePage = Math.min(page, totalPages);
  const displayPage = useFallbackList
    ? safePage
    : Math.min(fetchedPage.page, totalPages);

  useEffect(() => {
    if (page > totalPages) {
      setPage(totalPages);
    }
  }, [page, totalPages]);

  const displayedTasks = useMemo(() => {
    if (useFallbackList) {
      const start = (displayPage - 1) * TASKS_PAGE_SIZE;
      return tasks.slice(start, start + TASKS_PAGE_SIZE);
    }
    return fetchedPage.tasks.map((task) =>
      mergeLiveTask(task, liveById.get(task.task_id))
    );
  }, [useFallbackList, displayPage, tasks, fetchedPage, liveById]);

  const rangeStart =
    totalCount === 0 ? 0 : (displayPage - 1) * TASKS_PAGE_SIZE + 1;
  const rangeEnd = Math.min(totalCount, rangeStart - 1 + displayedTasks.length);

  const goToPage = (nextPage: number) => {
    const clamped = Math.max(1, Math.min(totalPages, nextPage));
    setPage(clamped);
    if (!isDemoActive) {
      setRefreshTick((n) => n + 1);
    }
  };

  const handleSpawn = async (e: React.FormEvent) => {
    e.preventDefault();
    if (isDemoActive || !title.trim() || !prompt.trim()) return;
    setSpawnBusy(true);
    setSpawnFeedback("");
    try {
      const res = await apiFetch<{ ok?: boolean; task_id?: string; error?: string }>(
        "/api/tasks/spawn",
        {
          method: "POST",
          body: { title: title.trim(), prompt: prompt.trim() },
          onUnauthorized,
        }
      );
      if (res.ok && res.data?.ok !== false) {
        setTitle("");
        setPrompt("");
        setSpawnFeedback(`Задача запущена (${res.data?.task_id || "ok"})`);
        setPage(1);
        setRefreshTick((n) => n + 1);
        onRefresh();
      } else {
        setSpawnFeedback(res.error || "Не удалось запустить задачу");
      }
    } catch (err: unknown) {
      setSpawnFeedback(
        err instanceof Error && err.message
          ? `Не удалось запустить задачу: ${err.message}`
          : "Ошибка сети при запуске задачи"
      );
    } finally {
      setSpawnBusy(false);
    }
  };

  const handleSteer = async (taskId: string) => {
    const instruction = (steerDrafts[taskId] || "").trim();
    if (!instruction || isDemoActive) return;
    setSteerBusy((p) => ({ ...p, [taskId]: true }));
    setSteerFeedback((p) => ({ ...p, [taskId]: "" }));
    try {
      const res = await apiFetch<{ ok?: boolean; error?: string }>(
        `/api/tasks/${encodeURIComponent(taskId)}/steer`,
        {
          method: "POST",
          body: { instruction },
          onUnauthorized,
        }
      );
      if (res.ok && res.data?.ok !== false) {
        setSteerDrafts((p) => ({ ...p, [taskId]: "" }));
        setSteerFeedback((p) => ({ ...p, [taskId]: "Инструкция отправлена" }));
        setRefreshTick((n) => n + 1);
        onRefresh();
      } else {
        setSteerFeedback((p) => ({
          ...p,
          [taskId]: res.error || "Ошибка отправки",
        }));
      }
    } catch (err: unknown) {
      setSteerFeedback((p) => ({
        ...p,
        [taskId]:
          err instanceof Error && err.message
            ? `Ошибка отправки: ${err.message}`
            : "Ошибка сети при отправке",
      }));
    } finally {
      setSteerBusy((p) => ({ ...p, [taskId]: false }));
    }
  };

  const handleCancel = async (task: BackgroundTask) => {
    if (isDemoActive) return;
    if (!window.confirm(`Отменить задачу «${task.title || task.task_id}»?`)) return;
    setCancelError((p) => {
      if (!(task.task_id in p)) return p;
      const next = { ...p };
      delete next[task.task_id];
      return next;
    });
    try {
      const res = await apiFetch<{ ok?: boolean; error?: string }>(
        `/api/tasks/${encodeURIComponent(task.task_id)}/cancel`,
        {
          method: "POST",
          onUnauthorized,
        }
      );
      if (res.ok && res.data?.ok !== false) {
        setRefreshTick((n) => n + 1);
        onRefresh();
      } else {
        setCancelError((p) => ({
          ...p,
          [task.task_id]: res.error || "Не удалось отменить",
        }));
      }
    } catch (err: unknown) {
      setCancelError((p) => ({
        ...p,
        [task.task_id]:
          err instanceof Error && err.message
            ? `Не удалось отменить: ${err.message}`
            : "Ошибка сети при отмене задачи",
      }));
    }
  };

  return (
    <div className="grid grid-cols-1 gap-[var(--page-gap)] lg:grid-cols-12">
      {/* Left: Spawn Form */}
      <div className="flex flex-col gap-[var(--page-gap)] lg:col-span-4">
        <Card label="OPENCODE TASKS" title="Запустить фоновую задачу">
          <p className="text-xs text-[var(--text-3)]">
            Агент выполнит инструкцию в фоне, пока вы продолжаете диалог со Станцией.
          </p>

          <form onSubmit={handleSpawn} className="space-y-3">
            <Input
              label="Название"
              value={title}
              onChange={setTitle}
              placeholder="Например: проверить погоду на неделю"
              disabled={isDemoActive || spawnBusy}
              required
            />
            <div>
              <label className="andeus-label">Инструкция</label>
              <textarea
                rows={4}
                className="andeus-field"
                value={prompt}
                onChange={(e) => setPrompt(e.target.value)}
                placeholder="Инструкция для OpenCode…"
                disabled={isDemoActive || spawnBusy}
                required
              />
            </div>
            <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
              <Button
                type="submit"
                variant="primary"
                size="m"
                icon="play"
                disabled={isDemoActive || spawnBusy}
              >
                Запустить
              </Button>
              <span className="text-xs text-[var(--text-3)]" aria-live="polite">
                {isDemoActive ? "Недоступно в демо-режиме" : spawnFeedback}
              </span>
            </div>
          </form>
        </Card>

        {t3Watches.length > 0 && (
          <Card label="T3 CODE WATCHES" title={`Наблюдения (${t3Watches.length})`}>
            <div className="space-y-2.5">
              {t3Watches.map((w) => (
                <div
                  key={w.watch_id}
                  className="rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-3 text-xs"
                >
                  <div className="flex items-center justify-between gap-2">
                    <span className="font-semibold text-[var(--text-1)]">
                      T3 Code: {w.subject || w.thread_id}
                    </span>
                    <Badge
                      tone={
                        w.status === "waiting"
                          ? "accent"
                          : w.status === "replied"
                            ? "positive"
                            : "negative"
                      }
                      led={w.status === "waiting"}
                    >
                      {w.status}
                    </Badge>
                  </div>
                  {w.reply_preview && (
                    <p className="mt-1.5 text-[var(--text-2)]">{w.reply_preview}</p>
                  )}
                </div>
              ))}
            </div>
          </Card>
        )}
      </div>

      {/* Right: Tasks History & Steer */}
      <div className="lg:col-span-8">
        <Card label="ИСТОРИЯ И АКТИВНЫЕ" title={`Задачи (${totalCount})`}>
          {pageError && (
            <div
              role="alert"
              className="mb-3 rounded-[4px] border border-[var(--negative)] bg-[var(--negative-tint)] px-3 py-2 text-xs text-[var(--negative)]"
            >
              Не удалось загрузить задачи: {pageError}
            </div>
          )}

          {displayedTasks.length === 0 ? (
            <div className="rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-8 text-center text-sm text-[var(--text-3)]">
              {loadingPage ? "Загрузка задач…" : "Фоновых задач пока нет."}
            </div>
          ) : (
            <div className="space-y-2.5">
              {displayedTasks.map((task) => {
                const isActive =
                  task.status === "running" || task.status === "waiting_approval";
                const isExpanded = Boolean(expandedTaskIds[task.task_id]);
                const detailsId = `task-details-${task.task_id}`;
                const tone =
                  task.status === "completed"
                    ? "positive"
                    : task.status === "waiting_approval"
                      ? "accent"
                      : task.status === "running"
                        ? "ink"
                        : "negative";

                return (
                  <div
                    key={task.task_id}
                    className="rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-3.5"
                  >
                    <div className="flex items-start justify-between gap-2">
                      <button
                        type="button"
                        aria-expanded={isExpanded}
                        aria-controls={detailsId}
                        onClick={() =>
                          setExpandedTaskIds((prev) => ({
                            ...prev,
                            [task.task_id]: !prev[task.task_id],
                          }))
                        }
                        className="flex min-w-0 flex-1 cursor-pointer items-start gap-2 rounded-[4px] text-left transition-colors hover:text-[var(--text-1)] focus-visible:outline focus-visible:outline-2 focus-visible:outline-[var(--signal-orange)]"
                      >
                        <span className="mt-0.5 shrink-0 text-[var(--text-3)]">
                          <Icon
                            name={isExpanded ? "chevron-down" : "chevron-right"}
                            size={14}
                          />
                        </span>
                        <div className="min-w-0 flex-1">
                          <div className="flex flex-wrap items-center gap-2">
                            <span className="truncate text-sm font-semibold text-[var(--text-1)]">
                              {task.title || task.task_id}
                            </span>
                            <Badge tone={tone} led={isActive}>
                              {task.status}
                            </Badge>
                          </div>
                          <div className="tabular mt-0.5 text-[11px] text-[var(--text-3)]">
                            ID: {task.task_id} · Создано: {formatClock(task.created_at)}
                          </div>
                        </div>
                      </button>

                      {isActive && (
                        <IconButton
                          icon="trash"
                          label="Отменить задачу"
                          round
                          size="s"
                          disabled={isDemoActive}
                          onClick={() => void handleCancel(task)}
                        />
                      )}
                    </div>

                    {cancelError[task.task_id] && (
                      <div
                        role="alert"
                        className="mt-2 rounded-[4px] border border-[var(--negative)] bg-[var(--negative-tint)] px-2.5 py-1.5 text-xs text-[var(--negative)]"
                      >
                        {cancelError[task.task_id]}
                      </div>
                    )}

                    {isExpanded && (
                      <div
                        id={detailsId}
                        className="mt-3 space-y-2.5 border-t border-[var(--border-hair)] pt-3"
                      >
                        {(task.current_step || task.progress || task.summary) && (
                          <p className="text-xs text-[var(--text-2)]">
                            {task.current_step || task.progress || task.summary}
                          </p>
                        )}

                        {task.steps && task.steps.length > 0 && (
                          <ul className="space-y-1.5 border-t border-[var(--border-hair)] pt-2.5 text-xs text-[var(--text-2)]">
                            {task.steps.map((s, idx) => {
                              const stepKey = `${task.task_id}:${s.id || idx}`;
                              const shellStep = isShellStep(s);
                              const isStepFailed =
                                s.status === "failed" ||
                                s.status === "error" ||
                                s.status === "interrupted";

                              if (shellStep) {
                                const stepOpen = Boolean(expandedStepIds[stepKey]);
                                const stepPanelId = `task-shell-${task.task_id}-${s.id || idx}`;
                                const cmdText = extractStepCommand(s);
                                const cmdPreview = cmdText
                                  ? formatCommandPreview(cmdText)
                                  : s.label;
                                const outputText = s.result_preview?.trim() || "";
                                const errorText = s.error?.trim() || "";
                                const showOutput =
                                  Boolean(outputText) && outputText !== errorText;

                                return (
                                  <li key={s.id || idx} className="space-y-1.5">
                                    <button
                                      type="button"
                                      aria-expanded={stepOpen}
                                      aria-controls={stepPanelId}
                                      onClick={() =>
                                        setExpandedStepIds((prev) => ({
                                          ...prev,
                                          [stepKey]: !prev[stepKey],
                                        }))
                                      }
                                      className="flex w-full cursor-pointer items-center justify-between gap-2 rounded-[4px] border border-[var(--border-hair)] bg-[var(--surface-raised)] px-2.5 py-1.5 text-left transition-colors hover:border-[var(--border-1)] focus-visible:outline focus-visible:outline-2 focus-visible:outline-[var(--signal-orange)]"
                                    >
                                      <span className="flex min-w-0 items-center gap-1.5">
                                        <Icon
                                          name={
                                            stepOpen ? "chevron-down" : "chevron-right"
                                          }
                                          size={12}
                                        />
                                        <code className="truncate font-mono text-[11px] text-[var(--text-1)]">
                                          $ {cmdPreview}
                                        </code>
                                      </span>
                                      <span className="tabular flex shrink-0 items-center gap-2 text-[11px] text-[var(--text-3)]">
                                        {typeof s.exit_code === "number" && (
                                          <span
                                            className={
                                              s.exit_code !== 0
                                                ? "text-[var(--negative)]"
                                                : undefined
                                            }
                                          >
                                            exit {s.exit_code}
                                          </span>
                                        )}
                                        <span
                                          className={
                                            isStepFailed
                                              ? "text-[var(--negative)]"
                                              : undefined
                                          }
                                        >
                                          {s.status}
                                        </span>
                                        {typeof s.duration_ms === "number" && (
                                          <span>{s.duration_ms} мс</span>
                                        )}
                                      </span>
                                    </button>

                                    {stepOpen && (
                                      <div
                                        id={stepPanelId}
                                        className="ml-3 space-y-2 rounded-[4px] border border-[var(--border-hair)] bg-[var(--screen-bg)] p-2.5 text-[11px]"
                                      >
                                        <div>
                                          <div className="mb-1 text-[10px] font-semibold tracking-wider text-[var(--screen-dim)] uppercase">
                                            Команда
                                          </div>
                                          <pre className="max-h-40 overflow-auto whitespace-pre-wrap break-all font-mono text-[var(--screen-ink)]">
                                            {cmdText || s.label}
                                          </pre>
                                        </div>

                                        {showOutput && (
                                          <div>
                                            <div className="mb-1 text-[10px] font-semibold tracking-wider text-[var(--screen-dim)] uppercase">
                                              Вывод
                                            </div>
                                            <pre className="max-h-48 overflow-auto whitespace-pre-wrap break-words font-mono text-[var(--screen-dim)]">
                                              {outputText}
                                            </pre>
                                          </div>
                                        )}

                                        {errorText && (
                                          <div>
                                            <div className="mb-1 text-[10px] font-semibold tracking-wider text-[var(--negative)] uppercase">
                                              Ошибка
                                            </div>
                                            <pre className="max-h-36 overflow-auto rounded-[4px] border border-[var(--negative)] bg-[var(--negative-tint)] p-2 whitespace-pre-wrap break-words font-mono text-[var(--negative)]">
                                              {errorText}
                                            </pre>
                                          </div>
                                        )}
                                      </div>
                                    )}
                                  </li>
                                );
                              }

                              return (
                                <li
                                  key={s.id || idx}
                                  className="flex items-center justify-between gap-2 px-1 py-0.5"
                                >
                                  <span className="truncate">
                                    {s.label}
                                    {s.detail ? (
                                      <span className="ml-1.5 text-[var(--text-3)]">
                                        {s.detail}
                                      </span>
                                    ) : null}
                                  </span>
                                  <span
                                    className={`tabular shrink-0 text-[11px] ${
                                      isStepFailed
                                        ? "text-[var(--negative)]"
                                        : "text-[var(--text-3)]"
                                    }`}
                                  >
                                    {s.status}
                                    {typeof s.duration_ms === "number"
                                      ? ` · ${s.duration_ms} мс`
                                      : ""}
                                  </span>
                                </li>
                              );
                            })}
                          </ul>
                        )}

                        {task.output_tail && (
                          <pre className="max-h-36 overflow-auto rounded-[4px] bg-[var(--screen-bg)] p-2.5 font-mono text-[11px] text-[var(--screen-ink)]">
                            {task.output_tail}
                          </pre>
                        )}

                        {task.error && (
                          <div className="rounded-[4px] border border-[var(--negative)] bg-[var(--negative-tint)] px-3 py-2 text-xs text-[var(--negative)]">
                            {task.error}
                          </div>
                        )}

                        {isActive && (
                          <div className="flex flex-wrap items-end gap-2 border-t border-[var(--border-hair)] pt-3">
                            <div className="min-w-[200px] flex-1">
                              <Input
                                value={steerDrafts[task.task_id] || ""}
                                onChange={(val) =>
                                  setSteerDrafts((p) => ({ ...p, [task.task_id]: val }))
                                }
                                placeholder="Скорректировать задачу (steer)…"
                                disabled={isDemoActive || steerBusy[task.task_id]}
                              />
                            </div>
                            <Button
                              variant="secondary"
                              size="m"
                              icon="arrow-right"
                              disabled={
                                isDemoActive ||
                                steerBusy[task.task_id] ||
                                !(steerDrafts[task.task_id] || "").trim()
                              }
                              onClick={() => void handleSteer(task.task_id)}
                            >
                              Отправить
                            </Button>
                            {steerFeedback[task.task_id] && (
                              <span className="w-full text-xs text-[var(--text-3)]">
                                {steerFeedback[task.task_id]}
                              </span>
                            )}
                          </div>
                        )}
                      </div>
                    )}
                  </div>
                );
              })}
            </div>
          )}

          {totalPages > 1 && (
            <nav
              aria-label="Пагинация задач"
              className="mt-4 flex flex-wrap items-center justify-between gap-2 border-t border-[var(--border-hair)] pt-3"
            >
              <span className="tabular text-xs text-[var(--text-3)]">
                Показаны {rangeStart}–{rangeEnd} из {totalCount}
              </span>
              <div className="flex items-center gap-2">
                <Button
                  type="button"
                  variant="secondary"
                  size="s"
                  icon="arrow-left"
                  disabled={displayPage <= 1 || loadingPage}
                  onClick={() => goToPage(displayPage - 1)}
                >
                  Назад
                </Button>
                <span className="tabular text-xs text-[var(--text-2)]">
                  Стр. {displayPage} из {totalPages}
                </span>
                <Button
                  type="button"
                  variant="secondary"
                  size="s"
                  iconRight="arrow-right"
                  disabled={displayPage >= totalPages || loadingPage}
                  onClick={() => goToPage(displayPage + 1)}
                >
                  Вперёд
                </Button>
              </div>
            </nav>
          )}
        </Card>
      </div>
    </div>
  );
}
