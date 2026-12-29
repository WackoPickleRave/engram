import type { CalendarEvent } from "@/types/engram";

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
  for (const part of rrule.toUpperCase().split(";")) {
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
  const timeLabel = formatTimeRange(occStart, occEnd);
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
