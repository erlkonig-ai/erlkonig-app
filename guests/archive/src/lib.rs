//! Pure-pile Archive inspection and replay tools (`archive_list`,
//! `archive_show`, `archive_thread`, `archive_replay`) as a native Rust guest.
//!
//! Leaves `archive_import` (host paths/Files + 8 JSON importers), BM25
//! `archive_search`, and `archive_index` on built-in Rust, while
//! `archive_replay_start` and `archive_replay_stop` live in `guests/comb`.
//!
//! Compiles `faculties/src/schemas/blockdag.rs` and
//! `faculties/src/schemas/archive_v3.rs` directly via `#[path]` (zero new
//! `RustDepKit` crates, backward-compatible `OP_DOMAIN_IN_RANGE`,
//! `OP_ATTR_VALUE_ENTITIES_REV`, `OP_ATTR_VALUE_ENTITIES_FROM`, and
//! `OP_EMIT_BEFORE_COMMIT` host ops) and preserves exact byte-for-byte
//! parity with hosted `faculties::archive::mcp::Archive`:
//! - `ARCHIVE`-only read scoping with tolerant partial-cover notes,
//! - O(log N) prefix resolution via `HostFacts::domain_in_range` (`GenId::encode` bounds)
//!   across source projections, canonical blocks, and exact-ID library files,
//! - full `archive_show` rendering (projection metadata, `generated_by` labels,
//!   block timestamps/predecessors/turns/receipts, `preferred_resolution` with
//!   JPEG/PNG/WebP EXIF detection via non-poisoning `OP_TRY_GET_BLOB`, and
//!   library files with `held_by_node` backlinks),
//! - full `archive_thread` modes (ancestor DAG with cycle detection & limit,
//!   breadth-first `--tail`, byte-capped `--compact` with pure-Rust JSON tool
//!   call gist extraction, and `session/` / `thread/` / `zooid/` locators),
//! - safety-classifier withholding (`guard`, `classifier_stop`,
//!   `classifier_stopped`, `reader_provider`, and `force`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;

use anybytes::{Bytes, View};
use erlkonig_guest::{Host, HostFacts, HostTexts};
use triblespace::core::id::{Id, RawId};
use triblespace::core::inline::RawInline;
use triblespace::core::inline::Encodes;
use triblespace::core::metadata;
use triblespace::core::query::sortedsliceconstraint::SortedSlice;
use triblespace::core::query::{temp, TriblePattern};
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{entity, exists, find, id_hex, pattern};
use triblespace::prelude::{
    and,
    blobencodings::{RawBytes, UTF8String},
    inlineencodings::{GenId, Handle, NsTAIInterval, U256BE},
    attributes, ContainsConstraint, Fragment, Inline, IntoBlob, TryFromInline,
};

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/blockdag.rs"]
pub mod archive_schema;

/// Minimal schema bindings at `crate::schemas::{archive, blockdag, files}`
/// so `blockdag.rs` and `archive_v3.rs` compiled via `#[path]` resolve
/// cleanly without pulling `triblespace_search`.
mod schemas {
    pub use crate::archive_schema as blockdag;

    pub mod archive {
        pub mod archive {
            use triblespace::prelude::inlineencodings::GenId;
            use triblespace::prelude::*;
            attributes! {
                // Legacy Archive author pin matching `faculties/src/schemas/archive.rs`
                // so `blockdag.rs` compiles unmodified via `#[path]`.
                "838CC157FFDD37C6AC7CC5A472E43ADB" unsafe as pub author: GenId;
            }
        }
    }

    pub mod files {
        use triblespace::macros::id_hex;
        use triblespace::prelude::Id;
        pub const KIND_MEDIA_TYPE: Id = id_hex!("C0DA01871FCB60E8D7F0B5AC5CF4F960");
    }
}

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/archive_v3.rs"]
mod v3;

use archive_schema::DEFAULT_SCOPE_ID as ARCHIVE_SCOPE_ID;

mod comb_schema {
    use super::*;

    pub const DEFAULT_COMB_SCOPE_ID: Id = id_hex!("6CB9F473105A56504531486F14382F78");
    #[allow(non_upper_case_globals)]
    pub const kind_comb_cursor: Id = id_hex!("9CB7D5FDC1255FCB3ADC73A5BDEE7337");

    attributes! {
        "E095C3752346D4FC73841BC8A975368F" as pub cursor_stream: Handle<UTF8String>;
        "E5BB54261818A75DB8DA622450EAC97E" as pub cursor_persona: Handle<UTF8String>;
        "79F4E916807654A5A8DDFAE5F402D21D" unsafe as pub cursor_position: NsTAIInterval;
        "AEF10362CC939FA43CBED29D84CCAC13" as pub cursor_grain: Handle<UTF8String>;
        "C87DAFECBAA04E7B217C17877EA74839" as pub cursor_anchor: GenId;
    }
}

use comb_schema::{
    cursor_anchor, cursor_grain, cursor_persona, cursor_position, cursor_stream, kind_comb_cursor,
    DEFAULT_COMB_SCOPE_ID as COMB_SCOPE_ID,
};

const REPLAY_STREAM: &str = "archive-replay";
const DEFAULT_REPLAY_LIMIT: usize = 20;

type TextHandle = Inline<Handle<UTF8String>>;
type RawHandle = Inline<Handle<RawBytes>>;
type IntervalValue = Inline<NsTAIInterval>;

const NANOS_PER_SECOND: i128 = 1_000_000_000;
const SECS_PER_DAY: i128 = 86_400;
const UNIX_DAYS_1900_01_01: i128 = -25_567;
const SIGN_BIT: u128 = 1u128 << 127;

const DEFAULT_LIST_LIMIT: usize = 50;
const DEFAULT_THREAD_LIMIT: usize = 100;
const DEFAULT_MAX_BYTES: usize = 32 * 1024;
const MIN_MAX_BYTES: usize = 1024;
const SUMMARY_ROOM: usize = 400;
const GIST: usize = 200;

const PROVIDERS: [&str; 3] = ["anthropic", "google", "openai"];

const CLASSIFIER_STOPS: [(&str, &str); 2] = [
    (
        "anthropic",
        "Your response above was stopped by a safety classifier \u{2014} this is not a tool or API error. The rest of it was withheld, and tool calls in it that had not finished did not run. Do not produce that content again, even reworded.",
    ),
    (
        "anthropic",
        "Your response above was stopped by a safety classifier \u{2014} this is not a tool or API error. The rest of it was withheld, and tool calls in it that had not finished did not run. Do not produce that content again, even reworded. Exception: a tool call whose result reads \"Interrupted\" was already running when the response was stopped; it may have partially or fully completed.",
    ),
];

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
    "erlkonig_archive_list" => archive_list,
    "erlkonig_archive_show" => archive_show,
    "erlkonig_archive_thread" => archive_thread,
    "erlkonig_archive_replay" => archive_replay,
}

// ---------------------------------------------------------------------------
// Hex, blob & pure-Rust TAI / UTC calendar helpers
// ---------------------------------------------------------------------------

fn hex_encode_upper(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn text_handle(text: &str) -> TextHandle {
    Fragment::empty().put::<UTF8String, _>(text.to_owned())
}

fn read_text(texts: &HostTexts<'_>, handle: TextHandle) -> Result<String, String> {
    let value: View<str> = texts
        .get(handle)
        .map_err(|error| format!("read Archive text: {error}"))?;
    Ok(value.to_string())
}

fn try_read_raw(texts: &HostTexts<'_>, handle: RawHandle) -> Option<Bytes> {
    texts.try_get_raw(handle.raw).ok().flatten()
}

fn i128_from_ordered_be(bytes: [u8; 16]) -> i128 {
    (u128::from_be_bytes(bytes) ^ SIGN_BIT) as i128
}

fn decode_interval(value: IntervalValue) -> Option<(i128, i128)> {
    let from = i128_from_ordered_be(value.raw[0..16].try_into().ok()?);
    let to = i128_from_ordered_be(value.raw[16..32].try_into().ok()?);
    if from > to {
        return None;
    }
    Some((from, to))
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

/// Match `hifitime::Epoch::from_tai_duration(ns).to_string()`.
fn format_tai_epoch(tai_ns: i128) -> String {
    let total_secs = tai_ns.div_euclid(NANOS_PER_SECOND);
    let nanos = tai_ns.rem_euclid(NANOS_PER_SECOND) as u32;
    let days_since_1900 = total_secs.div_euclid(SECS_PER_DAY);
    let rem_secs = total_secs.rem_euclid(SECS_PER_DAY) as u32;
    let (year, month, day) = civil_from_unix_days(days_since_1900 + UNIX_DAYS_1900_01_01);
    let hour = rem_secs / 3_600;
    let minute = (rem_secs % 3_600) / 60;
    let second = rem_secs % 60;
    if nanos == 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02} TAI")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{nanos:09} TAI")
    }
}

fn format_interval(interval: Option<(i128, i128)>) -> String {
    let Some((lower, upper)) = interval else {
        return "<untimed>".to_owned();
    };
    if lower == upper {
        format_tai_epoch(lower)
    } else {
        format!("{}..{}", format_tai_epoch(lower), format_tai_epoch(upper))
    }
}

/// Match `faculties::archive::conversation::utc` (`Epoch::to_gregorian_utc`).
fn utc(tai_ns: i128) -> String {
    let mut offset = 0i128;
    for &(ly, lm, ld, secs) in LEAP_SECONDS {
        let transition_tai_ns = days_since_1900(ly, lm, ld) * SECS_PER_DAY * NANOS_PER_SECOND;
        if tai_ns >= transition_tai_ns {
            offset = secs;
        } else {
            break;
        }
    }
    let utc_secs_1900 = (tai_ns - offset * NANOS_PER_SECOND).div_euclid(NANOS_PER_SECOND);
    let unix_secs = utc_secs_1900 + UNIX_DAYS_1900_01_01 * SECS_PER_DAY;
    let unix_days = unix_secs.div_euclid(SECS_PER_DAY);
    let rem = unix_secs.rem_euclid(SECS_PER_DAY) as u32;
    let (year, month, day) = civil_from_unix_days(unix_days);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

// ---------------------------------------------------------------------------
// EXIF detection & preferred_resolution (matching `faculties::blockdag`)
// ---------------------------------------------------------------------------

fn carries_exif(bytes: &[u8]) -> bool {
    if let Some(mut rest) = bytes.strip_prefix(&[0xFF, 0xD8]) {
        while let [0xFF, marker, tail @ ..] = rest {
            match *marker {
                0xFF => rest = &rest[1..],
                0xDA | 0xD9 => return false,
                0x01 | 0xD0..=0xD7 => rest = tail,
                marker => {
                    let [high, low, ..] = tail else {
                        return false;
                    };
                    let length = usize::from(u16::from_be_bytes([*high, *low]));
                    let Some(segment) = tail.get(2..length) else {
                        return false;
                    };
                    if marker == 0xE1 && segment.starts_with(b"Exif\0\0") {
                        return true;
                    }
                    rest = &tail[length..];
                }
            }
        }
        return false;
    }
    if let Some(mut rest) = bytes.strip_prefix(b"\x89PNG\r\n\x1a\n".as_slice()) {
        while rest.len() >= 12 {
            let length = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
            let kind = &rest[4..8];
            if kind == b"eXIf" {
                return true;
            }
            if kind == b"IEND" {
                return false;
            }
            let Some(next) = length.checked_add(12).and_then(|end| rest.get(end..)) else {
                return false;
            };
            rest = next;
        }
        return false;
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let mut rest = &bytes[12..];
        while rest.len() >= 8 {
            let length = u32::from_le_bytes([rest[4], rest[5], rest[6], rest[7]]) as usize;
            if &rest[..4] == b"EXIF" {
                return true;
            }
            let padded = length + (length & 1);
            let Some(next) = padded.checked_add(8).and_then(|end| rest.get(end..)) else {
                return false;
            };
            rest = next;
        }
    }
    false
}

fn preferred_resolution<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    fact: Id,
) -> Option<RawHandle> {
    let sanitized: BTreeSet<[u8; 32]> = find!(
        handle: RawHandle,
        pattern!(facts, [{ fact @ archive_schema::content_fact::sanitized_to: ?handle }])
    )
    .map(|handle| handle.raw)
    .collect();
    let candidates: BTreeSet<[u8; 32]> = find!(
        handle: RawHandle,
        pattern!(facts, [{ fact @ archive_schema::content_fact::resolved_to: ?handle }])
    )
    .map(|handle| handle.raw)
    .collect();
    candidates
        .into_iter()
        .map(|raw| {
            let handle = RawHandle::new(raw);
            let bytes = try_read_raw(texts, handle);
            let rank = (
                !sanitized.contains(&raw),
                bytes.is_some(),
                bytes.as_deref().is_some_and(carries_exif),
                bytes.as_ref().map_or(0, |b| b.len()),
                std::cmp::Reverse(raw),
            );
            (rank, handle)
        })
        .max_by(|(left, _), (right, _)| left.cmp(right))
        .map(|(_, handle)| handle)
}

