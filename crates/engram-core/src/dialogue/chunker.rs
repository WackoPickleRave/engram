use crate::dialogue::tts_normalizer::normalize_for_tts;

const RU_ABBREVIATIONS: &[&str] = &[
    "т.д", "т.п", "т.е", "т.к", "т.н", "т.о", "г", "гг", "руб", "коп", "ул", "д", "кв", "корп",
    "стр", "др", "пр", "см", "им", "обл", "р-н", "рис", "табл", "проф", "акад", "млн", "млрд",
    "тыс", "сек", "мин", "ч", "ст", "п", "пп", "гл", "экз",
];

fn is_terminator(ch: char) -> bool {
    matches!(ch, '.' | '!' | '?' | '…' | '\n')
}

fn is_punct_continuation(ch: char) -> bool {
    matches!(ch, '.' | '!' | '?' | '…')
}

fn is_closing_quote(ch: char) -> bool {
    matches!(ch, '"' | '»' | ')' | ']')
}

fn is_clause_break(ch: char) -> bool {
    matches!(ch, ',' | ';' | ':' | '—' | '–')
}

pub fn clean_for_tts(text: &str) -> String {
    normalize_for_tts(text)
}

pub struct SentenceChunker {
    min_first_chars: usize,
    min_next_chars: usize,
    clause_split_chars: usize,
    normalize: bool,
    buffer: Vec<char>,
    emitted_count: usize,
}

impl Default for SentenceChunker {
    fn default() -> Self {
        Self::new(18, 12, 80)
    }
}

impl SentenceChunker {
    pub fn new(min_first_chars: usize, min_next_chars: usize, clause_split_chars: usize) -> Self {
        Self {
            min_first_chars,
            min_next_chars,
            clause_split_chars,
            normalize: true,
            buffer: Vec::new(),
            emitted_count: 0,
        }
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
    }

    fn min_chars(&self) -> usize {
        if self.emitted_count == 0 {
            self.min_first_chars
        } else {
            self.min_next_chars
        }
    }

    pub fn feed(&mut self, delta: &str) -> Vec<String> {
        if delta.is_empty() {
            return Vec::new();
        }
        self.buffer.extend(delta.chars());
        self.extract_ready(false)
    }

    pub fn flush(&mut self) -> Vec<String> {
        let mut emitted = self.extract_ready(true);
        let tail_str: String = self.buffer.drain(..).collect();
        let remainder = self.format_chunk(&tail_str);
        if !remainder.is_empty() {
            emitted.push(remainder);
            self.emitted_count += 1;
        }
        emitted
    }

    fn extract_ready(&mut self, is_final: bool) -> Vec<String> {
        let mut phrases = Vec::new();
        while let Some(split_idx) = self.find_split_index(is_final) {
            let raw_chunk: String = self.buffer[..split_idx].iter().collect();
            let rest: Vec<char> = self.buffer[split_idx..]
                .iter()
                .copied()
                .skip_while(|c| *c == ' ' || *c == '\t')
                .collect();
            self.buffer = rest;
            let cleaned = self.format_chunk(&raw_chunk);
            if !cleaned.is_empty() {
                phrases.push(cleaned);
                self.emitted_count += 1;
            }
        }
        phrases
    }

    fn find_split_index(&self, is_final: bool) -> Option<usize> {
        let buf = &self.buffer;
        let n = buf.len();
        if n == 0 {
            return None;
        }

        let min_len = self.min_chars();
        let mut strong_split: Option<usize> = None;

        for (i, &ch) in buf.iter().enumerate() {
            if !is_terminator(ch) {
                continue;
            }
            if ch == '\n' {
                if i + 1 >= min_len || (is_final && i > 0) {
                    strong_split = Some(i + 1);
                    break;
                }
                continue;
            }

            let mut end = i + 1;
            while end < n && is_punct_continuation(buf[end]) {
                end += 1;
            }
            while end < n && is_closing_quote(buf[end]) {
                end += 1;
            }

            if !is_final && end == n {
                continue;
            }

            if ch == '.' && end - i == 1 {
                if Self::is_decimal_dot(buf, i) {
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
                if ch == '.' && end - i == 1 && Self::is_single_letter_initial(buf, i) {
                    continue;
                }
            }

            if end >= min_len {
                strong_split = Some(end);
                break;
            }
        }

        // Clause splitting only shortens a phrase that would otherwise run past
        // `clause_split_chars`. A sentence that already ends at or before that point
        // (common when a whole reply is fed at once) needs no clause split.
        let upper = strong_split.unwrap_or(n);
        if upper > self.clause_split_chars {
            for (offset, &ch) in buf[self.clause_split_chars..upper].iter().enumerate() {
                let i = self.clause_split_chars + offset;
                if is_clause_break(ch) {
                    let end = i + 1;
                    if (end < n && buf[end].is_whitespace()) || (is_final && end == n) {
                        return Some(end);
                    }
                }
            }
        }

        strong_split
    }

    fn is_decimal_dot(buf: &[char], dot_idx: usize) -> bool {
        let prev_digit = dot_idx > 0 && buf[dot_idx - 1].is_ascii_digit();
        let next_digit = dot_idx + 1 < buf.len() && buf[dot_idx + 1].is_ascii_digit();
        prev_digit && next_digit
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
