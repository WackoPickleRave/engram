import type { CalendarEvent, CalendarEventInput, CalendarEventKind } from "@/types/engram";

export type CalendarKindFilter = "all" | CalendarEventKind;

export interface CalendarEventDraft {
  id: string | null;
  kind: CalendarEventKind;
  title: string;
  taskPrompt: string;
  enabled: boolean;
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

export interface CalendarOccurrence {
  key: string;
  event: CalendarEvent;
  dateKey: string; // Local YYYY-MM-DD
  startMs: number;
  timeLabel: string;
  pillPrefix: string;
  isRecurring: boolean;
}

export interface ColorPreset {
  id: string;
  label: string;
  hex: string;
}

export const CALENDAR_COLORS: ColorPreset[] = [
  { id: "orange", label: "Оранжевый", hex: "#e85d1a" },
  { id: "blue", label: "Синий", hex: "#2563eb" },
  { id: "green", label: "Зелёный", hex: "#16a34a" },
  { id: "purple", label: "Фиолетовый", hex: "#7c3aed" },
  { id: "red", label: "Красный", hex: "#dc2626" },
  { id: "teal", label: "Бирюзовый", hex: "#0d9488" },
  { id: "yellow", label: "Жёлтый", hex: "#ca8a04" },
  { id: "gray", label: "Серый", hex: "#57534e" },
];

export const RRULE_PRESET_OPTIONS = [
  { value: "", label: "Без повтора" },
  { value: "FREQ=DAILY", label: "Ежедневно" },
  { value: "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR", label: "По будням (Пн–Пт)" },
  { value: "FREQ=WEEKLY", label: "Еженедельно" },
  { value: "FREQ=MONTHLY", label: "Ежемесячно" },
  { value: "__custom__", label: "Своё правило (RRULE)" },
] as const;

export const RU_WEEKDAYS_SHORT = ["Пн", "Вт", "Ср", "Чт", "Пт", "Сб", "Вс"] as const;

const RU_MONTHS = [
  "Январь",
  "Февраль",
  "Март",
  "Апрель",
  "Май",
  "Июнь",
  "Июль",
  "Август",
  "Сентябрь",
  "Октябрь",
  "Ноябрь",
  "Декабрь",
];

const BYDAY_TO_JS_DAY: Record<string, number> = {
  SU: 0,
  MO: 1,
  TU: 2,
  WE: 3,
  TH: 4,
  FR: 5,
  SA: 6,
};

const BYDAY_RU: Record<string, string> = {
  MO: "Пн",
  TU: "Вт",
  WE: "Ср",
  TH: "Чт",
  FR: "Пт",
  SA: "Сб",
  SU: "Вс",
};

function pad2(n: number): string {
  return String(n).padStart(2, "0");
}

export function resolveEventColor(color?: string | null): string {
  if (!color) return "#e85d1a";
  const clean = color.trim().toLowerCase();
  if (/^#[0-9a-f]{6}$/.test(clean)) return clean;
  const preset = CALENDAR_COLORS.find((c) => c.id === clean);
  return preset ? preset.hex : "#e85d1a";
}

export function formatLocalDateKey(date: Date): string {
  return `${date.getFullYear()}-${pad2(date.getMonth() + 1)}-${pad2(date.getDate())}`;
}

export function parseLocalDateKey(key: string): Date | null {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(key.trim());
  if (!m) return null;
  const year = Number(m[1]);
  const month = Number(m[2]);
  const day = Number(m[3]);
  const d = new Date(year, month - 1, day, 0, 0, 0, 0);
  if (
    d.getFullYear() !== year ||
    d.getMonth() !== month - 1 ||
    d.getDate() !== day
  ) {
    return null;
  }
  return d;
}

export function formatMonthTitleRu(year: number, monthIndex: number): string {
  return `${RU_MONTHS[monthIndex] || ""} ${year}`;
}

export function formatFullDateRu(dateKey: string): string {
  const d = parseLocalDateKey(dateKey);
  if (!d) return dateKey;
  return d.toLocaleDateString("ru-RU", {
    weekday: "long",
    day: "numeric",
    month: "long",
    year: "numeric",
  });
}

export function formatShortDateRu(dateKey: string): string {
  const d = parseLocalDateKey(dateKey);
  if (!d) return dateKey;
  return d.toLocaleDateString("ru-RU", {
    weekday: "short",
    day: "numeric",
    month: "short",
  });
}

export function utcIsoToLocalDateTimeInput(iso?: string | null): string {
  if (!iso) return "";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return "";
  return `${formatLocalDateKey(d)}T${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
}

export function localDateTimeInputToUtcIso(value: string): string | null {
  const m = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2})(?::(\d{2}))?$/.exec(value.trim());
  if (!m) return null;
  const year = Number(m[1]);
  const month = Number(m[2]);
  const day = Number(m[3]);
  const hour = Number(m[4]);
  const minute = Number(m[5]);
  const second = m[6] ? Number(m[6]) : 0;
  const d = new Date(year, month - 1, day, hour, minute, second, 0);
  if (
    Number.isNaN(d.getTime()) ||
    d.getFullYear() !== year ||
    d.getMonth() !== month - 1 ||
    d.getDate() !== day ||
    d.getHours() !== hour ||
    d.getMinutes() !== minute ||
    d.getSeconds() !== second
  ) {
    return null;
  }
  return d.toISOString().replace(/\.\d{3}Z$/, "Z");
}

/** Build Monday-first grid days covering the full month (35 or 42 days). */
export function buildMonthGridDays(year: number, monthIndex: number): Date[] {
  const firstOfMonth = new Date(year, monthIndex, 1);
  const lastOfMonth = new Date(year, monthIndex + 1, 0);
  const mondayOffset = (firstOfMonth.getDay() + 6) % 7; // Mon=0 .. Sun=6
  const start = new Date(year, monthIndex, 1 - mondayOffset);
  const totalNeeded = mondayOffset + lastOfMonth.getDate();
  const cellCount = totalNeeded <= 35 ? 35 : 42;
  const days: Date[] = [];
  for (let i = 0; i < cellCount; i++) {
    days.push(new Date(start.getFullYear(), start.getMonth(), start.getDate() + i));
  }
  return days;
}

export function describeRruleRu(rrule?: string | null): string {
  if (!rrule || !rrule.trim()) return "";
  const clean = rrule.trim().toUpperCase();
  if (clean === "FREQ=DAILY") return "Ежедневно";
  if (clean === "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR") return "По будням";
  if (clean === "FREQ=WEEKLY") return "Еженедельно";
  if (clean === "FREQ=MONTHLY") return "Ежемесячно";
  if (clean === "FREQ=YEARLY") return "Ежегодно";

  const parts = parseRruleParts(clean);
  if (parts.FREQ === "WEEKLY" && parts.BYDAY && !parts.INTERVAL) {
    const days = parts.BYDAY.split(",")
      .map((d) => BYDAY_RU[d] || d)
      .join(", ");
    return `Еженед. (${days})`;
  }
  if (parts.FREQ === "DAILY" && parts.INTERVAL) {
    return `Каждые ${parts.INTERVAL} дн.`;
  }
  return clean;
}

function parseRruleParts(rrule: string): Record<string, string> {
  const out: Record<string, string> = {};
  for (const part of rrule.trim().replace(/^RRULE:/i, "").toUpperCase().split(";")) {
    const eq = part.indexOf("=");
    if (eq > 0) {
      out[part.slice(0, eq)] = part.slice(eq + 1);
    }
  }
  return out;
}

function parseRruleUntil(raw?: string): Date | null {
  if (!raw) return null;
  const mDate = /^(\d{4})(\d{2})(\d{2})$/.exec(raw);
  if (mDate) {
    return new Date(Number(mDate[1]), Number(mDate[2]) - 1, Number(mDate[3]), 23, 59, 59, 999);
  }
  const mUtc = /^(\d{4})(\d{2})(\d{2})T(\d{2})(\d{2})(\d{2})Z$/.exec(raw);
  if (mUtc) {
    return new Date(
      Date.UTC(
        Number(mUtc[1]),
        Number(mUtc[2]) - 1,
        Number(mUtc[3]),
        Number(mUtc[4]),
        Number(mUtc[5]),
        Number(mUtc[6])
      )
    );
  }
  return null;
}

export function hasAiTaskRandomWindow(
  ev: Pick<CalendarEvent, "kind" | "all_day" | "start_at" | "end_at">
): boolean {
  if (ev.kind !== "ai_task" || ev.all_day || !ev.end_at) return false;
  const s = new Date(ev.start_at).getTime();
  const e = new Date(ev.end_at).getTime();
  return !Number.isNaN(s) && !Number.isNaN(e) && e > s;
}

export function formatRandomWindowLabel(start: Date, end: Date): string {
  const fmt = (d: Date) => `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
  const endInclusive = new Date(end.getTime() - 1);
  if (formatLocalDateKey(start) === formatLocalDateKey(endInclusive)) {
    return `${fmt(start)}–${fmt(end)} · случайно`;
  }
  return `${fmt(start)} → ${formatShortDateRu(formatLocalDateKey(end))}, ${fmt(end)} · случайно`;
}

function minRruleIntervalMs(rrule: string): number | null {
  const parts = parseRruleParts(rrule);
  if (parts.COUNT && Number(parts.COUNT) === 1) return null;
  const interval = Math.max(1, Number(parts.INTERVAL || "1") || 1);
  const DAY_MS = 86_400_000;
  switch (parts.FREQ) {
    case "DAILY":
      return interval * DAY_MS;
    case "WEEKLY": {
      if (parts.BYDAY) {
        const days = Array.from(
          new Set(
            parts.BYDAY.split(",")
              .map((tok) => BYDAY_TO_JS_DAY[tok.slice(-2)])
              .filter((n): n is number => n !== undefined)
              .map((jsDay) => (jsDay + 6) % 7)
          )
        ).sort((a, b) => a - b);
        if (days.length > 1) {
          let minGap = 7 * interval - (days[days.length - 1] - days[0]);
          for (let i = 1; i < days.length; i++) {
            minGap = Math.min(minGap, days[i] - days[i - 1]);
          }
          return Math.max(1, minGap) * DAY_MS;
        }
      }
      return 7 * interval * DAY_MS;
    }
    case "MONTHLY":
      return 28 * interval * DAY_MS;
    case "YEARLY":
      return 365 * interval * DAY_MS;
    default:
      return null;
  }
}

function formatTimeRange(start: Date, end: Date | null): string {
  const fmt = (d: Date) => `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
  if (!end || end.getTime() <= start.getTime()) return fmt(start);
  const endInclusive = new Date(end.getTime() - 1);
  if (formatLocalDateKey(start) === formatLocalDateKey(endInclusive)) {
    return `${fmt(start)}–${fmt(end)}`;
  }
  return `${fmt(start)} → ${formatShortDateRu(formatLocalDateKey(endInclusive))}`;
}

function addDays(d: Date, days: number): Date {
  return new Date(d.getFullYear(), d.getMonth(), d.getDate() + days, d.getHours(), d.getMinutes(), d.getSeconds(), 0);
}

function daysBetweenLocal(a: Date, b: Date): number {
  const utcA = Date.UTC(a.getFullYear(), a.getMonth(), a.getDate());
  const utcB = Date.UTC(b.getFullYear(), b.getMonth(), b.getDate());
  return Math.round((utcB - utcA) / 86_400_000);
}

function emitSpanOccurrences(
  out: CalendarOccurrence[],
  event: CalendarEvent,
  occStart: Date,
  spanDays: number,
  durationMs: number,
  rangeStartKey: string,
  rangeEndKey: string,
  isRecurring: boolean,
  occIndex: number
): void {
  if (event.all_day) {
    const totalDays = Math.max(1, spanDays);
    for (let offset = 0; offset < totalDays; offset++) {
      const day = new Date(occStart.getFullYear(), occStart.getMonth(), occStart.getDate() + offset);
      const dk = formatLocalDateKey(day);
      if (dk >= rangeStartKey && dk <= rangeEndKey) {
        out.push({
          key: `${event.id}:${occIndex}:${dk}`,
          event,
          dateKey: dk,
          startMs: day.getTime(),
          timeLabel: "Весь день",
          pillPrefix: "",
          isRecurring,
        });
      }
    }
    return;
  }

  const occEnd = durationMs > 0 ? new Date(occStart.getTime() + durationMs) : null;
  const startDay = new Date(occStart.getFullYear(), occStart.getMonth(), occStart.getDate());
  const endInclusive = occEnd ? new Date(occEnd.getTime() - 1) : null;
  const endDay = endInclusive
    ? new Date(endInclusive.getFullYear(), endInclusive.getMonth(), endInclusive.getDate())
    : startDay;
  const totalDays = Math.max(1, daysBetweenLocal(startDay, endDay) + 1);
  const timeLabel =
    isAiTaskEvent(event) && occEnd && occEnd.getTime() > occStart.getTime()
      ? formatRandomWindowLabel(occStart, occEnd)
      : formatTimeRange(occStart, occEnd);
  const startTimePrefix = `${pad2(occStart.getHours())}:${pad2(occStart.getMinutes())} `;

  for (let offset = 0; offset < totalDays; offset++) {
    const day = new Date(startDay.getFullYear(), startDay.getMonth(), startDay.getDate() + offset);
    const dk = formatLocalDateKey(day);
    if (dk >= rangeStartKey && dk <= rangeEndKey) {
      out.push({
        key: `${event.id}:${occIndex}:${dk}`,
        event,
        dateKey: dk,
        startMs: offset === 0 ? occStart.getTime() : day.getTime(),
        timeLabel: offset === 0 ? timeLabel : `↳ ${timeLabel}`,
        pillPrefix: offset === 0 ? startTimePrefix : "↳ ",
        isRecurring,
      });
    }
  }
}

/**
 * Expand a CalendarEvent into concrete local-day occurrences within [rangeStart, rangeEnd].
 * shortcut: client-side RRULE expansion covers DAILY, WEEKLY (with BYDAY), and MONTHLY with INTERVAL/COUNT/UNTIL; upgrade to full RFC 5545 evaluator if YEARLY or complex BY* rules are needed.
 */
export function expandEventOccurrences(
  event: CalendarEvent,
  rangeStart: Date,
  rangeEnd: Date
): CalendarOccurrence[] {
  const rangeStartKey = formatLocalDateKey(rangeStart);
  const rangeEndKey = formatLocalDateKey(rangeEnd);
  const rangeEndLimit = new Date(
    rangeEnd.getFullYear(),
    rangeEnd.getMonth(),
    rangeEnd.getDate(),
    23,
    59,
    59,
    999
  );

  let baseStart: Date | null = null;
  let spanDays = 1;
  let durationMs = 0;

  if (event.all_day) {
    baseStart = parseLocalDateKey(event.start_at);
    if (!baseStart) return [];
    const endDate = event.end_at ? parseLocalDateKey(event.end_at) : null;
    if (endDate && endDate.getTime() >= baseStart.getTime()) {
      spanDays = daysBetweenLocal(baseStart, endDate) + 1;
    }
  } else {
    const parsed = new Date(event.start_at);
    if (Number.isNaN(parsed.getTime())) return [];
    baseStart = parsed;
    if (event.end_at) {
      const parsedEnd = new Date(event.end_at);
      if (!Number.isNaN(parsedEnd.getTime()) && parsedEnd.getTime() > parsed.getTime()) {
        durationMs = parsedEnd.getTime() - parsed.getTime();
      }
    }
  }

  const out: CalendarOccurrence[] = [];
  const rawRrule = event.rrule?.trim();
  if (!rawRrule) {
    emitSpanOccurrences(
      out,
      event,
      baseStart,
      spanDays,
      durationMs,
      rangeStartKey,
      rangeEndKey,
      false,
      0
    );
    return out;
  }

  const parts = parseRruleParts(rawRrule);
  const freq = parts.FREQ;
  const interval = Math.max(1, Math.min(999, Number(parts.INTERVAL || "1") || 1));
  const maxCount = parts.COUNT ? Math.max(1, Math.min(9999, Number(parts.COUNT) || 1)) : null;
  const until = parseRruleUntil(parts.UNTIL);
  const hardEnd = until && until.getTime() < rangeEndLimit.getTime() ? until : rangeEndLimit;

  if (baseStart.getTime() > hardEnd.getTime()) {
    return out;
  }

  const MAX_ITERATIONS = 10_000;
  const effectiveSpanDays = event.all_day
    ? spanDays
    : durationMs > 0
      ? Math.ceil(durationMs / 86_400_000) + 1
      : 1;
  const daysBeforeRange = daysBetweenLocal(baseStart, rangeStart) - effectiveSpanDays;

  if (freq === "DAILY") {
    const startStep = daysBeforeRange > 0 ? Math.floor(daysBeforeRange / interval) : 0;
    for (let iter = 0; iter < MAX_ITERATIONS; iter++) {
      const step = startStep + iter;
      if (maxCount !== null && step >= maxCount) break;
      const cand = addDays(baseStart, step * interval);
      if (cand.getTime() > hardEnd.getTime()) break;
      emitSpanOccurrences(
        out,
        event,
        cand,
        spanDays,
        durationMs,
        rangeStartKey,
        rangeEndKey,
        true,
        step + 1
      );
    }
    return out;
  }

  if (freq === "WEEKLY") {
    const byDayList = parts.BYDAY
      ? parts.BYDAY.split(",")
          .map((tok) => BYDAY_TO_JS_DAY[tok.slice(-2)])
          .filter((n) => n !== undefined)
      : null;

    if (!byDayList || byDayList.length === 0) {
      const weekStepDays = 7 * interval;
      const startStep = daysBeforeRange > 0 ? Math.floor(daysBeforeRange / weekStepDays) : 0;
      for (let iter = 0; iter < MAX_ITERATIONS; iter++) {
        const step = startStep + iter;
        if (maxCount !== null && step >= maxCount) break;
        const cand = addDays(baseStart, step * weekStepDays);
        if (cand.getTime() > hardEnd.getTime()) break;
        emitSpanOccurrences(
          out,
          event,
          cand,
          spanDays,
          durationMs,
          rangeStartKey,
          rangeEndKey,
          true,
          step + 1
        );
      }
      return out;
    }

    const byDaySet = new Set(byDayList);
    // Anchor Monday of baseStart's week so INTERVAL counts calendar weeks accurately
    const baseMondayOffset = (baseStart.getDay() + 6) % 7;
    const baseWeekMondayWithTime = new Date(
      baseStart.getFullYear(),
      baseStart.getMonth(),
      baseStart.getDate() - baseMondayOffset,
      baseStart.getHours(),
      baseStart.getMinutes(),
      baseStart.getSeconds(),
      0
    );
    const daysFromMondayToRange =
      daysBetweenLocal(baseWeekMondayWithTime, rangeStart) - effectiveSpanDays;
    const startActiveWeek =
      daysFromMondayToRange > 0 ? Math.floor(daysFromMondayToRange / (7 * interval)) : 0;

    let countEmitted = 0;
    if (startActiveWeek > 0) {
      let week0Count = 0;
      for (let d = baseMondayOffset; d < 7; d++) {
        if (byDaySet.has((d + 1) % 7)) week0Count++;
      }
      countEmitted = week0Count + (startActiveWeek - 1) * byDaySet.size;
      if (maxCount !== null && countEmitted >= maxCount) return out;
    }

    for (let iter = 0; iter < MAX_ITERATIONS; iter++) {
      const activeWeek = startActiveWeek + iter;
      const weekDayBase = activeWeek * interval * 7;
      for (let d = 0; d < 7; d++) {
        if (maxCount !== null && countEmitted >= maxCount) return out;
        const cand = addDays(baseWeekMondayWithTime, weekDayBase + d);
        if (cand.getTime() < baseStart.getTime()) continue;
        if (cand.getTime() > hardEnd.getTime()) return out;
        if (!byDaySet.has(cand.getDay())) continue;
        countEmitted++;
        emitSpanOccurrences(
          out,
          event,
          cand,
          spanDays,
          durationMs,
          rangeStartKey,
          rangeEndKey,
          true,
          countEmitted
        );
      }
    }
    return out;
  }

  if (freq === "MONTHLY") {
    const targetDay = baseStart.getDate();
    const monthsBeforeRange =
      (rangeStart.getFullYear() - baseStart.getFullYear()) * 12 +
      (rangeStart.getMonth() - baseStart.getMonth()) -
      1;
    // Fast-forward only when COUNT is unbounded since months without targetDay (e.g. Feb 31) are skipped
    const startStep =
      maxCount === null && monthsBeforeRange > 0
        ? Math.floor(monthsBeforeRange / interval)
        : 0;
    const maxSteps = maxCount !== null ? 20_000 : MAX_ITERATIONS;
    let countEmitted = 0;
    for (let iter = 0; iter < maxSteps; iter++) {
      const step = startStep + iter;
      if (maxCount !== null && countEmitted >= maxCount) break;
      const monthTotal = baseStart.getMonth() + step * interval;
      const cand = new Date(
        baseStart.getFullYear(),
        monthTotal,
        targetDay,
        baseStart.getHours(),
        baseStart.getMinutes(),
        baseStart.getSeconds(),
        0
      );
      // Skip months where targetDay overflows (e.g. Feb 31 -> Mar 3)
      if (cand.getDate() !== targetDay) continue;
      if (cand.getTime() > hardEnd.getTime()) break;
      countEmitted++;
      emitSpanOccurrences(
        out,
        event,
        cand,
        spanDays,
        durationMs,
        rangeStartKey,
        rangeEndKey,
        true,
        maxCount === null ? step + 1 : countEmitted
      );
    }
    return out;
  }

  // Fallback for unsupported FREQ (e.g. YEARLY): show initial occurrence if inside range.
  emitSpanOccurrences(
    out,
    event,
    baseStart,
    spanDays,
    durationMs,
    rangeStartKey,
    rangeEndKey,
    true,
    0
  );
  return out;
}

export function isAiTaskEvent(ev: Pick<CalendarEvent, "kind">): boolean {
  return ev.kind === "ai_task";
}

export function isCalendarEventEnabled(ev: Pick<CalendarEvent, "enabled">): boolean {
  return ev.enabled !== false;
}

export function filterCalendarEventsByKind(
  events: CalendarEvent[],
  filter: CalendarKindFilter
): CalendarEvent[] {
  if (filter === "all") return events;
  return events.filter((ev) => (isAiTaskEvent(ev) ? "ai_task" : "event") === filter);
}

export function formatDateTimeRu(iso?: string | null): string {
  if (!iso) return "";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toLocaleString("ru-RU", {
    day: "numeric",
    month: "short",
    hour: "2-digit",
    minute: "2-digit",
  });
}

export function formatRunStatusRu(status?: string | null): string {
  switch (status) {
    case "spawning":
      return "Запуск…";
    case "triggered":
      return "Запущена";
    case "skipped_busy":
      return "Пропущена (воркер занят)";
    case "error":
      return "Ошибка запуска";
    default:
      return status || "";
  }
}

export function buildCalendarPayloadFromDraft(
  draft: CalendarEventDraft
): { ok: true; payload: CalendarEventInput } | { ok: false; error: string } {
  const isAiTask = draft.kind === "ai_task";
  const title = draft.title.trim();
  if (!title) {
    return {
      ok: false,
      error: isAiTask ? "Укажите название задачи" : "Укажите название события",
    };
  }

  const taskPrompt = draft.taskPrompt.trim();
  if (isAiTask && !taskPrompt) {
    return { ok: false, error: "Укажите промпт для фоновой задачи ИИ" };
  }

  let startAt = "";
  let endAt: string | null = null;
  if (draft.allDay) {
    if (!draft.startDate.trim()) {
      return { ok: false, error: "Укажите дату начала" };
    }
    startAt = draft.startDate.trim();
    if (!isAiTask) {
      endAt = draft.endDate.trim() ? draft.endDate.trim() : null;
      if (endAt && endAt < startAt) {
        return { ok: false, error: "Дата окончания не может быть раньше даты начала" };
      }
    }
  } else {
    const startIso = localDateTimeInputToUtcIso(draft.startDateTime);
    if (!startIso) {
      return { ok: false, error: "Укажите корректные дату и время начала" };
    }
    startAt = startIso;
    if (draft.endDateTime.trim()) {
      const endIso = localDateTimeInputToUtcIso(draft.endDateTime);
      if (!endIso) {
        return { ok: false, error: "Укажите корректные дату и время окончания" };
      }
      if (new Date(endIso).getTime() < new Date(startIso).getTime()) {
        return {
          ok: false,
          error: isAiTask
            ? "Окончание окна не может быть раньше начала"
            : "Время окончания не может быть раньше начала",
        };
      }
      endAt = endIso;
    }
  }

  const rrule =
    draft.rrulePreset === "__custom__"
      ? draft.customRrule.trim() || null
      : draft.rrulePreset || null;

  if (isAiTask && !draft.allDay && endAt && rrule) {
    const windowMs = new Date(endAt).getTime() - new Date(startAt).getTime();
    const minGapMs = minRruleIntervalMs(rrule);
    if (windowMs > 0 && minGapMs !== null && windowMs >= minGapMs) {
      return {
        ok: false,
        error: "Длительность окна запуска должна быть меньше интервала повторения",
      };
    }
  }

  return {
    ok: true,
    payload: {
      kind: draft.kind,
      title,
      task_prompt: isAiTask ? taskPrompt : null,
      enabled: isAiTask ? draft.enabled : true,
      description: draft.description,
      start_at: startAt,
      end_at: endAt,
      all_day: draft.allDay,
      rrule,
      location: isAiTask ? null : draft.location.trim() || null,
      color: draft.color || null,
    },
  };
}

function resolveDraftRrule(draft: CalendarEventDraft): string | null {
  return draft.rrulePreset === "__custom__"
    ? draft.customRrule.trim() || null
    : draft.rrulePreset || null;
}

/**
 * Build a PATCH payload for editing an existing event, omitting schedule fields
 * (`start_at`, `end_at`, `all_day`, `rrule`) that the user did not modify so
 * non-zero seconds and backend `last_run_slot` / `next_run_at` state stay intact.
 */
export function buildCalendarPatchFromDraft(
  draft: CalendarEventDraft,
  initialDraft: CalendarEventDraft
): { ok: true; payload: Partial<CalendarEventInput> } | { ok: false; error: string } {
  const built = buildCalendarPayloadFromDraft(draft);
  if (!built.ok) return built;

  const payload: Partial<CalendarEventInput> = { ...built.payload };
  const allDayChanged = draft.allDay !== initialDraft.allDay;
  const startChanged =
    allDayChanged ||
    (draft.allDay
      ? draft.startDate.trim() !== initialDraft.startDate.trim()
      : draft.startDateTime.trim() !== initialDraft.startDateTime.trim());
  const endChanged =
    allDayChanged ||
    draft.kind !== initialDraft.kind ||
    (draft.allDay
      ? draft.endDate.trim() !== initialDraft.endDate.trim()
      : draft.endDateTime.trim() !== initialDraft.endDateTime.trim());
  const rruleChanged = resolveDraftRrule(draft) !== resolveDraftRrule(initialDraft);

  if (!allDayChanged) delete payload.all_day;
  if (!startChanged) delete payload.start_at;
  if (!endChanged) delete payload.end_at;
  if (!rruleChanged) delete payload.rrule;

  return { ok: true, payload };
}

export function buildSubscriptionUrls(
  feedPath: string,
  origin: string
): { httpUrl: string; webcalUrl: string; isLocalOrPrivate: boolean } {
  const cleanOrigin = origin.replace(/\/+$/, "");
  const cleanPath = feedPath.startsWith("/") ? feedPath : `/${feedPath}`;
  const httpUrl = `${cleanOrigin}${cleanPath}`;
  const webcalUrl = httpUrl.replace(/^https?:\/\//i, "webcal://");
  let isLocalOrPrivate = false;
  try {
    const host = new URL(httpUrl).hostname.toLowerCase().replace(/^\[|\]$/g, "");
    isLocalOrPrivate =
      host === "localhost" ||
      host === "127.0.0.1" ||
      host === "::1" ||
      host.endsWith(".local") ||
      host.startsWith("192.168.") ||
      host.startsWith("10.") ||
      /^172\.(1[6-9]|2\d|3[0-1])\./.test(host);
  } catch {
    isLocalOrPrivate = true;
  }
  return { httpUrl, webcalUrl, isLocalOrPrivate };
}
