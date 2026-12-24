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

fn pick_plural<'a>(n: u64, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    match plural_form(n) {
        PluralForm::One => one,
        PluralForm::Few => few,
        PluralForm::Many => many,
    }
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
    let int_val = int_str.parse::<u64>().unwrap_or(0);
    let int_words = integer_to_ru_words(int_val, Gender::Feminine);
    let цел = pick_plural(int_val, "целая", "целых", "целых");

    let frac_trimmed = frac_str.trim_end_matches('0');
    if frac_trimmed.is_empty() {
        return integer_to_ru_words(int_val, Gender::Masculine);
    }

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
        let digits: Vec<String> = frac_str
            .chars()
            .filter_map(|c| c.to_digit(10).map(|d| integer_to_ru_words(d as u64, Gender::Masculine)))
            .collect();
        format!("{int_words} {цел} {}", digits.join(" "))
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
        let num_words = decimal_to_ru_words(int_part, frac_part);
        format!("{sign_word}{num_words} {few}")
    } else {
        let val = normalized_num.parse::<u64>().unwrap_or(0);
        let num_words = integer_to_ru_words(val, gender);
        let unit_word = pick_plural(val, one, few, many);
        format!("{sign_word}{num_words} {unit_word}")
    }
}

fn strip_markdown_and_urls(input: &str) -> String {
    static IMG_RE: OnceLock<Regex> = OnceLock::new();
    static LINK_RE: OnceLock<Regex> = OnceLock::new();
    static REF_DEF_RE: OnceLock<Regex> = OnceLock::new();
    static REF_LINK_RE: OnceLock<Regex> = OnceLock::new();
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    static FENCE_RE: OnceLock<Regex> = OnceLock::new();
    static HEADING_RE: OnceLock<Regex> = OnceLock::new();
    static QUOTE_RE: OnceLock<Regex> = OnceLock::new();
    static BULLET_RE: OnceLock<Regex> = OnceLock::new();
    static UNDERSCORE_INNER_RE: OnceLock<Regex> = OnceLock::new();
    static MD_CHARS_RE: OnceLock<Regex> = OnceLock::new();
    static EMPTY_PARENS_RE: OnceLock<Regex> = OnceLock::new();

    let img_re = IMG_RE.get_or_init(|| Regex::new(r"!\[([^\]]*)\]\([^)]*\)").unwrap());
    let link_re = LINK_RE.get_or_init(|| Regex::new(r"\[([^\]]+)\]\([^)]*\)").unwrap());
    let ref_def_re =
        REF_DEF_RE.get_or_init(|| Regex::new(r"(?m)^\s*\[[^\]]+\]:\s*\S+.*$").unwrap());
    let ref_link_re = REF_LINK_RE.get_or_init(|| Regex::new(r"\[([^\]]+)\]\[[^\]]*\]").unwrap());
    let url_re = URL_RE.get_or_init(|| {
        Regex::new(r#"(?i)\b(?:https?://|www\.)[^\s\)\]\}>"']+"#).unwrap()
    });
    let fence_re = FENCE_RE.get_or_init(|| Regex::new(r"```[a-zA-Z0-9_-]*").unwrap());
    let heading_re = HEADING_RE.get_or_init(|| Regex::new(r"(?m)^\s{0,3}#{1,6}\s+").unwrap());
    let quote_re = QUOTE_RE.get_or_init(|| Regex::new(r"(?m)^\s{0,3}>\s?").unwrap());
    let bullet_re = BULLET_RE.get_or_init(|| Regex::new(r"(?m)^\s*[-*•]\s+").unwrap());
    let underscore_inner_re =
        UNDERSCORE_INNER_RE.get_or_init(|| Regex::new(r"([[:alnum:]])_+([[:alnum:]])").unwrap());
    let md_chars_re = MD_CHARS_RE.get_or_init(|| Regex::new(r"[`*_~#]+").unwrap());
    let empty_parens_re =
        EMPTY_PARENS_RE.get_or_init(|| Regex::new(r"\(\s*\)|\[\s*\]").unwrap());

    let mut s = input.to_string();
    if s.contains('[') {
        s = img_re.replace_all(&s, "$1").into_owned();
        s = link_re.replace_all(&s, "$1").into_owned();
        s = ref_def_re.replace_all(&s, "").into_owned();
        s = ref_link_re.replace_all(&s, "$1").into_owned();
    }
    if s.contains("://") || s.contains("www.") || s.contains("WWW.") {
        s = url_re.replace_all(&s, "").into_owned();
        s = empty_parens_re.replace_all(&s, "").into_owned();
    }
    if s.contains("```") {
        s = fence_re.replace_all(&s, " ").into_owned();
    }
    if s.contains('#') {
        s = heading_re.replace_all(&s, "").into_owned();
    }
    if s.contains('>') {
        s = quote_re.replace_all(&s, "").into_owned();
    }
    if s.contains('-') || s.contains('*') || s.contains('•') {
        s = bullet_re.replace_all(&s, "").into_owned();
    }
    if s.contains('_') {
        s = underscore_inner_re.replace_all(&s, "$1 $2").into_owned();
    }
    if s.bytes().any(|b| matches!(b, b'`' | b'*' | b'_' | b'~' | b'#')) {
        s = md_chars_re.replace_all(&s, "").into_owned();
    }
    s
}

fn normalize_abbreviations_dates_time(input: &str) -> String {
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
    let city_g_re =
        CITY_G_RE.get_or_init(|| Regex::new(r"\bг\.\s*([А-ЯЁ][а-яёА-ЯЁ\-]+)").unwrap());
    let date_text_re = DATE_TEXT_RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b([0-3]?\d)\s+(января|февраля|марта|апреля|мая|июня|июля|августа|сентября|октября|ноября|декабря)(?:\s+(1\d{3}|2\d{3})\s*(?:года|г\.?)?)?",
        )
        .unwrap()
    });
    let date_num_re = DATE_NUM_RE.get_or_init(|| {
        Regex::new(r"\b(0?[1-9]|[12]\d|3[01])\.(0?[1-9]|1[0-2])\.(1\d{3}|2\d{3})\b").unwrap()
    });
    let year_g_re = YEAR_G_RE.get_or_init(|| Regex::new(r"\b(1\d{3}|2\d{3})\s*г\.").unwrap());
    let time_re = TIME_RE.get_or_init(|| Regex::new(r"\b([01]?\d|2[0-3]):([0-5]\d)\b").unwrap());

    let mut s = input.to_string();
    if s.contains('.') {
        s = td_re.replace_all(&s, "так далее").into_owned();
        s = tp_re.replace_all(&s, "тому подобное").into_owned();
        s = te_re.replace_all(&s, "то есть").into_owned();
        if s.contains("рт") || s.contains("РТ") {
            s = mmhg_num_re
                .replace_all(&s, |caps: &Captures| {
                    let n = caps[1].parse::<u64>().unwrap_or(0);
                    let num_words = integer_to_ru_words(n, Gender::Masculine);
                    let unit = pick_plural(n, "миллиметр", "миллиметра", "миллиметров");
                    format!("{num_words} {unit} ртутного столба")
                })
                .into_owned();
            s = mmhg_bare_re
                .replace_all(&s, "миллиметров ртутного столба")
                .into_owned();
        }
        s = city_g_re.replace_all(&s, "город $1").into_owned();
        s = date_num_re
            .replace_all(&s, |caps: &Captures| {
                let day = caps[1].parse::<u32>().unwrap_or(0);
                let month = caps[2].parse::<u32>().unwrap_or(0);
                let year = caps[3].parse::<u64>().unwrap_or(0);
                match (ordinal_genitive_1_to_31(day), month_genitive_from_num(month)) {
                    (Some(d), Some(m)) => {
                        format!("{d} {m} {} года", year_to_ordinal_genitive(year))
                    }
                    _ => caps[0].to_string(),
                }
            })
            .into_owned();
        s = year_g_re
            .replace_all(&s, |caps: &Captures| {
                let y = caps[1].parse::<u64>().unwrap_or(0);
                format!("{} года", year_to_ordinal_genitive(y))
            })
            .into_owned();
    }

    if s.bytes().any(|b| b.is_ascii_digit()) {
        s = date_text_re
            .replace_all(&s, |caps: &Captures| {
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
            })
            .into_owned();
        if s.contains(':') {
            s = time_re
                .replace_all(&s, |caps: &Captures| {
                    let h = caps[1].parse::<u64>().unwrap_or(0);
                    let m = caps[2].parse::<u64>().unwrap_or(0);
                    let h_words = integer_to_ru_words(h, Gender::Masculine);
                    let m_words = if m == 0 {
                        "ноль ноль".to_string()
                    } else if m < 10 {
                        format!("ноль {}", integer_to_ru_words(m, Gender::Masculine))
                    } else {
                        integer_to_ru_words(m, Gender::Masculine)
                    };
                    format!("{h_words} {m_words}")
                })
                .into_owned();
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

fn normalize_units_and_currencies(input: &str) -> String {
    static TEMP_RE: OnceLock<Regex> = OnceLock::new();
    static PCT_RE: OnceLock<Regex> = OnceLock::new();
    static DOLLAR_PRE_RE: OnceLock<Regex> = OnceLock::new();
    static DOLLAR_POST_RE: OnceLock<Regex> = OnceLock::new();
    static EURO_PRE_RE: OnceLock<Regex> = OnceLock::new();
    static EURO_POST_RE: OnceLock<Regex> = OnceLock::new();
    static RUB_RE: OnceLock<Regex> = OnceLock::new();
    static KMH_RE: OnceLock<Regex> = OnceLock::new();
    static MS_RE: OnceLock<Regex> = OnceLock::new();
    static BYTES_RE: OnceLock<Regex> = OnceLock::new();
    static DIST_RE: OnceLock<Regex> = OnceLock::new();
    static TIME_UNIT_RE: OnceLock<Regex> = OnceLock::new();

    let temp_re = TEMP_RE.get_or_init(|| {
        Regex::new(
            r"(?:(?:^|(?P<pre>[\s(\[«,:]))(?P<sign>[+\-−])\s*)?(?P<num>\d+(?:[.,]\d+)?)\s*(?:°\s*(?P<unit>[CcСсFf])|(?P<sym>[℃℉])|°)",
        )
        .unwrap()
    });
    let pct_re = PCT_RE.get_or_init(|| {
        Regex::new(r"(?:(?:^|(?P<pre>[\s(\[«,:]))(?P<sign>[+\-−]))?(?P<num>\d+(?:[.,]\d+)?)\s*%")
            .unwrap()
    });
    let dollar_pre_re =
        DOLLAR_PRE_RE.get_or_init(|| Regex::new(r"\$\s*(\d+(?:[.,]\d+)?)").unwrap());
    let dollar_post_re =
        DOLLAR_POST_RE.get_or_init(|| Regex::new(r"(\d+(?:[.,]\d+)?)\s*\$").unwrap());
    let euro_pre_re = EURO_PRE_RE.get_or_init(|| Regex::new(r"€\s*(\d+(?:[.,]\d+)?)").unwrap());
    let euro_post_re =
        EURO_POST_RE.get_or_init(|| Regex::new(r"(\d+(?:[.,]\d+)?)\s*€").unwrap());
    let rub_re = RUB_RE.get_or_init(|| {
        Regex::new(r"(?i)(\d+(?:[.,]\d+)?)\s*(?:₽|руб\.?(?:\b|\s|$|[,;:!?]))").unwrap()
    });
    let kmh_re = KMH_RE.get_or_init(|| Regex::new(r"(?i)(\d+(?:[.,]\d+)?)\s*км/ч\b").unwrap());
    let ms_re = MS_RE.get_or_init(|| Regex::new(r"(?i)(\d+(?:[.,]\d+)?)\s*м/с\b").unwrap());
    let bytes_re = BYTES_RE.get_or_init(|| {
        Regex::new(r"(?i)(\d+(?:[.,]\d+)?)\s*(КБ|МБ|ГБ|ТБ|KB|MB|GB|TB)\b").unwrap()
    });
    let dist_re = DIST_RE.get_or_init(|| {
        Regex::new(r"(?i)(\d+(?:[.,]\d+)?)\s*(кг|см|мм|км|м)(?:\b|\s|$|[,.;:!?])").unwrap()
    });
    let time_unit_re = TIME_UNIT_RE.get_or_init(|| {
        Regex::new(r"(?i)(\d+(?:[.,]\d+)?)\s*(мин|сек)\.?(?:\b|\s|$|[,;:!?])").unwrap()
    });

    let mut s = input.to_string();
    if !s.bytes().any(|b| b.is_ascii_digit()) {
        return s;
    }

    if s.contains('°') || s.contains('℃') || s.contains('℉') {
        s = temp_re
            .replace_all(&s, |caps: &Captures| {
                let pre = caps.name("pre").map(|m| m.as_str()).unwrap_or("");
                let sign = caps.name("sign").map(|m| m.as_str()).unwrap_or("");
                let num = &caps["num"];
                let unit_char = caps
                    .name("unit")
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
                    "{pre}{}",
                    format_signed_number_with_unit(sign, num, Gender::Masculine, one, few, many)
                )
            })
            .into_owned();
    }

    if s.contains('%') {
        s = pct_re
            .replace_all(&s, |caps: &Captures| {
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
            })
            .into_owned();
    }

    if s.contains('$') {
        s = dollar_pre_re
            .replace_all(&s, |caps: &Captures| {
                format_signed_number_with_unit("", &caps[1], Gender::Masculine, "доллар", "доллара", "долларов")
            })
            .into_owned();
        s = dollar_post_re
            .replace_all(&s, |caps: &Captures| {
                format_signed_number_with_unit("", &caps[1], Gender::Masculine, "доллар", "доллара", "долларов")
            })
            .into_owned();
    }
    if s.contains('€') {
        s = euro_pre_re
            .replace_all(&s, |caps: &Captures| {
                format_signed_number_with_unit("", &caps[1], Gender::Masculine, "евро", "евро", "евро")
            })
            .into_owned();
        s = euro_post_re
            .replace_all(&s, |caps: &Captures| {
                format_signed_number_with_unit("", &caps[1], Gender::Masculine, "евро", "евро", "евро")
            })
            .into_owned();
    }
    if s.contains('₽') || s.contains("руб") || s.contains("Руб") {
        s = rub_re
            .replace_all(&s, |caps: &Captures| {
                let (trailing, space_after) = trailing_punct_and_space(&caps[0], false);
                format!(
                    "{}{}{}",
                    format_signed_number_with_unit("", &caps[1], Gender::Masculine, "рубль", "рубля", "рублей"),
                    trailing,
                    space_after
                )
            })
            .into_owned();
    }
    if s.contains('/') {
        s = kmh_re
            .replace_all(&s, |caps: &Captures| {
                format_signed_number_with_unit(
                    "",
                    &caps[1],
                    Gender::Masculine,
                    "километр в час",
                    "километра в час",
                    "километров в час",
                )
            })
            .into_owned();
        s = ms_re
            .replace_all(&s, |caps: &Captures| {
                format_signed_number_with_unit(
                    "",
                    &caps[1],
                    Gender::Masculine,
                    "метр в секунду",
                    "метра в секунду",
                    "метров в секунду",
                )
            })
            .into_owned();
    }
    s = bytes_re
        .replace_all(&s, |caps: &Captures| {
            let unit_upper = caps[2].to_uppercase();
            let (one, few, many) = match unit_upper.as_str() {
                "КБ" | "KB" => ("килобайт", "килобайта", "килобайт"),
                "МБ" | "MB" => ("мегабайт", "мегабайта", "мегабайт"),
                "ГБ" | "GB" => ("гигабайт", "гигабайта", "гигабайт"),
                _ => ("терабайт", "терабайта", "терабайт"),
            };
            format_signed_number_with_unit("", &caps[1], Gender::Masculine, one, few, many)
        })
        .into_owned();
    s = dist_re
        .replace_all(&s, |caps: &Captures| {
            let (trailing, space_after) = trailing_punct_and_space(&caps[0], true);
            let unit_lower = caps[2].to_lowercase();
            let (one, few, many) = match unit_lower.as_str() {
                "кг" => ("килограмм", "килограмма", "килограммов"),
                "см" => ("сантиметр", "сантиметра", "сантиметров"),
                "мм" => ("миллиметр", "миллиметра", "миллиметров"),
                "км" => ("километр", "километра", "километров"),
                _ => ("метр", "метра", "метров"),
            };
            format!(
                "{}{}{}",
                format_signed_number_with_unit("", &caps[1], Gender::Masculine, one, few, many),
                trailing,
                space_after
            )
        })
        .into_owned();
    s = time_unit_re
        .replace_all(&s, |caps: &Captures| {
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
        })
        .into_owned();

    s
}

fn replace_curated_latin_terms(input: &str) -> String {
    static MULTI_RE: OnceLock<Regex> = OnceLock::new();
    static SINGLE_RE: OnceLock<Regex> = OnceLock::new();

    let multi_re = MULTI_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:Home\s+Assistant|Wi[\-\s]Fi)\b").unwrap()
    });
    let s = multi_re.replace_all(input, |caps: &Captures| {
        let lower = caps[0].to_lowercase();
        if lower.starts_with("home") {
            "хоум ассистант"
        } else {
            "вай фай"
        }
    });

    let single_re = SINGLE_RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(WiFi|ENGRAM|Docker|YouTube|Bluetooth|Telegram|HTTPS|HTTP|API|URL|CPU|RAM|SSD|GPS|VPN|AI|TTS|STT|USB|HDMI|MP3|WAV|iOS|macOS|Linux|GitHub|OpenAI|ChatGPT|OpenCode|Qwen|Python|Rust|LED|IP|DNS|SSH|JSON|SQL|MCP|CLI|GPU|NPU|ARM64|ARM|Silero|GigaAM|Pulsar)\b",
        )
        .unwrap()
    });

    let s = single_re.replace_all(&s, |caps: &Captures| {
        match caps[1].to_lowercase().as_str() {
            "wifi" => "вай фай",
            "engram" => "энграм",
            "docker" => "докер",
            "youtube" => "ютьюб",
            "bluetooth" => "блютуз",
            "telegram" => "телеграм",
            "https" => "эйч ти ти пи эс",
            "http" => "эйч ти ти пи",
            "api" => "эй пи ай",
            "url" => "ю эр эл",
            "cpu" => "си пи ю",
            "ram" => "рам",
            "ssd" => "эс эс ди",
            "gps" => "джи пи эс",
            "vpn" => "ви пи эн",
            "ai" => "эй ай",
            "tts" => "ти ти эс",
            "stt" => "эс ти ти",
            "usb" => "ю эс би",
            "hdmi" => "эйч ди эм ай",
            "mp3" => "эм пэ три",
            "wav" => "вав",
            "ios" => "ай о эс",
            "macos" => "мак о эс",
            "linux" => "линукс",
            "github" => "гитхаб",
            "openai" => "оупен эй ай",
            "chatgpt" => "чат джи пи ти",
            "opencode" => "оупен код",
            "qwen" => "квен",
            "python" => "пайтон",
            "rust" => "раст",
            "led" => "лэд",
            "ip" => "ай пи",
            "dns" => "ди эн эс",
            "ssh" => "эс эс эйч",
            "json" => "джейсон",
            "sql" => "эс кью эл",
            "mcp" => "эм си пи",
            "cli" => "си эл ай",
            "gpu" => "джи пи ю",
            "npu" => "эн пи ю",
            "arm64" => "арм шестьдесят четыре",
            "arm" => "арм",
            "silero" => "силеро",
            "gigaam" => "гигааэм",
            "pulsar" => "пульсар",
            _ => "",
        }
    });

    s.into_owned()
}

