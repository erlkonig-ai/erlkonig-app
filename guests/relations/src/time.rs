//! Pure-Rust UTC calendar <-> `NsTAIInterval` conversion for `relations` tie
//! validity (`parse_when` / `format_when`), matching `faculties::relations` and
//! `hifitime::Epoch` without adding `hifitime` to `RustDepKit`.

use triblespace::prelude::{inlineencodings::NsTAIInterval, Inline, TryToInline};

pub type ObservedAt = Inline<NsTAIInterval>;

const NS_PER_SEC: i128 = 1_000_000_000;
const SECS_PER_DAY: i128 = 86_400;
const NS_PER_DAY: i128 = SECS_PER_DAY * NS_PER_SEC;
/// Civil day number of `1900-01-01` relative to `1970-01-01` (Howard Hinnant's
/// `days_from_civil(1900, 1, 1) == -25_567`).
const UNIX_DAYS_1900_01_01: i128 = -25_567;

/// IERS UTC -> TAI integer leap-second transitions since 1972-01-01.
/// Each entry `(year, month, day, tai_minus_utc_secs)` takes effect at
/// `year-month-dayT00:00:00Z`.
const LEAP_SECONDS: &[(i32, u8, u8, i128)] = &[
    (1972, 1, 1, 10),
    (1972, 7, 1, 11),
    (1973, 1, 1, 12),
    (1974, 1, 1, 13),
    (1975, 1, 1, 14),
    (1976, 1, 1, 15),
    (1977, 1, 1, 16),
    (1978, 1, 1, 17),
    (1979, 1, 1, 18),
    (1980, 1, 1, 19),
    (1981, 7, 1, 20),
    (1982, 7, 1, 21),
    (1983, 7, 1, 22),
    (1985, 7, 1, 23),
    (1988, 1, 1, 24),
    (1990, 1, 1, 25),
    (1991, 1, 1, 26),
    (1992, 7, 1, 27),
    (1993, 7, 1, 28),
    (1994, 7, 1, 29),
    (1996, 1, 1, 30),
    (1997, 7, 1, 31),
    (1999, 1, 1, 32),
    (2006, 1, 1, 33),
    (2009, 1, 1, 34),
    (2012, 7, 1, 35),
    (2015, 7, 1, 36),
    (2017, 1, 1, 37),
];

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0) && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Days since `1900-01-01` for a valid Gregorian date.
fn days_since_1900(year: i32, month: u8, day: u8) -> i128 {
    let y = i128::from(year) - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i128::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i128::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let unix_days = era * 146_097 + doe - 719_468;
    unix_days - UNIX_DAYS_1900_01_01
}

/// Inverse of `days_since_1900`.
fn civil_from_days_since_1900(days: i128) -> (i32, u8, u8) {
    let z = days + UNIX_DAYS_1900_01_01 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i128 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year as i32, m as u8, d as u8)
}

/// `TAI - UTC` in integer seconds at UTC calendar midnight `(year, month, day)`.
fn tai_minus_utc_secs_for_utc_date(year: i32, month: u8, day: u8) -> i128 {
    let target = (year, month, day);
    let mut offset = 0i128;
    for &(ly, lm, ld, secs) in LEAP_SECONDS {
        if target >= (ly, lm, ld) {
            offset = secs;
        } else {
            break;
        }
    }
    offset
}

fn is_leap_second_day(year: i32, month: u8, day: u8) -> bool {
    let next = civil_from_days_since_1900(days_since_1900(year, month, day) + 1);
    // `1972-01-01` initialized UTC-TAI at +10s; it was not preceded by a single
    // 23:59:60 leap second. Every subsequent transition added one leap second.
    LEAP_SECONDS
        .iter()
        .skip(1)
        .any(|&(ly, lm, ld, _)| (ly, lm, ld) == next)
}

