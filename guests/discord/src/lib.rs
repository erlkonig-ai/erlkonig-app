//! Pure-pile Discord faculty tools (`discord_auth_status`, `discord_search`, `discord_read`,
//! `discord_say`, `discord_exclusive_status`, `discord_exclusive_end`) as a
//! native Rust guest.
//!
//! Leaves Discord REST/Gateway tools (`discord_pull`, `discord_send`,
//! `discord_channels_list`), Secrets-opening `discord_auth_set`, wait-loop
//! `discord_exclusive_request`, and WeMM
//! `discord_similar` on built-in Rust.
//!
//! Compiles `faculties/src/schemas/discord.rs`,
//! `faculties/src/schemas/blockdag.rs`, and
//! `faculties/src/schemas/relations.rs` directly via `#[path]` (zero new
//! `RustDepKit` crates) and requires only the exact collection roles each tool
//! touches (`DISCORD`, plus `RELATIONS` for `discord_exclusive_status` and
//! `discord_exclusive_end`; never `SECRETS`). Preserves exact open-world
//! message selection, divergent/alternative version labelling, reply snippets,
//! attachment residency rendering, pure-Rust UTC/ISO-8601 conversion matching
//! `hifitime` 4.3.3, strict-complete `discord_exclusive_end` with idempotent
//! repeat no-ops, tolerant partial-cover reads, and byte-for-byte presentation
//! parity with hosted `faculties::discord::mcp::Discord`.

use std::collections::{BTreeMap, BTreeSet};

use anybytes::View;
use erlkonig_guest::{Host, HostTexts};
use triblespace::core::blob::IntoBlob;
use triblespace::core::id::{ExclusiveId, Id};
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{entity, exists, find, id_hex, pattern};
use triblespace::prelude::{
    blobencodings::{RawBytes, UTF8String},
    inlineencodings::{Handle, NsTAIInterval},
    Fragment, Inline, TryFromInline,
};

mod schemas {
    pub mod archive {
        pub mod archive {
            use triblespace::macros::id_hex;
            use triblespace::prelude::*;
            attributes! {
                "0D9195A7B1B20DE312A08ECE39168079" unsafe as pub reply_to: inlineencodings::GenId;
                "838CC157FFDD37C6AC7CC5A472E43ADB" unsafe as pub author: inlineencodings::GenId;
                "76ED22B5BBB68EC6418DE2B6234EA5FB" unsafe as pub edited_at: inlineencodings::NsTAIInterval;
                "E63EE961ABDB1D1BEC0789FDAFFB9501" unsafe as pub author_name: inlineencodings::Handle<blobencodings::UTF8String>;
                "ACF09FF3D62B73983A222313FF0C52D2" unsafe as pub content: inlineencodings::Handle<blobencodings::UTF8String>;
                "8334E282F24A4C7779C8899191B29E00" unsafe as pub attachment: inlineencodings::GenId;
                "983BE64C7663D4DFBF7F227BA6D32634" unsafe as pub attachment_file: inlineencodings::GenId;
                "9ADD88D3FFD9E4F91E0DC08126D9180A" unsafe as pub attachment_name: inlineencodings::Handle<blobencodings::UTF8String>;
            }
            #[allow(non_upper_case_globals)]
            pub const kind_message: Id = id_hex!("1A0841C92BBDA0A26EA9A8252D6ECD9B");
        }
    }
}

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/discord.rs"]
mod discord_schema;

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/blockdag.rs"]
mod blockdag_schema;

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/relations.rs"]
mod relations_schema;

mod files_schema {
    pub mod file {
        use triblespace::prelude::*;
        attributes! {
            "C1E3A12230595280F22ABEB8733D082C" unsafe as pub content:
                inlineencodings::Handle<blobencodings::RawBytes>;
        }
    }
}

use blockdag_schema::content_fact;
use discord_schema::{discord, DEFAULT_SCOPE_ID as DISCORD_SCOPE_ID};
use files_schema::file as file_attrs;
use relations_schema::{
    lifecycle, profile, DEFAULT_SCOPE_ID as RELATIONS_SCOPE_ID, KIND_PERSON_ID,
    KIND_PERSON_LIFECYCLE, KIND_PERSON_PROFILE,
};
use schemas::archive::archive;

type TextHandle = Inline<Handle<UTF8String>>;
type ContentHandle = Inline<Handle<RawBytes>>;

const REPLY_SNIPPET_CHARS: usize = 60;
const NANOS_PER_SECOND: i128 = 1_000_000_000;
const SECS_PER_DAY: i128 = 86_400;
const UNIX_DAYS_1900_01_01: i128 = -25_567;

/// IERS UTC -> TAI integer leap-second transitions since 1972-01-01, matching
/// `hifitime` 4.3.3.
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
    "erlkonig_discord_auth_status" => auth_status,
    "erlkonig_discord_read" => read_messages,
    "erlkonig_discord_say" => say,
    "erlkonig_discord_exclusive_status" => exclusive_status,
    "erlkonig_discord_exclusive_end" => exclusive_end,
    "erlkonig_discord_search" => search,
}

// ---------------------------------------------------------------------------
// Generic helpers & pure-Rust TAI <-> UTC Gregorian conversion
// ---------------------------------------------------------------------------

fn finish_lines(lines: Vec<String>) -> String {
    if lines.is_empty() {
        String::new()
    } else {
        let mut out = lines.join("\n");
        out.push('\n');
        out
    }
}