fn split_alphanumeric_tokens(input: &str) -> String {
    static ALNUM_1_RE: OnceLock<Regex> = OnceLock::new();
    static ALNUM_2_RE: OnceLock<Regex> = OnceLock::new();
    let r1 = ALNUM_1_RE.get_or_init(|| Regex::new(r"([A-Za-z])([0-9])").unwrap());
    let r2 = ALNUM_2_RE.get_or_init(|| Regex::new(r"([0-9])([A-Za-z])").unwrap());
    let s = r1.replace_all(input, "$1 $2");
    r2.replace_all(&s, "$1 $2").into_owned()
}

fn normalize_remaining_numbers(input: &str) -> String {
    static DEC_RE: OnceLock<Regex> = OnceLock::new();
    static SIGNED_INT_RE: OnceLock<Regex> = OnceLock::new();
    static INT_RE: OnceLock<Regex> = OnceLock::new();

    let dec_re = DEC_RE.get_or_init(|| {
        Regex::new(
            r"(?:(?:^|(?P<pre>[\s(\[«,:]))(?P<sign>[+\-−]))?(?P<int>\d+)[.,](?P<frac>\d+)",
        )
        .unwrap()
    });
    let signed_int_re =
        SIGNED_INT_RE.get_or_init(|| Regex::new(r"(?:^|(?P<pre>[\s(\[«]))([+\-−])(\d+)\b").unwrap());
    let int_re = INT_RE.get_or_init(|| Regex::new(r"\b(\d+)\b").unwrap());

    let s = dec_re.replace_all(input, |caps: &Captures| {
        let pre = caps.name("pre").map(|m| m.as_str()).unwrap_or("");
        let sign_word = match caps.name("sign").map(|m| m.as_str()) {
            Some("+") => "плюс ",
            Some("-" | "−") => "минус ",
            _ => "",
        };
        format!("{pre}{sign_word}{}", decimal_to_ru_words(&caps["int"], &caps["frac"]))
    });

    let s = signed_int_re.replace_all(&s, |caps: &Captures| {
        let pre = caps.name("pre").map(|m| m.as_str()).unwrap_or("");
        let sign_word = match &caps[2] {
            "+" => "плюс ",
            "-" | "−" => "минус ",
            _ => "",
        };
        let n = caps[3].parse::<u64>().unwrap_or(0);
        format!("{pre}{sign_word}{}", integer_to_ru_words(n, Gender::Masculine))
    });

    let s = int_re.replace_all(&s, |caps: &Captures| {
        let raw = &caps[1];
        if raw.len() > 12 {
            raw.chars()
                .filter_map(|c| c.to_digit(10).map(|d| integer_to_ru_words(d as u64, Gender::Masculine)))
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            let n = raw.parse::<u64>().unwrap_or(0);
            integer_to_ru_words(n, Gender::Masculine)
        }
    });

    s.into_owned()
}

