use crate::config::TtsChunkerSettings;
use crate::dialogue::tts_normalizer::{is_markdown_pipe_table_line, normalize_for_tts};

const RU_ABBREVIATIONS: &[&str] = &[
    "т.д", "т.п", "т.е", "т.к", "т.н", "т.о", "г", "гг", "в", "вв", "руб", "коп", "ул", "д", "кв",
    "корп", "стр", "др", "пр", "см", "им", "обл", "р-н", "рис", "табл", "проф", "акад", "млн",
    "млрд", "тыс", "сек", "мин", "ч", "ст", "п", "пп", "гл", "экз", "шт", "напр", "e.g", "i.e",
    "vs", "etc",
];

/// Classification of the syntactic boundary ending an emitted TTS chunk,
/// used to scale inter-chunk silence pauses in the streaming audio pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundaryKind {
    Clause,
    Sentence,
    QuestionExclamation,
    Paragraph,
}

impl BoundaryKind {
    /// Extra silence (ms) injected between non-final chunks on top of `ml-worker`'s
    /// ~80 ms trim baseline (`30 ms` lead + `50 ms` trail).
    pub const fn extra_pause_ms(self) -> u32 {
        match self {
            Self::Clause => 60,
            Self::Sentence => 200,
            Self::QuestionExclamation => 220,
            Self::Paragraph => 270,
        }
    }

