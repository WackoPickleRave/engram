mod ru_numerals;
mod yo_dict;

use std::borrow::Cow;
use std::sync::OnceLock;

use regex::{Captures, Regex};

use ru_numerals::{
    Case, Gender, UNIT_CM, UNIT_CU_M, UNIT_DEGREE, UNIT_DEGREE_C, UNIT_DEGREE_F, UNIT_DOLLAR,
    UNIT_EURO, UNIT_G, UNIT_GB, UNIT_GBIT, UNIT_GHZ, UNIT_HOUR, UNIT_HZ, UNIT_KB, UNIT_KBIT,
    UNIT_KG, UNIT_KHZ, UNIT_KM, UNIT_KMH, UNIT_KMS, UNIT_KW, UNIT_L, UNIT_M, UNIT_MB, UNIT_MBIT,
    UNIT_MHZ, UNIT_MINUTE, UNIT_ML, UNIT_MM, UNIT_MMHG, UNIT_MPS, UNIT_MS, UNIT_PERCENT,
    UNIT_PERMILLE, UNIT_PIECE, UNIT_POUND, UNIT_RUBLE, UNIT_SECOND, UNIT_SQ_CM, UNIT_SQ_KM,
    UNIT_SQ_M, UNIT_TB, UNIT_W, UNIT_YEN, UnitForms, format_number_in_case,
    format_range_unit_in_case, format_unit_in_case, integer_str_to_ru_words_case,
    is_numeral_word, ordinal_to_ru_words,
};

fn replace_with_ctx<'a>(
    input: &'a str,
    re: &Regex,
    mut f: impl FnMut(&str, &Captures<'_>, &str) -> String,
) -> Cow<'a, str> {
    if !re.is_match(input) {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len() + 32);
    let mut last = 0;
    for caps in re.captures_iter(input) {
        let m = caps.get(0).unwrap();
        out.push_str(&input[last..m.start()]);
        let replacement = f(&input[..m.start()], &caps, &input[m.end()..]);
        out.push_str(&replacement);
        last = m.end();
    }
    out.push_str(&input[last..]);
    Cow::Owned(out)
}

#[inline]
fn has_digit_sep_digit(s: &str, sep: u8) -> bool {
    s.as_bytes()
        .windows(3)
        .any(|w| w[0].is_ascii_digit() && w[1] == sep && w[2].is_ascii_digit())
}

#[inline]
fn has_digit_followed_by(s: &str, b: u8) -> bool {
    s.as_bytes()
        .windows(2)
        .any(|w| w[0].is_ascii_digit() && w[1] == b)
}

