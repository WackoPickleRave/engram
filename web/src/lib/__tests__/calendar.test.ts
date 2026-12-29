import { afterEach, describe, expect, it, vi } from "vitest";
import { downloadCalendarIcs, runCalendarAiTask, setStoredToken } from "@/lib/api";
import {
  buildCalendarPatchFromDraft,
  buildCalendarPayloadFromDraft,
  buildMonthGridDays,
  buildSubscriptionUrls,
  describeRruleRu,
  expandEventOccurrences,
  filterCalendarEventsByKind,
  formatLocalDateKey,
  formatRandomWindowLabel,
  formatRunStatusRu,
  hasAiTaskRandomWindow,
  isAiTaskEvent,
  localDateTimeInputToUtcIso,
  utcIsoToLocalDateTimeInput,
  type CalendarEventDraft,
} from "@/lib/calendar";
import type { CalendarEvent } from "@/types/engram";

function makeEvent(overrides: Partial<CalendarEvent>): CalendarEvent {
  return {
    id: "ev-1",
    title: "Событие",
    description: "",
    start_at: "2026-05-04T09:00:00Z",
    end_at: "2026-05-04T10:00:00Z",
    all_day: false,
    rrule: null,
    location: null,
    color: "orange",
    created_by: "user",
    created_at: "2026-05-01T00:00:00Z",
    updated_at: "2026-05-01T00:00:00Z",
    ...overrides,
  };
}

