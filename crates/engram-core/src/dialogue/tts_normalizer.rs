use std::borrow::Cow;
use std::sync::OnceLock;

use regex::{Captures, Regex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gender {
    Masculine,
    Feminine,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PluralForm {
    One,
    Few,
    Many,
}

fn plural_form(n: u64) -> PluralForm {
    let mod100 = n % 100;
    let mod10 = n % 10;
    if (11..=14).contains(&mod100) {
        PluralForm::Many
    } else if mod10 == 1 {
        PluralForm::One
    } else if (2..=4).contains(&mod10) {
        PluralForm::Few
    } else {
        PluralForm::Many
    }
}

fn pick_plural_form<'a>(form: PluralForm, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    match form {
        PluralForm::One => one,
        PluralForm::Few => few,
        PluralForm::Many => many,
    }
}

fn pick_plural<'a>(n: u64, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    pick_plural_form(plural_form(n), one, few, many)
}

fn digits_to_ru_words(raw: &str) -> String {
    raw.chars()
        .filter_map(|c| c.to_digit(10).map(|d| integer_to_ru_words(d as u64, Gender::Masculine)))
        .collect::<Vec<_>>()
        .join(" ")
}

fn integer_str_to_ru_words(raw: &str, gender: Gender) -> (String, PluralForm) {
    if raw.len() <= 12 {
        if let Ok(n) = raw.parse::<u64>() {
            return (integer_to_ru_words(n, gender), plural_form(n));
        }
    }
    (digits_to_ru_words(raw), PluralForm::Many)
}

fn triplet_to_words(n: u16, gender: Gender, out: &mut Vec<&'static str>) {
    const HUNDREDS: [&str; 10] = [
        "",
        "сто",
        "двести",
        "триста",
        "четыреста",
        "пятьсот",
        "шестьсот",
        "семьсот",
        "восемьсот",
        "девятьсот",
    ];
    const TENS: [&str; 10] = [
        "",
        "",
        "двадцать",
        "тридцать",
        "сорок",
        "пятьдесят",
        "шестьдесят",
        "семьдесят",
        "восемьдесят",
        "девяносто",
    ];
    const TEENS: [&str; 10] = [
        "десять",
        "одиннадцать",
        "двенадцать",
        "тринадцать",
        "четырнадцать",
        "пятнадцать",
        "шестнадцать",
        "семнадцать",
        "восемнадцать",
        "девятнадцать",
    ];
    const ONES_MASC: [&str; 10] = [
        "",
        "один",
        "два",
        "три",
        "четыре",
        "пять",
        "шесть",
        "семь",
        "восемь",
        "девять",
    ];
    const ONES_FEM: [&str; 10] = [
        "",
        "одна",
        "две",
        "три",
        "четыре",
        "пять",
        "шесть",
        "семь",
        "восемь",
        "девять",
    ];

    let h = (n / 100) as usize;
    let rem = n % 100;
    if h > 0 {
        out.push(HUNDREDS[h]);
    }
    if (10..20).contains(&rem) {
        out.push(TEENS[(rem - 10) as usize]);
        return;
    }
    let t = (rem / 10) as usize;
    let u = (rem % 10) as usize;
    if t > 0 {
        out.push(TENS[t]);
    }
    if u > 0 {
        match gender {
            Gender::Masculine => out.push(ONES_MASC[u]),
            Gender::Feminine => out.push(ONES_FEM[u]),
        }
    }
}

fn integer_to_ru_words(n: u64, gender: Gender) -> String {
    if n == 0 {
        return "ноль".to_string();
    }

    let mut out: Vec<&'static str> = Vec::with_capacity(8);

    let billions = n / 1_000_000_000;
    let millions = (n / 1_000_000) % 1_000;
    let thousands = (n / 1_000) % 1_000;
    let units = (n % 1_000) as u16;

    if billions > 0 {
        let b = (billions % 1_000) as u16;
        let high = billions / 1_000;
        if high > 0 {
            let s = integer_to_ru_words(high, Gender::Masculine);
            // For > 999 billion, push each word? Keep simple for up to trillions
            let mut owned = vec![s];
            if b > 0 {
                let mut tmp = Vec::new();
                triplet_to_words(b, Gender::Masculine, &mut tmp);
                owned.push(tmp.join(" "));
            }
            owned.push(pick_plural(billions, "миллиард", "миллиарда", "миллиардов").to_string());
            if millions > 0 || thousands > 0 || units > 0 {
                owned.push(integer_to_ru_words(n % 1_000_000_000, gender));
            }
            return owned.join(" ");
        }
        triplet_to_words(b, Gender::Masculine, &mut out);
        out.push(pick_plural(billions, "миллиард", "миллиарда", "миллиардов"));
    }

    if millions > 0 {
        let m = millions as u16;
        triplet_to_words(m, Gender::Masculine, &mut out);
        out.push(pick_plural(millions, "миллион", "миллиона", "миллионов"));
    }

    if thousands > 0 {
        let k = thousands as u16;
        triplet_to_words(k, Gender::Feminine, &mut out);
        out.push(pick_plural(thousands, "тысяча", "тысячи", "тысяч"));
    }

    if units > 0 {
        triplet_to_words(units, gender, &mut out);
    }

    out.join(" ")
}

