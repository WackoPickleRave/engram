const SHORT_MESSAGE_LIMIT = 60;
const FIRST_CHUNK_MIN_CHARS = 30;
const FIRST_CHUNK_MIN_WORDS = 4;
const NEXT_CHUNK_TARGET_CHARS = 120;
const NEXT_CHUNK_SOFT_MAX_CHARS = 180;
const MIN_TAIL_CHARS = 15;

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

function hasUsableTail(s: string, end: number): boolean {
  return s.slice(end).trim().length >= MIN_TAIL_CHARS;
}

function findFirstChunkSplit(s: string): number | null {
  for (let i = 0; i < s.length; i++) {
    const end = strongBreakEnd(s, i) ?? clauseBreakEnd(s, i);
    if (end !== null && end >= FIRST_CHUNK_MIN_CHARS) {
      if (!hasUsableTail(s, end)) return null;
      if (countWords(s.slice(0, end)) >= FIRST_CHUNK_MIN_WORDS) {
        return end;
      }
    }
  }
  return null;
}

function findNextChunkSplit(s: string): number | null {
  if (s.length <= NEXT_CHUNK_TARGET_CHARS) return null;

  let lastStrongBeforeTarget: number | null = null;
  let firstStrongAfterTarget: number | null = null;
  for (let i = 0; i < s.length; i++) {
    const end = strongBreakEnd(s, i);
    if (end === null || !hasUsableTail(s, end)) continue;
    if (end >= 40 && end <= NEXT_CHUNK_TARGET_CHARS) {
      lastStrongBeforeTarget = end;
    } else if (end > NEXT_CHUNK_TARGET_CHARS && end <= NEXT_CHUNK_SOFT_MAX_CHARS) {
      firstStrongAfterTarget = end;
      break;
    }
  }
  if (lastStrongBeforeTarget !== null) return lastStrongBeforeTarget;
  if (firstStrongAfterTarget !== null) return firstStrongAfterTarget;

  let lastClauseBeforeTarget: number | null = null;
  for (let i = 0; i < s.length; i++) {
    const end = clauseBreakEnd(s, i);
    if (end === null || !hasUsableTail(s, end)) continue;
    if (end >= 60 && end <= NEXT_CHUNK_TARGET_CHARS) {
      lastClauseBeforeTarget = end;
    } else if (end > NEXT_CHUNK_TARGET_CHARS) {
      return lastClauseBeforeTarget ?? end;
    }
  }
  return lastClauseBeforeTarget;
}

/**
 * Split a long chat message into natural TTS chunks:
 * - Short messages (<= 60 chars) stay a single chunk.
 * - First chunk splits early on clause/sentence punctuation (>= 30 chars & >= 4 words)
 *   so playback begins fast while chunk 2 prefetches.
 * - Subsequent chunks target full sentences or ~120 chars.
 */
export function splitTextForTts(text: string): string[] {
  const trimmed = text.trim();
  if (!trimmed) return [];
  if (trimmed.length <= SHORT_MESSAGE_LIMIT) return [trimmed];

  const chunks: string[] = [];
  let rest = trimmed;
  while (rest.length > 0) {
    const split = chunks.length === 0 ? findFirstChunkSplit(rest) : findNextChunkSplit(rest);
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
