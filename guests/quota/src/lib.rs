//! Pure-pile Quota faculty tools (`quota_record`, `quota_show`, `quota_history`)
//! as a native Rust guest.
//!
//! Leaves `quota_provider_status` (external HTTPS status-page fetches) on
//! built-in Rust.
//!
//! Preserves exact open-world TribleSpace patterns, `value_range` history
//! bounds, tolerant reads (unread-foundation notes surfaced by `host_abi`),
//! isolated status-read error resilience (`status_error` never hides valid
//! quota groups), pure-Rust IERS leap-second `TAI <-> Unix` conversion,
//! `Europe/Berlin` CET/CEST rendering, and byte-for-byte text/JSON parity
//! with hosted `faculties::quota`.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use erlkonig_guest::{Host, HostTexts};
use triblespace::core::id::Id;
use triblespace::core::inline::encodings::time::Lower;
use triblespace::core::metadata;
use triblespace::core::query::rangeconstraint::value_range;
use triblespace::core::query::TriblePattern;
use triblespace::macros::{entity, find, pattern};
use triblespace::prelude::{
    and,
    blobencodings::UTF8String,
    inlineencodings::{Handle, NsTAIInterval},
    ExclusiveId, Fragment, Inline,
};

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/quota.rs"]
mod quota_schema;

use quota_schema::{
    provider_status, quota as attrs, DEFAULT_SCOPE_ID as QUOTA_SCOPE_ID,
    KIND_PROVIDER_STATUS_OBSERVATION, KIND_QUOTA_OBSERVATION, PROVIDERS,
};

type TextHandle = Inline<Handle<UTF8String>>;
type IntervalValue = Inline<NsTAIInterval>;

const NANOS_PER_SECOND: i128 = 1_000_000_000;
const SECS_PER_DAY: i128 = 86_400;
const UNIX_DAYS_1900_01_01: i128 = -25_567;
const SIGN_BIT: u128 = 1u128 << 127;

/// Pace margin in percentage points: within it a window is "on pace".
const PACE_MARGIN_POINTS: f64 = 5.0;

/// An observation older than this is labelled stale. It is still shown.
const STALE_AFTER_SECONDS: i64 = 6 * 3_600;

/// A status observation older than this is labelled stale. It is still shown.
const STATUS_STALE_AFTER_SECONDS: i64 = 3_600;

/// Longest account digest accepted for writing. A SHA-256 hex is 64.
const MAX_ACCOUNT_LEN: usize = 128;

/// Valid `chrono::DateTime::from_timestamp` range in seconds.
const CHRONO_MIN_UNIX_SECS: i64 = -8_334_632_851_200;
const CHRONO_MAX_UNIX_SECS: i64 = 8_210_298_412_799;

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
    "erlkonig_quota_record" => record,
    "erlkonig_quota_show" => show,
    "erlkonig_quota_history" => history,
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn i128_to_ordered_be(v: i128) -> [u8; 16] {
    ((v as u128) ^ SIGN_BIT).to_be_bytes()
}

fn i128_from_ordered_be(bytes: [u8; 16]) -> i128 {
    (u128::from_be_bytes(bytes) ^ SIGN_BIT) as i128
}

