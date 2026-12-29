use std::collections::HashSet;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, Local, NaiveDate, NaiveDateTime, NaiveTime,
    TimeZone, Utc, Weekday,
};
use serde_json::Value;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::calendar_ics::format_utc_rfc3339;
use crate::db::{
    CalendarDbError, CalendarEventRow, ConversationDb, CALENDAR_KIND_AI_TASK,
};
use crate::opencode::task_manager::{
    BackgroundTaskManager, SpawnTaskOptions, WorkerDelegationMode,
};
use crate::dialogue::fsm::ResponseAudioTarget;
use crate::state::TASK_KIND_BACKGROUND;

/// Default poll interval for checking due calendar AI tasks.
pub const SCHEDULER_POLL_INTERVAL_SECS: u64 = 20;
/// Maximum lag after a scheduled slot during which a missed occurrence will still execute.
pub const CATCHUP_WINDOW_SECS: i64 = 15 * 60;
/// Local-time hour at which all-day AI tasks trigger (09:00 local server time).
pub const ALL_DAY_TRIGGER_HOUR: u32 = 9;
pub const CALENDAR_RRULE_MAX_CHARS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RruleFreq {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RruleUntil {
    Date(NaiveDate),
    Utc(DateTime<Utc>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRrule {
    pub normalized: String,
    pub freq: RruleFreq,
    pub interval: u32,
    pub count: Option<u32>,
    pub until: Option<RruleUntil>,
    /// Plain weekday list (no ordinals) when `BYDAY` is present without ordinals.
    pub byday: Vec<Weekday>,
    /// True if the rule uses ordinal BYDAY (e.g. `2MO`) or advanced BY* modifiers not evaluated by the scheduler.
    pub has_unsupported_scheduler_modifiers: bool,
}

fn parse_weekday(code: &str) -> Option<Weekday> {
    match code {
        "MO" => Some(Weekday::Mon),
        "TU" => Some(Weekday::Tue),
        "WE" => Some(Weekday::Wed),
        "TH" => Some(Weekday::Thu),
        "FR" => Some(Weekday::Fri),
        "SA" => Some(Weekday::Sat),
        "SU" => Some(Weekday::Sun),
        _ => None,
    }
}

/// Validate and parse an RFC 5545 RRULE string (shared between DB validation and scheduler).
pub fn parse_and_validate_rrule(
    raw: Option<&str>,
    all_day: bool,
) -> std::result::Result<Option<ParsedRrule>, CalendarDbError> {
    let Some(s) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let stripped = s
        .strip_prefix("RRULE:")
        .or_else(|| s.strip_prefix("rrule:"))
        .unwrap_or(s);
    if stripped.len() > CALENDAR_RRULE_MAX_CHARS {
        return Err(CalendarDbError::InvalidInput(format!(
            "rrule exceeds maximum length of {CALENDAR_RRULE_MAX_CHARS} characters"
        )));
    }
    if !stripped.is_ascii() || stripped.bytes().any(|b| b <= 0x20 || b == 0x7F) {
        return Err(CalendarDbError::InvalidInput(
            "rrule must contain only printable ASCII without whitespace".to_string(),
        ));
    }

    let mut normalized_parts: Vec<String> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut freq: Option<RruleFreq> = None;
    let mut interval: u32 = 1;
    let mut count: Option<u32> = None;
    let mut until: Option<RruleUntil> = None;
    let mut byday: Vec<Weekday> = Vec::new();
    let mut has_unsupported_scheduler_modifiers = false;

    for part in stripped.split(';') {
        if part.is_empty() {
            return Err(CalendarDbError::InvalidInput(
                "rrule contains an empty component".to_string(),
            ));
        }
        let Some((k, v)) = part.split_once('=') else {
            return Err(CalendarDbError::InvalidInput(format!(
                "invalid rrule part '{part}': expected KEY=VALUE"
            )));
        };
        let key = k.to_ascii_uppercase();
        let val = v.to_ascii_uppercase();
        if val.is_empty()
            || !val
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b',' | b'+' | b'-'))
        {
            return Err(CalendarDbError::InvalidInput(format!(
                "invalid rrule value for {key}"
            )));
        }
        if !seen_keys.insert(key.clone()) {
            return Err(CalendarDbError::InvalidInput(format!(
                "duplicate {key} in rrule"
            )));
        }
        match key.as_str() {
            "FREQ" => {
                freq = Some(match val.as_str() {
                    "DAILY" => RruleFreq::Daily,
                    "WEEKLY" => RruleFreq::Weekly,
                    "MONTHLY" => RruleFreq::Monthly,
                    "YEARLY" => RruleFreq::Yearly,
                    _ => {
                        return Err(CalendarDbError::InvalidInput(format!(
                            "unsupported rrule FREQ '{val}'"
                        )));
                    }
                });
            }
            "INTERVAL" => {
                if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(CalendarDbError::InvalidInput(
                        "rrule INTERVAL must be a positive integer".to_string(),
                    ));
                }
                let n: u32 = val.parse().map_err(|_| {
                    CalendarDbError::InvalidInput(
                        "rrule INTERVAL must be a positive integer".to_string(),
                    )
                })?;
                if !(1..=999).contains(&n) {
                    return Err(CalendarDbError::InvalidInput(
                        "rrule INTERVAL must be between 1 and 999".to_string(),
                    ));
                }
                interval = n;
            }
            "COUNT" => {
                if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(CalendarDbError::InvalidInput(
                        "rrule COUNT must be a positive integer".to_string(),
                    ));
                }
                let n: u32 = val.parse().map_err(|_| {
                    CalendarDbError::InvalidInput(
                        "rrule COUNT must be a positive integer".to_string(),
                    )
                })?;
                if !(1..=9999).contains(&n) {
                    return Err(CalendarDbError::InvalidInput(
                        "rrule COUNT must be between 1 and 9999".to_string(),
                    ));
                }
                count = Some(n);
            }
            "UNTIL" => {
                let is_date_fmt = val.len() == 8 && val.bytes().all(|b| b.is_ascii_digit());
                let is_utc_fmt = val.len() == 16
                    && val.as_bytes()[8] == b'T'
                    && val.as_bytes()[15] == b'Z'
                    && val[..8].bytes().all(|b| b.is_ascii_digit())
                    && val[9..15].bytes().all(|b| b.is_ascii_digit());
                if !is_date_fmt && !is_utc_fmt {
                    return Err(CalendarDbError::InvalidInput(
                        "rrule UNTIL must be YYYYMMDD or YYYYMMDDTHHMMSSZ".to_string(),
                    ));
                }
                if all_day {
                    if !is_date_fmt {
                        return Err(CalendarDbError::InvalidInput(
                            "rrule UNTIL must be YYYYMMDD for all-day events".to_string(),
                        ));
                    }
                    let date = NaiveDate::parse_from_str(&val, "%Y%m%d").map_err(|_| {
                        CalendarDbError::InvalidInput(format!("invalid rrule UNTIL date '{val}'"))
                    })?;
                    until = Some(RruleUntil::Date(date));
                } else {
                    if !is_utc_fmt {
                        return Err(CalendarDbError::InvalidInput(
                            "rrule UNTIL must be YYYYMMDDTHHMMSSZ for timed events".to_string(),
                        ));
                    }
                    let ndt = NaiveDateTime::parse_from_str(&val[..15], "%Y%m%dT%H%M%S").map_err(
                        |_| {
                            CalendarDbError::InvalidInput(format!(
                                "invalid rrule UNTIL timestamp '{val}'"
                            ))
                        },
                    )?;
                    until = Some(RruleUntil::Utc(DateTime::<Utc>::from_naive_utc_and_offset(
                        ndt, Utc,
                    )));
                }
            }
            "BYDAY" => {
                for item in val.split(',') {
                    if item.len() < 2 {
                        return Err(CalendarDbError::InvalidInput(format!(
                            "invalid rrule BYDAY token '{item}'"
                        )));
                    }
                    let (prefix, day) = item.split_at(item.len() - 2);
                    let Some(wd) = parse_weekday(day) else {
                        return Err(CalendarDbError::InvalidInput(format!(
                            "invalid rrule BYDAY weekday '{item}'"
                        )));
                    };
                    if !prefix.is_empty() {
                        let ord: i32 = prefix.parse().map_err(|_| {
                            CalendarDbError::InvalidInput(format!(
                                "invalid rrule BYDAY ordinal '{item}'"
                            ))
                        })?;
                        if ord == 0 || !(-5..=5).contains(&ord) {
                            return Err(CalendarDbError::InvalidInput(format!(
                                "rrule BYDAY ordinal out of range in '{item}'"
                            )));
                        }
                        has_unsupported_scheduler_modifiers = true;
                    } else if !byday.contains(&wd) {
                        byday.push(wd);
                    }
                }
            }
            "BYMONTHDAY" | "BYMONTH" | "WKST" | "BYYEARDAY" | "BYWEEKNO" | "BYHOUR"
            | "BYMINUTE" | "BYSECOND" | "BYSETPOS" => {
                has_unsupported_scheduler_modifiers = true;
            }
            _ => {
                return Err(CalendarDbError::InvalidInput(format!(
                    "unsupported rrule key '{key}'"
                )));
            }
        }
        normalized_parts.push(format!("{key}={val}"));
    }

    let Some(freq) = freq else {
        return Err(CalendarDbError::InvalidInput(
            "rrule must include FREQ".to_string(),
        ));
    };
    if count.is_some() && until.is_some() {
        return Err(CalendarDbError::InvalidInput(
            "rrule cannot specify both COUNT and UNTIL".to_string(),
        ));
    }
    if !byday.is_empty() && freq != RruleFreq::Weekly {
        has_unsupported_scheduler_modifiers = true;
    }

    byday.sort_by_key(|d| d.num_days_from_monday());

    Ok(Some(ParsedRrule {
        normalized: normalized_parts.join(";"),
        freq,
        interval,
        count,
        until,
        byday,
        has_unsupported_scheduler_modifiers,
    }))
}

