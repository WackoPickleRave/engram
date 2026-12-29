use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, Utc};

use crate::db::{CalendarEventRow, CALENDAR_KIND_AI_TASK};

const ICS_PROMPT_PREVIEW_MAX_CHARS: usize = 1000;

fn format_ics_ai_task_summary(title: &str) -> String {
    let trimmed = title.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("[ai]") || trimmed.starts_with("[ИИ]") {
        trimmed.to_string()
    } else {
        format!("[AI] {trimmed}")
    }
}

fn format_ics_ai_task_description(
    description: &str,
    task_prompt: Option<&str>,
    has_random_window: bool,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let desc = description.trim();
    if !desc.is_empty() {
        parts.push(desc.to_string());
    }
    if has_random_window {
        parts.push("Запуск: в случайное время внутри указанного интервала.".to_string());
    }
    if let Some(prompt) = task_prompt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.chars().count() > ICS_PROMPT_PREVIEW_MAX_CHARS {
                let head: String = s.chars().take(ICS_PROMPT_PREVIEW_MAX_CHARS).collect();
                format!("{head}…")
            } else {
                s.to_string()
            }
        })
    {
        parts.push(format!("Задача ИИ: {prompt}"));
    }
    parts.join("\n\n")
}

/// Render a full RFC 5545 `VCALENDAR` document for the given calendar events.
pub fn render_ics_calendar(events: &[CalendarEventRow], cal_name: &str) -> String {
    let mut lines: Vec<String> = Vec::with_capacity(12 + events.len() * 12);
    lines.push("BEGIN:VCALENDAR".to_string());
    lines.push("VERSION:2.0".to_string());
    lines.push("PRODID:-//ENGRAM//Calendar//EN".to_string());
    lines.push("CALSCALE:GREGORIAN".to_string());
    lines.push("METHOD:PUBLISH".to_string());
    let name = if cal_name.trim().is_empty() {
        "ENGRAM"
    } else {
        cal_name.trim()
    };
    lines.push(format!("X-WR-CALNAME:{}", escape_ics_text(name)));
    lines.push("REFRESH-INTERVAL;VALUE=DURATION:PT15M".to_string());
    lines.push("X-PUBLISHED-TTL:PT15M".to_string());

    let fallback_stamp = format_ics_utc(&Utc::now());

    for ev in events {
        let is_ai_task = ev.kind == CALENDAR_KIND_AI_TASK;
        if is_ai_task && !ev.enabled {
            // Skip paused AI tasks from ICS feeds so disabled schedules do not alert the phone.
            continue;
        }
        let uid = format!("{}@engram.local", sanitize_ics_token(&ev.id));
        let created = parse_rfc3339_utc(&ev.created_at)
            .map(|dt| format_ics_utc(&dt))
            .unwrap_or_else(|| fallback_stamp.clone());
        let updated = parse_rfc3339_utc(&ev.updated_at)
            .map(|dt| format_ics_utc(&dt))
            .unwrap_or_else(|| fallback_stamp.clone());

        let (dtstart_line, dtend_line) = if ev.all_day {
            let Some(start_date) = NaiveDate::parse_from_str(ev.start_at.trim(), "%Y-%m-%d").ok()
            else {
                continue;
            };
            let end_inclusive = ev
                .end_at
                .as_deref()
                .and_then(|s| NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok())
                .filter(|d| *d >= start_date)
                .unwrap_or(start_date);
            // RFC 5545 requires exclusive DTEND for VALUE=DATE events.
            let end_exclusive = end_inclusive + Duration::days(1);
            (
                format!("DTSTART;VALUE=DATE:{}", start_date.format("%Y%m%d")),
                Some(format!(
                    "DTEND;VALUE=DATE:{}",
                    end_exclusive.format("%Y%m%d")
                )),
            )
        } else {
            let Some(start_dt) = parse_rfc3339_utc(&ev.start_at) else {
                continue;
            };
            let dtend = ev
                .end_at
                .as_deref()
                .and_then(parse_rfc3339_utc)
                .filter(|d| *d > start_dt)
                .map(|d| format!("DTEND:{}", format_ics_utc(&d)));
            (format!("DTSTART:{}", format_ics_utc(&start_dt)), dtend)
        };

        lines.push("BEGIN:VEVENT".to_string());
        lines.push(format!("UID:{uid}"));
        lines.push(format!("DTSTAMP:{updated}"));
        lines.push(format!("CREATED:{created}"));
        lines.push(format!("LAST-MODIFIED:{updated}"));
        let has_random_window = is_ai_task && !ev.all_day && dtend_line.is_some();
        lines.push(dtstart_line);
        if let Some(dtend) = dtend_line {
            lines.push(dtend);
        }
        let summary = if is_ai_task {
            format_ics_ai_task_summary(&ev.title)
        } else {
            ev.title.clone()
        };
        lines.push(format!("SUMMARY:{}", escape_ics_text(&summary)));
        if is_ai_task {
            lines.push("CATEGORIES:ENGRAM-AI-TASK".to_string());
        }
        let desc = if is_ai_task {
            format_ics_ai_task_description(
                &ev.description,
                ev.task_prompt.as_deref(),
                has_random_window,
            )
        } else {
            ev.description.clone()
        };
        if !desc.is_empty() {
            lines.push(format!("DESCRIPTION:{}", escape_ics_text(&desc)));
        }
        if let Some(loc) = ev.location.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            lines.push(format!("LOCATION:{}", escape_ics_text(loc)));
        }
        if let Some(rrule) = ev.rrule.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let clean = sanitize_rrule_value(rrule);
            if !clean.is_empty() {
                lines.push(format!("RRULE:{clean}"));
            }
        }
        lines.push("END:VEVENT".to_string());
    }

    lines.push("END:VCALENDAR".to_string());

    let mut out = String::with_capacity(lines.len() * 48);
    for line in lines {
        out.push_str(&fold_ics_line(&line));
        out.push_str("\r\n");
    }
    out
}

