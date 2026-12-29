import React, { useCallback, useEffect, useMemo, useState } from "react";
import {
  Badge,
  Button,
  Card,
  Dialog,
  Icon,
  IconButton,
  Input,
  Segmented,
  Select,
  Switch,
} from "@/andeus";
import {
  createCalendarEvent,
  deleteCalendarEvent,
  downloadCalendarIcs,
  fetchCalendarEvents,
  fetchCalendarSubscription,
  rotateCalendarSubscription,
  updateCalendarEvent,
} from "@/lib/api";
import { copyTextWithFallback } from "@/lib/browserClipboard";
import {
  buildMonthGridDays,
  buildSubscriptionUrls,
  CALENDAR_COLORS,
  describeRruleRu,
  expandEventOccurrences,
  formatFullDateRu,
  formatLocalDateKey,
  formatMonthTitleRu,
  formatShortDateRu,
  localDateTimeInputToUtcIso,
  resolveEventColor,
  RRULE_PRESET_OPTIONS,
  RU_WEEKDAYS_SHORT,
  utcIsoToLocalDateTimeInput,
  type CalendarOccurrence,
} from "@/lib/calendar";
import type { CalendarEvent, CalendarEventInput, CalendarSubscriptionResponse } from "@/types/engram";

interface EventDraft {
  id: string | null;
  title: string;
  description: string;
  allDay: boolean;
  startDate: string;
  endDate: string;
  startDateTime: string;
  endDateTime: string;
  location: string;
  color: string;
  rrulePreset: string;
  customRrule: string;
}

const PRESET_RRULE_VALUES = new Set<string>(
  RRULE_PRESET_OPTIONS.map((o) => o.value).filter((v) => v !== "__custom__")
);

function buildDemoEvents(): CalendarEvent[] {
  const today = new Date();
  const todayKey = formatLocalDateKey(today);
  const tomorrow = new Date(today.getFullYear(), today.getMonth(), today.getDate() + 1);
  const tomorrowStart = new Date(tomorrow.getFullYear(), tomorrow.getMonth(), tomorrow.getDate(), 11, 0);
  const tomorrowEnd = new Date(tomorrow.getFullYear(), tomorrow.getMonth(), tomorrow.getDate(), 12, 0);
  const nowIso = today.toISOString().replace(/\.\d{3}Z$/, "Z");
  return [
    {
      id: "demo-1",
      title: "Утренний обзор задач",
      description: "Проверить план на день и заметки ENGRAM",
      start_at: new Date(today.getFullYear(), today.getMonth(), today.getDate(), 9, 30)
        .toISOString()
        .replace(/\.\d{3}Z$/, "Z"),
      end_at: new Date(today.getFullYear(), today.getMonth(), today.getDate(), 10, 0)
        .toISOString()
        .replace(/\.\d{3}Z$/, "Z"),
      all_day: false,
      rrule: "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR",
      location: "Дома",
      color: "orange",
      created_by: "ai",
      created_at: nowIso,
      updated_at: nowIso,
    },
    {
      id: "demo-2",
      title: "День без встреч",
      description: "Фокусная работа над проектом",
      start_at: todayKey,
      end_at: null,
      all_day: true,
      rrule: null,
      location: null,
      color: "teal",
      created_by: "user",
      created_at: nowIso,
      updated_at: nowIso,
    },
    {
      id: "demo-3",
      title: "Созвон по релизу",
      description: "Сверить готовность обновлений и список проверок",
      start_at: tomorrowStart.toISOString().replace(/\.\d{3}Z$/, "Z"),
      end_at: tomorrowEnd.toISOString().replace(/\.\d{3}Z$/, "Z"),
      all_day: false,
      rrule: null,
      location: "Видеозвонок",
      color: "blue",
      created_by: "ai",
      created_at: nowIso,
      updated_at: nowIso,
    },
  ];
}

function makeEmptyDraft(dateKey: string): EventDraft {
  return {
    id: null,
    title: "",
    description: "",
    allDay: false,
    startDate: dateKey,
    endDate: "",
    startDateTime: `${dateKey}T10:00`,
    endDateTime: `${dateKey}T11:00`,
    location: "",
    color: "orange",
    rrulePreset: "",
    customRrule: "",
  };
}