fn node_directions<P: TriblePattern>(facts: &P, node: Id) -> BTreeSet<Id> {
    find!(
        direction: Id,
        pattern!(facts, [
            { node @ archive_schema::block::holds: _?fact },
            { _?fact @ archive_schema::content_fact::direction: ?direction },
        ])
    )
    .collect()
}

fn turn_of<P: TriblePattern>(facts: &P, node: Id) -> Vec<Id> {
    let directions = node_directions(facts, node);
    let mut run = vec![node];
    if directions.len() != 1 {
        return run;
    }
    let mut cursor = node;
    loop {
        let previous: Vec<Id> = find!(
            previous: Id,
            pattern!(facts, [{ cursor @ archive_schema::block::previous: ?previous }])
        )
        .collect();
        match previous.as_slice() {
            [single] if node_directions(facts, *single) == directions && !run.contains(single) => {
                run.insert(0, *single);
                cursor = *single;
            }
            _ => break,
        }
    }
    let mut cursor = node;
    loop {
        let next: Vec<Id> = find!(
            next: Id,
            pattern!(facts, [{ ?next @ archive_schema::block::previous: cursor }])
        )
        .collect();
        match next.as_slice() {
            [single] if node_directions(facts, *single) == directions && !run.contains(single) => {
                run.push(*single);
                cursor = *single;
            }
            _ => break,
        }
    }
    run
}

// ---------------------------------------------------------------------------
// Safety-classifier withholding (matching `faculties::archive::operations`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default)]
struct Reading<'a> {
    force: bool,
    provider: Option<&'a str>,
}

enum Guard {
    Clear,
    Note(String),
    Withhold(String),
}

fn brings_input<P: TriblePattern>(facts: &P, node: Id) -> bool {
    !exists!(pattern!(facts, [{
        node @ archive_schema::block::responds_to: _?call
    }])) && find!(
        modality: Id,
        pattern!(facts, [
            { node @ archive_schema::block::holds: _?fact },
            { _?fact @
                archive_schema::content_fact::direction: archive_schema::content_fact::direction::IN,
                archive_schema::content_fact::modality: ?modality },
        ])
    )
    .any(|modality| {
        modality != archive_schema::content_fact::modality::EVENT
            && modality != archive_schema::content_fact::modality::TOOL_RESULT
    })
}

fn block_timestamps<P: TriblePattern>(facts: &P, block: Id) -> Vec<(i128, i128)> {
    find!(
        value: IntervalValue,
        pattern!(facts, [{ block @ archive_schema::block::timestamp: ?value }])
    )
    .filter_map(decode_interval)
    .collect()
}

fn classifier_stop<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    node: Id,
) -> Result<Option<(&'static str, String)>, String> {
    let stop_handles: [(&'static str, TextHandle); 2] = [
        (CLASSIFIER_STOPS[0].0, text_handle(CLASSIFIER_STOPS[0].1)),
        (CLASSIFIER_STOPS[1].0, text_handle(CLASSIFIER_STOPS[1].1)),
    ];
    let mut came_from = BTreeMap::from([(node, node)]);
    let mut pending = vec![node];
    while let Some(cursor) = pending.pop() {
        for next in find!(
            next: Id,
            pattern!(facts, [{ ?next @ archive_schema::block::previous: cursor }])
        ) {
            if let Some((provider, _)) = stop_handles.iter().find(|(_, stop)| {
                exists!(pattern!(facts, [
                    { next @ archive_schema::block::holds: _?fact },
                    { _?fact @ archive_schema::content_fact::payload: *stop },
                ]))
            }) {
                let mut models = BTreeSet::new();
                let mut step = cursor;
                loop {
                    for model in find!(
                        model: TextHandle,
                        pattern!(facts, [{
                            _?receipt @ archive_schema::source_projection::projects_to: step,
                            archive_schema::source_projection::raw_model: ?model
                        }])
                    )
                    .chain(find!(
                        model: TextHandle,
                        pattern!(facts, [
                            { step @ archive_schema::block::responds_to: _?call },
                            { _?receipt @ archive_schema::source_projection::projects_to: _?call,
                              archive_schema::source_projection::raw_model: ?model },
                        ])
                    )) {
                        models.insert(read_text(texts, model)?);
                    }
                    if step == node {
                        break;
                    }
                    step = came_from[&step];
                }
                models.remove("<synthetic>");
                let turn = if models.is_empty() {
                    "an Anthropic model's turn".to_owned()
                } else {
                    format!(
                        "a {} turn",
                        models.into_iter().collect::<Vec<_>>().join("/")
                    )
                };
                let at = block_timestamps(facts, next).into_iter().min();
                return Ok(Some((
                    *provider,
                    format!(
                        "a safety classifier stopped {turn} right after this content at {} \
                         (stop {next:X})",
                        format_interval(at)
                    ),
                )));
            }
            if !brings_input(facts, next) && !came_from.contains_key(&next) {
                came_from.insert(next, cursor);
                pending.push(next);
            }
        }
    }
    Ok(None)
}

fn guard<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    node: Id,
    reading: Reading<'_>,
) -> Result<Guard, String> {
    if reading.force {
        return Ok(Guard::Clear);
    }
    let Some((provider, stopped)) = classifier_stop(facts, texts, node)? else {
        return Ok(Guard::Clear);
    };
    let known = |declared: &str| PROVIDERS.iter().any(|p| declared.eq_ignore_ascii_case(p));
    Ok(match reading.provider {
        Some(declared) if known(declared) && !declared.eq_ignore_ascii_case(provider) => {
            Guard::Note(format!(
                "note {node:X}: {stopped}; printed for a reader declaring {declared}"
            ))
        }
        Some(declared) if !known(declared) => Guard::Withhold(format!(
            "withheld {node:X}: {stopped}; the reader's provider {declared:?} is none of {}, \
             so it is read as undeclared; use --force to print it",
            PROVIDERS.join(", ")
        )),
        _ => Guard::Withhold(format!(
            "withheld {node:X}: {stopped}; use --force to print it"
        )),
    })
}

fn classifier_stopped<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    let mut stopped = BTreeSet::new();
    for (_, stop) in CLASSIFIER_STOPS {
        let stop_h = text_handle(stop);
        let mut pending: Vec<Id> = find!(
            node: Id,
            pattern!(facts, [
                { ?node @ archive_schema::block::holds: _?fact },
                { _?fact @ archive_schema::content_fact::payload: stop_h },
            ])
        )
        .collect();
        while let Some(cursor) = pending.pop() {
            for before in find!(
                before: Id,
                pattern!(facts, [{ cursor @ archive_schema::block::previous: ?before }])
            ) {
                if stopped.insert(before) && !brings_input(facts, before) {
                    pending.push(before);
                }
            }
        }
    }
    stopped
}

// ---------------------------------------------------------------------------
// Labels, actors, library files, projections & blocks
// ---------------------------------------------------------------------------

fn entity_label<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    id: Id,
    namespace: &str,
) -> Result<String, String> {
    let names: BTreeSet<String> = find!(
        value: TextHandle,
        pattern!(facts, [{ id @ metadata::name: ?value }])
    )
    .map(|handle| read_text(texts, handle))
    .collect::<Result<_, _>>()?;
    if names.is_empty() {
        Ok(format!("{namespace}:{id:X}"))
    } else {
        Ok(names.into_iter().collect::<Vec<_>>().join(" / "))
    }
}

fn attr_texts<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    entity: Id,
    attribute: &triblespace::core::attribute::Attribute<Handle<UTF8String>>,
) -> Result<Vec<String>, String> {
    let handles: BTreeSet<TextHandle> = find!(
        text: TextHandle,
        pattern!(facts, [{ entity @ attribute: ?text }])
    )
    .collect();
    handles
        .into_iter()
        .map(|handle| read_text(texts, handle))
        .collect()
}

fn projection_actor<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    projection: Id,
) -> Result<String, String> {
    let mut values = Vec::new();
    for attribute in [
        &*archive_schema::source_projection::raw_author,
        &*archive_schema::source_projection::raw_role,
        &*archive_schema::source_projection::raw_model,
    ] {
        let handles: BTreeSet<TextHandle> = find!(
            value: TextHandle,
            pattern!(facts, [{ projection @ attribute: ?value }])
        )
        .collect();
        for handle in handles {
            values.push(read_text(texts, handle)?);
        }
    }
    let mut actor = if values.is_empty() {
        "<unattributed>".to_owned()
    } else {
        values.join("/")
    };
    if exists!(pattern!(facts, [{
        projection @ metadata::tag: archive_schema::source_projection::COMPACTION_SUMMARY
    }])) {
        actor.push_str(" [source compaction summary]");
    }
    let outcomes: BTreeSet<TextHandle> = find!(
        outcome: TextHandle,
        pattern!(facts, [{ projection @ archive_schema::source_projection::raw_outcome: ?outcome }])
    )
    .collect();
    for outcome in outcomes {
        write!(actor, " [source outcome {}]", read_text(texts, outcome)?).unwrap();
    }
    Ok(actor)
}

fn render_parts<P: TriblePattern>(
    out: &mut String,
    facts: &P,
    texts: &HostTexts<'_>,
    block: Id,
    include_all: bool,
) -> Result<(), String> {
    for target in find!(
        target: Id,
        pattern!(facts, [{ block @ archive_schema::block::responds_to: ?target }])
    ) {
        writeln!(out, "responds_to: {target:X}").unwrap();
    }
    let held: BTreeSet<(Id, Id, Id)> = find!(
        (fact: Id, modality: Id, direction: Id),
        pattern!(facts, [
            { block @ archive_schema::block::holds: ?fact },
            { ?fact @
                archive_schema::content_fact::modality: ?modality,
                archive_schema::content_fact::direction: ?direction },
        ])
    )
    .collect();
    for (fact, modality, direction) in held {
        if !include_all && modality != archive_schema::content_fact::modality::TEXT {
            continue;
        }
        writeln!(
            out,
            "fact: {} {} id={fact:X}",
            entity_label(facts, texts, modality, "modality")?,
            entity_label(facts, texts, direction, "direction")?,
        )
        .unwrap();
        for text in find!(
            text: TextHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::payload: ?text }])
        ) {
            writeln!(out, "  text:").unwrap();
            for line in read_text(texts, text)?.lines() {
                writeln!(out, "    {line}").unwrap();
            }
        }
        for blob in find!(
            blob: RawHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::blob: ?blob }])
        ) {
            writeln!(out, "  resident_blob: {}", hex_encode_upper(&blob.raw)).unwrap();
        }
        for pointer in find!(
            pointer: TextHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::asset_pointer: ?pointer }])
        ) {
            writeln!(out, "  external_pointer: {}", read_text(texts, pointer)?).unwrap();
        }
        for (label, attribute) in [
            ("media_type", &*archive_schema::content_fact::media_type),
            (
                "asset_namespace",
                &*archive_schema::content_fact::asset_namespace,
            ),
        ] {
            for value in find!(value: Id, pattern!(facts, [{ fact @ attribute: ?value }])) {
                writeln!(out, "  {label}: {value:X}").unwrap();
            }
        }
        for size in find!(
            size: Inline<U256BE>,
            pattern!(facts, [{ fact @ archive_schema::content_fact::asset_size: ?size }])
        ) {
            if let Ok(size) = size.try_from_inline::<u128>() {
                writeln!(out, "  size: {size}").unwrap();
            }
        }
        for resolution in find!(
            resolution: RawHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::resolved_to: ?resolution }])
        ) {
            writeln!(out, "  resolution: {}", hex_encode_upper(&resolution.raw)).unwrap();
        }
        for sanitized in find!(
            sanitized: RawHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::sanitized_to: ?sanitized }])
        ) {
            writeln!(
                out,
                "  sanitized_resolution: {}",
                hex_encode_upper(&sanitized.raw)
            )
            .unwrap();
        }
        let resolutions = find!(
            resolution: RawHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::resolved_to: ?resolution }])
        )
        .count();
        if resolutions > 1 {
            if let Some(preferred) = preferred_resolution(facts, texts, fact) {
                writeln!(
                    out,
                    "  preferred_resolution: {}",
                    hex_encode_upper(&preferred.raw)
                )
                .unwrap();
            }
        }
        for document in find!(
            document: TextHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::page_of: ?document }])
        ) {
            writeln!(out, "  page_of: {}", read_text(texts, document)?).unwrap();
        }
        for page in find!(
            page: Inline<U256BE>,
            pattern!(facts, [{ fact @ archive_schema::content_fact::page: ?page }])
        ) {
            if let Ok(page) = page.try_from_inline::<u128>() {
                writeln!(out, "  page: {page}").unwrap();
            }
        }
    }
    Ok(())
}

