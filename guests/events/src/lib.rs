//! Pure-pile Events (Planner) faculty tools (`events_add`, `events_show`,
//! `events_note`, `events_cancel`, `events_resolve`) as a native Rust guest.
//!
//! Leaves `events_list`, `events_next` (RRULE expansion with IANA TZID), and
//! `events_ingest` (iCalendar `.ics` parser + IANA TZID) on built-in Rust.
//!
//! Compiles `faculties/src/schemas/planner.rs` directly via `#[path]` (zero
//! mirrored `unsafe as` pins, zero new `RustDepKit` crates) and preserves
//! exact open-world TribleSpace projections, lineage-wide cancellation and
//! note aggregation, pure-Rust ISO-8601/RFC-3339 UTC parsing and IERS
//! leap-second `TAI <-> Unix` conversion, tolerant partial-cover reads/writes,
//! and byte-for-byte presentation parity with hosted `faculties::events::mcp::Events`.

use std::collections::{BTreeSet, HashSet};
use std::fmt::Write as _;

use anybytes::View;
use erlkonig_guest::{Host, HostTexts};
use triblespace::core::blob::IntoBlob;
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{entity, exists, find, pattern};
use triblespace::prelude::{
    blobencodings::UTF8String,
    inlineencodings::{Handle, NsTAIInterval, U256BE},
    Fragment, Inline, TryFromInline, TryToInline,
};

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/planner.rs"]
mod planner_schema;

use planner_schema::{
    cancellation, event, note, DEFAULT_SCOPE_ID as PLANNER_SCOPE_ID, KIND_CANCELLATION_ID,
    KIND_EVENT_ID, KIND_NOTE_ID,
};

type TextHandle = Inline<Handle<UTF8String>>;
type IntervalValue = Inline<NsTAIInterval>;
type SequenceValue = Inline<U256BE>;

const STATUS_CONFIRMED: &str = "CONFIRMED";
const STATUS_TENTATIVE: &str = "TENTATIVE";
const STATUS_CANCELLED: &str = "CANCELLED";
const TRANSP_OPAQUE: &str = "OPAQUE";
const TRANSP_TRANSPARENT: &str = "TRANSPARENT";

const NANOS_PER_SECOND: i128 = 1_000_000_000;
const SECS_PER_DAY: i128 = 86_400;
const UNIX_DAYS_1900_01_01: i128 = -25_567;

/// IERS UTC -> TAI integer leap-second transitions since 1972-01-01.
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

erlkonig_guest::export_faculty! {
    "erlkonig_events_add" => add,
    "erlkonig_events_show" => show,
    "erlkonig_events_note" => add_note,
    "erlkonig_events_cancel" => cancel,
    "erlkonig_events_resolve" => resolve,
}

// ---------------------------------------------------------------------------
// Calendar / TAI <-> UTC helpers
// ---------------------------------------------------------------------------

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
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