fn hex_encode_upper(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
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

fn fmt_ids(ids: &[Id]) -> String {
    ids.iter()
        .map(|id| format!("{id:x}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn require_role(host: &Host, role: Id, label: &str) -> Result<(), String> {
    if !host.role_present(role)? {
        return Err(format!("workspace collection role {label} is unconfigured"));
    }
    Ok(())
}

fn validate_snowflake(raw: &str) -> Result<u64, String> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("snowflake must contain only decimal digits".to_owned());
    }
    let value = raw
        .parse::<u64>()
        .map_err(|_| format!("snowflake '{raw}' is outside u64"))?;
    if value == 0 || value.to_string() != raw {
        return Err("snowflake must be a canonical positive u64".to_owned());
    }
    Ok(value)
}

fn read_text(texts: &HostTexts<'_>, handle: TextHandle, label: &str) -> Result<String, String> {
    let view: View<str> = texts
        .get(handle)
        .map_err(|e| format!("read {label} blob {}: {e}", hex_encode_upper(&handle.raw)))?;
    Ok(view.to_string())
}

fn try_read_text(texts: &HostTexts<'_>, handle: TextHandle) -> Result<Option<String>, String> {
    let Some(bytes) = texts
        .try_get_raw(handle.raw)
        .map_err(|e| format!("probe blob {}: {e}", hex_encode_upper(&handle.raw)))?
    else {
        return Ok(None);
    };
    Ok(std::str::from_utf8(bytes.as_ref()).ok().map(str::to_owned))
}

fn readable(texts: &HostTexts<'_>, handle: TextHandle, what: &str, label: &str) -> String {
    match try_read_text(texts, handle) {
        Ok(Some(text)) => text,
        Ok(None) => format!(
            "({what} {} unreadable: read {label} blob {}: missing blob)",
            hex_encode_upper(&handle.raw),
            hex_encode_upper(&handle.raw)
        ),
        Err(error) => format!(
            "({what} {} unreadable: {})",
            hex_encode_upper(&handle.raw),
            error.replace('\n', " ")
        ),
    }
}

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
/// matching `hifitime` 4.3.3 `to_gregorian_str(TimeScale::UTC)`.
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

fn format_utc_tai_ns(tai_ns: i128) -> String {
    let (unix_secs, nanos) = tai_ns_to_utc(tai_ns);
    let days = unix_secs.div_euclid(SECS_PER_DAY);
    let secs_of_day = unix_secs.rem_euclid(SECS_PER_DAY) as u32;
    let (y, mm, dd) = civil_from_unix_days(days);
    let hh = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let s = secs_of_day % 60;
    if nanos == 0 {
        format!("{y:04}-{mm:02}-{dd:02}T{hh:02}:{min:02}:{s:02} UTC")
    } else {
        format!("{y:04}-{mm:02}-{dd:02}T{hh:02}:{min:02}:{s:02}.{nanos:09} UTC")
    }
}

fn interval_key(interval: Inline<NsTAIInterval>) -> i128 {
    let (lower, _): (i128, i128) = interval.try_from_inline().expect("valid TAI interval");
    lower
}

fn format_interval(interval: Inline<NsTAIInterval>) -> String {
    format_utc_tai_ns(interval_key(interval))
}

fn parse_u32_exact(s: &str, len: usize) -> Option<u32> {
    if s.len() != len || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Parse ISO-8601 / RFC-3339 timestamps matching `hifitime::Epoch::from_gregorian_str`
/// (including `Z`, `±HH:MM`, ` UTC`, ` TAI`, fractional seconds, and date-only `YYYY-MM-DD`).
fn parse_iso8601_tai_ns(raw: &str) -> Result<i128, String> {
    let s = raw.trim();
    if s.len() < 10 {
        return Err(format!("parse ISO8601 '{raw}': too short"));
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return Err(format!("parse ISO8601 '{raw}': invalid date separator"));
    }
    let year = parse_u32_exact(&s[0..4], 4)
        .ok_or_else(|| format!("parse ISO8601 '{raw}': invalid year"))? as i32;
    let month = parse_u32_exact(&s[5..7], 2)
        .ok_or_else(|| format!("parse ISO8601 '{raw}': invalid month"))? as u8;
    let day = parse_u32_exact(&s[8..10], 2)
        .ok_or_else(|| format!("parse ISO8601 '{raw}': invalid day"))? as u8;
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return Err(format!("parse ISO8601 '{raw}': invalid calendar date"));
    }
    let rest = &s[10..];
    if rest.is_empty() {
        let unix_secs = days_from_civil_unix(year, month, day) * SECS_PER_DAY;
        return Ok(unix_to_tai_ns(unix_secs, 0));
    }
    let rest = rest
        .strip_prefix('T')
        .or_else(|| rest.strip_prefix('t'))
        .or_else(|| rest.strip_prefix(' '))
        .ok_or_else(|| format!("parse ISO8601 '{raw}': expected time separator"))?;
    if rest.len() < 8 || rest.as_bytes()[2] != b':' || rest.as_bytes()[5] != b':' {
        return Err(format!("parse ISO8601 '{raw}': invalid time"));
    }
    let hour = parse_u32_exact(&rest[0..2], 2)
        .ok_or_else(|| format!("parse ISO8601 '{raw}': invalid hour"))?;
    let minute = parse_u32_exact(&rest[3..5], 2)
        .ok_or_else(|| format!("parse ISO8601 '{raw}': invalid minute"))?;
    let second = parse_u32_exact(&rest[6..8], 2)
        .ok_or_else(|| format!("parse ISO8601 '{raw}': invalid second"))?;
    if hour > 23 || minute > 59 || second > 60 {
        return Err(format!("parse ISO8601 '{raw}': time out of range"));
    }
    let mut tail = &rest[8..];
    let mut nanos: u32 = 0;
    if let Some(after_dot) = tail.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 {
            return Err(format!("parse ISO8601 '{raw}': empty fractional seconds"));
        }
        let frac = &after_dot[..frac_len];
        let mut scaled = 0u32;
        for (i, b) in frac.bytes().take(9).enumerate() {
            let digit = u32::from(b - b'0');
            scaled += digit * 10u32.pow(8 - i as u32);
        }
        nanos = scaled;
        tail = &after_dot[frac_len..];
    }
    let tail = tail.trim();
    if tail.eq_ignore_ascii_case("TAI") {
        let tai_secs = days_since_1900(year, month, day) * SECS_PER_DAY
            + i128::from(hour) * 3600
            + i128::from(minute) * 60
            + i128::from(second);
        return Ok(tai_secs * NANOS_PER_SECOND + i128::from(nanos));
    }
    let offset_secs: i128 =
        if tail.is_empty() || tail.eq_ignore_ascii_case("Z") || tail.eq_ignore_ascii_case("UTC") {
            0
        } else if let Some(sign) = tail
            .as_bytes()
            .first()
            .copied()
            .filter(|&b| b == b'+' || b == b'-')
        {
            let off = &tail[1..];
            let (oh, om) = if off.len() == 5 && off.as_bytes()[2] == b':' {
                (
                    parse_u32_exact(&off[0..2], 2)
                        .ok_or_else(|| format!("parse ISO8601 '{raw}': invalid offset hour"))?,
                    parse_u32_exact(&off[3..5], 2)
                        .ok_or_else(|| format!("parse ISO8601 '{raw}': invalid offset minute"))?,
                )
            } else if off.len() == 4 {
                (
                    parse_u32_exact(&off[0..2], 2)
                        .ok_or_else(|| format!("parse ISO8601 '{raw}': invalid offset hour"))?,
                    parse_u32_exact(&off[2..4], 2)
                        .ok_or_else(|| format!("parse ISO8601 '{raw}': invalid offset minute"))?,
                )
            } else {
                return Err(format!("parse ISO8601 '{raw}': invalid timezone offset"));
            };
            if oh > 23 || om > 59 {
                return Err(format!(
                    "parse ISO8601 '{raw}': timezone offset out of range"
                ));
            }
            let secs = i128::from(oh) * 3600 + i128::from(om) * 60;
            if sign == b'+' {
                secs
            } else {
                -secs
            }
        } else {
            return Err(format!(
                "parse ISO8601 '{raw}': unsupported timezone '{tail}'"
            ));
        };

    let unix_secs = days_from_civil_unix(year, month, day) * SECS_PER_DAY
        + i128::from(hour) * 3600
        + i128::from(minute) * 60
        + i128::from(second)
        - offset_secs;
    Ok(unix_to_tai_ns(unix_secs, nanos))
}

// ---------------------------------------------------------------------------
// Relations person resolution & label lookup
// ---------------------------------------------------------------------------

mod relations {
    use super::{
        fmt_ids, hex_encode, lifecycle, profile, try_read_text, TextHandle, KIND_PERSON_ID,
        KIND_PERSON_LIFECYCLE, KIND_PERSON_PROFILE,
    };
    use anybytes::View;
    use erlkonig_guest::HostTexts;
    use std::collections::BTreeSet;
    use triblespace::core::id::Id;
    use triblespace::core::metadata;
    use triblespace::core::query::TriblePattern;
    use triblespace::core::repo::BlobStoreGet;
    use triblespace::macros::{find, pattern};

    enum Head {
        Missing,
        Unique(Id),
        Forked(Vec<Id>),
    }

    pub enum SelectorOutcome {
        Missing,
        Unique(Id),
        Ambiguous(Vec<Id>),
        Forked { forked: Vec<Id>, settled: Vec<Id> },
        Invalid(String),
    }

    impl SelectorOutcome {
        pub fn require_unique(self, kind: &str, input: &str) -> Result<Id, String> {
            match self {
                Self::Unique(id) => Ok(id),
                Self::Missing => Err(format!("no {kind} matches '{input}'")),
                Self::Ambiguous(ids) => Err(format!(
                    "multiple {kind}s match '{input}': {}",
                    fmt_ids(&ids)
                )),
                Self::Forked { forked, settled } => {
                    let mut message = format!(
                        "cannot resolve {kind} '{input}': unreconciled {kind} state on {}",
                        fmt_ids(&forked)
                    );
                    if !settled.is_empty() {
                        message.push_str(&format!(
                            " (also matched, but not selectable while the fork stands: {})",
                            fmt_ids(&settled)
                        ));
                    }
                    Err(message)
                }
                Self::Invalid(reason) => {
                    Err(format!("invalid {kind} selector '{input}': {reason}"))
                }
            }
        }
    }