fn ordinal_genitive_1_to_31(day: u32) -> Option<&'static str> {
    match day {
        1 => Some("первого"),
        2 => Some("второго"),
        3 => Some("третьего"),
        4 => Some("четвёртого"),
        5 => Some("пятого"),
        6 => Some("шестого"),
        7 => Some("седьмого"),
        8 => Some("восьмого"),
        9 => Some("девятого"),
        10 => Some("десятого"),
        11 => Some("одиннадцатого"),
        12 => Some("двенадцатого"),
        13 => Some("тринадцатого"),
        14 => Some("четырнадцатого"),
        15 => Some("пятнадцатого"),
        16 => Some("шестнадцатого"),
        17 => Some("семнадцатого"),
        18 => Some("восемнадцатого"),
        19 => Some("девятнадцатого"),
        20 => Some("двадцатого"),
        21 => Some("двадцать первого"),
        22 => Some("двадцать второго"),
        23 => Some("двадцать третьего"),
        24 => Some("двадцать четвёртого"),
        25 => Some("двадцать пятого"),
        26 => Some("двадцать шестого"),
        27 => Some("двадцать седьмого"),
        28 => Some("двадцать восьмого"),
        29 => Some("двадцать девятого"),
        30 => Some("тридцатого"),
        31 => Some("тридцать первого"),
        _ => None,
    }
}

fn ordinal_genitive_last_word(n: u64) -> &'static str {
    let mod100 = n % 100;
    let mod10 = n % 10;
    match mod100 {
        10 => "десятого",
        11 => "одиннадцатого",
        12 => "двенадцатого",
        13 => "тринадцатого",
        14 => "четырнадцатого",
        15 => "пятнадцатого",
        16 => "шестнадцатого",
        17 => "семнадцатого",
        18 => "восемнадцатого",
        19 => "девятнадцатого",
        20 => "двадцатого",
        30 => "тридцатого",
        40 => "сорокового",
        50 => "пятидесятого",
        60 => "шестидесятого",
        70 => "семидесятого",
        80 => "восьмидесятого",
        90 => "девяностого",
        _ if n.is_multiple_of(1000) => "тысячного",
        _ => match mod10 {
            1 => "первого",
            2 => "второго",
            3 => "третьего",
            4 => "четвёртого",
            5 => "пятого",
            6 => "шестого",
            7 => "седьмого",
            8 => "восьмого",
            9 => "девятого",
            _ => "сотого",
        },
    }
}