fn days_from_civil_unix(year: i32, month: u8, day: u8) -> i128 {
    let y = i128::from(year) - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i128::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i128::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_unix_days(unix_days: i128) -> (i32, u8, u8) {
    let z = unix_days + 719_468;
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

fn days_since_1900(year: i32, month: u8, day: u8) -> i128 {
    days_from_civil_unix(year, month, day) - UNIX_DAYS_1900_01_01
}

/// Convert Unix `(seconds, subsec_nanos)` to TAI nanoseconds since 1900-01-01T00:00:00 TAI,
/// matching `hifitime::Epoch::from_unix_seconds`.
fn unix_to_tai_ns(unix_secs: i128, subsec_nanos: u32) -> i128 {
    let mut offset = 0i128;
    for &(ly, lm, ld, secs) in LEAP_SECONDS {
        let trans_unix = days_from_civil_unix(ly, lm, ld) * SECS_PER_DAY;
        if unix_secs >= trans_unix {
            offset = secs;
        } else {
            break;
        }
    }
    (unix_secs - UNIX_DAYS_1900_01_01 * SECS_PER_DAY + offset) * NANOS_PER_SECOND
        + i128::from(subsec_nanos)
}

/// Convert TAI nanoseconds since 1900-01-01T00:00:00 TAI to UTC `(unix_secs, subsec_nanos)`,
/// matching `hifitime` 4.x's `to_unix_seconds()` + `epoch_to_chrono_utc`.
fn tai_ns_to_utc(tai_ns: i128) -> (i128, u32) {
    let mut offset = 0i128;
    for &(ly, lm, ld, secs) in LEAP_SECONDS {
        let transition_tai_ns = days_since_1900(ly, lm, ld) * SECS_PER_DAY * NANOS_PER_SECOND;
        if tai_ns >= transition_tai_ns {
            offset = secs;
        } else {
            break;
        }
    }
    let utc_ns_1900 = tai_ns - offset * NANOS_PER_SECOND;
    let unix_secs = utc_ns_1900.div_euclid(NANOS_PER_SECOND) + UNIX_DAYS_1900_01_01 * SECS_PER_DAY;
    let nanos = utc_ns_1900.rem_euclid(NANOS_PER_SECOND) as u32;
    (unix_secs, nanos)
}

fn utc_components(unix_secs: i128) -> (i32, u8, u8, u32, u32, u32) {
    let days = unix_secs.div_euclid(SECS_PER_DAY);
    let rem = unix_secs.rem_euclid(SECS_PER_DAY) as u32;
    let (y, m, d) = civil_from_unix_days(days);
    let h = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;
    (y, m, d, h, min, sec)
}

fn fmt_interval(interval: IntervalValue) -> Result<String, String> {
    let (start_tai, end_tai): (i128, i128) = interval
        .try_from_inline()
        .map_err(|error| format!("decode event time: {error:?}"))?;
    let (s_unix, s_nanos) = tai_ns_to_utc(start_tai);
    let (e_unix, e_nanos) = tai_ns_to_utc(end_tai);
    let (sy, sm, sd, sh, smin, ssec) = utc_components(s_unix);
    let (ey, em, ed, eh, emin, _esec) = utc_components(e_unix);
    let diff_secs = ((e_unix * NANOS_PER_SECOND + i128::from(e_nanos))
        - (s_unix * NANOS_PER_SECOND + i128::from(s_nanos)))
        / NANOS_PER_SECOND;
    if s_unix == e_unix && s_nanos == e_nanos {
        Ok(format!("{sy:04}-{sm:02}-{sd:02} {sh:02}:{smin:02} UTC"))
    } else if diff_secs == SECS_PER_DAY && sh == 0 && smin == 0 && ssec == 0 {
        Ok(format!("{sy:04}-{sm:02}-{sd:02} (all day)"))
    } else {
        Ok(format!(
            "{sy:04}-{sm:02}-{sd:02} {sh:02}:{smin:02} → {ey:04}-{em:02}-{ed:02} {eh:02}:{emin:02} UTC"
        ))
    }
}

fn fmt_note_time(created_at: IntervalValue) -> Result<String, String> {
    let (lower, _): (i128, i128) = created_at
        .try_from_inline()
        .map_err(|error| format!("decode note creation time: {error:?}"))?;
    let (unix_secs, _) = tai_ns_to_utc(lower);
    let (y, m, d, h, min, _) = utc_components(unix_secs);
    Ok(format!("{y:04}-{m:02}-{d:02} {h:02}:{min:02} UTC"))
}

// ---------------------------------------------------------------------------
// Pure-Rust ISO-8601 / RFC-3339 parser matching `faculties::events::parse_iso8601`
// ---------------------------------------------------------------------------

fn parse_digits(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || !bytes.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse::<u32>().ok()
}

fn parse_date_ymd(s: &str) -> Option<(i32, u8, u8)> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y = parse_digits(&b[0..4])? as i32;
    let m = parse_digits(&b[5..7])? as u8;
    let d = parse_digits(&b[8..10])? as u8;
    if !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
        return None;
    }
    Some((y, m, d))
}

