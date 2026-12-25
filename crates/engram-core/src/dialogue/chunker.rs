use crate::config::TtsChunkerSettings;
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

const MIN_FIRST_CLAUSE_WORDS: usize = 4;

fn is_clause_break(ch: char) -> bool {
    matches!(ch, ',' | ';' | ':' | '—' | '–' | '|' | '•' | ')')
}

pub fn clean_for_tts(text: &str) -> String {
    normalize_for_tts(text)
}

pub struct SentenceChunker {
    min_first_chars: usize,
    min_first_words: usize,
    min_next_chars: usize,
    clause_split_chars: usize,
    normalize: bool,
    buffer: Vec<char>,
    emitted_count: usize,
}

impl Default for SentenceChunker {
    fn default() -> Self {
        let d = TtsChunkerSettings::default();
        let mut c = Self::new(d.min_first_chars, d.min_next_chars, d.clause_split_chars);
        c.min_first_words = d.min_first_words;
        c
    }
}

impl SentenceChunker {
    pub fn new(min_first_chars: usize, min_next_chars: usize, clause_split_chars: usize) -> Self {
        Self {
            min_first_chars,
            min_first_words: MIN_FIRST_CLAUSE_WORDS,
            min_next_chars,
            clause_split_chars,
            normalize: true,
            buffer: Vec::new(),
            emitted_count: 0,
        }
    }

    pub fn set_settings(&mut self, settings: TtsChunkerSettings) {
        let s = settings.sanitized();
        self.min_first_chars = s.min_first_chars;
        self.min_first_words = s.min_first_words;
        self.min_next_chars = s.min_next_chars;
        self.clause_split_chars = s.clause_split_chars;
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
                if Self::is_decimal_sep(buf, i) {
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

        let upper = strong_split.unwrap_or(n);
        // Split the very first chunk early on a natural clause boundary so TTS starts
        // fast without fragmenting short intros (requires >= min_first_chars and >= min_first_words).
        if self.emitted_count == 0 && upper >= self.min_first_chars {
            let start = self.min_first_chars.saturating_sub(1);
            for i in start..upper {
                let end = i + 1;
                if end >= self.min_first_chars
                    && Self::is_valid_clause_break(buf, i, is_final)
                    && Self::count_words(&buf[..end]) >= self.min_first_words
                {
                    return Some(end);
                }
            }
        }

        // Subsequent chunks only split on clause breaks when a phrase would otherwise
        // run past `clause_split_chars`, giving TTS headroom to render whole sentences.
        if upper > self.clause_split_chars {
            for i in self.clause_split_chars..upper {
                if Self::is_valid_clause_break(buf, i, is_final) {
                    return Some(i + 1);
                }
            }
        }

        strong_split
    }

    fn is_decimal_sep(buf: &[char], idx: usize) -> bool {
        let prev_digit = idx > 0 && buf[idx - 1].is_ascii_digit();
        let next_digit = idx + 1 < buf.len() && buf[idx + 1].is_ascii_digit();
        prev_digit && next_digit
    }

    fn is_valid_clause_break(buf: &[char], idx: usize, is_final: bool) -> bool {
        let ch = buf[idx];
        if !is_clause_break(ch) {
            return false;
        }
        if ch == ',' && Self::is_decimal_sep(buf, idx) {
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

    #[test]
    fn first_chunk_splits_early_on_clause_breaks() {
        let cases = [
            (
                "Сегодня отличная погода в Москве, и можно пойти гулять в парк.",
                "Сегодня отличная погода в Москве,",
            ),
            (
                "Смотри, вот что удалось найти: сервер работает стабильно и быстро.",
                "Смотри, вот что удалось найти:",
            ),
            (
                "Погода сегодня очень хорошая — можно пойти погулять в парк.",
                "Погода сегодня очень хорошая —",
            ),
            (
                "Это первый вариант ответа (самый быстрый) и он уже работает.",
                "Это первый вариант ответа (самый быстрый)",
            ),
        ];

        for (input, expected_first) in cases {
            let mut c = SentenceChunker::default();
            c.set_normalize(false);
            let chunks = chunk_stream(&mut c, input, 3);
            assert_eq!(chunks.len(), 2, "input={input:?}, chunks={chunks:?}");
            assert_eq!(chunks[0], expected_first, "input={input:?}");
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
    fn skips_short_intros_with_fewer_than_four_words() {
        let mut c = SentenceChunker::new(10, 12, 80);
        c.set_normalize(false);
        let text = "Да, хорошо, сейчас я проверю статус сервера, а потом расскажу подробнее.";
        let chunks = chunk_stream(&mut c, text, 2);
        assert_eq!(
            chunks,
            vec![
                "Да, хорошо, сейчас я проверю статус сервера,",
                "а потом расскажу подробнее."
            ]
        );
    }

    #[test]
    fn subsequent_chunks_coalesce_until_terminator_or_clause_limit() {
        let mut c = SentenceChunker::default();
        c.set_normalize(false);
        let text = "Сегодня отличная погода в Москве, и можно пойти гулять, если нет дождя, но лучше взять зонт. А завтра снова на работу.";
        let chunks = chunk_stream(&mut c, text, 4);
        assert_eq!(
            chunks,
            vec![
                "Сегодня отличная погода в Москве,",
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
}