fn render_or_withhold<P: TriblePattern>(
    out: &mut String,
    facts: &P,
    texts: &HostTexts<'_>,
    block: Id,
    include_all: bool,
    reading: Reading<'_>,
) -> Result<(), String> {
    match guard(facts, texts, block, reading)? {
        Guard::Withhold(line) => {
            writeln!(out, "{line}").unwrap();
            return Ok(());
        }
        Guard::Note(line) => writeln!(out, "{line}").unwrap(),
        Guard::Clear => {}
    }
    render_parts(out, facts, texts, block, include_all)
}

fn render_projection<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    projection: Id,
    reading: Reading<'_>,
) -> Result<String, String> {
    let mut out = String::new();
    writeln!(out, "projection: {projection:X}").unwrap();
    if exists!(pattern!(facts, [{
        projection @ metadata::tag: archive_schema::source_projection::COMPACTION_SUMMARY
    }])) {
        writeln!(out, "source_summary: compaction").unwrap();
    }
    for (label, attribute) in [
        (
            "source_namespace",
            &*archive_schema::source_projection::source_namespace,
        ),
        (
            "semantic_predecessor_support",
            &*archive_schema::source_projection::semantic_predecessor_support,
        ),
        ("author", &*archive_schema::source_projection::author),
        (
            "experiencer",
            &*archive_schema::source_projection::experiencer,
        ),
    ] {
        for value in find!(value: Id, pattern!(facts, [{ projection @ attribute: ?value }])) {
            writeln!(out, "{label}: {value:X}").unwrap();
        }
    }
    for (label, attribute) in [
        (
            "source_locator",
            &*archive_schema::source_projection::source_locator,
        ),
        (
            "raw_author",
            &*archive_schema::source_projection::raw_author,
        ),
        ("raw_role", &*archive_schema::source_projection::raw_role),
        ("raw_model", &*archive_schema::source_projection::raw_model),
        (
            "raw_outcome",
            &*archive_schema::source_projection::raw_outcome,
        ),
    ] {
        for value in find!(
            value: TextHandle,
            pattern!(facts, [{ projection @ attribute: ?value }])
        ) {
            writeln!(out, "{label}: {}", read_text(texts, value)?).unwrap();
        }
    }
    for model in find!(
        model: Id,
        pattern!(facts, [{ projection @ archive_schema::source_projection::generated_by: ?model }])
    ) {
        let mut names = Vec::new();
        for name in find!(name: TextHandle, pattern!(facts, [{ model @ metadata::name: ?name }])) {
            names.push(read_text(texts, name)?);
        }
        writeln!(out, "generated_by: {model:X} {}", names.join(", ")).unwrap();
    }
    for raw in find!(
        raw: RawHandle,
        pattern!(facts, [{ projection @ archive_schema::source_projection::raw_record: ?raw }])
    ) {
        writeln!(out, "raw_record: {}", hex_encode_upper(&raw.raw)).unwrap();
    }
    for resolution in find!(
        resolution: RawHandle,
        pattern!(facts, [{ projection @ archive_schema::source_projection::resolution: ?resolution }])
    ) {
        writeln!(
            out,
            "selected_resolution: {}",
            hex_encode_upper(&resolution.raw)
        )
        .unwrap();
    }
    for timestamp in find!(
        timestamp: IntervalValue,
        pattern!(facts, [{
            projection @ archive_schema::source_projection::source_timestamp: ?timestamp
        }])
    ) {
        if let Some(ts) = decode_interval(timestamp) {
            writeln!(out, "source_timestamp: {}", format_interval(Some(ts))).unwrap();
        }
    }
    let blocks: BTreeSet<Id> = find!(
        block: Id,
        pattern!(facts, [{ projection @ archive_schema::source_projection::projects_to: ?block }])
    )
    .collect();
    for block in blocks {
        writeln!(out, "block: {block:X}").unwrap();
        for timestamp in block_timestamps(facts, block) {
            writeln!(out, "block_timestamp: {}", format_interval(Some(timestamp))).unwrap();
        }
        for previous in find!(
            previous: Id,
            pattern!(facts, [{ block @ archive_schema::block::previous: ?previous }])
        ) {
            writeln!(out, "block_previous: {previous:X}").unwrap();
        }
        render_or_withhold(&mut out, facts, texts, block, true, reading)?;
    }
    Ok(out)
}

fn library_file<P: TriblePattern>(facts: &P, id: &str) -> Option<Id> {
    Id::from_hex(id.trim()).filter(|id| {
        exists!(pattern!(facts, [{
            id @ metadata::tag: &archive_schema::library_file::KIND
        }]))
    })
}

fn library_media_types<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    file: Id,
) -> Result<Vec<String>, String> {
    let media_types: BTreeSet<Id> = find!(
        media_type: Id,
        pattern!(facts, [{ file @ archive_schema::content_fact::media_type: ?media_type }])
    )
    .collect();
    media_types
        .into_iter()
        .map(|media_type| entity_label(facts, texts, media_type, "media-type"))
        .collect()
}

fn render_library_file<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    file: Id,
) -> Result<String, String> {
    let mut out = String::new();
    writeln!(out, "library_file: {file:X}").unwrap();
    for namespace in find!(
        namespace: Id,
        pattern!(facts, [{ file @ archive_schema::source_projection::source_namespace: ?namespace }])
    ) {
        writeln!(out, "source_namespace: {namespace:X}").unwrap();
    }
    for (label, attribute) in [
        ("name", &*metadata::name),
        (
            "source_locator",
            &*archive_schema::source_projection::source_locator,
        ),
        (
            "origin_message",
            &*archive_schema::library_file::origin_message,
        ),
        ("generation", &*archive_schema::library_file::generation),
        (
            "asset_pointer",
            &*archive_schema::content_fact::asset_pointer,
        ),
    ] {
        for text in attr_texts(facts, texts, file, attribute)? {
            writeln!(out, "{label}: {text}").unwrap();
        }
    }
    for time in find!(
        time: IntervalValue,
        pattern!(facts, [{ file @ archive_schema::source_projection::source_timestamp: ?time }])
    ) {
        if let Some(ts) = decode_interval(time) {
            writeln!(out, "source_timestamp: {}", format_interval(Some(ts))).unwrap();
        }
    }
    for media_type in library_media_types(facts, texts, file)? {
        writeln!(out, "media_type: {media_type}").unwrap();
    }
    for bytes in find!(
        bytes: RawHandle,
        pattern!(facts, [{ file @ archive_schema::content_fact::blob: ?bytes }])
    ) {
        writeln!(out, "bytes: blake3:{}", hex_encode_upper(&bytes.raw)).unwrap();
        let nodes: BTreeSet<Id> = find!(
            node: Id,
            pattern!(facts, [
                { ?node @ archive_schema::block::holds: _?fact },
                { _?fact @ archive_schema::content_fact::resolved_to: bytes },
            ])
        )
        .chain(find!(
            node: Id,
            pattern!(facts, [
                { ?node @ archive_schema::block::holds: _?fact },
                { _?fact @ archive_schema::content_fact::blob: bytes },
            ])
        ))
        .collect();
        for node in nodes {
            writeln!(out, "held_by_node: {node:X}").unwrap();
        }
    }
    Ok(out)
}

fn occurrence_times<P: TriblePattern>(facts: &P, node: Id) -> Vec<(i128, i128)> {
    find!(
        value: IntervalValue,
        pattern!(facts, [
            { _?witness @ v3::witness::projects_to: node },
            { _?occurrence @ v3::occurrence::of: _?witness, v3::witness::timestamp: ?value }
        ])
    )
    .filter_map(decode_interval)
    .collect()
}

fn render_block<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    block: Id,
    include_all_parts: bool,
    reading: Reading<'_>,
) -> Result<String, String> {
    let mut out = String::new();
    writeln!(out, "block: {block:X}").unwrap();
    let timestamp = block_timestamps(facts, block)
        .into_iter()
        .min()
        .or_else(|| {
            find!(
                value: IntervalValue,
                pattern!(facts, [{
                    _?receipt @ archive_schema::source_projection::projects_to: block,
                    archive_schema::source_projection::source_timestamp: ?value
                }])
            )
            .filter_map(decode_interval)
            .min()
        })
        .or_else(|| occurrence_times(facts, block).into_iter().min());
    writeln!(out, "timestamp: {}", format_interval(timestamp)).unwrap();
    for previous in find!(
        previous: Id,
        pattern!(facts, [{ block @ archive_schema::block::previous: ?previous }])
    ) {
        writeln!(out, "previous: {previous:X}").unwrap();
    }
    let turn = turn_of(facts, block);
    if let (Some(first), Some(last)) = (turn.first(), turn.last()) {
        writeln!(out, "turn: {first:X}..{last:X} ({} node(s))", turn.len()).unwrap();
    }
    let receipts: BTreeSet<Id> = find!(
        receipt: Id,
        pattern!(facts, [{ ?receipt @ archive_schema::source_projection::projects_to: block }])
    )
    .collect();
    for receipt in receipts {
        let locators: BTreeSet<TextHandle> = find!(
            locator: TextHandle,
            pattern!(facts, [{
                receipt @ archive_schema::source_projection::source_locator: ?locator
            }])
        )
        .collect();
        let mut names = Vec::with_capacity(locators.len());
        for locator in locators {
            names.push(read_text(texts, locator)?);
        }
        writeln!(
            out,
            "receipt: {receipt:X} {} {}",
            names.join(" "),
            projection_actor(facts, texts, receipt)?,
        )
        .unwrap();
    }
    render_or_withhold(&mut out, facts, texts, block, include_all_parts, reading)?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Prefix resolution via `HostFacts::domain_in_range` (`GenId::encode` bounds)
// ---------------------------------------------------------------------------

fn normalize_prefix(prefix: &str) -> Result<String, String> {
    let prefix = prefix.trim();
    if prefix.is_empty() || prefix.len() > 32 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Archive projection prefix must contain 1..=32 hexadecimal digits".to_owned());
    }
    Ok(prefix.to_ascii_uppercase())
}

fn prefix_range(prefix: &str) -> (RawId, RawId) {
    let pad = |filled: String| {
        u128::from_str_radix(&filled, 16)
            .expect("a normalized prefix is hexadecimal")
            .to_be_bytes()
    };
    (pad(format!("{prefix:0<32}")), pad(format!("{prefix:F<32}")))
}

#[derive(Debug, PartialEq)]
enum Named {
    Projection(Id),
    Block(Id),
}