describe("calendar date & recurrence helpers", () => {
  it("builds a Monday-first month grid covering all days of the month", () => {
    // May 2026 starts on Friday (May 1) and has 31 days
    const days = buildMonthGridDays(2026, 4);
    expect(days.length).toBe(35);
    expect(days[0].getDay()).toBe(1); // Monday
    expect(formatLocalDateKey(days[0])).toBe("2026-04-27");
    expect(formatLocalDateKey(days[days.length - 1])).toBe("2026-05-31");
  });

  it("round-trips local datetime-local values through UTC RFC3339", () => {
    const localInput = "2026-05-15T14:30";
    const utc = localDateTimeInputToUtcIso(localInput);
    expect(utc).toBeTruthy();
    expect(utc!.endsWith("Z")).toBe(true);
    expect(utcIsoToLocalDateTimeInput(utc!)).toBe(localInput);
  });

  it("expands multi-day all-day events across each covered day", () => {
    const ev = makeEvent({
      all_day: true,
      start_at: "2026-05-10",
      end_at: "2026-05-12",
    });
    const occs = expandEventOccurrences(ev, new Date(2026, 4, 1), new Date(2026, 4, 31));
    expect(occs.map((o) => o.dateKey)).toEqual(["2026-05-10", "2026-05-11", "2026-05-12"]);
    expect(occs.every((o) => o.timeLabel === "Весь день")).toBe(true);
  });

  it("expands WEEKLY BYDAY rules with COUNT limit", () => {
    const ev = makeEvent({
      all_day: true,
      start_at: "2026-05-04", // Monday
      end_at: null,
      rrule: "FREQ=WEEKLY;BYDAY=MO,WE;COUNT=4",
    });
    const occs = expandEventOccurrences(ev, new Date(2026, 4, 1), new Date(2026, 4, 31));
    expect(occs.map((o) => o.dateKey)).toEqual([
      "2026-05-04",
      "2026-05-06",
      "2026-05-11",
      "2026-05-13",
    ]);
  });

  it("expands MONTHLY rules skipping months without the target day", () => {
    const ev = makeEvent({
      all_day: true,
      start_at: "2026-01-31",
      end_at: null,
      rrule: "FREQ=MONTHLY",
    });
    const occs = expandEventOccurrences(ev, new Date(2026, 0, 1), new Date(2026, 4, 31));
    expect(occs.map((o) => o.dateKey)).toEqual(["2026-01-31", "2026-03-31", "2026-05-31"]);
  });

  it("formats Russian recurrence labels and subscription URLs", () => {
    expect(describeRruleRu("FREQ=DAILY")).toBe("Ежедневно");
    expect(describeRruleRu("FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR")).toBe("По будням");
    expect(describeRruleRu("FREQ=WEEKLY;BYDAY=MO,WE")).toBe("Еженед. (Пн, Ср)");

    const pub = buildSubscriptionUrls("/api/calendar/feed.ics?token=abc", "https://engram.example.com");
    expect(pub.httpUrl).toBe("https://engram.example.com/api/calendar/feed.ics?token=abc");
    expect(pub.webcalUrl).toBe("webcal://engram.example.com/api/calendar/feed.ics?token=abc");
    expect(pub.isLocalOrPrivate).toBe(false);

    const lan = buildSubscriptionUrls("/api/calendar/feed.ics?token=abc", "http://192.168.1.20:8099");
    expect(lan.isLocalOrPrivate).toBe(true);
  });

  it("expands DAILY with INTERVAL and UNTIL date/UTC bounds", () => {
    const evDateUntil = makeEvent({
      all_day: true,
      start_at: "2026-05-01",
      end_at: null,
      rrule: "FREQ=DAILY;INTERVAL=2;UNTIL=20260507",
    });
    const occs = expandEventOccurrences(evDateUntil, new Date(2026, 4, 1), new Date(2026, 4, 31));
    expect(occs.map((o) => o.dateKey)).toEqual([
      "2026-05-01",
      "2026-05-03",
      "2026-05-05",
      "2026-05-07",
    ]);

    const evUtcUntil = makeEvent({
      all_day: false,
      start_at: "2026-05-01T10:00:00Z",
      end_at: "2026-05-01T11:00:00Z",
      rrule: "FREQ=DAILY;UNTIL=20260503T095959Z",
    });
    const utcOccs = expandEventOccurrences(evUtcUntil, new Date(2026, 4, 1), new Date(2026, 4, 10));
    expect(utcOccs.length).toBe(2);
  });

  it("expands WEEKLY INTERVAL=2 with and without BYDAY and leap-year all-day spans", () => {
    const biweekly = makeEvent({
      all_day: true,
      start_at: "2026-05-04", // Monday
      end_at: null,
      rrule: "FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,FR",
    });
    const biOccs = expandEventOccurrences(biweekly, new Date(2026, 4, 1), new Date(2026, 4, 31));
    expect(biOccs.map((o) => o.dateKey)).toEqual([
      "2026-05-04",
      "2026-05-08",
      "2026-05-18",
      "2026-05-22",
    ]);

    const leapSpan = makeEvent({
      all_day: true,
      start_at: "2028-02-28",
      end_at: "2028-03-01",
    });
    const leapOccs = expandEventOccurrences(leapSpan, new Date(2028, 1, 1), new Date(2028, 2, 10));
    expect(leapOccs.map((o) => o.dateKey)).toEqual(["2028-02-28", "2028-02-29", "2028-03-01"]);
  });

  it("keeps midnight-ending timed events on the start day and formats continuation pill prefixes cleanly", () => {
    const startMidnight = new Date(2026, 4, 10, 23, 0, 0).toISOString();
    const endMidnight = new Date(2026, 4, 11, 0, 0, 0).toISOString();
    const midnightEv = makeEvent({
      all_day: false,
      start_at: startMidnight,
      end_at: endMidnight,
    });
    const occs = expandEventOccurrences(midnightEv, new Date(2026, 4, 1), new Date(2026, 4, 31));
    expect(occs.map((o) => o.dateKey)).toEqual(["2026-05-10"]);
    expect(occs[0].timeLabel).toBe("23:00–00:00");
    expect(occs[0].pillPrefix).toBe("23:00 ");

    const overnightEv = makeEvent({
      all_day: false,
      start_at: new Date(2026, 4, 10, 23, 0, 0).toISOString(),
      end_at: new Date(2026, 4, 11, 1, 30, 0).toISOString(),
    });
    const overnightOccs = expandEventOccurrences(overnightEv, new Date(2026, 4, 1), new Date(2026, 4, 31));
    expect(overnightOccs.map((o) => o.dateKey)).toEqual(["2026-05-10", "2026-05-11"]);
    expect(overnightOccs[0].pillPrefix).toBe("23:00 ");
    expect(overnightOccs[1].pillPrefix).toBe("↳ ");
    expect(overnightOccs[1].timeLabel.startsWith("↳ ")).toBe(true);
  });

  it("fast-forwards 2020-start DAILY and WEEKLY;BYDAY rules into 2026-12 and handles COUNT > 2000", () => {
    const oldDaily = makeEvent({
      all_day: true,
      start_at: "2020-01-01",
      end_at: null,
      rrule: "FREQ=DAILY",
    });
    const decDaily = expandEventOccurrences(oldDaily, new Date(2026, 11, 1), new Date(2026, 11, 31));
    expect(decDaily.length).toBe(31);
    expect(decDaily[0].dateKey).toBe("2026-12-01");
    expect(decDaily[30].dateKey).toBe("2026-12-31");

    const oldWeekdays = makeEvent({
      all_day: true,
      start_at: "2020-01-01",
      end_at: null,
      rrule: "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR",
    });
    const decWeekdays = expandEventOccurrences(oldWeekdays, new Date(2026, 11, 1), new Date(2026, 11, 31));
    expect(decWeekdays.length).toBe(23); // Dec 2026 has 23 weekdays
    expect(decWeekdays[0].dateKey).toBe("2026-12-01");

    // COUNT=2600 daily from 2020-01-01 reaches into Feb 2027, so Dec 2026 is fully covered
    const highCountDaily = makeEvent({
      all_day: true,
      start_at: "2020-01-01",
      end_at: null,
      rrule: "FREQ=DAILY;COUNT=2600",
    });
    const decHighCount = expandEventOccurrences(highCountDaily, new Date(2026, 11, 1), new Date(2026, 11, 31));
    expect(decHighCount.length).toBe(31);

    // COUNT=2500 WEEKLY;BYDAY=MO,TU,WE,TH,FR from 2020-01-01 covers Dec 2026 (~1825 weekdays elapsed)
    const highCountByday = makeEvent({
      all_day: true,
      start_at: "2020-01-01",
      end_at: null,
      rrule: "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR;COUNT=2500",
    });
    const decHighByday = expandEventOccurrences(highCountByday, new Date(2026, 11, 1), new Date(2026, 11, 31));
    expect(decHighByday.length).toBe(23);
  });

  it("classifies IPv6 loopback [::1] as local and rejects invalid rollover datetimes", () => {
    const v6 = buildSubscriptionUrls("/api/calendar/feed.ics?token=abc", "http://[::1]:8099");
    expect(v6.isLocalOrPrivate).toBe(true);

    expect(localDateTimeInputToUtcIso("2026-02-31T10:00")).toBeNull();
    expect(localDateTimeInputToUtcIso("2026-04-31T09:00")).toBeNull();
  });

  it("filters events by kind and validates/converts ai_task vs event drafts", () => {
    const ev = makeEvent({ id: "e1", kind: "event" });
    const ai = makeEvent({
      id: "a1",
      kind: "ai_task",
      task_prompt: "Собери дайджест",
      enabled: false,
    });
    expect(isAiTaskEvent(ev)).toBe(false);
    expect(isAiTaskEvent(ai)).toBe(true);
    expect(filterCalendarEventsByKind([ev, ai], "all").map((x) => x.id)).toEqual(["e1", "a1"]);
    expect(filterCalendarEventsByKind([ev, ai], "event").map((x) => x.id)).toEqual(["e1"]);
    expect(filterCalendarEventsByKind([ev, ai], "ai_task").map((x) => x.id)).toEqual(["a1"]);
    expect(formatRunStatusRu("spawning")).toBe("Запуск…");
    expect(formatRunStatusRu("triggered")).toBe("Запущена");
    expect(formatRunStatusRu("skipped_busy")).toBe("Пропущена (воркер занят)");

    const baseDraft: CalendarEventDraft = {
      id: null,
      kind: "ai_task",
      title: "Утренняя сводка",
      taskPrompt: "   ",
      enabled: true,
      description: "Заметка",
      allDay: false,
      startDate: "2026-05-10",
      endDate: "",
      startDateTime: "2026-05-10T09:00",
      endDateTime: "2026-05-10T10:00",
      location: "Офис",
      color: "purple",
      rrulePreset: "FREQ=DAILY",
      customRrule: "",
    };

    const emptyPromptRes = buildCalendarPayloadFromDraft(baseDraft);
    expect(emptyPromptRes.ok).toBe(false);

    const validAiRes = buildCalendarPayloadFromDraft({
      ...baseDraft,
      taskPrompt: "  Проверь почту и кратко перечисли  ",
      enabled: false,
    });
    expect(validAiRes.ok).toBe(true);
    if (validAiRes.ok) {
      expect(validAiRes.payload.kind).toBe("ai_task");
      expect(validAiRes.payload.task_prompt).toBe("Проверь почту и кратко перечисли");
      expect(validAiRes.payload.enabled).toBe(false);
      expect(validAiRes.payload.end_at).toBe(localDateTimeInputToUtcIso("2026-05-10T10:00"));
      expect(validAiRes.payload.location).toBeNull();
      expect(validAiRes.payload.rrule).toBe("FREQ=DAILY");
    }

    const exactAiRes = buildCalendarPayloadFromDraft({
      ...baseDraft,
      taskPrompt: "Проверь почту",
      endDateTime: "",
    });
    expect(exactAiRes.ok).toBe(true);
    if (exactAiRes.ok) {
      expect(exactAiRes.payload.end_at).toBeNull();
    }

    // Window >= recurrence interval (24h for FREQ=DAILY) is rejected for ai_task
    const tooWideAiRes = buildCalendarPayloadFromDraft({
      ...baseDraft,
      taskPrompt: "Проверь почту",
      startDateTime: "2026-05-10T09:00",
      endDateTime: "2026-05-11T09:00",
      rrulePreset: "FREQ=DAILY",
    });
    expect(tooWideAiRes.ok).toBe(false);

    const validEventRes = buildCalendarPayloadFromDraft({
      ...baseDraft,
      kind: "event",
      taskPrompt: "игнорируется",
    });
    expect(validEventRes.ok).toBe(true);
    if (validEventRes.ok) {
      expect(validEventRes.payload.kind).toBe("event");
      expect(validEventRes.payload.task_prompt).toBeNull();
      expect(validEventRes.payload.enabled).toBe(true);
      expect(validEventRes.payload.location).toBe("Офис");
      expect(validEventRes.payload.end_at).toBeTruthy();
    }
  });

  it("omits unchanged schedule fields on PATCH so non-zero seconds and last_run_slot stay intact", () => {
    // Simulates an event created via MCP with non-zero seconds ("2026-05-11T09:00:30Z")
    // whose datetime-local input value is truncated to minutes ("2026-05-11T12:00").
    const initialDraft: CalendarEventDraft = {
      id: "ai-sec-30",
      kind: "ai_task",
      title: "Проверка",
      taskPrompt: "Старый промпт",
      enabled: true,
      description: "",
      allDay: false,
      startDate: "2026-05-11",
      endDate: "",
      startDateTime: utcIsoToLocalDateTimeInput("2026-05-11T09:00:30Z"),
      endDateTime: "",
      location: "",
      color: "purple",
      rrulePreset: "FREQ=DAILY",
      customRrule: "",
    };

    // Non-schedule edit (title + prompt only): start_at / end_at / all_day / rrule must be omitted
    const titlePatch = buildCalendarPatchFromDraft(
      { ...initialDraft, title: "Новое название", taskPrompt: "Новый промпт" },
      initialDraft
    );
    expect(titlePatch.ok).toBe(true);
    if (titlePatch.ok) {
      expect(titlePatch.payload.title).toBe("Новое название");
      expect(titlePatch.payload.task_prompt).toBe("Новый промпт");
      expect("start_at" in titlePatch.payload).toBe(false);
      expect("end_at" in titlePatch.payload).toBe(false);
      expect("all_day" in titlePatch.payload).toBe(false);
      expect("rrule" in titlePatch.payload).toBe(false);
    }

    // Schedule edit (changing startDateTime and rrule): modified fields are included
    const schedulePatch = buildCalendarPatchFromDraft(
      {
        ...initialDraft,
        startDateTime: "2026-05-11T15:30",
        rrulePreset: "FREQ=WEEKLY",
      },
      initialDraft
    );
    expect(schedulePatch.ok).toBe(true);
    if (schedulePatch.ok) {
      expect(schedulePatch.payload.start_at).toBe(localDateTimeInputToUtcIso("2026-05-11T15:30"));
      expect(schedulePatch.payload.rrule).toBe("FREQ=WEEKLY");
      expect("all_day" in schedulePatch.payload).toBe(false);
      expect("end_at" in schedulePatch.payload).toBe(false);
    }

    // Adding, modifying, and clearing endDateTime on an ai_task PATCH
    const windowedInitial: CalendarEventDraft = {
      ...initialDraft,
      startDateTime: "2026-05-11T09:00",
      endDateTime: "2026-05-11T12:00",
    };

    const modifiedEndPatch = buildCalendarPatchFromDraft(
      { ...windowedInitial, endDateTime: "2026-05-11T14:00" },
      windowedInitial
    );
    expect(modifiedEndPatch.ok).toBe(true);
    if (modifiedEndPatch.ok) {
      expect(modifiedEndPatch.payload.end_at).toBe(localDateTimeInputToUtcIso("2026-05-11T14:00"));
      expect("start_at" in modifiedEndPatch.payload).toBe(false);
    }

    const clearedEndPatch = buildCalendarPatchFromDraft(
      { ...windowedInitial, endDateTime: "" },
      windowedInitial
    );
    expect(clearedEndPatch.ok).toBe(true);
    if (clearedEndPatch.ok) {
      expect("end_at" in clearedEndPatch.payload).toBe(true);
      expect(clearedEndPatch.payload.end_at).toBeNull();
      expect("start_at" in clearedEndPatch.payload).toBe(false);
    }
  });

  it("formats random window labels for same-day and cross-midnight ai_task occurrences", () => {
    const startSameDay = new Date(2026, 4, 10, 9, 0, 0);
    const endSameDay = new Date(2026, 4, 10, 12, 0, 0);
    expect(formatRandomWindowLabel(startSameDay, endSameDay)).toBe("09:00–12:00 · случайно");

    const aiWindowEv = makeEvent({
      kind: "ai_task",
      all_day: false,
      start_at: startSameDay.toISOString(),
      end_at: endSameDay.toISOString(),
    });
    expect(hasAiTaskRandomWindow(aiWindowEv)).toBe(true);
    expect(hasAiTaskRandomWindow({ ...aiWindowEv, end_at: null })).toBe(false);
    expect(hasAiTaskRandomWindow({ ...aiWindowEv, kind: "event" })).toBe(false);

    const occs = expandEventOccurrences(aiWindowEv, new Date(2026, 4, 1), new Date(2026, 4, 31));
    expect(occs.length).toBe(1);
    expect(occs[0].timeLabel).toBe("09:00–12:00 · случайно");

    const crossStart = new Date(2026, 4, 10, 23, 0, 0);
    const crossEnd = new Date(2026, 4, 11, 2, 0, 0);
    const crossLabel = formatRandomWindowLabel(crossStart, crossEnd);
    expect(crossLabel.startsWith("23:00 → ")).toBe(true);
    expect(crossLabel.endsWith(", 02:00 · случайно")).toBe(true);

    // Multi-day window ending at exact midnight must show the actual end date (May 12), not May 11.
    const midnightMultiStart = new Date(2026, 4, 10, 23, 0, 0);
    const midnightMultiEnd = new Date(2026, 4, 12, 0, 0, 0);
    const midnightLabel = formatRandomWindowLabel(midnightMultiStart, midnightMultiEnd);
    expect(midnightLabel).toContain("12 мая, 00:00 · случайно");

    // COUNT=1 has no second occurrence, so a 48h window with DAILY;COUNT=1 is allowed.
    const countOnePayload = buildCalendarPayloadFromDraft({
      id: null,
      kind: "ai_task",
      title: "Once",
      description: "",
      taskPrompt: "Run once in 48h",
      enabled: true,
      location: "",
      allDay: false,
      startDate: "2026-05-10",
      endDate: "",
      startDateTime: "2026-05-10T09:00",
      endDateTime: "2026-05-12T09:00",
      rrulePreset: "__custom__",
      customRrule: "RRULE:FREQ=DAILY;COUNT=1",
      color: "orange",
    });
    expect("error" in countOnePayload).toBe(false);

    // RRULE: prefix is stripped before client-side interval check.
    const prefixedInvalid = buildCalendarPayloadFromDraft({
      id: null,
      kind: "ai_task",
      title: "Too wide",
      description: "",
      taskPrompt: "Run daily",
      enabled: true,
      location: "",
      allDay: false,
      startDate: "2026-05-10",
      endDate: "",
      startDateTime: "2026-05-10T09:00",
      endDateTime: "2026-05-11T10:00",
      rrulePreset: "__custom__",
      customRrule: "RRULE:FREQ=DAILY",
      color: "orange",
    });
    expect("error" in prefixedInvalid).toBe(true);
  });
});