fn year_to_ordinal_genitive(year: u64) -> String {
    if year == 0 {
        return "нулевого".to_string();
    }
    if year == 2000 {
        return "двухтысячного".to_string();
    }
    if year == 1000 {
        return "тысячного".to_string();
    }
    let rem100 = year % 100;
    if rem100 == 0 {
        let prefix = year - (year % 1000);
        let h = (year % 1000) / 100;
        let h_ord = match h {
            1 => "сотого",
            2 => "двухсотого",
            3 => "трёхсотого",
            4 => "четырёхсотого",
            5 => "пятисотого",
            6 => "шестисотого",
            7 => "семисотого",
            8 => "восьмисотого",
            9 => "девятисотого",
            _ => "сотого",
        };
        if prefix > 0 {
            return format!("{} {h_ord}", integer_to_ru_words(prefix, Gender::Masculine));
        }
        return h_ord.to_string();
    }
    let cardinal = integer_to_ru_words(year, Gender::Masculine);
    let mut parts: Vec<&str> = cardinal.split_whitespace().collect();
    if let Some(last) = parts.last_mut() {
        *last = ordinal_genitive_last_word(year);
    }
    parts.join(" ")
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

fn decimal_to_ru_words(int_str: &str, frac_str: &str) -> String {
    let frac_trimmed = frac_str.trim_end_matches('0');
    if frac_trimmed.is_empty() {
        return integer_str_to_ru_words(int_str, Gender::Masculine).0;
    }

    let (int_words, int_form) = integer_str_to_ru_words(int_str, Gender::Feminine);
    let цел = pick_plural_form(int_form, "целая", "целых", "целых");

    let frac_len = frac_str.len();
    if frac_len <= 3 {
        let frac_val = frac_str.parse::<u64>().unwrap_or(0);
        let frac_words = integer_to_ru_words(frac_val, Gender::Feminine);
        let scale = match frac_len {
            1 => pick_plural(frac_val, "десятая", "десятых", "десятых"),
            2 => pick_plural(frac_val, "сотая", "сотых", "сотых"),
            _ => pick_plural(frac_val, "тысячная", "тысячных", "тысячных"),
        };
        format!("{int_words} {цел} {frac_words} {scale}")
    } else {
        format!("{int_words} {цел} {}", digits_to_ru_words(frac_str))
    }
}

fn format_signed_number_with_unit(
    sign: &str,
    num_str: &str,
    gender: Gender,
    one: &str,
    few: &str,
    many: &str,
) -> String {
    let sign_word = match sign {
        "+" => "плюс ",
        "-" | "−" => "минус ",
        _ => "",
    };
    let normalized_num = num_str.replace(',', ".");
    if let Some((int_part, frac_part)) = normalized_num.split_once('.') {
        if frac_part.trim_end_matches('0').is_empty() {
            let (num_words, form) = integer_str_to_ru_words(int_part, gender);
            let unit_word = pick_plural_form(form, one, few, many);
            format!("{sign_word}{num_words} {unit_word}")
        } else {
            let num_words = decimal_to_ru_words(int_part, frac_part);
            format!("{sign_word}{num_words} {few}")
        }
    } else {
        let (num_words, form) = integer_str_to_ru_words(&normalized_num, gender);
        let unit_word = pick_plural_form(form, one, few, many);
        format!("{sign_word}{num_words} {unit_word}")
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

        // Line-start fenced code block (``` or longer)
        if trimmed.starts_with("```") {
            let ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
            let rest = &trimmed[ticks..];
            changed = true;
            let close_seq = "`".repeat(ticks);
            if let Some(close_pos) = rest.find(&close_seq) {
                let tail = rest[close_pos + ticks..].trim_start();
                if !tail.is_empty() {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(tail);
                    if line.ends_with('\n') {
                        out.push('\n');
                    }
                    continue;
                }
            } else {
                in_fence = Some(ticks);
            }
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            continue;
        }

        // Mid-line fenced code block (e.g. `Вот код: ```rust\n...``` ` or inline ```` ```x``` ````)
        if let Some(pos) = line.find("```") {
            changed = true;
            out.push_str(&line[..pos]);
            let after_start = &line[pos..];
            let ticks = after_start.bytes().take_while(|&b| b == b'`').count();
            let rest = &after_start[ticks..];
            let close_seq = "`".repeat(ticks);
            if let Some(close_pos) = rest.find(&close_seq) {
                let tail = &rest[close_pos + ticks..];
                if !out.ends_with(char::is_whitespace) && !tail.starts_with(char::is_whitespace) {
                    out.push(' ');
                }
                out.push_str(tail);
            } else {
                in_fence = Some(ticks);
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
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
    let url_re = URL_RE.get_or_init(|| {
        Regex::new(r#"(?i)\b(?:https?://|www\.)[^\s\)\]\}>"']+"#).unwrap()
    });
    let hr_re = HR_RE.get_or_init(|| Regex::new(r"(?m)^\s*(?:[-*_]\s*){3,}$").unwrap());
    let heading_re = HEADING_RE.get_or_init(|| Regex::new(r"(?m)^\s{0,3}#{1,6}\s+").unwrap());
    let quote_re = QUOTE_RE.get_or_init(|| {
        Regex::new(r"(?m)^[ \t]{0,3}(?P<markers>(?:>[ \t]*)+)(?P<peek>=|[+\-−]\d|[$€₽£¥]\s*\d|\d)?")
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
        if let Cow::Owned(next) = img_re.replace_all(&s, "$1") {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = link_re.replace_all(&s, "$1") {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = ref_def_re.replace_all(&s, "") {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = ref_link_re.replace_all(&s, "$1") {
            s = Cow::Owned(next);
        }
    }
    if s.contains("://") || s.as_bytes().windows(4).any(|w| w.eq_ignore_ascii_case(b"www.")) {
        if let Cow::Owned(next) = url_re.replace_all(&s, "") {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = empty_parens_re.replace_all(&s, "") {
            s = Cow::Owned(next);
        }
    }
    if s.bytes().any(|b| matches!(b, b'-' | b'*' | b'_')) {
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
            caps.name("peek").map(|m| m.as_str()).unwrap_or("").to_string()
        }) {
            s = Cow::Owned(next);
        }
    }
    if s.bytes().any(|b| matches!(b, b'-' | b'*' | b'+')) || s.contains('•') {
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

fn normalize_abbreviations_dates_time(input: &str) -> Cow<'_, str> {
    static TD_RE: OnceLock<Regex> = OnceLock::new();
    static TP_RE: OnceLock<Regex> = OnceLock::new();
    static TE_RE: OnceLock<Regex> = OnceLock::new();
    static MMHG_NUM_RE: OnceLock<Regex> = OnceLock::new();
    static MMHG_BARE_RE: OnceLock<Regex> = OnceLock::new();
    static CITY_G_RE: OnceLock<Regex> = OnceLock::new();
    static DATE_TEXT_RE: OnceLock<Regex> = OnceLock::new();
    static DATE_NUM_RE: OnceLock<Regex> = OnceLock::new();
    static YEAR_G_RE: OnceLock<Regex> = OnceLock::new();
    static TIME_RE: OnceLock<Regex> = OnceLock::new();

    let td_re = TD_RE.get_or_init(|| Regex::new(r"(?i)\bт\.\s*д\.").unwrap());
    let tp_re = TP_RE.get_or_init(|| Regex::new(r"(?i)\bт\.\s*п\.").unwrap());
    let te_re = TE_RE.get_or_init(|| Regex::new(r"(?i)\bт\.\s*е\.").unwrap());
    let mmhg_num_re =
        MMHG_NUM_RE.get_or_init(|| Regex::new(r"(?i)(\d+)\s*мм\s*рт\.?\s*ст\.?").unwrap());
    let mmhg_bare_re =
        MMHG_BARE_RE.get_or_init(|| Regex::new(r"(?i)\bмм\s*рт\.?\s*ст\.?").unwrap());
    let city_g_re = CITY_G_RE
        .get_or_init(|| Regex::new(r"(?P<pre>\d\s*)?\bг\.\s*(?P<city>[А-ЯЁ][а-яёА-ЯЁ\-]+)").unwrap());
    let date_text_re = DATE_TEXT_RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b([0-3]?\d)\s+(января|февраля|марта|апреля|мая|июня|июля|августа|сентября|октября|ноября|декабря)(?:\s+(1\d{3}|2\d{3})\s*(?:года|г\.?)?)?",
        )
        .unwrap()
    });
    let date_num_re = DATE_NUM_RE.get_or_init(|| {
        Regex::new(r"\b(0?[1-9]|[12]\d|3[01])\.(0?[1-9]|1[0-2])\.(1\d{3}|2\d{3})\b").unwrap()
    });
    let year_g_re = YEAR_G_RE.get_or_init(|| Regex::new(r"(?i)\b(1\d{3}|2\d{3})\s*г\.").unwrap());
    let time_re =
        TIME_RE.get_or_init(|| Regex::new(r"(?P<pre>\.)?\b([01]?\d|2[0-3]):([0-5]\d)\b").unwrap());

    let mut s: Cow<'_, str> = Cow::Borrowed(input);
    if s.contains("рт") || s.contains("РТ") || s.contains("Рт") {
        if let Cow::Owned(next) = mmhg_num_re.replace_all(&s, |caps: &Captures| {
            let (num_words, form) = integer_str_to_ru_words(&caps[1], Gender::Masculine);
            let unit = pick_plural_form(form, "миллиметр", "миллиметра", "миллиметров");
            format!("{num_words} {unit} ртутного столба")
        }) {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = mmhg_bare_re.replace_all(&s, "миллиметров ртутного столба") {
            s = Cow::Owned(next);
        }
    }
    if s.contains('.') {
        if let Cow::Owned(next) = td_re.replace_all(&s, "так далее") {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = tp_re.replace_all(&s, "тому подобное") {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = te_re.replace_all(&s, "то есть") {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = date_num_re.replace_all(&s, |caps: &Captures| {
            let day = caps[1].parse::<u32>().unwrap_or(0);
            let month = caps[2].parse::<u32>().unwrap_or(0);
            let year = caps[3].parse::<u64>().unwrap_or(0);
            match (ordinal_genitive_1_to_31(day), month_genitive_from_num(month)) {
                (Some(d), Some(m)) => {
                    format!("{d} {m} {} года", year_to_ordinal_genitive(year))
                }
                _ => caps[0].to_string(),
            }
        }) {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = year_g_re.replace_all(&s, |caps: &Captures| {
            let y = caps[1].parse::<u64>().unwrap_or(0);
            format!("{} года", year_to_ordinal_genitive(y))
        }) {
            s = Cow::Owned(next);
        }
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

    if s.bytes().any(|b| b.is_ascii_digit()) {
        if let Cow::Owned(next) = date_text_re.replace_all(&s, |caps: &Captures| {
            let day = caps[1].parse::<u32>().unwrap_or(0);
            if let Some(day_ord) = ordinal_genitive_1_to_31(day) {
                let month = caps[2].to_lowercase();
                if let Some(year_m) = caps.get(3) {
                    let y = year_m.as_str().parse::<u64>().unwrap_or(0);
                    format!("{day_ord} {month} {} года", year_to_ordinal_genitive(y))
                } else {
                    format!("{day_ord} {month}")
                }
            } else {
                caps[0].to_string()
            }
        }) {
            s = Cow::Owned(next);
        }
        if s.contains(':') {
            if let Cow::Owned(next) = time_re.replace_all(&s, |caps: &Captures| {
                if caps.name("pre").is_some() {
                    return caps[0].to_string();
                }
                let h = caps[2].parse::<u64>().unwrap_or(0);
                let m = caps[3].parse::<u64>().unwrap_or(0);
                let h_words = integer_to_ru_words(h, Gender::Masculine);
                let m_words = if m == 0 {
                    "ноль ноль".to_string()
                } else if m < 10 {
                    format!("ноль {}", integer_to_ru_words(m, Gender::Masculine))
                } else {
                    integer_to_ru_words(m, Gender::Masculine)
                };
                format!("{h_words} {m_words}")
            }) {
                s = Cow::Owned(next);
            }
        }
    }

    s
}

fn trailing_punct_and_space(full: &str, include_period: bool) -> (&'static str, &'static str) {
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
        Some('.') if include_period => ".",
        _ => "",
    };
    let space_after = if full.ends_with(char::is_whitespace) {
        " "
    } else {
        ""
    };
    (trailing, space_after)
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
    static CYR_UNITS_RE: OnceLock<Regex> = OnceLock::new();
    static GRAM_RE: OnceLock<Regex> = OnceLock::new();

    if !input.bytes().any(|b| b.is_ascii_digit()) {
        return Cow::Borrowed(input);
    }

    let approx_tilde_re =
        APPROX_TILDE_RE.get_or_init(|| Regex::new(r"(?P<pre>^|[\s(\[«,:;=])~\s*(?P<d>\d)").unwrap());
    let temp_re = TEMP_RE.get_or_init(|| {
        Regex::new(
            r"(?:(?:^|(?P<pre>[\s(\[«,:;=…—–/]))(?P<sign>[+\-−])\s*)?(?P<num>\d+(?:[.,]\d+)?)\s*(?:°(?P<ug>[CcСсFf])\b|°\s+(?P<us>[CСF])\b|(?P<sym>[℃℉])|°)",
        )
        .unwrap()
    });
    let pct_re = PCT_RE.get_or_init(|| {
        Regex::new(r"(?:(?:^|(?P<pre>[\s(\[«,:;=]))(?P<sign>[+\-−]))?(?P<num>\d+(?:[.,]\d+)?)\s*%")
            .unwrap()
    });
    let permille_re = PERMILLE_RE.get_or_init(|| {
        Regex::new(r"(?:(?:^|(?P<pre>[\s(\[«,:;=]))(?P<sign>[+\-−]))?(?P<num>\d+(?:[.,]\d+)?)\s*‰")
            .unwrap()
    });
    let dollar_pre_re =
        DOLLAR_PRE_RE.get_or_init(|| Regex::new(r"\$\s*(\d+(?:[.,]\d+)?)").unwrap());
    let dollar_post_re =
        DOLLAR_POST_RE.get_or_init(|| Regex::new(r"(\d+(?:[.,]\d+)?)\s*\$").unwrap());
    let euro_pre_re = EURO_PRE_RE.get_or_init(|| Regex::new(r"€\s*(\d+(?:[.,]\d+)?)").unwrap());
    let euro_post_re =
        EURO_POST_RE.get_or_init(|| Regex::new(r"(\d+(?:[.,]\d+)?)\s*€").unwrap());
    let pound_pre_re = POUND_PRE_RE.get_or_init(|| Regex::new(r"£\s*(\d+(?:[.,]\d+)?)").unwrap());
    let pound_post_re =
        POUND_POST_RE.get_or_init(|| Regex::new(r"(\d+(?:[.,]\d+)?)\s*£").unwrap());
    let yen_pre_re = YEN_PRE_RE.get_or_init(|| Regex::new(r"¥\s*(\d+(?:[.,]\d+)?)").unwrap());
    let yen_post_re = YEN_POST_RE.get_or_init(|| Regex::new(r"(\d+(?:[.,]\d+)?)\s*¥").unwrap());
    let rub_re = RUB_RE.get_or_init(|| {
        Regex::new(r#"(?i)(\d+(?:[.,]\d+)?)\s*(?:₽|руб\.?(?:\b|\s|$|[,;:!?\)\]"'»]))"#).unwrap()
    });
    let kmh_re = KMH_RE.get_or_init(|| Regex::new(r"(?i)(\d+(?:[.,]\d+)?)\s*км/ч\b").unwrap());
    let kms_re = KMS_RE.get_or_init(|| Regex::new(r"(?i)(\d+(?:[.,]\d+)?)\s*км/с\b").unwrap());
    let ms_re = MS_RE.get_or_init(|| Regex::new(r"(?i)(\d+(?:[.,]\d+)?)\s*м/с\b").unwrap());
    let rate_bytes_re = RATE_BYTES_RE.get_or_init(|| {
        Regex::new(r"(?i)(\d+(?:[.,]\d+)?)\s*(КБ|МБ|ГБ|ТБ|Кбит|Мбит|Гбит)/с\b").unwrap()
    });
    let area_vol_re = AREA_VOL_RE
        .get_or_init(|| Regex::new(r"(?i)(\d+(?:[.,]\d+)?)\s*(см²|км²|м²|м³)").unwrap());
    let bytes_re = BYTES_RE
        .get_or_init(|| Regex::new(r"(?i)(\d+(?:[.,]\d+)?)\s*(КБ|МБ|ГБ|ТБ)\b").unwrap());
    let dist_re = DIST_RE
        .get_or_init(|| Regex::new(r"(?i)(\d+(?:[.,]\d+)?)\s*(кг|см|мм|км|м)\b").unwrap());
    let time_unit_re = TIME_UNIT_RE.get_or_init(|| {
        Regex::new(r#"(?i)(\d+(?:[.,]\d+)?)\s*(мин|сек)\.?(?:\b|\s|$|[,;:!?\)\]"'»])"#).unwrap()
    });
    let cyr_units_re = CYR_UNITS_RE.get_or_init(|| {
        Regex::new(
            r"(?P<num>\d+(?:[.,]\d+)?)\s*(?P<unit>(?i:мс|мл|л|кГц|МГц|ГГц|Гц|кВт|Вт|ч))\b(?P<dot>\.)?(?P<after>\s+[А-ЯЁA-Z])?",
        )
        .unwrap()
    });
    let gram_re = GRAM_RE.get_or_init(|| {
        Regex::new(r"(?P<num>\d+(?:[.,]\d+)?)\s*(?i:гр?)\b(?P<dot>\.)?(?P<after>\s+[А-ЯЁA-Z])?")
            .unwrap()
    });

    let mut s: Cow<'_, str> = Cow::Borrowed(input);

    // Expand comparisons before digits/signs/currencies before units turn digits into Cyrillic words.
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
        if let Cow::Owned(next) = temp_re.replace_all(&s, |caps: &Captures| {
            let pre = caps.name("pre").map(|m| m.as_str()).unwrap_or("");
            let pre_sep = if matches!(pre, "…" | "," | ":" | ";") {
                " "
            } else {
                ""
            };
            let sign = caps.name("sign").map(|m| m.as_str()).unwrap_or("");
            let num = &caps["num"];
            let unit_char = caps
                .name("ug")
                .or_else(|| caps.name("us"))
                .or_else(|| caps.name("sym"))
                .map(|m| m.as_str())
                .unwrap_or("");
            let (one, few, many) = match unit_char {
                "C" | "c" | "С" | "с" | "℃" => (
                    "градус Цельсия",
                    "градуса Цельсия",
                    "градусов Цельсия",
                ),
                "F" | "f" | "℉" => (
                    "градус Фаренгейта",
                    "градуса Фаренгейта",
                    "градусов Фаренгейта",
                ),
                _ => ("градус", "градуса", "градусов"),
            };
            format!(
                "{pre}{pre_sep}{}",
                format_signed_number_with_unit(sign, num, Gender::Masculine, one, few, many)
            )
        }) {
            s = Cow::Owned(next);
        }
    }

    if s.contains('%') {
        if let Cow::Owned(next) = pct_re.replace_all(&s, |caps: &Captures| {
            let pre = caps.name("pre").map(|m| m.as_str()).unwrap_or("");
            let sign = caps.name("sign").map(|m| m.as_str()).unwrap_or("");
            format!(
                "{pre}{}",
                format_signed_number_with_unit(
                    sign,
                    &caps["num"],
                    Gender::Masculine,
                    "процент",
                    "процента",
                    "процентов",
                )
            )
        }) {
            s = Cow::Owned(next);
        }
    }

    if s.contains('‰') {
        if let Cow::Owned(next) = permille_re.replace_all(&s, |caps: &Captures| {
            let pre = caps.name("pre").map(|m| m.as_str()).unwrap_or("");
            let sign = caps.name("sign").map(|m| m.as_str()).unwrap_or("");
            format!(
                "{pre}{}",
                format_signed_number_with_unit(
                    sign,
                    &caps["num"],
                    Gender::Masculine,
                    "промилле",
                    "промилле",
                    "промилле",
                )
            )
        }) {
            s = Cow::Owned(next);
        }
    }

    if s.contains('$') {
        if let Cow::Owned(next) = dollar_pre_re.replace_all(&s, |caps: &Captures| {
            format_signed_number_with_unit("", &caps[1], Gender::Masculine, "доллар", "доллара", "долларов")
        }) {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = dollar_post_re.replace_all(&s, |caps: &Captures| {
            format_signed_number_with_unit("", &caps[1], Gender::Masculine, "доллар", "доллара", "долларов")
        }) {
            s = Cow::Owned(next);
        }
    }
    if s.contains('€') {
        if let Cow::Owned(next) = euro_pre_re.replace_all(&s, |caps: &Captures| {
            format_signed_number_with_unit("", &caps[1], Gender::Masculine, "евро", "евро", "евро")
        }) {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = euro_post_re.replace_all(&s, |caps: &Captures| {
            format_signed_number_with_unit("", &caps[1], Gender::Masculine, "евро", "евро", "евро")
        }) {
            s = Cow::Owned(next);
        }
    }
    if s.contains('£') {
        if let Cow::Owned(next) = pound_pre_re.replace_all(&s, |caps: &Captures| {
            format_signed_number_with_unit("", &caps[1], Gender::Masculine, "фунт", "фунта", "фунтов")
        }) {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = pound_post_re.replace_all(&s, |caps: &Captures| {
            format_signed_number_with_unit("", &caps[1], Gender::Masculine, "фунт", "фунта", "фунтов")
        }) {
            s = Cow::Owned(next);
        }
    }
    if s.contains('¥') {
        if let Cow::Owned(next) = yen_pre_re.replace_all(&s, |caps: &Captures| {
            format_signed_number_with_unit("", &caps[1], Gender::Feminine, "иена", "иены", "иен")
        }) {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = yen_post_re.replace_all(&s, |caps: &Captures| {
            format_signed_number_with_unit("", &caps[1], Gender::Feminine, "иена", "иены", "иен")
        }) {
            s = Cow::Owned(next);
        }
    }
    if s.contains('₽') || s.contains("руб") || s.contains("Руб") || s.contains("РУБ") {
        if let Cow::Owned(next) = rub_re.replace_all(&s, |caps: &Captures| {
            let (trailing, space_after) = trailing_punct_and_space(&caps[0], false);
            format!(
                "{}{}{}",
                format_signed_number_with_unit("", &caps[1], Gender::Masculine, "рубль", "рубля", "рублей"),
                trailing,
                space_after
            )
        }) {
            s = Cow::Owned(next);
        }
    }
    if s.contains('/') {
        if let Cow::Owned(next) = kmh_re.replace_all(&s, |caps: &Captures| {
            format_signed_number_with_unit(
                "",
                &caps[1],
                Gender::Masculine,
                "километр в час",
                "километра в час",
                "километров в час",
            )
        }) {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = kms_re.replace_all(&s, |caps: &Captures| {
            format_signed_number_with_unit(
                "",
                &caps[1],
                Gender::Masculine,
                "километр в секунду",
                "километра в секунду",
                "километров в секунду",
            )
        }) {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = ms_re.replace_all(&s, |caps: &Captures| {
            format_signed_number_with_unit(
                "",
                &caps[1],
                Gender::Masculine,
                "метр в секунду",
                "метра в секунду",
                "метров в секунду",
            )
        }) {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = rate_bytes_re.replace_all(&s, |caps: &Captures| {
            let unit_lower = caps[2].to_lowercase();
            let (one, few, many) = match unit_lower.as_str() {
                "кб" => ("килобайт в секунду", "килобайта в секунду", "килобайт в секунду"),
                "мб" => ("мегабайт в секунду", "мегабайта в секунду", "мегабайт в секунду"),
                "гб" => ("гигабайт в секунду", "гигабайта в секунду", "гигабайт в секунду"),
                "тб" => ("терабайт в секунду", "терабайта в секунду", "терабайт в секунду"),
                "кбит" => ("килобит в секунду", "килобита в секунду", "килобит в секунду"),
                "мбит" => ("мегабит в секунду", "мегабита в секунду", "мегабит в секунду"),
                _ => ("гигабит в секунду", "гигабита в секунду", "гигабит в секунду"),
            };
            format_signed_number_with_unit("", &caps[1], Gender::Masculine, one, few, many)
        }) {
            s = Cow::Owned(next);
        }
    }
    if s.contains('²') || s.contains('³') {
        if let Cow::Owned(next) = area_vol_re.replace_all(&s, |caps: &Captures| {
            let unit_lower = caps[2].to_lowercase();
            let (one, few, many) = match unit_lower.as_str() {
                "см²" => ("квадратный сантиметр", "квадратных сантиметра", "квадратных сантиметров"),
                "км²" => ("квадратный километр", "квадратных километра", "квадратных километров"),
                "м³" => ("кубический метр", "кубических метра", "кубических метров"),
                _ => ("квадратный метр", "квадратных метра", "квадратных метров"),
            };
            format_signed_number_with_unit("", &caps[1], Gender::Masculine, one, few, many)
        }) {
            s = Cow::Owned(next);
        }
    }
    if let Cow::Owned(next) = bytes_re.replace_all(&s, |caps: &Captures| {
        let unit_upper = caps[2].to_uppercase();
        let (one, few, many) = match unit_upper.as_str() {
            "КБ" => ("килобайт", "килобайта", "килобайт"),
            "МБ" => ("мегабайт", "мегабайта", "мегабайт"),
            "ГБ" => ("гигабайт", "гигабайта", "гигабайт"),
            _ => ("терабайт", "терабайта", "терабайт"),
        };
        format_signed_number_with_unit("", &caps[1], Gender::Masculine, one, few, many)
    }) {
        s = Cow::Owned(next);
    }
    if let Cow::Owned(next) = dist_re.replace_all(&s, |caps: &Captures| {
        let unit_lower = caps[2].to_lowercase();
        let (one, few, many) = match unit_lower.as_str() {
            "кг" => ("килограмм", "килограмма", "килограммов"),
            "см" => ("сантиметр", "сантиметра", "сантиметров"),
            "мм" => ("миллиметр", "миллиметра", "миллиметров"),
            "км" => ("километр", "километра", "километров"),
            _ => ("метр", "метра", "метров"),
        };
        format_signed_number_with_unit("", &caps[1], Gender::Masculine, one, few, many)
    }) {
        s = Cow::Owned(next);
    }
    if let Cow::Owned(next) = time_unit_re.replace_all(&s, |caps: &Captures| {
        let (trailing, space_after) = trailing_punct_and_space(&caps[0], false);
        let unit_lower = caps[2].to_lowercase();
        let (one, few, many) = if unit_lower == "мин" {
            ("минута", "минуты", "минут")
        } else {
            ("секунда", "секунды", "секунд")
        };
        format!(
            "{}{}{}",
            format_signed_number_with_unit("", &caps[1], Gender::Feminine, one, few, many),
            trailing,
            space_after
        )
    }) {
        s = Cow::Owned(next);
    }
    if let Cow::Owned(next) = cyr_units_re.replace_all(&s, |caps: &Captures| {
        let unit_lower = caps["unit"].to_lowercase();
        let (gender, one, few, many) = match unit_lower.as_str() {
            "мс" => (Gender::Feminine, "миллисекунда", "миллисекунды", "миллисекунд"),
            "ч" => (Gender::Masculine, "час", "часа", "часов"),
            "мл" => (Gender::Masculine, "миллилитр", "миллилитра", "миллилитров"),
            "л" => (Gender::Masculine, "литр", "литра", "литров"),
            "гц" => (Gender::Masculine, "герц", "герца", "герц"),
            "кгц" => (Gender::Masculine, "килогерц", "килогерца", "килогерц"),
            "мгц" => (Gender::Masculine, "мегагерц", "мегагерца", "мегагерц"),
            "ггц" => (Gender::Masculine, "гигагерц", "гигагерца", "гигагерц"),
            "квт" => (Gender::Masculine, "киловатт", "киловатта", "киловатт"),
            _ => (Gender::Masculine, "ватт", "ватта", "ватт"),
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
            format_signed_number_with_unit("", &caps["num"], gender, one, few, many)
        )
    }) {
        s = Cow::Owned(next);
    }
    if let Cow::Owned(next) = gram_re.replace_all(&s, |caps: &Captures| {
        let dot_out = if caps.name("dot").is_some() && caps.name("after").is_some() {
            "."
        } else {
            ""
        };
        let after = caps.name("after").map(|m| m.as_str()).unwrap_or("");
        format!(
            "{}{dot_out}{after}",
            format_signed_number_with_unit(
                "",
                &caps["num"],
                Gender::Masculine,
                "грамм",
                "грамма",
                "граммов",
            )
        )
    }) {
        s = Cow::Owned(next);
    }

    s
}

fn version_seg_to_words(seg: &str) -> String {
    if seg.len() > 1 && seg.starts_with('0') {
        let leading_zeros = seg.bytes().take_while(|&b| b == b'0').count();
        let rest = &seg[leading_zeros..];
        let mut parts = vec!["ноль".to_string(); leading_zeros];
        if !rest.is_empty() {
            parts.push(integer_str_to_ru_words(rest, Gender::Masculine).0);
        }
        return parts.join(" ");
    }
    integer_str_to_ru_words(seg, Gender::Masculine).0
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

    if s.contains('.') && s.bytes().any(|b| b.is_ascii_digit()) {
        let ver_multi_re = VER_MULTI_RE
            .get_or_init(|| Regex::new(r"\b([vV])?(\d+(?:\.\d+){2,})(?::(\d+))?\b").unwrap());
        let ver_v2_re = VER_V2_RE.get_or_init(|| Regex::new(r"\b([vV])(\d+)\.(\d+)\b").unwrap());
        let ver_ctx_re = VER_CTX_RE.get_or_init(|| {
            Regex::new(r"(?i)\b(верси[яиюей]|version|ver\.?)\s+(\d+)\.(\d+)\b").unwrap()
        });
        let ver_brand_re = VER_BRAND_RE
            .get_or_init(|| Regex::new(r"\b([A-Z][A-Za-z0-9+-]*)\s+(\d+)\.(\d+)\b").unwrap());

        if let Cow::Owned(next) = ver_multi_re.replace_all(&s, |caps: &Captures| {
            let prefix = caps.get(1).map(|m| format!("{} ", m.as_str())).unwrap_or_default();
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

    if s.contains("->") || s.contains("=>") || s.contains("<-") || s.contains('→') || s.contains('←')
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
        let lt_spaced_re =
            LT_SPACED_RE.get_or_init(|| Regex::new(r"(?P<pre>^|[\s(\[«,:;])<\s+(?P<rhs>\S)").unwrap());
        if let Cow::Owned(next) = lt_num_re.replace_all(&s, " меньше $1") {
            s = Cow::Owned(next);
        }
        if let Cow::Owned(next) = lt_spaced_re.replace_all(&s, "${pre} меньше ${rhs}") {
            s = Cow::Owned(next);
        }
    }
    if s.contains('>') {
        let gt_num_re = GT_NUM_RE.get_or_init(|| Regex::new(r">\s*(\d)").unwrap());
        let gt_spaced_re =
            GT_SPACED_RE.get_or_init(|| Regex::new(r"(?P<pre>^|[\s(\[«,:;])>\s+(?P<rhs>\S)").unwrap());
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
        let unary_minus_re =
            UNARY_MINUS_RE.get_or_init(|| Regex::new(r"(?P<pre>^|[^[:alnum:]\-])-(?P<d>\d)").unwrap());
        if let Cow::Owned(next) = unary_minus_re.replace_all(&s, "${pre}минус ${d}") {
            s = Cow::Owned(next);
        }
    }
    if s.contains('−') {
        s = Cow::Owned(s.replace('−', " минус "));
    }

    if s.contains('+') {
        s = Cow::Owned(s.replace('+', " плюс "));
    }

    if s.contains('=') {
        let eq_re = EQ_RE.get_or_init(|| Regex::new(r"([\p{L}\d\)])\s*=\s*([\p{L}\d\(])").unwrap());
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
    static ALNUM_1_RE: OnceLock<Regex> = OnceLock::new();
    static ALNUM_2_RE: OnceLock<Regex> = OnceLock::new();
    let r1 = ALNUM_1_RE.get_or_init(|| Regex::new(r"(\p{L})([0-9])").unwrap());
    let r2 = ALNUM_2_RE.get_or_init(|| Regex::new(r"([0-9])(\p{L})").unwrap());
    let mut s = r1.replace_all(input, "$1 $2");
    if let Cow::Owned(next) = r2.replace_all(&s, "$1 $2") {
        s = Cow::Owned(next);
    }
    s
}

fn normalize_remaining_numbers(input: &str) -> Cow<'_, str> {
    if !input.bytes().any(|b| b.is_ascii_digit()) {
        return Cow::Borrowed(input);
    }
    static DEC_RE: OnceLock<Regex> = OnceLock::new();
    static INT_RE: OnceLock<Regex> = OnceLock::new();

    let dec_re = DEC_RE.get_or_init(|| Regex::new(r"(?P<int>\d+)[.,](?P<frac>\d+)").unwrap());
    let int_re = INT_RE.get_or_init(|| Regex::new(r"(\d+)").unwrap());

    let mut s = dec_re.replace_all(input, |caps: &Captures| {
        decimal_to_ru_words(&caps["int"], &caps["frac"])
    });

    if let Cow::Owned(next) = int_re.replace_all(&s, |caps: &Captures| {
        integer_str_to_ru_words(&caps[1], Gender::Masculine).0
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

    let s = stray_re.replace_all(input, " ");
    let s = empty_parens_re.replace_all(&s, " ");
    let s = space_before_punct_re.replace_all(&s, "$1");
    let s = spaces_re.replace_all(&s, " ");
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
/// Strips markdown/URLs, expands Russian abbreviations/time/dates/temperatures/percentages/units/currencies/symbols,
/// and converts numbers to Russian words with proper declension while leaving English/Latin letters and words untouched.
pub fn normalize_for_tts(text: &str) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    let s = strip_markdown_and_urls(text);
    let s = normalize_abbreviations_dates_time(&s);
    let s = normalize_units_and_currencies(&s);
    let s = normalize_symbols_and_versions(&s);
    let s = split_alphanumeric_tokens(&s);
    let s = normalize_remaining_numbers(&s);
    final_cleanup(&s)
}