fn latin_letter_name(ch: char) -> &'static str {
    match ch.to_ascii_lowercase() {
        'a' => "эй",
        'b' => "би",
        'c' => "си",
        'd' => "ди",
        'e' => "и",
        'f' => "эф",
        'g' => "джи",
        'h' => "эйч",
        'i' => "ай",
        'j' => "джей",
        'k' => "кей",
        'l' => "эл",
        'm' => "эм",
        'n' => "эн",
        'o' => "оу",
        'p' => "пи",
        'q' => "кью",
        'r' => "ар",
        's' => "эс",
        't' => "ти",
        'u' => "ю",
        'v' => "ви",
        'w' => "дабл ю",
        'x' => "экс",
        'y' => "вай",
        'z' => "зет",
        _ => "",
    }
}

fn transliterate_latin_word(word: &str) -> String {
    let chars: Vec<char> = word.chars().collect();
    if chars.len() == 1 {
        return latin_letter_name(chars[0]).to_string();
    }
    if chars.len() <= 5 && chars.iter().all(|c| c.is_ascii_uppercase()) {
        return chars
            .iter()
            .map(|&c| latin_letter_name(c))
            .collect::<Vec<_>>()
            .join(" ");
    }

    let lower: Vec<char> = word.to_ascii_lowercase().chars().collect();
    let mut out = String::with_capacity(lower.len() * 2);
    let mut i = 0;
    while i < lower.len() {
        let rest: String = lower[i..].iter().collect();
        if rest.starts_with("tion") {
            out.push_str("шн");
            i += 4;
            continue;
        }
        if rest.starts_with("sion") {
            out.push_str("жн");
            i += 4;
            continue;
        }
        if rest.starts_with("sch") {
            out.push('ш');
            i += 3;
            continue;
        }
        if rest.starts_with("tch") {
            out.push('ч');
            i += 3;
            continue;
        }
        if rest.starts_with("igh") {
            out.push_str("ай");
            i += 3;
            continue;
        }
        if rest.starts_with("sh") {
            out.push('ш');
            i += 2;
            continue;
        }
        if rest.starts_with("ch") {
            out.push('ч');
            i += 2;
            continue;
        }
        if rest.starts_with("th") {
            out.push('т');
            i += 2;
            continue;
        }
        if rest.starts_with("ph") {
            out.push('ф');
            i += 2;
            continue;
        }
        if rest.starts_with("wh") {
            out.push('в');
            i += 2;
            continue;
        }
        if rest.starts_with("qu") {
            out.push_str("кв");
            i += 2;
            continue;
        }
        if rest.starts_with("ck") {
            out.push('к');
            i += 2;
            continue;
        }
        if rest.starts_with("oo") {
            out.push('у');
            i += 2;
            continue;
        }
        if rest.starts_with("ee") || rest.starts_with("ea") {
            out.push('и');
            i += 2;
            continue;
        }
        if rest.starts_with("ai") || rest.starts_with("ay") || rest.starts_with("ey") {
            out.push_str("эй");
            i += 2;
            continue;
        }
        if rest.starts_with("ou") || rest.starts_with("ow") {
            out.push_str("ау");
            i += 2;
            continue;
        }

        let ch = lower[i];
        let next = lower.get(i + 1).copied();
        match ch {
            'a' => out.push('а'),
            'b' => out.push('б'),
            'c' => {
                if matches!(next, Some('e' | 'i' | 'y')) {
                    out.push('с');
                } else {
                    out.push('к');
                }
            }
            'd' => out.push('д'),
            'e' => {
                if i == 0 {
                    out.push('э');
                } else if i + 1 == lower.len() && lower.len() > 2 {
                    // silent trailing 'e' in English words (e.g. "home", "make")
                } else {
                    out.push('е');
                }
            }
            'f' => out.push('ф'),
            'g' => {
                if matches!(next, Some('e' | 'i' | 'y')) {
                    out.push_str("дж");
                } else {
                    out.push('г');
                }
            }
            'h' => out.push('х'),
            'i' => out.push('и'),
            'j' => out.push_str("дж"),
            'k' => out.push('к'),
            'l' => out.push('л'),
            'm' => out.push('м'),
            'n' => out.push('н'),
            'o' => out.push('о'),
            'p' => out.push('п'),
            'q' => out.push('к'),
            'r' => out.push('р'),
            's' => out.push('с'),
            't' => out.push('т'),
            'u' => out.push('у'),
            'v' => out.push('в'),
            'w' => out.push('в'),
            'x' => out.push_str("кс"),
            'y' => {
                if i == 0 || matches!(next, Some('a' | 'e' | 'o' | 'u')) {
                    out.push('й');
                } else {
                    out.push('и');
                }
            }
            'z' => out.push('з'),
            _ => {}
        }
        i += 1;
    }
    out
}