    fn head_from(ids: BTreeSet<Id>, superseded: BTreeSet<Id>) -> Head {
        let heads: Vec<Id> = ids.difference(&superseded).copied().collect();
        match heads.as_slice() {
            [] => Head::Missing,
            [head] => Head::Unique(*head),
            _ => Head::Forked(heads),
        }
    }

    fn lookup_key(value: &str) -> String {
        value.trim().to_ascii_lowercase()
    }

    fn person_anchors<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
        find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: &KIND_PERSON_ID }])).collect()
    }

    fn profile_head<P: TriblePattern>(facts: &P, person: Id) -> Head {
        let ids: BTreeSet<Id> = find!(
            id: Id,
            pattern!(facts, [{ ?id @
                metadata::tag: &KIND_PERSON_PROFILE,
                profile::of: person,
                metadata::name: _?label,
            }])
        )
        .collect();
        let superseded: BTreeSet<Id> = find!(
            predecessor: Id,
            pattern!(facts, [{ _?id @
                metadata::tag: &KIND_PERSON_PROFILE,
                profile::of: person,
                metadata::name: _?label,
                metadata::supersedes: ?predecessor,
            }])
        )
        .collect();
        head_from(ids, superseded)
    }

    fn profile_label_and_aliases<P: TriblePattern>(
        facts: &P,
        id: Id,
    ) -> Result<(TextHandle, Vec<TextHandle>), String> {
        let (_, label) = find!(
            (person: Id, label: TextHandle),
            pattern!(facts, [{ id @
                metadata::tag: &KIND_PERSON_PROFILE,
                profile::of: ?person,
                metadata::name: ?label,
            }])
        )
        .min_by(|(lp, ll), (rp, rl)| lp.cmp(rp).then_with(|| ll.raw.cmp(&rl.raw)))
        .ok_or_else(|| format!("Relations entity {id:x} has no decodable profile projection"))?;
        let mut aliases: Vec<TextHandle> =
            find!(v: TextHandle, pattern!(facts, [{ id @ profile::alias: ?v }])).collect();
        aliases.sort_by_key(|v| v.raw);
        aliases.dedup_by_key(|v| v.raw);
        Ok((label, aliases))
    }

    fn lifecycle_head<P: TriblePattern>(facts: &P, person: Id) -> Head {
        let ids: BTreeSet<Id> = find!(
            id: Id,
            pattern!(facts, [{ ?id @
                metadata::tag: &KIND_PERSON_LIFECYCLE,
                lifecycle::of: person,
                lifecycle::retired: _?retired,
            }])
        )
        .collect();
        let superseded: BTreeSet<Id> = find!(
            predecessor: Id,
            pattern!(facts, [{ _?id @
                metadata::tag: &KIND_PERSON_LIFECYCLE,
                lifecycle::of: person,
                lifecycle::retired: _?retired,
                metadata::supersedes: ?predecessor,
            }])
        )
        .collect();
        head_from(ids, superseded)
    }

    fn lifecycle_retired<P: TriblePattern>(facts: &P, id: Id) -> Result<bool, String> {
        find!(
            (person: Id, retired: bool),
            pattern!(facts, [{ id @
                metadata::tag: &KIND_PERSON_LIFECYCLE,
                lifecycle::of: ?person,
                lifecycle::retired: ?retired,
            }])
        )
        .min_by(|(lp, lr), (rp, rr)| lp.cmp(rp).then_with(|| lr.cmp(rr)))
        .map(|(_, retired)| retired)
        .ok_or_else(|| format!("Relations entity {id:x} has no decodable lifecycle projection"))
    }

    fn retired_verdict<P: TriblePattern>(
        facts: &P,
        person: Id,
        state: &Head,
    ) -> Result<Option<bool>, String> {
        match state {
            Head::Unique(id) => Ok(Some(lifecycle_retired(facts, *id)?)),
            Head::Forked(heads) => {
                let mut values = BTreeSet::new();
                for &id in heads {
                    values.insert(lifecycle_retired(facts, id)?);
                }
                Ok(match values.len() {
                    1 => values.into_iter().next(),
                    _ => None,
                })
            }
            Head::Missing => Err(format!("person {person:x} has no lifecycle snapshot")),
        }
    }

    fn load_text<Store: BlobStoreGet + ?Sized>(
        reader: &Store,
        handle: TextHandle,
    ) -> Result<String, String> {
        let view: View<str> = reader.get(handle).map_err(|e| {
            format!(
                "read Relations text payload {}: {e}",
                hex_encode(&handle.raw)
            )
        })?;
        Ok(view.to_string())
    }

    fn profile_matches<Store: BlobStoreGet + ?Sized>(
        reader: &Store,
        label: TextHandle,
        aliases: &[TextHandle],
        key: &str,
    ) -> Result<bool, String> {
        if lookup_key(&load_text(reader, label)?) == key {
            return Ok(true);
        }
        for &alias in aliases {
            if lookup_key(&load_text(reader, alias)?) == key {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn id_candidates(input: &str, anchors: &BTreeSet<Id>) -> (bool, BTreeSet<Id>) {
        if input.len() >= 4 && input.bytes().all(|b| b.is_ascii_hexdigit()) {
            if input.len() == 32 {
                let exact = Id::from_hex(input)
                    .filter(|id| anchors.contains(id))
                    .into_iter()
                    .collect();
                return (true, exact);
            }
            if input.len() < 32 {
                return (
                    false,
                    anchors
                        .iter()
                        .copied()
                        .filter(|id| format!("{id:x}").starts_with(input))
                        .collect(),
                );
            }
        }
        (false, BTreeSet::new())
    }

    fn selector_outcome(
        settled: BTreeSet<Id>,
        forked: BTreeSet<Id>,
        retired: BTreeSet<Id>,
    ) -> SelectorOutcome {
        if !forked.is_empty() {
            return SelectorOutcome::Forked {
                forked: forked.into_iter().collect(),
                settled: settled.into_iter().collect(),
            };
        }
        let settled: Vec<Id> = settled.into_iter().collect();
        match settled.as_slice() {
            [] if !retired.is_empty() => SelectorOutcome::Invalid(format!(
                "the only match is retired and therefore not addressable: {} (`relations unretire` to restore it)",
                fmt_ids(&retired.into_iter().collect::<Vec<_>>())
            )),
            [] => SelectorOutcome::Missing,
            [id] => SelectorOutcome::Unique(*id),
            ids => SelectorOutcome::Ambiguous(ids.to_vec()),
        }
    }

    pub fn resolve_active_person<Store, P>(
        reader: &Store,
        facts: &P,
        input: &str,
    ) -> Result<Id, String>
    where
        Store: BlobStoreGet + ?Sized,
        P: TriblePattern,
    {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return SelectorOutcome::Invalid("empty selector".to_owned())
                .require_unique("person", input);
        }
        let anchors = person_anchors(facts);
        let normalized = trimmed.to_ascii_lowercase();
        let (exact_id, id_matches) = id_candidates(&normalized, &anchors);
        if exact_id && id_matches.is_empty() {
            return SelectorOutcome::Missing.require_unique("person", input);
        }

        let key = lookup_key(trimmed);
        let mut settled = BTreeSet::new();
        let mut forked = BTreeSet::new();
        let mut retired = BTreeSet::new();
        for person in anchors {
            if exact_id && !id_matches.contains(&person) {
                continue;
            }
            let profile_state = profile_head(facts, person);
            if matches!(profile_state, Head::Missing) {
                return Err(format!("person {person:x} has no profile snapshot"));
            }
            let label_matches = id_matches.contains(&person)
                || match &profile_state {
                    Head::Unique(id) => {
                        let (label, aliases) = profile_label_and_aliases(facts, *id)?;
                        profile_matches(reader, label, &aliases, &key)?
                    }
                    Head::Forked(heads) => {
                        let mut matched = false;
                        for &head in heads {
                            let (label, aliases) = profile_label_and_aliases(facts, head)?;
                            if profile_matches(reader, label, &aliases, &key)? {
                                matched = true;
                                break;
                            }
                        }
                        matched
                    }
                    Head::Missing => false,
                };
            if !label_matches {
                continue;
            }
            let lifecycle_state = lifecycle_head(facts, person);
            let retired_state = retired_verdict(facts, person, &lifecycle_state)?;
            if retired_state == Some(true) {
                retired.insert(person);
                continue;
            }
            if matches!(profile_state, Head::Forked(_)) || retired_state.is_none() {
                forked.insert(person);
                continue;
            }
            settled.insert(person);
        }
        selector_outcome(settled, forked, retired).require_unique("person", input)
    }

    /// A person's current Relations label, or `{person:X}` when no settled
    /// profile or text reads (non-poisoning via `OP_TRY_GET_BLOB`).
    pub fn person_label<P: TriblePattern>(texts: &HostTexts<'_>, facts: &P, person: Id) -> String {
        if let Head::Unique(id) = profile_head(facts, person) {
            if let Ok((label, _)) = profile_label_and_aliases(facts, id) {
                if let Ok(Some(text)) = try_read_text(texts, label) {
                    return text;
                }
            }
        }
        format!("{person:X}")
    }
}

// ---------------------------------------------------------------------------
// Discord domain projections (matching faculties/src/discord.rs & operations.rs)
// ---------------------------------------------------------------------------

fn channel_fragment(external_id: &str) -> Result<Fragment, String> {
    validate_snowflake(external_id).map_err(|e| format!("invalid Discord channel id: {e}"))?;
    Ok(entity! { _ @
        metadata::tag: discord::kind_channel,
        discord::channel_id: external_id.to_owned(),
    })
}

fn guild_fragment(external_id: &str) -> Result<Fragment, String> {
    validate_snowflake(external_id).map_err(|e| format!("invalid Discord guild id: {e}"))?;
    Ok(entity! { _ @
        metadata::tag: discord::kind_guild,
        discord::guild_id: external_id.to_owned(),
    })
}

fn joined_labels(values: BTreeMap<Id, BTreeSet<String>>) -> BTreeMap<Id, String> {
    values
        .into_iter()
        .map(|(id, values)| (id, values.into_iter().collect::<Vec<_>>().join(" / ")))
        .collect()
}

fn user_labels<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
) -> Result<BTreeMap<Id, String>, String> {
    let mut names: BTreeMap<Id, BTreeSet<String>> = BTreeMap::new();
    for (user, handle) in find!(
        (user: Id, handle: TextHandle),
        pattern!(facts, [{
            _?profile @
            metadata::tag: discord::kind_user_profile,
            discord::user: ?user,
            archive::author_name: ?handle,
        }])
    ) {
        names.entry(user).or_default().insert(read_text(
            texts,
            handle,
            "Discord observed user name",
        )?);
    }

    let mut external: BTreeMap<Id, BTreeSet<String>> = BTreeMap::new();
    for (user, handle) in find!(
        (user: Id, handle: TextHandle),
        pattern!(facts, [{
            ?user @
            metadata::tag: discord::kind_user,
            discord::user_id: ?handle,
        }])
    ) {
        external
            .entry(user)
            .or_default()
            .insert(read_text(texts, handle, "Discord user id")?);
    }

    let mut labels = joined_labels(external);
    labels.extend(joined_labels(names));
    Ok(labels)
}