fn utc_to_tai_ns(
    year: i32,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
    raw: &str,
) -> Result<i128, String> {
    if !(1..=12).contains(&month) {
        return Err(format!("invalid date {raw:?}"));
    }
    let dim = days_in_month(year, month);
    if day == 0 || day > dim || hour > 23 || minute > 59 {
        return Err(format!("invalid date {raw:?}"));
    }
    if second > 59 {
        if !(second == 60 && hour == 23 && minute == 59 && is_leap_second_day(year, month, day)) {
            return Err(format!("invalid date {raw:?}"));
        }
    }
    let days = days_since_1900(year, month, day);
    let offset = tai_minus_utc_secs_for_utc_date(year, month, day);
    let secs = days * SECS_PER_DAY
        + i128::from(hour) * 3600
        + i128::from(minute) * 60
        + i128::from(second)
        + offset;
    Ok(secs * NS_PER_SEC)
}

fn tai_ns_to_gregorian_utc(tai_ns: i128) -> (i32, u8, u8, u8, u8, u8, u32) {
    let mut offset = 0i128;
    for (idx, &(ly, lm, ld, secs)) in LEAP_SECONDS.iter().enumerate() {
        let midnight_tai_ns = (days_since_1900(ly, lm, ld) * SECS_PER_DAY + secs) * NS_PER_SEC;
        if tai_ns >= midnight_tai_ns {
            offset = secs;
        } else {
            // Check whether `tai_ns` falls inside the leap second immediately
            // before this transition (transitions after 1972-01-01).
            if idx > 0 && tai_ns >= midnight_tai_ns - NS_PER_SEC {
                let (py, pm, pd) = civil_from_days_since_1900(days_since_1900(ly, lm, ld) - 1);
                let nanos = (tai_ns - (midnight_tai_ns - NS_PER_SEC)) as u32;
                return (py, pm, pd, 23, 59, 60, nanos);
            }
            break;
        }
    }
    let utc_ns = tai_ns - offset * NS_PER_SEC;
    let days = utc_ns.div_euclid(NS_PER_DAY);
    let rem_ns = utc_ns.rem_euclid(NS_PER_DAY);
    let (year, month, day) = civil_from_days_since_1900(days);
    let secs = (rem_ns / NS_PER_SEC) as u32;
    let nanos = (rem_ns % NS_PER_SEC) as u32;
    let hour = (secs / 3600) as u8;
    let minute = ((secs % 3600) / 60) as u8;
    let second = (secs % 60) as u8;
    (year, month, day, hour, minute, second, nanos)
}

fn period_start(year: i32, month: u8, day: u8, raw: &str) -> Result<i128, String> {
    utc_to_tai_ns(year, month, day, 0, 0, 0, raw)
}

fn next_midnight_of(year: i32, month: u8, day: u8, raw: &str) -> Result<i128, String> {
    let (ny, nm, nd) = civil_from_days_since_1900(days_since_1900(year, month, day) + 1);
    utc_to_tai_ns(ny, nm, nd, 0, 0, 0, raw)
}

fn parse_instant(raw: &str) -> Result<i128, String> {
    let text = raw.trim().trim_end_matches('Z').replacen(' ', "T", 1);
    let invalid = || format!("invalid time {raw:?}; expected YYYY-MM-DDTHH:MM[:SS] in UTC");
    let (date, time) = text.split_once('T').ok_or_else(invalid)?;
    let date: Vec<&str> = date.split('-').collect();
    let time: Vec<&str> = time.split(':').collect();
    if date.len() != 3 || !(2..=3).contains(&time.len()) {
        return Err(invalid());
    }
    let number = |s: &str| s.parse::<u32>().map_err(|_| invalid());
    let year = date[0].parse::<i32>().map_err(|_| invalid())?;
    let month = number(date[1])?;
    let day = number(date[2])?;
    let hour = number(time[0])?;
    let minute = number(time[1])?;
    let second = time.get(2).map(|s| number(s)).transpose()?.unwrap_or(0);
    if month > 12 || day > 31 || hour > 23 || minute > 59 || second > 60 {
        return Err(invalid());
    }
    utc_to_tai_ns(
        year,
        month as u8,
        day as u8,
        hour as u8,
        minute as u8,
        second as u8,
        raw,
    )
    .map_err(|_| invalid())
}