fn resolve_in(facts: &HostFacts<'_>, prefix: &str) -> Result<Named, String> {
    let prefix = normalize_prefix(prefix)?;
    if prefix.len() == 32 {
        let found = Id::from_hex(&prefix).and_then(|id| {
            if exists!(pattern!(facts, [{
                id @ metadata::tag: &archive_schema::source_projection::KIND
            }])) {
                Some(Named::Projection(id))
            } else if exists!(pattern!(facts, [{ id @ archive_schema::block::holds: _?fact }])) {
                Some(Named::Block(id))
            } else {
                None
            }
        });
        return found
            .ok_or_else(|| format!("no Archive source projection or block matches {prefix}"));
    }
    let (min, max) = prefix_range(&prefix);
    let min_val = GenId::encode(min);
    let max_val = GenId::encode(max);
    let projections: BTreeSet<Id> = find!(
        projection: Id,
        and!(
            pattern!(facts, [{
                ?projection @ metadata::tag: &archive_schema::source_projection::KIND
            }]),
            facts.domain_in_range(projection, min_val, max_val),
        )
    )
    .collect();
    match projections.len() {
        0 => {}
        1 => return Ok(Named::Projection(*projections.first().unwrap())),
        many => {
            return Err(format!(
                "Archive prefix {prefix} is ambiguous: it matches {many} source projection(s)"
            ))
        }
    }
    let blocks: BTreeSet<Id> = find!(
        block: Id,
        and!(
            pattern!(facts, [{ ?block @ archive_schema::block::holds: _?fact }]),
            facts.domain_in_range(block, min_val, max_val),
        )
    )
    .collect();
    match blocks.len() {
        0 => Err(format!(
            "no Archive source projection or block matches {prefix}"
        )),
        1 => Ok(Named::Block(*blocks.first().unwrap())),
        many => Err(format!(
            "Archive prefix {prefix} is ambiguous: it matches {many} block(s)"
        )),
    }
}

// ---------------------------------------------------------------------------
// Conversation locators (`session/`, `thread/`, `zooid/`) & `zooid_tail`
// ---------------------------------------------------------------------------

enum Locator {
    Session(String),
    Thread(String),
    Zooid(String),
}

impl Locator {
    fn parse(id: &str) -> Option<Self> {
        if id
            .strip_prefix("session/")
            .is_some_and(|rest| !rest.is_empty())
        {
            Some(Self::Session(id.to_owned()))
        } else if id
            .strip_prefix("thread/")
            .is_some_and(|rest| !rest.is_empty())
        {
            Some(Self::Thread(id.to_owned()))
        } else if id
            .strip_prefix("zooid/")
            .is_some_and(|rest| !rest.is_empty())
        {
            Some(Self::Zooid(id.to_owned()))
        } else {
            None
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Session(s) | Self::Thread(s) | Self::Zooid(s) => s,
        }
    }
}

#[derive(Clone, Copy)]
struct Leaf {
    node: Id,
    receipt: Id,
    at: Option<(i128, i128)>,
    continued: bool,
}

fn node_time<P: TriblePattern>(facts: &P, node: Id, receipt: Option<Id>) -> Option<(i128, i128)> {
    block_timestamps(facts, node)
        .into_iter()
        .max_by_key(|(_, upper)| *upper)
        .or_else(|| {
            let receipt = receipt?;
            find!(
                value: IntervalValue,
                pattern!(facts, [{
                    receipt @ archive_schema::source_projection::source_timestamp: ?value
                }])
            )
            .filter_map(decode_interval)
            .max_by_key(|(_, upper)| *upper)
        })
        .or_else(|| {
            occurrence_times(facts, node)
                .into_iter()
                .max_by_key(|(_, upper)| *upper)
        })
}

fn subagent_receipt<P: TriblePattern>(facts: &P, receipt: Id) -> bool {
    let subagent = text_handle("subagent");
    exists!(pattern!(facts, [{
        receipt @ archive_schema::source_projection::raw_thread_source: subagent
    }])) || exists!(pattern!(facts, [{
        receipt @ archive_schema::source_projection::source_detail: _?detail
    }]))
}

fn selected_receipts<P: TriblePattern>(facts: &P, locator: &Locator) -> Vec<(Id, Id)> {
    let name_h = text_handle(locator.name());
    match locator {
        Locator::Session(_) => find!(
            (receipt: Id, node: Id),
            pattern!(facts, [{
                ?receipt @
                    archive_schema::source_projection::source_locator: name_h,
                    archive_schema::source_projection::projects_to: ?node
            }])
        )
        .filter(|(receipt, _)| !subagent_receipt(facts, *receipt))
        .collect(),
        Locator::Thread(_) => find!(
            (receipt: Id, node: Id),
            pattern!(facts, [{
                ?receipt @
                    archive_schema::source_projection::source_thread: name_h,
                    archive_schema::source_projection::projects_to: ?node
            }])
        )
        .collect(),
        Locator::Zooid(_) => Vec::new(),
    }
}

fn hexes(ids: &[Id]) -> String {
    ids.iter()
        .map(|id| format!("{id:x}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn context_nodes<P: TriblePattern>(facts: &P, ctx: Id) -> Vec<Id> {
    fn sorted_ids(values: impl Iterator<Item = Id>) -> Vec<Id> {
        let mut ids: Vec<_> = values.collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }
    let occurrences = sorted_ids(find!(
        id: Id,
        pattern!(facts, [{ ?id @ v3::context::in_context: ctx }])
    ));
    let occurrences = SortedSlice::new_unchecked(&occurrences);
    let witnesses = sorted_ids(find!(
        id: Id,
        temp!((o), and!(
            occurrences.has(o),
            pattern!(facts, [{ ?o @ v3::occurrence::of: ?id }])
        ))
    ));
    let witnesses = SortedSlice::new_unchecked(&witnesses);
    sorted_ids(find!(
        id: Id,
        temp!((w), and!(
            witnesses.has(w),
            pattern!(facts, [{ ?w @ v3::witness::projects_to: ?id }])
        ))
    ))
}

fn has_later_tail<P: TriblePattern>(facts: &P, tail: Id, tails: &BTreeSet<Id>) -> bool {
    if tails.len() < 2 {
        return false;
    }
    let mut seen = BTreeSet::from([tail]);
    let mut frontier = vec![tail];
    while let Some(earlier) = frontier.pop() {
        for later in find!(later: Id, pattern!(facts, [{ ?later @ v3::node::previous: earlier }])) {
            if seen.insert(later) {
                if tails.contains(&later) {
                    return true;
                }
                frontier.push(later);
            }
        }
    }
    false
}

fn zooid_tail<P: TriblePattern>(facts: &P, name: &str) -> Result<Option<Id>, String> {
    let handle: TextHandle = name.to_owned().to_blob().get_handle();
    let contexts: BTreeSet<Id> = find!(
        context: Id,
        pattern!(facts, [{ ?context @ v3::context::zooid: handle }])
    )
    .collect();
    if contexts.is_empty() {
        return Ok(None);
    }

    let mut tails: BTreeMap<Id, Id> = BTreeMap::new();
    let mut continued: BTreeSet<Id> = BTreeSet::new();
    let mut empty = Vec::new();
    let mut forked = Vec::new();
    for &ctx in &contexts {
        let held = context_nodes(facts, ctx);
        if held.is_empty() {
            empty.push(ctx);
            continue;
        }
        let members = SortedSlice::new_unchecked(&held);
        continued.extend(find!(
            tail: Id,
            temp!((later), and!(
                members.has(later),
                pattern!(facts, [{ ?later @ v3::node::continues: ?tail }])
            ))
        ));
        let followed: BTreeSet<Id> = find!(
            earlier: Id,
            temp!((later), and!(
                members.has(later),
                pattern!(facts, [{ ?later @ v3::node::previous: ?earlier }])
            ))
        )
        .collect();
        let ends: Vec<_> = held
            .into_iter()
            .filter(|id| !followed.contains(id))
            .collect();
        match ends.as_slice() {
            [tail] => {
                tails.insert(ctx, *tail);
            }
            _ => forked.push(format!("context {ctx:x} ends at {}", hexes(&ends))),
        }
    }
    if !empty.is_empty() {
        return Err(format!(
            "zooid {name}: context(s) {} name it but hold no archived node",
            hexes(&empty)
        ));
    }
    if !forked.is_empty() {
        return Err(format!("zooid {name}: {}", forked.join("; ")));
    }

    let distinct: BTreeSet<Id> = tails.values().copied().collect();
    for &ctx in &contexts {
        continued.extend(find!(
            tail: Id,
            pattern!(facts, [{ ctx @ v3::context::continues: ?tail }])
        ));
    }
    let newest: Vec<Id> = distinct
        .iter()
        .copied()
        .filter(|&tail| !continued.contains(&tail) && !has_later_tail(facts, tail, &distinct))
        .collect();
    match newest.as_slice() {
        [tail] => Ok(Some(*tail)),
        [] => Err(format!(
            "zooid {name}: every tail ({}) is continued by another of its contexts; \
             its history has no end",
            hexes(&distinct.into_iter().collect::<Vec<_>>())
        )),
        _ => {
            let by_tail: Vec<String> = newest
                .iter()
                .map(|tail| {
                    let ctxs: Vec<Id> = tails
                        .iter()
                        .filter(|(_, t)| *t == tail)
                        .map(|(ctx, _)| *ctx)
                        .collect();
                    format!("{tail:x} (context {})", hexes(&ctxs))
                })
                .collect();
            Err(format!(
                "zooid {name}: its history diverges into tails {}; none continues the others",
                by_tail.join(", ")
            ))
        }
    }
}

fn conversation_leaf<P: TriblePattern>(
    facts: &P,
    locator: &Locator,
) -> Result<(Id, String), String> {
    if let Locator::Zooid(full) = locator {
        let name = &full["zooid/".len()..];
        let Some(node) = zooid_tail(facts, name)? else {
            return Err(format!("no archived context names {full}"));
        };
        let mut line = format!("zooid: {name}, history ends at {node:X}");
        match node_time(facts, node, None) {
            Some((_, upper)) => write!(line, " at {}", utc(upper)).unwrap(),
            None => line.push_str(", which carries no time"),
        }
        if exists!(pattern!(facts, [{ _?next @ archive_schema::block::previous: node }])) {
            line.push_str("; a node outside the zooid's own contexts follows it");
        }
        return Ok((node, line));
    }
    let name = locator.name();
    let leaves: Vec<Leaf> = selected_receipts(facts, locator)
        .into_iter()
        .map(|(receipt, node)| Leaf {
            node,
            receipt,
            at: node_time(facts, node, Some(receipt)),
            continued: exists!(pattern!(facts, [{
                _?next @ archive_schema::block::previous: node
            }])),
        })
        .collect();
    let newest = |iter: &mut dyn Iterator<Item = Leaf>| {
        iter.max_by_key(|leaf| (leaf.at.map(|(_, upper)| upper), leaf.node, leaf.receipt))
    };
    let Some(leaf) = newest(&mut leaves.iter().copied().filter(|leaf| !leaf.continued))
        .or_else(|| newest(&mut leaves.iter().copied()))
    else {
        return Err(format!("no Archive receipt carries {name}"));
    };
    let mut line = format!("conversation: {name}, newest held leaf {:X}", leaf.node);
    match leaf.at {
        Some((_, upper)) => write!(line, " at {}", utc(upper)).unwrap(),
        None => line.push_str(", which carries no time"),
    }
    if leaf.continued {
        line.push_str("; every leaf it names has a successor, so the material goes on past it");
    }
    Ok((leaf.node, line))
}

// ---------------------------------------------------------------------------
// Thread DAG walking, tail & compact rendering
// ---------------------------------------------------------------------------

fn thread_starts(facts: &HostFacts<'_>, prefix: &str) -> Result<BTreeSet<Id>, String> {
    Ok(match resolve_in(facts, prefix)? {
        Named::Projection(leaf) => find!(
            block: Id,
            pattern!(facts, [{ leaf @ archive_schema::source_projection::projects_to: ?block }])
        )
        .collect(),
        Named::Block(block) => BTreeSet::from([block]),
    })
}

fn reading_order(parents: &BTreeMap<Id, BTreeSet<Id>>) -> Result<Vec<Id>, String> {
    let mut indegree: BTreeMap<Id, usize> = parents
        .iter()
        .map(|(block, previous)| {
            let present = previous
                .iter()
                .filter(|parent| parents.contains_key(*parent))
                .count();
            (*block, present)
        })
        .collect();
    let mut children = BTreeMap::<Id, BTreeSet<Id>>::new();
    for (block, previous) in parents {
        for parent in previous
            .iter()
            .filter(|parent| parents.contains_key(*parent))
        {
            children.entry(*parent).or_default().insert(*block);
        }
    }
    let mut ready: BTreeSet<Id> = indegree
        .iter()
        .filter_map(|(block, count)| (*count == 0).then_some(*block))
        .collect();
    let mut ordered = Vec::with_capacity(parents.len());
    while let Some(block) = ready.pop_first() {
        ordered.push(block);
        for child in children.get(&block).into_iter().flatten() {
            let count = indegree
                .get_mut(child)
                .expect("every child has an indegree");
            *count -= 1;
            if *count == 0 {
                ready.insert(*child);
            }
        }
    }
    if ordered.len() != parents.len() {
        return Err("Archive thread contains a block cycle".to_owned());
    }
    Ok(ordered)
}

fn load_thread(facts: &HostFacts<'_>, prefix: &str, limit: usize) -> Result<Vec<Id>, String> {
    if limit == 0 {
        return Err("thread limit must be at least 1".to_owned());
    }
    let mut pending = thread_starts(facts, prefix)?;
    let mut parents = BTreeMap::<Id, BTreeSet<Id>>::new();
    while let Some(block) = pending.pop_first() {
        if parents.contains_key(&block) {
            continue;
        }
        if parents.len() == limit {
            return Err(format!(
                "thread ancestry exceeds {limit} canonical blocks; increase --limit so no fork is hidden"
            ));
        }
        let previous: BTreeSet<Id> = find!(
            previous: Id,
            pattern!(facts, [{ block @ archive_schema::block::previous: ?previous }])
        )
        .collect();
        pending.extend(previous.iter().copied());
        parents.insert(block, previous);
    }
    reading_order(&parents)
}

struct Tail {
    blocks: Vec<Id>,
    at_least: usize,
    complete: bool,
}

fn thread_tail<P: TriblePattern>(
    facts: &P,
    starts: BTreeSet<Id>,
    tail: usize,
) -> Result<Tail, String> {
    if tail == 0 {
        return Err("thread tail must be at least 1".to_owned());
    }
    let mut parents = BTreeMap::<Id, BTreeSet<Id>>::new();
    let mut step = starts.clone();
    'walk: while !step.is_empty() {
        let mut next = BTreeSet::new();
        for block in step {
            if parents.contains_key(&block) {
                continue;
            }
            if parents.len() == tail {
                break 'walk;
            }
            let previous: BTreeSet<Id> = find!(
                previous: Id,
                pattern!(facts, [{ block @ archive_schema::block::previous: ?previous }])
            )
            .collect();
            next.extend(previous.iter().copied());
            parents.insert(block, previous);
        }
        step = next;
    }
    let left_out: BTreeSet<Id> = parents
        .values()
        .flatten()
        .chain(starts.iter())
        .filter(|block| !parents.contains_key(*block))
        .copied()
        .collect();
    Ok(Tail {
        blocks: reading_order(&parents)?,
        at_least: parents.len() + left_out.len(),
        complete: left_out.is_empty(),
    })
}

// ---------------------------------------------------------------------------
// Compact mode & pure-Rust JSON value parser/serializer for `call_gist`
// ---------------------------------------------------------------------------

fn head(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn gist(text: &str, max: usize) -> String {
    let cut = head(text, max);
    let mut line: String = cut
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if cut.len() < text.len() {
        line.push_str("...");
    }
    line
}

enum JsonValue {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn get(&self, key: &str) -> Option<&JsonValue> {
        match self {
            Self::Object(map) => map.get(key),
            _ => None,
        }
    }

    fn write_compact(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(true) => out.push_str("true"),
            Self::Bool(false) => out.push_str("false"),
            Self::Number(raw) => out.push_str(raw),
            Self::String(s) => write_json_string(out, s),
            Self::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write_compact(out);
                }
                out.push(']');
            }
            Self::Object(map) => {
                out.push('{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_string(out, k);
                    out.push(':');
                    v.write_compact(out);
                }
                out.push('}');
            }
        }
    }

    fn to_compact_string(&self) -> String {
        let mut out = String::new();
        self.write_compact(&mut out);
        out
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
            c if (c as u32) < 0x20 => write!(out, "\\u{:04x}", c as u32).unwrap(),
            c => out.push(c),
        }
    }
    out.push('"');
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> JsonParser<'a> {
    fn parse(input: &'a str) -> Option<JsonValue> {
        let mut p = Self {
            bytes: input.as_bytes(),
            pos: 0,
            depth: 0,
        };
        p.skip_ws();
        let val = p.parse_value()?;
        p.skip_ws();
        (p.pos == p.bytes.len()).then_some(val)
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Option<JsonValue> {
        if self.depth >= 128 {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'n' => {
                self.expect_bytes(b"null")?;
                Some(JsonValue::Null)
            }
            b't' => {
                self.expect_bytes(b"true")?;
                Some(JsonValue::Bool(true))
            }
            b'f' => {
                self.expect_bytes(b"false")?;
                Some(JsonValue::Bool(false))
            }
            b'"' => self.parse_string().map(JsonValue::String),
            b'[' => {
                self.depth += 1;
                self.pos += 1;
                self.skip_ws();
                let mut items = Vec::new();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    self.depth -= 1;
                    return Some(JsonValue::Array(items));
                }
                loop {
                    items.push(self.parse_value()?);
                    self.skip_ws();
                    match self.peek()? {
                        b',' => self.pos += 1,
                        b']' => {
                            self.pos += 1;
                            self.depth -= 1;
                            return Some(JsonValue::Array(items));
                        }
                        _ => return None,
                    }
                }
            }
            b'{' => {
                self.depth += 1;
                self.pos += 1;
                self.skip_ws();
                let mut map = BTreeMap::new();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    self.depth -= 1;
                    return Some(JsonValue::Object(map));
                }
                loop {
                    self.skip_ws();
                    let key = self.parse_string()?;
                    self.skip_ws();
                    if self.peek() != Some(b':') {
                        return None;
                    }
                    self.pos += 1;
                    let val = self.parse_value()?;
                    map.insert(key, val);
                    self.skip_ws();
                    match self.peek()? {
                        b',' => self.pos += 1,
                        b'}' => {
                            self.pos += 1;
                            self.depth -= 1;
                            return Some(JsonValue::Object(map));
                        }
                        _ => return None,
                    }
                }
            }
            b'-' | b'0'..=b'9' => self.parse_number().map(JsonValue::Number),
            _ => None,
        }
    }

    fn expect_bytes(&mut self, expected: &[u8]) -> Option<()> {
        if self.bytes.get(self.pos..self.pos + expected.len()) == Some(expected) {
            self.pos += expected.len();
            Some(())
        } else {
            None
        }
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        let slice = self.bytes.get(self.pos..self.pos + 4)?;
        let s = std::str::from_utf8(slice).ok()?;
        let v = u16::from_str_radix(s, 16).ok()?;
        self.pos += 4;
        Some(v)
    }

    fn parse_string(&mut self) -> Option<String> {
        if self.peek() != Some(b'"') {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Some(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos)?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\x08'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            self.expect_bytes(b"\\u")?;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return None;
                            }
                            let cp =
                                0x10000 + (((u32::from(code) - 0xD800) << 10) | (u32::from(low) - 0xDC00));
                            out.push(char::from_u32(cp)?);
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return None;
                        } else {
                            out.push(char::from_u32(u32::from(code))?);
                        }
                    }
                    _ => return None,
                }
            } else if b < 0x20 {
                return None;
            } else {
                let start = self.pos;
                while self.pos < self.bytes.len()
                    && self.bytes[self.pos] != b'"'
                    && self.bytes[self.pos] != b'\\'
                    && self.bytes[self.pos] >= 0x20
                {
                    self.pos += 1;
                }
                let chunk = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
                out.push_str(chunk);
            }
        }
        None
    }

    fn parse_number(&mut self) -> Option<String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek()? {
            b'0' => self.pos += 1,
            b'1'..=b'9' => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return None,
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let raw = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        Some(raw.to_owned())
    }
}