#[inline]
fn has_digit_before_non_ascii(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() {
            let mut j = i + 1;
            while j < b.len() && (b[j].is_ascii_digit() || b[j].is_ascii_whitespace()) {
                j += 1;
            }
            if j < b.len() && b[j] >= 0x80 {
                return true;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    false
}

#[inline]
fn has_phone_prefix(s: &str) -> bool {
    if s.contains("+7") {
        return true;
    }
    let b = s.as_bytes();
    for i in 0..b.len() {
        if b[i] == b'8' && (i == 0 || !b[i - 1].is_ascii_alphanumeric()) {
            let mut j = i + 1;
            while j < b.len() && matches!(b[j], b' ' | b'-' | 0xC2 | 0xA0 | 0xE2 | 0x80 | 0xAF) {
                j += 1;
            }
            if j < b.len() && (b[j] == b'(' || b[j].is_ascii_digit()) {
                return true;
            }
        }
    }
    false
}

#[inline]
fn is_stray_char(c: char) -> bool {
    matches!(
        c,
        '[' | ']'
            | '{'
            | '}'
            | '<'
            | '>'
            | '~'
            | '^'
            | '|'
            | '@'
            | '#'
            | '*'
            | '_'
            | '+'
            | '='
            | '×'
            | '÷'
            | '±'
            | '≈'
            | '≠'
            | '≤'
            | '≥'
            | '°'
            | '℃'
            | '℉'
            | '%'
            | '‰'
            | '№'
            | '§'
            | '$'
            | '€'
            | '₽'
            | '£'
            | '¥'
            | '/'
            | '\\'
    )
}
#[inline]
fn is_cyrillic_letter(c: char) -> bool {
    matches!(c, 'а'..='я' | 'А'..='Я' | 'ё' | 'Ё')
}

/// Extracts up to `max_words` trailing lowercase Cyrillic words immediately preceding a match.
/// Returns empty if non-whitespace punctuation separates the last word from the match.
fn trailing_ru_words(left: &str, max_words: usize) -> Vec<String> {
    let trimmed = left.trim_end_matches(|c: char| matches!(c, ' ' | '\t' | '\u{00A0}' | '\u{202F}'));
    if trimmed.is_empty() {
        return Vec::new();
    }
    if !trimmed.chars().next_back().is_some_and(is_cyrillic_letter) {
        return Vec::new();
    }

    let mut words = Vec::with_capacity(max_words);
    let mut slice = trimmed;
    while words.len() < max_words {
        slice = slice.trim_end_matches(|c: char| matches!(c, ' ' | '\t' | '\u{00A0}' | '\u{202F}'));
        if slice.is_empty() {
            break;
        }
        // Collect a Cyrillic word (allowing internal hyphen for "плюс-минус").
        let mut word_start = slice.len();
        for (idx, ch) in slice.char_indices().rev() {
            if is_cyrillic_letter(ch) || ch == '-' {
                word_start = idx;
            } else {
                break;
            }
        }
        if word_start == slice.len() {
            break;
        }
        let raw_word = slice[word_start..].trim_matches('-');
        if raw_word.is_empty() {
            break;
        }
        words.push(raw_word.to_lowercase());
        let before = &slice[..word_start];
        if before.is_empty() {
            break;
        }
        // Stop collecting earlier words if separated by punctuation rather than whitespace.
        match before.chars().next_back() {
            Some(c) if matches!(c, ' ' | '\t' | '\u{00A0}' | '\u{202F}') => {
                slice = before;
            }
            _ => break,
        }
    }
    words.reverse();
    words
}

fn first_ru_word(right: &str) -> Option<String> {
    let trimmed = right.trim_start_matches(|c: char| matches!(c, ' ' | '\t' | '\u{00A0}' | '\u{202F}'));
    let mut end = 0;
    for (idx, ch) in trimmed.char_indices() {
        if is_cyrillic_letter(ch) {
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 {
        None
    } else {
        Some(trimmed[..end].to_lowercase())
    }
}

fn is_prep_noun(word: &str) -> bool {
    if word.chars().count() >= 4
        && (word.ends_with("ах") || word.ends_with("ях"))
        && !matches!(
            word,
            "страх" | "запах" | "крах" | "прах" | "размах" | "взмах" | "монах"
        )
    {
        return true;
    }
    matches!(
        word,
        "минуте"
            | "часе"
            | "секунде"
            | "миллисекунде"
            | "метре"
            | "километре"
            | "сантиметре"
            | "миллиметре"
            | "градусе"
            | "проценте"
            | "рубле"
            | "долларе"
            | "году"
            | "неделе"
            | "месяце"
    )
}

fn is_dat_noun(word: &str) -> bool {
    if word.chars().count() >= 4
        && (word.ends_with("ам") || word.ends_with("ям"))
        && !matches!(
            word,
            "прям"
                | "храм"
                | "шрам"
                | "спам"
                | "хлам"
                | "срам"
                | "телеграм"
                | "инстаграм"
                | "бальзам"
                | "пополам"
        )
    {
        return true;
    }
    matches!(word, "часу" | "минуте" | "секунде" | "данным")
}

fn is_ins_noun(word: &str) -> bool {
    if word.chars().count() >= 5
        && (word.ends_with("ами") || word.ends_with("ями") || word.ends_with("ьми"))
    {
        return true;
    }
    matches!(
        word,
        "рублём" | "долларом" | "минутой" | "часом" | "секундой"
    )
}

fn is_genitive_governor(word: &str) -> bool {
    matches!(
        word,
        "около"
            | "более"
            | "больше"
            | "меньше"
            | "менее"
            | "до"
            | "от"
            | "из"
            | "без"
            | "после"
            | "для"
            | "свыше"
            | "порядка"
            | "кроме"
            | "вместо"
            | "среди"
            | "вокруг"
            | "выше"
            | "ниже"
    )
}

/// High-precision left-context grammatical case governor.
///
/// shortcut: does not parse full Russian clause syntax; governs strictly on adjacent prepositions/comparatives and explicit right-context noun endings to avoid false positives.
fn detect_left_case(left: &str, right: &str, is_range: bool) -> Case {
    let mut words = trailing_ru_words(left, 4);
    if words.is_empty() {
        return Case::Nom;
    }

    // Skip an intervening sign word ("больше минус 5", "до плюс 11", "около плюс-минус 2").
    if matches!(
        words.last().map(String::as_str),
        Some("плюс" | "минус" | "плюс-минус")
    ) {
        words.pop();
    }
    if words.is_empty() {
        return Case::Nom;
    }

    // Check "больше или равно" / "меньше или равно" (keep plain "= 5" in Nominative).
    if words.len() >= 3 {
        let tail3 = &words[words.len() - 3..];
        if (tail3[0] == "больше" || tail3[0] == "меньше")
            && tail3[1] == "или"
            && tail3[2] == "равно"
        {
            return Case::Gen;
        }
    }

    let last = words.last().unwrap().as_str();
    if is_genitive_governor(last) {
        return Case::Gen;
    }
    match last {
        "к" | "ко" => Case::Dat,
        "с" | "со" => {
            if is_range {
                return Case::Gen;
            }
            if let Some(rw) = first_ru_word(right) {
                if rw == "до" || rw == "по" {
                    return Case::Gen;
                }
                if is_ins_noun(&rw) {
                    return Case::Ins;
                }
            }
            Case::Nom
        }
        "по" => {
            if let Some(rw) = first_ru_word(right) {
                if is_dat_noun(&rw) {
                    return Case::Dat;
                }
            }
            Case::Nom
        }
        "через" | "за" => Case::Acc,
        "в" | "во" | "на" | "о" | "об" | "обо" | "при" => {
            if let Some(rw) = first_ru_word(right) {
                if is_prep_noun(&rw) {
                    return Case::Prep;
                }
            }
            if last == "на" {
                // Keep math/dimension "на" (`1920×1080`, `умножить на 1000`, `разделить на 1000`) in Nominative.
                let is_math_na = matches!(
                    words.len().checked_sub(2).map(|i| words[i].as_str()),
                    Some("умножить" | "разделить")
                ) || (!first_ru_word(right).is_some_and(|rw| is_feminine_noun(&rw)) && {
                    let trimmed = left.trim_end_matches(|c: char| {
                        matches!(c, ' ' | '\t' | '\u{00A0}' | '\u{202F}')
                    });
                    trimmed
                        .trim_end_matches(is_cyrillic_letter)
                        .trim_end_matches(|c: char| {
                            matches!(c, ' ' | '\t' | '\u{00A0}' | '\u{202F}')
                        })
                        .bytes()
                        .last()
                        .is_some_and(|b| b.is_ascii_digit())
                });
                if is_math_na {
                    Case::Nom
                } else {
                    Case::Acc
                }
            } else {
                Case::Nom
            }
        }
        _ => Case::Nom,
    }
}

fn is_a_noun_form(word: &str, stem: &str) -> bool {
    word.strip_prefix(stem).is_some_and(|s| {
        matches!(
            s,
            "" | "а" | "ы" | "и" | "е" | "у" | "ой" | "ей" | "ою" | "ею" | "ам" | "ами" | "ах"
        )
    })
}

fn is_iya_noun_form(word: &str, stem: &str) -> bool {
    word.strip_prefix(stem)
        .is_some_and(|s| matches!(s, "я" | "и" | "ю" | "ей" | "ею" | "й" | "ям" | "ями" | "ях"))
}

fn is_soft_fem_noun_form(word: &str, stem: &str) -> bool {
    word.strip_prefix(stem)
        .is_some_and(|s| matches!(s, "ь" | "и" | "ью" | "ей" | "ям" | "ями" | "ях"))
}

fn is_feminine_noun(word: &str) -> bool {
    if word.ends_with("ый") {
        return false;
    }
    const FEM_EXACT: &[&str] = &[
        "точек",
        "ложек",
        "чашек",
        "пачек",
        "песен",
        "вкладок",
        "попыток",
        "ошибок",
        "бутылок",
        "кнопок",
        "ссылок",
        "копеек",
        "недель",
    ];
    if FEM_EXACT.contains(&word) {
        return true;
    }
    const FEM_A_STEMS: &[&str] = &[
        "минут",
        "секунд",
        "миллисекунд",
        "штук",
        "тысяч",
        "копейк",
        "иен",
        "тонн",
        "строк",
        "задач",
        "книг",
        "страниц",
        "комнат",
        "машин",
        "попытк",
        "ошибк",
        "точк",
        "ложк",
        "чашк",
        "пачк",
        "бутылк",
        "глав",
        "групп",
        "команд",
        "камер",
        "ламп",
        "кнопк",
        "вкладк",
        "ссылк",
        "фраз",
        "единиц",
        "программ",
    ];
    if FEM_A_STEMS.iter().any(|s| is_a_noun_form(word, s)) {
        return true;
    }
    const FEM_IYA_STEMS: &[&str] = &["верси", "порци", "сери", "станци", "позици"];
    if FEM_IYA_STEMS.iter().any(|s| is_iya_noun_form(word, s)) {
        return true;
    }
    if is_soft_fem_noun_form(word, "част") || is_soft_fem_noun_form(word, "модел") {
        return true;
    }
    // Soft `-я` stems (`неделя`, `песня`).
    word.strip_prefix("недел")
        .or_else(|| word.strip_prefix("песн"))
        .is_some_and(|s| matches!(s, "я" | "и" | "е" | "ю" | "ей" | "ею" | "ям" | "ями" | "ях"))
}

fn is_neuter_noun(word: &str) -> bool {
    if word.ends_with("ый") || word.ends_with("ой") {
        return false;
    }
    const NEUT_EXACT: &[&str] = &[
        "окно", "окна", "окон", "место", "места", "мест", "письмо", "письма", "писем", "яблоко",
        "яблока", "яблок", "слово", "слова", "слов", "число", "числа", "чисел", "правило",
        "правила", "правилу", "правилом", "правиле", "правил", "правилам", "правилами", "правилах",
    ];
    if NEUT_EXACT.contains(&word) {
        return true;
    }
    const NEUT_PREFIXES: &[&str] = &[
        "предложени",
        "сообщени",
        "уведомлени",
        "задани",
        "решени",
        "услови",
        "событи",
        "устройств",
    ];
    NEUT_PREFIXES.iter().any(|p| word.starts_with(p))
}

#[inline]
fn is_stop_punct(c: char) -> bool {
    matches!(
        c,
        ',' | '.' | ';' | ':' | '!' | '?' | '—' | '–' | '(' | ')' | '[' | ']' | '«' | '»'
    )
}

/// Infers grammatical gender from an immediately following Russian noun (or across `до/по <num> <noun>`).
fn detect_right_gender(right: &str) -> Gender {
    let Some(first) = first_ru_word(right) else {
        return Gender::Masculine;
    };
    if is_feminine_noun(&first) {
        return Gender::Feminine;
    }
    if is_neuter_noun(&first) {
        return Gender::Neuter;
    }
    // Propagate gender backward across "от 1 до двух минут" / "с 1 до 2 минут",
    // stopping strictly at punctuation or the immediate head noun.
    if first == "до" || first == "по" {
        let trimmed =
            right.trim_start_matches(|c: char| matches!(c, ' ' | '\t' | '\u{00A0}' | '\u{202F}'));
        let prep_bytes: usize = trimmed.chars().take(2).map(char::len_utf8).sum();
        let after_prep = &trimmed[prep_bytes..];
        let bytes = after_prep.as_bytes();
        let mut head: Option<String> = None;
        let mut next_word: Option<String> = None;
        let mut saw_num = false;
        let mut i = 0;

        while i < after_prep.len() {
            let ch = after_prep[i..].chars().next().unwrap();
            if matches!(ch, ' ' | '\t' | '\u{00A0}' | '\u{202F}') {
                i += ch.len_utf8();
                continue;
            }
            if is_stop_punct(ch) {
                break;
            }
            if ch.is_ascii_digit()
                || (matches!(ch, '+' | '-' | '−')
                    && after_prep[i + ch.len_utf8()..]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_digit()))
            {
                if head.is_some() {
                    break;
                }
                i += ch.len_utf8();
                while i < after_prep.len() {
                    let c = after_prep[i..].chars().next().unwrap();
                    if c.is_ascii_digit() || c == '-' {
                        i += c.len_utf8();
                    } else if matches!(c, '.' | ',')
                        && bytes.get(i + 1).is_some_and(|b| b.is_ascii_digit())
                    {
                        i += 1;
                    } else {
                        break;
                    }
                }
                saw_num = true;
                continue;
            }
            if is_cyrillic_letter(ch) {
                let start = i;
                while i < after_prep.len() {
                    let c = after_prep[i..].chars().next().unwrap();
                    if is_cyrillic_letter(c) || c == '-' {
                        i += c.len_utf8();
                    } else {
                        break;
                    }
                }
                let tok = after_prep[start..i].trim_matches('-').to_lowercase();
                if tok.is_empty() {
                    break;
                }
                if head.is_none()
                    && tok
                        .split('-')
                        .all(|part| !part.is_empty() && is_numeral_word(part))
                {
                    saw_num = true;
                    continue;
                }
                if !saw_num {
                    break;
                }
                if head.is_none() {
                    head = Some(tok);
                } else {
                    next_word = Some(tok);
                    break;
                }
                continue;
            }
            break;
        }

        if let Some(h) = head {
            if is_feminine_noun(&h) {
                return Gender::Feminine;
            }
            if is_neuter_noun(&h) {
                return Gender::Neuter;
            }
            if h.chars().count() >= 4 && (h.ends_with("ых") || h.ends_with("их")) {
                if let Some(nw) = next_word {
                    if is_feminine_noun(&nw) {
                        return Gender::Feminine;
                    }
                    if is_neuter_noun(&nw) {
                        return Gender::Neuter;
                    }
                }
            }
        }
    }
    Gender::Masculine
}

fn month_genitive_from_num(m: u32) -> Option<&'static str> {
    match m {
        1 => Some("января"),
        2 => Some("февраля"),
        3 => Some("марта"),
        4 => Some("апреля"),
        5 => Some("мая"),
        6 => Some("июня"),
        7 => Some("июля"),
        8 => Some("августа"),
        9 => Some("сентября"),
        10 => Some("октября"),
        11 => Some("ноября"),
        12 => Some("декабря"),
        _ => None,
    }
}

fn is_month_word(word: &str) -> bool {
    matches!(
        word,
        "января"
            | "февраля"
            | "марта"
            | "апреля"
            | "мая"
            | "июня"
            | "июля"
            | "августа"
            | "сентября"
            | "октября"
            | "ноября"
            | "декабря"
    )
}

fn ordinal_day_1_to_31(day: u32, left: &str) -> Option<String> {
    if !(1..=31).contains(&day) {
        return None;
    }
    let prev = trailing_ru_words(left, 1);
    if matches!(
        prev.last().map(String::as_str),
        Some("сегодня" | "завтра" | "вчера" | "послезавтра" | "позавчера")
    ) {
        ordinal_to_ru_words(day as u64, Gender::Neuter, false, Case::Nom)
    } else {
        ordinal_to_ru_words(day as u64, Gender::Masculine, false, Case::Gen)
    }
}

pub(crate) fn is_markdown_pipe_table_line(trimmed: &str) -> bool {
    if let Some(rest) = trimmed.strip_prefix('|') {
        return rest.contains('|');
    }
    // Also catch GFM separator lines without outer pipes (e.g. `--- | ---`, `:-- | --:`).
    trimmed.contains('|')
        && trimmed
            .bytes()
            .all(|b| matches!(b, b'-' | b':' | b'|' | b' ' | b'\t'))
        && trimmed.bytes().filter(|&b| b == b'-').count() >= 2
}

pub(crate) fn has_fenced_code_or_pipe_table(input: &str) -> bool {
    if input.contains("```") {
        return true;
    }
    if input.contains('|') {
        return input
            .lines()
            .any(|line| is_markdown_pipe_table_line(line.trim()));
    }
    false
}

fn strip_fenced_code_and_pipe_tables(input: &str) -> Cow<'_, str> {
    if !input.contains("```") && !input.contains('|') {
        return Cow::Borrowed(input);
    }

    let mut out = String::with_capacity(input.len());
    let mut in_fence: Option<usize> = None;
    let mut changed = false;

    for line in input.split_inclusive('\n') {
        let trimmed = line.trim();

        if let Some(fence_len) = in_fence {
            changed = true;
            let close_ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
            if close_ticks >= fence_len && trimmed[close_ticks..].is_empty() {
                in_fence = None;
            }
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            continue;
        }

        // Handle one or more fenced spans on the same line (both line-start and mid-line).
        if line.contains("```") {
            changed = true;
            let has_nl = line.ends_with('\n');
            let mut rem = line;
            let mut emitted_on_line = false;

            while let Some(pos) = rem.find("```") {
                let before = &rem[..pos];
                if !before.trim().is_empty() || emitted_on_line {
                    if !emitted_on_line && !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(before);
                    if !before.trim().is_empty() {
                        emitted_on_line = true;
                    }
                }

                let after_start = &rem[pos..];
                let ticks = after_start.bytes().take_while(|&b| b == b'`').count();
                let rest = &after_start[ticks..];
                let close_seq = "`".repeat(ticks);
                if let Some(close_pos) = rest.find(&close_seq) {
                    let tail = &rest[close_pos + ticks..];
                    if emitted_on_line
                        && !out.ends_with(char::is_whitespace)
                        && !tail.starts_with(char::is_whitespace)
                        && !tail.trim().is_empty()
                    {
                        out.push(' ');
                    }
                    rem = if !emitted_on_line {
                        tail.trim_start()
                    } else {
                        tail
                    };
                } else {
                    in_fence = Some(ticks);
                    rem = "";
                    break;
                }
            }

            if !rem.is_empty() {
                if !emitted_on_line
                    && !out.is_empty()
                    && !out.ends_with('\n')
                    && !rem.trim().is_empty()
                {
                    out.push('\n');
                }
                out.push_str(rem);
                if !rem.trim().is_empty() {
                    emitted_on_line = true;
                }
            }

            if (has_nl || !emitted_on_line) && !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            continue;
        }

        if is_markdown_pipe_table_line(trimmed) {
            changed = true;
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            continue;
        }

        out.push_str(line);
    }

    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(input)
    }
}