fn local_to_utc<Tz: TimeZone>(tz: &Tz, date: NaiveDate, time: NaiveTime) -> Option<DateTime<Utc>> {
    let naive = date.and_time(time);
    match tz.from_local_datetime(&naive) {
        chrono::LocalResult::Single(dt) => Some(dt.with_timezone(&Utc)),
        chrono::LocalResult::Ambiguous(earliest, _) => Some(earliest.with_timezone(&Utc)),
        chrono::LocalResult::None => {
            // DST spring-forward gap: shift forward 1 hour to the first valid local instant.
            let shifted = naive + ChronoDuration::hours(1);
            tz.from_local_datetime(&shifted)
                .earliest()
                .map(|dt| dt.with_timezone(&Utc))
        }
    }
}

fn exceeds_until(
    cand_date: NaiveDate,
    cand_utc: DateTime<Utc>,
    until: Option<RruleUntil>,
) -> bool {
    match until {
        Some(RruleUntil::Date(d)) => cand_date > d,
        Some(RruleUntil::Utc(u)) => cand_utc > u,
        None => false,
    }
}

/// Compute the next due UTC timestamp for a calendar AI task at or after `not_before_utc`,
/// strictly after `last_run_slot` (if provided).
///
/// Timezone semantics:
/// - Timed events (`all_day == false`) preserve their wall-clock time in `tz` across recurring days/weeks/months.
/// - All-day events (`all_day == true`) trigger at `09:00:00` in `tz` (`Local` in production).
pub fn compute_next_run_at_in_tz<Tz: TimeZone>(
    start_at: &str,
    all_day: bool,
    rrule: Option<&str>,
    not_before_utc: DateTime<Utc>,
    last_run_slot: Option<&str>,
    tz: &Tz,
) -> Option<DateTime<Utc>> {
    let last_slot_utc = last_run_slot
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));

    let lower_bound = match last_slot_utc {
        Some(last) => not_before_utc.max(last + ChronoDuration::seconds(1)),
        None => not_before_utc,
    };

    let (base_date, base_time, base_utc) = if all_day {
        let d = NaiveDate::parse_from_str(start_at.trim(), "%Y-%m-%d").ok()?;
        let t = NaiveTime::from_hms_opt(ALL_DAY_TRIGGER_HOUR, 0, 0)?;
        let utc = local_to_utc(tz, d, t)?;
        (d, t, utc)
    } else {
        let utc = DateTime::parse_from_rfc3339(start_at.trim())
            .ok()?
            .with_timezone(&Utc);
        let local = utc.with_timezone(tz);
        (local.date_naive(), local.time(), utc)
    };

    let parsed = match parse_and_validate_rrule(rrule, all_day) {
        Ok(p) => p,
        Err(_) => return None,
    };

    let Some(rule) = parsed else {
        // One-shot schedule: only fire if never fired before and not older than lower_bound.
        if last_slot_utc.is_some() {
            return None;
        }
        return (base_utc >= lower_bound).then_some(base_utc);
    };

    if rule.has_unsupported_scheduler_modifiers {
        return None;
    }

    let lower_local_date = lower_bound.with_timezone(tz).date_naive();
    let interval = i64::from(rule.interval.max(1));
    let max_count = rule.count.map(i64::from);

    match rule.freq {
        RruleFreq::Daily => {
            let days_diff = (lower_local_date - base_date).num_days();
            let start_step = if days_diff > 1 {
                (days_diff - 1) / interval
            } else {
                0
            };
            for offset in 0..=16 {
                let step = start_step + offset;
                if let Some(mc) = max_count {
                    if step >= mc {
                        return None;
                    }
                }
                let cand_date = base_date + ChronoDuration::days(step * interval);
                let cand_utc = local_to_utc(tz, cand_date, base_time)?;
                if exceeds_until(cand_date, cand_utc, rule.until) {
                    return None;
                }
                if cand_utc >= lower_bound {
                    return Some(cand_utc);
                }
            }
            None
        }
        RruleFreq::Weekly => {
            let step_days = 7 * interval;
            if rule.byday.is_empty() {
                let days_diff = (lower_local_date - base_date).num_days();
                let start_step = if days_diff > 1 {
                    (days_diff - 1) / step_days
                } else {
                    0
                };
                for offset in 0..=16 {
                    let step = start_step + offset;
                    if let Some(mc) = max_count {
                        if step >= mc {
                            return None;
                        }
                    }
                    let cand_date = base_date + ChronoDuration::days(step * step_days);
                    let cand_utc = local_to_utc(tz, cand_date, base_time)?;
                    if exceeds_until(cand_date, cand_utc, rule.until) {
                        return None;
                    }
                    if cand_utc >= lower_bound {
                        return Some(cand_utc);
                    }
                }
                return None;
            }

            let base_mon_offset = i64::from(base_date.weekday().num_days_from_monday());
            let base_monday = base_date - ChronoDuration::days(base_mon_offset);
            let days_from_monday = (lower_local_date - base_monday).num_days();
            let start_active_week = if days_from_monday > step_days {
                (days_from_monday / step_days) - 1
            } else {
                0
            };

            let mut count_emitted: i64 = 0;
            if start_active_week > 0 {
                let week0_count = rule
                    .byday
                    .iter()
                    .filter(|wd| i64::from(wd.num_days_from_monday()) >= base_mon_offset)
                    .count() as i64;
                count_emitted =
                    week0_count + (start_active_week - 1) * (rule.byday.len() as i64);
                if let Some(mc) = max_count {
                    if count_emitted >= mc {
                        return None;
                    }
                }
            }

            for week_iter in 0..=16 {
                let active_week = start_active_week + week_iter;
                let week_start = base_monday + ChronoDuration::days(active_week * step_days);
                for &wd in &rule.byday {
                    let cand_date =
                        week_start + ChronoDuration::days(i64::from(wd.num_days_from_monday()));
                    if cand_date < base_date {
                        continue;
                    }
                    let cand_utc = local_to_utc(tz, cand_date, base_time)?;
                    if cand_utc < base_utc {
                        continue;
                    }
                    if let Some(mc) = max_count {
                        if count_emitted >= mc {
                            return None;
                        }
                    }
                    if exceeds_until(cand_date, cand_utc, rule.until) {
                        return None;
                    }
                    count_emitted += 1;
                    if cand_utc >= lower_bound {
                        return Some(cand_utc);
                    }
                }
            }
            None
        }
        RruleFreq::Monthly => {
            let target_day = base_date.day();
            let months_diff = i64::from(lower_local_date.year() - base_date.year()) * 12
                + i64::from(lower_local_date.month() as i32 - base_date.month() as i32);
            let can_fast_forward = max_count.is_none() || target_day <= 28;
            let start_step = if can_fast_forward && months_diff > interval {
                (months_diff / interval) - 1
            } else {
                0
            };
            let mut count_emitted = if can_fast_forward { start_step } else { 0 };
            let max_iters: i64 = if can_fast_forward { 64 } else { 30_000 };

            let base_ym = i64::from(base_date.year()) * 12 + i64::from(base_date.month() - 1);
            for iter in 0..max_iters {
                let step = start_step + iter;
                if let Some(mc) = max_count {
                    if count_emitted >= mc {
                        return None;
                    }
                }
                let ym = base_ym + step * interval;
                let year = ym.div_euclid(12) as i32;
                let month = (ym.rem_euclid(12) + 1) as u32;
                let Some(cand_date) = NaiveDate::from_ymd_opt(year, month, target_day) else {
                    // Skip months that lack target_day (e.g., Feb 31), matching frontend expansion.
                    continue;
                };
                let cand_utc = local_to_utc(tz, cand_date, base_time)?;
                if exceeds_until(cand_date, cand_utc, rule.until) {
                    return None;
                }
                count_emitted += 1;
                if cand_utc >= lower_bound {
                    return Some(cand_utc);
                }
            }
            None
        }
        RruleFreq::Yearly => {
            let target_month = base_date.month();
            let target_day = base_date.day();
            let is_leap_day = target_month == 2 && target_day == 29;
            let years_diff = i64::from(lower_local_date.year() - base_date.year());
            let can_fast_forward = max_count.is_none() || !is_leap_day;
            let start_step = if can_fast_forward && years_diff > interval {
                (years_diff / interval) - 1
            } else {
                0
            };
            let mut count_emitted = if can_fast_forward { start_step } else { 0 };
            let max_iters: i64 = if can_fast_forward { 32 } else { 40_000 };

            for iter in 0..max_iters {
                let step = start_step + iter;
                if let Some(mc) = max_count {
                    if count_emitted >= mc {
                        return None;
                    }
                }
                let year = base_date.year().checked_add((step * interval) as i32)?;
                let Some(cand_date) = NaiveDate::from_ymd_opt(year, target_month, target_day) else {
                    continue;
                };
                let cand_utc = local_to_utc(tz, cand_date, base_time)?;
                if exceeds_until(cand_date, cand_utc, rule.until) {
                    return None;
                }
                count_emitted += 1;
                if cand_utc >= lower_bound {
                    return Some(cand_utc);
                }
            }
            None
        }
    }
}