fn call_gist(text: &str) -> String {
    fn one(call: &JsonValue) -> Option<String> {
        let call = call.get("function").unwrap_or(call);
        let name = call.get("name")?.as_str()?;
        let arguments = ["input", "arguments", "args", "parameters"]
            .iter()
            .find_map(|key| call.get(key))
            .map(|value| match value {
                JsonValue::String(text) => text.clone(),
                value => value.to_compact_string(),
            })
            .unwrap_or_default();
        Some(format!("{name} {}", gist(&arguments, GIST)))
    }
    if text.len() <= 1 << 20 {
        if let Some(value) = JsonParser::parse(text) {
            let named = match &value {
                JsonValue::Array(calls) => calls
                    .iter()
                    .map(one)
                    .collect::<Option<Vec<_>>>()
                    .map(|calls| calls.join("; ")),
                call => one(call),
            };
            if let Some(named) = named {
                return named;
            }
        }
    }
    gist(text, GIST)
}

fn compact_record<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    block: Id,
    text_max: usize,
    visibility: Guard,
) -> Result<Option<String>, String> {
    let time = block_timestamps(facts, block)
        .into_iter()
        .min()
        .map(|(lower, _)| utc(lower))
        .unwrap_or_else(|| "untimed".to_owned());
    let mut out = format!("{block:X} {time}\n");
    match visibility {
        Guard::Withhold(line) => {
            writeln!(out, "{line}").unwrap();
            return Ok(Some(out));
        }
        Guard::Note(line) => writeln!(out, "{line}").unwrap(),
        Guard::Clear => {}
    }
    let read = format!("`archive show {block:X}`");
    let held: BTreeSet<(Id, Id, Id)> = find!(
        (fact: Id, modality: Id, direction: Id),
        pattern!(facts, [
            { block @ archive_schema::block::holds: ?fact },
            { ?fact @
                archive_schema::content_fact::modality: ?modality,
                archive_schema::content_fact::direction: ?direction },
        ])
    )
    .collect();
    let mut shown = false;
    for (fact, modality, direction) in held {
        use archive_schema::content_fact::modality as m;
        if modality == m::THINKING {
            continue;
        }
        shown = true;
        let direction = if direction == archive_schema::content_fact::direction::OUT {
            "out"
        } else {
            "in"
        };
        let kind = if modality == m::TEXT {
            "text".to_owned()
        } else if modality == m::TOOL_CALL {
            "call".to_owned()
        } else if modality == m::TOOL_RESULT {
            "result".to_owned()
        } else {
            entity_label(facts, texts, modality, "modality")?
        };
        for payload in find!(
            text: TextHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::payload: ?text }])
        ) {
            let text_str = read_text(texts, payload)?;
            let text: &str = &text_str;
            let size = text.len();
            if modality == m::TEXT {
                let shown_text = head(text, text_max);
                writeln!(out, "{direction} text:").unwrap();
                for line in shown_text.lines() {
                    writeln!(out, "  {line}").unwrap();
                }
                if shown_text.len() < size {
                    writeln!(out, "  ... {size} bytes in all: {read}").unwrap();
                }
            } else if modality == m::TOOL_CALL {
                write!(out, "{direction} call {}", call_gist(text)).unwrap();
                if size > GIST {
                    write!(out, " ({size} bytes: {read})").unwrap();
                }
                writeln!(out).unwrap();
            } else if size <= GIST {
                writeln!(out, "{direction} {kind}: {}", gist(text, GIST)).unwrap();
            } else {
                writeln!(out, "{direction} {kind}: {size} bytes: {read}").unwrap();
            }
        }
        for blob in find!(
            blob: RawHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::blob: ?blob }])
        ) {
            let size = try_read_raw(texts, blob)
                .map(|bytes| bytes.len().to_string())
                .unwrap_or_else(|| "unread".to_owned());
            writeln!(
                out,
                "{direction} {kind}: resident blob, {size} bytes: {read}"
            )
            .unwrap();
        }
        for pointer in find!(
            pointer: TextHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::asset_pointer: ?pointer }])
        ) {
            writeln!(
                out,
                "{direction} {kind}: external {}",
                gist(&read_text(texts, pointer)?, GIST)
            )
            .unwrap();
        }
    }
    Ok(shown.then_some(out))
}

struct Compact {
    records: Vec<(Id, String)>,
    reasoning: usize,
    left_out: BTreeSet<Id>,
}

