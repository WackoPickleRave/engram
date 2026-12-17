import type { LogEntry, LogLevelFilter } from "@/types/engram";

export const MAX_CLIENT_LOG_ENTRIES = 1500;

const SEVERITY_RANK: Record<string, number> = {
  TRACE: 0,
  DEBUG: 1,
  INFO: 2,
  WARN: 3,
  WARNING: 3,
  ERROR: 4,
  ERR: 4,
};

export function logSeverityRank(level: string): number {
  return SEVERITY_RANK[(level || "").trim().toUpperCase()] ?? 2;
}

export function filterLogEntries(
  entries: LogEntry[],
  opts: { minLevel: LogLevelFilter; query: string }
): LogEntry[] {
  const minRank =
    opts.minLevel === "all" ? -1 : logSeverityRank(opts.minLevel);
  const needle = opts.query.trim().toLowerCase();

  return entries.filter((entry) => {
    if (minRank >= 0 && logSeverityRank(entry.level) < minRank) {
      return false;
    }
    if (needle) {
      const inMessage = entry.message.toLowerCase().includes(needle);
      const inTarget = entry.target.toLowerCase().includes(needle);
      const inLevel = entry.level.toLowerCase().includes(needle);
      if (!inMessage && !inTarget && !inLevel) {
        return false;
      }
    }
    return true;
  });
}

export function appendLogEntry(
  prev: LogEntry[],
  entry: LogEntry,
  maxEntries = MAX_CLIENT_LOG_ENTRIES
): LogEntry[] {
  if (prev.length > 0 && prev[prev.length - 1].seq === entry.seq) {
    return prev;
  }
  if (prev.some((item) => item.seq === entry.seq)) {
    return prev;
  }
  const next = [...prev, entry];
  if (next.length > maxEntries) {
    return next.slice(next.length - maxEntries);
  }
  return next;
}

export interface ParsedSseEvent {
  event: string;
  data: string;
}

export function parseSseBuffer(buffer: string): {
  events: ParsedSseEvent[];
  rest: string;
} {
  const normalized = buffer.replace(/\r\n/g, "\n");
  const blocks = normalized.split("\n\n");
  const rest = blocks.pop() ?? "";
  const events: ParsedSseEvent[] = [];

  for (const block of blocks) {
    if (!block.trim()) continue;
    let eventName = "message";
    const dataLines: string[] = [];
    for (const line of block.split("\n")) {
      if (!line || line.startsWith(":")) continue;
      const colonIdx = line.indexOf(":");
      const field = colonIdx >= 0 ? line.slice(0, colonIdx) : line;
      let value = colonIdx >= 0 ? line.slice(colonIdx + 1) : "";
      if (value.startsWith(" ")) value = value.slice(1);
      if (field === "event") {
        eventName = value || "message";
      } else if (field === "data") {
        dataLines.push(value);
      }
    }
    if (dataLines.length > 0) {
      events.push({ event: eventName, data: dataLines.join("\n") });
    }
  }

  return { events, rest };
}

export function formatLogTimestamp(iso?: string): string {
  if (!iso) return "--:--:--.---";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso.slice(11, 23) || iso;
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  const ss = String(d.getSeconds()).padStart(2, "0");
  const ms = String(d.getMilliseconds()).padStart(3, "0");
  return `${hh}:${mm}:${ss}.${ms}`;
}

export function compactLogTarget(target: string): string {
  const trimmed = (target || "").trim();
  if (!trimmed || trimmed === "engram_core") return "core";
  if (trimmed.startsWith("engram_core::")) {
    return trimmed.slice("engram_core::".length);
  }
  return trimmed;
}

export function formatLogsAsText(entries: LogEntry[]): string {
  return entries
    .map(
      (e) =>
        `${e.timestamp} ${e.level.padEnd(5, " ")} [${e.target}] ${e.message}`
    )
    .join("\n");
}