/// Escape RFC 5545 TEXT values and strip carriage returns / control characters to prevent ICS injection.
pub fn escape_ics_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                    out.push_str("\\n");
                }
                // Bare CR is stripped to prevent line-break injection.
            }
            '\n' => out.push_str("\\n"),
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            c if c == '\t' => out.push(' '),
            c if (c as u32) < 0x20 || c == '\x7F' => {
                // Strip control characters.
            }
            c => out.push(c),
        }
    }
    out
}

/// Fold a single ICS content line to <= 75 UTF-8 octets per RFC 5545 Section 3.1 without splitting codepoints.
pub fn fold_ics_line(line: &str) -> String {
    const MAX_OCTETS: usize = 75;
    if line.len() <= MAX_OCTETS {
        return line.to_string();
    }

    let mut out = String::with_capacity(line.len() + (line.len() / 70) * 3);
    let mut current_octets = 0usize;
    for ch in line.chars() {
        let ch_len = ch.len_utf8();
        if current_octets > 0 && current_octets + ch_len > MAX_OCTETS {
            out.push_str("\r\n ");
            current_octets = 1; // leading space octet on folded continuation line
        }
        out.push(ch);
        current_octets += ch_len;
    }
    out
}

fn sanitize_ics_token(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
        .collect()
}

fn sanitize_rrule_value(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '=' | ';' | ',' | '+' | '-'))
        .collect()
}