function eventToDraft(ev: CalendarEvent): EventDraft {
  const rrule = ev.rrule?.trim() || "";
  const isPreset = PRESET_RRULE_VALUES.has(rrule);
  const startDt = ev.all_day ? `${ev.start_at}T10:00` : utcIsoToLocalDateTimeInput(ev.start_at);
  const endDt = ev.all_day
    ? ""
    : ev.end_at
      ? utcIsoToLocalDateTimeInput(ev.end_at)
      : "";
  const startDate = ev.all_day
    ? ev.start_at
    : startDt
      ? startDt.slice(0, 10)
      : formatLocalDateKey(new Date());
  const endDate = ev.all_day ? ev.end_at || "" : endDt ? endDt.slice(0, 10) : "";

  return {
    id: ev.id,
    title: ev.title,
    description: ev.description || "",
    allDay: ev.all_day,
    startDate,
    endDate,
    startDateTime: startDt || `${startDate}T10:00`,
    endDateTime: endDt,
    location: ev.location || "",
    color: ev.color || "orange",
    rrulePreset: isPreset ? rrule : rrule ? "__custom__" : "",
    customRrule: isPreset ? "" : rrule,
  };
}

export function CalendarView({
  isDemoActive,
  onUnauthorized,
}: {
  isDemoActive: boolean;
  onUnauthorized: () => void;
}) {
  const today = useMemo(() => new Date(), []);
  const todayKey = useMemo(() => formatLocalDateKey(today), [today]);

  const [cursorYear, setCursorYear] = useState(today.getFullYear());
  const [cursorMonth, setCursorMonth] = useState(today.getMonth());
  const [selectedDayKey, setSelectedDayKey] = useState(todayKey);
  const [viewMode, setViewMode] = useState<"month" | "agenda">("month");
  const [searchQuery, setSearchQuery] = useState("");

  const [events, setEvents] = useState<CalendarEvent[]>([]);
  const [loading, setLoading] = useState(false);
  const [errorMsg, setErrorMsg] = useState("");

  // Create / edit dialog state
  const [editorOpen, setEditorOpen] = useState(false);
  const [draft, setDraft] = useState<EventDraft>(() => makeEmptyDraft(todayKey));
  const [saveBusy, setSaveBusy] = useState(false);
  const [editorError, setEditorError] = useState("");

  // Phone subscription dialog state
  const [subOpen, setSubOpen] = useState(false);
  const [subLoading, setSubLoading] = useState(false);
  const [subRotating, setSubRotating] = useState(false);
  const [subData, setSubData] = useState<CalendarSubscriptionResponse | null>(null);
  const [subFeedback, setSubFeedback] = useState("");

  const gridDays = useMemo(
    () => buildMonthGridDays(cursorYear, cursorMonth),
    [cursorYear, cursorMonth]
  );

  const rangeStart = gridDays[0];
  const rangeEnd = gridDays[gridDays.length - 1];
  const rangeFromKey = formatLocalDateKey(rangeStart);
  const rangeToKey = formatLocalDateKey(rangeEnd);

  const loadEvents = useCallback(
    async (signal?: AbortSignal) => {
      if (isDemoActive) {
        setEvents(buildDemoEvents());
        setErrorMsg("");
        return;
      }
      setLoading(true);
      setErrorMsg("");
      try {
        // Fetch a slightly wider UTC buffer (±1 day) to cover timezone offsets around month edges
        const bufStart = new Date(rangeStart.getFullYear(), rangeStart.getMonth(), rangeStart.getDate() - 1);
        const bufEnd = new Date(rangeEnd.getFullYear(), rangeEnd.getMonth(), rangeEnd.getDate() + 1);
        const res = await fetchCalendarEvents({
          from: formatLocalDateKey(bufStart),
          to: formatLocalDateKey(bufEnd),
          query: searchQuery.trim() || undefined,
          onUnauthorized,
          signal,
        });
        if (signal?.aborted) return;
        if (res.ok && res.data?.ok !== false) {
          setEvents(res.data?.events ?? []);
        } else if (!res.unauthorized) {
          setErrorMsg(res.error || "Не удалось загрузить календарь");
        }
      } catch (err) {
        if (!signal?.aborted) {
          setErrorMsg(err instanceof Error ? err.message : "Ошибка сети");
        }
      } finally {
        if (!signal?.aborted) setLoading(false);
      }
    },
    [isDemoActive, rangeStart, rangeEnd, searchQuery, onUnauthorized]
  );

  useEffect(() => {
    const controller = new AbortController();
    const timer = window.setTimeout(() => {
      void loadEvents(controller.signal);
    }, searchQuery ? 180 : 0);
    return () => {
      window.clearTimeout(timer);
      controller.abort();
    };
  }, [loadEvents, searchQuery]);

  // Escape key closes open dialogs for accessibility
  useEffect(() => {
    if (!editorOpen && !subOpen) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        if (editorOpen && !saveBusy) setEditorOpen(false);
        else if (subOpen) setSubOpen(false);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [editorOpen, subOpen, saveBusy]);

  const occurrences = useMemo(() => {
    const all: CalendarOccurrence[] = [];
    for (const ev of events) {
      all.push(...expandEventOccurrences(ev, rangeStart, rangeEnd));
    }
    all.sort((a, b) => a.startMs - b.startMs || a.event.title.localeCompare(b.event.title, "ru"));
    return all;
  }, [events, rangeStart, rangeEnd]);

  const occurrencesByDay = useMemo(() => {
    const map = new Map<string, CalendarOccurrence[]>();
    for (const occ of occurrences) {
      const list = map.get(occ.dateKey);
      if (list) list.push(occ);
      else map.set(occ.dateKey, [occ]);
    }
    return map;
  }, [occurrences]);

  const selectedDayOccurrences = useMemo(
    () => occurrencesByDay.get(selectedDayKey) ?? [],
    [occurrencesByDay, selectedDayKey]
  );

  const agendaGroups = useMemo(() => {
    const grouped: Array<{ dateKey: string; items: CalendarOccurrence[] }> = [];
    for (const occ of occurrences) {
      if (occ.dateKey < rangeFromKey || occ.dateKey > rangeToKey) continue;
      const last = grouped[grouped.length - 1];
      if (last && last.dateKey === occ.dateKey) {
        last.items.push(occ);
      } else {
        grouped.push({ dateKey: occ.dateKey, items: [occ] });
      }
    }
    return grouped;
  }, [occurrences, rangeFromKey, rangeToKey]);

  const shiftMonth = (delta: number) => {
    const next = new Date(cursorYear, cursorMonth + delta, 1);
    setCursorYear(next.getFullYear());
    setCursorMonth(next.getMonth());
    setSelectedDayKey(formatLocalDateKey(next));
  };

  const jumpToToday = () => {
    const now = new Date();
    setCursorYear(now.getFullYear());
    setCursorMonth(now.getMonth());
    setSelectedDayKey(formatLocalDateKey(now));
  };

  const openCreateDialog = (dateKey = selectedDayKey) => {
    setDraft(makeEmptyDraft(dateKey));
    setEditorError("");
    setEditorOpen(true);
  };

  const openEditDialog = (ev: CalendarEvent) => {
    setDraft(eventToDraft(ev));
    setEditorError("");
    setEditorOpen(true);
  };

  const handleSaveEvent = async (e: React.FormEvent) => {
    e.preventDefault();
    if (isDemoActive) return;

    const title = draft.title.trim();
    if (!title) {
      setEditorError("Укажите название события");
      return;
    }

    let startAt = "";
    let endAt: string | null = null;
    if (draft.allDay) {
      if (!draft.startDate.trim()) {
        setEditorError("Укажите дату начала");
        return;
      }
      startAt = draft.startDate.trim();
      endAt = draft.endDate.trim() ? draft.endDate.trim() : null;
      if (endAt && endAt < startAt) {
        setEditorError("Дата окончания не может быть раньше даты начала");
        return;
      }
    } else {
      const startIso = localDateTimeInputToUtcIso(draft.startDateTime);
      if (!startIso) {
        setEditorError("Укажите корректные дату и время начала");
        return;
      }
      startAt = startIso;
      if (draft.endDateTime.trim()) {
        const endIso = localDateTimeInputToUtcIso(draft.endDateTime);
        if (!endIso) {
          setEditorError("Укажите корректные дату и время окончания");
          return;
        }
        if (new Date(endIso).getTime() < new Date(startIso).getTime()) {
          setEditorError("Время окончания не может быть раньше начала");
          return;
        }
        endAt = endIso;
      }
    }

    const rrule =
      draft.rrulePreset === "__custom__"
        ? draft.customRrule.trim() || null
        : draft.rrulePreset || null;

    const payload: CalendarEventInput = {
      title,
      description: draft.description,
      start_at: startAt,
      end_at: endAt,
      all_day: draft.allDay,
      rrule,
      location: draft.location.trim() || null,
      color: draft.color || null,
    };

    setSaveBusy(true);
    setEditorError("");
    try {
      const res = draft.id
        ? await updateCalendarEvent(draft.id, payload, { onUnauthorized })
        : await createCalendarEvent({ ...payload, created_by: "user" }, { onUnauthorized });
      if (res.ok && res.data?.ok !== false) {
        setEditorOpen(false);
        await loadEvents();
      } else if (!res.unauthorized) {
        setEditorError(res.error || "Не удалось сохранить событие");
      }
    } catch (err) {
      setEditorError(err instanceof Error ? err.message : "Ошибка сети при сохранении события");
    } finally {
      setSaveBusy(false);
    }
  };

  const handleDeleteEvent = async (ev: CalendarEvent) => {
    if (isDemoActive) return;
    if (!window.confirm(`Удалить событие «${ev.title}»?`)) return;
    try {
      const res = await deleteCalendarEvent(ev.id, { onUnauthorized });
      if (res.ok && res.data?.ok !== false) {
        if (editorOpen && draft.id === ev.id) setEditorOpen(false);
        await loadEvents();
      } else if (!res.unauthorized) {
        setErrorMsg(res.error || "Не удалось удалить событие");
      }
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : "Ошибка сети при удалении события");
    }
  };

  const openSubscriptionDialog = async () => {
    setSubOpen(true);
    setSubFeedback("");
    if (isDemoActive) return;
    setSubLoading(true);
    try {
      const res = await fetchCalendarSubscription({ onUnauthorized });
      if (res.ok && res.data?.ok) {
        setSubData(res.data);
      } else if (!res.unauthorized) {
        setSubFeedback(res.error || "Не удалось получить ссылку подписки");
      }
    } catch (err) {
      setSubFeedback(err instanceof Error ? err.message : "Ошибка сети при загрузке ссылки подписки");
    } finally {
      setSubLoading(false);
    }
  };

  const handleRotateToken = async () => {
    if (isDemoActive || subRotating) return;
    if (
      !window.confirm(
        "Сгенерировать новую ссылку подписки? Старая ссылка сразу перестанет работать на всех подключённых устройствах."
      )
    ) {
      return;
    }
    setSubRotating(true);
    setSubFeedback("");
    try {
      const res = await rotateCalendarSubscription({ onUnauthorized });
      if (res.ok && res.data?.ok) {
        setSubData(res.data);
        setSubFeedback("Ссылка обновлена. Подключите новую ссылку на телефоне.");
      } else if (!res.unauthorized) {
        setSubFeedback(res.error || "Не удалось сбросить ссылку");
      }
    } catch (err) {
      setSubFeedback(err instanceof Error ? err.message : "Ошибка сети при сбросе ссылки");
    } finally {
      setSubRotating(false);
    }
  };

  const handleCopySubUrl = async (url: string) => {
    const ok = await copyTextWithFallback(url);
    setSubFeedback(ok ? "Ссылка скопирована в буфер обмена" : "Не удалось скопировать ссылку");
  };

  const handleDownloadIcs = async () => {
    if (isDemoActive) return;
    setSubFeedback("");
    try {
      const res = await downloadCalendarIcs({ onUnauthorized });
      if (res.ok) {
        setSubFeedback("Файл engram-calendar.ics сохранён");
      } else if (res.error !== "unauthorized") {
        setSubFeedback(res.error || "Не удалось скачать .ics");
      }
    } catch (err) {
      setSubFeedback(err instanceof Error ? err.message : "Ошибка сети при скачивании .ics");
    }
  };

  const subUrls = useMemo(() => {
    if (!subData?.feed_path) return null;
    const origin =
      typeof window !== "undefined" && window.location?.origin
        ? window.location.origin
        : "http://127.0.0.1:8099";
    return buildSubscriptionUrls(subData.feed_path, origin);
  }, [subData]);

  const renderEventRow = (occ: CalendarOccurrence, showDate = false) => {
    const ev = occ.event;
    const accent = resolveEventColor(ev.color);
    const rruleLabel = describeRruleRu(ev.rrule);

    return (
      <div
        key={occ.key}
        className="rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-3"
        style={{ borderLeftWidth: 3, borderLeftColor: accent }}
      >
        <div className="flex items-start justify-between gap-2">
          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-center gap-1.5">
              <span className="text-sm font-semibold text-[var(--text-1)]">{ev.title}</span>
              <Badge tone={ev.created_by === "ai" ? "accent" : "neutral"}>
                {ev.created_by === "ai" ? "ИИ" : "Вы"}
              </Badge>
              {rruleLabel && (
                <Badge tone="ink">
                  <span className="inline-flex items-center gap-1">
                    <Icon name="repeat" size={11} />
                    {rruleLabel}
                  </span>
                </Badge>
              )}
            </div>

            <div className="tabular mt-1 flex flex-wrap items-center gap-x-3 gap-y-0.5 text-[11px] text-[var(--text-3)]">
              <span className="inline-flex items-center gap-1">
                <Icon name="clock" size={12} />
                {showDate ? `${formatShortDateRu(occ.dateKey)}, ` : ""}
                {occ.timeLabel}
              </span>
              {ev.location && (
                <span className="inline-flex items-center gap-1">
                  <Icon name="bookmark" size={12} />
                  {ev.location}
                </span>
              )}
            </div>
          </div>

          <div className="flex shrink-0 items-center gap-1">
            <IconButton
              icon="edit"
              label="Редактировать событие"
              size="s"
              variant="ghost"
              disabled={isDemoActive}
              onClick={() => openEditDialog(ev)}
            />
            <IconButton
              icon="trash"
              label="Удалить событие"
              size="s"
              variant="ghost"
              disabled={isDemoActive}
              onClick={() => void handleDeleteEvent(ev)}
            />
          </div>
        </div>

        {ev.description && (
          <p className="mt-2 whitespace-pre-wrap text-xs leading-relaxed text-[var(--text-2)]">
            {ev.description}
          </p>
        )}
      </div>
    );
  };

  return (
    <div className="space-y-[var(--page-gap)]">
      {/* Top Toolbar Card */}
      <Card
        label="ENGRAM CALENDAR"
        title={formatMonthTitleRu(cursorYear, cursorMonth)}
        action={
          <div className="flex flex-wrap items-center gap-2">
            <Button
              variant="secondary"
              size="s"
              icon="link"
              onClick={() => void openSubscriptionDialog()}
            >
              Подписка на телефон
            </Button>
            <Button
              variant="primary"
              size="s"
              icon="plus"
              disabled={isDemoActive}
              onClick={() => openCreateDialog(selectedDayKey)}
            >
              Добавить событие
            </Button>
          </div>
        }
      >
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="flex flex-wrap items-center gap-1.5">
            <IconButton
              icon="arrow-left"
              label="Предыдущий месяц"
              size="s"
              onClick={() => shiftMonth(-1)}
            />
            <Button variant="secondary" size="s" onClick={jumpToToday}>
              Сегодня
            </Button>
            <IconButton
              icon="arrow-right"
              label="Следующий месяц"
              size="s"
              onClick={() => shiftMonth(1)}
            />
            <IconButton
              icon="reload"
              label="Обновить календарь"
              size="s"
              variant="ghost"
              onClick={() => void loadEvents()}
            />
            {loading && (
              <span className="text-xs text-[var(--text-3)]">Загрузка…</span>
            )}
          </div>

          <div className="flex flex-wrap items-center gap-2">
            <div className="w-48 sm:w-56">
              <Input
                size="s"
                icon="search"
                value={searchQuery}
                onChange={setSearchQuery}
                placeholder="Поиск по событиям…"
                aria-label="Поиск по событиям"
              />
            </div>
            <Segmented
              size="s"
              value={viewMode}
              onChange={(v) => setViewMode(v as "month" | "agenda")}
              options={[
                { value: "month", label: "Месяц" },
                { value: "agenda", label: "Список" },
              ]}
            />
          </div>
        </div>

        {errorMsg && (
          <div
            role="alert"
            className="mt-3 rounded-[5px] border border-[var(--negative)] bg-[var(--negative-tint)] px-3 py-2 text-xs text-[var(--negative)]"
          >
            {errorMsg}
          </div>
        )}
      </Card>

      {/* Main Content: Month Grid + Selected Day Panel, or Agenda List */}
      {viewMode === "month" ? (
        <div className="grid grid-cols-1 gap-[var(--page-gap)] lg:grid-cols-12">
          {/* Month Grid */}
          <div className="lg:col-span-8">
            <Card padding={12}>
              <div className="grid grid-cols-7 gap-1 pb-1.5 text-center text-[11px] font-semibold tracking-wider text-[var(--text-3)] uppercase">
                {RU_WEEKDAYS_SHORT.map((day) => (
                  <div key={day} className="py-1">
                    {day}
                  </div>
                ))}
              </div>

              <div className="grid grid-cols-7 gap-1">
                {gridDays.map((dayDate) => {
                  const dk = formatLocalDateKey(dayDate);
                  const inCurrentMonth = dayDate.getMonth() === cursorMonth;
                  const isToday = dk === todayKey;
                  const isSelected = dk === selectedDayKey;
                  const dayEvents = occurrencesByDay.get(dk) ?? [];

                  return (
                    <button
                      key={dk}
                      type="button"
                      aria-label={`${formatFullDateRu(dk)}${dayEvents.length > 0 ? `, событий: ${dayEvents.length}` : ""}`}
                      aria-pressed={isSelected}
                      onClick={() => setSelectedDayKey(dk)}
                      onDoubleClick={() => {
                        if (!isDemoActive) openCreateDialog(dk);
                      }}
                      className="flex min-h-[78px] cursor-pointer flex-col items-stretch rounded-[5px] border p-1.5 text-left transition-colors sm:min-h-[96px]"
                      style={{
                        background: isSelected
                          ? "var(--accent-tint)"
                          : inCurrentMonth
                            ? "var(--surface-panel)"
                            : "var(--surface-inset, rgba(0,0,0,0.02))",
                        borderColor: isSelected
                          ? "var(--signal-orange)"
                          : isToday
                            ? "var(--text-1)"
                            : "var(--border-hair)",
                        opacity: inCurrentMonth ? 1 : 0.55,
                      }}
                    >
                      <div className="flex items-center justify-between">
                        <span
                          className="tabular inline-flex h-5 min-w-5 items-center justify-center rounded-full px-1 text-[11px] font-semibold"
                          style={{
                            background: isToday ? "var(--signal-orange)" : "transparent",
                            color: isToday ? "#ffffff" : "var(--text-1)",
                          }}
                        >
                          {dayDate.getDate()}
                        </span>
                        {dayEvents.length > 0 && (
                          <span className="tabular text-[10px] text-[var(--text-3)] sm:hidden">
                            {dayEvents.length}
                          </span>
                        )}
                      </div>

                      <div className="mt-1 hidden flex-1 flex-col gap-0.5 overflow-hidden sm:flex">
                        {dayEvents.slice(0, 3).map((occ) => (
                          <span
                            key={occ.key}
                            className="truncate rounded-[3px] px-1 py-[1px] text-[10px] leading-tight font-medium text-white"
                            style={{ background: resolveEventColor(occ.event.color) }}
                            title={`${occ.timeLabel} — ${occ.event.title}`}
                          >
                            {occ.pillPrefix}
                            {occ.event.title}
                          </span>
                        ))}
                        {dayEvents.length > 3 && (
                          <span className="px-0.5 text-[10px] text-[var(--text-3)]">
                            +{dayEvents.length - 3} ещё
                          </span>
                        )}
                      </div>

                      {/* Compact dots on small mobile screens */}
                      {dayEvents.length > 0 && (
                        <div className="mt-auto flex flex-wrap gap-0.5 pt-1 sm:hidden">
                          {dayEvents.slice(0, 4).map((occ) => (
                            <span
                              key={occ.key}
                              className="h-1.5 w-1.5 rounded-full"
                              style={{ background: resolveEventColor(occ.event.color) }}
                            />
                          ))}
                        </div>
                      )}
                    </button>
                  );
                })}
              </div>
            </Card>
          </div>

          {/* Selected Day Details Panel */}
          <div className="lg:col-span-4">
            <Card
              label="ВЫБРАННЫЙ ДЕНЬ"
              title={formatFullDateRu(selectedDayKey)}
              action={
                <Button
                  variant="secondary"
                  size="s"
                  icon="plus"
                  disabled={isDemoActive}
                  onClick={() => openCreateDialog(selectedDayKey)}
                >
                  Создать
                </Button>
              }
            >
              {selectedDayOccurrences.length === 0 ? (
                <div className="rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-6 text-center text-xs text-[var(--text-3)]">
                  На этот день событий нет. Нажмите «Создать» или попросите ENGRAM голосом.
                </div>
              ) : (
                <div className="space-y-2.5">
                  {selectedDayOccurrences.map((occ) => renderEventRow(occ, false))}
                </div>
              )}
            </Card>
          </div>
        </div>
      ) : (
        <Card
          label="РАСПИСАНИЕ ЗА ПЕРИОД"
          title={`События (${occurrences.length})`}
        >
          {agendaGroups.length === 0 ? (
            <div className="rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-8 text-center text-sm text-[var(--text-3)]">
              В выбранном месяце событий пока нет.
            </div>
          ) : (
            <div className="space-y-4">
              {agendaGroups.map((group) => (
                <div key={group.dateKey} className="space-y-2">
                  <div className="flex items-center justify-between border-b border-[var(--border-hair)] pb-1">
                    <span className="text-xs font-semibold text-[var(--text-1)] capitalize">
                      {formatFullDateRu(group.dateKey)}
                    </span>
                    {group.dateKey === todayKey && <Badge tone="accent">Сегодня</Badge>}
                  </div>
                  <div className="space-y-2">
                    {group.items.map((occ) => renderEventRow(occ, false))}
                  </div>
                </div>
              ))}
            </div>
          )}
        </Card>
      )}

      {/* Create / Edit Event Dialog */}
      <Dialog
        open={editorOpen}
        title={draft.id ? "Редактировать событие" : "Новое событие"}
        width={520}
        onClose={() => {
          if (!saveBusy) setEditorOpen(false);
        }}
        actions={
          <div className="flex w-full items-center justify-between gap-2">
            <div>
              {draft.id && (
                <Button
                  variant="ghost"
                  size="s"
                  icon="trash"
                  disabled={saveBusy}
                  onClick={() => {
                    const target = events.find((e) => e.id === draft.id);
                    if (target) void handleDeleteEvent(target);
                  }}
                >
                  Удалить
                </Button>
              )}
            </div>
            <div className="flex items-center gap-2">
              <Button
                variant="secondary"
                size="m"
                disabled={saveBusy}
                onClick={() => setEditorOpen(false)}
              >
                Отмена
              </Button>
              <Button
                variant="primary"
                size="m"
                icon="save"
                disabled={saveBusy}
                onClick={(e) => void handleSaveEvent(e as unknown as React.FormEvent)}
              >
                {saveBusy ? "Сохранение…" : "Сохранить"}
              </Button>
            </div>
          </div>
        }
      >
        <form
          onSubmit={(e) => void handleSaveEvent(e)}
          className="space-y-3"
        >
          <Input
            label="Название"
            value={draft.title}
            onChange={(val) => setDraft((d) => ({ ...d, title: val }))}
            placeholder="Например: Встреча с врачом или тренировка"
            disabled={saveBusy}
            required
          />

          <div className="pt-0.5">
            <Switch
              checked={draft.allDay}
              onChange={(checked) =>
                setDraft((d) => {
                  if (checked) {
                    return {
                      ...d,
                      allDay: true,
                      startDate: d.startDateTime.slice(0, 10) || d.startDate,
                      endDate: d.endDateTime ? d.endDateTime.slice(0, 10) : "",
                    };
                  }
                  const startTime = d.startDateTime.slice(11) || "10:00";
                  const endTime = d.endDateTime.slice(11) || "11:00";
                  return {
                    ...d,
                    allDay: false,
                    startDateTime: d.startDate ? `${d.startDate}T${startTime}` : d.startDateTime,
                    endDateTime: d.endDate ? `${d.endDate}T${endTime}` : "",
                  };
                })
              }
              label="Весь день"
              disabled={saveBusy}
            />
          </div>

          {draft.allDay ? (
            <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <div>
                <label htmlFor="cal-start-date" className="andeus-label">Дата начала</label>
                <input
                  id="cal-start-date"
                  type="date"
                  className="andeus-field"
                  value={draft.startDate}
                  onChange={(e) => setDraft((d) => ({ ...d, startDate: e.target.value }))}
                  disabled={saveBusy}
                  required
                />
              </div>
              <div>
                <label htmlFor="cal-end-date" className="andeus-label">Дата окончания (необяз.)</label>
                <input
                  id="cal-end-date"
                  type="date"
                  className="andeus-field"
                  value={draft.endDate}
                  onChange={(e) => setDraft((d) => ({ ...d, endDate: e.target.value }))}
                  disabled={saveBusy}
                />
              </div>
            </div>
          ) : (
            <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <div>
                <label htmlFor="cal-start-datetime" className="andeus-label">Начало</label>
                <input
                  id="cal-start-datetime"
                  type="datetime-local"
                  className="andeus-field"
                  value={draft.startDateTime}
                  onChange={(e) => setDraft((d) => ({ ...d, startDateTime: e.target.value }))}
                  disabled={saveBusy}
                  required
                />
              </div>
              <div>
                <label htmlFor="cal-end-datetime" className="andeus-label">Окончание (необяз.)</label>
                <input
                  id="cal-end-datetime"
                  type="datetime-local"
                  className="andeus-field"
                  value={draft.endDateTime}
                  onChange={(e) => setDraft((d) => ({ ...d, endDateTime: e.target.value }))}
                  disabled={saveBusy}
                />
              </div>
            </div>
          )}

          <div>
            <label htmlFor="cal-description" className="andeus-label">Комментарий / заметки</label>
            <textarea
              id="cal-description"
              rows={3}
              className="andeus-field"
              value={draft.description}
              onChange={(e) => setDraft((d) => ({ ...d, description: e.target.value }))}
              placeholder="Детали, список вещей, ссылка на созвон…"
              disabled={saveBusy}
            />
          </div>

          <Input
            label="Место (необяз.)"
            value={draft.location}
            onChange={(val) => setDraft((d) => ({ ...d, location: val }))}
            placeholder="Адрес или онлайн-ссылка"
            disabled={saveBusy}
          />

          <Select
            label="Повторение"
            value={draft.rrulePreset}
            onChange={(e) =>
              setDraft((d) => ({ ...d, rrulePreset: e.target.value }))
            }
            options={RRULE_PRESET_OPTIONS.map((o) => ({ value: o.value, label: o.label }))}
            disabled={saveBusy}
          />

          {draft.rrulePreset === "__custom__" && (
            <Input
              label="Правило RFC 5545 (RRULE)"
              value={draft.customRrule}
              onChange={(val) => setDraft((d) => ({ ...d, customRrule: val }))}
              placeholder="FREQ=WEEKLY;BYDAY=MO,WE,FR"
              disabled={saveBusy}
            />
          )}

          <div>
            <label className="andeus-label">Цвет метки</label>
            <div className="mt-1 flex flex-wrap gap-2">
              {CALENDAR_COLORS.map((c) => {
                const active = draft.color === c.id || draft.color === c.hex;
                return (
                  <button
                    key={c.id}
                    type="button"
                    title={c.label}
                    aria-label={`Цвет: ${c.label}`}
                    aria-pressed={active}
                    onClick={() => setDraft((d) => ({ ...d, color: c.id }))}
                    className="h-6 w-6 cursor-pointer rounded-full transition-transform"
                    style={{
                      background: c.hex,
                      outline: active ? "2px solid var(--text-1)" : "none",
                      outlineOffset: 2,
                      transform: active ? "scale(1.1)" : "scale(1)",
                    }}
                  />
                );
              })}
            </div>
          </div>

          {editorError && (
            <div
              role="alert"
              className="rounded-[5px] border border-[var(--negative)] bg-[var(--negative-tint)] px-3 py-2 text-xs text-[var(--negative)]"
            >
              {editorError}
            </div>
          )}
        </form>
      </Dialog>

      {/* Phone Integration & Subscription Dialog */}
      <Dialog
        open={subOpen}
        title="Подписка на телефон (iCalendar)"
        width={560}
        onClose={() => setSubOpen(false)}
        actions={
          <Button variant="primary" size="m" onClick={() => setSubOpen(false)}>
            Готово
          </Button>
        }
      >
        <div className="space-y-4 text-xs">
          <p className="text-[var(--text-2)]">
            Подключите календарь ENGRAM на телефоне по защищённой ссылке подписки (.ics). События,
            созданные вами или ИИ, будут автоматически обновляться на устройствах.
          </p>

          {isDemoActive ? (
            <div className="rounded-[5px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-3 text-[var(--text-3)]">
              Подписка и экспорт .ics недоступны в демо-режиме.
            </div>
          ) : subLoading ? (
            <div className="py-4 text-center text-[var(--text-3)]">Загрузка ссылки…</div>
          ) : subUrls ? (
            <>
              <div className="space-y-2">
                <label className="andeus-label">Ссылка подписки (HTTPS / HTTP)</label>
                <div className="rounded-[5px] border border-[var(--border-hair)] bg-[var(--screen-bg)] p-2.5 font-mono text-[11px] break-all text-[var(--screen-ink)] select-all">
                  {subUrls.httpUrl}
                </div>

                <div className="flex flex-wrap items-center gap-2 pt-1">
                  <Button
                    variant="primary"
                    size="s"
                    icon="copy"
                    onClick={() => void handleCopySubUrl(subUrls.httpUrl)}
                  >
                    Копировать ссылку
                  </Button>
                  <a
                    href={subUrls.webcalUrl}
                    className="inline-flex items-center gap-1.5 rounded-[5px] border border-[var(--border-1)] bg-[var(--surface-raised)] px-2.5 py-1.5 text-xs font-medium text-[var(--text-1)] hover:opacity-90"
                  >
                    <Icon name="calendar" size={14} />
                    Открыть webcal://
                  </a>
                  <Button
                    variant="secondary"
                    size="s"
                    icon="download"
                    onClick={() => void handleDownloadIcs()}
                  >
                    Скачать .ics
                  </Button>
                </div>
              </div>

              {subUrls.isLocalOrPrivate && (
                <div
                  className="rounded-[5px] border px-3 py-2 text-[11px]"
                  style={{
                    background: "var(--accent-tint)",
                    borderColor: "var(--signal-orange)",
                    color: "var(--text-1)",
                  }}
                >
                  <strong>Локальный адрес:</strong> сейчас открыт локальный/LAN-адрес. Для iPhone и
                  Android в домашней сети или через VPN (Tailscale/WireGuard) он подойдёт, но для
                  Google Календаря нужен публичный HTTPS-домен ENGRAM.
                </div>
              )}

              <div className="space-y-2 rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-3">
                <div className="font-semibold text-[var(--text-1)]">Как подключить:</div>
                <ul className="list-disc space-y-1.5 pl-4 text-[var(--text-2)]">
                  <li>
                    <strong>iPhone / iPad:</strong> нажмите «Открыть webcal://» прямо с телефона или
                    откройте <em>Настройки → Приложения → Календарь → Учётные записи → Новая → Другое → Подписной календарь</em> и вставьте ссылку.
                  </li>
                  <li>
                    <strong>Google Календарь:</strong> в веб-версии откройте <em>Другие календари (+) → Добавить по URL</em> и вставьте ссылку (требуется внешний HTTPS-доступ к серверу).
                  </li>
                  <li>
                    <strong>Android:</strong> добавьте через Google Календарь (появится в приложении
                    автоматически) или используйте приложение <strong>ICSx⁵</strong> для прямой
                    подписки по LAN/VPN.
                  </li>
                </ul>
              </div>

              <div className="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--border-hair)] pt-3">
                <span className="max-w-[320px] text-[11px] text-[var(--text-3)]">
                  Если ссылка попала в чужие руки, сбросьте токен — старые подписки сразу перестанут
                  работать.
                </span>
                <Button
                  variant="secondary"
                  size="s"
                  icon="reload"
                  disabled={subRotating}
                  onClick={() => void handleRotateToken()}
                >
                  {subRotating ? "Сброс…" : "Сбросить ссылку"}
                </Button>
              </div>
            </>
          ) : null}

          {subFeedback && (
            <div className="text-xs font-medium text-[var(--text-1)]" aria-live="polite">
              {subFeedback}
            </div>
          )}
        </div>
      </Dialog>
    </div>
  );
}
