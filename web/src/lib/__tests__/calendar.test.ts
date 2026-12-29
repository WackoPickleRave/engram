import { afterEach, describe, expect, it, vi } from "vitest";
import { downloadCalendarIcs, setStoredToken } from "@/lib/api";
import {
  buildMonthGridDays,
  buildSubscriptionUrls,
  describeRruleRu,
  expandEventOccurrences,
  formatLocalDateKey,
  localDateTimeInputToUtcIso,
  utcIsoToLocalDateTimeInput,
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
});