fn strip_markdown_and_urls(input: &str) -> Cow<'_, str> {
    static IMG_RE: OnceLock<Regex> = OnceLock::new();
    static LINK_RE: OnceLock<Regex> = OnceLock::new();
    static REF_DEF_RE: OnceLock<Regex> = OnceLock::new();
    static REF_LINK_RE: OnceLock<Regex> = OnceLock::new();
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    static HR_RE: OnceLock<Regex> = OnceLock::new();
    static HEADING_RE: OnceLock<Regex> = OnceLock::new();
    static QUOTE_RE: OnceLock<Regex> = OnceLock::new();
    static BULLET_RE: OnceLock<Regex> = OnceLock::new();
    static UNDERSCORE_INNER_RE: OnceLock<Regex> = OnceLock::new();
    static POW_STAR_RE: OnceLock<Regex> = OnceLock::new();
    static MUL_STAR_RE: OnceLock<Regex> = OnceLock::new();
    static MD_CHARS_RE: OnceLock<Regex> = OnceLock::new();
    static EMPTY_PARENS_RE: OnceLock<Regex> = OnceLock::new();

    let img_re = IMG_RE
        .get_or_init(|| Regex::new(r"!\[([^\]]*)\]\((?:[^()\s]|\([^()\s]*\))*\)").unwrap());
    let link_re = LINK_RE
        .get_or_init(|| Regex::new(r"\[([^\]]+)\]\((?:[^()\s]|\([^()\s]*\))*\)").unwrap());
    let ref_def_re =
        REF_DEF_RE.get_or_init(|| Regex::new(r"(?m)^\s*\[[^\]]+\]:\s*\S+.*$").unwrap());
    let ref_link_re = REF_LINK_RE.get_or_init(|| Regex::new(r"\[([^\]]+)\]\[[^\]]*\]").unwrap());
    let url_re = URL_RE
        .get_or_init(|| Regex::new(r#"(?i)\b(?:https?://|www\.)[^\s\)\]\}>"']+"#).unwrap());
    let hr_re = HR_RE.get_or_init(|| Regex::new(r"(?m)^\s*(?:[-*_]\s*){3,}$").unwrap());
    let heading_re = HEADING_RE.get_or_init(|| Regex::new(r"(?m)^\s{0,3}#{1,6}\s+").unwrap());
    let quote_re = QUOTE_RE.get_or_init(|| {
        Regex::new(
            r"(?m)^[ \t]{0,3}(?P<markers>(?:>[ \t]*)+)(?P<peek>=|[+\-−](?:[$€₽£¥]\s*)?\d|[$€₽£¥]\s*\d|\d)?",
        )
        .unwrap()
    });
    let bullet_re = BULLET_RE.get_or_init(|| Regex::new(r"(?m)^\s*[-*+•]\s+").unwrap());
    let underscore_inner_re =
        UNDERSCORE_INNER_RE.get_or_init(|| Regex::new(r"([[:alnum:]])_+([[:alnum:]])").unwrap());
    let pow_star_re = POW_STAR_RE.get_or_init(|| Regex::new(r"(\d+)\s*\*\*\s*(\d+)").unwrap());
    let mul_star_re = MUL_STAR_RE.get_or_init(|| Regex::new(r"(\d)\s*\*\s*(\d)").unwrap());
    let md_chars_re = MD_CHARS_RE.get_or_init(|| Regex::new(r"[`*_]+").unwrap());
    let empty_parens_re =
        EMPTY_PARENS_RE.get_or_init(|| Regex::new(r"\(\s*\)|\[\s*\]").unwrap());

    let mut s: Cow<'_, str> = strip_fenced_code_and_pipe_tables(input);
    if s.contains('[') {
        if s.contains("![") {
            if let Cow::Owned(next) = img_re.replace_all(&s, "$1") {
                s = Cow::Owned(next);
            }
        }
        if s.contains("](") {
            if let Cow::Owned(next) = link_re.replace_all(&s, "$1") {
                s = Cow::Owned(next);
            }
        }
        if s.contains("]:") {
            if let Cow::Owned(next) = ref_def_re.replace_all(&s, "") {
                s = Cow::Owned(next);
            }
        }
        if s.contains("][") {
            if let Cow::Owned(next) = ref_link_re.replace_all(&s, "$1") {
                s = Cow::Owned(next);
            }
        }
    }
    if s.contains("://")
        || s.as_bytes()
            .windows(4)
            .any(|w| w.eq_ignore_ascii_case(b"www."))
    {
        if let Cow::Owned(next) = url_re.replace_all(&s, "") {
            s = Cow::Owned(next);
        }
        if s.contains('(') || s.contains('[') {
            if let Cow::Owned(next) = empty_parens_re.replace_all(&s, "") {
                s = Cow::Owned(next);
            }
        }
    }
    if s.bytes().filter(|b| matches!(b, b'-' | b'*' | b'_')).count() >= 3 {
        if let Cow::Owned(next) = hr_re.replace_all(&s, " ") {
            s = Cow::Owned(next);
        }
    }
    if s.contains('#') {
        if let Cow::Owned(next) = heading_re.replace_all(&s, "") {
            s = Cow::Owned(next);
        }
    }
    if s.contains('>') {
        // Keep single line-leading `>` before comparisons (`> 50%`, `>= 10`, `> -5 °C`, `>$10`) while stripping blockquotes and nested `>>`.
        if let Cow::Owned(next) = quote_re.replace_all(&s, |caps: &Captures| {
            let is_single_gt = caps["markers"].bytes().filter(|&b| b == b'>').count() == 1;
            if is_single_gt && caps.name("peek").is_some() {
                return caps[0].to_string();
            }
            caps.name("peek")
                .map(|m| m.as_str())
                .unwrap_or("")
                .to_string()
        }) {
            s = Cow::Owned(next);
        }
    }
    if s.contains('\n')
        || s.trim_start_matches([' ', '\t'])
            .starts_with(['-', '*', '+', '•'])
    {
        if let Cow::Owned(next) = bullet_re.replace_all(&s, "") {
            s = Cow::Owned(next);
        }
    }
    if s.contains('_') {
        if let Cow::Owned(next) = underscore_inner_re.replace_all(&s, "$1 $2") {
            s = Cow::Owned(next);
        }
        if s.contains('_') {
            if let Cow::Owned(next) = underscore_inner_re.replace_all(&s, "$1 $2") {
                s = Cow::Owned(next);
            }
        }
    }
    if s.contains("~~") {
        s = Cow::Owned(s.replace("~~", ""));
    }
    if s.contains('*') {
        if s.contains("**") {
            while let Cow::Owned(next) = pow_star_re.replace_all(&s, "$1 в степени $2") {
                s = Cow::Owned(next);
            }
        }
        while let Cow::Owned(next) = mul_star_re.replace_all(&s, "$1 умножить на $2") {
            s = Cow::Owned(next);
        }
    }
    if s.bytes().any(|b| matches!(b, b'`' | b'*' | b'_')) {
        if let Cow::Owned(next) = md_chars_re.replace_all(&s, "") {
            s = Cow::Owned(next);
        }
    }
    s
}

fn version_seg_to_words(seg: &str) -> String {
    if seg.len() > 1 && seg.starts_with('0') {
        let leading_zeros = seg.bytes().take_while(|&b| b == b'0').count();
        let rest = &seg[leading_zeros..];
        let mut parts = vec!["ноль".to_string(); leading_zeros];
        if !rest.is_empty() {
            parts.push(integer_str_to_ru_words_case(rest, Gender::Masculine, Case::Nom).0);
        }
        return parts.join(" ");
    }
    integer_str_to_ru_words_case(seg, Gender::Masculine, Case::Nom).0
}

/// Converts Russian phone numbers (`+7 (999) 123-45-67`, `8 (999) 123-45-67`, `+7 999 123 45 67`, etc.)
/// into natural comma-grouped spoken phrases before grouped-number coalescing runs.
fn normalize_phones(input: &str) -> Cow<'_, str> {
    // Every Russian phone number contains 11 digits (+7/8 + 3 + 3 + 2 + 2).
    if !has_phone_prefix(input) || input.bytes().filter(|b| b.is_ascii_digit()).count() < 11 {
        return Cow::Borrowed(input);
    }
    static PHONE_RE: OnceLock<Regex> = OnceLock::new();
    let phone_re = PHONE_RE.get_or_init(|| {
        Regex::new(
            r"(?P<prefix>\+7|\b8)(?:[ \u{00A0}\u{202F}\-]*\((?P<g1p>\d{3})\)[ \u{00A0}\u{202F}\-]*|[ \u{00A0}\u{202F}\-]+(?P<g1s>\d{3})[ \u{00A0}\u{202F}\-]+)(?P<g2>\d{3})[ \u{00A0}\u{202F}\-]+(?P<g3>\d{2})[ \u{00A0}\u{202F}\-]+(?P<g4>\d{2})\b|\+7(?P<cg1>\d{3})(?P<cg2>\d{3})(?P<cg3>\d{2})(?P<cg4>\d{2})\b",
        )
        .unwrap()
    });

    replace_with_ctx(input, phone_re, |left, caps, _| {
        // Guard against attaching to a preceding letter or digit.
        if let Some(prev) = left.chars().next_back() {
            if prev.is_alphanumeric() {
                return caps[0].to_string();
            }
        }
        if let Some(cg1) = caps.name("cg1") {
            return format!(
                "плюс семь, {}, {}, {}, {}",
                version_seg_to_words(cg1.as_str()),
                version_seg_to_words(&caps["cg2"]),
                version_seg_to_words(&caps["cg3"]),
                version_seg_to_words(&caps["cg4"]),
            );
        }
        let prefix = if &caps["prefix"] == "+7" {
            "плюс семь"
        } else {
            "восемь"
        };
        let g1 = caps
            .name("g1p")
            .or_else(|| caps.name("g1s"))
            .map(|m| m.as_str())
            .unwrap_or("");
        format!(
            "{prefix}, {}, {}, {}, {}",
            version_seg_to_words(g1),
            version_seg_to_words(&caps["g2"]),
            version_seg_to_words(&caps["g3"]),
            version_seg_to_words(&caps["g4"]),
        )
    })
}

/// Coalesces space / NBSP / narrow-NBSP grouped thousands (`10 000`, `1\u{00A0}500`, `2\u{202F}000\u{202F}000`)
/// while guarding against phone tails, decimal continuations, and non-grouped digit sequences.
fn coalesce_grouped_thousands(input: &str) -> Cow<'_, str> {
    if !input.bytes().any(|b| b.is_ascii_digit()) {
        return Cow::Borrowed(input);
    }
    static GROUPED_RE: OnceLock<Regex> = OnceLock::new();
    let grouped_re = GROUPED_RE
        .get_or_init(|| Regex::new(r"[1-9]\d{0,2}(?:[ \u{00A0}\u{202F}]\d{3})+").unwrap());

    let mut iter = grouped_re.find_iter(input).peekable();
    if iter.peek().is_none() {
        return Cow::Borrowed(input);
    }

    let mut out = String::with_capacity(input.len());
    let mut last = 0;
    let mut changed = false;

    for m in iter {
        let before = &input[..m.start()];
        let after = &input[m.end()..];

        let mut before_chars = before.chars();
        let bad_before = match before_chars.next_back() {
            Some(c) if c.is_alphanumeric() || matches!(c, '.' | ',' | ':') => true,
            Some('-') => before_chars.next_back().is_some_and(char::is_alphabetic),
            _ => false,
        };
        let bad_after = after
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit());
        // Protect phone-like hyphen tail (e.g. `123 456-78-90`).
        let phone_tail = after.len() >= 6 && {
            let b = after.as_bytes();
            b[0] == b'-'
                && b[1].is_ascii_digit()
                && b[2].is_ascii_digit()
                && b[3] == b'-'
                && b[4].is_ascii_digit()
                && b[5].is_ascii_digit()
                && !b.get(6).is_some_and(|c| c.is_ascii_digit())
        };

        if bad_before || bad_after || phone_tail {
            continue;
        }

        out.push_str(&input[last..m.start()]);
        for ch in m.as_str().chars() {
            if !matches!(ch, ' ' | '\u{00A0}' | '\u{202F}') {
                out.push(ch);
            }
        }
        last = m.end();
        changed = true;
    }

    if !changed {
        return Cow::Borrowed(input);
    }
    out.push_str(&input[last..]);
    Cow::Owned(out)
}

fn format_clock_time(h: u64, m: u64, sec: Option<u64>, case: Case) -> String {
    let h_str = h.to_string();
    let h_part = format_unit_in_case("", &h_str, &UNIT_HOUR, case);
    if m == 0 && sec.is_none() {
        return h_part;
    }
    let m_str = m.to_string();
    let m_part = format_unit_in_case("", &m_str, &UNIT_MINUTE, case);
    if let Some(sv) = sec {
        let s_str = sv.to_string();
        let s_part = format_unit_in_case("", &s_str, &UNIT_SECOND, case);
        format!("{h_part} {m_part} {s_part}")
    } else {
        format!("{h_part} {m_part}")
    }
}