/// Compute the minimum calendar duration between consecutive occurrences of a validated RRULE.
/// Used to ensure an `ai_task` random execution window cannot overlap the next occurrence.
pub fn min_rrule_interval(rule: &ParsedRrule) -> ChronoDuration {
    let interval = i64::from(rule.interval.max(1));
    match rule.freq {
        RruleFreq::Daily => ChronoDuration::days(interval),
        RruleFreq::Weekly => {
            if rule.byday.len() > 1 {
                let days: Vec<i64> = rule
                    .byday
                    .iter()
                    .map(|wd| i64::from(wd.num_days_from_monday()))
                    .collect();
                let mut min_gap = 7 * interval - (days[days.len() - 1] - days[0]);
                for pair in days.windows(2) {
                    min_gap = min_gap.min(pair[1] - pair[0]);
                }
                ChronoDuration::days(min_gap.max(1))
            } else {
                ChronoDuration::days(7 * interval)
            }
        }
        RruleFreq::Monthly => ChronoDuration::days(28 * interval),
        RruleFreq::Yearly => ChronoDuration::days(365 * interval),
    }
}

/// Validate that a timed recurring `ai_task` random window (`end_at - start_at`) is strictly
/// shorter than the recurrence interval so consecutive windows cannot overlap.
/// shortcut: compares against whole-day nominal intervals (e.g. 24h for DAILY), so a 23h-24h window could overlap a 23h DST spring-forward day; tighten by 1h if sub-hour margins near 24h on DST transition days are needed.
pub fn validate_ai_task_window(
    start_at: &str,
    end_at: Option<&str>,
    all_day: bool,
    parsed_rrule: Option<&ParsedRrule>,
) -> std::result::Result<(), CalendarDbError> {
    if all_day {
        return Ok(());
    }
    let Some(rule) = parsed_rrule else {
        return Ok(());
    };
    if rule.count == Some(1) {
        return Ok(());
    }
    let Some(window) = parse_timed_window(start_at, end_at) else {
        return Ok(());
    };
    let min_gap = min_rrule_interval(rule);
    if window >= min_gap {
        return Err(CalendarDbError::InvalidInput(
            "ai_task random time window (end_at - start_at) must be shorter than the recurrence interval"
                .to_string(),
        ));
    }
    Ok(())
}

