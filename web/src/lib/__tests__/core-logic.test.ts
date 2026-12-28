import { describe, expect, it } from "vitest";
import {
  buildApiUrl,
  buildRequestHeaders,
  dbMessageToTranscriptEntry,
} from "@/lib/api";
import {
  enrichLiveTranscriptEntries,
  mergeLiveTranscript,
  shouldApplyLedPanel,
  upsertTranscriptEntry,
} from "@/hooks/useEngramCore";
import {
  formatCloseReason,
  FTS_SNIPPET_HIGHLIGHT_END,
  FTS_SNIPPET_HIGHLIGHT_START,
  parseHighlightedSnippet,
} from "@/components/ThreadHistoryDialog";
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

  it("caps transcript to 150 entries FIFO and drops orphan leading divider", () => {
    let list: TranscriptEntry[] = [];
    for (let i = 0; i < 155; i++) {
      list = upsertTranscriptEntry(list, {
        id: `m-${i}`,
        role: "user",
        text: `msg ${i}`,
      });
    }
    expect(list).toHaveLength(150);
    expect(list[0].id).toBe("m-5");
    expect(list[149].id).toBe("m-154");

    // Appending divider on empty feed is a no-op; consecutive dividers collapse into the latest
    expect(
      upsertTranscriptEntry([], {
        id: "divider-empty",
        role: "system",
        kind: "thread_divider",
        text: "Новый тред",
      })
    ).toEqual([]);
    const withDiv1 = upsertTranscriptEntry(
      [{ id: "m-a", role: "user", text: "Привет" }],
      { id: "divider-thr-1", role: "system", kind: "thread_divider", text: "Новый тред" }
    );
    const withDiv2 = upsertTranscriptEntry(withDiv1, {
      id: "divider-thr-2",
      role: "system",
      kind: "thread_divider",
      text: "Новый тред",
    });
    expect(withDiv2.map((e) => e.id)).toEqual(["m-a", "divider-thr-2"]);
  });

  it("preserves older loaded pages and rich tool payloads across SSE reconnects until thread changes", () => {
    const older: TranscriptEntry[] = Array.from({ length: 5 }, (_, i) => ({
      id: `old-${i}`,
      seq: i + 1,
      role: "user",
      text: `older ${i}`,
      timestamp: `2026-12-25T10:00:0${i}Z`,
    }));
    const currentRich: TranscriptEntry = {
      id: "m-live-1",
      seq: 6,
      role: "assistant",
      text: "Включил джаз",
      timestamp: "2026-12-25T10:01:00Z",
      thinking: [
        {
          id: "call-1",
          label: "media_play",
          status: "completed",
          duration_ms: 210,
          args_json: '{"query":"jazz"}',
          result_preview: '{"ok":true}',
        },
      ],
    };
    const prev = [...older, currentRich];

    // Empty snapshot on restart must not wipe existing view
    expect(
      mergeLiveTranscript(prev, [], { threadChanged: false, keepOlderLoaded: true })
    ).toEqual(prev);

    // Light SSE reconnect snapshot preserves older pages & DB tool payloads
    const reconnected = mergeLiveTranscript(
      prev,
      [
        {
          id: "m-live-1",
          role: "assistant",
          text: "Включил джаз",
          timestamp: "2026-12-25T10:01:00Z",
          thinking: [{ id: "call-1", label: "media_play", status: "completed", duration_ms: 210 }],
        },
        {
          id: "m-live-2",
          role: "user",
          text: "Сделай потише",
          timestamp: "2026-12-25T10:02:00Z",
        },
      ],
      { threadChanged: false, keepOlderLoaded: true }
    );
    expect(reconnected).toHaveLength(7);
    expect(reconnected[0].id).toBe("old-0");
    expect(reconnected[5].seq).toBe(6);
    expect(reconnected[5].thinking?.[0].args_json).toBe('{"query":"jazz"}');
    expect(reconnected[6].id).toBe("m-live-2");

    // Thread change preserves prior history and appends divider + new thread messages cleanly
    const rotated = mergeLiveTranscript(
      reconnected,
      [
        {
          id: "divider-thr-2",
          role: "system",
          kind: "thread_divider",
          text: "Новый тред",
          timestamp: "2026-12-25T10:03:00Z",
        },
        {
          id: "m-new-1",
          role: "user",
          text: "Новая тема",
          timestamp: "2026-12-25T10:03:05Z",
        },
      ],
      { threadChanged: true, keepOlderLoaded: false }
    );
    expect(rotated.map((m) => m.id)).toEqual([
      "old-0",
      "old-1",
      "old-2",
      "old-3",
      "old-4",
      "m-live-1",
      "m-live-2",
      "divider-thr-2",
      "m-new-1",
    ]);

    // Consecutive dividers across repeated empty rotations collapse to one without duplicating
    const doubleRotated = mergeLiveTranscript(
      [
        ...reconnected,
        {
          id: "divider-thr-2",
          role: "system",
          kind: "thread_divider",
          text: "Новый тред",
        },
      ],
      [
        {
          id: "divider-thr-3",
          role: "system",
          kind: "thread_divider",
          text: "Новый тред",
        },
      ],
      { threadChanged: true, keepOlderLoaded: false }
    );
    expect(doubleRotated.filter((m) => m.kind === "thread_divider")).toHaveLength(1);
    expect(doubleRotated[doubleRotated.length - 1].id).toBe("divider-thr-3");

    // Cap enforcement still applies when !keepOlderLoaded
    const manyNew: TranscriptEntry[] = Array.from({ length: 155 }, (_, i) => ({
      id: `rot-${i}`,
      role: "user",
      text: `rotated ${i}`,
    }));
    const rotatedCapped = mergeLiveTranscript(reconnected, manyNew, {
      threadChanged: true,
      keepOlderLoaded: false,
    });
    expect(rotatedCapped).toHaveLength(150);
    expect(rotatedCapped[0].id).toBe("rot-5");
    expect(rotatedCapped[149].id).toBe("rot-154");
  });

  it("reconciles interrupted entries and deduplicates matching role+timestamp+text across reconnects", () => {
    const prev: TranscriptEntry[] = [
      {
        id: "db-m-1",
        seq: 10,
        role: "assistant",
        text: "Включил свет в гостиной",
        timestamp: "2026-12-25T10:05:00Z",
        thinking: [
          {
            id: "call-light",
            label: "light_on",
            status: "completed",
            args_json: '{"room":"living"}',
            result_preview: '{"ok":true}',
          },
        ],
      },
      {
        id: "interrupted-t9",
        role: "assistant",
        text: "Проверяю погоду",
        turn_id: "t9",
        interrupted: true,
      },
    ];

    const merged = mergeLiveTranscript(
      prev,
      [
        {
          id: "sse-m-1",
          role: "assistant",
          text: "Включил свет в гостиной",
          timestamp: "2026-12-25T10:05:00Z",
          thinking: [{ id: "call-light", label: "light_on", status: "completed" }],
        },
        {
          id: "final-t9",
          role: "assistant",
          text: "Проверяю погоду: в Москве +5.",
          turn_id: "t9",
          timestamp: "2026-12-25T10:05:05Z",
        },
      ],
      { threadChanged: false, keepOlderLoaded: false }
    );

    expect(merged).toHaveLength(2);
    expect(merged[0].seq).toBe(10);
    expect(merged[0].thinking?.[0].args_json).toBe('{"room":"living"}');
    expect(merged[1].id).toBe("final-t9");
    expect(merged[1].interrupted).toBeUndefined();
  });

  it("enriches live transcript by shared msg_ ID and deduplicates sec-vs-ms timestamps without duplication", () => {
    const liveFromStateStore: TranscriptEntry[] = [
      {
        id: "msg_00112233445566778899aabbccddeeff",
        role: "user",
        text: "Включи джаз",
        timestamp: "2026-12-25T10:05:00Z",
      },
      {
        id: "legacy-10ch",
        role: "assistant",
        text: "Включаю спокойный джаз",
        timestamp: "2026-12-25T10:05:02Z",
        thinking: [{ id: "call-1", label: "media_play", status: "completed" }],
      },
    ];

    const fromSqlite: TranscriptEntry[] = [
      {
        id: "msg_older00000000000000000000000000",
        seq: 1,
        role: "user",
        text: "Привет",
        timestamp: "2026-12-25T10:00:00.123Z",
      },
      {
        id: "msg_00112233445566778899aabbccddeeff",
        seq: 2,
        role: "user",
        text: "Включи джаз",
        timestamp: "2026-12-25T10:05:00.456Z",
      },
      {
        id: "msg_ffeeddccbbaa99887766554433221100",
        seq: 3,
        role: "assistant",
        text: "Включаю спокойный джаз",
        timestamp: "2026-12-25T10:05:02.789Z",
        thinking: [
          {
            id: "call-1",
            label: "media_play",
            status: "completed",
            args_json: '{"query":"calm jazz"}',
            result_preview: '{"ok":true}',
          },
        ],
      },
    ];

    const enriched = enrichLiveTranscriptEntries(liveFromStateStore, fromSqlite);
    expect(enriched).toHaveLength(3);
    expect(enriched.map((m) => m.seq)).toEqual([1, 2, 3]);
    expect(enriched[2].thinking?.[0].args_json).toBe('{"query":"calm jazz"}');
    expect(enriched[2].thinking?.[0].result_preview).toBe('{"ok":true}');

    // Also verify mergeLiveTranscript deduplicates second vs millisecond timestamps on SSE reconnect
    const reconnected = mergeLiveTranscript(
      [fromSqlite[2]],
      [liveFromStateStore[1]],
      { threadChanged: false, keepOlderLoaded: false }
    );
    expect(reconnected).toHaveLength(1);
    expect(reconnected[0].seq).toBe(3);
    // Verify enrichLiveTranscriptEntries places missing active-thread messages after the last divider
    const crossThreadLive: TranscriptEntry[] = [
      { id: "old-1", role: "user", text: "Из старого треда", timestamp: "2026-12-25T09:00:00Z" },
      { id: "divider-thr-2", role: "system", kind: "thread_divider", text: "Новый тред" },
      { id: "new-2", role: "assistant", text: "Ответ", timestamp: "2026-12-25T10:05:02Z" },
    ];
    const activeDbPage: TranscriptEntry[] = [
      { id: "new-1", seq: 11, role: "user", text: "Новый вопрос", timestamp: "2026-12-25T10:05:00Z" },
      { id: "new-2", seq: 12, role: "assistant", text: "Ответ", timestamp: "2026-12-25T10:05:02Z" },
    ];
    const enrichedCross = enrichLiveTranscriptEntries(crossThreadLive, activeDbPage);
    expect(enrichedCross.map((m) => m.id)).toEqual(["old-1", "divider-thr-2", "new-1", "new-2"]);
  });

  it("maps machine-code close reasons and parses FTS5 PUA highlight markers without bracket collisions", () => {
    expect(formatCloseReason("idle_accumulated: idle 600s (turns=15)")).toBe("По простою");
    expect(formatCloseReason("stale_idle: stale idle 4h >= 4h")).toBe("Долгий простой");
    expect(formatCloseReason("max_age_hours: age 24h >= 24h")).toBe("По возрасту");
    expect(formatCloseReason("max_turns: turns 100 >= 100")).toBe("Лимит ходов");
    expect(formatCloseReason("max_tokens: effective_tokens 320000 >= 320000")).toBe(
      "Лимит токенов"
    );
    expect(formatCloseReason("compact_cooldown_escalated: effective_tokens 170000")).toBe(
      "Ротация"
    );
    expect(formatCloseReason("compact_failed: compact_turns: turns_since_compact 40 >= 40")).toBe(
      "Ротация"
    );

    const raw = `Ключ [REDACTED] и массив [1, 2] с ${FTS_SNIPPET_HIGHLIGHT_START}совпадением${FTS_SNIPPET_HIGHLIGHT_END} тут`;
    expect(parseHighlightedSnippet(raw)).toEqual([
      { text: "Ключ [REDACTED] и массив [1, 2] с ", highlighted: false },
      { text: "совпадением", highlighted: true },
      { text: " тут", highlighted: false },
    ]);
  });

  it("maps SQLite ThreadMessageRecord with tool calls into TranscriptEntry", () => {
    const mapped = dbMessageToTranscriptEntry({
      seq: 42,
      id: "db-m-42",
      thread_id: "thr_1",
      turn_id: "turn-9",
      role: "assistant",
      kind: "message",
      channel: "web_text",
      content: "Готово",
      reasoning_summary: "Проверил статус",
      choices_json: null,
      task_ref_json: null,
      interrupted: false,
      latency_json: JSON.stringify({ total_ms: 850 }),
      created_at_ms: 1700000000000,
      tool_calls: [
        {
          id: 7,
          thread_id: "thr_1",
          turn_id: "turn-9",
          message_seq: 42,
          call_id: "tc-7",
          kind: "tool",
          name: "media_control",
          args_json: '{"action":"pause"}',
          result_preview: '{"paused":true}',
          status: "completed",
          started_at_ms: 1699999999000,
          finished_at_ms: 1699999999120,
          duration_ms: 120,
        },
      ],
    });
    expect(mapped.seq).toBe(42);
    expect(mapped.latency_ms).toBe(850);
    expect(mapped.thinking?.[0].args_json).toBe('{"action":"pause"}');
    expect(mapped.thinking?.[0].result_preview).toBe('{"paused":true}');
    expect(mapped.thinking?.[0].duration_ms).toBe(120);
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
      target: "engram_core::opencode::client",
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