fn normalize_abbreviations_dates_time(input: &str) -> Cow<'_, str> {
    static TD_RE: OnceLock<Regex> = OnceLock::new();
    static TP_RE: OnceLock<Regex> = OnceLock::new();
    static TE_RE: OnceLock<Regex> = OnceLock::new();
    static MMHG_NUM_RE: OnceLock<Regex> = OnceLock::new();
    static MMHG_BARE_RE: OnceLock<Regex> = OnceLock::new();
    static CITY_G_RE: OnceLock<Regex> = OnceLock::new();
    static DATE_TEXT_RE: OnceLock<Regex> = OnceLock::new();
    static DATE_NUM_RE: OnceLock<Regex> = OnceLock::new();
    static YEAR_ORD_G_RE: OnceLock<Regex> = OnceLock::new();
    static YEAR_G_RE: OnceLock<Regex> = OnceLock::new();
    static YEAR_WORD_RE: OnceLock<Regex> = OnceLock::new();
    static TIME_RE: OnceLock<Regex> = OnceLock::new();

    let td_re = TD_RE.get_or_init(|| Regex::new(r"(?i)\bт\.\s*д\.").unwrap());
    let tp_re = TP_RE.get_or_init(|| Regex::new(r"(?i)\bт\.\s*п\.").unwrap());
    let te_re = TE_RE.get_or_init(|| Regex::new(r"(?i)\bт\.\s*е\.").unwrap());
    let mmhg_num_re = MMHG_NUM_RE.get_or_init(|| {
        Regex::new(r"(?i)(?P<sign>[+\-−])?(?:(?P<lo>\d+)(?P<dash>[-–—]))?(?P<num>\d+)\s*мм\s*рт\.?\s*ст\.?")
            .unwrap()
    });
    let mmhg_bare_re =
        MMHG_BARE_RE.get_or_init(|| Regex::new(r"(?i)\bмм\s*рт\.?\s*ст\.?").unwrap());
    let city_g_re = CITY_G_RE.get_or_init(|| {
        Regex::new(r"(?P<pre>\d\s*)?\bг\.\s*(?P<city>[А-ЯЁ][а-яёА-ЯЁ\-]+)").unwrap()
    });
    let date_text_re = DATE_TEXT_RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b([0-3]?\d)\s+(января|февраля|марта|апреля|мая|июня|июля|августа|сентября|октября|ноября|декабря)(?:\s+(1\d{3}|2\d{3})\s*(?:года|г\.?)?)?",
        )
        .unwrap()
    });
    let date_num_re = DATE_NUM_RE.get_or_init(|| {
        Regex::new(r"\b(0?[1-9]|[12]\d|3[01])\.(0?[1-9]|1[0-2])\.(1\d{3}|2\d{3})\b").unwrap()
    });
    let year_ord_g_re = YEAR_ORD_G_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(1\d{3}|2\d{3})-(го|му|ом|ем|ём|ым|им|й|м)\s*г\.").unwrap()
    });
    let year_g_re = YEAR_G_RE.get_or_init(|| Regex::new(r"(?i)\b(1\d{3}|2\d{3})\s*г\.").unwrap());
    let year_word_re =
        YEAR_WORD_RE.get_or_init(|| Regex::new(r"(?i)\b(1\d{3}|2\d{3})\s+(году|года|год)\b").unwrap());
    let time_re = TIME_RE.get_or_init(|| {
        Regex::new(r"(?P<pre>[.:])?\b([01]?\d|2[0-3]):([0-5]\d)(?::([0-5]\d))?\b").unwrap()
    });

    let mut s: Cow<'_, str> = Cow::Borrowed(input);
    if s.contains("рт") || s.contains("РТ") || s.contains("Рт") {
        if let Cow::Owned(next) = replace_with_ctx(&s, mmhg_num_re, |left, caps, right| {
            replace_unit_match(left, caps, right, &UNIT_MMHG)
        }) {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = mmhg_bare_re.replace_all(&s, "миллиметров ртутного столба") {
            s = Cow::Owned(next);
        }
    }

    if s.contains('.') {
        if s.contains("т.") || s.contains("Т.") {
            if let Cow::Owned(next) = td_re.replace_all(&s, "так далее") {
                s = Cow::Owned(next);
            }
            if let Cow::Owned(next) = tp_re.replace_all(&s, "тому подобное") {
                s = Cow::Owned(next);
            }
            if let Cow::Owned(next) = te_re.replace_all(&s, "то есть") {
                s = Cow::Owned(next);
            }
        }
        if has_digit_sep_digit(&s, b'.') {
            if let Cow::Owned(next) = replace_with_ctx(&s, date_num_re, |left, caps, _| {
                let day = caps[1].parse::<u32>().unwrap_or(0);
                let month = caps[2].parse::<u32>().unwrap_or(0);
                let year = caps[3].parse::<u64>().unwrap_or(0);
                match (
                    ordinal_day_1_to_31(day, left),
                    month_genitive_from_num(month),
                    ordinal_to_ru_words(year, Gender::Masculine, false, Case::Gen),
                ) {
                    (Some(d), Some(m), Some(y)) => format!("{d} {m} {y} года"),
                    _ => caps[0].to_string(),
                }
            }) {
                s = Cow::Owned(next);
            }
        }
    }

    if s.bytes().any(|b| b.is_ascii_digit()) {
        if let Cow::Owned(next) = replace_with_ctx(&s, date_text_re, |left, caps, _| {
            let day = caps[1].parse::<u32>().unwrap_or(0);
            if let Some(day_ord) = ordinal_day_1_to_31(day, left) {
                let month = caps[2].to_lowercase();
                if let Some(year_m) = caps.get(3) {
                    let y = year_m.as_str().parse::<u64>().unwrap_or(0);
                    let y_ord = ordinal_to_ru_words(y, Gender::Masculine, false, Case::Gen)
                        .unwrap_or_else(|| y.to_string());
                    format!("{day_ord} {month} {y_ord} года")
                } else {
                    format!("{day_ord} {month}")
                }
            } else {
                caps[0].to_string()
            }
        }) {
            s = Cow::Owned(next);
        }

        if s.contains('.') && (s.contains('г') || s.contains('Г')) {
            if s.contains('-') {
                if let Cow::Owned(next) = replace_with_ctx(&s, year_ord_g_re, |left, caps, _| {
                    let y = caps[1].parse::<u64>().unwrap_or(0);
                    let suf = caps[2].to_lowercase();
                    let prev = trailing_ru_words(left, 1);
                    let prev_w = prev.last().map(String::as_str);
                    let (case, noun) = match suf.as_str() {
                        "го" => (Case::Gen, "года"),
                        "му" => (Case::Dat, "году"),
                        "ом" | "ем" | "ём" => (Case::Prep, "году"),
                        "ым" | "им" => (Case::Ins, "годом"),
                        "м" => {
                            if matches!(
                                prev_w,
                                Some("с" | "со" | "под" | "над" | "перед" | "между")
                            ) {
                                (Case::Ins, "годом")
                            } else {
                                (Case::Prep, "году")
                            }
                        }
                        "й" => (Case::Nom, "год"),
                        _ => (Case::Gen, "года"),
                    };
                    let ord = ordinal_to_ru_words(y, Gender::Masculine, false, case)
                        .unwrap_or_else(|| y.to_string());
                    format!("{ord} {noun}")
                }) {
                    s = Cow::Owned(next);
                }
            }

            if let Cow::Owned(next) = replace_with_ctx(&s, year_g_re, |left, caps, _| {
                let y = caps[1].parse::<u64>().unwrap_or(0);
                let prev = trailing_ru_words(left, 1);
                let prev_w = prev.last().map(String::as_str);
                let (case, noun) = match prev_w {
                    Some("в" | "во" | "о" | "об" | "обо" | "при") => (Case::Prep, "году"),
                    Some("на") => (Case::Acc, "год"),
                    Some("к" | "ко") => (Case::Dat, "году"),
                    _ => (Case::Gen, "года"),
                };
                let ord = ordinal_to_ru_words(y, Gender::Masculine, false, case)
                    .unwrap_or_else(|| y.to_string());
                format!("{ord} {noun}")
            }) {
                s = Cow::Owned(next);
            }
        }

        if s.contains('г') || s.contains('Г') {
            if let Cow::Owned(next) = replace_with_ctx(&s, year_word_re, |left, caps, _| {
                let y = caps[1].parse::<u64>().unwrap_or(0);
                let form_lower = caps[2].to_lowercase();
                let prev = trailing_ru_words(left, 1);
                let prev_w = prev.last().map(String::as_str);
                let (case, noun) = match form_lower.as_str() {
                    "году" => {
                        if matches!(prev_w, Some("к" | "ко")) {
                            (Case::Dat, "году")
                        } else {
                            (Case::Prep, "году")
                        }
                    }
                    "года" => (Case::Gen, "года"),
                    _ => (Case::Nom, "год"),
                };
                let ord = ordinal_to_ru_words(y, Gender::Masculine, false, case)
                    .unwrap_or_else(|| y.to_string());
                format!("{ord} {noun}")
            }) {
                s = Cow::Owned(next);
            }
        }

        if s.contains(':') {
            if let Cow::Owned(next) = replace_with_ctx(&s, time_re, |left, caps, right| {
                if caps.name("pre").is_some() {
                    return caps[0].to_string();
                }
                let h = caps[2].parse::<u64>().unwrap_or(0);
                let m = caps[3].parse::<u64>().unwrap_or(0);
                let sec = caps.get(4).and_then(|g| g.as_str().parse::<u64>().ok());
                let raw_case = detect_left_case(left, right, false);
                let case = match raw_case {
                    Case::Gen | Case::Dat => raw_case,
                    _ => Case::Nom,
                };
                format_clock_time(h, m, sec, case)
            }) {
                s = Cow::Owned(next);
            }
        }
    }

    if s.contains("г.") {
        // Leave `<num> г.` for the gram unit rule instead of expanding as "город".
        if let Cow::Owned(next) = city_g_re.replace_all(&s, |caps: &Captures| {
            if caps.name("pre").is_some() {
                caps[0].to_string()
            } else {
                format!("город {}", &caps["city"])
            }
        }) {
            s = Cow::Owned(next);
        }
    }

    s
}

fn trailing_punct_and_space(full: &str) -> (&'static str, &'static str) {
    let trailing = match full.chars().last() {
        Some(',') => ",",
        Some(';') => ";",
        Some(':') => ":",
        Some('!') => "!",
        Some('?') => "?",
        Some(')') => ")",
        Some(']') => "]",
        Some('"') => "\"",
        Some('\'') => "'",
        Some('»') => "»",
        _ => "",
    };
    let space_after = if full.ends_with(char::is_whitespace) {
        " "
    } else {
        ""
    };
    (trailing, space_after)
}

fn replace_unit_match(left: &str, caps: &Captures<'_>, right: &str, unit: &UnitForms) -> String {
    let raw_sign = caps.name("sign").map(|m| m.as_str()).unwrap_or("");
    let lo = caps.name("lo").map(|m| m.as_str());
    let dash = caps.name("dash").map(|m| m.as_str());
    let prev_ch = left.chars().next_back();
    if !raw_sign.is_empty() {
        let valid_unary_before = match prev_ch {
            None => true,
            Some(c) => c.is_whitespace() || matches!(c, '(' | '[' | '«' | ',' | ':' | ';' | '='),
        };
        if valid_unary_before {
            let eff_left = if prev_ch.is_none_or(char::is_whitespace) {
                left
            } else {
                ""
            };
            let case = detect_left_case(eff_left, right, lo.is_some());
            return format_range_unit_in_case(raw_sign, lo, dash, &caps["num"], unit, case);
        }
        // Attached sign after letter/digit (e.g. "GPT-4 кг", "10+5 кг"): keep sign literal.
        return format!(
            "{raw_sign}{}",
            format_range_unit_in_case("", lo, dash, &caps["num"], unit, Case::Nom)
        );
    }
    let attached_alpha = prev_ch.is_some_and(char::is_alphabetic);
    let eff_left = if attached_alpha { "" } else { left };
    let case = detect_left_case(eff_left, right, lo.is_some());
    let lead = if attached_alpha { " " } else { "" };
    format!(
        "{lead}{}",
        format_range_unit_in_case("", lo, dash, &caps["num"], unit, case)
    )
}

