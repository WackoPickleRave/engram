import { describe, expect, it } from "vitest";
import { buildApiUrl, buildRequestHeaders } from "@/lib/api";
import {
  shouldApplyLedPanel,
  upsertTranscriptEntry,
} from "@/hooks/useEngramCore";
import { formatLedSummary, hexToRgb, rgbToHex } from "@/lib/format";
import {
  appendLogEntry,
  compactLogTarget,
  filterLogEntries,
  parseSseBuffer,
} from "@/lib/logs";
import type { LedPanel, LogEntry, TranscriptEntry } from "@/types/engram";

describe("api helpers", () => {
  it("appends demo=degraded cleanly with or without existing query params", () => {
    expect(buildApiUrl("/api/status", false)).toBe("/api/status");
    expect(buildApiUrl("/api/status", true)).toBe("/api/status?demo=degraded");
    expect(buildApiUrl("/api/memory/note?path=a.md", true)).toBe(
      "/api/memory/note?path=a.md&demo=degraded"
    );
  });

  it("attaches Bearer token and JSON content type when requested", () => {
    const h = buildRequestHeaders(true, "  secret-tok  ");
    expect(h.Accept).toBe("application/json");
    expect(h["Content-Type"]).toBe("application/json");
    expect(h.Authorization).toBe("Bearer secret-tok");
  });
});

describe("transcript & LED state reconciliation", () => {
  it("deduplicates synthetic interrupted entry when finalized assistant reply arrives", () => {
    const prev: TranscriptEntry[] = [
      {
        id: "interrupted-t1",
        role: "assistant",
        text: "Привет, я",
        turn_id: "t1",
        interrupted: true,
      },
    ];
    const next = upsertTranscriptEntry(prev, {
      id: "final-1",
      role: "assistant",
      text: "Привет, я здесь!",
      turn_id: "t1",
    });
    expect(next).toHaveLength(1);
    expect(next[0].id).toBe("final-1");
    expect(next[0].interrupted).toBeUndefined();
  });

  it("caps transcript to 60 entries FIFO", () => {
    let list: TranscriptEntry[] = [];
    for (let i = 0; i < 65; i++) {
      list = upsertTranscriptEntry(list, {
        id: `m-${i}`,
        role: "user",
        text: `msg ${i}`,
      });
    }
    expect(list).toHaveLength(60);
    expect(list[0].id).toBe("m-5");
    expect(list[59].id).toBe("m-64");
  });

  it("resolves LED panel conflicts by source and seq", () => {
    const base: LedPanel = {
      source: "live",
      seq: 10,
      on: true,
      voice_indication: true,
      brightness: 0.8,
      led_speed: 1,
      rgb: [1, 1, 1],
      effect: "Ripple",
      available_effects: ["Ripple"],
      music_visualization: "None",
      available_music_visualizations: ["None"],
    };
    expect(shouldApplyLedPanel(base, { ...base, seq: 9 })).toBe(false);
    expect(shouldApplyLedPanel(base, { ...base, seq: 11 })).toBe(true);
    expect(shouldApplyLedPanel(base, { ...base, source: "offline", seq: 1 })).toBe(true);
  });
});

describe("LED formatting & color helpers", () => {
  it("round-trips RGB floats and hex", () => {
    const rgb = hexToRgb("#ff8000");
    expect(rgbToHex(rgb)).toBe("#ff8000");
  });

  it("formats LED summary for offline, off, and active states", () => {
    const panel: LedPanel = {
      source: "live",
      on: true,
      voice_indication: true,
      brightness: 0.75,
      led_speed: 1.5,
      illuminance_lx: 42.4,
      rgb: [1, 1, 1],
      effect: "Waves",
      available_effects: [],
      music_visualization: "None",
      available_music_visualizations: [],
    };
    expect(formatLedSummary(panel)).toBe("Waves · 75% · 1.50× · 42 лк");
    expect(formatLedSummary({ ...panel, on: false })).toBe("Панель выключена");
    expect(formatLedSummary({ ...panel, source: "offline" })).toBe("Станция недоступна");
  });
});

describe("logs SSE parser & filtering", () => {
  it("parses complete SSE events across chunk boundaries and skips comments", () => {
    const chunk1 = ":keepalive\n\nevent: log\ndata: {\"seq\":1}\n\nevent: log\ndata: {\"seq\":";
    const first = parseSseBuffer(chunk1);
    expect(first.events).toEqual([{ event: "log", data: "{\"seq\":1}" }]);
    expect(first.rest).toBe("event: log\ndata: {\"seq\":");

    const second = parseSseBuffer(first.rest + "2}\n\n");
    expect(second.events).toEqual([{ event: "log", data: "{\"seq\":2}" }]);
    expect(second.rest).toBe("");
  });

  it("deduplicates by seq, caps ring buffer, and filters by severity and query", () => {
    let entries: LogEntry[] = [];
    const e1: LogEntry = {
      seq: 1,
      timestamp: "2026-12-08T08:00:00.000Z",
      level: "INFO",
      target: "engram_core::dialogue::fsm",
      source: "core",
      message: "turn started",
    };
    const e2: LogEntry = {
      seq: 2,
      timestamp: "2026-12-08T08:00:01.000Z",
      level: "WARN",
      target: "engram_core::media_client",
      source: "core",
      message: "ducking timeout",
    };
    const e3: LogEntry = {
      seq: 3,
      timestamp: "2026-12-08T08:00:02.000Z",
      level: "ERROR",
      target: "engram_core::codex::rpc_client",
      source: "core",
      message: "rpc disconnect",
    };

    entries = appendLogEntry(entries, e1, 2);
    entries = appendLogEntry(entries, e1, 2);
    entries = appendLogEntry(entries, e2, 2);
    entries = appendLogEntry(entries, e3, 2);
    expect(entries.map((e) => e.seq)).toEqual([2, 3]);

    expect(
      filterLogEntries([e1, e2, e3], { minLevel: "warn", query: "" }).map((e) => e.seq)
    ).toEqual([2, 3]);
    expect(
      filterLogEntries([e1, e2, e3], { minLevel: "all", query: "dialogue::fsm" }).map(
        (e) => e.seq
      )
    ).toEqual([1]);
    expect(compactLogTarget("engram_core::dialogue::fsm")).toBe("dialogue::fsm");
    expect(compactLogTarget("engram_core")).toBe("core");
  });
});