fn channel_labels<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
) -> Result<BTreeMap<Id, String>, String> {
    let mut values: BTreeMap<Id, BTreeSet<String>> = BTreeMap::new();
    for (channel, handle) in find!(
        (channel: Id, handle: TextHandle),
        pattern!(facts, [{
            ?channel @
            metadata::tag: discord::kind_channel,
            discord::channel_id: ?handle,
        }])
    ) {
        values
            .entry(channel)
            .or_default()
            .insert(read_text(texts, handle, "Discord channel id")?);
    }
    Ok(joined_labels(values))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Presence {
    Joined,
    Left,
}

impl Presence {
    fn tag(self) -> Id {
        match self {
            Self::Joined => discord::kind_voice_joined,
            Self::Left => discord::kind_voice_left,
        }
    }

    fn verb(self) -> &'static str {
        match self {
            Self::Joined => "joined",
            Self::Left => "left",
        }
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct RequiredMessageFields {
    anchor: Id,
    content: TextHandle,
    author: Id,
    created_at: Inline<NsTAIInterval>,
    channel: Id,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct SemanticState {
    fields: RequiredMessageFields,
    edited_at: BTreeSet<Inline<NsTAIInterval>>,
    reply_to: BTreeSet<Id>,
    attachments: BTreeSet<Id>,
}

impl SemanticState {
    fn version_key(&self) -> i128 {
        self.edited_at
            .iter()
            .map(|at| interval_key(*at))
            .max()
            .unwrap_or_else(|| interval_key(self.fields.created_at))
    }
}

struct SelectedMessageVersion {
    observation: Id,
    anchor: Id,
    content: TextHandle,
    author: Id,
    created_at: Inline<NsTAIInterval>,
    edited_at: BTreeSet<Inline<NsTAIInterval>>,
    channel: Id,
    reply_to: BTreeSet<Id>,
    attachments: BTreeSet<Id>,
    presence: Option<Presence>,
    variant_index: usize,
    variant_count: usize,
    alternative_index: usize,
    alternative_count: usize,
}

fn select_messages<P: TriblePattern>(
    facts: &P,
    channel_filter: Option<Id>,
    since_key: Option<i128>,
) -> Vec<SelectedMessageVersion> {
    let mut required: BTreeMap<Id, BTreeSet<RequiredMessageFields>> = BTreeMap::new();
    for tag in [archive::kind_message, discord::kind_exclusive_message] {
        for (observation, anchor, content, author, created_at, channel) in find!(
            (
                observation: Id,
                anchor: Id,
                content: TextHandle,
                author: Id,
                created_at: Inline<NsTAIInterval>,
                channel: Id,
            ),
            pattern!(facts, [{
                ?observation @
                metadata::tag: &tag,
                discord::message: ?anchor,
                archive::content: ?content,
                archive::author: ?author,
                metadata::created_at: ?created_at,
                discord::channel: ?channel,
            }])
        ) {
            required
                .entry(observation)
                .or_default()
                .insert(RequiredMessageFields {
                    anchor,
                    content,
                    author,
                    created_at,
                    channel,
                });
        }
    }

    let mut edits: BTreeMap<Id, BTreeSet<Inline<NsTAIInterval>>> = BTreeMap::new();
    for (observation, edited_at) in find!(
        (observation: Id, edited_at: Inline<NsTAIInterval>),
        pattern!(facts, [{
            ?observation @
            metadata::tag: archive::kind_message,
            archive::edited_at: ?edited_at,
        }])
    ) {
        edits.entry(observation).or_default().insert(edited_at);
    }

    let mut replies: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
    for (observation, reply_to) in find!(
        (observation: Id, reply_to: Id),
        pattern!(facts, [{
            ?observation @
            metadata::tag: archive::kind_message,
            archive::reply_to: ?reply_to,
        }])
    ) {
        replies.entry(observation).or_default().insert(reply_to);
    }

    let mut attachments: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
    for (observation, attachment) in find!(
        (observation: Id, attachment: Id),
        pattern!(facts, [{
            ?observation @
            metadata::tag: archive::kind_message,
            archive::attachment: ?attachment,
        }])
    ) {
        attachments
            .entry(observation)
            .or_default()
            .insert(attachment);
    }

    let mut presences: BTreeMap<Id, Presence> = BTreeMap::new();
    for presence in [Presence::Joined, Presence::Left] {
        let tag = presence.tag();
        for anchor in find!(anchor: Id, pattern!(facts, [{ ?anchor @ metadata::tag: &tag }])) {
            presences.insert(anchor, presence);
        }
    }

    let mut by_anchor: BTreeMap<Id, BTreeMap<SemanticState, BTreeSet<Id>>> = BTreeMap::new();
    let mut versions: BTreeMap<(Id, Id), i128> = BTreeMap::new();
    for (observation, candidates) in required {
        let edited_at = edits.remove(&observation).unwrap_or_default();
        let reply_to = replies.remove(&observation).unwrap_or_default();
        let attachments = attachments.remove(&observation).unwrap_or_default();
        for fields in candidates {
            let anchor = fields.anchor;
            let state = SemanticState {
                fields,
                edited_at: edited_at.clone(),
                reply_to: reply_to.clone(),
                attachments: attachments.clone(),
            };
            let version = versions.entry((anchor, observation)).or_insert(i128::MIN);
            *version = (*version).max(state.version_key());
            by_anchor
                .entry(anchor)
                .or_default()
                .entry(state)
                .or_default()
                .insert(observation);
        }
    }

    let mut selected = Vec::new();
    for (anchor, states) in by_anchor {
        let version = |observation: &Id| versions[&(anchor, *observation)];
        let maximal_time = states
            .values()
            .flatten()
            .map(version)
            .max()
            .expect("message anchor group is non-empty");
        let maximal = states
            .into_iter()
            .filter(|(_, observations)| {
                observations
                    .iter()
                    .any(|observation| version(observation) == maximal_time)
            })
            .collect::<Vec<_>>();
        let variant_count = maximal.len();
        let reported = maximal
            .iter()
            .map(|(_, observations)| {
                *observations
                    .iter()
                    .find(|observation| version(observation) == maximal_time)
                    .expect("a shown state has a latest observation")
            })
            .collect::<Vec<_>>();
        let alternative = |variant_index: usize| {
            let observation = reported[variant_index];
            let index = reported[..variant_index]
                .iter()
                .filter(|other| **other == observation)
                .count();
            let count = reported
                .iter()
                .filter(|other| **other == observation)
                .count();
            (observation, index, count)
        };
        for (variant_index, (state, _)) in maximal.into_iter().enumerate() {
            let (observation, alternative_index, alternative_count) = alternative(variant_index);
            if channel_filter.is_some_and(|channel| state.fields.channel != channel) {
                continue;
            }
            if since_key.is_some_and(|floor| interval_key(state.fields.created_at) < floor) {
                continue;
            }
            selected.push(SelectedMessageVersion {
                observation,
                anchor,
                content: state.fields.content,
                author: state.fields.author,
                created_at: state.fields.created_at,
                edited_at: state.edited_at,
                channel: state.fields.channel,
                reply_to: state.reply_to,
                attachments: state.attachments,
                presence: presences.get(&anchor).copied(),
                variant_index,
                variant_count,
                alternative_index,
                alternative_count,
            });
        }
    }
    selected.sort_by_key(|row| {
        (
            interval_key(row.created_at),
            row.anchor,
            row.variant_index,
            row.observation,
        )
    });
    selected
}

struct AttachmentView {
    attachment: Id,
    names: Vec<String>,
    contents: Vec<ContentHandle>,
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct ReplyQuote {
    author: String,
    snippet: String,
}

struct ReplyTarget {
    anchor: Id,
    message_ids: Vec<String>,
    quotes: Vec<ReplyQuote>,
}

fn snippet(text: &str) -> String {
    let folded = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.chars().count() <= REPLY_SNIPPET_CHARS {
        return folded;
    }
    let mut cut: String = folded.chars().take(REPLY_SNIPPET_CHARS).collect();
    cut.push('…');
    cut
}

fn message_ids_of<P: TriblePattern>(facts: &P, texts: &HostTexts<'_>, anchor: Id) -> Vec<String> {
    let ids: BTreeSet<String> = find!(
        id: TextHandle,
        pattern!(facts, [{ anchor @ discord::message_id: ?id }])
    )
    .map(|id| readable(texts, id, "message id", "Discord message id"))
    .collect();
    ids.into_iter().collect()
}

fn attachment_views<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    attachments: &BTreeSet<Id>,
) -> Vec<AttachmentView> {
    attachments
        .iter()
        .map(|&attachment| {
            let names: BTreeSet<String> = find!(
                name: TextHandle,
                pattern!(facts, [{ attachment @ archive::attachment_name: ?name }])
            )
            .map(|name| readable(texts, name, "name", "Discord attachment name"))
            .collect();
            let contents: BTreeSet<ContentHandle> = find!(
                content: ContentHandle,
                pattern!(facts, [
                    { attachment @ archive::attachment_file: _?file },
                    { _?file @ file_attrs::content: ?content },
                ])
            )
            .collect();
            AttachmentView {
                attachment,
                names: names.into_iter().collect(),
                contents: contents.into_iter().collect(),
            }
        })
        .collect()
}

fn reply_targets<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    authors: &BTreeMap<Id, String>,
    targets: &BTreeSet<Id>,
) -> Vec<ReplyTarget> {
    targets
        .iter()
        .map(|&target| {
            let mut versions: BTreeMap<Id, i128> = BTreeMap::new();
            let mut said: BTreeSet<(Id, Id, TextHandle)> = BTreeSet::new();
            for (observation, author, content, created_at) in find!(
                (
                    observation: Id,
                    author: Id,
                    content: TextHandle,
                    created_at: Inline<NsTAIInterval>,
                ),
                pattern!(facts, [{
                    ?observation @
                    metadata::tag: archive::kind_message,
                    discord::message: target,
                    archive::author: ?author,
                    archive::content: ?content,
                    metadata::created_at: ?created_at,
                }])
            ) {
                let created = interval_key(created_at);
                let version = versions.entry(observation).or_insert(i128::MIN);
                *version = (*version).max(created);
                said.insert((observation, author, content));
            }
            for (&observation, version) in versions.iter_mut() {
                if let Some(edited) = find!(
                    edited: Inline<NsTAIInterval>,
                    pattern!(facts, [{ observation @ archive::edited_at: ?edited }])
                )
                .map(interval_key)
                .max()
                {
                    *version = edited;
                }
            }
            let latest = versions.values().copied().max();
            let quotes: BTreeSet<ReplyQuote> = said
                .into_iter()
                .filter(|(observation, _, _)| Some(versions[observation]) == latest)
                .map(|(_, author, content)| ReplyQuote {
                    author: authors
                        .get(&author)
                        .cloned()
                        .unwrap_or_else(|| format!("{author}")),
                    snippet: match try_read_text(texts, content) {
                        Ok(Some(text)) => snippet(&text),
                        _ => "(text unreadable here)".to_owned(),
                    },
                })
                .collect();
            ReplyTarget {
                anchor: target,
                message_ids: message_ids_of(facts, texts, target),
                quotes: quotes.into_iter().collect(),
            }
        })
        .collect()
}

fn ids_label(ids: &[String]) -> String {
    format!("id={}", ids.join("/"))
}

fn reply_label(target: &ReplyTarget) -> String {
    let id = if target.message_ids.is_empty() {
        format!("anchor {:x}", target.anchor)
    } else {
        ids_label(&target.message_ids)
    };
    if target.quotes.is_empty() {
        return format!("reply to {id}, not stored here");
    }
    let quotes = target
        .quotes
        .iter()
        .map(|quote| format!("{}: \"{}\"", quote.author, quote.snippet))
        .collect::<Vec<_>>()
        .join(" / ");
    format!("reply to {id} by {quotes}")
}

#[derive(Clone)]
struct ExclusivePeriod {
    id: Id,
    channel_id: TextHandle,
    recipients: BTreeSet<Id>,
    start: i128,
    end: i128,
    ended_by: BTreeSet<Id>,
    applied_at: Option<i128>,
    applied_by: BTreeSet<Id>,
}

fn exclusive_periods<P: TriblePattern>(facts: &P) -> Vec<ExclusivePeriod> {
    let mut periods: BTreeMap<Id, Vec<(TextHandle, i128, i128)>> = BTreeMap::new();
    for (period, channel_id, during) in find!(
        (period: Id, channel_id: TextHandle, during: Inline<NsTAIInterval>),
        pattern!(facts, [
            {
                ?period @
                metadata::tag: discord::kind_exclusive_voice_request,
                discord::channel: _?channel,
                discord::exclusive_during: ?during,
            },
            { _?channel @ discord::channel_id: ?channel_id },
        ])
    ) {
        let Ok((start, end)) = during.try_from_inline::<(i128, i128)>() else {
            continue;
        };
        periods
            .entry(period)
            .or_default()
            .push((channel_id, start, end));
    }
    let mut ends: BTreeMap<Id, Vec<(Id, i128)>> = BTreeMap::new();
    for (end_record, period, at, written) in find!(
        (
            end_record: Id,
            period: Id,
            at: Inline<NsTAIInterval>,
            written: Inline<NsTAIInterval>,
        ),
        pattern!(facts, [{
            ?end_record @
            metadata::tag: discord::kind_exclusive_voice_end,
            discord::exclusive_period: ?period,
            discord::ended_at: ?at,
            metadata::created_at: ?written,
        }])
    ) {
        ends.entry(period)
            .or_default()
            .push((end_record, interval_key(at).max(interval_key(written))));
    }
    let mut applied: BTreeMap<Id, (i128, BTreeSet<Id>)> = BTreeMap::new();
    for (period, user, at) in find!(
        (period: Id, user: Id, at: Inline<NsTAIInterval>),
        pattern!(facts, [{
            _?record @
            metadata::tag: discord::kind_exclusive_voice_applied,
            discord::exclusive_period: ?period,
            discord::user: ?user,
            metadata::created_at: ?at,
        }])
    ) {
        let at = interval_key(at);
        let entry = applied.entry(period).or_insert((at, BTreeSet::new()));
        entry.0 = entry.0.min(at);
        entry.1.insert(user);
    }

    let mut current = Vec::new();
    for (id, mut spans) in periods {
        spans.sort();
        spans.dedup();
        let [(channel_id, start, end)] = spans.as_slice() else {
            continue;
        };
        let recipients: BTreeSet<Id> = find!(
            recipient: Id,
            pattern!(facts, [{ id @ discord::addressee: ?recipient }])
        )
        .collect();
        let mut end = *end;
        let mut ended_by = BTreeSet::new();
        for (end_record, at) in ends.get(&id).into_iter().flatten() {
            let at = (*at).max(*start);
            if at < end {
                end = at;
                ended_by.clear();
            }
            if at == end {
                ended_by.insert(*end_record);
            }
        }
        let (applied_at, applied_by) = match applied.remove(&id) {
            Some((at, by)) if at.max(*start) <= end => (Some(at.max(*start)), by),
            _ => (None, BTreeSet::new()),
        };
        current.push(ExclusivePeriod {
            id,
            channel_id: *channel_id,
            recipients,
            start: *start,
            end,
            ended_by,
            applied_at,
            applied_by,
        });
    }
    current
}

fn applied_by_labels<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    period: &ExclusivePeriod,
) -> Option<(i128, Vec<String>)> {
    let at = period.applied_at?;
    let publishers = period
        .applied_by
        .iter()
        .map(|&user| {
            find!(
                handle: TextHandle,
                pattern!(facts, [{ user @ discord::user_id: ?handle }])
            )
            .find_map(|handle| try_read_text(texts, handle).ok().flatten())
            .unwrap_or_else(|| format!("{user:X}"))
        })
        .collect();
    Some((at, publishers))
}

struct ExclusiveVoiceView {
    period: Id,
    channel_id: String,
    recipients: Vec<(Id, String)>,
    start: i128,
    end: i128,
    ended_by: Vec<Id>,
    applied: Option<(i128, Vec<String>)>,
    behind: Vec<String>,
    lines: usize,
}

fn render_exclusive_voice(periods: &[ExclusiveVoiceView], now_ns: i128) -> String {
    if periods.is_empty() {
        return "(no exclusive voice period: voice notifies everyone)\n".to_owned();
    }
    let mut lines = Vec::new();
    for period in periods {
        let whom = period
            .recipients
            .iter()
            .map(|(id, label)| format!("{label} [{id:X}]"))
            .collect::<Vec<_>>()
            .join(", ");
        let ended = if period.ended_by.is_empty() {
            String::new()
        } else {
            format!(
                ", ended by {}",
                period
                    .ended_by
                    .iter()
                    .map(|id| format!("{id:X}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let tail = format!(
            "(period {:X}{ended}; {} line(s) published in it)",
            period.period, period.lines
        );
        let line = match (&period.applied, period.end > now_ns) {
            (None, true) if !period.behind.is_empty() => format!(
                "requested: channel {} for {whom} until {}, pending behind the period of {} \
                 that holds the channel now {tail}",
                period.channel_id,
                format_utc_tai_ns(period.end),
                period.behind.join(", "),
            ),
            (None, true) => format!(
                "requested: channel {} for {whom} until {}, pending: no discord live has applied \
                 it yet, so voice there is still shared {tail}",
                period.channel_id,
                format_utc_tai_ns(period.end),
            ),
            (Some((at, by)), true) => format!(
                "active: channel {} notifies only {whom} since {} until {} (applied by discord \
                 user {}) {tail}",
                period.channel_id,
                format_utc_tai_ns(*at),
                format_utc_tai_ns(period.end),
                by.join(", "),
            ),
            (Some((at, by)), false) => format!(
                "ended: channel {} notified only {whom} from {} until {} (applied by discord \
                 user {}) {tail}",
                period.channel_id,
                format_utc_tai_ns(*at),
                format_utc_tai_ns(period.end),
                by.join(", "),
            ),
            (None, false) => format!(
                "ended: channel {} for {whom}, requested {} and ended {} without being applied \
                 {tail}",
                period.channel_id,
                format_utc_tai_ns(period.start),
                format_utc_tai_ns(period.end),
            ),
        };
        lines.push(line);
    }
    lines.push(
        "an exclusive period routes nothing until discord live has applied it; from then it \
         narrows whom orient notifies of what discord live publishes in the channel, a line \
         keeps the recipients it was published with, and discord read and the pile are the \
         same for every reader"
            .to_owned(),
    );
    finish_lines(lines)
}

// ---------------------------------------------------------------------------
// Exported MCP tools
// ---------------------------------------------------------------------------

fn auth_status(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    require_role(host, DISCORD_SCOPE_ID, "discord")?;
    let facts = host.facts(DISCORD_SCOPE_ID);

    let candidates: BTreeSet<Id> = find!(
        revision: Id,
        pattern!(&facts, [{ ?revision @ metadata::tag: discord::kind_auth }])
    )
    .collect();
    let heads: BTreeSet<Id> = candidates
        .into_iter()
        .filter(|&revision| {
            !exists!(pattern!(&facts, [{ _?other @ metadata::supersedes: revision }]))
        })
        .collect();
    let secret_versions: BTreeSet<Id> = heads
        .iter()
        .flat_map(|&revision| {
            find!(
                secret: Id,
                pattern!(&facts, [{ revision @ discord::auth_secret_version: ?secret }])
            )
            .collect::<Vec<_>>()
        })
        .collect();

    let mut lines = Vec::new();
    lines.push(
        if heads.is_empty() {
            "Discord authentication: unset"
        } else if heads.len() == 1 && secret_versions.len() == 1 {
            "Discord authentication: settled"
        } else {
            "Discord authentication: unsettled"
        }
        .to_owned(),
    );
    for revision in &heads {
        lines.push(format!("auth revision: {revision:X}"));
    }
    for secret in &secret_versions {
        lines.push(format!("Secrets version: {secret:X}"));
    }
    Ok(finish_lines(lines))
}

fn read_messages(host: &Host) -> Result<String, String> {
    host.only_arguments(&["channel_id", "since", "limit", "descending"])?;
    let channel_id = host.string("channel_id")?;
    let since_arg = host.string("since")?;
    let limit_i64 = host.integer("limit")?.unwrap_or(20);
    if limit_i64 < 0 {
        return Err("limit must be non-negative".to_owned());
    }
    let limit = limit_i64 as usize;
    let descending = host.flag("descending")?.unwrap_or(false);

    let channel_filter = channel_id
        .as_deref()
        .map(channel_fragment)
        .transpose()?
        .map(|fragment| fragment.root().expect("intrinsic channel has one root"));
    let since_key = since_arg.as_deref().map(parse_iso8601_tai_ns).transpose()?;

    require_role(host, DISCORD_SCOPE_ID, "discord")?;
    let facts = host.facts(DISCORD_SCOPE_ID);
    let texts = host.texts();

    let mut messages = select_messages(&facts, channel_filter, since_key);
    let total = messages.len();
    if limit > 0 && total > limit {
        messages = messages.split_off(total - limit);
        host.note(&format!(
            "showing newest {limit} of {total} Discord message version(s); pass a larger limit or limit=0 for all"
        ));
    }
    if descending {
        messages.reverse();
    }

    if messages.is_empty() {
        return Ok(match channel_id.as_deref() {
            Some(channel) => format!("(no messages in collection for channel {channel})\n"),
            None => "(no messages in collection)\n".to_owned(),
        });
    }

    let channel_names = channel_labels(&facts, &texts)?;
    let author_names = user_labels(&facts, &texts)?;
    let mut lines = Vec::new();
    for message in messages {
        let content = read_text(&texts, message.content, "Discord message content")?;
        let author = author_names
            .get(&message.author)
            .cloned()
            .unwrap_or_else(|| format!("{}", message.author));
        let channel_name = channel_names.get(&message.channel).cloned();
        let attached = attachment_views(&facts, &texts, &message.attachments);
        let message_ids = message_ids_of(&facts, &texts, message.anchor);
        let replies_to = reply_targets(&facts, &texts, &author_names, &message.reply_to);

        let edited = if message.edited_at.is_empty() {
            String::new()
        } else {
            format!(
                " (edited {})",
                message
                    .edited_at
                    .iter()
                    .map(|at| format_interval(*at))
                    .collect::<Vec<_>>()
                    .join(" / ")
            )
        };
        let channel = if channel_id.is_some() {
            String::new()
        } else {
            channel_name
                .as_ref()
                .map(|name| format!(" #{name}"))
                .unwrap_or_default()
        };
        let conflict = if message.variant_count <= 1 {
            String::new()
        } else if message.alternative_count == message.variant_count {
            format!(
                " [alternative {}/{} of one observation {:x}]",
                message.alternative_index + 1,
                message.alternative_count,
                message.observation
            )
        } else if message.alternative_count > 1 {
            format!(
                " [DIVERGENT {}/{}; alternative {}/{} of observation {:x}]",
                message.variant_index + 1,
                message.variant_count,
                message.alternative_index + 1,
                message.alternative_count,
                message.observation
            )
        } else {
            format!(
                " [DIVERGENT {}/{}]",
                message.variant_index + 1,
                message.variant_count
            )
        };
        let said = match message.presence {
            Some(presence) => format!(" {} the voice channel", presence.verb()),
            None => format!(": {content}"),
        };
        let id = if message_ids.is_empty() {
            String::new()
        } else {
            format!(" {}", ids_label(&message_ids))
        };
        let replying = if replies_to.is_empty() {
            String::new()
        } else {
            format!(
                " ({})",
                replies_to
                    .iter()
                    .map(reply_label)
                    .collect::<Vec<_>>()
                    .join("; ")
            )
        };
        lines.push(format!(
            "[{}]{channel}{edited}{conflict}{id} {author}{replying}{said}",
            format_interval(message.created_at),
        ));
        for attachment in &attached {
            let names = if attachment.names.is_empty() {
                "(no name)".to_owned()
            } else {
                attachment.names.join(" / ")
            };
            let contents = if attachment.contents.is_empty() {
                "(no stored content)".to_owned()
            } else {
                attachment
                    .contents
                    .iter()
                    .map(|handle| hex_encode_upper(&handle.raw))
                    .collect::<Vec<_>>()
                    .join(" / ")
            };
            let ids = if message_ids.is_empty() {
                "(no message id)".to_owned()
            } else {
                message_ids.join(" / ")
            };
            lines.push(format!(
                "  attachment {:x}: {names}; content {contents}; message {ids}, anchor {:x}",
                attachment.attachment, message.anchor
            ));
        }
    }
    Ok(finish_lines(lines))
}

fn say(host: &Host) -> Result<String, String> {
    host.only_arguments(&["channel_id", "room", "text", "persona", "guild", "options"])?;
    let channel_id = host.string("channel_id")?;
    let room = host.string("room")?;
    let text = host
        .string("text")?
        .ok_or_else(|| "missing required argument `text`".to_owned())?;
    let persona = host
        .string("persona")?
        .ok_or_else(|| "missing required argument `persona`".to_owned())?;
    let guild = host.string("guild")?;

    // Exactly one place: a voice channel, or a room (hosted `SayPlace`).
    match (&channel_id, &room) {
        (Some(channel_id), None) => {
            validate_snowflake(channel_id)?;
        }
        (None, Some(_)) if guild.is_some() => return Err("a room has no Discord guild".to_owned()),
        (None, Some(room)) => {
            if room.is_empty()
                || room.len() > 64
                || !room
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
            {
                return Err(format!("the room {room:?} is not a plain name"));
            }
        }
        _ => return Err("say at exactly one place: channel_id or room".to_owned()),
    }
    if let Some(ref g) = guild {
        validate_snowflake(g)?;
    }
    if text.trim().is_empty() || persona.trim().is_empty() {
        return Err("text and persona must not be blank".to_owned());
    }

    let (direction, clear_direction, cfg_scale) =
        if host.only_arguments_at(&["options"], &["direction", "clear_direction", "cfg_scale"])? {
            let direction = host.string_at(&["options", "direction"])?;
            let clear_direction = host
                .flag_at(&["options", "clear_direction"])?
                .unwrap_or(false);
            let cfg_scale = host.number_at(&["options", "cfg_scale"])?.map(|v| v as f32);
            (direction, clear_direction, cfg_scale)
        } else {
            (None, false, None)
        };

    if clear_direction && direction.is_some() {
        return Err("direction and clear_direction cannot be combined".to_owned());
    }
    if let Some(ref dir) = direction {
        if dir.trim().is_empty() || dir.len() > 65_536 {
            return Err("direction must contain 1..=65536 UTF-8 bytes and not be blank".to_owned());
        }
    }
    if let Some(scale) = cfg_scale {
        if !scale.is_finite() || scale <= 0.0 {
            return Err("CFG scale must be finite and positive".to_owned());
        }
        if clear_direction && scale != 1.0 {
            return Err("non-unit CFG requires a direction; cannot clear it".to_owned());
        }
    }

    require_role(host, DISCORD_SCOPE_ID, "discord")?;
    let now = host.now_tai()?;

    let mut fragment = Fragment::empty();
    let channel = match channel_id.as_deref() {
        Some(channel_id) => {
            let anchor = channel_fragment(channel_id)?;
            let id = anchor.root().expect("intrinsic channel has one root");
            fragment += anchor;
            Some(id)
        }
        None => None,
    };
    let guild_id = match guild.as_deref() {
        Some(g) => {
            let anchor = guild_fragment(g)?;
            let id = anchor.root().expect("intrinsic guild has one root");
            fragment += anchor;
            Some(id)
        }
        None => None,
    };

    // Exact `blockdag::text_fact(TEXT, OUT, text)`: intrinsic root from
    // `(modality, direction, payload)`, then attach `content_fact::KIND`.
    let mut words = Fragment::empty();
    let payload = words.put::<UTF8String, _>(text);
    words += entity! { _ @
        content_fact::modality: &content_fact::modality::TEXT,
        content_fact::direction: &content_fact::direction::OUT,
        content_fact::payload: payload,
    };
    let says = words
        .root()
        .ok_or_else(|| "a text fact has one root".to_owned())?;
    words += entity! { ExclusiveId::force_ref(&says) @ metadata::tag: &content_fact::KIND };
    fragment += words;

    let tags = std::iter::once(discord::kind_say_request)
        .chain(clear_direction.then_some(discord::kind_say_clear_direction));
    let request = entity! { _ @
        metadata::tag*: tags,
        discord::says: says,
        discord::channel?: channel,
        discord::guild?: guild_id,
        discord::say_place?: room.as_deref(),
        discord::speech_direction?: direction.as_deref(),
        discord::speech_cfg_scale?: cfg_scale.map(f64::from),
        archive::author_name?: Some(persona.as_str()).filter(|p| !p.is_empty()),
        metadata::created_at: now,
    };
    let request_id = request.root().expect("intrinsic say request has one root");
    fragment += request;

    host.stage_fragment(DISCORD_SCOPE_ID, &fragment)?;
    Ok(match (channel_id, room) {
        (Some(channel_id), _) => {
            format!("queued say request {request_id:X} for voice channel {channel_id}\n")
        }
        (None, room) => format!(
            "queued say request {request_id:X} for room {}\n",
            room.unwrap_or_default()
        ),
    })
}

fn exclusive_status(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    require_role(host, DISCORD_SCOPE_ID, "discord")?;
    require_role(host, RELATIONS_SCOPE_ID, "relations")?;

    let discord_facts = host.facts(DISCORD_SCOPE_ID);
    let relations_facts = host.facts(RELATIONS_SCOPE_ID);
    let texts = host.texts();
    let now_ns = interval_key(host.now_tai()?);

    let all = exclusive_periods(&discord_facts);
    let mut views = Vec::new();
    for period in &all {
        let behind: Vec<String> = if period.applied_at.is_none() {
            all.iter()
                .filter(|other| {
                    other.id != period.id
                        && other.channel_id == period.channel_id
                        && other.applied_at.is_some()
                        && other.end > now_ns
                })
                .flat_map(|other| other.recipients.iter())
                .map(|&id| relations::person_label(&texts, &relations_facts, id))
                .collect()
        } else {
            Vec::new()
        };
        let id = period.id;
        let lines: usize = [
            discord::kind_exclusive_message,
            discord::kind_exclusive_sentence,
        ]
        .into_iter()
        .map(|tag| {
            find!(
                line: Id,
                pattern!(&discord_facts, [{
                    ?line @ metadata::tag: &tag, discord::exclusive_period: id,
                }])
            )
            .count()
        })
        .sum();
        views.push(ExclusiveVoiceView {
            period: id,
            channel_id: read_text(&texts, period.channel_id, "Discord channel id")?,
            recipients: period
                .recipients
                .iter()
                .map(|&rid| (rid, relations::person_label(&texts, &relations_facts, rid)))
                .collect(),
            start: period.start,
            end: period.end,
            ended_by: period.ended_by.iter().copied().collect(),
            applied: applied_by_labels(&discord_facts, &texts, period),
            behind,
            lines,
        });
    }
    views.sort_by(|a, b| b.start.cmp(&a.start).then(a.period.cmp(&b.period)));
    Ok(render_exclusive_voice(&views, now_ns))
}

fn exclusive_end(host: &Host) -> Result<String, String> {
    host.only_arguments(&["channel_id", "persona"])?;
    let channel_id = host
        .string("channel_id")?
        .ok_or_else(|| "missing required argument `channel_id`".to_owned())?;
    let persona = host
        .string("persona")?
        .ok_or_else(|| "missing required argument `persona`".to_owned())?;
    validate_snowflake(&channel_id)?;

    // Hosted `end_exclusive_voice` runs under a strict complete session.
    host.require_complete(DISCORD_SCOPE_ID)?;
    host.require_complete(RELATIONS_SCOPE_ID)?;

    let discord_facts = host.facts(DISCORD_SCOPE_ID);
    let relations_facts = host.facts(RELATIONS_SCOPE_ID);
    let texts = host.texts();

    let requester = relations::resolve_active_person(&texts, &relations_facts, &persona)?;
    let now_tai = host.now_tai()?;
    let now_ns = interval_key(now_tai);

    let channel_handle: TextHandle = channel_id.clone().to_blob().get_handle();
    let active: Vec<ExclusivePeriod> = exclusive_periods(&discord_facts)
        .into_iter()
        .filter(|period| {
            period.channel_id == channel_handle
                && period.end > now_ns
                && period.recipients.contains(&requester)
        })
        .collect();
    if active.is_empty() {
        return Ok(format!(
            "{persona} has no active exclusive voice period in channel {channel_id}\n"
        ));
    }

    let period_ids: BTreeSet<Id> = active.iter().map(|p| p.id).collect();
    let end_record = entity! { _ @
        metadata::tag: discord::kind_exclusive_voice_end,
        discord::exclusive_period*: period_ids,
        discord::ended_at: now_tai,
        metadata::created_at: now_tai,
    };
    let end_id = end_record
        .root()
        .expect("intrinsic exclusive voice end has one root");
    let fragment: Fragment = end_record.into();
    host.stage_fragment(DISCORD_SCOPE_ID, &fragment)?;

    let views: Vec<ExclusiveVoiceView> = active
        .into_iter()
        .map(|period| {
            let applied = applied_by_labels(&discord_facts, &texts, &period);
            ExclusiveVoiceView {
                period: period.id,
                channel_id: channel_id.clone(),
                recipients: period
                    .recipients
                    .iter()
                    .map(|&rid| (rid, relations::person_label(&texts, &relations_facts, rid)))
                    .collect(),
                start: period.start,
                end: now_ns,
                ended_by: vec![end_id],
                applied,
                behind: Vec::new(),
                lines: 0,
            }
        })
        .collect();
    Ok(render_exclusive_voice(&views, now_ns))
}

fn search(host: &Host) -> Result<String, String> {
    host.only_arguments(&["query", "literal", "limit", "channel_id"])?;
    require_role(host, DISCORD_SCOPE_ID, "discord")?;
    let facts = host.facts(DISCORD_SCOPE_ID);
    let texts = host.texts();
    let allowed = if let Some(raw) = host.string("channel_id")? {
        validate_snowflake(&raw)?;
        let handle: TextHandle = raw.to_blob().get_handle();
        Some(
            find!(id: Id, pattern!(&facts, [{ ?id @ discord::channel_id: handle }]))
                .collect::<BTreeSet<_>>(),
        )
    } else {
        None
    };
    let versions = select_messages(&facts, None, None)
        .into_iter()
        .filter(|v| {
            v.presence.is_none() && allowed.as_ref().is_none_or(|ids| ids.contains(&v.channel))
        })
        .map(|v| (v.content.raw, v));
    let hits = host.search_versions(
        DISCORD_SCOPE_ID,
        archive::content.id(),
        "Discord",
        versions,
        |v| {
            (
                std::cmp::Reverse(interval_key(v.created_at)),
                v.anchor,
                v.variant_index,
            )
        },
    )?;
    if hits.is_empty() {
        return Ok("No matching Discord messages.\n".into());
    }
    let channels = channel_labels(&facts, &texts)?;
    let authors = user_labels(&facts, &texts)?;
    let mut lines = Vec::new();
    for (v, score) in hits {
        let anchor = v.anchor;
        let ids: BTreeSet<_> =
            find!(h: TextHandle, pattern!(&facts, [{ anchor @ discord::message_id: ?h }]))
                .filter_map(|h| try_read_text(&texts, h).ok().flatten())
                .collect();
        let message = if ids.is_empty() {
            format!("{anchor:x}")
        } else {
            ids.into_iter().collect::<Vec<_>>().join("/")
        };
        let channel = channels
            .get(&v.channel)
            .cloned()
            .unwrap_or_else(|| format!("{:x}", v.channel));
        let author = authors
            .get(&v.author)
            .cloned()
            .unwrap_or_else(|| format!("{:x}", v.author));
        let body = read_text(&texts, v.content, "Discord message content")?;
        let score = score
            .map(|s| format!(" (score {s:.3})"))
            .unwrap_or_default();
        let time = format_interval(v.created_at);
        lines.push(format!(
            "[{time}] #{channel} id={message} {author}: {body}{score}"
        ));
    }
    Ok(finish_lines(lines))
}