fn parse_rfc3339_utc(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn format_ics_utc(dt: &DateTime<Utc>) -> String {
    dt.format("%Y%m%dT%H%M%SZ").to_string()
}

/// Format a UTC timestamp as canonical RFC3339 (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn format_utc_rfc3339(dt: &DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event() -> CalendarEventRow {
        CalendarEventRow {
            id: "11111111-2222-3333-4444-555555555555".to_string(),
            title: "Встреча; команда, планы \\ итоги".to_string(),
            description: "Строка 1\r\nСтрока 2\nВнедрение\rBEGIN:VEVENT\x00\x07конец".to_string(),
            start_at: "2026-05-10T14:30:00Z".to_string(),
            end_at: Some("2026-05-10T15:45:00Z".to_string()),
            all_day: false,
            rrule: Some("FREQ=WEEKLY;BYDAY=MO,WE".to_string()),
            location: Some("Офис, зал 3; этаж 2".to_string()),
            color: Some("#f97316".to_string()),
            created_by: "ai".to_string(),
            created_at: "2026-05-01T10:00:00Z".to_string(),
            updated_at: "2026-05-02T12:00:00Z".to_string(),
            kind: "event".to_string(),
            task_prompt: None,
            enabled: true,
            last_run_at: None,
            last_run_slot: None,
            last_task_id: None,
            last_run_status: None,
            next_run_at: None,
        }
    }

    #[test]
    fn escapes_special_chars_and_blocks_crlf_injection() {
        let escaped = escape_ics_text("a;b,c\\d\r\ne\nf\rBEGIN:VEVENT\x00\x1fok");
        assert_eq!(escaped, "a\\;b\\,c\\\\d\\ne\\nfBEGIN:VEVENTok");
        assert!(!escaped.contains('\r'));
        assert!(!escaped.contains('\n'));
    }

    #[test]
    fn folds_utf8_lines_within_75_octets_without_splitting_codepoints() {
        // 30 Cyrillic chars = 60 bytes, prefix "SUMMARY:" = 8 bytes -> total > 75 bytes
        let long_line = format!("SUMMARY:{}", "Ж".repeat(60));
        let folded = fold_ics_line(&long_line);
        let parts: Vec<&str> = folded.split("\r\n").collect();
        assert!(parts.len() >= 2);
        for (idx, part) in parts.iter().enumerate() {
            assert!(
                part.len() <= 75,
                "segment {idx} exceeded 75 octets ({}): {part:?}",
                part.len()
            );
            if idx > 0 {
                assert!(part.starts_with(' '), "continuation line must start with space");
            }
        }
        // Unfolding restores exact original string.
        let unfolded = folded.replace("\r\n ", "");
        assert_eq!(unfolded, long_line);
    }

    #[test]
    fn renders_timed_and_all_day_events_per_rfc5545() {
        let timed = sample_event();
        let all_day_single = CalendarEventRow {
            id: "allday-1".to_string(),
            title: "Выходной".to_string(),
            description: String::new(),
            start_at: "2026-05-15".to_string(),
            end_at: None,
            all_day: true,
            rrule: None,
            location: None,
            color: None,
            created_by: "user".to_string(),
            created_at: "2026-05-01T10:00:00Z".to_string(),
            updated_at: "2026-05-01T10:00:00Z".to_string(),
            kind: "event".to_string(),
            task_prompt: None,
            enabled: true,
            last_run_at: None,
            last_run_slot: None,
            last_task_id: None,
            last_run_status: None,
            next_run_at: None,
        };
        let all_day_multi = CalendarEventRow {
            id: "allday-2".to_string(),
            title: "Отпуск".to_string(),
            description: "Горы".to_string(),
            start_at: "2026-06-01".to_string(),
            end_at: Some("2026-06-03".to_string()),
            all_day: true,
            rrule: None,
            location: None,
            color: None,
            created_by: "user".to_string(),
            created_at: "2026-05-01T10:00:00Z".to_string(),
            updated_at: "2026-05-01T10:00:00Z".to_string(),
            kind: "event".to_string(),
            task_prompt: None,
            enabled: true,
            last_run_at: None,
            last_run_slot: None,
            last_task_id: None,
            last_run_status: None,
            next_run_at: None,
        };

        let ics = render_ics_calendar(&[timed, all_day_single, all_day_multi], "ENGRAM");
        assert!(ics.starts_with("BEGIN:VCALENDAR\r\n"));
        assert!(ics.ends_with("END:VCALENDAR\r\n"));
        assert!(ics.contains("PRODID:-//ENGRAM//Calendar//EN\r\n"));
        assert!(ics.contains("X-WR-CALNAME:ENGRAM\r\n"));
        assert!(ics.contains("REFRESH-INTERVAL;VALUE=DURATION:PT15M\r\n"));
        assert!(ics.contains("X-PUBLISHED-TTL:PT15M\r\n"));

        // Verify every emitted line respects 75-octet limit.
        for line in ics.split("\r\n") {
            assert!(line.len() <= 75, "line exceeds 75 octets: {line:?}");
        }

        let unfolded = ics.replace("\r\n ", "");
        assert!(unfolded.contains("DTSTART:20260510T143000Z\r\n"));
        assert!(unfolded.contains("DTEND:20260510T154500Z\r\n"));
        assert!(unfolded.contains("RRULE:FREQ=WEEKLY;BYDAY=MO,WE\r\n"));
        assert!(unfolded.contains("SUMMARY:Встреча\\; команда\\, планы \\\\ итоги\r\n"));
        assert!(unfolded.contains("DESCRIPTION:Строка 1\\nСтрока 2\\nВнедрениеBEGIN:VEVENTконец\r\n"));
        assert!(unfolded.contains("LOCATION:Офис\\, зал 3\\; этаж 2\r\n"));
        // Single-day all-day event gets exclusive DTEND = start + 1 day
        assert!(unfolded.contains("DTSTART;VALUE=DATE:20260515\r\n"));
        assert!(unfolded.contains("DTEND;VALUE=DATE:20260516\r\n"));
        // Multi-day inclusive 06-01..06-03 gets exclusive DTEND = 06-04
        assert!(unfolded.contains("DTSTART;VALUE=DATE:20260601\r\n"));
        assert!(unfolded.contains("DTEND;VALUE=DATE:20260604\r\n"));
    }

    #[test]
    fn omits_dtend_for_zero_duration_timed_event() {
        let mut zero_dur = sample_event();
        zero_dur.id = "zero-dur-1".to_string();
        zero_dur.end_at = Some(zero_dur.start_at.clone());
        let ics = render_ics_calendar(&[zero_dur], "ENGRAM");
        assert!(ics.contains("DTSTART:20260510T143000Z\r\n"));
        assert!(!ics.contains("DTEND:"));
    }

    #[test]
    fn renders_enabled_ai_task_with_category_and_skips_paused_ai_task() {
        let mut active_exact = sample_event();
        active_exact.id = "ai-active-exact".to_string();
        active_exact.title = "Утренняя сводка".to_string();
        active_exact.description = "Коротко".to_string();
        active_exact.end_at = None;
        active_exact.kind = "ai_task".to_string();
        active_exact.task_prompt = Some("Собери новости; кратко".to_string());
        active_exact.enabled = true;

        let mut active_window = sample_event();
        active_window.id = "ai-active-window".to_string();
        active_window.title = "Случайная проверка".to_string();
        active_window.description = "Окно".to_string();
        active_window.kind = "ai_task".to_string();
        active_window.task_prompt = Some("Проверь почту".to_string());
        active_window.enabled = true;

        let mut paused = active_exact.clone();
        paused.id = "ai-paused-2".to_string();
        paused.title = "Приостановленная задача".to_string();
        paused.enabled = false;

        let ics = render_ics_calendar(&[active_exact, active_window, paused], "ENGRAM");
        for line in ics.split("\r\n") {
            assert!(line.len() <= 75, "ICS line exceeded 75 octets: {line:?}");
        }
        let unfolded = ics.replace("\r\n ", "");
        assert!(unfolded.contains("UID:ai-active-exact@engram.local\r\n"));
        assert!(unfolded.contains("SUMMARY:[AI] Утренняя сводка\r\n"));
        assert!(unfolded.contains("CATEGORIES:ENGRAM-AI-TASK\r\n"));
        assert!(unfolded.contains("DESCRIPTION:Коротко\\n\\nЗадача ИИ: Собери новости\\; кратко\r\n"));
        assert!(unfolded.contains("UID:ai-active-window@engram.local\r\n"));
        assert!(unfolded.contains("DTSTART:20260510T143000Z\r\n"));
        assert!(unfolded.contains("DTEND:20260510T154500Z\r\n"));
        assert!(unfolded.contains(
            "DESCRIPTION:Окно\\n\\nЗапуск: в случайное время внутри указанного интервала.\\n\\nЗадача ИИ: Проверь почту\r\n"
        ));
        assert!(!unfolded.contains("ai-paused-2"));
        assert!(!unfolded.contains("Приостановленная задача"));
    }
}