fn parse_timed_window(start_at: &str, end_at: Option<&str>) -> Option<ChronoDuration> {
    let end_raw = end_at.map(str::trim).filter(|s| !s.is_empty())?;
    let start_dt = DateTime::parse_from_rfc3339(start_at.trim())
        .ok()?
        .with_timezone(&Utc);
    let end_dt = DateTime::parse_from_rfc3339(end_raw)
        .ok()?
        .with_timezone(&Utc);
    let dur = end_dt - start_dt;
    (dur > ChronoDuration::zero()).then_some(dur)
}

fn random_u64() -> u64 {
    let mut buf = [0u8; 8];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut buf).is_ok() {
            return u64::from_le_bytes(buf);
        }
    }
    // Fallback uses unrestricted random bytes (0..4) from two CSPRNG v4 UUIDs.
    let a = *uuid::Uuid::new_v4().as_bytes();
    let b = *uuid::Uuid::new_v4().as_bytes();
    u64::from_le_bytes([a[0], a[1], a[2], a[3], b[0], b[1], b[2], b[3]])
}

/// Deterministically pick a whole-second UTC fire time uniformly within `[window_start, window_end]`
/// from a uniform `u64` sample.
pub fn pick_fire_time_in_window(
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
    sample_u64: u64,
) -> DateTime<Utc> {
    let span_secs = (window_end - window_start).num_seconds();
    if span_secs <= 0 {
        return window_start;
    }
    let span_inclusive = (span_secs as u128) + 1;
    let offset_secs = (((sample_u64 as u128) * span_inclusive) >> 64) as i64;
    window_start + ChronoDuration::seconds(offset_secs)
}

/// Compute the next due UTC timestamp for a calendar AI task, applying a random execution window
/// `[slot_start, slot_start + (end_at - start_at)]` for timed tasks when `end_at > start_at`.
///
/// Recurring occurrences always advance from the canonical `slot_start` (never the jittered fire
/// time) to guarantee zero drift. When `allow_mid_window_oneshot` is true and an unrun one-shot
/// timed task is scheduled mid-window (`start_at < not_before_utc < end_at`), a fire time is
/// picked uniformly within `[not_before_utc, end_at]`.
#[allow(clippy::too_many_arguments)]
pub fn compute_next_run_at_with_window_in_tz<Tz: TimeZone>(
    start_at: &str,
    end_at: Option<&str>,
    all_day: bool,
    rrule: Option<&str>,
    not_before_utc: DateTime<Utc>,
    last_run_slot: Option<&str>,
    allow_mid_window_oneshot: bool,
    sample_u64: u64,
    tz: &Tz,
) -> Option<DateTime<Utc>> {
    let window = if all_day {
        None
    } else {
        parse_timed_window(start_at, end_at)
    };

    if let Some(slot_start) = compute_next_run_at_in_tz(
        start_at,
        all_day,
        rrule,
        not_before_utc,
        last_run_slot,
        tz,
    ) {
        return Some(match window {
            Some(win) => pick_fire_time_in_window(slot_start, slot_start + win, sample_u64),
            None => slot_start,
        });
    }

    // One-shot timed task with a window that has already started but not ended yet (never run).
    let has_rrule = rrule.map(str::trim).is_some_and(|s| !s.is_empty());
    let has_last_run = last_run_slot.map(str::trim).is_some_and(|s| !s.is_empty());
    if allow_mid_window_oneshot && !all_day && !has_rrule && !has_last_run {
        if let Some(win) = window {
            let start_utc = DateTime::parse_from_rfc3339(start_at.trim())
                .ok()?
                .with_timezone(&Utc);
            let end_utc = start_utc + win;
            if start_utc < not_before_utc && not_before_utc < end_utc {
                return Some(pick_fire_time_in_window(not_before_utc, end_utc, sample_u64));
            }
        }
    }

    None
}

/// Compute `next_run_at` (canonical UTC RFC3339) for an event using the server's local timezone,
/// strictly at or after `now_utc` (no backward catch-up window on create/update/resume).
#[allow(clippy::too_many_arguments)]
pub fn compute_event_next_run_at(
    kind: &str,
    enabled: bool,
    start_at: &str,
    end_at: Option<&str>,
    all_day: bool,
    rrule: Option<&str>,
    now_utc: DateTime<Utc>,
    last_run_slot: Option<&str>,
) -> Option<String> {
    if kind != CALENDAR_KIND_AI_TASK || !enabled {
        return None;
    }
    compute_next_run_at_with_window_in_tz(
        start_at,
        end_at,
        all_day,
        rrule,
        now_utc,
        last_run_slot,
        true,
        random_u64(),
        &Local,
    )
    .map(|dt| format_utc_rfc3339(&dt))
}

#[derive(Debug, Clone)]
pub struct CalendarTaskRunOutcome {
    pub task_id: Option<String>,
    pub status: &'static str,
    pub error: Option<String>,
    pub message: Option<String>,
    pub event: CalendarEventRow,
}

fn parse_spawn_result(res: &Value) -> (Option<String>, &'static str, Option<String>, Option<String>) {
    if res.get("ok").and_then(Value::as_bool) == Some(true) {
        let task_id = res
            .get("task_id")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        return (task_id, "triggered", None, None);
    }
    let err = res
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("task_spawn_failed")
        .to_string();
    let msg = res
        .get("message")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let status = if err == "worker_capacity_reached" {
        "skipped_busy"
    } else {
        "error"
    };
    (None, status, Some(err), msg)
}