fn is_date_only(input: &str) -> bool {
    parse_date_ymd(input.trim()).is_some()
}

fn parse_iso8601(input: &str) -> Result<(i128, u32), String> {
    let trimmed = input.trim();
    if let Some((y, m, d)) = parse_date_ymd(trimmed) {
        return Ok((days_from_civil_unix(y, m, d) * SECS_PER_DAY, 0));
    }
    let b = trimmed.as_bytes();
    if b.len() >= 16 && matches!(b[10], b'T' | b't' | b' ') {
        if let Some((y, m, d)) = parse_date_ymd(&trimmed[..10]) {
            let rest = &trimmed[11..];
            // `%Y-%m-%dT%H:%M` (only uppercase 'T' matches NaiveDateTime::parse_from_str)
            if b[10] == b'T' && rest.len() == 5 && rest.as_bytes()[2] == b':' {
                if let (Some(h), Some(min)) = (
                    parse_digits(&rest.as_bytes()[0..2]),
                    parse_digits(&rest.as_bytes()[3..5]),
                ) {
                    if h <= 23 && min <= 59 {
                        let secs = days_from_civil_unix(y, m, d) * SECS_PER_DAY
                            + i128::from(h) * 3_600
                            + i128::from(min) * 60;
                        return Ok((secs, 0));
                    }
                }
            }
            // `%Y-%m-%dT%H:%M:%S` or RFC 3339 (`HH:MM:SS[.frac](Z|z|+HH:MM|-HH:MM)`)
            let rb = rest.as_bytes();
            if rb.len() >= 8 && rb[2] == b':' && rb[5] == b':' {
                if let (Some(h), Some(min), Some(sec)) = (
                    parse_digits(&rb[0..2]),
                    parse_digits(&rb[3..5]),
                    parse_digits(&rb[6..8]),
                ) {
                    if h <= 23 && min <= 59 && sec <= 59 {
                        let base_secs = days_from_civil_unix(y, m, d) * SECS_PER_DAY
                            + i128::from(h) * 3_600
                            + i128::from(min) * 60
                            + i128::from(sec);
                        let tail = &rest[8..];
                        if tail.is_empty() && b[10] == b'T' {
                            return Ok((base_secs, 0));
                        }
                        if !tail.is_empty() {
                            // Optional fractional seconds (RFC 3339 requires timezone after)
                            let (nanos, tz_part) = if let Some(after_dot) = tail.strip_prefix('.') {
                                let frac_len = after_dot
                                    .bytes()
                                    .take_while(|c| c.is_ascii_digit())
                                    .count();
                                if frac_len == 0 {
                                    return Err(format!(
                                        "could not parse '{trimmed}' as an ISO 8601 date, local datetime, or RFC 3339 datetime"
                                    ));
                                }
                                let frac_str = &after_dot[..frac_len];
                                let mut nanos = 0u32;
                                let mut scale = 100_000_000u32;
                                for ch in frac_str.bytes().take(9) {
                                    nanos += u32::from(ch - b'0') * scale;
                                    scale /= 10;
                                }
                                (nanos, &after_dot[frac_len..])
                            } else {
                                (0u32, tail)
                            };
                            if tz_part == "Z" || tz_part == "z" {
                                return Ok((base_secs, nanos));
                            }
                            let tb = tz_part.as_bytes();
                            if tb.len() == 6
                                && matches!(tb[0], b'+' | b'-')
                                && tb[3] == b':'
                            {
                                if let (Some(oh), Some(om)) =
                                    (parse_digits(&tb[1..3]), parse_digits(&tb[4..6]))
                                {
                                    if oh <= 23 && om <= 59 {
                                        let off = i128::from(oh) * 3_600 + i128::from(om) * 60;
                                        let utc_secs = if tb[0] == b'+' {
                                            base_secs - off
                                        } else {
                                            base_secs + off
                                        };
                                        return Ok((utc_secs, nanos));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Err(format!(
        "could not parse '{trimmed}' as an ISO 8601 date, local datetime, or RFC 3339 datetime"
    ))
}

// ---------------------------------------------------------------------------
// Open-world Events projections & fragment builders
// ---------------------------------------------------------------------------

fn text_handle(value: &str) -> TextHandle {
    value.to_owned().to_blob().get_handle()
}

fn validate_label(field: &str, value: &str) -> Result<(), String> {
    if value.as_bytes().contains(&0) {
        return Err(format!("{field} contains a NUL byte"));
    }
    Ok(())
}

fn validate_interval(field: &str, interval: IntervalValue) -> Result<(), String> {
    let (start, end): (i128, i128) = interval
        .try_from_inline()
        .map_err(|error| format!("decode {field}: {error:?}"))?;
    if end < start {
        return Err(format!("{field} ends before it starts"));
    }
    Ok(())
}

fn validate_point(field: &str, interval: IntervalValue) -> Result<(), String> {
    let (start, end): (i128, i128) = interval
        .try_from_inline()
        .map_err(|error| format!("decode {field}: {error:?}"))?;
    if start != end {
        return Err(format!("{field} must be a point interval"));
    }
    Ok(())
}

fn validate_selector(value: &str) -> Result<(), String> {
    let value = value.trim();
    if value.is_empty() || value.len() > 32 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(
            "event selector must be a nonempty hexadecimal ID or prefix, at most 32 characters"
                .to_owned(),
        );
    }
    Ok(())
}

fn resolve_id_prefix<I>(input: &str, candidates: I) -> Result<Id, String>
where
    I: IntoIterator<Item = Id>,
{
    let trimmed = input.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err("empty id".to_owned());
    }
    if trimmed.len() == 32 {
        return Id::from_hex(&trimmed).ok_or_else(|| format!("invalid id '{trimmed}'"));
    }
    let mut matches: HashSet<Id> = HashSet::new();
    for id in candidates {
        if format!("{id:x}").starts_with(&trimmed) {
            matches.insert(id);
        }
    }
    match matches.len() {
        0 => Err(format!("no id starts with '{trimmed}'")),
        1 => Ok(matches.into_iter().next().unwrap()),
        n => Err(format!(
            "{n} matches for prefix '{trimmed}'; provide a longer prefix"
        )),
    }
}

#[allow(dead_code)]
struct EventRow {
    id: Id,
    uid: TextHandle,
    summary: TextHandle,
    description: Option<TextHandle>,
    time: IntervalValue,
    rrule: Option<TextHandle>,
    rdates: BTreeSet<IntervalValue>,
    exdates: BTreeSet<IntervalValue>,
    location: Option<TextHandle>,
    status: TextHandle,
    transp: TextHandle,
    attendees: BTreeSet<Id>,
    organizer: Option<Id>,
    sequence: Option<SequenceValue>,
    tzid: Option<TextHandle>,
    recurrence_id: Option<IntervalValue>,
    last_modified: Option<IntervalValue>,
}

struct NoteRow {
    id: Id,
    text: TextHandle,
    created_at: IntervalValue,
}

fn validate_event_values(row: &EventRow) -> Result<(), String> {
    validate_interval("event time", row.time)?;
    for interval in &row.rdates {
        validate_interval("event RDATE", *interval)?;
    }
    for interval in &row.exdates {
        validate_interval("event EXDATE", *interval)?;
    }
    if ![STATUS_CONFIRMED, STATUS_TENTATIVE, STATUS_CANCELLED]
        .into_iter()
        .any(|status| text_handle(status) == row.status)
    {
        return Err("event status must be CONFIRMED, TENTATIVE, or CANCELLED".to_owned());
    }
    if ![TRANSP_OPAQUE, TRANSP_TRANSPARENT]
        .into_iter()
        .any(|transp| text_handle(transp) == row.transp)
    {
        return Err("event transparency must be OPAQUE or TRANSPARENT".to_owned());
    }
    Ok(())
}

fn event_ids<P: TriblePattern>(facts: &P) -> Vec<Id> {
    find!(
        id: Id,
        pattern!(facts, [{ ?id @
            metadata::tag: &KIND_EVENT_ID,
            event::ical_uid: _?uid,
            event::summary: _?summary,
            event::time: _?time,
            event::status: _?status,
            event::transp: _?transp,
        }])
    )
    .collect()
}

fn load_event<P: TriblePattern>(facts: &P, id: Id) -> Option<EventRow> {
    find!(
        (
            uid: TextHandle,
            summary: TextHandle,
            time: IntervalValue,
            status: TextHandle,
            transp: TextHandle,
        ),
        pattern!(facts, [{ id @
            metadata::tag: &KIND_EVENT_ID,
            event::ical_uid: ?uid,
            event::summary: ?summary,
            event::time: ?time,
            event::status: ?status,
            event::transp: ?transp,
        }])
    )
    .find_map(|(uid, summary, time, status, transp)| {
        let row = EventRow {
            id,
            uid,
            summary,
            description: find!(
                value: TextHandle,
                pattern!(facts, [{ id @ event::description: ?value }])
            )
            .next(),
            time,
            rrule: find!(
                value: TextHandle,
                pattern!(facts, [{ id @ event::rrule: ?value }])
            )
            .next(),
            rdates: find!(
                value: IntervalValue,
                pattern!(facts, [{ id @ event::rdate: ?value }])
            )
            .collect(),
            exdates: find!(
                value: IntervalValue,
                pattern!(facts, [{ id @ event::exdate: ?value }])
            )
            .collect(),
            location: find!(
                value: TextHandle,
                pattern!(facts, [{ id @ event::location: ?value }])
            )
            .next(),
            status,
            transp,
            attendees: find!(
                value: Id,
                pattern!(facts, [{ id @ event::attendee: ?value }])
            )
            .collect(),
            organizer: find!(
                value: Id,
                pattern!(facts, [{ id @ event::organizer: ?value }])
            )
            .next(),
            sequence: find!(
                value: SequenceValue,
                pattern!(facts, [{ id @ event::sequence: ?value }])
            )
            .next(),
            tzid: find!(
                value: TextHandle,
                pattern!(facts, [{ id @ event::tzid: ?value }])
            )
            .next(),
            recurrence_id: find!(
                value: IntervalValue,
                pattern!(facts, [{ id @ event::recurrence_id: ?value }])
            )
            .next(),
            last_modified: find!(
                value: IntervalValue,
                pattern!(facts, [{ id @ event::last_modified: ?value }])
            )
            .next(),
        };
        validate_event_values(&row).is_ok().then_some(row)
    })
}

fn events_with_uid<P: TriblePattern>(facts: &P, uid: TextHandle) -> Vec<EventRow> {
    find!(
        id: Id,
        pattern!(facts, [{ ?id @
            metadata::tag: &KIND_EVENT_ID,
            event::ical_uid: uid,
            event::summary: _?summary,
            event::time: _?time,
            event::status: _?status,
            event::transp: _?transp,
        }])
    )
    .filter_map(|id| load_event(facts, id))
    .collect()
}

fn lineage_versions<P: TriblePattern>(facts: &P, row: &EventRow) -> Vec<EventRow> {
    events_with_uid(facts, row.uid)
        .into_iter()
        .filter(|other| other.recurrence_id == row.recurrence_id)
        .collect()
}

fn notes_for_event<P: TriblePattern>(facts: &P, event_id: Id) -> Vec<NoteRow> {
    find!(
        (id: Id, text: TextHandle, created_at: IntervalValue),
        pattern!(facts, [{ ?id @
            metadata::tag: &KIND_NOTE_ID,
            metadata::created_at: ?created_at,
            note::note_about: event_id,
            note::note_text: ?text,
        }])
    )
    .filter_map(|(id, text, created_at)| {
        validate_point("note creation time", created_at)
            .is_ok()
            .then_some(NoteRow {
                id,
                text,
                created_at,
            })
    })
    .collect()
}

fn event_is_cancelled<P: TriblePattern>(facts: &P, event_id: Id) -> bool {
    let cancelled_status = text_handle(STATUS_CANCELLED);
    if exists!(pattern!(facts, [{ event_id @ event::status: cancelled_status }])) {
        return true;
    }
    let locally_cancelled = |id: Id| {
        exists!(pattern!(facts, [{ _?assertion @
            metadata::tag: &KIND_CANCELLATION_ID,
            cancellation::event: id,
        }]))
    };
    match load_event(facts, event_id) {
        Some(row) => lineage_versions(facts, &row)
            .iter()
            .any(|version| locally_cancelled(version.id)),
        None => locally_cancelled(event_id),
    }
}

fn read_text(texts: &HostTexts<'_>, handle: TextHandle) -> Result<String, String> {
    let view: View<str> = texts
        .get(handle)
        .map_err(|error| format!("read Events text: {error}"))?;
    Ok(view.to_string())
}

fn note_fragment(event_id: Id, text: &str, created_at: IntervalValue) -> Result<Fragment, String> {
    validate_point("note creation time", created_at)?;
    let mut fragment = Fragment::empty();
    let text_h: TextHandle = fragment.put(text.to_owned());
    fragment += entity! {
        metadata::tag: &KIND_NOTE_ID,
        metadata::created_at: created_at,
        note::note_about: event_id,
        note::note_text: text_h,
    };
    Ok(fragment)
}

fn cancellation_fragment(event_id: Id) -> Fragment {
    entity! {
        metadata::tag: &KIND_CANCELLATION_ID,
        cancellation::event: event_id,
    }
}

fn required_string(host: &Host, name: &str) -> Result<String, String> {
    host.string(name)?
        .ok_or_else(|| format!("missing required argument `{name}`"))
}

// ---------------------------------------------------------------------------
// MCP tool entrypoints
// ---------------------------------------------------------------------------

fn normalize_tag(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_start_matches('#').trim();
    if trimmed.is_empty() {
        return Err("event tag must not be empty".to_owned());
    }
    if trimmed.bytes().any(|byte| matches!(byte, 0 | b'\r' | b'\n')) {
        return Err("event tag contains a forbidden control character".to_owned());
    }
    Ok(trimmed.to_lowercase())
}

fn add(host: &Host) -> Result<String, String> {
    host.only_arguments(&[
        "summary",
        "from",
        "to",
        "rrule",
        "location",
        "status",
        "transp",
        "description",
        "note",
        "tags",
    ])?;
    let summary = required_string(host, "summary")?;
    let from = required_string(host, "from")?;
    let to = host.string("to")?;
    let rrule = host.string("rrule")?;
    let location = host.string("location")?;
    let status_arg = host.string("status")?;
    let transp_arg = host.string("transp")?;
    let description = host.string("description")?;
    let note = host.string("note")?;
    let mut normalized_tags = BTreeSet::new();
    for raw_tag in host.strings("tags")? {
        normalized_tags.insert(normalize_tag(&raw_tag)?);
    }

    let status = match status_arg.as_deref() {
        None | Some("confirmed") => STATUS_CONFIRMED,
        Some("tentative") => STATUS_TENTATIVE,
        Some("cancelled") => STATUS_CANCELLED,
        Some(other) => {
            return Err(format!(
                "invalid status {other:?}; expected tentative, confirmed, or cancelled"
            ));
        }
    };
    let transp = match transp_arg.as_deref() {
        None | Some("opaque") => TRANSP_OPAQUE,
        Some("transparent") => TRANSP_TRANSPARENT,
        Some(other) => {
            return Err(format!(
                "invalid transp {other:?}; expected opaque or transparent"
            ));
        }
    };

    let (start_unix, start_nanos) = parse_iso8601(&from)?;
    let (end_unix, end_nanos) = match to.as_deref() {
        Some(to_str) => parse_iso8601(to_str)?,
        None if is_date_only(&from) => (start_unix + SECS_PER_DAY, start_nanos),
        None => (start_unix + 3_600, start_nanos),
    };
    let start_tai = unix_to_tai_ns(start_unix, start_nanos);
    let end_tai = unix_to_tai_ns(end_unix, end_nanos);
    if end_tai < start_tai {
        return Err("window end is before its start".to_owned());
    }
    let time: IntervalValue = (start_tai, end_tai)
        .try_to_inline()
        .map_err(|error| format!("encode event time: {error:?}"))?;

    validate_label("event summary", &summary)?;
    if let Some(rule) = &rrule {
        validate_label("event RRULE", rule)?;
    }
    if let Some(loc) = &location {
        validate_label("event location", loc)?;
    }

    if !host.role_present(PLANNER_SCOPE_ID)? {
        return Err("workspace collection role events is unconfigured".to_owned());
    }

    let uid = format!("{:x}@triblespace", host.fresh_id()?);
    let mut fragment = Fragment::empty();
    let uid_h: TextHandle = fragment.put(uid);
    let summary_h: TextHandle = fragment.put(summary);
    let description_h = description.map(|d| fragment.put(d));
    let rrule_h = rrule.map(|r| fragment.put(r));
    let location_h = location.map(|l| fragment.put(l));
    let status_h: TextHandle = fragment.put(status.to_owned());
    let transp_h: TextHandle = fragment.put(transp.to_owned());

    let mut tag_facts = Fragment::empty();
    let mut tag_ids = Vec::with_capacity(normalized_tags.len());
    for tag in &normalized_tags {
        let tag_entity = entity! {
            metadata::name: tag.as_str(),
        };
        if let Some(tag_id) = tag_entity.root() {
            tag_ids.push(tag_id);
        }
        tag_facts += tag_entity;
    }

    let record = entity! {
        metadata::tag: &KIND_EVENT_ID,
        metadata::tag*: tag_ids,
        event::ical_uid: uid_h,
        event::summary: summary_h,
        event::description?: description_h.as_ref(),
        event::time: time,
        event::rrule?: rrule_h.as_ref(),
        event::location?: location_h.as_ref(),
        event::status: status_h,
        event::transp: transp_h,
    };
    let event_id = record.root().expect("event record has one root");
    fragment += record;
    fragment += tag_facts;

    if let Some(note_text) = &note {
        fragment += note_fragment(event_id, note_text, host.now_tai()?)?;
    }

    host.stage_fragment(PLANNER_SCOPE_ID, &fragment)?;
    Ok(format!("Added event {event_id:x}\n"))
}

fn show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id"])?;
    let selector = required_string(host, "id")?;
    validate_selector(&selector)?;
    if !host.role_present(PLANNER_SCOPE_ID)? {
        return Err("workspace collection role events is unconfigured".to_owned());
    }
    let facts = host.facts(PLANNER_SCOPE_ID);
    let texts = host.texts();
    let event_id = resolve_id_prefix(&selector, event_ids(&facts))?;
    let row = load_event(&facts, event_id)
        .ok_or_else(|| format!("event {event_id:x} has no readable Events projection"))?;

    let uid = read_text(&texts, row.uid)?;
    let summary = read_text(&texts, row.summary)?;
    let rrule = row
        .rrule
        .map(|h| read_text(&texts, h))
        .transpose()?;
    let location = row
        .location
        .map(|h| read_text(&texts, h))
        .transpose()?;
    let status = read_text(&texts, row.status)?;
    let description = row
        .description
        .map(|h| read_text(&texts, h))
        .transpose()?;
    let cancelled = event_is_cancelled(&facts, event_id);

    let mut notes = lineage_versions(&facts, &row)
        .into_iter()
        .flat_map(|version| notes_for_event(&facts, version.id))
        .collect::<Vec<_>>();
    notes.sort_by_key(|n| {
        let (lower, _): (i128, i128) = n.created_at.try_from_inline().expect("validated point");
        (lower, n.id)
    });

    let mut out = String::new();
    writeln!(out, "event {event_id:x}  {summary}").unwrap();
    writeln!(out, "  time:     {}", fmt_interval(row.time)?).unwrap();
    if let Some(loc) = &location {
        writeln!(out, "  location: {loc}").unwrap();
    }
    let display_status = if cancelled {
        STATUS_CANCELLED
    } else {
        &status
    };
    if display_status != STATUS_CONFIRMED {
        writeln!(out, "  status:   {display_status}").unwrap();
    }
    if let Some(rule) = &rrule {
        writeln!(out, "  rrule:    {rule}").unwrap();
    }
    writeln!(out, "  uid:      {uid}").unwrap();
    let mut tag_names = BTreeSet::new();
    for tag_h in find!(
        tag_h: TextHandle,
        pattern!(&facts, [{ event_id @ metadata::tag: _?t }, { _?t @ metadata::name: ?tag_h }])
    ) {
        tag_names.insert(read_text(&texts, tag_h)?);
    }
    if !tag_names.is_empty() {
        let rendered_tags = tag_names
            .iter()
            .map(|tag| format!("#{tag}"))
            .collect::<Vec<_>>()
            .join(" ");
        writeln!(out, "  tags:     {rendered_tags}").unwrap();
    }
    if let Some(desc) = &description {
        writeln!(out, "  ----").unwrap();
        for line in desc.lines() {
            writeln!(out, "  {line}").unwrap();
        }
    }
    if !notes.is_empty() {
        writeln!(out, "  notes:").unwrap();
        for n in &notes {
            let when = fmt_note_time(n.created_at)?;
            let text = read_text(&texts, n.text)?;
            writeln!(out, "  - [{when}] {text}").unwrap();
        }
    }
    Ok(out)
}

fn add_note(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "text"])?;
    let selector = required_string(host, "id")?;
    let text = required_string(host, "text")?;
    validate_selector(&selector)?;
    if !host.role_present(PLANNER_SCOPE_ID)? {
        return Err("workspace collection role events is unconfigured".to_owned());
    }
    let facts = host.facts(PLANNER_SCOPE_ID);
    let event_id = resolve_id_prefix(&selector, event_ids(&facts))?;
    let fragment = note_fragment(event_id, &text, host.now_tai()?)?;
    host.stage_fragment(PLANNER_SCOPE_ID, &fragment)?;
    Ok(format!("Added note to event {event_id:x}\n"))
}

fn cancel(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id"])?;
    let selector = required_string(host, "id")?;
    validate_selector(&selector)?;
    if !host.role_present(PLANNER_SCOPE_ID)? {
        return Err("workspace collection role events is unconfigured".to_owned());
    }
    let facts = host.facts(PLANNER_SCOPE_ID);
    let event_id = resolve_id_prefix(&selector, event_ids(&facts))?;
    if event_is_cancelled(&facts, event_id) {
        return Ok(format!("Event {event_id:x} is already cancelled\n"));
    }
    let fragment = cancellation_fragment(event_id);
    host.stage_fragment(PLANNER_SCOPE_ID, &fragment)?;
    Ok(format!("Cancelled event {event_id:x}\n"))
}

fn resolve(host: &Host) -> Result<String, String> {
    host.only_arguments(&["prefix"])?;
    let prefix = required_string(host, "prefix")?;
    validate_selector(&prefix)?;
    if !host.role_present(PLANNER_SCOPE_ID)? {
        return Err("workspace collection role events is unconfigured".to_owned());
    }
    let facts = host.facts(PLANNER_SCOPE_ID);
    let resolved = resolve_id_prefix(&prefix, event_ids(&facts))?;
    Ok(format!("{resolved:x}\n"))
}