fn normalize_units_and_currencies(input: &str) -> Cow<'_, str> {
    static LE_NUM_PRE_RE: OnceLock<Regex> = OnceLock::new();
    static GE_NUM_PRE_RE: OnceLock<Regex> = OnceLock::new();
    static LT_NUM_PRE_RE: OnceLock<Regex> = OnceLock::new();
    static GT_NUM_PRE_RE: OnceLock<Regex> = OnceLock::new();
    static APPROX_TILDE_RE: OnceLock<Regex> = OnceLock::new();
    static TEMP_RE: OnceLock<Regex> = OnceLock::new();
    static PCT_RE: OnceLock<Regex> = OnceLock::new();
    static PERMILLE_RE: OnceLock<Regex> = OnceLock::new();
    static DOLLAR_PRE_RE: OnceLock<Regex> = OnceLock::new();
    static DOLLAR_POST_RE: OnceLock<Regex> = OnceLock::new();
    static EURO_PRE_RE: OnceLock<Regex> = OnceLock::new();
    static EURO_POST_RE: OnceLock<Regex> = OnceLock::new();
    static POUND_PRE_RE: OnceLock<Regex> = OnceLock::new();
    static POUND_POST_RE: OnceLock<Regex> = OnceLock::new();
    static YEN_PRE_RE: OnceLock<Regex> = OnceLock::new();
    static YEN_POST_RE: OnceLock<Regex> = OnceLock::new();
    static RUB_RE: OnceLock<Regex> = OnceLock::new();
    static KMH_RE: OnceLock<Regex> = OnceLock::new();
    static KMS_RE: OnceLock<Regex> = OnceLock::new();
    static MS_RE: OnceLock<Regex> = OnceLock::new();
    static RATE_BYTES_RE: OnceLock<Regex> = OnceLock::new();
    static AREA_VOL_RE: OnceLock<Regex> = OnceLock::new();
    static BYTES_RE: OnceLock<Regex> = OnceLock::new();
    static DIST_RE: OnceLock<Regex> = OnceLock::new();
    static TIME_UNIT_RE: OnceLock<Regex> = OnceLock::new();
    static PIECE_RE: OnceLock<Regex> = OnceLock::new();
    static CYR_UNITS_RE: OnceLock<Regex> = OnceLock::new();
    static GRAM_RE: OnceLock<Regex> = OnceLock::new();

    if !input.bytes().any(|b| b.is_ascii_digit()) {
        return Cow::Borrowed(input);
    }

    let approx_tilde_re = APPROX_TILDE_RE
        .get_or_init(|| Regex::new(r"(?P<pre>^|[\s(\[«,:;=])~\s*(?P<d>\d)").unwrap());
    let temp_re = TEMP_RE.get_or_init(|| {
        Regex::new(
            r"(?:(?P<sign>[+\-−])\s*)?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*(?:°(?P<ug>[CcСсFf])\b|°\s+(?P<us>[CСF])\b|(?P<sym>[℃℉])|°)",
        )
        .unwrap()
    });
    let pct_re = PCT_RE.get_or_init(|| {
        Regex::new(
            r"(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*%",
        )
        .unwrap()
    });
    let permille_re = PERMILLE_RE.get_or_init(|| {
        Regex::new(
            r"(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*‰",
        )
        .unwrap()
    });
    let dollar_pre_re = DOLLAR_PRE_RE.get_or_init(|| {
        Regex::new(
            r"(?P<sign>[+\-−])?\$\s*(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)",
        )
        .unwrap()
    });
    let dollar_post_re = DOLLAR_POST_RE.get_or_init(|| {
        Regex::new(
            r"(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*\$",
        )
        .unwrap()
    });
    let euro_pre_re = EURO_PRE_RE.get_or_init(|| {
        Regex::new(
            r"(?P<sign>[+\-−])?€\s*(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)",
        )
        .unwrap()
    });
    let euro_post_re = EURO_POST_RE.get_or_init(|| {
        Regex::new(
            r"(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*€",
        )
        .unwrap()
    });
    let pound_pre_re = POUND_PRE_RE.get_or_init(|| {
        Regex::new(
            r"(?P<sign>[+\-−])?£\s*(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)",
        )
        .unwrap()
    });
    let pound_post_re = POUND_POST_RE.get_or_init(|| {
        Regex::new(
            r"(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*£",
        )
        .unwrap()
    });
    let yen_pre_re = YEN_PRE_RE.get_or_init(|| {
        Regex::new(
            r"(?P<sign>[+\-−])?¥\s*(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)",
        )
        .unwrap()
    });
    let yen_post_re = YEN_POST_RE.get_or_init(|| {
        Regex::new(
            r"(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*¥",
        )
        .unwrap()
    });
    let rub_re = RUB_RE.get_or_init(|| {
        Regex::new(
            r#"(?i)(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*(?:₽|руб\.?(?:\b|\s|$|[,;:!?\)\]"'»]))"#,
        )
        .unwrap()
    });
    let kmh_re = KMH_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*км/ч\b",
        )
        .unwrap()
    });
    let kms_re = KMS_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*км/с\b",
        )
        .unwrap()
    });
    let ms_re = MS_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*м/с\b",
        )
        .unwrap()
    });
    let rate_bytes_re = RATE_BYTES_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*(?P<unit>КБ|МБ|ГБ|ТБ|Кбит|Мбит|Гбит)/с\b",
        )
        .unwrap()
    });
    let area_vol_re = AREA_VOL_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*(?P<unit>см²|км²|м²|м³)",
        )
        .unwrap()
    });
    let bytes_re = BYTES_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*(?P<unit>КБ|МБ|ГБ|ТБ)\b",
        )
        .unwrap()
    });
    let dist_re = DIST_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*(?P<unit>кг|см|мм|км|м)\b",
        )
        .unwrap()
    });
    let time_unit_re = TIME_UNIT_RE.get_or_init(|| {
        Regex::new(
            r#"(?i)(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*(?P<unit>мин|сек)\.?(?:\b|\s|$|[,;:!?\)\]"'»])"#,
        )
        .unwrap()
    });
    let piece_re = PIECE_RE.get_or_init(|| {
        Regex::new(
            r#"(?i)(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*шт\.?(?:\b|\s|$|[,;:!?\)\]"'»])"#,
        )
        .unwrap()
    });
    let cyr_units_re = CYR_UNITS_RE.get_or_init(|| {
        Regex::new(
            r"(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*(?P<unit>(?i:мс|мл|л|кГц|МГц|ГГц|Гц|кВт|Вт|ч))\b(?P<dot>\.)?(?P<after>\s+[А-ЯЁA-Z])?",
        )
        .unwrap()
    });
    let gram_re = GRAM_RE.get_or_init(|| {
        Regex::new(
            r"(?P<sign>[+\-−])?(?:(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—]))?(?P<num>\d+(?:[.,]\d+)?)\s*(?i:гр?)\b(?P<dot>\.)?(?P<after>\s+[А-ЯЁA-Z])?",
        )
        .unwrap()
    });

    let mut s: Cow<'_, str> = Cow::Borrowed(input);

    // Expand comparisons before digits/signs/currencies so left-context Genitive governance applies.
    if s.contains('≤') {
        s = Cow::Owned(s.replace('≤', " меньше или равно "));
    }
    if s.contains('≥') {
        s = Cow::Owned(s.replace('≥', " больше или равно "));
    }
    if s.contains('<') || s.contains('>') {
        if s.contains("<=") {
            let le_num_pre_re = LE_NUM_PRE_RE.get_or_init(|| {
                Regex::new(r"<=\s*(?P<rhs>[+\-−](?:[$€₽£¥]\s*)?\d|[$€₽£¥]\s*\d|\d)").unwrap()
            });
            if let Cow::Owned(next) = le_num_pre_re.replace_all(&s, " меньше или равно ${rhs}") {
                s = Cow::Owned(next);
            }
        }
        if s.contains(">=") {
            let ge_num_pre_re = GE_NUM_PRE_RE.get_or_init(|| {
                Regex::new(r">=\s*(?P<rhs>[+\-−](?:[$€₽£¥]\s*)?\d|[$€₽£¥]\s*\d|\d)").unwrap()
            });
            if let Cow::Owned(next) = ge_num_pre_re.replace_all(&s, " больше или равно ${rhs}") {
                s = Cow::Owned(next);
            }
        }
        if s.contains('<') {
            let lt_num_pre_re = LT_NUM_PRE_RE.get_or_init(|| {
                Regex::new(r"<\s*(?P<rhs>[+\-−](?:[$€₽£¥]\s*)?\d|[$€₽£¥]\s*\d|\d)").unwrap()
            });
            if let Cow::Owned(next) = lt_num_pre_re.replace_all(&s, " меньше ${rhs}") {
                s = Cow::Owned(next);
            }
        }
        if s.contains('>') {
            let gt_num_pre_re = GT_NUM_PRE_RE.get_or_init(|| {
                Regex::new(r"(?P<pre>^|[^\-=])>\s*(?P<rhs>[+\-−](?:[$€₽£¥]\s*)?\d|[$€₽£¥]\s*\d|\d)")
                    .unwrap()
            });
            if let Cow::Owned(next) = gt_num_pre_re.replace_all(&s, "${pre} больше ${rhs}") {
                s = Cow::Owned(next);
            }
        }
    }

    if s.contains('±') {
        s = Cow::Owned(s.replace('±', " плюс-минус "));
    }
    if s.contains('~') {
        if let Cow::Owned(next) = approx_tilde_re.replace_all(&s, "${pre}примерно ${d}") {
            s = Cow::Owned(next);
        }
    }

    if s.contains('°') || s.contains('℃') || s.contains('℉') {
        if let Cow::Owned(next) = replace_with_ctx(&s, temp_re, |left, caps, right| {
            let unit_char = caps
                .name("ug")
                .or_else(|| caps.name("us"))
                .or_else(|| caps.name("sym"))
                .map(|m| m.as_str())
                .unwrap_or("");
            let unit = match unit_char {
                "C" | "c" | "С" | "с" | "℃" => &UNIT_DEGREE_C,
                "F" | "f" | "℉" => &UNIT_DEGREE_F,
                _ => &UNIT_DEGREE,
            };
            let raw_sign = caps.name("sign").map(|m| m.as_str()).unwrap_or("");
            let lo = caps.name("lo").map(|m| m.as_str());
            let dash = caps.name("dash").map(|m| m.as_str());
            let prev_ch = left.chars().next_back();
            if !raw_sign.is_empty() {
                let valid_unary_before = match prev_ch {
                    None => true,
                    Some(c) => {
                        c.is_whitespace()
                            || matches!(c, '(' | '[' | '«' | ',' | ':' | ';' | '=' | '…' | '—' | '–' | '/')
                    }
                };
                if valid_unary_before {
                    let pre_sep = if matches!(prev_ch, Some('…' | ',' | ':' | ';')) {
                        " "
                    } else {
                        ""
                    };
                    let eff_left = if prev_ch.is_none_or(char::is_whitespace) {
                        left
                    } else {
                        ""
                    };
                    let case = detect_left_case(eff_left, right, lo.is_some());
                    return format!(
                        "{pre_sep}{}",
                        format_range_unit_in_case(raw_sign, lo, dash, &caps["num"], unit, case)
                    );
                }
                return format!(
                    "{raw_sign}{}",
                    format_range_unit_in_case("", lo, dash, &caps["num"], unit, Case::Nom)
                );
            }
            let attached_alpha = prev_ch.is_some_and(char::is_alphabetic);
            let eff_left = if attached_alpha { "" } else { left };
            let case = detect_left_case(eff_left, right, lo.is_some());
            let lead = if attached_alpha { " " } else { "" };
            format!(
                "{lead}{}",
                format_range_unit_in_case("", lo, dash, &caps["num"], unit, case)
            )
        }) {
            s = Cow::Owned(next);
        }
    }

    if s.contains('%') {
        if let Cow::Owned(next) = replace_with_ctx(&s, pct_re, |left, caps, right| {
            replace_unit_match(left, caps, right, &UNIT_PERCENT)
        }) {
            s = Cow::Owned(next);
        }
    }

    if s.contains('‰') {
        if let Cow::Owned(next) = replace_with_ctx(&s, permille_re, |left, caps, right| {
            replace_unit_match(left, caps, right, &UNIT_PERMILLE)
        }) {
            s = Cow::Owned(next);
        }
    }

    if s.contains('$') {
        for re in [dollar_pre_re, dollar_post_re] {
            if let Cow::Owned(next) = replace_with_ctx(&s, re, |left, caps, right| {
                replace_unit_match(left, caps, right, &UNIT_DOLLAR)
            }) {
                s = Cow::Owned(next);
            }
        }
    }
    if s.contains('€') {
        for re in [euro_pre_re, euro_post_re] {
            if let Cow::Owned(next) = replace_with_ctx(&s, re, |left, caps, right| {
                replace_unit_match(left, caps, right, &UNIT_EURO)
            }) {
                s = Cow::Owned(next);
            }
        }
    }
    if s.contains('£') {
        for re in [pound_pre_re, pound_post_re] {
            if let Cow::Owned(next) = replace_with_ctx(&s, re, |left, caps, right| {
                replace_unit_match(left, caps, right, &UNIT_POUND)
            }) {
                s = Cow::Owned(next);
            }
        }
    }
    if s.contains('¥') {
        for re in [yen_pre_re, yen_post_re] {
            if let Cow::Owned(next) = replace_with_ctx(&s, re, |left, caps, right| {
                replace_unit_match(left, caps, right, &UNIT_YEN)
            }) {
                s = Cow::Owned(next);
            }
        }
    }
    if !has_digit_before_non_ascii(&s) {
        return s;
    }
    if s.contains('₽') || s.contains("руб") || s.contains("Руб") || s.contains("РУБ") {
        if let Cow::Owned(next) = replace_with_ctx(&s, rub_re, |left, caps, right| {
            let (trailing, space_after) = trailing_punct_and_space(&caps[0]);
            format!(
                "{}{}{}",
                replace_unit_match(left, caps, right, &UNIT_RUBLE),
                trailing,
                space_after
            )
        }) {
            s = Cow::Owned(next);
        }
    }
    if s.contains('/') {
        for (re, unit) in [(kmh_re, &UNIT_KMH), (kms_re, &UNIT_KMS), (ms_re, &UNIT_MPS)] {
            if !s.contains('/') {
                break;
            }
            if let Cow::Owned(next) = replace_with_ctx(&s, re, |left, caps, right| {
                replace_unit_match(left, caps, right, unit)
            }) {
                s = Cow::Owned(next);
            }
        }
        if s.contains('/') {
            if let Cow::Owned(next) = replace_with_ctx(&s, rate_bytes_re, |left, caps, right| {
                let base = match caps["unit"].to_lowercase().as_str() {
                    "кб" => UNIT_KB,
                    "мб" => UNIT_MB,
                    "гб" => UNIT_GB,
                    "тб" => UNIT_TB,
                    "кбит" => UNIT_KBIT,
                    "мбит" => UNIT_MBIT,
                    _ => UNIT_GBIT,
                }
                .with_suffix(" в секунду");
                replace_unit_match(left, caps, right, &base)
            }) {
                s = Cow::Owned(next);
            }
        }
    }
    if !has_digit_before_non_ascii(&s) {
        return s;
    }
    if s.contains('²') || s.contains('³') {
        if let Cow::Owned(next) = replace_with_ctx(&s, area_vol_re, |left, caps, right| {
            let unit = match caps["unit"].to_lowercase().as_str() {
                "см²" => &UNIT_SQ_CM,
                "км²" => &UNIT_SQ_KM,
                "м³" => &UNIT_CU_M,
                _ => &UNIT_SQ_M,
            };
            replace_unit_match(left, caps, right, unit)
        }) {
            s = Cow::Owned(next);
        }
    }
    if s.contains('Б') || s.contains('б') {
        if let Cow::Owned(next) = replace_with_ctx(&s, bytes_re, |left, caps, right| {
            let unit = match caps["unit"].to_uppercase().as_str() {
                "КБ" => &UNIT_KB,
                "МБ" => &UNIT_MB,
                "ГБ" => &UNIT_GB,
                _ => &UNIT_TB,
            };
            replace_unit_match(left, caps, right, unit)
        }) {
            s = Cow::Owned(next);
        }
    }
    if s.contains('м') || s.contains('М') || s.contains('г') || s.contains('Г') {
        if let Cow::Owned(next) = replace_with_ctx(&s, dist_re, |left, caps, right| {
            let unit = match caps["unit"].to_lowercase().as_str() {
                "кг" => &UNIT_KG,
                "см" => &UNIT_CM,
                "мм" => &UNIT_MM,
                "км" => &UNIT_KM,
                _ => &UNIT_M,
            };
            replace_unit_match(left, caps, right, unit)
        }) {
            s = Cow::Owned(next);
        }
    }
    if s.contains("мин")
        || s.contains("Мин")
        || s.contains("МИН")
        || s.contains("сек")
        || s.contains("Сек")
        || s.contains("СЕК")
    {
        if let Cow::Owned(next) = replace_with_ctx(&s, time_unit_re, |left, caps, right| {
            let (trailing, space_after) = trailing_punct_and_space(&caps[0]);
            let unit = if caps["unit"].to_lowercase() == "мин" {
                &UNIT_MINUTE
            } else {
                &UNIT_SECOND
            };
            format!(
                "{}{}{}",
                replace_unit_match(left, caps, right, unit),
                trailing,
                space_after
            )
        }) {
            s = Cow::Owned(next);
        }
    }
    if s.contains("шт") || s.contains("Шт") || s.contains("ШТ") {
        if let Cow::Owned(next) = replace_with_ctx(&s, piece_re, |left, caps, right| {
            let (trailing, space_after) = trailing_punct_and_space(&caps[0]);
            format!(
                "{}{}{}",
                replace_unit_match(left, caps, right, &UNIT_PIECE),
                trailing,
                space_after
            )
        }) {
            s = Cow::Owned(next);
        }
    }
    if s.contains(['л', 'Л', 'ч', 'Ч', 'ц', 'Ц'])
        || s.contains("мс")
        || s.contains("Мс")
        || s.contains("МС")
        || s.contains("Вт")
        || s.contains("вт")
        || s.contains("ВТ")
    {
        if let Cow::Owned(next) = replace_with_ctx(&s, cyr_units_re, |left, caps, right| {
            let unit_lower = caps["unit"].to_lowercase();
            let unit = match unit_lower.as_str() {
                "мс" => &UNIT_MS,
                "ч" => &UNIT_HOUR,
                "мл" => &UNIT_ML,
                "л" => &UNIT_L,
                "гц" => &UNIT_HZ,
                "кгц" => &UNIT_KHZ,
                "мгц" => &UNIT_MHZ,
                "ггц" => &UNIT_GHZ,
                "квт" => &UNIT_KW,
                _ => &UNIT_W,
            };
            let dot_out = if caps.name("dot").is_some()
                && (unit_lower != "ч" || caps.name("after").is_some())
            {
                "."
            } else {
                ""
            };
            let after = caps.name("after").map(|m| m.as_str()).unwrap_or("");
            format!(
                "{}{dot_out}{after}",
                replace_unit_match(left, caps, right, unit)
            )
        }) {
            s = Cow::Owned(next);
        }
    }
    if s.contains('г') || s.contains('Г') {
        if let Cow::Owned(next) = replace_with_ctx(&s, gram_re, |left, caps, right| {
            let dot_out = if caps.name("dot").is_some() && caps.name("after").is_some() {
                "."
            } else {
                ""
            };
            let after = caps.name("after").map(|m| m.as_str()).unwrap_or("");
            format!(
                "{}{dot_out}{after}",
                replace_unit_match(left, caps, right, &UNIT_G)
            )
        }) {
            s = Cow::Owned(next);
        }
    }

    s
}