async fn spawn_calendar_worker(
    task_manager: &Arc<BackgroundTaskManager>,
    title: &str,
    prompt: &str,
) -> (Option<String>, &'static str, Option<String>, Option<String>) {
    let res = task_manager
        .spawn_with_options(
            title,
            prompt,
            SpawnTaskOptions {
                cwd: None,
                audio_target: ResponseAudioTarget::Station,
                mode: WorkerDelegationMode::New,
                kind: TASK_KIND_BACKGROUND.to_string(),
            },
        )
        .await;
    parse_spawn_result(&res)
}

/// Manually run a calendar `ai_task` immediately without advancing its scheduled `next_run_at` slot.
pub async fn trigger_calendar_ai_task_now(
    db: &Arc<ConversationDb>,
    task_manager: &Arc<BackgroundTaskManager>,
    event_id: &str,
) -> std::result::Result<CalendarTaskRunOutcome, CalendarDbError> {
    let ev = db
        .get_calendar_event(event_id)
        .await?
        .ok_or(CalendarDbError::NotFound)?;
    if ev.kind != CALENDAR_KIND_AI_TASK {
        return Err(CalendarDbError::InvalidInput(
            "only calendar events with kind='ai_task' can be run".to_string(),
        ));
    }
    let prompt = ev
        .task_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CalendarDbError::InvalidInput("ai_task has no task_prompt configured".to_string())
        })?;

    let (task_id, status, error, message) = spawn_calendar_worker(task_manager, &ev.title, prompt).await;
    let now_iso = format_utc_rfc3339(&Utc::now());
    db.record_calendar_ai_task_run_result(&ev.id, &now_iso, task_id.as_deref(), status)
        .await?;
    let updated = db
        .get_calendar_event(&ev.id)
        .await?
        .unwrap_or(ev);

    info!(
        event_id = %updated.id,
        title = %updated.title,
        status,
        task_id = task_id.as_deref().unwrap_or(""),
        "Manual calendar AI task trigger completed"
    );

    Ok(CalendarTaskRunOutcome {
        task_id,
        status,
        error,
        message,
        event: updated,
    })
}

/// Process all currently due scheduled calendar AI tasks once. Returns the number of tasks triggered.
pub async fn run_scheduler_tick(
    db: &Arc<ConversationDb>,
    task_manager: &Arc<BackgroundTaskManager>,
    now_utc: DateTime<Utc>,
) -> usize {
    let now_iso = format_utc_rfc3339(&now_utc);
    let due_events = match db.list_due_calendar_ai_tasks(&now_iso).await {
        Ok(rows) => rows,
        Err(err) => {
            warn!("Calendar scheduler failed to query due AI tasks: {err}");
            return 0;
        }
    };

    let mut triggered = 0usize;
    let catchup = ChronoDuration::seconds(CATCHUP_WINDOW_SECS);

    for ev in due_events {
        let Some(slot_str) = ev.next_run_at.as_deref().map(str::trim).filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Ok(slot_dt) = DateTime::parse_from_rfc3339(slot_str).map(|d| d.with_timezone(&Utc))
        else {
            warn!(event_id = %ev.id, slot = %slot_str, "Invalid next_run_at on calendar AI task; clearing");
            let _ = db
                .advance_calendar_task_next_run(&ev.id, slot_str, None)
                .await;
            continue;
        };

        // Never spam-fire occurrences older than the catch-up window (e.g., after server downtime).
        if now_utc - slot_dt > catchup {
            let next_after = compute_next_run_at_with_window_in_tz(
                &ev.start_at,
                ev.end_at.as_deref(),
                ev.all_day,
                ev.rrule.as_deref(),
                now_utc - catchup,
                ev.last_run_slot.as_deref(),
                false,
                random_u64(),
                &Local,
            )
            .map(|dt| format_utc_rfc3339(&dt));
            match db
                .advance_calendar_task_next_run(&ev.id, slot_str, next_after.as_deref())
                .await
            {
                Ok(true) => {
                    info!(
                        event_id = %ev.id,
                        title = %ev.title,
                        missed_slot = %slot_str,
                        next_run_at = next_after.as_deref().unwrap_or("none"),
                        "Skipped stale calendar AI task slot past catch-up window"
                    );
                }
                Ok(false) => {}
                Err(err) => {
                    warn!(event_id = %ev.id, "Failed to advance stale calendar AI task: {err}");
                }
            }
            continue;
        }

        let following_next = compute_next_run_at_with_window_in_tz(
            &ev.start_at,
            ev.end_at.as_deref(),
            ev.all_day,
            ev.rrule.as_deref(),
            slot_dt + ChronoDuration::seconds(1),
            Some(slot_str),
            false,
            random_u64(),
            &Local,
        )
        .map(|dt| format_utc_rfc3339(&dt));

        // Atomically claim the slot in SQLite BEFORE spawning to guarantee at-most-once firing.
        let claimed = match db
            .claim_calendar_ai_task_slot(
                &ev.id,
                slot_str,
                &now_iso,
                following_next.as_deref(),
                "spawning",
            )
            .await
        {
            Ok(ok) => ok,
            Err(err) => {
                warn!(event_id = %ev.id, "Failed to claim calendar AI task slot: {err}");
                continue;
            }
        };
        if !claimed {
            continue;
        }

        let Some(prompt) = ev
            .task_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            warn!(event_id = %ev.id, "Calendar AI task missing task_prompt; marking error");
            let _ = db
                .record_calendar_ai_task_run_result(&ev.id, &now_iso, None, "error")
                .await;
            continue;
        };

        let (task_id, status, err, _) = spawn_calendar_worker(task_manager, &ev.title, prompt).await;
        if let Err(db_err) = db
            .record_calendar_ai_task_run_result(&ev.id, &now_iso, task_id.as_deref(), status)
            .await
        {
            warn!(event_id = %ev.id, "Failed to persist calendar AI task run result: {db_err}");
        }
        if status == "triggered" {
            triggered += 1;
            info!(
                event_id = %ev.id,
                title = %ev.title,
                slot = %slot_str,
                task_id = task_id.as_deref().unwrap_or(""),
                next_run_at = following_next.as_deref().unwrap_or("none"),
                "Scheduled calendar AI task triggered"
            );
        } else {
            warn!(
                event_id = %ev.id,
                title = %ev.title,
                slot = %slot_str,
                status,
                error = err.as_deref().unwrap_or(""),
                "Scheduled calendar AI task did not spawn worker"
            );
        }
    }

    triggered
}

