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
  runCalendarAiTask,
  updateCalendarEvent,
} from "@/lib/api";
import { copyTextWithFallback } from "@/lib/browserClipboard";
import {
  buildCalendarPatchFromDraft,
  buildCalendarPayloadFromDraft,
  buildMonthGridDays,
  buildSubscriptionUrls,
  CALENDAR_COLORS,
  describeRruleRu,
  expandEventOccurrences,
  filterCalendarEventsByKind,
  formatDateTimeRu,
  formatFullDateRu,
  formatLocalDateKey,
  formatMonthTitleRu,
  formatRandomWindowLabel,
  formatRunStatusRu,
  formatShortDateRu,
  hasAiTaskRandomWindow,
  isAiTaskEvent,
  isCalendarEventEnabled,
  resolveEventColor,
  RRULE_PRESET_OPTIONS,
  RU_WEEKDAYS_SHORT,
  utcIsoToLocalDateTimeInput,
  type CalendarEventDraft,
  type CalendarKindFilter,
  type CalendarOccurrence,
} from "@/lib/calendar";
import type {
  CalendarEvent,
  CalendarEventKind,
  CalendarSubscriptionResponse,
} from "@/types/engram";

const PRESET_RRULE_VALUES = new Set<string>(
  RRULE_PRESET_OPTIONS.map((o) => o.value).filter((v) => v !== "__custom__")
);