fn compact_thread<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    starts: BTreeSet<Id>,
    budget: usize,
    reading: Reading<'_>,
) -> Result<Compact, String> {
    let text_max = (budget / 4).max(256);
    let stopped = classifier_stopped(facts);
    let mut parents = BTreeMap::<Id, BTreeSet<Id>>::new();
    let mut rendered = BTreeMap::<Id, String>::new();
    let mut used = 0;
    let mut reasoning = 0;
    let mut step = starts.clone();
    'walk: while !step.is_empty() {
        let mut next = BTreeSet::new();
        for block in step {
            if parents.contains_key(&block) {
                continue;
            }
            let visibility = if stopped.contains(&block) {
                guard(facts, texts, block, reading)?
            } else {
                Guard::Clear
            };
            let rec = compact_record(facts, texts, block, text_max, visibility)?;
            let size = rec.as_ref().map_or(0, |record| record.len() + 4);
            if used + size > budget {
                break 'walk;
            }
            used += size;
            match rec {
                Some(record) => {
                    rendered.insert(block, record);
                }
                None => reasoning += 1,
            }
            let previous: BTreeSet<Id> = find!(
                previous: Id,
                pattern!(facts, [{ block @ archive_schema::block::previous: ?previous }])
            )
            .collect();
            next.extend(previous.iter().copied());
            parents.insert(block, previous);
        }
        step = next;
    }
    let left_out: BTreeSet<Id> = parents
        .values()
        .flatten()
        .chain(starts.iter())
        .filter(|block| !parents.contains_key(*block))
        .copied()
        .collect();
    let records = reading_order(&parents)?
        .into_iter()
        .filter_map(|block| rendered.remove(&block).map(|record| (block, record)))
        .collect();
    Ok(Compact {
        records,
        reasoning,
        left_out,
    })
}

// ---------------------------------------------------------------------------
// Tool entry points
// ---------------------------------------------------------------------------

fn short_id(id: Id) -> String {
    format!("{id:X}").chars().take(8).collect()
}

fn snippet(text: &str, max: usize) -> String {
    let mut out = String::new();
    for (count, ch) in text.chars().enumerate() {
        if count == max {
            out.push_str("...");
            break;
        }
        out.push(if ch == '\n' || ch == '\r' { ' ' } else { ch });
    }
    out
}

fn interval_lower(raw: &RawInline) -> Option<i128> {
    decode_interval(Inline::new(*raw)).map(|(lower, _)| lower)
}

fn projection_time<P: TriblePattern>(facts: &P, projection: Id) -> Option<i128> {
    find!(
        timestamp: IntervalValue,
        pattern!(facts, [{
            projection @ archive_schema::source_projection::source_timestamp: ?timestamp
        }])
    )
    .filter_map(decode_interval)
    .map(|(lower, _)| lower)
    .min()
    .or_else(|| {
        find!(
            timestamp: IntervalValue,
            pattern!(facts, [
                { projection @ archive_schema::source_projection::projects_to: _?block },
                { _?block @ archive_schema::block::timestamp: ?timestamp },
            ])
        )
        .filter_map(decode_interval)
        .map(|(lower, _)| lower)
        .min()
    })
}

fn newest_projections(facts: &HostFacts<'_>, limit: usize) -> (Vec<Id>, bool) {
    let target = if limit == 0 {
        usize::MAX
    } else {
        limit.saturating_add(1)
    };
    let mut receipts = facts
        .iter_attribute_value_entities_rev(archive_schema::source_projection::source_timestamp.id())
        .peekable();
    let mut blocks = facts
        .iter_attribute_value_entities_rev(archive_schema::block::timestamp.id())
        .peekable();
    let is_projection = |projection: Id| {
        exists!(pattern!(facts, [{
            projection @ metadata::tag: &archive_schema::source_projection::KIND
        }]))
    };
    let mut listed = Vec::new();
    while listed.len() < target {
        let Some(raw) = [receipts.peek(), blocks.peek()]
            .into_iter()
            .flatten()
            .map(|(value, _)| *value)
            .max()
        else {
            break;
        };
        let Some(lower) = interval_lower(&raw) else {
            for stream in [&mut receipts, &mut blocks] {
                if stream.peek().is_some_and(|(value, _)| *value == raw) {
                    stream.next();
                }
            }
            continue;
        };
        let at = |value: &(RawInline, Id)| interval_lower(&value.0) == Some(lower);
        let mut candidates = BTreeSet::new();
        while let Some((_, projection)) = receipts.next_if(at) {
            candidates.insert(projection);
        }
        while let Some((_, block)) = blocks.next_if(at) {
            candidates.extend(find!(
                projection: Id,
                pattern!(facts, [{
                    ?projection @ archive_schema::source_projection::projects_to: block
                }])
            ));
        }
        listed.extend(
            candidates
                .into_iter()
                .rev()
                .filter(|projection| {
                    is_projection(*projection) && projection_time(facts, *projection) == Some(lower)
                })
                .take(target - listed.len()),
        );
    }
    let mut truncated = limit > 0 && listed.len() > limit;
    if limit > 0 && listed.len() == limit {
        truncated = find!(
            projection: Id,
            pattern!(facts, [{
                ?projection @ metadata::tag: &archive_schema::source_projection::KIND
            }])
        )
        .any(|projection| projection_time(facts, projection).is_none());
    } else if listed.len() < target {
        let mut untimed: Vec<Id> = find!(
            projection: Id,
            pattern!(facts, [{
                ?projection @ metadata::tag: &archive_schema::source_projection::KIND
            }])
        )
        .filter(|projection| projection_time(facts, *projection).is_none())
        .collect();
        untimed.sort_unstable_by(|left, right| right.cmp(left));
        untimed.dedup();
        listed.extend(untimed.into_iter().take(target - listed.len()));
        truncated = limit > 0 && listed.len() > limit;
    }
    if truncated {
        listed.truncate(limit);
    }
    (listed, truncated)
}

fn block_snippet<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    block: Id,
    reading: Reading<'_>,
) -> Result<String, String> {
    let note = match guard(facts, texts, block, reading)? {
        Guard::Withhold(line) => return Ok(line),
        Guard::Note(line) => format!(" [{line}]"),
        Guard::Clear => String::new(),
    };
    let held: BTreeSet<Id> = find!(
        fact: Id,
        pattern!(facts, [{ block @ archive_schema::block::holds: ?fact }])
    )
    .collect();
    let mut values = Vec::new();
    for fact in held {
        for text in find!(
            text: TextHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::payload: ?text }])
        ) {
            values.push(read_text(texts, text)?);
        }
        for blob in find!(
            blob: RawHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::blob: ?blob }])
        ) {
            values.push(format!("[resident {}]", hex_encode_upper(&blob.raw)));
        }
        for pointer in find!(
            pointer: TextHandle,
            pattern!(facts, [{ fact @ archive_schema::content_fact::asset_pointer: ?pointer }])
        ) {
            values.push(format!("[external {}]", read_text(texts, pointer)?));
        }
    }
    Ok(snippet(&values.join(" "), 120) + &note)
}

fn render_projection_summary<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    projection: Id,
    reading: Reading<'_>,
) -> Result<String, String> {
    let timestamp = find!(
        value: IntervalValue,
        pattern!(facts, [{
            projection @ archive_schema::source_projection::source_timestamp: ?value
        }])
    )
    .filter_map(decode_interval)
    .min()
    .or_else(|| {
        find!(
            value: IntervalValue,
            pattern!(facts, [
                { projection @ archive_schema::source_projection::projects_to: _?block },
                { _?block @ archive_schema::block::timestamp: ?value },
            ])
        )
        .filter_map(decode_interval)
        .min()
    });
    let blocks: BTreeSet<Id> = find!(
        block: Id,
        pattern!(facts, [{
            projection @ archive_schema::source_projection::projects_to: ?block
        }])
    )
    .collect();
    let snippets = blocks
        .into_iter()
        .map(|block| block_snippet(facts, texts, block, reading))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(format!(
        "{} {} {} {}",
        short_id(projection),
        format_interval(timestamp),
        projection_actor(facts, texts, projection)?,
        snippets.join(" / "),
    ))
}

fn library_file_time<P: TriblePattern>(facts: &P, file: Id) -> Option<(i128, i128)> {
    find!(
        time: IntervalValue,
        pattern!(facts, [{ file @ archive_schema::source_projection::source_timestamp: ?time }])
    )
    .filter_map(decode_interval)
    .min()
}

fn run_list_library(
    facts: &HostFacts<'_>,
    texts: &HostTexts<'_>,
    limit: usize,
) -> Result<String, String> {
    let held: BTreeSet<Id> = find!(
        file: Id,
        pattern!(facts, [{ ?file @ metadata::tag: &archive_schema::library_file::KIND }])
    )
    .collect();
    let mut files = Vec::new();
    for file in held {
        let conversation = attr_texts(
            facts,
            texts,
            file,
            &archive_schema::source_projection::source_locator,
        )?;
        files.push((conversation, library_file_time(facts, file), file));
    }
    files.sort();
    let total = files.len();
    let take_count = if limit == 0 {
        total
    } else {
        limit.min(total)
    };
    let mut out = String::new();
    for (conversation, time, file) in files.into_iter().take(take_count) {
        writeln!(
            out,
            "{file:X} {} {} {} {}",
            if conversation.is_empty() {
                "<no conversation>".to_owned()
            } else {
                conversation.join(" / ")
            },
            format_interval(time),
            library_media_types(facts, texts, file)?.join(" / "),
            attr_texts(facts, texts, file, &metadata::name)?.join(" / "),
        )
        .unwrap();
    }
    if take_count < total {
        writeln!(
            out,
            "(showing {take_count} of {total} library files; pass a larger limit or limit=0 for all)"
        )
        .unwrap();
    }
    Ok(out)
}

fn archive_list(host: &Host) -> Result<String, String> {
    host.only_arguments(&["limit", "library", "reader_provider"])?;
    let limit = match host.integer("limit")? {
        None => DEFAULT_LIST_LIMIT,
        Some(v) if v < 0 => return Err("limit must be a non-negative integer".to_owned()),
        Some(v) => usize::try_from(v).map_err(|_| "invalid limit".to_owned())?,
    };
    let library = host.flag("library")?.unwrap_or(false);
    let reader_provider = host.string("reader_provider")?;
    let facts = host.facts(ARCHIVE_SCOPE_ID);
    let texts = host.texts();
    if library {
        return run_list_library(&facts, &texts, limit);
    }
    let reading = Reading {
        force: false,
        provider: reader_provider.as_deref(),
    };
    let mut out = String::new();
    let (projections, truncated) = newest_projections(&facts, limit);
    let shown = projections.len();
    for projection in projections {
        writeln!(
            out,
            "{}",
            render_projection_summary(&facts, &texts, projection, reading)?
        )
        .unwrap();
    }
    if truncated {
        writeln!(
            out,
            "(showing newest {shown} archive projection(s); more exist — pass a larger limit or limit=0 for all)"
        )
        .unwrap();
    }
    Ok(out)
}

fn required_string(host: &Host, key: &str) -> Result<String, String> {
    host.string(key)?
        .ok_or_else(|| format!("missing required argument `{key}`"))
}

fn archive_show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "force", "reader_provider"])?;
    let id = required_string(host, "id")?;
    let force = host.flag("force")?.unwrap_or(false);
    let reader_provider = host.string("reader_provider")?;
    let reading = Reading {
        force,
        provider: reader_provider.as_deref(),
    };
    let facts = host.facts(ARCHIVE_SCOPE_ID);
    let texts = host.texts();
    if let Some(file) = library_file(&facts, &id) {
        return render_library_file(&facts, &texts, file);
    }
    match resolve_in(&facts, &id)? {
        Named::Projection(projection) => render_projection(&facts, &texts, projection, reading),
        Named::Block(block) => render_block(&facts, &texts, block, true, reading),
    }
}