fn parse_care_time(raw: &str) -> Result<(i128, i128), String> {
    let (from, to) = match raw.split_once("..") {
        Some((from, to)) => (parse_instant(from)?, parse_instant(to)?),
        None => {
            let at = parse_instant(raw)?;
            (at, at)
        }
    };
    if to < from {
        return Err(format!("time interval {raw:?} ends before it starts"));
    }
    Ok((from, to))
}

fn parse_period(raw: &str) -> Result<(i128, i128), String> {
    let text = raw.trim();
    let invalid = || {
        format!(
            "invalid time {raw:?}; expected YYYY, YYYY-MM, YYYY-MM-DD or YYYY-MM-DDTHH:MM[:SS] (UTC)"
        )
    };
    if text.contains('T') || text.contains(' ') {
        return parse_care_time(text).map_err(|_| invalid());
    }
    let parts: Vec<&str> = text.split('-').collect();
    let number = |value: &str| value.parse::<u32>().map_err(|_| invalid());
    let year = parts
        .first()
        .ok_or_else(invalid)?
        .parse::<i32>()
        .map_err(|_| invalid())?;
    match parts.as_slice() {
        [_] => {
            let next_year = year.checked_add(1).ok_or_else(invalid)?;
            Ok((
                period_start(year, 1, 1, raw)?,
                period_start(next_year, 1, 1, raw)? - 1,
            ))
        }
        [_, month] => {
            let month = number(month)?;
            if !(1..=12).contains(&month) {
                return Err(invalid());
            }
            let (next_year, next_month) = if month == 12 {
                (year.checked_add(1).ok_or_else(invalid)?, 1)
            } else {
                (year, month + 1)
            };
            Ok((
                period_start(year, month as u8, 1, raw)?,
                period_start(next_year, next_month as u8, 1, raw)? - 1,
            ))
        }
        [_, month, day] => {
            let month = number(month)?;
            let day = number(day)?;
            if month > 12 || day > 31 {
                return Err(format!("invalid date {raw:?}"));
            }
            let start = period_start(year, month as u8, day as u8, raw)?;
            let end = next_midnight_of(year, month as u8, day as u8, raw)? - 1;
            Ok((start, end))
        }
        _ => Err(invalid()),
    }
}

pub fn parse_when(raw: &str) -> Result<ObservedAt, String> {
    let (from, to) = match raw.split_once("..") {
        Some((from, to)) => (parse_period(from)?.0, parse_period(to)?.1),
        None => parse_period(raw)?,
    };
    if to < from {
        return Err(format!("time {raw:?} ends before it starts"));
    }
    (from, to)
        .try_to_inline()
        .map_err(|error| format!("encode time {raw:?}: {error:?}"))
}

fn format_instant(tai_ns: i128) -> String {
    let (y, mo, d, h, mi, s, _) = tai_ns_to_gregorian_utc(tai_ns);
    if s == 0 {
        format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}Z")
    } else {
        format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
    }
}

pub fn format_when(value: ObservedAt) -> String {
    let Ok((from, to)) = value.try_from_inline::<(i128, i128)>() else {
        return "?".to_owned();
    };
    let (year, month, day, hour, minute, second, nanos) = tai_ns_to_gregorian_utc(from);
    if (hour, minute, second, nanos) == (0, 0, 0, 0) {
        let whole = |next: Result<i128, String>| next.map(|next| next - 1 == to).unwrap_or(false);
        if month == 1
            && day == 1
            && year
                .checked_add(1)
                .is_some_and(|ny| whole(period_start(ny, 1, 1, "")))
        {
            return format!("{year:04}");
        }
        let next_month_res = if month == 12 {
            year.checked_add(1).map(|ny| (ny, 1u8))
        } else {
            Some((year, month + 1))
        };
        if day == 1
            && next_month_res.is_some_and(|(ny, nm)| whole(period_start(ny, nm, 1, "")))
        {
            return format!("{year:04}-{month:02}");
        }
        if whole(next_midnight_of(year, month, day, "")) {
            return format!("{year:04}-{month:02}-{day:02}");
        }
    }
    if from == to {
        format_instant(from)
    } else {
        format!("{}..{}", format_instant(from), format_instant(to))
    }
}