function buildDemoEvents(): CalendarEvent[] {
  const today = new Date();
  const year = today.getFullYear();
  const month = today.getMonth();
  const todayDay = today.getDate();
  const daysInMonth = new Date(year, month + 1, 0).getDate();
  const clampDay = (d: number) => Math.min(Math.max(1, d), daysInMonth);
  const toIso = (d: Date) => d.toISOString().replace(/\.\d{3}Z$/, "Z");
  const localIso = (day: number, hour: number, minute = 0) =>
    toIso(new Date(year, month, clampDay(day), hour, minute));
  const dateKey = (day: number) => formatLocalDateKey(new Date(year, month, clampDay(day)));

  const todayKey = formatLocalDateKey(today);
  const tomorrow = new Date(year, month, todayDay + 1);
  const tomorrowStart = new Date(tomorrow.getFullYear(), tomorrow.getMonth(), tomorrow.getDate(), 11, 0);
  const tomorrowEnd = new Date(tomorrow.getFullYear(), tomorrow.getMonth(), tomorrow.getDate(), 12, 0);
  const morningRun = new Date(year, month, todayDay, 9, 0);
  const nextMorningRun = new Date(tomorrow.getFullYear(), tomorrow.getMonth(), tomorrow.getDate(), 9, 0);
  const nowIso = toIso(today);

  const base = {
    task_prompt: null,
    enabled: true,
    rrule: null,
    location: null,
    created_by: "user" as const,
    created_at: nowIso,
    updated_at: nowIso,
    last_run_at: null,
    last_task_id: null,
    last_run_status: null,
    next_run_at: null,
  };

  return [
    {
      ...base,
      id: "demo-1",
      kind: "ai_task",
      title: "Утренняя сводка сообщений",
      task_prompt: "Проверь непрочитанные важные сообщения и кратко перечисли главное за ночь.",
      description: "Ежедневный дайджест по будням",
      start_at: localIso(1, 9, 0),
      end_at: null,
      all_day: false,
      rrule: "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR",
      color: "purple",
      last_run_at: toIso(morningRun),
      last_task_id: "worker_demo0001",
      last_run_status: "triggered",
      next_run_at: toIso(nextMorningRun),
    },
    {
      ...base,
      id: "demo-2",
      kind: "event",
      title: "День без встреч",
      description: "Фокусная работа над проектом",
      start_at: todayKey,
      end_at: null,
      all_day: true,
      color: "teal",
    },
    {
      ...base,
      id: "demo-3",
      kind: "event",
      title: "Ревью архитектуры",
      description: "Обсудить ключевые модули и план доработок",
      start_at: localIso(todayDay, 15, 0),
      end_at: localIso(todayDay, 16, 0),
      all_day: false,
      location: "Видеозвонок",
      color: "blue",
    },
    {
      ...base,
      id: "demo-4",
      kind: "event",
      title: "Созвон по релизу",
      description: "Сверить готовность обновлений и список проверок",
      start_at: toIso(tomorrowStart),
      end_at: toIso(tomorrowEnd),
      all_day: false,
      location: "Видеозвонок",
      color: "blue",
      created_by: "ai",
    },
    {
      ...base,
      id: "demo-5",
      kind: "event",
      title: "Планирование спринта",
      description: "Приоритеты и цели на ближайшие две недели",
      start_at: dateKey(2),
      end_at: null,
      all_day: true,
      color: "green",
    },
    {
      ...base,
      id: "demo-6",
      kind: "event",
      title: "Тренировка в зале",
      description: "Силовая и кардио",
      start_at: localIso(3, 18, 30),
      end_at: localIso(3, 19, 30),
      all_day: false,
      location: "Спортклуб",
      color: "orange",
    },
    {
      ...base,
      id: "demo-7",
      kind: "ai_task",
      title: "Еженедельный отчёт",
      task_prompt: "Собери итоги недели по выполненным задачам и подготовь короткое резюме.",
      description: "Автоматическая сводка по итогам недели",
      start_at: localIso(5, 17, 0),
      end_at: null,
      all_day: false,
      rrule: "FREQ=WEEKLY",
      color: "purple",
      last_run_at: localIso(5, 17, 0),
      last_task_id: "worker_demo0002",
      last_run_status: "triggered",
      next_run_at: localIso(12, 17, 0),
    },
    {
      ...base,
      id: "demo-8",
      kind: "event",
      title: "Демо новых функций",
      description: "Показ промежуточных результатов и сбор обратной связи",
      start_at: localIso(6, 11, 0),
      end_at: localIso(6, 12, 30),
      all_day: false,
      location: "Переговорная",
      color: "blue",
    },
    {
      ...base,
      id: "demo-9",
      kind: "event",
      title: "Синхронизация по дизайну",
      description: "Проверить макеты и состояния интерфейса",
      start_at: localIso(8, 10, 0),
      end_at: localIso(8, 10, 45),
      all_day: false,
      location: "Видеозвонок",
      color: "teal",
    },
    {
      ...base,
      id: "demo-10",
      kind: "event",
      title: "Оплата счетов и подписок",
      description: "Проверить регулярные платежи за месяц",
      start_at: dateKey(10),
      end_at: null,
      all_day: true,
      color: "yellow",
      created_by: "ai",
    },
    {
      ...base,
      id: "demo-11",
      kind: "event",
      title: "Визит к стоматологу",
      description: "Плановый осмотр",
      start_at: localIso(12, 14, 0),
      end_at: localIso(12, 15, 0),
      all_day: false,
      location: "Клиника",
      color: "orange",
    },
    {
      ...base,
      id: "demo-12",
      kind: "ai_task",
      title: "Проверка резервных копий",
      task_prompt: "Проверь статус локальных бэкапов и свободное место на диске.",
      description: "Ежемесячная проверка хранилища (на паузе)",
      start_at: localIso(14, 8, 30),
      end_at: null,
      all_day: false,
      rrule: "FREQ=MONTHLY",
      enabled: false,
      color: "red",
    },
    {
      ...base,
      id: "demo-13",
      kind: "event",
      title: "Ужин с друзьями",
      description: "Вечерняя встреча в центре",
      start_at: localIso(16, 19, 0),
      end_at: localIso(16, 21, 0),
      all_day: false,
      location: "Кафе в центре",
      color: "green",
    },
    {
      ...base,
      id: "demo-14",
      kind: "event",
      title: "Обсуждение дорожной карты",
      description: "Сверить планы на следующий квартал",
      start_at: localIso(18, 13, 0),
      end_at: localIso(18, 14, 0),
      all_day: false,
      location: "Видеозвонок",
      color: "blue",
    },
    {
      ...base,
      id: "demo-15",
      kind: "event",
      title: "Выезд на природу",
      description: "Выходной за городом",
      start_at: dateKey(20),
      end_at: null,
      all_day: true,
      color: "teal",
    },
    {
      ...base,
      id: "demo-16",
      kind: "event",
      title: "Техобслуживание авто",
      description: "Плановая диагностика и замена расходников",
      start_at: localIso(22, 16, 0),
      end_at: localIso(22, 17, 0),
      all_day: false,
      location: "Сервисный центр",
      color: "orange",
    },
    {
      ...base,
      id: "demo-17",
      kind: "ai_task",
      title: "Дайджест новостей и релизов",
      task_prompt: "Найди ключевые обновления по интересующим темам и составь короткий список.",
      description: "Тематическая подборка обновлений",
      start_at: localIso(24, 10, 30),
      end_at: null,
      all_day: false,
      color: "purple",
      last_run_at: localIso(24, 10, 30),
      last_task_id: "worker_demo0003",
      last_run_status: "triggered",
    },
    {
      ...base,
      id: "demo-18",
      kind: "event",
      title: "Разбор бэклога задач",
      description: "Очистить неактуальные задачи и расставить приоритеты",
      start_at: localIso(27, 15, 0),
      end_at: localIso(27, 16, 0),
      all_day: false,
      location: "Видеозвонок",
      color: "yellow",
    },
  ];
}

