import React, { useEffect, useMemo, useRef, useState } from "react";
import { Badge, Button, Card, Icon, IconButton } from "@/andeus";
import { formatElapsedTimer } from "@/lib/format";
import type { Approval, BackgroundTask, T3Watch } from "@/types/engram";

const GRACE_DURATION_MS = 8000;

/**
 * Active tasks (running or waiting_approval), including assistant_work,
 * belong in BackgroundTasksPanel and its badge count.
 */
export function isBackgroundPanelTask(task: BackgroundTask): boolean {
  return task.status === "waiting_approval" || task.status === "running";
}

interface PanelItem {
  id: string;
  kind: "task" | "t3";
  title: string;
  subtitle?: string;
  status: string;
  createdAt?: string;
  isActive: boolean;
  isGrace: boolean;
  task?: BackgroundTask;
  t3?: T3Watch;
  approval?: Approval;
}

export function BackgroundTasksPanel({
  tasks,
  t3Watches,
  approvals,
  isDemoActive,
  highlightedTaskId,
  onResolveApproval,
  onCancelTask,
  onOpenHistory,
}: {
  tasks: BackgroundTask[];
  t3Watches: T3Watch[];
  approvals: Approval[];
  isDemoActive: boolean;
  highlightedTaskId: string | null;
  onResolveApproval: (approvalId: string, approved: boolean) => void;
  onCancelTask: (taskId: string) => void;
  onOpenHistory: () => void;
}) {
  const [expandedIds, setExpandedIds] = useState<Record<string, boolean>>({});
  const [expandedReasoningIds, setExpandedReasoningIds] = useState<Record<string, boolean>>({});
  const [open, setOpen] = useState(false);
  const [hoveredOrFocused, setHoveredOrFocused] = useState(false);
  const [graceItems, setGraceItems] = useState<PanelItem[]>([]);
  const [graceRemainingMs, setGraceRemainingMs] = useState(0);
  const [, setTick] = useState(0);

  const prevActiveIdsRef = useRef<Set<string>>(new Set());

  const activeItems = useMemo<PanelItem[]>(() => {
    const out: PanelItem[] = [];
    for (const t of tasks) {
      if (isBackgroundPanelTask(t)) {
        const appr = approvals.find(
          (a) =>
            a.status === "pending" &&
            ((t.approval_id && (a.approval_id === t.approval_id || a.id === t.approval_id)) ||
              a.task_id === t.task_id)
        );
        out.push({
          id: t.task_id,
          kind: "task",
          title: t.title || t.task_id,
          subtitle: t.current_step || t.progress || t.summary,
          status: t.status,
          createdAt: t.created_at,
          isActive: true,
          isGrace: false,
          task: t,
          approval: appr,
        });
      }
    }
    for (const w of t3Watches) {
      if (w.status === "waiting") {
        out.push({
          id: `t3:${w.watch_id}`,
          kind: "t3",
          title: `T3 Code: ${w.subject || w.thread_id}`,
          subtitle: w.reply_preview,
          status: w.status,
          createdAt: w.created_at,
          isActive: true,
          isGrace: false,
          t3: w,
        });
      }
    }
    return out;
  }, [tasks, t3Watches, approvals]);

  // Auto-open on waiting_approval or highlight; manage 8s grace window
  useEffect(() => {
    const curActiveIds = new Set(activeItems.map((i) => i.id));
    const prevIds = prevActiveIdsRef.current;

    if (activeItems.some((i) => i.status === "waiting_approval") || highlightedTaskId) {
      setOpen(true);
    }

    if (activeItems.length > 0) {
      setGraceItems([]);
      setGraceRemainingMs(0);
    } else if (prevIds.size > 0 && activeItems.length === 0) {
      const completed: PanelItem[] = [];
      for (const id of prevIds) {
        if (id.startsWith("t3:")) {
          const w = t3Watches.find((x) => x.watch_id === id.slice(3));
          if (w) {
            completed.push({
              id,
              kind: "t3",
              title: `T3 Code: ${w.subject || w.thread_id}`,
              subtitle: w.reply_preview,
              status: w.status,
              createdAt: w.created_at,
              isActive: false,
              isGrace: true,
              t3: w,
            });
          }
        } else {
          const t = tasks.find((x) => x.task_id === id);
          // Skip finished assistant_work in the 8s grace strip; its result belongs in the chat feed.
          if (
            t &&
            t.status !== "running" &&
            t.status !== "waiting_approval" &&
            t.kind !== "assistant_work"
          ) {
            completed.push({
              id: t.task_id,
              kind: "task",
              title: t.title || t.task_id,
              subtitle: t.summary || t.error || t.current_step,
              status: t.status,
              createdAt: t.created_at,
              isActive: false,
              isGrace: true,
              task: t,
            });
          }
        }
      }
      if (completed.length > 0) {
        setGraceItems(completed);
        setGraceRemainingMs(GRACE_DURATION_MS);
      } else {
        setOpen(false);
      }
    }

    prevActiveIdsRef.current = curActiveIds;
  }, [activeItems, highlightedTaskId, tasks, t3Watches]);

  const anyGraceExpanded = graceItems.some((g) => expandedIds[g.id]);

  useEffect(() => {
    if (activeItems.length === 0 && graceItems.length === 0) return;
    const id = window.setInterval(() => {
      setTick((t) => t + 1);
      if (graceItems.length > 0 && !hoveredOrFocused && !anyGraceExpanded) {
        setGraceRemainingMs((rem) => {
          const next = rem - 1000;
          if (next <= 0) {
            setGraceItems([]);
            setOpen(false);
            return 0;
          }
          return next;
        });
      }
    }, 1000);
    return () => window.clearInterval(id);
  }, [activeItems.length, graceItems.length, hoveredOrFocused, anyGraceExpanded]);

  const visibleItems = useMemo(() => {
    const combined = activeItems.length > 0 ? activeItems : graceItems;
    const rank = (item: PanelItem) =>
      item.status === "waiting_approval" ? 0 : item.isActive ? 1 : 2;
    return [...combined].sort((a, b) => rank(a) - rank(b) || a.id.localeCompare(b.id));
  }, [activeItems, graceItems]);

  if (visibleItems.length === 0) return null;

  const hasUrgent = visibleItems.some((i) => i.status === "waiting_approval");
  const stripLabel = visibleItems.every(
    (i) => i.kind === "task" && i.task?.kind === "assistant_work"
  )
    ? "Активная работа"
    : "Фоновые задачи";

  return (
    <div
      onMouseEnter={() => setHoveredOrFocused(true)}
      onMouseLeave={() => setHoveredOrFocused(false)}
      onFocusCapture={() => setHoveredOrFocused(true)}
      onBlurCapture={() => setHoveredOrFocused(false)}
      className="w-full"
    >
      {/* Compact Instrument Strip (does not squeeze dialogue column!) */}
      <div
        className="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border px-3.5 py-2.5"
        style={{
          background: hasUrgent ? "var(--accent-tint)" : "var(--surface-raised)",
          borderColor: hasUrgent ? "var(--signal-orange)" : "var(--border-1)",
          boxShadow: "0 1px 0 rgba(27,26,24,0.12)",
        }}
      >
        <div className="flex items-center gap-2.5">
          <Icon name="list" size={16} color="var(--signal-orange)" />
          <span className="text-xs font-semibold text-[var(--text-1)]">
            {stripLabel}
          </span>
          <Badge tone={hasUrgent ? "accent" : "ink"} led>
            {visibleItems.length}
          </Badge>
          {!open && visibleItems[0] && (
            <span className="hidden max-w-[260px] truncate text-xs text-[var(--text-3)] sm:inline">
              {visibleItems[0].title}
            </span>
          )}
        </div>

        <div className="flex items-center gap-2">
          <Button variant="ghost" size="s" icon="clock" onClick={onOpenHistory}>
            История
          </Button>
          <Button
            variant="secondary"
            size="s"
            iconRight={open ? "chevron-up" : "chevron-down"}
            onClick={() => setOpen((v) => !v)}
          >
            {open ? "Свернуть" : "Показать"}
          </Button>
        </div>
      </div>

      {/* Expandable Tasks Drawer */}
      {open && (
        <div className="mt-2.5 grid grid-cols-1 gap-2.5 md:grid-cols-2">
          {visibleItems.map((item) => {
            const isExpanded = Boolean(expandedIds[item.id]);
            const isHighlighted = highlightedTaskId === item.id;
            const tone =
              item.status === "waiting_approval"
                ? "accent"
                : item.status === "running" || item.status === "waiting"
                  ? "ink"
                  : item.status === "completed" || item.status === "replied"
                    ? "positive"
                    : "negative";

            return (
              <Card
                key={item.id}
                padding={12}
                style={
                  isHighlighted
                    ? { outline: "2px solid var(--signal-orange)" }
                    : undefined
                }
              >
                <div className="flex items-start justify-between gap-2">
                  <div className="min-w-0">
                    <div className="truncate text-xs font-semibold text-[var(--text-1)]">
                      {item.title}
                    </div>
                    {item.subtitle && (
                      <div className="mt-0.5 line-clamp-2 text-[11px] text-[var(--text-3)]">
                        {item.subtitle}
                      </div>
                    )}
                  </div>
                  <Badge tone={tone} led={item.isActive}>
                    {item.status}
                  </Badge>
                </div>

                <div className="flex items-center justify-between gap-2 text-[11px] text-[var(--text-3)]">
                  <span className="tabular inline-flex items-center gap-1">
                    <Icon name="clock" size={12} />
                    {formatElapsedTimer(item.createdAt)}
                    {item.isGrace && graceRemainingMs > 0 && (
                      <span>· {Math.ceil(graceRemainingMs / 1000)}с</span>
                    )}
                  </span>

                  <div className="flex items-center gap-1.5">
                    <Button
                      variant="ghost"
                      size="s"
                      onClick={() =>
                        setExpandedIds((p) => ({ ...p, [item.id]: !p[item.id] }))
                      }
                    >
                      {isExpanded ? "Скрыть" : "Детали"}
                    </Button>
                    {item.kind === "task" &&
                      item.status === "running" &&
                      !isDemoActive && (
                        <IconButton
                          icon="close"
                          label="Отменить задачу"
                          round
                          size="s"
                          onClick={() => onCancelTask(item.id)}
                        />
                      )}
                  </div>
                </div>

                {item.approval && (
                  <div className="flex items-center gap-2 border-t border-[var(--border-hair)] pt-2">
                    <Button
                      variant="primary"
                      size="s"
                      onClick={() =>
                        onResolveApproval(
                          item.approval!.approval_id || item.approval!.id || "",
                          true
                        )
                      }
                    >
                      Подтвердить
                    </Button>
                    <Button
                      variant="secondary"
                      size="s"
                      onClick={() =>
                        onResolveApproval(
                          item.approval!.approval_id || item.approval!.id || "",
                          false
                        )
                      }
                    >
                      Отклонить
                    </Button>
                  </div>
                )}

                {isExpanded && (
                  <div className="space-y-1.5 border-t border-[var(--border-hair)] pt-2 text-xs">
                    {item.task?.steps && item.task.steps.length > 0 && (
                      <ul className="space-y-1">
                        {item.task.steps.slice(-6).map((s, idx) => (
                          <li
                            key={s.id || idx}
                            className="flex items-center justify-between gap-2 text-[11px] text-[var(--text-2)]"
                          >
                            <span className="truncate">{s.label}</span>
                            <span className="shrink-0 text-[var(--text-3)]">{s.status}</span>
                          </li>
                        ))}
                      </ul>
                    )}
                    {item.task?.reasoning_preview?.trim() && (() => {
                      const reasoningOpen = Boolean(expandedReasoningIds[item.id]);
                      return (
                        <div className="space-y-1">
                          <button
                            type="button"
                            aria-expanded={reasoningOpen}
                            onClick={() =>
                              setExpandedReasoningIds((p) => ({
                                ...p,
                                [item.id]: !p[item.id],
                              }))
                            }
                            className="inline-flex cursor-pointer items-center gap-1 text-[11px] font-medium text-[var(--text-2)] transition-colors hover:text-[var(--text-1)]"
                          >
                            <Icon
                              name={reasoningOpen ? "chevron-down" : "chevron-right"}
                              size={12}
                            />
                            <span>Обдумывание</span>
                          </button>
                          {reasoningOpen && (
                            <div className="max-h-48 overflow-auto rounded-[4px] border border-[var(--border-hair)] bg-[var(--screen-bg)] px-2.5 py-2 text-[11px] leading-relaxed whitespace-pre-wrap break-words text-[var(--screen-dim)]">
                              {item.task.reasoning_preview}
                            </div>
                          )}
                        </div>
                      );
                    })()}
                    {item.t3?.reply_preview && (
                      <p className="text-[11px] text-[var(--text-2)]">
                        {item.t3.reply_preview}
                      </p>
                    )}
                    {item.task?.output_tail && (
                      <pre className="max-h-24 overflow-auto rounded-[4px] bg-[var(--screen-bg)] p-2 font-mono text-[10px] text-[var(--screen-ink)]">
                        {item.task.output_tail}
                      </pre>
                    )}
                    {item.task?.error && (
                      <div className="rounded-[4px] bg-[var(--negative-tint)] p-2 text-[11px] text-[var(--negative)]">
                        {item.task.error}
                      </div>
                    )}
                  </div>
                )}
              </Card>
            );
          })}
        </div>
      )}
    </div>
  );
}