/// Spawn the background tokio loop that polls SQLite for due calendar AI tasks.
pub fn spawn_calendar_scheduler(
    db: Arc<ConversationDb>,
    task_manager: Arc<BackgroundTaskManager>,
    stop_notify: Arc<Notify>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        // Brief startup settle before first check so OpenCode / hydration complete first.
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            _ = stop_notify.notified() => return,
        }
        loop {
            run_scheduler_tick(&db, &task_manager, Utc::now()).await;
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(SCHEDULER_POLL_INTERVAL_SECS)) => {}
                _ = stop_notify.notified() => break,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn one_shot_timed_and_all_day_with_catchup_and_dedup() {
        let tz_msk = FixedOffset::east_opt(3 * 3600).unwrap();

        // Future one-shot timed
        let next = compute_next_run_at_in_tz(
            "2026-05-10T10:00:00Z",
            false,
            None,
            utc("2026-05-10T09:00:00Z"),
            None,
            &Utc,
        );
        assert_eq!(next, Some(utc("2026-05-10T10:00:00Z")));

        // Within catch-up window (now=10:05, not_before=09:50) -> fires
        let catchup = compute_next_run_at_in_tz(
            "2026-05-10T10:00:00Z",
            false,
            None,
            utc("2026-05-10T09:50:00Z"),
            None,
            &Utc,
        );
        assert_eq!(catchup, Some(utc("2026-05-10T10:00:00Z")));

        // Already fired -> never fires again
        let already = compute_next_run_at_in_tz(
            "2026-05-10T10:00:00Z",
            false,
            None,
            utc("2026-05-10T09:50:00Z"),
            Some("2026-05-10T10:00:00Z"),
            &Utc,
        );
        assert_eq!(already, None);

        // Past catch-up window -> returns None
        let stale = compute_next_run_at_in_tz(
            "2026-05-10T10:00:00Z",
            false,
            None,
            utc("2026-05-10T10:01:00Z"),
            None,
            &Utc,
        );
        assert_eq!(stale, None);

        // All-day fires at 09:00 local (06:00Z in UTC+3)
        let all_day_next = compute_next_run_at_in_tz(
            "2026-05-10",
            true,
            None,
            utc("2026-05-10T05:00:00Z"),
            None,
            &tz_msk,
        );
        assert_eq!(all_day_next, Some(utc("2026-05-10T06:00:00Z")));
    }

    #[test]
    fn daily_weekly_byday_monthly_interval_count_until_and_fast_forward() {
        // DAILY with INTERVAL=2 and fast-forward from 2020-01-01
        let daily_ff = compute_next_run_at_in_tz(
            "2020-01-01T08:30:00Z",
            false,
            Some("FREQ=DAILY;INTERVAL=2"),
            utc("2026-05-10T09:00:00Z"),
            None,
            &Utc,
        );
        // 2020-01-01 to 2026-05-11 is 2322 days (even) -> 2026-05-11T08:30:00Z
        assert_eq!(daily_ff, Some(utc("2026-05-11T08:30:00Z")));

        // DAILY with COUNT=3 includes initial occurrence (May 1, 2, 3)
        let daily_c3_ok = compute_next_run_at_in_tz(
            "2026-05-01T08:00:00Z",
            false,
            Some("FREQ=DAILY;COUNT=3"),
            utc("2026-05-02T08:00:01Z"),
            Some("2026-05-02T08:00:00Z"),
            &Utc,
        );
        assert_eq!(daily_c3_ok, Some(utc("2026-05-03T08:00:00Z")));

        let daily_c3_done = compute_next_run_at_in_tz(
            "2026-05-01T08:00:00Z",
            false,
            Some("FREQ=DAILY;COUNT=3"),
            utc("2026-05-03T08:00:01Z"),
            Some("2026-05-03T08:00:00Z"),
            &Utc,
        );
        assert_eq!(daily_c3_done, None);

        // WEEKLY;BYDAY=MO,WE;INTERVAL=2 with COUNT=4 starting Mon 2026-05-04 -> May 4, 6, 18, 20
        let w1 = compute_next_run_at_in_tz(
            "2026-05-04T09:00:00Z",
            false,
            Some("FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,WE;COUNT=4"),
            utc("2026-05-06T09:00:01Z"),
            Some("2026-05-06T09:00:00Z"),
            &Utc,
        );
        assert_eq!(w1, Some(utc("2026-05-18T09:00:00Z")));

        let w_end = compute_next_run_at_in_tz(
            "2026-05-04T09:00:00Z",
            false,
            Some("FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,WE;COUNT=4"),
            utc("2026-05-20T09:00:01Z"),
            Some("2026-05-20T09:00:00Z"),
            &Utc,
        );
        assert_eq!(w_end, None);

        // WEEKLY;BYDAY fast-forward from 2020-01-01 (Wednesday) with weekdays MO..FR
        let wk_ff = compute_next_run_at_in_tz(
            "2020-01-01T07:00:00Z",
            false,
            Some("FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR"),
            utc("2026-05-09T12:00:00Z"), // Saturday
            None,
            &Utc,
        );
        assert_eq!(wk_ff, Some(utc("2026-05-11T07:00:00Z"))); // Monday

        // WEEKLY;BYDAY respects local timezone weekday boundary (UTC+3 Monday 01:00 = Sunday 22:00Z)
        let tz_msk = FixedOffset::east_opt(3 * 3600).unwrap();
        let msk_mon = compute_next_run_at_in_tz(
            "2026-05-03T22:00:00Z", // Mon 2026-05-04 01:00 MSK
            false,
            Some("FREQ=WEEKLY;BYDAY=MO"),
            utc("2026-05-03T22:00:01Z"),
            Some("2026-05-03T22:00:00Z"),
            &tz_msk,
        );
        assert_eq!(msk_mon, Some(utc("2026-05-10T22:00:00Z"))); // Mon 2026-05-11 01:00 MSK

        // MONTHLY skipping months without target day (Jan 31 -> Mar 31 -> May 31) with inclusive UNTIL
        let m_skip = compute_next_run_at_in_tz(
            "2026-01-31T10:00:00Z",
            false,
            Some("FREQ=MONTHLY;UNTIL=20260331T100000Z"),
            utc("2026-01-31T10:00:01Z"),
            Some("2026-01-31T10:00:00Z"),
            &Utc,
        );
        assert_eq!(m_skip, Some(utc("2026-03-31T10:00:00Z"))); // UNTIL inclusive!

        let m_after_until = compute_next_run_at_in_tz(
            "2026-01-31T10:00:00Z",
            false,
            Some("FREQ=MONTHLY;UNTIL=20260331T100000Z"),
            utc("2026-03-31T10:00:01Z"),
            Some("2026-03-31T10:00:00Z"),
            &Utc,
        );
        assert_eq!(m_after_until, None);

        // YEARLY on leap day skips non-leap years (2024-02-29 -> 2028-02-29)
        let y_leap = compute_next_run_at_in_tz(
            "2024-02-29",
            true,
            Some("FREQ=YEARLY"),
            utc("2024-03-01T00:00:00Z"),
            None,
            &Utc,
        );
        assert_eq!(y_leap, Some(utc("2028-02-29T09:00:00Z")));
    }

    #[test]
    fn all_day_until_is_inclusive_date() {
        let tz_msk = FixedOffset::east_opt(3 * 3600).unwrap();
        let on_until = compute_next_run_at_in_tz(
            "2026-05-01",
            true,
            Some("FREQ=DAILY;UNTIL=20260503"),
            utc("2026-05-02T06:00:01Z"),
            Some("2026-05-02T06:00:00Z"),
            &tz_msk,
        );
        assert_eq!(on_until, Some(utc("2026-05-03T06:00:00Z")));

        let after_until = compute_next_run_at_in_tz(
            "2026-05-01",
            true,
            Some("FREQ=DAILY;UNTIL=20260503"),
            utc("2026-05-03T06:00:01Z"),
            Some("2026-05-03T06:00:00Z"),
            &tz_msk,
        );
        assert_eq!(after_until, None);
    }

    #[test]
    fn rrule_rejects_leading_plus_on_interval_and_count() {
        for bad in ["FREQ=DAILY;INTERVAL=+2", "FREQ=DAILY;COUNT=+5"] {
            assert!(
                parse_and_validate_rrule(Some(bad), false).is_err(),
                "expected InvalidInput for {bad}"
            );
        }
    }

    #[test]
    fn compute_event_next_run_at_uses_strict_now_without_catchup_backfill() {
        // Daily task at 10:00Z created at 10:05Z schedules tomorrow, not immediate 10:00Z.
        let next = compute_event_next_run_at(
            CALENDAR_KIND_AI_TASK,
            true,
            "2026-05-10T10:00:00Z",
            None,
            false,
            Some("FREQ=DAILY"),
            utc("2026-05-10T10:05:00Z"),
            None,
        );
        assert_eq!(next.as_deref(), Some("2026-05-11T10:00:00Z"));

        // Resuming at 09:10Z after pausing before 09:00Z schedules tomorrow, not skipped 09:00Z.
        let resumed = compute_event_next_run_at(
            CALENDAR_KIND_AI_TASK,
            true,
            "2026-05-01T09:00:00Z",
            None,
            false,
            Some("FREQ=DAILY"),
            utc("2026-05-10T09:10:00Z"),
            Some("2026-05-09T09:00:00Z"),
        );
        assert_eq!(resumed.as_deref(), Some("2026-05-11T09:00:00Z"));

        // Editing rrule at 09:05Z after a 09:00Z run (last_run_slot cleared) schedules next future slot.
        let edited = compute_event_next_run_at(
            CALENDAR_KIND_AI_TASK,
            true,
            "2026-05-10T09:00:00Z",
            None,
            false,
            Some("FREQ=DAILY;INTERVAL=2"),
            utc("2026-05-10T09:05:00Z"),
            None,
        );
        assert_eq!(edited.as_deref(), Some("2026-05-12T09:00:00Z"));

        // One-shot in the past (even within 15m) returns None; in the future returns start_at.
        let past_oneshot = compute_event_next_run_at(
            CALENDAR_KIND_AI_TASK,
            true,
            "2026-05-10T09:00:00Z",
            None,
            false,
            None,
            utc("2026-05-10T09:05:00Z"),
            None,
        );
        assert_eq!(past_oneshot, None);

        let future_oneshot = compute_event_next_run_at(
            CALENDAR_KIND_AI_TASK,
            true,
            "2026-05-10T09:00:10Z",
            None,
            false,
            None,
            utc("2026-05-10T09:00:00Z"),
            None,
        );
        assert_eq!(future_oneshot.as_deref(), Some("2026-05-10T09:00:10Z"));
    }

    #[test]
    fn random_window_picker_exact_and_deterministic_bounds() {
        let start = utc("2026-05-10T09:00:00Z");
        let end = utc("2026-05-10T12:00:00Z"); // 10800s

        // Exact fire time when end_at is None or equal to start_at
        for end_opt in [None, Some("2026-05-10T09:00:00Z")] {
            let exact = compute_next_run_at_with_window_in_tz(
                "2026-05-10T09:00:00Z",
                end_opt,
                false,
                None,
                utc("2026-05-10T08:00:00Z"),
                None,
                true,
                u64::MAX / 2,
                &Utc,
            );
            assert_eq!(exact, Some(start));
        }

        // Deterministic bounds: sample=0 -> start, mid -> midpoint, sample=u64::MAX -> end
        assert_eq!(pick_fire_time_in_window(start, end, 0), start);
        assert_eq!(
            pick_fire_time_in_window(start, end, 1u64 << 63),
            utc("2026-05-10T10:30:00Z")
        );
        assert_eq!(pick_fire_time_in_window(start, end, u64::MAX), end);

        // All-day AI tasks ignore end_at and stay at 09:00 local time
        let tz_msk = FixedOffset::east_opt(3 * 3600).unwrap();
        let all_day = compute_next_run_at_with_window_in_tz(
            "2026-05-10",
            Some("2026-05-12"),
            true,
            None,
            utc("2026-05-10T05:00:00Z"),
            None,
            true,
            u64::MAX,
            &tz_msk,
        );
        assert_eq!(all_day, Some(utc("2026-05-10T06:00:00Z")));
    }

    #[test]
    fn random_window_recurring_advances_from_canonical_slot_without_drift_and_cross_midnight() {
        // Daily 09:00..12:00Z: day 1 fires near end (12:00Z), day 2 re-rolls from canonical 09:00Z
        let day1 = compute_next_run_at_with_window_in_tz(
            "2026-05-10T09:00:00Z",
            Some("2026-05-10T12:00:00Z"),
            false,
            Some("FREQ=DAILY"),
            utc("2026-05-10T08:00:00Z"),
            None,
            true,
            u64::MAX,
            &Utc,
        )
        .unwrap();
        assert_eq!(day1, utc("2026-05-10T12:00:00Z"));

        let day1_iso = format_utc_rfc3339(&day1);
        let day2 = compute_next_run_at_with_window_in_tz(
            "2026-05-10T09:00:00Z",
            Some("2026-05-10T12:00:00Z"),
            false,
            Some("FREQ=DAILY"),
            day1 + ChronoDuration::seconds(1),
            Some(&day1_iso),
            false,
            0, // fresh sample at start of canonical day 2 window
            &Utc,
        )
        .unwrap();
        assert_eq!(day2, utc("2026-05-11T09:00:00Z"));

        let day2_iso = format_utc_rfc3339(&day2);
        let day3 = compute_next_run_at_with_window_in_tz(
            "2026-05-10T09:00:00Z",
            Some("2026-05-10T12:00:00Z"),
            false,
            Some("FREQ=DAILY"),
            day2 + ChronoDuration::seconds(1),
            Some(&day2_iso),
            false,
            1u64 << 63,
            &Utc,
        )
        .unwrap();
        assert_eq!(day3, utc("2026-05-12T10:30:00Z"));

        // Cross-midnight window: 23:00Z -> 02:00Z next day (window = 3h)
        let night1 = compute_next_run_at_with_window_in_tz(
            "2026-05-10T23:00:00Z",
            Some("2026-05-11T02:00:00Z"),
            false,
            Some("FREQ=DAILY"),
            utc("2026-05-10T20:00:00Z"),
            None,
            true,
            u64::MAX, // picks 2026-05-11T02:00:00Z (after midnight)
            &Utc,
        )
        .unwrap();
        assert_eq!(night1, utc("2026-05-11T02:00:00Z"));

        let night1_iso = format_utc_rfc3339(&night1);
        let night2 = compute_next_run_at_with_window_in_tz(
            "2026-05-10T23:00:00Z",
            Some("2026-05-11T02:00:00Z"),
            false,
            Some("FREQ=DAILY"),
            night1 + ChronoDuration::seconds(1),
            Some(&night1_iso),
            false,
            0, // must land on 2026-05-11T23:00:00Z (no skipped day)
            &Utc,
        )
        .unwrap();
        assert_eq!(night2, utc("2026-05-11T23:00:00Z"));
    }

    #[test]
    fn random_window_oneshot_mid_window_and_recurring_strict_now() {
        // One-shot created mid-window (10:15 inside 10:00..12:00) picks inside [10:15, 12:00]
        let low = compute_next_run_at_with_window_in_tz(
            "2026-05-10T10:00:00Z",
            Some("2026-05-10T12:00:00Z"),
            false,
            None,
            utc("2026-05-10T10:15:00Z"),
            None,
            true,
            0,
            &Utc,
        );
        assert_eq!(low, Some(utc("2026-05-10T10:15:00Z")));

        let high = compute_next_run_at_with_window_in_tz(
            "2026-05-10T10:00:00Z",
            Some("2026-05-10T12:00:00Z"),
            false,
            None,
            utc("2026-05-10T10:15:00Z"),
            None,
            true,
            u64::MAX,
            &Utc,
        );
        assert_eq!(high, Some(utc("2026-05-10T12:00:00Z")));

        // Once fired (last_run_slot set), one-shot never re-fires even if still before end_at
        let already_ran = compute_next_run_at_with_window_in_tz(
            "2026-05-10T10:00:00Z",
            Some("2026-05-10T12:00:00Z"),
            false,
            None,
            utc("2026-05-10T10:30:00Z"),
            Some("2026-05-10T10:20:00Z"),
            true,
            0,
            &Utc,
        );
        assert_eq!(already_ran, None);

        // Stale skip (allow_mid_window_oneshot=false) clears one-shot instead of re-rolling
        let stale_skip = compute_next_run_at_with_window_in_tz(
            "2026-05-10T10:00:00Z",
            Some("2026-05-10T12:00:00Z"),
            false,
            None,
            utc("2026-05-10T10:30:00Z"),
            None,
            false,
            0,
            &Utc,
        );
        assert_eq!(stale_skip, None);

        // Recurring task paused at 09:55 and resumed at 10:15 (inside 10:00..12:00) MUST NOT backfill today
        let recurring_resumed = compute_next_run_at_with_window_in_tz(
            "2026-05-01T10:00:00Z",
            Some("2026-05-01T12:00:00Z"),
            false,
            Some("FREQ=DAILY"),
            utc("2026-05-10T10:15:00Z"),
            Some("2026-05-09T11:00:00Z"),
            true,
            0,
            &Utc,
        );
        assert_eq!(recurring_resumed, Some(utc("2026-05-11T10:00:00Z")));

        // Recurring task with rrule edited at 10:05 after a 10:00 run (last_run_slot cleared) skips today
        let recurring_edited = compute_next_run_at_with_window_in_tz(
            "2026-05-10T10:00:00Z",
            Some("2026-05-10T12:00:00Z"),
            false,
            Some("FREQ=DAILY;INTERVAL=2"),
            utc("2026-05-10T10:05:00Z"),
            None,
            true,
            u64::MAX,
            &Utc,
        );
        assert_eq!(recurring_edited, Some(utc("2026-05-12T12:00:00Z")));
    }

    #[test]
    fn random_window_rejects_window_gte_recurrence_interval() {
        let daily = parse_and_validate_rrule(Some("FREQ=DAILY"), false).unwrap();
        let daily2 = parse_and_validate_rrule(Some("FREQ=DAILY;INTERVAL=2"), false).unwrap();
        let weekdays =
            parse_and_validate_rrule(Some("FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR"), false).unwrap();
        let weekly = parse_and_validate_rrule(Some("FREQ=WEEKLY"), false).unwrap();
        let daily_once = parse_and_validate_rrule(Some("FREQ=DAILY;COUNT=1"), false).unwrap();

        // Valid (< interval, or COUNT=1 which cannot overlap itself)
        assert!(validate_ai_task_window(
            "2026-05-10T09:00:00Z",
            Some("2026-05-12T09:00:00Z"),
            false,
            daily_once.as_ref(),
        )
        .is_ok());
        assert!(validate_ai_task_window(
            "2026-05-10T09:00:00Z",
            Some("2026-05-11T08:59:59Z"),
            false,
            daily.as_ref(),
        )
        .is_ok());
        assert!(validate_ai_task_window(
            "2026-05-10T09:00:00Z",
            Some("2026-05-11T21:00:00Z"),
            false,
            daily2.as_ref(),
        )
        .is_ok());
        assert!(validate_ai_task_window(
            "2026-05-10T09:00:00Z",
            Some("2026-05-16T09:00:00Z"),
            false,
            weekly.as_ref(),
        )
        .is_ok());

        // Invalid (>= interval)
        for (end_at, rule, label) in [
            ("2026-05-11T09:00:00Z", daily.as_ref(), "DAILY 24h"),
            ("2026-05-11T10:00:00Z", daily.as_ref(), "DAILY 25h"),
            ("2026-05-12T09:00:00Z", daily2.as_ref(), "DAILY;INTERVAL=2 48h"),
            ("2026-05-11T09:00:00Z", weekdays.as_ref(), "WEEKLY;BYDAY=MO..FR 24h"),
            ("2026-05-17T09:00:00Z", weekly.as_ref(), "WEEKLY 7d"),
        ] {
            let res = validate_ai_task_window("2026-05-10T09:00:00Z", Some(end_at), false, rule);
            assert!(
                matches!(res, Err(CalendarDbError::InvalidInput(_))),
                "expected InvalidInput for {label}"
            );
        }
    }
}
