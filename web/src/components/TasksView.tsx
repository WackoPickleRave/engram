import React, { useState } from "react";
import { Badge, Button, Card, Icon, IconButton, Input } from "@/andeus";
import { apiFetch } from "@/lib/api";
import { formatClock } from "@/lib/format";
import type { BackgroundTask, T3Watch } from "@/types/engram";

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
        onRefresh();
      } else {
        setSpawnFeedback(res.error || "Не удалось запустить задачу");
      }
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
        onRefresh();
      } else {
        setSteerFeedback((p) => ({
          ...p,
          [taskId]: res.error || "Ошибка отправки",
        }));
      }
    } finally {
      setSteerBusy((p) => ({ ...p, [taskId]: false }));
    }
  };

  const handleCancel = async (task: BackgroundTask) => {
    if (isDemoActive) return;
    if (!window.confirm(`Отменить задачу «${task.title || task.task_id}»?`)) return;
    const res = await apiFetch<{ ok?: boolean; error?: string }>(
      `/api/tasks/${encodeURIComponent(task.task_id)}/cancel`,
      {
        method: "POST",
        onUnauthorized,
      }
    );
    if (res.ok && res.data?.ok !== false) {
      onRefresh();
    } else {
      setSteerFeedback((p) => ({
        ...p,
        [task.task_id]: res.error || "Не удалось отменить",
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
        <Card label="ИСТОРИЯ И АКТИВНЫЕ" title={`Задачи (${tasks.length})`}>
          {tasks.length === 0 ? (
            <div className="rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-8 text-center text-sm text-[var(--text-3)]">
              Фоновых задач пока нет.
            </div>
          ) : (
            <div className="space-y-3">
              {tasks.map((task) => {
                const isActive =
                  task.status === "running" || task.status === "waiting_approval";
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
                    className="rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-4"
                  >
                    <div className="flex flex-wrap items-start justify-between gap-2">
                      <div className="min-w-0">
                        <div className="flex flex-wrap items-center gap-2">
                          <span className="text-sm font-semibold text-[var(--text-1)]">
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

                    {(task.current_step || task.progress || task.summary) && (
                      <p className="mt-2.5 text-xs text-[var(--text-2)]">
                        {task.current_step || task.progress || task.summary}
                      </p>
                    )}

                    {task.steps && task.steps.length > 0 && (
                      <ul className="mt-2.5 space-y-1 border-t border-[var(--border-hair)] pt-2.5 text-xs text-[var(--text-2)]">
                        {task.steps.slice(-6).map((s, idx) => (
                          <li key={s.id || idx} className="flex justify-between gap-2">
                            <span className="truncate">{s.label}</span>
                            <span className="shrink-0 text-[var(--text-3)]">{s.status}</span>
                          </li>
                        ))}
                      </ul>
                    )}

                    {task.output_tail && (
                      <pre className="mt-2.5 max-h-36 overflow-auto rounded-[4px] bg-[var(--screen-bg)] p-2.5 font-mono text-[11px] text-[var(--screen-ink)]">
                        {task.output_tail}
                      </pre>
                    )}

                    {task.error && (
                      <div className="mt-2.5 rounded-[4px] border border-[var(--negative)] bg-[var(--negative-tint)] px-3 py-2 text-xs text-[var(--negative)]">
                        {task.error}
                      </div>
                    )}

                    {isActive && (
                      <div className="mt-3 flex flex-wrap items-end gap-2 border-t border-[var(--border-hair)] pt-3">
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
                );
              })}
            </div>
          )}
        </Card>
      </div>
    </div>
  );
}