    /// Zero-PCM silence byte count for mono 16-bit PCM at `sample_rate` Hz.
    pub fn silence_pcm16_bytes(self, sample_rate: u32) -> usize {
        let samples = (u64::from(sample_rate) * u64::from(self.extra_pause_ms()) / 1000) as usize;
        samples * 2
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeechChunk {
    pub text: String,
    pub boundary: BoundaryKind,
}

fn is_terminator(ch: char) -> bool {
    matches!(ch, '.' | '!' | '?' | '…' | '\n')
}

fn is_punct_continuation(ch: char) -> bool {
    matches!(ch, '.' | '!' | '?' | '…')
}

fn is_closing_quote(ch: char) -> bool {
    matches!(ch, '"' | '»' | ')' | ']')
}

fn is_strong_clause_break(ch: char) -> bool {
    matches!(ch, ':' | '—' | '–' | ';' | '|' | '•')
}

fn is_clause_break(ch: char) -> bool {
    is_strong_clause_break(ch) || ch == ','
}

pub fn clean_for_tts(text: &str) -> String {
    normalize_for_tts(text)
}

#[derive(Debug, Clone)]
enum LineFilterState {
    Prose { pending_ticks: usize },
    LineStart(String),
    OpeningFence { ticks: usize, rest: String },
    InCodeFence { ticks: usize, line: String },
    MaybePipeTable(String),
}

pub struct SentenceChunker {
    min_first_chars: usize,
    min_first_words: usize,
    min_next_chars: usize,
    clause_split_chars: usize,
    short_message_max_chars: usize,
    normalize: bool,
    buffer: Vec<char>,
    emitted_count: usize,
    line_filter: LineFilterState,
}

impl Default for SentenceChunker {
    fn default() -> Self {
        let d = TtsChunkerSettings::default();
        let mut c = Self::new(d.min_first_chars, d.min_next_chars, d.clause_split_chars);
        c.min_first_words = d.min_first_words;
        c.short_message_max_chars = d.short_message_max_chars;
        c
    }
}

impl SentenceChunker {
    pub fn new(min_first_chars: usize, min_next_chars: usize, clause_split_chars: usize) -> Self {
        let d = TtsChunkerSettings::default();
        Self {
            min_first_chars,
            min_first_words: d.min_first_words,
            min_next_chars,
            clause_split_chars,
            short_message_max_chars: d.short_message_max_chars,
            normalize: true,
            buffer: Vec::new(),
            emitted_count: 0,
            line_filter: LineFilterState::LineStart(String::new()),
        }
    }

    pub fn set_settings(&mut self, settings: TtsChunkerSettings) {
        let s = settings.sanitized();
        self.min_first_chars = s.min_first_chars;
        self.min_first_words = s.min_first_words;
        self.min_next_chars = s.min_next_chars;
        self.clause_split_chars = s.clause_split_chars;
        self.short_message_max_chars = s.short_message_max_chars;
    }

    pub fn set_normalize(&mut self, normalize: bool) {
        self.normalize = normalize;
    }

    fn format_chunk(&self, raw: &str) -> String {
        if self.normalize {
            clean_for_tts(raw)
        } else {
            raw.trim().to_string()
        }
    }

    pub fn reset(&mut self) {
        self.buffer.clear();
        self.emitted_count = 0;
        self.line_filter = LineFilterState::LineStart(String::new());
    }

    fn min_chars(&self) -> usize {
        if self.emitted_count == 0 {
            self.min_first_chars
        } else {
            self.min_next_chars
        }
    }

    fn ensure_buffer_newline_sep(&mut self) {
        if !self.buffer.is_empty() && self.buffer.last() != Some(&'\n') {
            self.buffer.push('\n');
        }
    }

    fn push_filtered_text(&mut self, delta: &str) {
        for ch in delta.chars() {
            match &mut self.line_filter {
                LineFilterState::Prose { pending_ticks } => {
                    if ch == '`' {
                        *pending_ticks += 1;
                        if *pending_ticks == 3 {
                            self.line_filter = LineFilterState::OpeningFence {
                                ticks: 3,
                                rest: String::new(),
                            };
                        }
                    } else {
                        if *pending_ticks > 0 {
                            for _ in 0..*pending_ticks {
                                self.buffer.push('`');
                            }
                            *pending_ticks = 0;
                        }
                        self.buffer.push(ch);
                        if ch == '\n' {
                            self.line_filter = LineFilterState::LineStart(String::new());
                        }
                    }
                }
                LineFilterState::LineStart(pending) => {
                    if ch == '\n' {
                        pending.push('\n');
                        self.buffer.extend(pending.chars());
                        pending.clear();
                    } else if matches!(ch, ' ' | '\t' | '\r') && !pending.contains('`') {
                        pending.push(ch);
                    } else if ch == '`' {
                        pending.push('`');
                        let trimmed = pending.trim_start();
                        if trimmed.len() >= 3 && trimmed.bytes().all(|b| b == b'`') {
                            let ticks = trimmed.len();
                            self.line_filter = LineFilterState::OpeningFence {
                                ticks,
                                rest: String::new(),
                            };
                        }
                    } else if ch == '|' && !pending.contains('`') {
                        let mut line = std::mem::take(pending);
                        line.push('|');
                        self.line_filter = LineFilterState::MaybePipeTable(line);
                    } else {
                        let flushed = std::mem::take(pending);
                        self.buffer.extend(flushed.chars());
                        self.buffer.push(ch);
                        self.line_filter = LineFilterState::Prose { pending_ticks: 0 };
                    }
                }
                LineFilterState::OpeningFence { ticks, rest } => {
                    if ch == '\n' {
                        let fence_ticks = *ticks;
                        let close_seq = "`".repeat(fence_ticks);
                        if let Some(close_pos) = rest.find(&close_seq) {
                            let tail = rest[close_pos + fence_ticks..].to_string();
                            if tail.trim().is_empty() {
                                self.ensure_buffer_newline_sep();
                                self.line_filter = LineFilterState::LineStart(String::new());
                            } else {
                                if !self.buffer.is_empty()
                                    && !self.buffer.last().is_some_and(|c| c.is_whitespace())
                                    && !tail.starts_with(char::is_whitespace)
                                {
                                    self.buffer.push(' ');
                                }
                                self.line_filter = LineFilterState::Prose { pending_ticks: 0 };
                                self.push_filtered_text(&tail);
                                self.push_filtered_text("\n");
                            }
                        } else {
                            self.ensure_buffer_newline_sep();
                            self.line_filter = LineFilterState::InCodeFence {
                                ticks: fence_ticks,
                                line: String::new(),
                            };
                        }
                    } else if ch == '`' && rest.is_empty() {
                        *ticks += 1;
                    } else {
                        rest.push(ch);
                    }
                }
                LineFilterState::InCodeFence { ticks, line } => {
                    if ch == '\n' {
                        let trimmed = line.trim();
                        let close_ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
                        if close_ticks >= *ticks && trimmed[close_ticks..].is_empty() {
                            self.ensure_buffer_newline_sep();
                            self.line_filter = LineFilterState::LineStart(String::new());
                        } else {
                            line.clear();
                        }
                    } else {
                        line.push(ch);
                    }
                }
                LineFilterState::MaybePipeTable(line) => {
                    if ch == '\n' {
                        if is_markdown_pipe_table_line(line.trim()) {
                            self.ensure_buffer_newline_sep();
                        } else {
                            self.buffer.extend(line.chars());
                            self.buffer.push('\n');
                        }
                        self.line_filter = LineFilterState::LineStart(String::new());
                    } else {
                        line.push(ch);
                    }
                }
            }
        }
    }

    fn flush_line_filter(&mut self) {
        let state = std::mem::replace(
            &mut self.line_filter,
            LineFilterState::LineStart(String::new()),
        );
        match state {
            LineFilterState::Prose { pending_ticks } => {
                for _ in 0..pending_ticks {
                    self.buffer.push('`');
                }
            }
            LineFilterState::LineStart(pending) => {
                self.buffer.extend(pending.chars());
            }
            LineFilterState::MaybePipeTable(line) => {
                if !is_markdown_pipe_table_line(line.trim()) {
                    self.buffer.extend(line.chars());
                }
            }
            LineFilterState::OpeningFence { ticks, rest } => {
                let close_seq = "`".repeat(ticks);
                if let Some(close_pos) = rest.find(&close_seq) {
                    let tail = &rest[close_pos + ticks..];
                    if !tail.trim().is_empty() {
                        if !self.buffer.is_empty()
                            && !self.buffer.last().is_some_and(|c| c.is_whitespace())
                            && !tail.starts_with(char::is_whitespace)
                        {
                            self.buffer.push(' ');
                        }
                        self.line_filter = LineFilterState::Prose { pending_ticks: 0 };
                        self.push_filtered_text(tail);
                        self.flush_line_filter();
                    }
                }
            }
            LineFilterState::InCodeFence { .. } => {
                // Drop unclosed fenced code block body at end of turn.
            }
        }
    }

    pub fn feed(&mut self, delta: &str) -> Vec<String> {
        self.feed_chunks(delta).into_iter().map(|c| c.text).collect()
    }

    pub fn flush(&mut self) -> Vec<String> {
        self.flush_chunks().into_iter().map(|c| c.text).collect()
    }

    pub fn feed_chunks(&mut self, delta: &str) -> Vec<SpeechChunk> {
        if delta.is_empty() {
            return Vec::new();
        }
        self.push_filtered_text(delta);
        self.extract_ready(false)
    }

    pub fn flush_chunks(&mut self) -> Vec<SpeechChunk> {
        self.flush_line_filter();
        let mut emitted = self.extract_ready(true);
        let tail_str: String = self.buffer.drain(..).collect();
        let remainder = self.format_chunk(&tail_str);
        if !remainder.is_empty() {
            let boundary = Self::classify_tail_boundary(&tail_str);
            emitted.push(SpeechChunk {
                text: remainder,
                boundary,
            });
            self.emitted_count += 1;
        }
        emitted
    }

    fn classify_tail_boundary(raw_tail: &str) -> BoundaryKind {
        let trimmed = raw_tail.trim_end();
        let core = trimmed.trim_end_matches(is_closing_quote);
        if core.ends_with('?') || core.ends_with('!') {
            BoundaryKind::QuestionExclamation
        } else {
            BoundaryKind::Sentence
        }
    }

    fn extract_ready(&mut self, is_final: bool) -> Vec<SpeechChunk> {
        let mut phrases = Vec::new();
        while let Some((split_idx, boundary)) = self.find_split(is_final) {
            let raw_chunk: String = self.buffer[..split_idx].iter().collect();
            let rest: Vec<char> = self.buffer[split_idx..]
                .iter()
                .copied()
                .skip_while(|c| matches!(c, ' ' | '\t' | '\r' | '\n'))
                .collect();
            self.buffer = rest;
            let cleaned = self.format_chunk(&raw_chunk);
            if !cleaned.is_empty() {
                phrases.push(SpeechChunk {
                    text: cleaned,
                    boundary,
                });
                self.emitted_count += 1;
            }
        }
        phrases
    }

    fn find_split(&self, is_final: bool) -> Option<(usize, BoundaryKind)> {
        let buf = &self.buffer;
        let n = buf.len();
        if n == 0 {
            return None;
        }

        let min_len = self.min_chars();
        let mut strong_split: Option<(usize, BoundaryKind)> = None;

        for (i, &ch) in buf.iter().enumerate() {
            if !is_terminator(ch) {
                continue;
            }
            if ch == '\n' {
                if i + 1 >= min_len || (is_final && i > 0) {
                    strong_split = Some((i + 1, BoundaryKind::Paragraph));
                    break;
                }
                continue;
            }

            let mut end = i + 1;
            while end < n && is_punct_continuation(buf[end]) {
                end += 1;
            }
            let punct_end = end;
            while end < n && is_closing_quote(buf[end]) {
                end += 1;
            }

            if !is_final && end == n {
                continue;
            }

            if ch == '.' && punct_end - i == 1 {
                if Self::is_decimal_sep(buf, i) {
                    continue;
                }
                if Self::is_numbered_list_dot(buf, i, is_final) {
                    continue;
                }
                if Self::is_abbreviation_dot(buf, i) {
                    continue;
                }
            }

            if end < n && !buf[end].is_whitespace() {
                if !buf[end].is_uppercase() {
                    continue;
                }
                if ch == '.' && punct_end - i == 1 && Self::is_single_letter_initial(buf, i) {
                    continue;
                }
            }

            if end >= min_len {
                let followed_by_newline = buf[end..]
                    .iter()
                    .take_while(|&&c| matches!(c, ' ' | '\t' | '\r' | '\n'))
                    .any(|&c| c == '\n');
                let kind = if followed_by_newline {
                    BoundaryKind::Paragraph
                } else if buf[i..punct_end].iter().any(|&c| c == '?' || c == '!') {
                    BoundaryKind::QuestionExclamation
                } else {
                    BoundaryKind::Sentence
                };
                strong_split = Some((end, kind));
                break;
            }
        }

        let upper = strong_split.map(|(idx, _)| idx).unwrap_or(n);
        // Split the very first chunk early on a natural clause boundary only once the
        // first sentence / message exceeds `short_message_max_chars`, so short replies
        // are not sheared on commas while long replies still start TTS quickly.
        if self.emitted_count == 0
            && upper > self.short_message_max_chars
            && upper >= self.min_first_chars
        {
            if let Some(end) =
                self.find_clause_split(buf, self.min_first_chars, upper, is_final, true)
            {
                return Some((end, BoundaryKind::Clause));
            }
        }

        // Subsequent chunks only split on clause breaks when a phrase would otherwise
        // run past `clause_split_chars`, giving TTS headroom to render whole sentences.
        if upper > self.clause_split_chars
            && (self.emitted_count > 0 || upper > self.short_message_max_chars)
        {
            if let Some(end) =
                self.find_clause_split(buf, self.clause_split_chars, upper, is_final, false)
            {
                return Some((end, BoundaryKind::Clause));
            }
        }

        strong_split
    }

    fn find_clause_split(
        &self,
        buf: &[char],
        min_end: usize,
        upper: usize,
        is_final: bool,
        first_chunk: bool,
    ) -> Option<usize> {
        let start = min_end.saturating_sub(1);
        let strong_upper = if first_chunk {
            upper.min(self.clause_split_chars)
        } else {
            upper.min(min_end.saturating_add(40))
        };

        // Pass 1: prefer strong clause breaks (`:`, `—`, `–`, `;`, `|`, `•`) over weak `,`.
        for i in start..strong_upper {
            let end = i + 1;
            if end >= min_end
                && is_strong_clause_break(buf[i])
                && Self::is_valid_clause_break(buf, i, is_final)
                && (!first_chunk || Self::count_words(&buf[..end]) >= self.min_first_words)
            {
                return Some(end);
            }
        }

        // Pass 2: fall back to weak `,` (or any strong break beyond `strong_upper`).
        for i in start..upper {
            let end = i + 1;
            if end >= min_end
                && Self::is_valid_clause_break(buf, i, is_final)
                && (!first_chunk || Self::count_words(&buf[..end]) >= self.min_first_words)
            {
                return Some(end);
            }
        }

        None
    }

    fn is_decimal_sep(buf: &[char], idx: usize) -> bool {
        let prev_digit = idx > 0 && buf[idx - 1].is_ascii_digit();
        let next_digit = idx + 1 < buf.len() && buf[idx + 1].is_ascii_digit();
        prev_digit && next_digit
    }

    fn is_spaced_range_dash(buf: &[char], idx: usize, is_final: bool) -> bool {
        if !matches!(buf[idx], '–' | '—') {
            return false;
        }
        let prev_non_ws = buf[..idx]
            .iter()
            .rev()
            .find(|&&c| !matches!(c, ' ' | '\t'))
            .copied();
        if !prev_non_ws.is_some_and(|c| c.is_ascii_digit()) {
            return false;
        }
        let next_pos = buf[idx + 1..]
            .iter()
            .position(|&c| !matches!(c, ' ' | '\t'))
            .map(|rel| idx + 1 + rel);
        match next_pos {
            None => !is_final,
            Some(p) => {
                buf[p].is_ascii_digit()
                    || (matches!(buf[p], '+' | '-' | '−')
                        && buf.get(p + 1).map_or(!is_final, |c| c.is_ascii_digit()))
            }
        }
    }

    fn is_numbered_list_dot(buf: &[char], dot_idx: usize, is_final: bool) -> bool {
        if dot_idx == 0 {
            return false;
        }
        let mut num_start = dot_idx;
        while num_start > 0 && buf[num_start - 1].is_ascii_digit() {
            num_start -= 1;
        }
        let digit_len = dot_idx - num_start;
        if digit_len == 0 || digit_len > 3 {
            return false;
        }
        if dot_idx + 1 < buf.len() && !matches!(buf[dot_idx + 1], ' ' | '\t') {
            return false;
        }
        let mut before = num_start;
        while before > 0 && matches!(buf[before - 1], ' ' | '\t') {
            before -= 1;
        }
        if before == 0 || buf[before - 1] == '\n' {
            return true;
        }
        if digit_len <= 2 && matches!(buf[before - 1], ':' | ';' | '.' | '!' | '?') {
            let next_non_ws = buf[dot_idx + 1..]
                .iter()
                .find(|&&c| !matches!(c, ' ' | '\t'));
            return match next_non_ws {
                None => !is_final,
                Some(c) => c.is_alphabetic(),
            };
        }
        false
    }

    fn is_valid_clause_break(buf: &[char], idx: usize, is_final: bool) -> bool {
        let ch = buf[idx];
        if !is_clause_break(ch) {
            return false;
        }
        if ch == ',' && Self::is_decimal_sep(buf, idx) {
            return false;
        }
        if Self::is_spaced_range_dash(buf, idx, is_final) {
            return false;
        }
        let end = idx + 1;
        matches!(ch, '•' | '|')
            || (end < buf.len() && buf[end].is_whitespace())
            || (is_final && end == buf.len())
    }

    fn count_words(slice: &[char]) -> usize {
        let mut count = 0;
        let mut in_token = false;
        let mut has_alnum = false;
        for &ch in slice {
            if ch.is_whitespace() {
                if in_token && has_alnum {
                    count += 1;
                }
                in_token = false;
                has_alnum = false;
            } else {
                in_token = true;
                if ch.is_alphanumeric() {
                    has_alnum = true;
                }
            }
        }
        if in_token && has_alnum {
            count += 1;
        }
        count
    }

    fn is_single_letter_initial(buf: &[char], dot_idx: usize) -> bool {
        if dot_idx == 0 {
            return false;
        }
        let prev = buf[dot_idx - 1];
        if !prev.is_alphabetic() {
            return false;
        }
        dot_idx == 1 || !buf[dot_idx - 2].is_alphabetic()
    }

    fn is_abbreviation_dot(buf: &[char], dot_idx: usize) -> bool {
        let prefix: String = buf[..=dot_idx].iter().collect();
        if Self::ends_with_abbreviation(&prefix) {
            return true;
        }
        let mut token_start = dot_idx;
        while token_start > 0
            && (buf[token_start - 1].is_alphabetic()
                || buf[token_start - 1] == '.'
                || buf[token_start - 1] == '-')
        {
            token_start -= 1;
        }
        let token_raw: String = buf[token_start..dot_idx].iter().collect();
        let token = token_raw.to_lowercase();
        let token = token.trim_matches('.');
        if RU_ABBREVIATIONS.contains(&token) {
            return true;
        }
        if token.chars().count() == 1 {
            if let Some(c) = token.chars().next() {
                if c.is_alphabetic() && c.is_lowercase() {
                    let next_non_ws = buf[dot_idx + 1..].iter().find(|ch| !ch.is_whitespace());
                    if let Some(&next_ch) = next_non_ws {
                        if next_ch.is_lowercase() {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    fn ends_with_abbreviation(prefix: &str) -> bool {
        let stripped = prefix.trim_end();
        if !stripped.ends_with('.') {
            return false;
        }
        let Some(last_word) = stripped.split_whitespace().last() else {
            return false;
        };
        let token = last_word
            .to_lowercase()
            .trim_matches(|c| matches!(c, '(' | '"' | '«' | '['))
            .to_string();
        if let Some(no_dot) = token.strip_suffix('.') {
            if RU_ABBREVIATIONS.contains(&no_dot) {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk_stream(chunker: &mut SentenceChunker, text: &str, step: usize) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        let mut out = Vec::new();
        for slice in chars.chunks(step) {
            let s: String = slice.iter().collect();
            out.extend(chunker.feed(&s));
        }
        out.extend(chunker.flush());
        out
    }

    fn chunk_stream_with_boundaries(
        chunker: &mut SentenceChunker,
        text: &str,
        step: usize,
    ) -> Vec<SpeechChunk> {
        let chars: Vec<char> = text.chars().collect();
        let mut out = Vec::new();
        for slice in chars.chunks(step) {
            let s: String = slice.iter().collect();
            out.extend(chunker.feed_chunks(&s));
        }
        out.extend(chunker.flush_chunks());
        out
    }

    #[test]
    fn first_chunk_splits_early_on_clause_breaks_above_floor() {
        let cases = [
            (
                "Сегодня в центре Москвы отличная погода, и можно спокойно пойти погулять в парк.",
                "Сегодня в центре Москвы отличная погода,",
            ),
            (
                "Смотри, вот что удалось найти в логах: сервер работает стабильно, ровно и быстро.",
                "Смотри, вот что удалось найти в логах:",
            ),
            (
                "Погода сегодня действительно очень хорошая — можно спокойно пойти гулять в парк.",
                "Погода сегодня действительно очень хорошая —",
            ),
        ];

        for (input, expected_first) in cases {
            let mut c = SentenceChunker::default();
            c.set_normalize(false);
            let chunks = chunk_stream_with_boundaries(&mut c, input, 3);
            assert_eq!(chunks.len(), 2, "input={input:?}, chunks={chunks:?}");
            assert_eq!(chunks[0].text, expected_first, "input={input:?}");
            assert_eq!(chunks[0].boundary, BoundaryKind::Clause, "input={input:?}");
        }

        // Closing parenthesis `)` must NOT split mid-sentence.
        let mut paren = SentenceChunker::default();
        paren.set_normalize(false);
        let paren_input = "Это первый вариант ответа на ваш вопрос (самый быстрый из всех) и он уже полностью работает.";
        let paren_chunks = chunk_stream(&mut paren, paren_input, 3);
        assert_eq!(paren_chunks, vec![paren_input]);
    }

    #[test]
    fn short_message_max_chars_prevents_premature_clause_split() {
        // 56 chars (<= default 60), comma at char 43 (>= 36 chars and 7 words >= 5):
        // must remain a single cohesive chunk when streamed OR fed whole.
        let short_msg = "В центре Москвы сегодня идёт сильный дождь, возьми зонт.";
        assert!(short_msg.chars().count() <= 60);
        for step in [2usize, 5, short_msg.chars().count()] {
            let mut c = SentenceChunker::default();
            c.set_normalize(false);
            let chunks = chunk_stream(&mut c, short_msg, step);
            assert_eq!(chunks, vec![short_msg], "step={step}");
        }
    }

    #[test]
    fn raised_first_chunk_floor_avoids_short_clause_fragments() {
        // Clause before comma is 14 chars (2 words): below 18-char / 3-word floor, so it must NOT
        // split at the first comma even though total message exceeds 75 chars.
        let text = "Сегодня тепло, и можно пойти погулять в парке с друзьями вечером после работы в центре.";
        let mut c = SentenceChunker::default();
        c.set_normalize(false);
        let chunks = chunk_stream(&mut c, text, 3);
        assert_eq!(chunks, vec![text]);
    }

    #[test]
    fn prefers_strong_clause_breaks_over_weak_commas() {
        let text = "Сегодня утром мы проверили все основные сервисы, а вот итог: сервер работает стабильно и без сбоев.";
        let mut c = SentenceChunker::default();
        c.set_normalize(false);
        let chunks = chunk_stream_with_boundaries(&mut c, text, 3);
        assert_eq!(chunks.len(), 2, "chunks={chunks:?}");
        assert_eq!(
            chunks[0].text,
            "Сегодня утром мы проверили все основные сервисы, а вот итог:"
        );
        assert_eq!(chunks[0].boundary, BoundaryKind::Clause);
        assert_eq!(chunks[1].text, "сервер работает стабильно и без сбоев.");
    }

    #[test]
    fn boundary_kind_classification_and_silence_bytes() {
        assert_eq!(BoundaryKind::Clause.silence_pcm16_bytes(24_000), 1_440 * 2);
        assert_eq!(
            BoundaryKind::Sentence.silence_pcm16_bytes(24_000),
            4_800 * 2
        );
        assert_eq!(
            BoundaryKind::QuestionExclamation.silence_pcm16_bytes(24_000),
            5_280 * 2
        );
        assert_eq!(
            BoundaryKind::Paragraph.silence_pcm16_bytes(24_000),
            6_480 * 2
        );

        let text = "Сегодня в центре Москвы отличная погода, и я рад этому. \
                    Как твои дела сегодня вечером? \
                    Всё прошло замечательно!\n\n\
                    А теперь перейдём к новому абзацу.";
        let mut c = SentenceChunker::default();
        c.set_normalize(false);
        let chunks = chunk_stream_with_boundaries(&mut c, text, 5);
        assert_eq!(chunks.len(), 4, "chunks={chunks:?}");
        assert_eq!(chunks[0].boundary, BoundaryKind::Sentence);
        assert_eq!(chunks[1].boundary, BoundaryKind::QuestionExclamation);
        assert_eq!(chunks[2].boundary, BoundaryKind::Paragraph);
        assert_eq!(chunks[3].boundary, BoundaryKind::Sentence);
    }

    #[test]
    fn guards_numbered_lists_spaced_ranges_and_new_abbreviations() {
        // Numbered list prefixes must not split after `1.` / `2.`
        let list_text = "1. Первый длинный пункт нашего плана действий.\n2. Второй длинный пункт нашего плана действий.";
        let mut c = SentenceChunker::default();
        c.set_normalize(false);
        let chunks = chunk_stream(&mut c, list_text, 2);
        assert_eq!(
            chunks,
            vec![
                "1. Первый длинный пункт нашего плана действий.",
                "2. Второй длинный пункт нашего плана действий."
            ]
        );

        // Standalone `2. Второй пункт` at start of chunk
        let mut c2 = SentenceChunker::new(10, 10, 80);
        c2.set_normalize(false);
        let single_item = chunk_stream(&mut c2, "2. Второй пункт списка готов.", 2);
        assert_eq!(single_item, vec!["2. Второй пункт списка готов."]);

        // Spaced numeric range `5 – 7` must not split on the en-dash
        let range_text = "Температура сегодня в городе ожидается примерно 5 – 7 градусов тепла, поэтому возьми куртку.";
        let mut c3 = SentenceChunker::default();
        c3.set_normalize(false);
        let range_chunks = chunk_stream(&mut c3, range_text, 3);
        assert_eq!(
            range_chunks,
            vec![
                "Температура сегодня в городе ожидается примерно 5 – 7 градусов тепла,",
                "поэтому возьми куртку."
            ]
        );

        // Added abbreviations: e.g., i.e., vs., etc., в., вв., шт., напр.
        let abbr_cases = [
            "Используй контейнеры, e.g. Docker и Linux для надёжного запуска.",
            "Режим работает локально, i.e. Без доступа к внешним облачным серверам.",
            "Сравнение Docker vs. Podman показало почти одинаковую скорость работы.",
            "Поддерживаются аудио, видео, etc. Все форматы работают стабильно.",
            "Здание построено в XIX в. В историческом центре города.",
            "События происходили в XVIII–XIX вв. В Европе и Азии.",
            "На складе осталось ровно 15 шт. Новых датчиков температуры.",
            "Подойдут простые сервисы, напр. Яндекс Музыка или YouTube.",
        ];
        for sample in abbr_cases {
            let mut ca = SentenceChunker::new(10, 10, 120);
            ca.set_normalize(false);
            let out = chunk_stream(&mut ca, sample, 3);
            assert_eq!(out, vec![sample], "premature split on abbreviation: {sample:?}");
        }
    }

    #[test]
    fn strips_fenced_code_blocks_and_pipe_tables_while_preserving_prose() {
        let md = "Вот готовое решение задачи.\n\
                  ```rust\n\
                  fn main() {\n\
                      println!(\"Не читай этот код вслух.\");\n\
                  }\n\
                  ```\n\
                  | Параметр | Значение |\n\
                  |---|---|\n\
                  | Порт | 8099 |\n\
                  Используй `cargo test` и режим A | B для проверки.";
        for step in [1usize, 3, 7, md.chars().count()] {
            let mut c = SentenceChunker::default();
            let chunks = chunk_stream(&mut c, md, step);
            let joined = chunks.join(" ");
            assert!(joined.contains("Вот готовое решение задачи."), "step={step} joined={joined:?}");
            assert!(joined.contains("cargo test"), "inline code must stay intact: step={step} joined={joined:?}");
            assert!(joined.contains("режим A"), "single-pipe prose must stay intact: step={step} joined={joined:?}");
            assert!(!joined.contains("println"), "code block leaked: step={step} joined={joined:?}");
            assert!(!joined.contains("Параметр"), "pipe table leaked: step={step} joined={joined:?}");
            assert!(!joined.contains("Порт"), "pipe table row leaked: step={step} joined={joined:?}");
        }
    }

    #[test]
    fn skips_decimal_comma_and_non_whitespace_clause_punctuation() {
        let mut c = SentenceChunker::default();
        c.set_normalize(false);
        let text = "Температура сегодня составляет примерно 3,5 градуса, поэтому лучше надеть куртку.";
        let chunks = chunk_stream(&mut c, text, 2);
        assert_eq!(
            chunks,
            vec![
                "Температура сегодня составляет примерно 3,5 градуса,",
                "поэтому лучше надеть куртку."
            ]
        );

        // Closing paren immediately followed by period must stay attached to its sentence.
        let mut paren = SentenceChunker::default();
        paren.set_normalize(false);
        let paren_text = "Он сказал эту фразу (довольно тихо). Потом спокойно ушёл домой.";
        let paren_chunks = chunk_stream(&mut paren, paren_text, 4);
        assert_eq!(
            paren_chunks,
            vec![
                "Он сказал эту фразу (довольно тихо).",
                "Потом спокойно ушёл домой."
            ]
        );
    }

    #[test]
    fn skips_short_intros_below_min_first_words() {
        let mut c = SentenceChunker::new(10, 12, 80);
        c.set_normalize(false);
        let text = "Да, хорошо, сейчас я проверю статус сервера, а потом расскажу тебе подробнее.";
        let chunks = chunk_stream(&mut c, text, 2);
        assert_eq!(
            chunks,
            vec![
                "Да, хорошо, сейчас я проверю статус сервера,",
                "а потом расскажу тебе подробнее."
            ]
        );
    }

    #[test]
    fn subsequent_chunks_coalesce_until_terminator_or_clause_limit() {
        let mut c = SentenceChunker::default();
        c.set_normalize(false);
        let text = "Сегодня в центре Москвы отличная погода, и можно пойти гулять, если нет дождя, но лучше взять зонт. А завтра снова на работу.";
        let chunks = chunk_stream(&mut c, text, 4);
        assert_eq!(
            chunks,
            vec![
                "Сегодня в центре Москвы отличная погода,",
                "и можно пойти гулять, если нет дождя, но лучше взять зонт.",
                "А завтра снова на работу."
            ]
        );

        // A long second sentence (> clause_split_chars) still splits at a clause break past 80 chars.
        let mut c2 = SentenceChunker::default();
        c2.set_normalize(false);
        let long_second = "Первое короткое предложение уже готово. \
            Второе предложение нарочно сделано очень длинным, чтобы проверить накопление, \
            и разбиение произойдёт только после порога в восемьдесят символов, а хвост пойдёт следом.";
        let chunks2 = chunk_stream(&mut c2, long_second, 5);
        assert_eq!(chunks2.len(), 3, "chunks2={chunks2:?}");
        assert_eq!(chunks2[0], "Первое короткое предложение уже готово.");
        assert!(chunks2[1].chars().count() > 80 && chunks2[1].ends_with(','));
        assert_eq!(chunks2[2], "а хвост пойдёт следом.");
    }

    #[test]
    fn runtime_settings_adjust_first_chunk_words_and_chars() {
        let text = "Да, хорошо, сейчас я проверю статус сервера, а потом расскажу подробнее.";

        // Aggressive first chunk: >= 10 chars and >= 2 words splits right after "Да, хорошо,"
        let mut aggressive = SentenceChunker::default();
        aggressive.set_normalize(false);
        aggressive.set_settings(TtsChunkerSettings {
            min_first_chars: 10,
            min_first_words: 2,
            min_next_chars: 12,
            clause_split_chars: 80,
            short_message_max_chars: 60,
        });
        let agg_chunks = chunk_stream(&mut aggressive, text, 3);
        assert_eq!(
            agg_chunks,
            vec![
                "Да, хорошо,",
                "сейчас я проверю статус сервера, а потом расскажу подробнее."
            ]
        );

        // Conservative first chunk: high min_first_chars & min_first_words keeps whole sentence together
        let mut conservative = SentenceChunker::default();
        conservative.set_normalize(false);
        conservative.set_settings(TtsChunkerSettings {
            min_first_chars: 60,
            min_first_words: 8,
            min_next_chars: 12,
            clause_split_chars: 120,
            short_message_max_chars: 60,
        });
        let cons_chunks = chunk_stream(&mut conservative, text, 3);
        assert_eq!(cons_chunks, vec![text]);
    }

    #[test]
    fn mid_line_and_single_line_fences_preserve_prose_across_stream_boundaries() {
        let mid_line = "Вот пример кода: ```rust\nfn main() {\n println!(\"secret\");\n}\n```\nВсё готово, можно запускать.";
        for step in [1usize, 3] {
            let mut c = SentenceChunker::default();
            let chunks = chunk_stream(&mut c, mid_line, step);
            let joined = chunks.join(" ");
            assert!(
                joined.contains("Вот пример кода:"),
                "leading prose missing: step={step} joined={joined:?}"
            );
            assert!(
                joined.contains("Всё готово, можно запускать."),
                "trailing prose missing: step={step} joined={joined:?}"
            );
            assert!(
                !joined.contains("fn main") && !joined.contains("secret") && !joined.contains("println"),
                "code body leaked: step={step} joined={joined:?}"
            );
        }

        // Explicitly split opening ``` across delta boundary (`` then `)
        let mut split_ticks = SentenceChunker::default();
        let mut out = Vec::new();
        out.extend(split_ticks.feed("Вот пример кода: ``"));
        out.extend(split_ticks.feed("`rust\nfn main() { println!(\"secret\"); }\n```\nВсё готово, можно запускать."));
        out.extend(split_ticks.flush());
        let joined = out.join(" ");
        assert!(joined.contains("Вот пример кода:"), "joined={joined:?}");
        assert!(
            joined.contains("Всё готово, можно запускать."),
            "joined={joined:?}"
        );
        assert!(
            !joined.contains("fn main") && !joined.contains("secret"),
            "joined={joined:?}"
        );

        // Line-start single-line fenced span preserves trailing prose
        let single_line = "```cargo test``` работает.\n";
        for step in [1usize, 3, single_line.chars().count()] {
            let mut c = SentenceChunker::default();
            let chunks = chunk_stream(&mut c, single_line, step);
            assert_eq!(chunks, vec!["работает."], "step={step}");
        }
    }

    #[test]
    fn short_message_max_chars_above_clause_split_chars_keeps_chunk0_intact() {
        let sentence = "Сегодня утром я проверил все логи на рабочем сервере и убедился что сервисы работают, без сбоев.";
        assert_eq!(sentence.chars().count(), 96);
        let mut c = SentenceChunker::default();
        c.set_normalize(false);
        c.set_settings(TtsChunkerSettings {
            min_first_chars: 36,
            min_first_words: 5,
            min_next_chars: 12,
            clause_split_chars: 80,
            short_message_max_chars: 120,
        });
        let chunks = chunk_stream(&mut c, sentence, 3);
        assert_eq!(chunks, vec![sentence]);
    }

    #[test]
    fn streaming_signed_spaced_range_does_not_split_at_dash() {
        let mut c = SentenceChunker::default();
        c.set_normalize(false);
        let mut chunks = Vec::new();
        chunks.extend(c.feed(
            "Сегодня днём температура воздуха в центре города ожидается примерно 5 – +",
        ));
        assert!(
            chunks.is_empty(),
            "must not split at range dash when delta ends after '+': {chunks:?}"
        );
        chunks.extend(c.feed("7 градусов тепла, поэтому возьми куртку."));
        chunks.extend(c.flush());
        assert_eq!(
            chunks,
            vec![
                "Сегодня днём температура воздуха в центре города ожидается примерно 5 – +7 градусов тепла,",
                "поэтому возьми куртку."
            ]
        );
    }
}