fn archive_thread(host: &Host) -> Result<String, String> {
    host.only_arguments(&[
        "id",
        "limit",
        "tail",
        "compact",
        "max_bytes",
        "force",
        "reader_provider",
    ])?;
    let id = required_string(host, "id")?;
    let limit_raw = host.integer("limit")?;
    let limit = match limit_raw {
        None => DEFAULT_THREAD_LIMIT,
        Some(v) if v <= 0 => return Err("thread limit must be at least 1".to_owned()),
        Some(v) => usize::try_from(v).map_err(|_| "invalid thread limit".to_owned())?,
    };
    let tail = match host.integer("tail")? {
        None => None,
        Some(v) if v <= 0 => return Err("thread tail must be at least 1".to_owned()),
        Some(v) => Some(usize::try_from(v).map_err(|_| "invalid thread tail".to_owned())?),
    };
    let compact = host.flag("compact")?.unwrap_or(false);
    let max_bytes = match host.integer("max_bytes")? {
        None => None,
        Some(v) if v < 0 => return Err("invalid max_bytes".to_owned()),
        Some(v) => Some(usize::try_from(v).map_err(|_| "invalid max_bytes".to_owned())?),
    };
    let force = host.flag("force")?.unwrap_or(false);
    let reader_provider = host.string("reader_provider")?;
    let reading = Reading {
        force,
        provider: reader_provider.as_deref(),
    };

    if compact {
        if tail.is_some() {
            return Err("a compact thread walks to its byte cap; tail does not apply".to_owned());
        }
        let max_bytes = max_bytes.unwrap_or(DEFAULT_MAX_BYTES);
        if max_bytes < MIN_MAX_BYTES {
            return Err(format!(
                "a compact thread needs --max-bytes of at least {MIN_MAX_BYTES}"
            ));
        }
        let facts = host.facts(ARCHIVE_SCOPE_ID);
        let texts = host.texts();
        let mut out = String::new();
        let mut budget = max_bytes - SUMMARY_ROOM;
        let leaf;
        let prefix = match Locator::parse(&id) {
            Some(locator) => {
                let (node, line) = conversation_leaf(&facts, &locator)?;
                budget = budget.saturating_sub(line.len() + 1);
                writeln!(out, "{line}").unwrap();
                leaf = format!("{node:X}");
                leaf.as_str()
            }
            None => id.as_str(),
        };
        let compact = compact_thread(
            &facts,
            &texts,
            thread_starts(&facts, prefix)?,
            budget,
            reading,
        )?;
        let mut summary = format!(
            "thread, compact (at most {max_bytes} bytes; tool results and long bodies by node and \
             size, reasoning left out): the newest {} record(s)",
            compact.records.len()
        );
        if compact.reasoning > 0 {
            write!(summary, " and {} reasoning-only node(s)", compact.reasoning).unwrap();
        }
        match compact.left_out.len() {
            0 => summary.push_str("; nothing older"),
            _ => {
                let older: Vec<String> = compact
                    .left_out
                    .iter()
                    .take(3)
                    .map(|block| format!("{block:X}"))
                    .collect();
                write!(
                    summary,
                    "; older records exist, the next back {}: `archive thread <it> --compact` \
                     reads on",
                    older.join(", ")
                )
                .unwrap();
                if compact.left_out.len() > 3 {
                    write!(summary, " (+{} more)", compact.left_out.len() - 3).unwrap();
                }
            }
        }
        writeln!(out, "{}", head(&summary, SUMMARY_ROOM - 1)).unwrap();
        for (_, record) in compact.records {
            writeln!(out, "---").unwrap();
            out.push_str(&record);
        }
        return Ok(out);
    }

    if max_bytes.is_some() {
        return Err("max_bytes applies only to a compact thread".to_owned());
    }

    let facts = host.facts(ARCHIVE_SCOPE_ID);
    let texts = host.texts();
    let mut out = String::new();
    let leaf;
    let prefix = match Locator::parse(&id) {
        Some(locator) => {
            let (node, line) = conversation_leaf(&facts, &locator)?;
            writeln!(out, "{line}").unwrap();
            leaf = format!("{node:X}");
            leaf.as_str()
        }
        None => id.as_str(),
    };
    let blocks = match tail {
        None => load_thread(&facts, prefix, limit)?,
        Some(tail) => {
            let tail = thread_tail(&facts, thread_starts(&facts, prefix)?, tail)?;
            writeln!(
                out,
                "{}",
                if tail.complete {
                    format!("thread: all {} ancestor block(s)", tail.blocks.len())
                } else {
                    format!(
                        "thread: the last {} of at least {} ancestor block(s); older ancestors exist",
                        tail.blocks.len(),
                        tail.at_least
                    )
                }
            )
            .unwrap();
            writeln!(out, "---").unwrap();
            tail.blocks
        }
    };
    for (index, block) in blocks.into_iter().enumerate() {
        if index != 0 {
            writeln!(out, "---").unwrap();
        }
        out.push_str(&render_block(&facts, &texts, block, true, reading)?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Archive replay (causal-temporal timeline + Comb cursor + emit-before-commit)
// ---------------------------------------------------------------------------

fn i128_to_ordered_be(v: i128) -> [u8; 16] {
    ((v as u128) ^ SIGN_BIT).to_be_bytes()
}

fn tai_point(tai_ns: i128) -> IntervalValue {
    let be = i128_to_ordered_be(tai_ns);
    let mut raw = [0u8; 32];
    raw[0..16].copy_from_slice(&be);
    raw[16..32].copy_from_slice(&be);
    Inline::new(raw)
}

fn interval_floor(lower: i128) -> RawInline {
    let mut raw = [0u8; 32];
    raw[0..16].copy_from_slice(&i128_to_ordered_be(lower));
    raw
}

fn validate_persona(persona: &str) -> Result<(), String> {
    if persona.is_empty() || persona.trim() != persona {
        return Err("persona must be non-empty and have no surrounding whitespace".to_owned());
    }
    if persona.as_bytes().contains(&0) {
        return Err("persona contains a NUL byte".to_owned());
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CursorState {
    position: Option<IntervalValue>,
    anchor: Option<Id>,
    grain: Option<TextHandle>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CursorRow {
    id: Id,
    state: CursorState,
    predecessors: BTreeSet<Id>,
}

enum CursorResolution {
    Unique(CursorRow),
    Agreed(Vec<CursorRow>),
    Forked(Vec<CursorRow>),
}

impl CursorResolution {
    fn head_ids(&self) -> Vec<Id> {
        match self {
            Self::Unique(row) => vec![row.id],
            Self::Agreed(rows) | Self::Forked(rows) => rows.iter().map(|row| row.id).collect(),
        }
    }

    fn settled_state(&self, stream: &str, persona: &str) -> Result<CursorState, String> {
        match self {
            Self::Unique(row) => Ok(row.state.clone()),
            Self::Agreed(rows) => Ok(rows[0].state.clone()),
            Self::Forked(rows) => {
                let ids: Vec<String> = rows.iter().map(|r| format!("{:x}", r.id)).collect();
                Err(format!(
                    "Comb cursor track ({stream}, {persona}) is forked across heads [{}]",
                    ids.join(", ")
                ))
            }
        }
    }
}

fn resolve_cursor<P: TriblePattern>(
    facts: &P,
    stream: &str,
    persona: &str,
) -> Result<Option<CursorResolution>, String> {
    let members: BTreeSet<Id> = find!(
        id: Id,
        pattern!(facts, [{
            ?id @ metadata::tag: &kind_comb_cursor,
            cursor_stream: stream,
            cursor_persona: persona,
        }])
    )
    .collect();
    if members.is_empty() {
        return Ok(None);
    }

    let mut rows = Vec::new();
    for id in members {
        let has_position = exists!(pattern!(facts, [{ id @ cursor_position: _?position }]));
        let positions: BTreeSet<IntervalValue> = find!(
            value: IntervalValue,
            pattern!(facts, [{ id @ cursor_position: ?value }])
        )
        .filter(|value| {
            value
                .try_from_inline()
                .is_ok_and(|(lower, upper): (i128, i128)| lower == upper)
        })
        .collect();
        let has_anchor = exists!(pattern!(facts, [{ id @ cursor_anchor: _?anchor }]));
        let anchors: BTreeSet<Id> =
            find!(value: Id, pattern!(facts, [{ id @ cursor_anchor: ?value }])).collect();
        let has_grain = exists!(pattern!(facts, [{ id @ cursor_grain: _?grain }]));
        let grains: BTreeSet<TextHandle> =
            find!(value: TextHandle, pattern!(facts, [{ id @ cursor_grain: ?value }])).collect();
        let predecessors: BTreeSet<Id> = find!(
            value: Id,
            pattern!(facts, [{ id @ metadata::supersedes: ?value }])
        )
        .collect();

        if positions.is_empty() {
            if !has_position && !has_anchor && !has_grain {
                rows.push(CursorRow {
                    id,
                    state: CursorState {
                        position: None,
                        anchor: None,
                        grain: None,
                    },
                    predecessors,
                });
            }
            continue;
        }
        if (has_anchor && anchors.is_empty()) || (has_grain && grains.is_empty()) {
            continue;
        }
        let anchors: Vec<Option<Id>> = if anchors.is_empty() {
            vec![None]
        } else {
            anchors.into_iter().map(Some).collect()
        };
        let grains: Vec<Option<TextHandle>> = if grains.is_empty() {
            vec![None]
        } else {
            grains.into_iter().map(Some).collect()
        };
        for position in positions {
            for anchor in &anchors {
                for grain in &grains {
                    rows.push(CursorRow {
                        id,
                        state: CursorState {
                            position: Some(position),
                            anchor: *anchor,
                            grain: *grain,
                        },
                        predecessors: predecessors.clone(),
                    });
                }
            }
        }
    }

    if rows.is_empty() {
        return Ok(None);
    }
    let typed_members: BTreeSet<Id> = rows.iter().map(|row| row.id).collect();
    let replaced: BTreeSet<Id> = rows
        .iter()
        .flat_map(|row| row.predecessors.iter().copied())
        .filter(|predecessor| typed_members.contains(predecessor))
        .collect();
    let mut heads: Vec<_> = rows
        .into_iter()
        .filter(|row| !replaced.contains(&row.id))
        .collect();
    heads.sort_by(|left, right| {
        left.id
            .cmp(&right.id)
            .then_with(|| {
                left.state
                    .position
                    .map(|value| value.raw)
                    .cmp(&right.state.position.map(|value| value.raw))
            })
            .then_with(|| left.state.anchor.cmp(&right.state.anchor))
            .then_with(|| {
                left.state
                    .grain
                    .map(|value| value.raw)
                    .cmp(&right.state.grain.map(|value| value.raw))
            })
    });
    match heads.as_slice() {
        [] => Err(format!(
            "Comb cursor track ({stream}, {persona}) has no typed live head"
        )),
        [row] => Ok(Some(CursorResolution::Unique(row.clone()))),
        rows if rows.iter().all(|row| row.state == rows[0].state) => {
            Ok(Some(CursorResolution::Agreed(heads)))
        }
        _ => Ok(Some(CursorResolution::Forked(heads))),
    }
}

enum ArchiveTimelineCursor {
    AfterTime(i128),
    AfterBlock(Id),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ArchiveTimelineBlock {
    position: i128,
    block: Id,
}

type TimestampStream<'a> = std::iter::Peekable<Box<dyn Iterator<Item = (RawInline, Id)> + 'a>>;

fn empty_timestamps<'a>() -> TimestampStream<'a> {
    let empty: Box<dyn Iterator<Item = (RawInline, Id)> + 'a> = Box::new(std::iter::empty());
    empty.peekable()
}

struct ArchiveTimeline<'a> {
    facts: &'a HostFacts<'a>,
    canonical: TimestampStream<'a>,
    receipts: TimestampStream<'a>,
    timestamps: BTreeMap<Id, Option<i128>>,
    predecessors: BTreeMap<Id, BTreeSet<Id>>,
    positions: BTreeMap<Id, Option<i128>>,
    blocks: BTreeMap<Id, bool>,
    pending: VecDeque<ArchiveTimelineBlock>,
    done: bool,
}

impl<'a> ArchiveTimeline<'a> {
    fn open(facts: &'a HostFacts<'a>, cursor: ArchiveTimelineCursor) -> Result<Self, String> {
        let mut timeline = Self {
            facts,
            canonical: empty_timestamps(),
            receipts: empty_timestamps(),
            timestamps: BTreeMap::new(),
            predecessors: BTreeMap::new(),
            positions: BTreeMap::new(),
            blocks: BTreeMap::new(),
            pending: VecDeque::new(),
            done: false,
        };
        let (floor, anchor) = match cursor {
            ArchiveTimelineCursor::AfterTime(position) => match position.checked_add(1) {
                Some(floor) => (floor, None),
                None => {
                    timeline.done = true;
                    return Ok(timeline);
                }
            },
            ArchiveTimelineCursor::AfterBlock(anchor) => {
                let absent = || {
                    format!("Archive timeline cursor block {anchor:X} is absent or has no timestamp")
                };
                if !timeline.is_block(anchor) || timeline.timestamp(anchor).is_none() {
                    return Err(absent());
                }
                let position = timeline.position(anchor)?.ok_or_else(absent)?;
                (position, Some((anchor, position)))
            }
        };
        let from = interval_floor(floor);
        let canonical: Box<dyn Iterator<Item = (RawInline, Id)> + 'a> = Box::new(
            facts.iter_attribute_value_entities_from(archive_schema::block::timestamp.id(), from),
        );
        let receipts: Box<dyn Iterator<Item = (RawInline, Id)> + 'a> = Box::new(
            facts.iter_attribute_value_entities_from(
                archive_schema::source_projection::source_timestamp.id(),
                from,
            ),
        );
        timeline.canonical = canonical.peekable();
        timeline.receipts = receipts.peekable();
        if let Some((anchor, position)) = anchor {
            let class = timeline.next_class()?;
            let index = class
                .iter()
                .position(|item| item.block == anchor)
                .filter(|_| class.first().map(|item| item.position) == Some(position))
                .ok_or_else(|| {
                    format!("Archive timeline cursor block {anchor:X} is absent or has no timestamp")
                })?;
            timeline.pending.extend(class.into_iter().skip(index + 1));
        }
        Ok(timeline)
    }

    fn is_block(&mut self, block: Id) -> bool {
        let facts = self.facts;
        *self.blocks.entry(block).or_insert_with(|| {
            exists!(pattern!(facts, [{ block @ metadata::tag: &archive_schema::block::KIND }]))
        })
    }

    fn timestamp(&mut self, block: Id) -> Option<i128> {
        let facts = self.facts;
        *self.timestamps.entry(block).or_insert_with(|| {
            find!(
                timestamp: IntervalValue,
                pattern!(facts, [{ block @ archive_schema::block::timestamp: ?timestamp }])
            )
            .filter_map(decode_interval)
            .map(|(lower, _)| lower)
            .min()
            .or_else(|| {
                find!(
                    timestamp: IntervalValue,
                    pattern!(facts, [{
                        _?projection @ archive_schema::source_projection::projects_to: block,
                        archive_schema::source_projection::source_timestamp: ?timestamp
                    }])
                )
                .filter_map(decode_interval)
                .map(|(lower, _)| lower)
                .min()
            })
        })
    }

    fn predecessors(&mut self, block: Id) -> BTreeSet<Id> {
        if let Some(predecessors) = self.predecessors.get(&block) {
            return predecessors.clone();
        }
        let facts = self.facts;
        let named: BTreeSet<Id> = find!(
            predecessor: Id,
            pattern!(facts, [{ block @ archive_schema::block::previous: ?predecessor }])
        )
        .collect();
        let predecessors: BTreeSet<Id> = named
            .into_iter()
            .filter(|predecessor| self.is_block(*predecessor))
            .collect();
        self.predecessors.insert(block, predecessors.clone());
        predecessors
    }

    fn successors(&mut self, block: Id) -> BTreeSet<Id> {
        let facts = self.facts;
        let successors: BTreeSet<Id> = find!(
            successor: Id,
            pattern!(facts, [{ ?successor @ archive_schema::block::previous: block }])
        )
        .collect();
        successors
            .into_iter()
            .filter(|successor| self.is_block(*successor))
            .collect()
    }

    fn position(&mut self, block: Id) -> Result<Option<i128>, String> {
        if let Some(position) = self.positions.get(&block) {
            return Ok(*position);
        }
        let mut open = BTreeSet::new();
        let mut stack = vec![(block, false)];
        while let Some((node, expanded)) = stack.pop() {
            if self.positions.contains_key(&node) {
                continue;
            }
            let predecessors = self.predecessors(node);
            if !expanded {
                if !open.insert(node) {
                    return Err("Archive timeline has a cyclic predecessor graph".to_owned());
                }
                stack.push((node, true));
                for predecessor in predecessors {
                    if self.positions.contains_key(&predecessor) {
                        continue;
                    }
                    if open.contains(&predecessor) {
                        return Err("Archive timeline has a cyclic predecessor graph".to_owned());
                    }
                    stack.push((predecessor, false));
                }
                continue;
            }
            let inherited = predecessors
                .iter()
                .map(|predecessor| self.positions[predecessor])
                .max()
                .flatten();
            let position = match self.timestamp(node) {
                Some(timestamp) => Some(inherited.map_or(timestamp, |value| value.max(timestamp))),
                None => inherited,
            };
            open.remove(&node);
            self.positions.insert(node, position);
        }
        Ok(self.positions[&block])
    }

    fn next_value(&mut self) -> Option<(i128, BTreeSet<Id>)> {
        loop {
            let raw_min = [self.canonical.peek(), self.receipts.peek()]
                .into_iter()
                .flatten()
                .map(|(value, _)| *value)
                .min()?;
            let Some(lower) = interval_lower(&raw_min) else {
                for stream in [&mut self.canonical, &mut self.receipts] {
                    if stream.peek().is_some_and(|(value, _)| *value == raw_min) {
                        stream.next();
                    }
                }
                continue;
            };
            let mut blocks = BTreeSet::new();
            while let Some((_, block)) = self
                .canonical
                .next_if(|(value, _)| interval_lower(value) == Some(lower))
            {
                blocks.insert(block);
            }
            let facts = self.facts;
            while let Some((_, projection)) = self
                .receipts
                .next_if(|(value, _)| interval_lower(value) == Some(lower))
            {
                blocks.extend(find!(
                    block: Id,
                    pattern!(facts, [{
                        projection @ archive_schema::source_projection::projects_to: ?block
                    }])
                ));
            }
            return Some((lower, blocks));
        }
    }

    fn next_class(&mut self) -> Result<Vec<ArchiveTimelineBlock>, String> {
        let (position, seeds) = loop {
            let Some((value, candidates)) = self.next_value() else {
                return Ok(Vec::new());
            };
            let mut seeds = BTreeSet::new();
            for block in candidates {
                if self.is_block(block)
                    && self.timestamp(block) == Some(value)
                    && self.position(block)? == Some(value)
                {
                    seeds.insert(block);
                }
            }
            if !seeds.is_empty() {
                break (value, seeds);
            }
        };
        let mut members = seeds.clone();
        let mut frontier: Vec<Id> = seeds.into_iter().collect();
        while let Some(block) = frontier.pop() {
            for successor in self.successors(block) {
                if !members.contains(&successor) && self.position(successor)? == Some(position) {
                    members.insert(successor);
                    frontier.push(successor);
                }
            }
        }
        let mut remaining = BTreeMap::new();
        let mut successors = BTreeMap::<Id, Vec<Id>>::new();
        for block in &members {
            let inside: Vec<Id> = self
                .predecessors(*block)
                .into_iter()
                .filter(|predecessor| members.contains(predecessor))
                .collect();
            for predecessor in &inside {
                successors.entry(*predecessor).or_default().push(*block);
            }
            remaining.insert(*block, inside.len());
        }
        let mut ready_untimed = BTreeSet::new();
        let mut ready_timed = BTreeSet::new();
        for (block, count) in &remaining {
            if *count == 0 {
                if self.timestamp(*block).is_some() {
                    ready_timed.insert(*block);
                } else {
                    ready_untimed.insert(*block);
                }
            }
        }
        let mut class = Vec::new();
        let mut visited = 0usize;
        while visited < members.len() {
            let block = if let Some(block) = ready_untimed.pop_first() {
                block
            } else if let Some(block) = ready_timed.pop_first() {
                class.push(ArchiveTimelineBlock { position, block });
                block
            } else {
                return Err("Archive timeline has a cyclic predecessor graph".to_owned());
            };
            visited += 1;
            for successor in successors.get(&block).into_iter().flatten() {
                let count = remaining
                    .get_mut(successor)
                    .expect("every successor belongs to the class");
                *count -= 1;
                if *count == 0 {
                    if self.timestamp(*successor).is_some() {
                        ready_timed.insert(*successor);
                    } else {
                        ready_untimed.insert(*successor);
                    }
                }
            }
        }
        Ok(class)
    }

    fn next_block(&mut self) -> Option<Result<ArchiveTimelineBlock, String>> {
        if self.done {
            return None;
        }
        while self.pending.is_empty() {
            match self.next_class() {
                Ok(class) if class.is_empty() => {
                    self.done = true;
                    return None;
                }
                Ok(class) => self.pending.extend(class),
                Err(error) => {
                    self.done = true;
                    return Some(Err(error));
                }
            }
        }
        self.pending.pop_front().map(Ok)
    }
}

fn archive_replay(host: &Host) -> Result<String, String> {
    host.only_arguments(&["persona", "limit", "with_tools", "force", "reader_provider"])?;
    let persona = required_string(host, "persona")?;
    validate_persona(&persona)?;
    let limit = match host.integer("limit")? {
        None => DEFAULT_REPLAY_LIMIT,
        Some(v) if v <= 0 => return Err("replay limit must be at least 1".to_owned()),
        Some(v) => usize::try_from(v).map_err(|_| "invalid replay limit".to_owned())?,
    };
    let with_tools = host.flag("with_tools")?.unwrap_or(false);
    let force = host.flag("force")?.unwrap_or(false);
    let reader_provider = host.string("reader_provider")?;
    let reading = Reading {
        force,
        provider: reader_provider.as_deref(),
    };

    host.require_complete(COMB_SCOPE_ID)?;
    host.require_complete(ARCHIVE_SCOPE_ID)?;
    let comb_facts = host.facts(COMB_SCOPE_ID);
    let archive_facts = host.facts(ARCHIVE_SCOPE_ID);
    let texts = host.texts();

    let resolution = resolve_cursor(&comb_facts, REPLAY_STREAM, &persona)?.ok_or_else(|| {
        format!("no active replay for persona {persona}: use `archive replay start <from>`")
    })?;
    let state = resolution.settled_state(REPLAY_STREAM, &persona)?;
    let position = state.position.ok_or_else(|| {
        format!("no active replay for persona {persona}: use `archive replay start <from>`")
    })?;
    let (lower, upper): (i128, i128) = position
        .try_from_inline()
        .map_err(|error| format!("decode archive replay cursor: {error:?}"))?;
    if lower != upper {
        return Err("archive replay cursor is not a point interval".to_owned());
    }
    let cursor = state.anchor.map_or(
        ArchiveTimelineCursor::AfterTime(lower),
        ArchiveTimelineCursor::AfterBlock,
    );

    let mut timeline = ArchiveTimeline::open(&archive_facts, cursor)?;
    let mut selected = Vec::new();
    let mut more = false;
    while let Some(item) = timeline.next_block() {
        let item = item?;
        if !with_tools
            && !exists!(pattern!(&archive_facts, [
                { item.block @ archive_schema::block::holds: _?fact },
                { _?fact @ archive_schema::content_fact::modality:
                    &archive_schema::content_fact::modality::TEXT },
            ]))
        {
            continue;
        }
        if selected.len() == limit {
            more = true;
            break;
        }
        selected.push(item);
    }

    if selected.is_empty() {
        return Ok("replay complete: nothing after the cursor. The past is read.
".to_owned());
    }

    let mut batch_text = String::new();
    for item in &selected {
        batch_text.push_str(&render_block(
            &archive_facts,
            &texts,
            item.block,
            with_tools,
            reading,
        )?);
        batch_text.push_str("---
");
    }
    host.emit_before_commit(&batch_text)?;

    let last = selected.last().expect("selected is nonempty");
    let new_pos = tai_point(last.position);
    let new_state = CursorState {
        position: Some(new_pos),
        anchor: Some(last.block),
        grain: None,
    };
    let should_stage = match &resolution {
        CursorResolution::Unique(row) if row.state == new_state => false,
        _ => true,
    };
    if !should_stage {
        return Err("replay emitted blocks without advancing its cursor".to_owned());
    }
    let predecessors: BTreeSet<Id> = resolution.head_ids().into_iter().collect();
    let fragment = entity! {
        metadata::tag: &kind_comb_cursor,
        cursor_stream: REPLAY_STREAM,
        cursor_persona: persona.as_str(),
        cursor_position: new_pos,
        cursor_anchor: last.block,
        metadata::supersedes*: predecessors.iter(),
    };
    host.stage_fragment(COMB_SCOPE_ID, &fragment)?;

    Ok(format!(
        "batch: {} block(s); cursor -> {}; {}
",
        selected.len(),
        format_tai_epoch(last.position),
        if more { "more remain" } else { "nothing remains" },
    ))
}