fn lower_of(interval: IntervalValue) -> i128 {
    i128_from_ordered_be(interval.raw[0..16].try_into().unwrap())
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

/// Convert Unix seconds to TAI nanoseconds since 1900-01-01T00:00:00 TAI,
/// matching `hifitime::Epoch::from_unix_seconds(seconds as f64).to_tai_duration().total_nanoseconds()`.
fn unix_to_tai_ns(seconds: i64) -> i128 {
    let unix_secs = i128::from(seconds);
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
}

/// Convert TAI nanoseconds since 1900-01-01T00:00:00 TAI to Unix seconds
/// rounded down, matching `faculties::quota::tai_ns_to_unix` (`hifitime` 4.x
/// compares `tai_s >= leap_second.timestamp_tai_s`, where `timestamp_tai_s` is
/// the IERS date midnight in seconds since 1900-01-01).
fn tai_ns_to_unix(tai_ns: i128) -> i64 {
    let mut offset = 0i128;
    for &(ly, lm, ld, secs) in LEAP_SECONDS {
        let transition_tai_ns = days_since_1900(ly, lm, ld) * SECS_PER_DAY * NANOS_PER_SECOND;
        if tai_ns >= transition_tai_ns {
            offset = secs;
        } else {
            break;
        }
    }
    let tai_secs_1900 = (tai_ns - offset * NANOS_PER_SECOND).div_euclid(NANOS_PER_SECOND);
    let unix_secs = tai_secs_1900 + UNIX_DAYS_1900_01_01 * SECS_PER_DAY;
    unix_secs as i64
}

fn unix_point(seconds: i64) -> IntervalValue {
    let tai = unix_to_tai_ns(seconds);
    let be = i128_to_ordered_be(tai);
    let mut raw = [0u8; 32];
    raw[0..16].copy_from_slice(&be);
    raw[16..32].copy_from_slice(&be);
    Inline::new(raw)
}

/// Weekday index: 0 = Mon, ..., 6 = Sun. 1970-01-01 was Thursday (3).
fn weekday_from_unix_days(unix_days: i128) -> usize {
    (unix_days + 3).rem_euclid(7) as usize
}

fn last_sunday_day(year: i32, month: u8, days_in_month: u8) -> u8 {
    let last_unix = days_from_civil_unix(year, month, days_in_month);
    let wd = weekday_from_unix_days(last_unix); // 0=Mon..6=Sun
    let back = (wd + 1) % 7; // Sun -> 0, Mon -> 1, ..., Sat -> 6
    days_in_month - (back as u8)
}

/// Europe/Berlin UTC offset in seconds and zone abbreviation (`CET` or `CEST`)
/// for modern Unix timestamps (1970+; exact EU rules since 1980).
fn berlin_offset(unix_secs: i64) -> (i64, &'static str) {
    let unix_days = i128::from(unix_secs).div_euclid(SECS_PER_DAY);
    let (year, _, _) = civil_from_unix_days(unix_days);
    if year < 1980 {
        return (3_600, "CET");
    }
    let (start_day, start_month, end_month) = if year == 1980 {
        // 1980: first Sunday of April (Apr 6) 01:00 UTC to last Sunday of Sep (Sep 28) 01:00 UTC.
        (6u8, 4u8, 9u8)
    } else if year <= 1995 {
        // 1981..=1995: last Sunday of March 01:00 UTC to last Sunday of September 01:00 UTC.
        (last_sunday_day(year, 3, 31), 3u8, 9u8)
    } else {
        // 1996+: last Sunday of March 01:00 UTC to last Sunday of October 01:00 UTC.
        (last_sunday_day(year, 3, 31), 3u8, 10u8)
    };
    let end_days_in_month = if end_month == 9 { 30 } else { 31 };
    let end_day = last_sunday_day(year, end_month, end_days_in_month);
    let start_utc = days_from_civil_unix(year, start_month, start_day) * SECS_PER_DAY + 3_600;
    let end_utc = days_from_civil_unix(year, end_month, end_day) * SECS_PER_DAY + 3_600;
    let s = i128::from(unix_secs);
    if s >= start_utc && s < end_utc {
        (7_200, "CEST")
    } else {
        (3_600, "CET")
    }
}

fn format_instant(seconds: i64) -> String {
    if !(CHRONO_MIN_UNIX_SECS..=CHRONO_MAX_UNIX_SECS).contains(&seconds) {
        return format!("unix {seconds}");
    }
    const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    let u = i128::from(seconds);
    let u_days = u.div_euclid(SECS_PER_DAY);
    let u_rem = u.rem_euclid(SECS_PER_DAY) as u32;
    let (uy, um, ud) = civil_from_unix_days(u_days);
    let uh = u_rem / 3600;
    let umin = (u_rem % 3600) / 60;

    let (off_secs, tz) = berlin_offset(seconds);
    let b = u + i128::from(off_secs);
    let b_days = b.div_euclid(SECS_PER_DAY);
    let b_rem = b.rem_euclid(SECS_PER_DAY) as u32;
    let (by, bm, bd) = civil_from_unix_days(b_days);
    let bh = b_rem / 3600;
    let bmin = (b_rem % 3600) / 60;
    let wd = WEEKDAYS[weekday_from_unix_days(b_days)];

    format!("{uy:04}-{um:02}-{ud:02} {uh:02}:{umin:02} UTC = {wd} {by:04}-{bm:02}-{bd:02} {bh:02}:{bmin:02} {tz}")
}

fn provider_id(name: &str) -> Result<Id, String> {
    let wanted = name.trim().to_lowercase();
    match PROVIDERS.iter().find(|(_, known)| *known == wanted) {
        Some((id, _)) => Ok(*id),
        None => Err(format!(
            "unknown provider {name:?}; this build records {}. A new provider needs a minted id \
             in faculties::schemas::quota::PROVIDERS",
            PROVIDERS
                .iter()
                .map(|(_, known)| *known)
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn known_provider_name(provider: Id) -> Option<&'static str> {
    PROVIDERS
        .iter()
        .find(|(id, _)| *id == provider)
        .map(|(_, name)| *name)
}

#[derive(Clone, Debug)]
struct Observation {
    provider: Id,
    account: String,
    window_secs: u64,
    used_percent: f64,
    resets_at: i64,
    observed_at: i64,
    host: String,
    bucket: Option<String>,
}

fn validate(observation: &Observation) -> Result<(), String> {
    if known_provider_name(observation.provider).is_none() {
        return Err(format!(
            "provider {:x} is not one this build records",
            observation.provider
        ));
    }
    let account = observation.account.as_str();
    if account.is_empty() {
        return Err("account digest is empty".to_owned());
    }
    if account.len() > MAX_ACCOUNT_LEN {
        return Err(format!(
            "account digest is longer than {MAX_ACCOUNT_LEN} bytes; pass a digest, not the account"
        ));
    }
    if account.contains('@') || account.chars().any(char::is_whitespace) {
        return Err(
            "account must be an opaque digest (no '@', no whitespace); never pass a raw account \
             id or email"
                .to_owned(),
        );
    }
    if observation.window_secs == 0 {
        return Err("window length must be positive".to_owned());
    }
    if !observation.used_percent.is_finite() || observation.used_percent < 0.0 {
        return Err(format!(
            "used percentage must be a finite, non-negative number, got {}",
            observation.used_percent
        ));
    }
    if observation.host.trim().is_empty() {
        return Err("host is empty".to_owned());
    }
    if observation
        .bucket
        .as_deref()
        .is_some_and(|bucket| bucket.trim().is_empty())
    {
        return Err("bucket is empty; omit it instead".to_owned());
    }
    Ok(())
}

fn observation_fragment(observation: &Observation) -> Result<(Fragment, Id), String> {
    validate(observation)?;
    let provider = observation.provider;
    let window = i128::from(observation.window_secs) * NANOS_PER_SECOND;
    let resets_at = unix_point(observation.resets_at);
    let observed_at = unix_point(observation.observed_at);

    let mut fragment = Fragment::empty();
    let account: TextHandle = fragment.put(observation.account.clone());
    let host: TextHandle = fragment.put(observation.host.trim().to_owned());
    let bucket: Option<TextHandle> = observation
        .bucket
        .as_ref()
        .map(|bucket| fragment.put(bucket.clone()));
    let record = entity! {
        metadata::tag: &KIND_QUOTA_OBSERVATION,
        attrs::provider: provider,
        attrs::account: account,
        attrs::window: window,
        attrs::used_percent: observation.used_percent,
        attrs::resets_at: resets_at,
        metadata::created_at: observed_at,
        attrs::host: host,
        attrs::bucket?: bucket,
    };
    let event = record
        .root()
        .ok_or_else(|| "a Quota observation has one intrinsic root".to_owned())?;
    fragment += record;

    let name = known_provider_name(provider).ok_or_else(|| "validated provider".to_owned())?;
    let name: TextHandle = fragment.put(name.to_owned());
    fragment += entity! { ExclusiveId::force_ref(&provider) @ metadata::name: name };
    Ok((fragment, event))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct GroupKey {
    provider: Id,
    account: TextHandle,
    window: i128,
    bucket: Option<TextHandle>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ObservationRow {
    event: Id,
    key: GroupKey,
    observed: i128,
}

fn group_observations<'a, P: TriblePattern + ?Sized>(
    facts: &'a P,
    rows: impl Iterator<Item = (Id, Id, TextHandle, i128, Lower)> + 'a,
) -> impl Iterator<Item = ObservationRow> + 'a {
    rows.flat_map(move |(event, provider, account, window, observed)| {
        let mut buckets = find!(
            bucket: TextHandle,
            pattern!(facts, [{ event @ attrs::bucket: ?bucket }])
        )
        .map(Some)
        .peekable();
        let unbucketed = buckets.peek().is_none().then_some(None);
        buckets.chain(unbucketed).map(move |bucket| ObservationRow {
            event,
            key: GroupKey {
                provider,
                account,
                window,
                bucket,
            },
            observed: observed.0,
        })
    })
}

fn observation_rows<P: TriblePattern + ?Sized>(facts: &P) -> Vec<ObservationRow> {
    let rows = find!(
        (event: Id, provider: Id, account: TextHandle, window: i128, observed: Lower),
        pattern!(facts, [{ ?event @
            metadata::tag: &KIND_QUOTA_OBSERVATION,
            attrs::provider: ?provider,
            attrs::account: ?account,
            attrs::window: ?window,
            metadata::created_at: ?observed,
        }])
    );
    group_observations(facts, rows).collect()
}

fn latest_per_group(
    rows: impl IntoIterator<Item = ObservationRow>,
) -> BTreeMap<GroupKey, ObservationRow> {
    let mut latest = BTreeMap::<GroupKey, ObservationRow>::new();
    for row in rows {
        let replace = latest
            .get(&row.key)
            .is_none_or(|current| (row.observed, row.event) > (current.observed, current.event));
        if replace {
            latest.insert(row.key, row);
        }
    }
    latest
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct StatusRow {
    event: Id,
    provider: Id,
    observed: i128,
}

fn status_rows<P: TriblePattern + ?Sized>(facts: &P) -> Vec<StatusRow> {
    find!(
        (event: Id, provider: Id, observed: Lower),
        pattern!(facts, [{ ?event @
            metadata::tag: &KIND_PROVIDER_STATUS_OBSERVATION,
            attrs::provider: ?provider,
            metadata::created_at: ?observed,
        }])
    )
    .map(|(event, provider, observed)| StatusRow {
        event,
        provider,
        observed: observed.0,
    })
    .collect()
}

fn latest_status_per_provider(
    rows: impl IntoIterator<Item = StatusRow>,
) -> BTreeMap<Id, StatusRow> {
    let mut latest = BTreeMap::<Id, StatusRow>::new();
    for row in rows {
        let replace = latest
            .get(&row.provider)
            .is_none_or(|current| (row.observed, row.event) > (current.observed, current.event));
        if replace {
            latest.insert(row.provider, row);
        }
    }
    latest
}

fn reading_values<P: TriblePattern + ?Sized>(facts: &P, event: Id) -> (Vec<f64>, Vec<i128>) {
    let used = find!(
        used: f64,
        pattern!(facts, [{ event @ attrs::used_percent: ?used }])
    )
    .collect();
    let mut resets: Vec<i128> = find!(
        at: Lower,
        pattern!(facts, [{ event @ attrs::resets_at: ?at }])
    )
    .map(|at| at.0)
    .collect();
    resets.sort_unstable();
    (used, resets)
}

/// Read UTF-8 text via `OP_TRY_GET_BLOB` so missing or non-UTF-8 blobs return
/// a local `Err` without poisoning `Host::failed` (required for `status_error`
/// isolation in `quota_show`).
fn read_text(texts: &HostTexts<'_>, handle: TextHandle, what: &str) -> Result<String, String> {
    let raw = texts
        .try_get_raw(handle.raw)
        .map_err(|err| format!("read Quota {what} {}: {err}", hex_encode(&handle.raw)))?
        .ok_or_else(|| {
            format!(
                "read Quota {what} {}: blob missing",
                hex_encode(&handle.raw)
            )
        })?;
    std::str::from_utf8(raw.as_ref())
        .map(str::to_owned)
        .map_err(|err| format!("read Quota {what} {}: {err}", hex_encode(&handle.raw)))
}

fn provider_name<P: TriblePattern + ?Sized>(
    facts: &P,
    texts: &HostTexts<'_>,
    provider: Id,
) -> Result<Option<String>, String> {
    match known_provider_name(provider) {
        Some(name) => Ok(Some(name.to_owned())),
        None => find!(
            name: TextHandle,
            pattern!(facts, [{ provider @ metadata::name: ?name }])
        )
        .next()
        .map(|name| read_text(texts, name, "provider name"))
        .transpose(),
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct PageItem {
    name: String,
    status: String,
}

#[derive(Clone, Debug)]
struct QuotaGroup {
    event: Id,
    provider: Id,
    provider_name: Option<String>,
    account: String,
    window_secs: i64,
    bucket: Option<String>,
    observed: i128,
    used_percent: Vec<f64>,
    resets_at: Vec<i128>,
    host: Vec<String>,
}

#[derive(Clone, Debug)]
struct ProviderStatusView {
    event: Id,
    provider: Id,
    provider_name: Option<String>,
    observed: i128,
    indicator: Vec<String>,
    description: Vec<String>,
    components: Vec<PageItem>,
    incidents: Vec<PageItem>,
    host: Vec<String>,
}

#[derive(Clone, Debug)]
struct QuotaView {
    now: i128,
    examined: usize,
    groups: Vec<QuotaGroup>,
    status_examined: usize,
    statuses: Vec<ProviderStatusView>,
    status_error: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Pace {
    Under,
    On,
    Over,
    Reset,
}

impl Pace {
    fn label(self) -> &'static str {
        match self {
            Pace::Under => "under pace",
            Pace::On => "on pace",
            Pace::Over => "over pace",
            Pace::Reset => "reset since observed",
        }
    }
}

fn elapsed_percent(now: i128, resets_at: i128, window: i128) -> f64 {
    if window <= 0 {
        return 100.0;
    }
    let start = resets_at - window;
    let elapsed = (now - start) as f64 / window as f64 * 100.0;
    elapsed.clamp(0.0, 100.0)
}

fn pace(now: i128, used: f64, resets_at: i128, window: i128) -> Pace {
    if now >= resets_at {
        return Pace::Reset;
    }
    let elapsed = elapsed_percent(now, resets_at, window);
    if used < elapsed - PACE_MARGIN_POINTS {
        Pace::Under
    } else if used > elapsed + PACE_MARGIN_POINTS {
        Pace::Over
    } else {
        Pace::On
    }
}

fn remaining_percent(used: f64) -> f64 {
    (100.0 - used).max(0.0)
}

struct Derived {
    age_seconds: i64,
    stale: bool,
    elapsed: Option<f64>,
    remaining_seconds: Option<i64>,
    pace: Option<Pace>,
    pace_delta: Option<f64>,
}

fn derive(now: i128, group: &QuotaGroup) -> Derived {
    let age_seconds = i64::try_from((now - group.observed) / NANOS_PER_SECOND).unwrap_or(i64::MAX);
    let window = i128::from(group.window_secs) * NANOS_PER_SECOND;
    let elapsed = match group.resets_at.as_slice() {
        [resets] => Some(elapsed_percent(now, *resets, window)),
        _ => None,
    };
    let verdict = match (group.used_percent.as_slice(), group.resets_at.as_slice()) {
        ([used], [resets]) => Some(pace(now, *used, *resets, window)),
        _ => None,
    };
    let remaining_seconds = match group.resets_at.as_slice() {
        [resets] => Some(
            i64::try_from(resets.saturating_sub(now).max(0) / NANOS_PER_SECOND).unwrap_or(i64::MAX),
        ),
        _ => None,
    };
    let pace_delta = match (group.used_percent.as_slice(), elapsed, verdict) {
        ([used], Some(elapsed), Some(v)) if v != Pace::Reset => Some(used - elapsed),
        _ => None,
    };
    Derived {
        age_seconds,
        stale: age_seconds > STALE_AFTER_SECONDS,
        elapsed,
        remaining_seconds,
        pace: verdict,
        pace_delta,
    }
}

fn format_age(seconds: i64) -> String {
    let seconds = seconds.max(0);
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h{:02}m", seconds / 3_600, seconds % 3_600 / 60)
    } else {
        format!("{}d", seconds / 86_400)
    }
}

fn format_window(seconds: i64) -> String {
    if seconds > 0 && seconds % 86_400 == 0 {
        format!("{}d", seconds / 86_400)
    } else if seconds > 0 && seconds % 3_600 == 0 {
        format!("{}h", seconds / 3_600)
    } else if seconds > 0 && seconds % 60 == 0 {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

fn format_percent(value: f64) -> String {
    let text = format!("{value:.2}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    format!("{text}%")
}

fn provider_label(name: &Option<String>, provider: Id) -> String {
    name.clone().unwrap_or_else(|| format!("{provider:x}"))
}

fn status_age_seconds(now: i128, status: &ProviderStatusView) -> i64 {
    i64::try_from((now - status.observed) / NANOS_PER_SECOND).unwrap_or(i64::MAX)
}

fn page_items(items: &[PageItem], quote: bool) -> String {
    items
        .iter()
        .map(|item| {
            if quote {
                format!("{:?} {}", item.name, item.status)
            } else {
                format!("{} {}", item.name, item.status)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn bucket_label(bucket: Option<&str>) -> String {
    bucket
        .map(|bucket| format!(" bucket {bucket}"))
        .unwrap_or_default()
}

fn short_account(account: &str) -> String {
    if account.chars().count() > 12 {
        format!("{}…", account.chars().take(12).collect::<String>())
    } else {
        account.to_owned()
    }
}

fn joined<T>(values: &[T], format: impl Fn(&T) -> String) -> String {
    match values {
        [] => "missing".to_owned(),
        [one] => format(one),
        many => format!(
            "{} ({} values)",
            many.iter().map(&format).collect::<Vec<_>>().join("|"),
            many.len()
        ),
    }
}

fn quota_summary(group: &QuotaGroup) -> String {
    joined(&group.used_percent, |used| {
        format!(
            "{} remaining ({} used)",
            format_percent(remaining_percent(*used)),
            format_percent(*used),
        )
    })
}

fn window_summary(derived: &Derived) -> String {
    match (derived.elapsed, derived.remaining_seconds) {
        (Some(elapsed), Some(seconds)) => {
            let left = if seconds >= 86_400 {
                format!("{}d{:02}h", seconds / 86_400, seconds % 86_400 / 3_600)
            } else {
                format_age(seconds)
            };
            format!(
                "{} remaining ({} elapsed; {left} left)",
                format_percent(100.0 - elapsed),
                format_percent(elapsed),
            )
        }
        _ => "remaining unknown".to_owned(),
    }
}

fn pace_summary(derived: &Derived) -> String {
    match (derived.pace, derived.pace_delta) {
        (Some(p), Some(delta)) => format!("{delta:+.2} pp vs even usage ({})", p.label()),
        (Some(p), None) => p.label().to_owned(),
        _ => "no verdict".to_owned(),
    }
}

fn longest_window_per_account(groups: &[QuotaGroup]) -> BTreeMap<(Option<&str>, Id, &str), i64> {
    let mut longest = BTreeMap::new();
    for group in groups {
        let key = (
            group.provider_name.as_deref(),
            group.provider,
            group.account.as_str(),
        );
        longest
            .entry(key)
            .and_modify(|max: &mut i64| {
                if group.window_secs > *max {
                    *max = group.window_secs;
                }
            })
            .or_insert(group.window_secs);
    }
    longest
}

fn burst_subwindow_of(
    group: &QuotaGroup,
    longest: &BTreeMap<(Option<&str>, Id, &str), i64>,
) -> Option<i64> {
    let key = (
        group.provider_name.as_deref(),
        group.provider,
        group.account.as_str(),
    );
    longest
        .get(&key)
        .copied()
        .filter(|&max_secs| group.window_secs < max_secs)
}

fn ordered_for_display(groups: &[QuotaGroup]) -> Vec<&QuotaGroup> {
    let mut ordered: Vec<&QuotaGroup> = groups.iter().collect();
    ordered.sort_by(|left, right| {
        (
            &left.provider_name,
            left.provider,
            &left.account,
            Reverse(left.window_secs),
            &left.bucket,
        )
            .cmp(&(
                &right.provider_name,
                right.provider,
                &right.account,
                Reverse(right.window_secs),
                &right.bucket,
            ))
    });
    ordered
}

fn pacing_field(derived: &Derived, burst_of: Option<i64>) -> String {
    match burst_of {
        Some(parent_secs) => format!("burst cap (paced by {})", format_window(parent_secs)),
        None => format!("pace {}", pace_summary(derived)),
    }
}

fn status_line(now: i128, status: &ProviderStatusView) -> String {
    let age = status_age_seconds(now, status);
    let mut line = format!(
        "{} status {} ({})",
        provider_label(&status.provider_name, status.provider),
        joined(&status.indicator, String::clone),
        joined(&status.description, String::clone),
    );
    if !status.components.is_empty() {
        let _ = write!(
            line,
            "; not operational: {}",
            page_items(&status.components, false)
        );
    }
    if !status.incidents.is_empty() {
        let _ = write!(line, "; incidents: {}", page_items(&status.incidents, true));
    }
    let _ = write!(
        line,
        "; age {}{}; host {}; provider's own status page",
        format_age(age),
        if age > STATUS_STALE_AFTER_SECONDS {
            " STALE"
        } else {
            ""
        },
        joined(&status.host, String::clone),
    );
    line
}

// ---------------------------------------------------------------------------
// Minimal deterministic pretty-printed JSON serializer matching
// `serde_json::to_string_pretty` (2-space indent, sorted object keys, `[]`
// for empty arrays). Zero extra crate dependencies in `RustDepKit`.
// ---------------------------------------------------------------------------

enum JsonVal {
    Null,
    Bool(bool),
    Int(i64),
    Usize(usize),
    Float(f64),
    Str(String),
    Array(Vec<JsonVal>),
    Object(Vec<(&'static str, JsonVal)>),
}

impl JsonVal {
    fn from_opt_str(v: Option<String>) -> Self {
        match v {
            Some(s) => Self::Str(s),
            None => Self::Null,
        }
    }

    fn from_opt_static(v: Option<&'static str>) -> Self {
        match v {
            Some(s) => Self::Str(s.to_owned()),
            None => Self::Null,
        }
    }

    fn from_opt_f64(v: Option<f64>) -> Self {
        match v {
            Some(x) => Self::Float(x),
            None => Self::Null,
        }
    }

    fn from_opt_i64(v: Option<i64>) -> Self {
        match v {
            Some(x) => Self::Int(x),
            None => Self::Null,
        }
    }

    fn one_or_many<T>(values: &[T], convert: impl Fn(&T) -> JsonVal) -> Self {
        match values {
            [] => Self::Null,
            [one] => convert(one),
            many => Self::Array(many.iter().map(convert).collect()),
        }
    }

    fn write_pretty(&self, out: &mut String, indent: usize) {
        match self {
            JsonVal::Null => out.push_str("null"),
            JsonVal::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            JsonVal::Int(n) => {
                let _ = write!(out, "{n}");
            }
            JsonVal::Usize(n) => {
                let _ = write!(out, "{n}");
            }
            JsonVal::Float(v) => {
                if !v.is_finite() {
                    out.push_str("null");
                } else {
                    let s = format!("{v}");
                    out.push_str(&s);
                    if !s.contains('.') && !s.contains('e') && !s.contains('E') {
                        out.push_str(".0");
                    }
                }
            }
            JsonVal::Str(s) => write_json_string(out, s),
            JsonVal::Array(items) => {
                if items.is_empty() {
                    out.push_str("[]");
                    return;
                }
                out.push_str("[\n");
                let child_indent = indent + 2;
                for (idx, item) in items.iter().enumerate() {
                    push_spaces(out, child_indent);
                    item.write_pretty(out, child_indent);
                    if idx + 1 < items.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                push_spaces(out, indent);
                out.push(']');
            }
            JsonVal::Object(entries) => {
                if entries.is_empty() {
                    out.push_str("{}");
                    return;
                }
                out.push_str("{\n");
                let child_indent = indent + 2;
                for (idx, (key, value)) in entries.iter().enumerate() {
                    push_spaces(out, child_indent);
                    write_json_string(out, key);
                    out.push_str(": ");
                    value.write_pretty(out, child_indent);
                    if idx + 1 < entries.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                push_spaces(out, indent);
                out.push('}');
            }
        }
    }

    fn to_pretty_line(&self) -> String {
        let mut out = String::new();
        self.write_pretty(&mut out, 0);
        out.push('\n');
        out
    }
}

fn push_spaces(out: &mut String, n: usize) {
    for _ in 0..n {
        out.push(' ');
    }
}

fn write_json_string(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn observe_statuses<P: TriblePattern + ?Sized>(
    facts: &P,
    texts: &HostTexts<'_>,
) -> Result<(usize, Vec<ProviderStatusView>), String> {
    let rows = status_rows(facts);
    let examined = rows
        .iter()
        .map(|row| row.event)
        .collect::<BTreeSet<_>>()
        .len();
    let collect_texts = |handles: Vec<TextHandle>, what: &str| -> Result<Vec<String>, String> {
        let mut out = handles
            .into_iter()
            .map(|handle| read_text(texts, handle, what))
            .collect::<Result<Vec<_>, _>>()?;
        out.sort();
        Ok(out)
    };
    let collect_items =
        |pairs: Vec<(TextHandle, TextHandle)>, what: &str| -> Result<Vec<PageItem>, String> {
            let mut out = pairs
                .into_iter()
                .map(|(name, state)| {
                    Ok(PageItem {
                        name: read_text(texts, name, what)?,
                        status: read_text(texts, state, what)?,
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;
            out.sort();
            Ok(out)
        };
    let mut statuses = latest_status_per_provider(rows)
        .into_values()
        .map(|row| {
            let event = row.event;
            Ok(ProviderStatusView {
                event,
                provider: row.provider,
                provider_name: provider_name(facts, texts, row.provider)?,
                observed: row.observed,
                indicator: collect_texts(
                    find!(
                        text: TextHandle,
                        pattern!(facts, [{ event @ provider_status::indicator: ?text }])
                    )
                    .collect(),
                    "status indicator",
                )?,
                description: collect_texts(
                    find!(
                        text: TextHandle,
                        pattern!(facts, [{ event @ provider_status::description: ?text }])
                    )
                    .collect(),
                    "status description",
                )?,
                components: collect_items(
                    find!(
                        (name: TextHandle, state: TextHandle),
                        pattern!(facts, [
                            { event @ provider_status::component: _?child },
                            { _?child @ metadata::name: ?name, provider_status::state: ?state }
                        ])
                    )
                    .collect(),
                    "status component",
                )?,
                incidents: collect_items(
                    find!(
                        (name: TextHandle, state: TextHandle),
                        pattern!(facts, [
                            { event @ provider_status::incident: _?child },
                            { _?child @ metadata::name: ?name, provider_status::state: ?state }
                        ])
                    )
                    .collect(),
                    "status incident",
                )?,
                host: collect_texts(
                    find!(
                        host: TextHandle,
                        pattern!(facts, [{ event @ attrs::host: ?host }])
                    )
                    .collect(),
                    "host",
                )?,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    statuses.sort_by(|left, right| {
        (&left.provider_name, left.provider).cmp(&(&right.provider_name, right.provider))
    });
    Ok((examined, statuses))
}

fn view_at<P: TriblePattern + ?Sized>(
    facts: &P,
    texts: &HostTexts<'_>,
    now: i128,
) -> Result<QuotaView, String> {
    let rows = observation_rows(facts);
    let examined = rows
        .iter()
        .map(|row| row.event)
        .collect::<BTreeSet<_>>()
        .len();
    let mut groups = latest_per_group(rows)
        .into_values()
        .map(|row| {
            let event = row.event;
            let provider = row.key.provider;
            let pname = provider_name(facts, texts, provider)?;
            let (used_percent, resets_at) = reading_values(facts, event);
            let mut host = find!(
                host: TextHandle,
                pattern!(facts, [{ event @ attrs::host: ?host }])
            )
            .map(|h| read_text(texts, h, "host"))
            .collect::<Result<Vec<_>, _>>()?;
            host.sort();
            Ok(QuotaGroup {
                event,
                provider,
                provider_name: pname,
                account: read_text(texts, row.key.account, "account")?,
                window_secs: i64::try_from(row.key.window / NANOS_PER_SECOND).unwrap_or(i64::MAX),
                bucket: row
                    .key
                    .bucket
                    .map(|b| read_text(texts, b, "bucket"))
                    .transpose()?,
                observed: row.observed,
                used_percent,
                resets_at,
                host,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    groups.sort_by(|left, right| {
        (
            &left.provider_name,
            left.provider,
            &left.account,
            left.window_secs,
            &left.bucket,
        )
            .cmp(&(
                &right.provider_name,
                right.provider,
                &right.account,
                right.window_secs,
                &right.bucket,
            ))
    });
    let (status_examined, statuses, status_error) = match observe_statuses(facts, texts) {
        Ok((examined, statuses)) => (examined, statuses, None),
        Err(error) => (0, Vec::new(), Some(error)),
    };
    Ok(QuotaView {
        now,
        examined,
        groups,
        status_examined,
        statuses,
        status_error,
    })
}

fn render_show_text(view: &QuotaView) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "quota: {} observations examined, {} groups shown (the latest per provider, account, \
         window and bucket, by observed time)",
        view.examined,
        view.groups.len()
    );
    let _ = writeln!(
        out,
        "pace is a planning heuristic: signed percentage points (pp) = used% minus elapsed%, \
         positive means faster usage than an even pace, negative means slower; \
         under/over pace when they differ by more than {PACE_MARGIN_POINTS} points, otherwise \
         on pace. age is the age of the last recorded observation; STALE after {}h.",
        STALE_AFTER_SECONDS / 3_600
    );
    if view.groups.is_empty() {
        let _ = writeln!(out, "- (no observations recorded)");
    }
    let longest = longest_window_per_account(&view.groups);
    for group in ordered_for_display(&view.groups) {
        let derived = derive(view.now, group);
        let burst_of = burst_subwindow_of(group, &longest);
        let stale = if derived.stale { " STALE" } else { "" };
        let _ = writeln!(
            out,
            "{} {}{} acct {}: quota {}; window {}; {}; age {}{}; resets {}; host {}",
            provider_label(&group.provider_name, group.provider),
            format_window(group.window_secs),
            bucket_label(group.bucket.as_deref()),
            short_account(&group.account),
            quota_summary(group),
            window_summary(&derived),
            pacing_field(&derived, burst_of),
            format_age(derived.age_seconds),
            stale,
            joined(&group.resets_at, |at| format_instant(tai_ns_to_unix(*at))),
            joined(&group.host, String::clone),
        );
    }
    if let Some(error) = &view.status_error {
        let _ = writeln!(out, "provider status: unreadable: {error}");
    } else if view.status_examined > 0 {
        let _ = writeln!(
            out,
            "provider status: {} observations examined, {} providers shown (the latest per \
             provider, by observed time). Each is the provider's own status page, its claim about \
             itself, not our measurement; STALE after {}h.",
            view.status_examined,
            view.statuses.len(),
            STATUS_STALE_AFTER_SECONDS / 3_600
        );
        for status in &view.statuses {
            let _ = writeln!(out, "{}", status_line(view.now, status));
        }
    }
    out
}

fn render_show_json(view: &QuotaView) -> String {
    let longest = longest_window_per_account(&view.groups);
    let groups: Vec<JsonVal> = ordered_for_display(&view.groups)
        .into_iter()
        .map(|group| {
            let derived = derive(view.now, group);
            let burst_of = burst_subwindow_of(group, &longest);
            let resets: Vec<i64> = group
                .resets_at
                .iter()
                .map(|at| tai_ns_to_unix(*at))
                .collect();
            let resets_text: Vec<String> = resets.iter().map(|at| format_instant(*at)).collect();
            let remaining: Vec<f64> = group
                .used_percent
                .iter()
                .map(|used| remaining_percent(*used))
                .collect();
            // Keys in strict ASCII alphabetical order matching serde_json::Map (BTreeMap).
            JsonVal::Object(vec![
                ("account", JsonVal::Str(group.account.clone())),
                ("age_secs", JsonVal::Int(derived.age_seconds)),
                ("bucket", JsonVal::from_opt_str(group.bucket.clone())),
                ("burst_subwindow_of_secs", JsonVal::from_opt_i64(burst_of)),
                ("elapsed_percent", JsonVal::from_opt_f64(derived.elapsed)),
                ("event", JsonVal::Str(format!("{:x}", group.event))),
                (
                    "host",
                    JsonVal::one_or_many(&group.host, |h| JsonVal::Str(h.clone())),
                ),
                ("observed_at", JsonVal::Int(tai_ns_to_unix(group.observed))),
                (
                    "pace",
                    JsonVal::from_opt_static(derived.pace.map(Pace::label)),
                ),
                (
                    "pace_delta_points",
                    JsonVal::from_opt_f64(derived.pace_delta),
                ),
                (
                    "provider",
                    JsonVal::Str(provider_label(&group.provider_name, group.provider)),
                ),
                ("provider_id", JsonVal::Str(format!("{:x}", group.provider))),
                (
                    "remaining_percent",
                    JsonVal::one_or_many(&remaining, |v| JsonVal::Float(*v)),
                ),
                (
                    "resets_at",
                    JsonVal::one_or_many(&resets, |v| JsonVal::Int(*v)),
                ),
                (
                    "resets_at_text",
                    JsonVal::one_or_many(&resets_text, |s| JsonVal::Str(s.clone())),
                ),
                ("stale", JsonVal::Bool(derived.stale)),
                (
                    "used_percent",
                    JsonVal::one_or_many(&group.used_percent, |v| JsonVal::Float(*v)),
                ),
                (
                    "window_remaining_percent",
                    JsonVal::from_opt_f64(derived.elapsed.map(|e| 100.0 - e)),
                ),
                (
                    "window_remaining_secs",
                    JsonVal::from_opt_i64(derived.remaining_seconds),
                ),
                ("window_secs", JsonVal::Int(group.window_secs)),
            ])
        })
        .collect();

    let json_items = |items: &[PageItem]| -> JsonVal {
        JsonVal::Array(
            items
                .iter()
                .map(|item| {
                    JsonVal::Object(vec![
                        ("name", JsonVal::Str(item.name.clone())),
                        ("status", JsonVal::Str(item.status.clone())),
                    ])
                })
                .collect(),
        )
    };

    let statuses: Vec<JsonVal> = view
        .statuses
        .iter()
        .map(|status| {
            let age = status_age_seconds(view.now, status);
            JsonVal::Object(vec![
                ("age_secs", JsonVal::Int(age)),
                ("components_not_operational", json_items(&status.components)),
                (
                    "description",
                    JsonVal::one_or_many(&status.description, |s| JsonVal::Str(s.clone())),
                ),
                ("event", JsonVal::Str(format!("{:x}", status.event))),
                (
                    "host",
                    JsonVal::one_or_many(&status.host, |h| JsonVal::Str(h.clone())),
                ),
                ("incidents", json_items(&status.incidents)),
                (
                    "indicator",
                    JsonVal::one_or_many(&status.indicator, |s| JsonVal::Str(s.clone())),
                ),
                ("observed_at", JsonVal::Int(tai_ns_to_unix(status.observed))),
                (
                    "provider",
                    JsonVal::Str(provider_label(&status.provider_name, status.provider)),
                ),
                (
                    "provider_id",
                    JsonVal::Str(format!("{:x}", status.provider)),
                ),
                (
                    "source",
                    JsonVal::Str("provider's own status page".to_owned()),
                ),
                ("stale", JsonVal::Bool(age > STATUS_STALE_AFTER_SECONDS)),
            ])
        })
        .collect();

    let doc = JsonVal::Object(vec![
        ("examined", JsonVal::Usize(view.examined)),
        ("groups", JsonVal::Array(groups)),
        ("now", JsonVal::Int(tai_ns_to_unix(view.now))),
        ("pace_margin_points", JsonVal::Float(PACE_MARGIN_POINTS)),
        ("provider_status", JsonVal::Array(statuses)),
        ("shown", JsonVal::Usize(view.groups.len())),
        ("stale_after_secs", JsonVal::Int(STALE_AFTER_SECONDS)),
        (
            "status_error",
            JsonVal::from_opt_str(view.status_error.clone()),
        ),
        ("status_examined", JsonVal::Usize(view.status_examined)),
        (
            "status_stale_after_secs",
            JsonVal::Int(STATUS_STALE_AFTER_SECONDS),
        ),
    ]);
    doc.to_pretty_line()
}

fn record(host: &Host) -> Result<String, String> {
    host.only_arguments(&[
        "provider",
        "account",
        "window_secs",
        "used",
        "resets_at",
        "observed_at",
        "host",
        "bucket",
    ])?;
    let provider_arg = host
        .string("provider")?
        .ok_or_else(|| "missing required argument `provider`".to_owned())?;
    let account = host
        .string("account")?
        .ok_or_else(|| "missing required argument `account`".to_owned())?;
    let window_secs_i64 = host
        .integer("window_secs")?
        .ok_or_else(|| "missing required argument `window_secs`".to_owned())?;
    let window_secs = u64::try_from(window_secs_i64)
        .map_err(|_| "argument `window_secs` must be a non-negative integer".to_owned())?;
    let used_percent = host
        .number("used")?
        .ok_or_else(|| "missing required argument `used`".to_owned())?;
    let resets_at = host
        .integer("resets_at")?
        .ok_or_else(|| "missing required argument `resets_at`".to_owned())?;
    let observed_at = match host.integer("observed_at")? {
        Some(seconds) => seconds,
        None => tai_ns_to_unix(lower_of(host.now_tai()?)),
    };
    let obs_host = host
        .string("host")?
        .ok_or_else(|| "missing required argument `host`".to_owned())?;
    let bucket = host.string("bucket")?;

    let observation = Observation {
        provider: provider_id(&provider_arg)?,
        account,
        window_secs,
        used_percent,
        resets_at,
        observed_at,
        host: obs_host,
        bucket,
    };
    let (fragment, event) = observation_fragment(&observation)?;
    host.stage_fragment(QUOTA_SCOPE_ID, &fragment)?;

    let provider = known_provider_name(observation.provider)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{:x}", observation.provider));
    Ok(format!(
        "recorded {:x}: {provider} {}{} acct {} used {} resets {} observed {} host {}\n",
        event,
        format_window(observation.window_secs as i64),
        bucket_label(observation.bucket.as_deref()),
        short_account(&observation.account),
        format_percent(observation.used_percent),
        format_instant(observation.resets_at),
        format_instant(observation.observed_at),
        observation.host.trim(),
    ))
}

fn show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["json"])?;
    let as_json = host.flag("json")?.unwrap_or(false);
    let now = lower_of(host.now_tai()?);
    let facts = host.facts(QUOTA_SCOPE_ID);
    let texts = host.texts();
    let view = view_at(&facts, &texts, now)?;
    if as_json {
        Ok(render_show_json(&view))
    } else {
        Ok(render_show_text(&view))
    }
}

fn history(host: &Host) -> Result<String, String> {
    host.only_arguments(&["since", "until"])?;
    let since = host
        .integer("since")?
        .ok_or_else(|| "missing required argument `since`".to_owned())?;
    let until = host
        .integer("until")?
        .ok_or_else(|| "missing required argument `until`".to_owned())?;
    if since >= until {
        return Err("since must be before until".to_owned());
    }

    let min = unix_point(since);
    let mut max = unix_point(until);
    let encoded_lower = u128::from_be_bytes(max.raw[..16].try_into().unwrap());
    let below_until = encoded_lower
        .checked_sub(1)
        .ok_or_else(|| "until precedes the supported time range".to_owned())?;
    max.raw[..16].copy_from_slice(&below_until.to_be_bytes());
    max.raw[16..].fill(255);

    let facts = host.facts(QUOTA_SCOPE_ID);
    let texts = host.texts();
    let matched = find!(
        (event: Id, provider: Id, account: TextHandle, window: i128, observed: Lower),
        and!(
            pattern!(&facts, [{ ?event @
                metadata::tag: &KIND_QUOTA_OBSERVATION,
                attrs::provider: ?provider,
                attrs::account: ?account,
                attrs::window: ?window,
                metadata::created_at: ?observed,
            }]),
            value_range(observed, min, max),
        )
    );

    let mut rows = Vec::new();
    for row in group_observations(&facts, matched) {
        let event = row.event;
        let key = row.key;
        let (used_percent, resets_at) = reading_values(&facts, event);
        let mut obs_hosts = find!(
            h: TextHandle,
            pattern!(&facts, [{ event @ attrs::host: ?h }])
        )
        .map(|h| read_text(&texts, h, "host"))
        .collect::<Result<Vec<_>, _>>()?;
        obs_hosts.sort();
        rows.push(QuotaGroup {
            event,
            provider: key.provider,
            provider_name: provider_name(&facts, &texts, key.provider)?,
            account: read_text(&texts, key.account, "account")?,
            window_secs: i64::try_from(key.window / NANOS_PER_SECOND).unwrap_or(i64::MAX),
            bucket: key
                .bucket
                .map(|handle| read_text(&texts, handle, "bucket"))
                .transpose()?,
            observed: row.observed,
            used_percent,
            resets_at,
            host: obs_hosts,
        });
    }
    rows.sort_by(|a, b| {
        (
            a.observed,
            a.event,
            a.provider,
            &a.account,
            a.window_secs,
            &a.bucket,
        )
            .cmp(&(
                b.observed,
                b.event,
                b.provider,
                &b.account,
                b.window_secs,
                &b.bucket,
            ))
    });
    let observations = rows
        .iter()
        .map(|row| row.event)
        .collect::<BTreeSet<_>>()
        .len();

    let json_rows: Vec<JsonVal> = rows
        .iter()
        .map(|row| {
            JsonVal::Object(vec![
                ("account", JsonVal::Str(row.account.clone())),
                ("bucket", JsonVal::from_opt_str(row.bucket.clone())),
                ("event", JsonVal::Str(format!("{:x}", row.event))),
                (
                    "host",
                    JsonVal::Array(row.host.iter().map(|h| JsonVal::Str(h.clone())).collect()),
                ),
                ("observed_at", JsonVal::Int(tai_ns_to_unix(row.observed))),
                ("provider", JsonVal::from_opt_str(row.provider_name.clone())),
                ("provider_id", JsonVal::Str(format!("{:x}", row.provider))),
                (
                    "resets_at",
                    JsonVal::Array(
                        row.resets_at
                            .iter()
                            .map(|at| JsonVal::Int(tai_ns_to_unix(*at)))
                            .collect(),
                    ),
                ),
                (
                    "used_percent",
                    JsonVal::Array(
                        row.used_percent
                            .iter()
                            .map(|u| JsonVal::Float(*u))
                            .collect(),
                    ),
                ),
                ("window_secs", JsonVal::Int(row.window_secs)),
            ])
        })
        .collect();

    let doc = JsonVal::Object(vec![
        (
            "note",
            JsonVal::Str(
                "Recorded readings, not usage totals. Missing observations are not zero usage. \
                 Compare only within the same provider/account/window/bucket/reset cohort; do not \
                 sum overlapping allowances."
                    .to_owned(),
            ),
        ),
        ("observations", JsonVal::Usize(observations)),
        ("rows", JsonVal::Array(json_rows)),
        ("since_inclusive", JsonVal::Int(since)),
        ("until_exclusive", JsonVal::Int(until)),
    ]);
    Ok(doc.to_pretty_line())
}