describe("downloadCalendarIcs auth header handling", () => {
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("sends Bearer token and invokes onUnauthorized on 401", async () => {
    const store = new Map<string, string>();
    vi.stubGlobal("sessionStorage", {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => store.set(k, v),
      removeItem: (k: string) => store.delete(k),
    });
    setStoredToken("adm-tok-123");

    const fetchMock = vi.fn().mockResolvedValue({
      status: 401,
      ok: false,
    });
    vi.stubGlobal("fetch", fetchMock);

    const onUnauthorized = vi.fn();
    const res = await downloadCalendarIcs({ onUnauthorized });

    expect(res).toEqual({ ok: false, error: "unauthorized" });
    expect(onUnauthorized).toHaveBeenCalledTimes(1);
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/calendar/export.ics",
      expect.objectContaining({
        method: "GET",
        headers: expect.objectContaining({
          Accept: "text/calendar",
          Authorization: "Bearer adm-tok-123",
        }),
      })
    );
  });

  it("runCalendarAiTask posts with Bearer auth, handles 429 skipped_busy, and triggers onUnauthorized on 401", async () => {
    const store = new Map<string, string>();
    vi.stubGlobal("sessionStorage", {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => store.set(k, v),
      removeItem: (k: string) => store.delete(k),
    });
    setStoredToken("adm-run-tok");

    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce({
        status: 429,
        ok: false,
        headers: new Headers({ "content-type": "application/json" }),
        json: async () => ({
          ok: false,
          status: "skipped_busy",
          error: "worker_capacity_reached",
          message: "Уже выполняются две фоновые задачи",
        }),
      })
      .mockResolvedValueOnce({
        status: 401,
        ok: false,
        headers: new Headers({ "content-type": "application/json" }),
        json: async () => ({ ok: false, error: "unauthorized" }),
      });
    vi.stubGlobal("fetch", fetchMock);

    const onUnauthorized = vi.fn();
    const busyRes = await runCalendarAiTask("ai/task 1", { onUnauthorized });
    expect(busyRes.ok).toBe(false);
    expect(busyRes.status).toBe(429);
    expect(busyRes.data?.status).toBe("skipped_busy");
    expect(busyRes.data?.message).toBe("Уже выполняются две фоновые задачи");
    expect(onUnauthorized).not.toHaveBeenCalled();
    expect(fetchMock).toHaveBeenNthCalledWith(
      1,
      "/api/calendar/events/ai%2Ftask%201/run",
      expect.objectContaining({
        method: "POST",
        headers: expect.objectContaining({
          Authorization: "Bearer adm-run-tok",
        }),
      })
    );

    const unauthRes = await runCalendarAiTask("ai-1", { onUnauthorized });
    expect(unauthRes.ok).toBe(false);
    expect(unauthRes.unauthorized).toBe(true);
    expect(onUnauthorized).toHaveBeenCalledTimes(1);
  });
});