fn normalize_remaining_latin(input: &str) -> String {
    static LATIN_WORD_RE: OnceLock<Regex> = OnceLock::new();
    let re = LATIN_WORD_RE.get_or_init(|| Regex::new(r"[A-Za-z]+").unwrap());
    re.replace_all(input, |caps: &Captures| transliterate_latin_word(&caps[0]))
        .into_owned()
}

fn final_cleanup(input: &str) -> String {
    static STRAY_RE: OnceLock<Regex> = OnceLock::new();
    static EMPTY_PARENS_RE: OnceLock<Regex> = OnceLock::new();
    static SPACE_BEFORE_PUNCT_RE: OnceLock<Regex> = OnceLock::new();
    static SPACES_RE: OnceLock<Regex> = OnceLock::new();

    let stray_re = STRAY_RE.get_or_init(|| Regex::new(r"[\[\]{}<>~^|@#*_]+").unwrap());
    let empty_parens_re = EMPTY_PARENS_RE.get_or_init(|| Regex::new(r"\(\s*\)").unwrap());
    let space_before_punct_re =
        SPACE_BEFORE_PUNCT_RE.get_or_init(|| Regex::new(r"\s+([,.;:!?])").unwrap());
    let spaces_re = SPACES_RE.get_or_init(|| Regex::new(r"\s+").unwrap());

    let s = stray_re.replace_all(input, " ");
    let s = empty_parens_re.replace_all(&s, " ");
    let s = space_before_punct_re.replace_all(&s, "$1");
    let s = spaces_re.replace_all(&s, " ");
    let mut out = s.trim().to_string();

    // Hard invariant: never leak raw ASCII digits or ASCII letters to Silero TTS.
    if out.bytes().any(|b| b.is_ascii_alphanumeric()) {
        out.retain(|c| !c.is_ascii_alphanumeric());
        out = spaces_re.replace_all(&out, " ").trim().to_string();
    }
    out
}

/// Fast (< 1 ms), deterministic Russian text normalizer for Silero TTS `v4_ru`.
///
/// Strips markdown/URLs, expands abbreviations/time/dates/temperatures/percentages/units/currencies,
/// converts numbers to Russian words with proper declension, and transliterates Latin/tech terms.
pub fn normalize_for_tts(text: &str) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    let s = strip_markdown_and_urls(text);
    let s = normalize_abbreviations_dates_time(&s);
    let s = normalize_units_and_currencies(&s);
    let s = replace_curated_latin_terms(&s);
    let s = split_alphanumeric_tokens(&s);
    let s = normalize_remaining_numbers(&s);
    let s = normalize_remaining_latin(&s);
    final_cleanup(&s)
}