/// Expands Russian hyphenated ordinals (`2026-го`, `5-м`, `1-я`, `3-е`, `90-х`, `10-е`, `5-ю`, `2-й`).
fn normalize_ordinals(input: &str) -> Cow<'_, str> {
    if !has_digit_followed_by(input, b'-') {
        return Cow::Borrowed(input);
    }
    static ORD_RE: OnceLock<Regex> = OnceLock::new();
    let ord_re = ORD_RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?P<num>\d{1,4})-(?P<suf>ыми|ими|ое|ее|ая|яя|ые|ие|ых|их|ым|им|го|му|ом|ем|ём|ой|ей|ую|юю|я|й|м|е|ю|х|и)\b",
        )
        .unwrap()
    });

    replace_with_ctx(input, ord_re, |left, caps, right| {
        let Ok(n) = caps["num"].parse::<u64>() else {
            return caps[0].to_string();
        };
        if n > 9999 {
            return caps[0].to_string();
        }
        let suf = caps["suf"].to_lowercase();
        let prev = trailing_ru_words(left, 1);
        let prev_w = prev.last().map(String::as_str);

        let (gender, plural, case) = match suf.as_str() {
            "го" => (Gender::Masculine, false, Case::Gen),
            "му" => (Gender::Masculine, false, Case::Dat),
            "ом" | "ем" | "ём" => (Gender::Masculine, false, Case::Prep),
            "ым" | "им" => (Gender::Masculine, false, Case::Ins),
            "м" => {
                if matches!(prev_w, Some("с" | "со" | "под" | "над" | "перед" | "между")) {
                    (Gender::Masculine, false, Case::Ins)
                } else {
                    (Gender::Masculine, false, Case::Prep)
                }
            }
            "ая" | "яя" | "я" => (Gender::Feminine, false, Case::Nom),
            "ой" | "ей" => (Gender::Feminine, false, Case::Gen),
            "ую" | "юю" | "ю" => (Gender::Feminine, false, Case::Acc),
            "ое" | "ее" => (Gender::Neuter, false, Case::Nom),
            "ые" | "ие" | "и" => (Gender::Masculine, true, Case::Nom),
            "ых" | "их" | "х" => (Gender::Masculine, true, Case::Gen),
            "ыми" | "ими" => (Gender::Masculine, true, Case::Ins),
            "й" => {
                // shortcut: without a Russian noun gender lexicon, default `-й` to masc nom except after oblique governors.
                if matches!(
                    prev_w,
                    Some("около" | "до" | "от" | "из" | "без" | "после" | "для" | "к" | "ко" | "с" | "со")
                ) {
                    (Gender::Feminine, false, Case::Gen)
                } else {
                    (Gender::Masculine, false, Case::Nom)
                }
            }
            "е" => {
                let rw = first_ru_word(right);
                let neuter_right = rw
                    .as_deref()
                    .is_some_and(|w| is_month_word(w) || is_neuter_noun(w));
                if n != 3 && n >= 10 && n % 10 == 0 && !neuter_right {
                    (Gender::Masculine, true, Case::Nom)
                } else {
                    (Gender::Neuter, false, Case::Nom)
                }
            }
            _ => return caps[0].to_string(),
        };

        ordinal_to_ru_words(n, gender, plural, case).unwrap_or_else(|| caps[0].to_string())
    })
}

