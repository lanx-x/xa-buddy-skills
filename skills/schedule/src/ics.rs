use std::collections::{HashMap, HashSet};

use chrono::{
    DateTime, Datelike, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc, Weekday,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IcsEvent {
    pub uid: String,
    pub summary: String,
    pub location: String,
    pub start_date: NaiveDate,
    pub start_time: Option<NaiveTime>,
    pub end_time: Option<NaiveTime>,
    pub rrule_freq: Option<String>,
    pub rrule_byday: Vec<Weekday>,
    #[serde(default = "default_interval")]
    pub rrule_interval: u32,
    #[serde(default)]
    pub rrule_until: Option<NaiveDate>,
    #[serde(default)]
    pub rrule_count: Option<u32>,
    #[serde(default)]
    pub exdates: Vec<NaiveDate>,
    #[serde(default)]
    pub recurrence_id: Option<NaiveDate>,
    #[serde(default)]
    pub cancelled: bool,
}

fn default_interval() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleOccurrence {
    pub id: String,
    pub title: String,
    pub source: String,
    pub date: String,
    pub start_time: String,
    pub end_time: Option<String>,
    pub location: String,
    pub all_day: bool,
}

/// Unfolds RFC 5545 folded lines (`CRLF + space/tab`) and parses `VEVENT` blocks,
/// preserving `UNTIL`, `COUNT`, `INTERVAL`, `EXDATE`, `STATUS:CANCELLED`, and `RECURRENCE-ID`.
pub fn parse_ics(content: &str) -> Vec<IcsEvent> {
    let unfolded = unfold_lines(content);
    let mut events = Vec::new();
    let mut in_event = false;
    let mut uid = String::new();
    let mut summary = String::new();
    let mut location = String::new();
    let mut dtstart: Option<(NaiveDate, Option<NaiveTime>)> = None;
    let mut dtend: Option<Option<NaiveTime>> = None;
    let mut rrule_freq: Option<String> = None;
    let mut rrule_byday: Vec<Weekday> = Vec::new();
    let mut rrule_interval: u32 = 1;
    let mut rrule_until: Option<NaiveDate> = None;
    let mut rrule_count: Option<u32> = None;
    let mut exdates: Vec<NaiveDate> = Vec::new();
    let mut recurrence_id: Option<NaiveDate> = None;
    let mut cancelled = false;

    for line in unfolded {
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case("BEGIN:VEVENT") {
            in_event = true;
            uid.clear();
            summary.clear();
            location.clear();
            dtstart = None;
            dtend = None;
            rrule_freq = None;
            rrule_byday.clear();
            rrule_interval = 1;
            rrule_until = None;
            rrule_count = None;
            exdates.clear();
            recurrence_id = None;
            cancelled = false;
            continue;
        }
        if trimmed.eq_ignore_ascii_case("END:VEVENT") {
            if in_event {
                let effective_start = dtstart.or_else(|| recurrence_id.map(|d| (d, None)));
                if let Some((start_date, start_time)) = effective_start {
                    if !summary.is_empty() || cancelled {
                        events.push(IcsEvent {
                            uid: if uid.is_empty() {
                                format!("ics-{}-{}", start_date, summary)
                            } else {
                                uid.clone()
                            },
                            summary: unescape_ics(&summary),
                            location: unescape_ics(&location),
                            start_date,
                            start_time,
                            end_time: dtend.flatten(),
                            rrule_freq: rrule_freq.clone(),
                            rrule_byday: rrule_byday.clone(),
                            rrule_interval: rrule_interval.max(1),
                            rrule_until,
                            rrule_count,
                            exdates: exdates.clone(),
                            recurrence_id,
                            cancelled,
                        });
                    }
                }
            }
            in_event = false;
            continue;
        }
        if !in_event {
            continue;
        }
        let Some((key_part, val_part)) = trimmed.split_once(':') else {
            continue;
        };
        let prop_name = key_part.split(';').next().unwrap_or("").to_ascii_uppercase();
        match prop_name.as_str() {
            "UID" => uid = val_part.trim().to_string(),
            "SUMMARY" => summary = val_part.trim().to_string(),
            "LOCATION" => location = val_part.trim().to_string(),
            "STATUS" => {
                if val_part.trim().eq_ignore_ascii_case("CANCELLED") {
                    cancelled = true;
                }
            }
            "DTSTART" => {
                dtstart = parse_ics_datetime(val_part.trim());
            }
            "DTEND" => {
                dtend = parse_ics_datetime(val_part.trim()).map(|(_, t)| t);
            }
            "RECURRENCE-ID" => {
                recurrence_id = parse_ics_datetime(val_part.trim()).map(|(d, _)| d);
            }
            "EXDATE" => {
                for token in val_part.split(',') {
                    if let Some((d, _)) = parse_ics_datetime(token.trim()) {
                        exdates.push(d);
                    }
                }
            }
            "RRULE" => {
                for kv in val_part.split(';') {
                    if let Some((k, v)) = kv.split_once('=') {
                        match k.to_ascii_uppercase().as_str() {
                            "FREQ" => rrule_freq = Some(v.trim().to_ascii_uppercase()),
                            "INTERVAL" => {
                                if let Ok(n) = v.trim().parse::<u32>() {
                                    rrule_interval = n.max(1);
                                }
                            }
                            "UNTIL" => {
                                rrule_until = parse_ics_datetime(v.trim()).map(|(d, _)| d);
                            }
                            "COUNT" => {
                                if let Ok(n) = v.trim().parse::<u32>() {
                                    rrule_count = Some(n);
                                }
                            }
                            "BYDAY" => {
                                for code in v.split(',') {
                                    if let Some(wd) = parse_ics_weekday(code.trim()) {
                                        rrule_byday.push(wd);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }

    events
}

/// Expands parsed ICS events that occur on `target_date`, respecting `UNTIL`, `COUNT`,
/// `EXDATE`, `STATUS:CANCELLED`, and `RECURRENCE-ID` overrides.
pub fn occurrences_for_date(
    events: &[IcsEvent],
    target_date: NaiveDate,
    source_name: &str,
) -> Vec<ScheduleOccurrence> {
    // Track original dates overridden (rescheduled or cancelled) by RECURRENCE-ID VEVENTs.
    let mut overridden_dates: HashMap<&str, HashSet<NaiveDate>> = HashMap::new();
    for ev in events {
        if let Some(orig_date) = ev.recurrence_id {
            overridden_dates
                .entry(ev.uid.as_str())
                .or_default()
                .insert(orig_date);
        }
    }

    let mut out = Vec::new();
    for ev in events {
        if ev.cancelled || ev.summary.is_empty() {
            continue;
        }
        // If this is a master event and target_date was overridden/cancelled by a RECURRENCE-ID
        // VEVENT with the same UID, skip the master expansion on target_date.
        if ev.recurrence_id.is_none() {
            if let Some(dates) = overridden_dates.get(ev.uid.as_str()) {
                if dates.contains(&target_date) {
                    continue;
                }
            }
        }
        if !occurs_on(ev, target_date) {
            continue;
        }
        let all_day = ev.start_time.is_none();
        let start_str = ev
            .start_time
            .map(|t| t.format("%H:%M").to_string())
            .unwrap_or_else(|| "00:00".to_string());
        let end_str = ev.end_time.map(|t| t.format("%H:%M").to_string());
        out.push(ScheduleOccurrence {
            id: format!("ics:{}:{}", ev.uid, target_date),
            title: ev.summary.clone(),
            source: source_name.to_string(),
            date: target_date.format("%Y-%m-%d").to_string(),
            start_time: start_str,
            end_time: end_str,
            location: ev.location.clone(),
            all_day,
        });
    }
    out
}

fn occurs_on(ev: &IcsEvent, target: NaiveDate) -> bool {
    if target < ev.start_date {
        return false;
    }
    if ev.exdates.contains(&target) {
        return false;
    }
    // Single / override event without RRULE
    let Some(freq) = ev.rrule_freq.as_deref() else {
        return target == ev.start_date;
    };

    if let Some(until) = ev.rrule_until {
        if target > until {
            return false;
        }
    }
    if ev.rrule_count == Some(0) {
        return false;
    }

    let interval = ev.rrule_interval.max(1) as i64;
    let days_diff = target.signed_duration_since(ev.start_date).num_days();

    match freq {
        "DAILY" => {
            if days_diff % interval != 0 {
                return false;
            }
            if let Some(count) = ev.rrule_count {
                let occ_index = (days_diff / interval) + 1;
                if occ_index > count as i64 {
                    return false;
                }
            }
            true
        }
        "WEEKLY" => {
            // Compute week offset relative to the Monday of start_date's week
            let start_mon = ev.start_date
                - chrono::Duration::days(ev.start_date.weekday().num_days_from_monday() as i64);
            let target_mon =
                target - chrono::Duration::days(target.weekday().num_days_from_monday() as i64);
            let weeks_diff = target_mon.signed_duration_since(start_mon).num_days() / 7;
            if weeks_diff < 0 || weeks_diff % interval != 0 {
                return false;
            }
            let byday_matches = if ev.rrule_byday.is_empty() {
                ev.start_date.weekday() == target.weekday()
            } else {
                ev.rrule_byday.contains(&target.weekday())
            };
            if !byday_matches {
                return false;
            }
            if let Some(count) = ev.rrule_count {
                // Count occurrences from start_date up to target inclusive
                let mut seen: u32 = 0;
                let mut d = ev.start_date;
                while d <= target {
                    let d_mon =
                        d - chrono::Duration::days(d.weekday().num_days_from_monday() as i64);
                    let w = d_mon.signed_duration_since(start_mon).num_days() / 7;
                    let wd_ok = if ev.rrule_byday.is_empty() {
                        ev.start_date.weekday() == d.weekday()
                    } else {
                        ev.rrule_byday.contains(&d.weekday())
                    };
                    if w >= 0 && w % interval == 0 && wd_ok {
                        seen += 1;
                        if d == target {
                            return seen <= count;
                        }
                        if seen >= count {
                            return false;
                        }
                    }
                    let Some(next_d) = d.succ_opt() else {
                        break;
                    };
                    d = next_d;
                }
                return false;
            }
            true
        }
        "MONTHLY" => {
            if target.day() != ev.start_date.day() {
                return false;
            }
            let months_diff =
                (target.year() - ev.start_date.year()) * 12 + (target.month() as i32 - ev.start_date.month() as i32);
            if months_diff < 0 || (months_diff as i64) % interval != 0 {
                return false;
            }
            if let Some(count) = ev.rrule_count {
                let occ_index = (months_diff as i64 / interval) + 1;
                if occ_index > count as i64 {
                    return false;
                }
            }
            true
        }
        "YEARLY" => {
            if target.month() != ev.start_date.month() || target.day() != ev.start_date.day() {
                return false;
            }
            let years_diff = (target.year() - ev.start_date.year()) as i64;
            if years_diff < 0 || years_diff % interval != 0 {
                return false;
            }
            if let Some(count) = ev.rrule_count {
                let occ_index = (years_diff / interval) + 1;
                if occ_index > count as i64 {
                    return false;
                }
            }
            true
        }
        _ => target == ev.start_date,
    }
}

fn unfold_lines(content: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw in content.replace("\r\n", "\n").split('\n') {
        if let Some(rest) = raw.strip_prefix(' ').or_else(|| raw.strip_prefix('\t')) {
            if let Some(last) = lines.last_mut() {
                last.push_str(rest);
                continue;
            }
        }
        lines.push(raw.to_string());
    }
    lines
}

fn parse_ics_datetime(val: &str) -> Option<(NaiveDate, Option<NaiveTime>)> {
    if val.len() == 8 {
        let d = NaiveDate::parse_from_str(val, "%Y%m%d").ok()?;
        return Some((d, None));
    }
    if let Some(stripped) = val.strip_suffix('Z') {
        let ndt = NaiveDateTime::parse_from_str(stripped, "%Y%m%dT%H%M%S").ok()?;
        let utc_dt: DateTime<Utc> = Utc.from_utc_datetime(&ndt);
        let local_dt = utc_dt.with_timezone(&Local);
        return Some((local_dt.date_naive(), Some(local_dt.time())));
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(val, "%Y%m%dT%H%M%S") {
        return Some((ndt.date(), Some(ndt.time())));
    }
    None
}

fn parse_ics_weekday(code: &str) -> Option<Weekday> {
    let tail = if code.len() >= 2 {
        &code[code.len() - 2..]
    } else {
        code
    };
    match tail.to_ascii_uppercase().as_str() {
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

fn unescape_ics(s: &str) -> String {
    s.replace("\\n", " ")
        .replace("\\,", ",")
        .replace("\\;", ";")
        .replace("\\\\", "\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ics_single_and_weekly_recurring_events() {
        let sample = "\
BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
BEGIN:VEVENT\r\n\
UID:ev-1\r\n\
SUMMARY:高等数学\r\n\
LOCATION:教三 201\r\n\
DTSTART:20261201T083000\r\n\
DTEND:20261201T100500\r\n\
RRULE:FREQ=WEEKLY;BYDAY=TU,TH\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

        let parsed = parse_ics(sample);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].summary, "高等数学");
        assert_eq!(parsed[0].location, "教三 201");

        // 2026-12-03 is Thursday -> should match BYDAY=TU,TH
        let thu = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        let occ = occurrences_for_date(&parsed, thu, "school");
        assert_eq!(occ.len(), 1);
        assert_eq!(occ[0].start_time, "08:30");

        // 2026-12-04 is Friday -> should not match
        let fri = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        assert!(occurrences_for_date(&parsed, fri, "school").is_empty());
    }

    #[test]
    fn respects_until_count_exdate_cancelled_and_recurrence_id() {
        let sample = "\
BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
BEGIN:VEVENT\r\n\
UID:stopped-series\r\n\
SUMMARY:旧周会\r\n\
DTSTART:20261102T100000\r\n\
RRULE:FREQ=WEEKLY;UNTIL=20261116T235959Z\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:counted-series\r\n\
SUMMARY:三次打卡\r\n\
DTSTART:20261201T090000\r\n\
RRULE:FREQ=DAILY;COUNT=3\r\n\
EXDATE;TZID=Asia/Shanghai:20261202T090000\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:moved-series\r\n\
SUMMARY:晨会\r\n\
DTSTART:20261201T090000\r\n\
RRULE:FREQ=DAILY\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:moved-series\r\n\
RECURRENCE-ID:20261208T090000\r\n\
STATUS:CANCELLED\r\n\
SUMMARY:晨会\r\n\
DTSTART:20261208T090000\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

        let parsed = parse_ics(sample);

        // stopped-series: 2026-11-16 occurs, 2026-11-23 is after UNTIL -> empty
        assert_eq!(
            occurrences_for_date(&parsed, NaiveDate::from_ymd_opt(2026, 11, 16).unwrap(), "cal").len(),
            1
        );
        assert!(
            occurrences_for_date(&parsed, NaiveDate::from_ymd_opt(2026, 11, 23).unwrap(), "cal")
                .is_empty()
        );

        // counted-series: Dec 1 occurs, Dec 2 excluded by EXDATE, Dec 3 occurs, Dec 4 > COUNT=3
        let titles_on = |y, m, d| -> Vec<String> {
            occurrences_for_date(&parsed, NaiveDate::from_ymd_opt(y, m, d).unwrap(), "cal")
                .into_iter()
                .map(|o| o.title)
                .collect()
        };
        assert!(titles_on(2026, 12, 1).contains(&"三次打卡".to_string()));
        assert!(!titles_on(2026, 12, 2).contains(&"三次打卡".to_string()));
        assert!(titles_on(2026, 12, 3).contains(&"三次打卡".to_string()));
        assert!(!titles_on(2026, 12, 4).contains(&"三次打卡".to_string()));

        // moved-series: Dec 8 cancelled via RECURRENCE-ID + STATUS:CANCELLED; Dec 9 still active
        assert!(!titles_on(2026, 12, 8).contains(&"晨会".to_string()));
        assert!(titles_on(2026, 12, 9).contains(&"晨会".to_string()));
    }
}
