import type { TtsChunkerSettings } from "@/types/engram";

export const DEFAULT_TTS_CHUNKER_SETTINGS: TtsChunkerSettings = {
  min_first_chars: 28,
  min_first_words: 4,
  min_next_chars: 12,
  clause_split_chars: 80,
  short_message_max_chars: 60,
};

const MIN_TAIL_CHARS = 15;

let cachedChunkerSettings: TtsChunkerSettings | null = null;

export function getCachedTtsChunkerSettings(): TtsChunkerSettings | null {
  return cachedChunkerSettings;
}

export function setCachedTtsChunkerSettings(
  next: Partial<TtsChunkerSettings> | null | undefined
): TtsChunkerSettings {
  if (!next) {
    cachedChunkerSettings = null;
    return DEFAULT_TTS_CHUNKER_SETTINGS;
  }
  cachedChunkerSettings = resolveOptions(next);
  return cachedChunkerSettings;
}

function clampInt(value: number | undefined, fallback: number, min: number, max: number): number {
  if (typeof value !== "number" || !Number.isFinite(value)) return fallback;
  return Math.max(min, Math.min(max, Math.round(value)));
}

function resolveOptions(options?: Partial<TtsChunkerSettings>): TtsChunkerSettings {
  const d = DEFAULT_TTS_CHUNKER_SETTINGS;
  return {
    min_first_chars: clampInt(options?.min_first_chars, d.min_first_chars, 10, 150),
    min_first_words: clampInt(options?.min_first_words, d.min_first_words, 1, 12),
    min_next_chars: clampInt(options?.min_next_chars, d.min_next_chars, 10, 250),
    clause_split_chars: clampInt(options?.clause_split_chars, d.clause_split_chars, 30, 350),
    short_message_max_chars: clampInt(
      options?.short_message_max_chars,
      d.short_message_max_chars,
      20,
      300
    ),
  };
}

const STRONG_TERMINATORS = new Set([".", "!", "?", "…", "\n"]);
const PUNCT_CONTINUATION = new Set([".", "!", "?", "…"]);
const CLOSING_QUOTES = new Set(['"', "»", ")", "]"]);
const CLAUSE_BREAKS = new Set([",", ";", ":", "—", "–", "|", "•", ")"]);
const WORD_CHAR_RE = /[\p{L}\p{N}]/u;

function isAsciiDigit(ch: string | undefined): boolean {
  return ch !== undefined && ch >= "0" && ch <= "9";
}

function isDecimalSep(s: string, idx: number): boolean {
  return isAsciiDigit(s[idx - 1]) && isAsciiDigit(s[idx + 1]);
}

function countWords(s: string): number {
  let count = 0;
  for (const token of s.split(/\s+/)) {
    if (token && WORD_CHAR_RE.test(token)) {
      count += 1;
    }
  }
  return count;
}

function strongBreakEnd(s: string, idx: number): number | null {
  const ch = s[idx];
  if (!STRONG_TERMINATORS.has(ch)) return null;
  if (ch === "\n") return idx + 1;

  let end = idx + 1;
  while (end < s.length && PUNCT_CONTINUATION.has(s[end])) end += 1;
  while (end < s.length && CLOSING_QUOTES.has(s[end])) end += 1;

  if (ch === "." && end - idx === 1 && isDecimalSep(s, idx)) return null;
  if (end < s.length && !/\s/.test(s[end])) return null;
  return end;
}

function clauseBreakEnd(s: string, idx: number): number | null {
  const ch = s[idx];
  if (!CLAUSE_BREAKS.has(ch)) return null;
  if (ch === "," && isDecimalSep(s, idx)) return null;

  const end = idx + 1;
  if (ch !== "•" && ch !== "|" && end < s.length && !/\s/.test(s[end])) return null;
  return end;
}

function hasUsableTail(s: string, end: number, minTail: number): boolean {
  return s.slice(end).trim().length >= minTail;
}

function findFirstChunkSplit(s: string, opts: TtsChunkerSettings, minTail: number): number | null {
  for (let i = 0; i < s.length; i++) {
    const end = strongBreakEnd(s, i) ?? clauseBreakEnd(s, i);
    if (end !== null && end >= opts.min_first_chars) {
      if (!hasUsableTail(s, end, minTail)) return null;
      if (countWords(s.slice(0, end)) >= opts.min_first_words) {
        return end;
      }
    }
  }
  return null;
}

function findNextChunkSplit(s: string, opts: TtsChunkerSettings, minTail: number): number | null {
  let strongEnd: number | null = null;
  for (let i = 0; i < s.length; i++) {
    const end = strongBreakEnd(s, i);
    if (end !== null && end >= opts.min_next_chars && hasUsableTail(s, end, minTail)) {
      strongEnd = end;
      break;
    }
  }

  if (strongEnd !== null && strongEnd <= opts.clause_split_chars) {
    return strongEnd;
  }

  const upper = strongEnd ?? s.length;
  if (upper > opts.clause_split_chars) {
    for (let i = opts.clause_split_chars; i < upper; i++) {
      const end = clauseBreakEnd(s, i);
      if (end !== null && hasUsableTail(s, end, minTail)) {
        return end;
      }
    }
  }

  return strongEnd;
}

/**
 * Split a long chat message into natural TTS chunks:
 * - Short messages (<= short_message_max_chars) stay a single chunk.
 * - First chunk splits early on clause/sentence punctuation (>= min_first_chars & >= min_first_words)
 *   so playback begins fast while chunk 2 prefetches.
 * - Subsequent chunks split on sentence terminators (>= min_next_chars) or clause breaks past clause_split_chars.
 */
export function splitTextForTts(text: string, options?: Partial<TtsChunkerSettings>): string[] {
  const trimmed = text.trim();
  if (!trimmed) return [];
  const opts = resolveOptions(options);
  if (trimmed.length <= opts.short_message_max_chars) return [trimmed];

  const minTail = Math.min(MIN_TAIL_CHARS, opts.min_next_chars);
  const chunks: string[] = [];
  let rest = trimmed;
  while (rest.length > 0) {
    const split =
      chunks.length === 0
        ? findFirstChunkSplit(rest, opts, minTail)
        : findNextChunkSplit(rest, opts, minTail);
    if (split === null) {
      chunks.push(rest);
      break;
    }
    const head = rest.slice(0, split).trim();
    const tail = rest.slice(split).trim();
    if (!head || !tail) {
      chunks.push(rest);
      break;
    }
    chunks.push(head);
    rest = tail;
  }
  return chunks;
}