fn normalize_symbols_and_versions(input: &str) -> Cow<'_, str> {
    static VER_MULTI_RE: OnceLock<Regex> = OnceLock::new();
    static VER_V2_RE: OnceLock<Regex> = OnceLock::new();
    static VER_CTX_RE: OnceLock<Regex> = OnceLock::new();
    static VER_BRAND_RE: OnceLock<Regex> = OnceLock::new();
    static SHARP_RE: OnceLock<Regex> = OnceLock::new();
    static NUM_SIGN_RE: OnceLock<Regex> = OnceLock::new();
    static SECTION_RE: OnceLock<Regex> = OnceLock::new();
    static SLASH_24_7_RE: OnceLock<Regex> = OnceLock::new();
    static SLASH_DIV_RE: OnceLock<Regex> = OnceLock::new();
    static SLASH_FRAC_RE: OnceLock<Regex> = OnceLock::new();
    static ARROW_RE: OnceLock<Regex> = OnceLock::new();
    static LE_RE: OnceLock<Regex> = OnceLock::new();
    static GE_RE: OnceLock<Regex> = OnceLock::new();
    static LT_NUM_RE: OnceLock<Regex> = OnceLock::new();
    static GT_NUM_RE: OnceLock<Regex> = OnceLock::new();
    static LT_SPACED_RE: OnceLock<Regex> = OnceLock::new();
    static GT_SPACED_RE: OnceLock<Regex> = OnceLock::new();
    static MUL_DIM_RE: OnceLock<Regex> = OnceLock::new();
    static SUB_SPACED_RE: OnceLock<Regex> = OnceLock::new();
    static UNARY_MINUS_RE: OnceLock<Regex> = OnceLock::new();
    static EQ_RE: OnceLock<Regex> = OnceLock::new();
    static AMP_LATIN_RE: OnceLock<Regex> = OnceLock::new();
    static AT_EMAIL_RE: OnceLock<Regex> = OnceLock::new();
    static AT_HANDLE_RE: OnceLock<Regex> = OnceLock::new();

    let mut s: Cow<'_, str> = Cow::Borrowed(input);

    if has_digit_sep_digit(&s, b'.') {
        let ver_multi_re = VER_MULTI_RE
            .get_or_init(|| Regex::new(r"\b([vV])?(\d+(?:\.\d+){2,})(?::(\d+))?\b").unwrap());
        let ver_v2_re = VER_V2_RE.get_or_init(|| Regex::new(r"\b([vV])(\d+)\.(\d+)\b").unwrap());
        let ver_ctx_re = VER_CTX_RE.get_or_init(|| {
            Regex::new(r"(?i)\b(верси[яиюей]|version|ver\.?)\s+(\d+)\.(\d+)\b").unwrap()
        });
        let ver_brand_re = VER_BRAND_RE
            .get_or_init(|| Regex::new(r"\b([A-Z][A-Za-z0-9+-]*)\s+(\d+)\.(\d+)\b").unwrap());

        if let Cow::Owned(next) = ver_multi_re.replace_all(&s, |caps: &Captures| {
            let prefix = caps
                .get(1)
                .map(|m| format!("{} ", m.as_str()))
                .unwrap_or_default();
            let spoken = caps[2]
                .split('.')
                .map(version_seg_to_words)
                .collect::<Vec<_>>()
                .join(" точка ");
            if let Some(port) = caps.get(3) {
                format!("{prefix}{spoken}: {}", port.as_str())
            } else {
                format!("{prefix}{spoken}")
            }
        }) {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = ver_v2_re.replace_all(&s, |caps: &Captures| {
            format!(
                "{} {} точка {}",
                &caps[1],
                version_seg_to_words(&caps[2]),
                version_seg_to_words(&caps[3])
            )
        }) {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = ver_ctx_re.replace_all(&s, |caps: &Captures| {
            format!(
                "{} {} точка {}",
                &caps[1],
                version_seg_to_words(&caps[2]),
                version_seg_to_words(&caps[3])
            )
        }) {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = ver_brand_re.replace_all(&s, |caps: &Captures| {
            format!(
                "{} {} точка {}",
                &caps[1],
                version_seg_to_words(&caps[2]),
                version_seg_to_words(&caps[3])
            )
        }) {
            s = Cow::Owned(next);
        }
    }

    if s.contains('#') {
        let sharp_re = SHARP_RE
            .get_or_init(|| Regex::new(r#"(?i)\b([cf])#(\s|$|[,.;:!?\)\]"'»])"#).unwrap());
        if let Cow::Owned(next) = sharp_re.replace_all(&s, "$1 шарп$2") {
            s = Cow::Owned(next);
        }
    }
    if s.contains('№') || s.contains('#') {
        let num_sign_re = NUM_SIGN_RE.get_or_init(|| Regex::new(r"(?:№|#)\s*(\d+)").unwrap());
        if let Cow::Owned(next) = num_sign_re.replace_all(&s, "номер $1") {
            s = Cow::Owned(next);
        }
        if s.contains('№') {
            s = Cow::Owned(s.replace('№', " номер "));
        }
    }
    if s.contains('§') {
        let section_re = SECTION_RE.get_or_init(|| Regex::new(r"§\s*(\d+)").unwrap());
        if let Cow::Owned(next) = section_re.replace_all(&s, "параграф $1") {
            s = Cow::Owned(next);
        }
        if s.contains('§') {
            s = Cow::Owned(s.replace('§', " параграф "));
        }
    }

    if s.contains('/') {
        let slash_24_7_re = SLASH_24_7_RE.get_or_init(|| Regex::new(r"\b24/7\b").unwrap());
        let slash_div_re = SLASH_DIV_RE.get_or_init(|| Regex::new(r"(\d+)\s+/\s+(\d+)").unwrap());
        let slash_frac_re = SLASH_FRAC_RE.get_or_init(|| Regex::new(r"(\d+)/(\d+)").unwrap());
        if let Cow::Owned(next) = slash_24_7_re.replace_all(&s, "двадцать четыре на семь") {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = slash_div_re.replace_all(&s, "$1 разделить на $2") {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = slash_frac_re.replace_all(&s, "$1 дробь $2") {
            s = Cow::Owned(next);
        }
    }

    if s.contains("->")
        || s.contains("=>")
        || s.contains("<-")
        || s.contains('→')
        || s.contains('←')
    {
        let arrow_re = ARROW_RE.get_or_init(|| Regex::new(r"->|=>|<-|→|←").unwrap());
        if let Cow::Owned(next) = arrow_re.replace_all(&s, " — ") {
            s = Cow::Owned(next);
        }
    }

    if s.contains('≤') {
        s = Cow::Owned(s.replace('≤', " меньше или равно "));
    }
    if s.contains('≥') {
        s = Cow::Owned(s.replace('≥', " больше или равно "));
    }
    if s.contains('≠') {
        s = Cow::Owned(s.replace('≠', " не равно "));
    }
    if s.contains('≈') {
        s = Cow::Owned(s.replace('≈', " примерно "));
    }
    if s.contains("<=") {
        let le_re = LE_RE.get_or_init(|| Regex::new(r"<=\s*(\S)").unwrap());
        if let Cow::Owned(next) = le_re.replace_all(&s, " меньше или равно $1") {
            s = Cow::Owned(next);
        }
    }
    if s.contains(">=") {
        let ge_re = GE_RE.get_or_init(|| Regex::new(r">=\s*(\S)").unwrap());
        if let Cow::Owned(next) = ge_re.replace_all(&s, " больше или равно $1") {
            s = Cow::Owned(next);
        }
    }
    if s.contains('<') {
        let lt_num_re = LT_NUM_RE.get_or_init(|| Regex::new(r"<\s*(\d)").unwrap());
        let lt_spaced_re = LT_SPACED_RE
            .get_or_init(|| Regex::new(r"(?P<pre>^|[\s(\[«,:;])<\s+(?P<rhs>\S)").unwrap());
        if let Cow::Owned(next) = lt_num_re.replace_all(&s, " меньше $1") {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = lt_spaced_re.replace_all(&s, "${pre} меньше ${rhs}") {
            s = Cow::Owned(next);
        }
    }
    if s.contains('>') {
        let gt_num_re = GT_NUM_RE.get_or_init(|| Regex::new(r">\s*(\d)").unwrap());
        let gt_spaced_re = GT_SPACED_RE
            .get_or_init(|| Regex::new(r"(?P<pre>^|[\s(\[«,:;])>\s+(?P<rhs>\S)").unwrap());
        if let Cow::Owned(next) = gt_num_re.replace_all(&s, " больше $1") {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = gt_spaced_re.replace_all(&s, "${pre} больше ${rhs}") {
            s = Cow::Owned(next);
        }
    }

    if s.contains('×') {
        let mul_dim_re = MUL_DIM_RE.get_or_init(|| Regex::new(r"(\d+)×(\d+)(\s*=)?").unwrap());
        if let Cow::Owned(next) = mul_dim_re.replace_all(&s, |caps: &Captures| {
            if let Some(eq) = caps.get(3) {
                format!("{} умножить на {}{}", &caps[1], &caps[2], eq.as_str())
            } else {
                format!("{} на {}", &caps[1], &caps[2])
            }
        }) {
            s = Cow::Owned(next);
        }
        if s.contains('×') {
            s = Cow::Owned(s.replace('×', " умножить на "));
        }
    }
    if s.contains('÷') {
        s = Cow::Owned(s.replace('÷', " разделить на "));
    }

    if s.contains('-') {
        let has_math_ctx = s.contains('=')
            || s.contains('+')
            || s.contains("умножить")
            || s.contains("разделить");
        if has_math_ctx {
            let sub_spaced_re =
                SUB_SPACED_RE.get_or_init(|| Regex::new(r"(\d+)\s+-\s+(\d+)").unwrap());
            while let Cow::Owned(next) = sub_spaced_re.replace_all(&s, "$1 минус $2") {
                s = Cow::Owned(next);
            }
        }
        if s.as_bytes()
            .windows(2)
            .any(|w| w[0] == b'-' && w[1].is_ascii_digit())
        {
            let unary_minus_re = UNARY_MINUS_RE
                .get_or_init(|| Regex::new(r"(?P<pre>^|[^\p{L}\d\-])-(?P<d>\d)").unwrap());
            if let Cow::Owned(next) = unary_minus_re.replace_all(&s, "${pre}минус ${d}") {
                s = Cow::Owned(next);
            }
        }
    }
    if s.contains('−') {
        s = Cow::Owned(s.replace('−', " минус "));
    }

    if s.contains('+') {
        s = Cow::Owned(s.replace('+', " плюс "));
    }

    if s.contains('=') {
        let eq_re =
            EQ_RE.get_or_init(|| Regex::new(r"([\p{L}\d\)])\s*=\s*([\p{L}\d\(])").unwrap());
        if let Cow::Owned(next) = eq_re.replace_all(&s, "$1 равно $2") {
            s = Cow::Owned(next);
        }
        if s.contains('=') {
            if let Cow::Owned(next) = eq_re.replace_all(&s, "$1 равно $2") {
                s = Cow::Owned(next);
            }
        }
    }

    if s.contains('&') {
        let amp_latin_re =
            AMP_LATIN_RE.get_or_init(|| Regex::new(r"([A-Za-z])\s*&\s*([A-Za-z])").unwrap());
        while let Cow::Owned(next) = amp_latin_re.replace_all(&s, "$1 and $2") {
            s = Cow::Owned(next);
        }
        if s.contains('&') {
            s = Cow::Owned(s.replace('&', " и "));
        }
    }

    if s.contains('@') {
        let at_email_re =
            AT_EMAIL_RE.get_or_init(|| Regex::new(r"([[:alnum:]._-])@([[:alnum:]._-])").unwrap());
        let at_handle_re =
            AT_HANDLE_RE.get_or_init(|| Regex::new(r"(^|\s)@([A-Za-z0-9_]+)").unwrap());
        if let Cow::Owned(next) = at_email_re.replace_all(&s, "$1 собака $2") {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = at_handle_re.replace_all(&s, "$1 собака $2") {
            s = Cow::Owned(next);
        }
    }

    s
}

fn split_alphanumeric_tokens(input: &str) -> Cow<'_, str> {
    if !input.bytes().any(|b| b.is_ascii_digit()) {
        return Cow::Borrowed(input);
    }
    let mut needs_split = false;
    let mut prev: Option<char> = None;
    for c in input.chars() {
        if let Some(p) = prev {
            if (p.is_alphabetic() && c.is_ascii_digit())
                || (p.is_ascii_digit() && c.is_alphabetic())
            {
                needs_split = true;
                break;
            }
        }
        prev = Some(c);
    }
    if !needs_split {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len() + 8);
    let mut prev: Option<char> = None;
    for c in input.chars() {
        if let Some(p) = prev {
            if (p.is_alphabetic() && c.is_ascii_digit())
                || (p.is_ascii_digit() && c.is_alphabetic())
            {
                out.push(' ');
            }
        }
        out.push(c);
        prev = Some(c);
    }
    Cow::Owned(out)
}

fn normalize_remaining_numbers(input: &str) -> Cow<'_, str> {
    if !input.bytes().any(|b| b.is_ascii_digit()) {
        return Cow::Borrowed(input);
    }
    static RANGE_RE: OnceLock<Regex> = OnceLock::new();
    static DEC_RE: OnceLock<Regex> = OnceLock::new();
    static INT_RE: OnceLock<Regex> = OnceLock::new();

    let range_re = RANGE_RE.get_or_init(|| {
        Regex::new(r"(?P<lo>\d+(?:[.,]\d+)?)(?P<dash>[-–—])(?P<hi>\d+(?:[.,]\d+)?)").unwrap()
    });
    let dec_re = DEC_RE.get_or_init(|| Regex::new(r"(?P<int>\d+)[.,](?P<frac>\d+)").unwrap());
    let int_re = INT_RE.get_or_init(|| Regex::new(r"(\d+)").unwrap());

    let mut s: Cow<'_, str> = Cow::Borrowed(input);

    if has_digit_followed_by(&s, b'-') || s.contains('–') || s.contains('—') {
        if let Cow::Owned(next) = replace_with_ctx(&s, range_re, |left, caps, right| {
            let case = detect_left_case(left, right, true);
            let gender = detect_right_gender(right);
            let lo = format_number_in_case(&caps["lo"], gender, case);
            let hi = format_number_in_case(&caps["hi"], gender, case);
            let sep = if &caps["dash"] == "-" { "-" } else { " — " };
            format!("{lo}{sep}{hi}")
        }) {
            s = Cow::Owned(next);
        }
    }

    if has_digit_sep_digit(&s, b'.') || has_digit_sep_digit(&s, b',') {
        if let Cow::Owned(next) = replace_with_ctx(&s, dec_re, |left, caps, right| {
            let case = detect_left_case(left, right, false);
            let gender = detect_right_gender(right);
            format_number_in_case(&caps[0], gender, case)
        }) {
            s = Cow::Owned(next);
        }
    }

    if let Cow::Owned(next) = replace_with_ctx(&s, int_re, |left, caps, right| {
        let case = detect_left_case(left, right, false);
        let gender = detect_right_gender(right);
        integer_str_to_ru_words_case(&caps[1], gender, case).0
    }) {
        s = Cow::Owned(next);
    }

    s
}

fn final_cleanup(input: &str) -> String {
    static STRAY_RE: OnceLock<Regex> = OnceLock::new();
    static EMPTY_PARENS_RE: OnceLock<Regex> = OnceLock::new();
    static SPACE_BEFORE_PUNCT_RE: OnceLock<Regex> = OnceLock::new();
    static SPACES_RE: OnceLock<Regex> = OnceLock::new();

    let stray_re = STRAY_RE.get_or_init(|| {
        Regex::new(r"[\[\]{}<>~^|@#*_+=×÷±≈≠≤≥°℃℉%‰№§$€₽£¥/\\]+").unwrap()
    });
    let empty_parens_re = EMPTY_PARENS_RE.get_or_init(|| Regex::new(r"\(\s*\)").unwrap());
    let space_before_punct_re =
        SPACE_BEFORE_PUNCT_RE.get_or_init(|| Regex::new(r"\s+([,.;:!?])").unwrap());
    let spaces_re = SPACES_RE.get_or_init(|| Regex::new(r"\s+").unwrap());

    let mut s: Cow<'_, str> = if input.chars().any(is_stray_char) {
        stray_re.replace_all(input, " ")
    } else {
        Cow::Borrowed(input)
    };
    if s.contains('(') {
        if let Cow::Owned(next) = empty_parens_re.replace_all(&s, " ") {
            s = Cow::Owned(next);
        }
    }
    if s.as_bytes()
        .windows(2)
        .any(|w| w[0].is_ascii_whitespace() && matches!(w[1], b',' | b'.' | b';' | b':' | b'!' | b'?'))
        || s.contains(['\u{00A0}', '\u{202F}'])
    {
        if let Cow::Owned(next) = space_before_punct_re.replace_all(&s, "$1") {
            s = Cow::Owned(next);
        }
    }
    let s = if s.contains("  ") || s.bytes().any(|b| matches!(b, b'\t' | b'\n' | b'\r')) || s.contains(['\u{00A0}', '\u{202F}']) {
        spaces_re.replace_all(&s, " ")
    } else {
        s
    };
    let mut out = s.trim().to_string();

    // Hard invariant: never leak raw ASCII digits to TTS while preserving Latin letters/words.
    if out.bytes().any(|b| b.is_ascii_digit()) {
        out.retain(|c| !c.is_ascii_digit());
        out = spaces_re.replace_all(&out, " ").trim().to_string();
    }
    out
}

/// Fast (< 1 ms), deterministic Russian text normalizer for TTS.
///
/// Strips markdown/URLs, expands Russian phones/abbreviations/time/dates/ordinals/temperatures/percentages/units/currencies/symbols,
/// applies left-context Russian case governance, converts numbers to Russian words with proper declension,
/// restores unambiguous `ё`, and leaves English/Latin letters and words untouched.
pub fn normalize_for_tts(text: &str) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    let s = strip_markdown_and_urls(text);
    let s = normalize_phones(&s);
    let s = coalesce_grouped_thousands(&s);
    let s = normalize_abbreviations_dates_time(&s);
    let s = normalize_units_and_currencies(&s);
    let s = normalize_ordinals(&s);
    let s = normalize_symbols_and_versions(&s);
    let s = split_alphanumeric_tokens(&s);
    let s = normalize_remaining_numbers(&s);
    let s = yo_dict::restore_yo(&s);
    final_cleanup(&s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialogue::tts_normalizer::ru_numerals::integer_to_ru_words_case;

    #[test]
    fn yo_table_is_sorted_valid_and_unambiguous() {
        for pair in yo_dict::YO_TABLE.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "YO_TABLE out of order: {:?} >= {:?}",
                pair[0].0,
                pair[1].0
            );
        }
        for &(k, v) in yo_dict::YO_TABLE {
            assert_ne!(k, v, "identical entry in YO_TABLE: {k}");
            assert_eq!(k.chars().count(), v.chars().count(), "length mismatch: {k} -> {v}");
            for (kc, vc) in k.chars().zip(v.chars()) {
                assert!(
                    kc == vc || (kc == 'е' && vc == 'ё'),
                    "unexpected char diff {kc}->{vc} in {k}->{v}"
                );
            }
        }
        // Explicitly forbidden ambiguous homographs
        for forbidden in [
            "все",
            "небо",
            "небом",
            "узнаем",
            "передохнем",
            "падеж",
            "осел",
            "поем",
            "ведро",
            "поджег",
            "мел",
            "стекла",
            "летом",
            "совершенный",
            "признает",
            "теплом",
            "счета",
            "чем",
            "сел",
            "черт",
            "третий",
            "компьютер",
            "выйдет",
            "поможет",
            "вчетвером",
            "берет",
            "берете",
            "заряжен",
            "заряженный",
            "разряжен",
            "заем",
            "наем",
            "проем",
            "полет",
        ] {
            assert!(
                yo_dict::YO_TABLE
                    .binary_search_by_key(&forbidden, |&(k, _)| k)
                    .is_err(),
                "ambiguous or non-yo word leaked into YO_TABLE: {forbidden}"
            );
        }
    }

    #[test]
    fn ru_cardinals_and_ordinals_all_cases() {
        assert_eq!(integer_to_ru_words_case(1000, Gender::Masculine, Case::Nom), "тысяча");
        assert_eq!(integer_to_ru_words_case(1000, Gender::Masculine, Case::Gen), "тысячи");
        assert_eq!(integer_to_ru_words_case(1500, Gender::Masculine, Case::Nom), "тысяча пятьсот");
        assert_eq!(integer_to_ru_words_case(1500, Gender::Masculine, Case::Gen), "тысячи пятисот");
        assert_eq!(integer_to_ru_words_case(2_001_000, Gender::Masculine, Case::Nom), "два миллиона тысяча");
        assert_eq!(integer_to_ru_words_case(755, Gender::Masculine, Case::Gen), "семисот пятидесяти пяти");
        assert_eq!(integer_to_ru_words_case(0, Gender::Masculine, Case::Gen), "нуля");
        assert_eq!(integer_to_ru_words_case(2, Gender::Feminine, Case::Nom), "две");
        assert_eq!(integer_to_ru_words_case(2, Gender::Feminine, Case::Gen), "двух");
        assert_eq!(integer_to_ru_words_case(5, Gender::Masculine, Case::Dat), "пяти");
        assert_eq!(integer_to_ru_words_case(5, Gender::Masculine, Case::Ins), "пятью");
        assert_eq!(integer_to_ru_words_case(5, Gender::Masculine, Case::Prep), "пяти");

        assert_eq!(
            ordinal_to_ru_words(2026, Gender::Masculine, false, Case::Gen).as_deref(),
            Some("две тысячи двадцать шестого")
        );
        assert_eq!(
            ordinal_to_ru_words(2026, Gender::Masculine, false, Case::Prep).as_deref(),
            Some("две тысячи двадцать шестом")
        );
        assert_eq!(
            ordinal_to_ru_words(3, Gender::Neuter, false, Case::Nom).as_deref(),
            Some("третье")
        );
        assert_eq!(
            ordinal_to_ru_words(90, Gender::Masculine, true, Case::Gen).as_deref(),
            Some("девяностых")
        );
        assert_eq!(
            ordinal_to_ru_words(10, Gender::Masculine, true, Case::Nom).as_deref(),
            Some("десятые")
        );
        assert_eq!(
            ordinal_to_ru_words(5, Gender::Feminine, false, Case::Acc).as_deref(),
            Some("пятую")
        );
        assert_eq!(format_unit_in_case("", "1", &UNIT_SQ_M, Case::Nom), "один квадратный метр");
        assert_eq!(format_unit_in_case("", "2", &UNIT_SQ_M, Case::Nom), "два квадратных метра");
        assert_eq!(format_unit_in_case("", "1", &UNIT_SQ_M, Case::Gen), "одного квадратного метра");
        assert_eq!(format_unit_in_case("", "2.5", &UNIT_SQ_M, Case::Nom), "две целых пять десятых квадратного метра");
        assert_eq!(format_unit_in_case("", "5", &UNIT_HOUR, Case::Dat), "пяти часам");
        assert_eq!(format_unit_in_case("", "5", &UNIT_HOUR, Case::Prep), "пяти часах");
    }

    #[test]
    fn multi_span_single_line_fences() {
        assert_eq!(normalize_for_tts("Run ```a``` and ```b``` now."), "Run and now.");
        assert_eq!(normalize_for_tts("```a``` and ```b``` now."), "and now.");
        assert_eq!(normalize_for_tts("foo```a```bar```b```baz"), "foo bar baz");
    }
}