function makeEmptyDraft(dateKey: string, kind: CalendarEventKind = "event"): CalendarEventDraft {
  return {
    id: null,
    kind,
    title: "",
    taskPrompt: "",
    enabled: true,
    description: "",
    allDay: false,
    startDate: dateKey,
    endDate: "",
    startDateTime: `${dateKey}T10:00`,
    endDateTime: kind === "ai_task" ? "" : `${dateKey}T11:00`,
    location: "",
    color: kind === "ai_task" ? "purple" : "orange",
    rrulePreset: "",
    customRrule: "",
  };
}

function eventToDraft(ev: CalendarEvent): CalendarEventDraft {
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
    kind: isAiTaskEvent(ev) ? "ai_task" : "event",
    title: ev.title,
    taskPrompt: ev.task_prompt || "",
    enabled: isCalendarEventEnabled(ev),
    description: ev.description || "",
    allDay: ev.all_day,
    startDate,
    endDate,
    startDateTime: startDt || `${startDate}T10:00`,
    endDateTime: endDt,
    location: ev.location || "",
    color: ev.color || (isAiTaskEvent(ev) ? "purple" : "orange"),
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
  const [kindFilter, setKindFilter] = useState<CalendarKindFilter>("all");
  const [searchQuery, setSearchQuery] = useState("");

  const [events, setEvents] = useState<CalendarEvent[]>([]);
  const [loading, setLoading] = useState(false);
  const [errorMsg, setErrorMsg] = useState("");
  const [noticeMsg, setNoticeMsg] = useState("");
  const [busyEventId, setBusyEventId] = useState<string | null>(null);

  // Create / edit dialog state
  const [editorOpen, setEditorOpen] = useState(false);
  const [draft, setDraft] = useState<CalendarEventDraft>(() => makeEmptyDraft(todayKey));
  const [initialDraft, setInitialDraft] = useState<CalendarEventDraft | null>(null);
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

  const filteredEvents = useMemo(
    () => filterCalendarEventsByKind(events, kindFilter),
    [events, kindFilter]
  );

  const occurrences = useMemo(() => {
    const all: CalendarOccurrence[] = [];
    for (const ev of filteredEvents) {
      all.push(...expandEventOccurrences(ev, rangeStart, rangeEnd));
    }
    all.sort((a, b) => a.startMs - b.startMs || a.event.title.localeCompare(b.event.title, "ru"));
    return all;
  }, [filteredEvents, rangeStart, rangeEnd]);

  const editingEvent = useMemo(
    () => (draft.id ? events.find((e) => e.id === draft.id) ?? null : null),
    [draft.id, events]
  );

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

  const openCreateDialog = (dateKey = selectedDayKey, defaultKind?: CalendarEventKind) => {
    const initialKind: CalendarEventKind =
      defaultKind ?? (kindFilter === "ai_task" ? "ai_task" : "event");
    setDraft(makeEmptyDraft(dateKey, initialKind));
    setInitialDraft(null);
    setEditorError("");
    setEditorOpen(true);
  };

  const openEditDialog = (ev: CalendarEvent) => {
    const nextDraft = eventToDraft(ev);
    setDraft(nextDraft);
    setInitialDraft(nextDraft);
    setEditorError("");
    setEditorOpen(true);
  };

  const handleSaveEvent = async (e: React.FormEvent) => {
    e.preventDefault();
    if (isDemoActive) return;

    const built =
      draft.id && initialDraft
        ? buildCalendarPatchFromDraft(draft, initialDraft)
        : buildCalendarPayloadFromDraft(draft);
    if (!built.ok) {
      setEditorError(built.error);
      return;
    }

    setSaveBusy(true);
    setEditorError("");
    setNoticeMsg("");
    try {
      const res = draft.id
        ? await updateCalendarEvent(draft.id, built.payload, { onUnauthorized })
        : await createCalendarEvent({ ...(built.payload as Parameters<typeof createCalendarEvent>[0]), created_by: "user" }, { onUnauthorized });
      if (res.ok && res.data?.ok !== false) {
        setEditorOpen(false);
        await loadEvents();
      } else if (!res.unauthorized) {
        setEditorError(res.error || "Не удалось сохранить запись");
      }
    } catch (err) {
      setEditorError(err instanceof Error ? err.message : "Ошибка сети при сохранении записи");
    } finally {
      setSaveBusy(false);
    }
  };

  const handleToggleEnabled = async (ev: CalendarEvent) => {
    if (isDemoActive || busyEventId) return;
    const nextEnabled = !isCalendarEventEnabled(ev);
    setBusyEventId(ev.id);
    setErrorMsg("");
    setNoticeMsg("");
    try {
      const res = await updateCalendarEvent(ev.id, { enabled: nextEnabled }, { onUnauthorized });
      if (res.ok && res.data?.ok !== false) {
        setNoticeMsg(
          nextEnabled
            ? `Задача «${ev.title}» включена`
            : `Задача «${ev.title}» поставлена на паузу`
        );
        await loadEvents();
      } else if (!res.unauthorized) {
        setErrorMsg(res.error || "Не удалось обновить статус задачи");
      }
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : "Ошибка сети при обновлении задачи");
    } finally {
      setBusyEventId(null);
    }
  };

  const handleRunAiTask = async (ev: CalendarEvent) => {
    if (isDemoActive || busyEventId) return;
    setBusyEventId(ev.id);
    setErrorMsg("");
    setEditorError("");
    setNoticeMsg("");
    try {
      const res = await runCalendarAiTask(ev.id, { onUnauthorized });
      if (res.ok && res.data?.ok !== false) {
        const tid = res.data?.task_id ? ` (${res.data.task_id})` : "";
        setNoticeMsg(`Фоновая задача «${ev.title}» запущена${tid}`);
        await loadEvents();
      } else if (!res.unauthorized) {
        const msg = res.data?.message || res.error || "Не удалось запустить задачу ИИ";
        if (editorOpen && draft.id === ev.id) setEditorError(msg);
        else setErrorMsg(msg);
        await loadEvents();
      }
    } catch (err) {
      const msg = err instanceof Error ? err.message : "Ошибка сети при запуске задачи ИИ";
      if (editorOpen && draft.id === ev.id) setEditorError(msg);
      else setErrorMsg(msg);
    } finally {
      setBusyEventId(null);
    }
  };

  const handleDeleteEvent = async (ev: CalendarEvent) => {
    if (isDemoActive) return;
    const label = isAiTaskEvent(ev) ? "задачу ИИ" : "событие";
    if (!window.confirm(`Удалить ${label} «${ev.title}»?`)) return;
    try {
      const res = await deleteCalendarEvent(ev.id, { onUnauthorized });
      if (res.ok && res.data?.ok !== false) {
        if (editorOpen && draft.id === ev.id) setEditorOpen(false);
        await loadEvents();
      } else if (!res.unauthorized) {
        setErrorMsg(res.error || "Не удалось удалить запись");
      }
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : "Ошибка сети при удалении записи");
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
        setSubFeedback("Ссылка обновлена. Подключите новую ссылку в вашем календаре.");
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
    const aiTask = isAiTaskEvent(ev);
    const enabled = isCalendarEventEnabled(ev);
    const accent = resolveEventColor(ev.color);
    const rruleLabel = describeRruleRu(ev.rrule);
    const isRowBusy = busyEventId === ev.id;

    return (
      <div
        key={occ.key}
        className="rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-3 transition-opacity"
        style={{
          borderLeftWidth: 3,
          borderLeftColor: accent,
          opacity: aiTask && !enabled ? 0.62 : 1,
        }}
      >
        <div className="flex items-start justify-between gap-2">
          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-center gap-1.5">
              <span className="text-sm font-semibold text-[var(--text-1)]">{ev.title}</span>
              {aiTask ? (
                <Badge tone="accent">
                  <span className="inline-flex items-center gap-1">
                    <Icon name="zap" size={11} />
                    Задача ИИ
                  </span>
                </Badge>
              ) : (
                <Badge tone={ev.created_by === "ai" ? "accent" : "neutral"}>
                  {ev.created_by === "ai" ? "ИИ" : "Вы"}
                </Badge>
              )}
              {aiTask && !enabled && <Badge tone="neutral">Выкл</Badge>}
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
              {!aiTask && ev.location && (
                <span className="inline-flex items-center gap-1">
                  <Icon name="bookmark" size={12} />
                  {ev.location}
                </span>
              )}
              {aiTask && ev.next_run_at && enabled && (
                <span>След. запуск: {formatDateTimeRu(ev.next_run_at)}</span>
              )}
            </div>
          </div>

          <div className="flex shrink-0 items-center gap-1">
            {aiTask && (
              <IconButton
                icon="play"
                label="Запустить сейчас"
                size="s"
                variant="ghost"
                disabled={isDemoActive || isRowBusy}
                onClick={() => void handleRunAiTask(ev)}
              />
            )}
            <IconButton
              icon="edit"
              label={aiTask ? "Редактировать задачу ИИ" : "Редактировать событие"}
              size="s"
              variant="ghost"
              disabled={isDemoActive}
              onClick={() => openEditDialog(ev)}
            />
            <IconButton
              icon="trash"
              label={aiTask ? "Удалить задачу ИИ" : "Удалить событие"}
              size="s"
              variant="ghost"
              disabled={isDemoActive}
              onClick={() => void handleDeleteEvent(ev)}
            />
          </div>
        </div>

        {aiTask && ev.task_prompt && (
          <div className="mt-2 rounded-[4px] border border-[var(--border-hair)] bg-[var(--surface-raised)] px-2.5 py-1.5 text-xs leading-relaxed whitespace-pre-wrap text-[var(--text-1)]">
            <span className="line-clamp-3 block">{ev.task_prompt}</span>
          </div>
        )}

        {ev.description && (
          <p className="mt-2 whitespace-pre-wrap text-xs leading-relaxed text-[var(--text-2)]">
            {ev.description}
          </p>
        )}

        {aiTask && (
          <div className="mt-2.5 flex flex-wrap items-center justify-between gap-2 border-t border-[var(--border-hair)] pt-2">
            <div className="tabular text-[11px] text-[var(--text-3)]">
              {ev.last_run_at ? (
                <>
                  Посл. запуск: {formatDateTimeRu(ev.last_run_at)}
                  {ev.last_run_status ? ` · ${formatRunStatusRu(ev.last_run_status)}` : ""}
                </>
              ) : (
                "Ещё не запускалась"
              )}
            </div>
            <div className="flex items-center">
              <Switch
                checked={enabled}
                disabled={isDemoActive || isRowBusy}
                aria-label={`Активность задачи: ${ev.title}`}
                onChange={() => void handleToggleEnabled(ev)}
              />
            </div>
          </div>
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
              Подключить календарь
            </Button>
            <Button
              variant="primary"
              size="s"
              icon="plus"
              disabled={isDemoActive}
              onClick={() => openCreateDialog(selectedDayKey)}
            >
              Добавить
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
            <Segmented
              size="s"
              value={kindFilter}
              onChange={(v) => setKindFilter(v as CalendarKindFilter)}
              options={[
                { value: "all", label: "Все" },
                { value: "event", label: "События" },
                { value: "ai_task", label: "Задачи ИИ" },
              ]}
            />
            <div className="w-44 sm:w-52">
              <Input
                size="s"
                icon="search"
                value={searchQuery}
                onChange={setSearchQuery}
                placeholder="Поиск…"
                aria-label="Поиск по календарю"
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

        {noticeMsg && (
          <div
            role="status"
            aria-live="polite"
            className="mt-3 rounded-[5px] border border-[var(--border-1)] bg-[var(--surface-panel)] px-3 py-2 text-xs text-[var(--text-1)]"
          >
            {noticeMsg}
          </div>
        )}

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
                        {dayEvents.slice(0, 3).map((occ) => {
                          const ai = isAiTaskEvent(occ.event);
                          const paused = ai && !isCalendarEventEnabled(occ.event);
                          return (
                            <span
                              key={occ.key}
                              className="inline-flex items-center gap-0.5 truncate rounded-[3px] px-1 py-[1px] text-[10px] leading-tight font-medium text-white"
                              style={{
                                background: resolveEventColor(occ.event.color),
                                opacity: paused ? 0.45 : 1,
                              }}
                              title={`${ai ? "[Задача ИИ] " : ""}${occ.timeLabel} — ${occ.event.title}${paused ? " (пауза)" : ""}`}
                            >
                              {ai && <Icon name="zap" size={9} />}
                              <span className="truncate">
                                {occ.pillPrefix}
                                {occ.event.title}
                              </span>
                            </span>
                          );
                        })}
                        {dayEvents.length > 3 && (
                          <span className="px-0.5 text-[10px] text-[var(--text-3)]">
                            +{dayEvents.length - 3} ещё
                          </span>
                        )}
                      </div>

                      {/* Compact dots on small mobile screens */}
                      {dayEvents.length > 0 && (
                        <div className="mt-auto flex flex-wrap gap-0.5 pt-1 sm:hidden">
                          {dayEvents.slice(0, 4).map((occ) => {
                            const paused =
                              isAiTaskEvent(occ.event) && !isCalendarEventEnabled(occ.event);
                            return (
                              <span
                                key={occ.key}
                                className="h-1.5 w-1.5 rounded-full"
                                style={{
                                  background: resolveEventColor(occ.event.color),
                                  opacity: paused ? 0.4 : 1,
                                }}
                              />
                            );
                          })}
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

      {/* Create / Edit Event or AI Task Dialog */}
      <Dialog
        open={editorOpen}
        title={
          draft.id
            ? draft.kind === "ai_task"
              ? "Редактировать задачу ИИ"
              : "Редактировать событие"
            : draft.kind === "ai_task"
              ? "Новая задача для ИИ"
              : "Новое событие"
        }
        width={540}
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
          <div>
            <label className="andeus-label">Тип записи</label>
            <div className="mt-1">
              <Segmented
                size="s"
                value={draft.kind}
                onChange={(v) => {
                  const nextKind = v as CalendarEventKind;
                  setDraft((d) => ({
                    ...d,
                    kind: nextKind,
                    endDateTime:
                      !d.id && nextKind === "ai_task" && d.endDateTime === `${d.startDate}T11:00`
                        ? ""
                        : !d.id &&
                            nextKind === "event" &&
                            !d.endDateTime &&
                            d.startDateTime === `${d.startDate}T10:00`
                          ? `${d.startDate}T11:00`
                          : d.endDateTime,
                    color:
                      !d.id && d.color === "orange" && nextKind === "ai_task"
                        ? "purple"
                        : !d.id && d.color === "purple" && nextKind === "event"
                          ? "orange"
                          : d.color,
                  }));
                }}
                options={[
                  { value: "event", label: "Напоминание / Событие" },
                  { value: "ai_task", label: "Задача для ИИ" },
                ]}
              />
            </div>
          </div>

          <Input
            label="Название"
            value={draft.title}
            onChange={(val) => setDraft((d) => ({ ...d, title: val }))}
            placeholder={
              draft.kind === "ai_task"
                ? "Например: Утренняя сводка новостей и сообщений"
                : "Например: Встреча с врачом или тренировка"
            }
            disabled={saveBusy}
            required
          />

          {draft.kind === "ai_task" && (
            <>
              <div>
                <label htmlFor="cal-task-prompt" className="andeus-label">
                  Промпт для ИИ
                </label>
                <textarea
                  id="cal-task-prompt"
                  rows={4}
                  className="andeus-field"
                  value={draft.taskPrompt}
                  onChange={(e) => setDraft((d) => ({ ...d, taskPrompt: e.target.value }))}
                  placeholder="Собери сводку важных сообщений за ночь и кратко перечисли"
                  disabled={saveBusy}
                  required
                />
                <p className="mt-1 text-[11px] text-[var(--text-3)]">
                  Выполняется автономно в фоне по расписанию (результат придёт как обычная фоновая
                  задача). Для задач «Весь день» запуск происходит в 09:00 по времени сервера.
                </p>
              </div>

              <div className="pt-0.5">
                <Switch
                  checked={draft.enabled}
                  onChange={(checked) => setDraft((d) => ({ ...d, enabled: checked }))}
                  label="Включено (запускать автоматически)"
                  disabled={saveBusy}
                />
              </div>
            </>
          )}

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
            <div>
              <div className={draft.kind === "ai_task" ? "" : "grid grid-cols-1 gap-3 sm:grid-cols-2"}>
                <div>
                  <label htmlFor="cal-start-date" className="andeus-label">
                    {draft.kind === "ai_task" ? "Дата запуска (в 09:00)" : "Дата начала"}
                  </label>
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
                {draft.kind !== "ai_task" && (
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
                )}
              </div>
              {draft.kind === "ai_task" && (
                <p className="mt-1 text-[11px] text-[var(--text-3)]">
                  Задачи «Весь день» запускаются в 09:00 по времени сервера. Чтобы задать случайный
                  интервал запуска, отключите «Весь день».
                </p>
              )}
            </div>
          ) : (
            <div>
              <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                <div>
                  <label htmlFor="cal-start-datetime" className="andeus-label">
                    {draft.kind === "ai_task" ? "Начало окна" : "Начало"}
                  </label>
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
                  <label htmlFor="cal-end-datetime" className="andeus-label">
                    {draft.kind === "ai_task" ? "Окончание окна (необяз.)" : "Окончание (необяз.)"}
                  </label>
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
              {draft.kind === "ai_task" && (
                <p className="mt-1 text-[11px] text-[var(--text-3)]">
                  Если окончание пустое — точный запуск в указанное время. Если задано — случайный
                  момент в интервале (выбирается заново для каждого повторения).
                </p>
              )}
            </div>
          )}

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
            <label htmlFor="cal-description" className="andeus-label">
              Комментарий / заметки (необяз.)
            </label>
            <textarea
              id="cal-description"
              rows={draft.kind === "ai_task" ? 2 : 3}
              className="andeus-field"
              value={draft.description}
              onChange={(e) => setDraft((d) => ({ ...d, description: e.target.value }))}
              placeholder={
                draft.kind === "ai_task"
                  ? "Опциональная заметка для себя"
                  : "Детали, список вещей, ссылка на созвон…"
              }
              disabled={saveBusy}
            />
          </div>

          {draft.kind !== "ai_task" && (
            <Input
              label="Место (необяз.)"
              value={draft.location}
              onChange={(val) => setDraft((d) => ({ ...d, location: val }))}
              placeholder="Адрес или онлайн-ссылка"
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

          {editingEvent && isAiTaskEvent(editingEvent) && draft.kind === "ai_task" && (
            <div className="space-y-2 rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-3 text-xs">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="font-semibold text-[var(--text-1)]">Состояние расписания</span>
                <Button
                  variant="secondary"
                  size="s"
                  icon="play"
                  disabled={isDemoActive || saveBusy || busyEventId === editingEvent.id}
                  onClick={() => void handleRunAiTask(editingEvent)}
                >
                  {busyEventId === editingEvent.id ? "Запуск…" : "Запустить сейчас"}
                </Button>
              </div>
              <div className="tabular space-y-0.5 text-[11px] text-[var(--text-2)]">
                {hasAiTaskRandomWindow(editingEvent) && editingEvent.end_at && (
                  <div>
                    Окно запуска:{" "}
                    {formatRandomWindowLabel(
                      new Date(editingEvent.start_at),
                      new Date(editingEvent.end_at)
                    )}
                  </div>
                )}
                <div>
                  Следующий запуск:{" "}
                  {editingEvent.next_run_at
                    ? formatDateTimeRu(editingEvent.next_run_at)
                    : editingEvent.enabled === false
                      ? "на паузе"
                      : "нет запланированных запусков"}
                </div>
                <div>
                  Последний запуск:{" "}
                  {editingEvent.last_run_at
                    ? `${formatDateTimeRu(editingEvent.last_run_at)}${
                        editingEvent.last_run_status
                          ? ` (${formatRunStatusRu(editingEvent.last_run_status)})`
                          : ""
                      }`
                    : "ещё не запускалась"}
                </div>
              </div>
            </div>
          )}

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

      {/* Calendar Integration & Subscription Dialog */}
      <Dialog
        open={subOpen}
        title="Подключение календаря (iCal)"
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
            Подключите календарь ENGRAM в любом iCal-приложении (Apple Calendar, Google Calendar,
            Outlook, Nextcloud или на телефоне) по защищённой ссылке подписки (.ics). События и
            активные задачи ИИ (с префиксом [AI]) будут автоматически обновляться на устройствах;
            приостановленные задачи ИИ в ленту подписки не попадают.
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
