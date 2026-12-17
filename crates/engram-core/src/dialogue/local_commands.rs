use std::sync::OnceLock;

use regex::Regex;

const WAKE_PREFIXES: &[&str] = &["алиса", "яндекс", "энграм", "engram"];
const POLITE_WORDS: &[&str] = &["пожалуйста", "плиз"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCommandMatch {
    pub action: String, // pause | stop | resume | next | previous | volume
    pub value: Option<String>,
    pub earcon: String,
    pub raw_text: String,
}

pub fn normalize_russian_phrase(text: &str) -> String {
    static PUNCT_RE: OnceLock<Regex> = OnceLock::new();
    let punct_re = PUNCT_RE.get_or_init(|| Regex::new(r"[^\p{L}\p{N}_\s-]+").unwrap());
    let lowered = text.to_lowercase();
    let cleaned = punct_re.replace_all(&lowered, " ");
    let mut parts: Vec<&str> = cleaned.split_whitespace().collect();
    while let Some(&first) = parts.first() {
        if WAKE_PREFIXES.contains(&first) || POLITE_WORDS.contains(&first) {
            parts.remove(0);
        } else {
            break;
        }
    }
    while let Some(&last) = parts.last() {
        if POLITE_WORDS.contains(&last) {
            parts.pop();
        } else {
            break;
        }
    }
    parts.join(" ")
}

pub fn match_local_command(text: &str) -> Option<LocalCommandMatch> {
    let norm = normalize_russian_phrase(text);
    if norm.is_empty() {
        return None;
    }
    let (action, value): (&str, Option<&str>) = match norm.as_str() {
        "пауза"
        | "стоп"
        | "на паузу"
        | "поставь на паузу"
        | "поставь паузу"
        | "поставь видео на паузу"
        | "поставь музыку на паузу"
        | "поставь трек на паузу"
        | "поставь на паузу видео"
        | "поставь на паузу музыку"
        | "приостанови"
        | "приостанови видео"
        | "приостанови музыку"
        | "приостанови воспроизведение" => ("pause", None),
        "останови"
        | "останови музыку"
        | "выключи музыку"
        | "останови видео"
        | "выключи видео" => ("stop", None),
        "продолжи"
        | "продолжить"
        | "играй дальше"
        | "сними с паузы"
        | "продолжи видео"
        | "продолжи музыку"
        | "возобнови"
        | "возобнови воспроизведение" => ("resume", None),
        "тише" | "потише" | "сделай тише" => ("volume", Some("-10")),
        "громче" | "погромче" | "сделай громче" => ("volume", Some("+10")),
        "дальше" | "следующий" | "следующий трек" | "переключи" => ("next", None),
        "назад" | "предыдущий" | "предыдущий трек" => ("previous", None),
        _ => return None,
    };
    Some(LocalCommandMatch {
        action: action.to_string(),
        value: value.map(ToString::to_string),
        earcon: "ack".to_string(),
        raw_text: text.to_string(),
    })
}

pub fn classify_approval_utterance(text: &str) -> Option<bool> {
    let norm = normalize_russian_phrase(text);
    if norm.is_empty() {
        return None;
    }
    match norm.as_str() {
        "подтверждаю"
        | "да выполнить"
        | "выполнить"
        | "подтвердить"
        | "да подтверждаю"
        | "разрешаю"
        | "одобряю" => Some(true),
        "отмена"
        | "не выполнять"
        | "нет"
        | "отмени"
        | "нет отмена"
        | "запрещаю"
        | "отклонить"
        | "не надо" => Some(false),
        _ => None,
    }
}
