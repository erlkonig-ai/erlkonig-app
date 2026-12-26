//! Core pure-pile Memory journal tools (`memory_raw`, `memory_meta`,
//! `memory_create`, `memory_correct`, `memory_respan`,
//! `memory_respan_instants`, `memory_respan_seams`, `memory_tag`,
//! `memory_list`, `memory_check`, `memory_density`,
//! `memory_provenance`, `memory_consolidate`, `memory_replay`) as a native Rust guest.
//!
//! Leaves image-transcoding `memory_show`/`memory_turn`, host-path
//! `memory_image`, BM25 `memory_search`, WeMM `memory_similar`, and cover-engine
//! `memory_context`/`memory_churn` on built-in Rust. Note on
//! output-budget ordering: hosted `memory_respan_instants`/`memory_respan_seams`
//! emit their bounded example lines (at most 3 per category / 12 seam lines)
//! before `publish_memory` and the closing summary after, whereas `host_abi`
//! commits staged fragments before emitting the guest's rendered text.
//!
//! Compiles the Relations, Block DAG, Cognition and Triage schemas
//! and the hosted Comb resolver via `#[path]` with the default `RustDepKit`.
//! Both cursor tools require complete Memory and Comb views. Consolidation
//! publishes the chunk before the cursor. Replay emits the batch before
//! advancing and returns the status line after the commit.
//!
//! Preserves immutable chunks, intrinsic IDs,
//! identical-text respanning, the DAG correction register, hard `[...](memory:<hex>)`
//! cross-references, Relations persona attribution (`archive::author`),
//! optional Files `image_file_id` lossless attachment, optional Archive
//! provenance lines in `memory_meta`, pure-Rust TAI Gregorian calendar
//! arithmetic, tolerant partial-cover reads/writes, strict complete-view
//! gating on `memory_respan`/`memory_correct`, and byte-for-byte parity with
//! hosted `faculties::memory::mcp::Memory`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

use anybytes::{Bytes, View};
use erlkonig_guest::{Host, HostTexts};
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{entity, exists, find, id_hex, pattern};
use triblespace::prelude::{
    attributes,
    blobencodings::{RawBytes, UTF8String},
    inlineencodings::{GenId, Handle, NsTAIInterval},
    ExclusiveId, Fragment, Inline, TryToInline,
};

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/relations.rs"]
mod relations_schema;

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/blockdag.rs"]
mod blockdag_schema;

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/cognition.rs"]
mod cognition_schema;

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/triage.rs"]
mod triage_schema;

#[path = "../../../../faculties/src/comb.rs"]
mod comb_model;

use blockdag_schema::{
    source_projection, DEFAULT_SCOPE_ID as ARCHIVE_SCOPE_ID,
};
use relations_schema::{
    lifecycle, profile, DEFAULT_SCOPE_ID as RELATIONS_SCOPE_ID, KIND_PERSON_ID,
    KIND_PERSON_LIFECYCLE, KIND_PERSON_PROFILE,
};

/// Minimal Memory schema subset without `triblespace_search::succinct::SuccinctBM25Blob`.
mod memory_schema {
    use super::*;

    pub const DEFAULT_SCOPE_ID: Id = id_hex!("E2C3B4C4BE14218DE4B3EAC63EC1DEB5");
    pub const KIND_CHUNK_ID: Id = id_hex!("40E6004417F9B767AFF1F138DE3D3AAC");
    pub const KIND_RETRACTION: Id = id_hex!("89ACC4C9A8B961A529CC5DB19C2D393B");
    pub const KIND_CORRECTION: Id = id_hex!("E7EF9C470527CF6A4F1CD90ACECCF12F");

    pub mod correction {
        use super::*;
        attributes! {
            "D7763445FF279DB2521AB19028F9166E" as pub of: GenId;
            "A8705428581783F8D371CA7F0774123F" as pub presents: GenId;
            "8B84F6851DFAD44D9BBE48DBA5A5DD49" as pub after: GenId;
        }
    }

    pub mod ctx {
        use super::*;
        attributes! {
            "3292CF0B3B6077991D8ECE6E2973D4B6" unsafe as pub summary: Handle<UTF8String>;
            "502F7D33822A90366F0F0ADA0556177F" unsafe as pub start_at: NsTAIInterval;
            "DF84E872EB68FBFCA63D760F27FD8A6F" unsafe as pub end_at: NsTAIInterval;
            "9B83D68AECD6888AA9CE95E754494768" unsafe as pub reference: GenId;
            "316834CC6B0EA6F073BF5362D67AC530" unsafe as pub about_exec_result: GenId;
            "A4E2B712CA28AB1EED76C34DE72AFA39" unsafe as pub about_archive_message: GenId;
            "B53D37A3BE552B0F47E279D69AB7ECD3" unsafe as pub lens: Handle<UTF8String>;
            "1490E76164F3B523E32EDB15D949BD1C" unsafe as pub image: Handle<RawBytes>;
        }
    }
}

/// Comb and legacy Archive attributes for the shared Faculties modules.
/// Placed at `crate::schemas::archive::archive` so `relations.rs` and `blockdag.rs`
/// compiled via `#[path]` resolve `crate::schemas::archive::archive::author` directly.
mod schemas {
    pub mod memory {
        pub mod comb {
            use crate::*;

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
    }

    pub mod archive {
        pub mod archive {
            use triblespace::prelude::blobencodings::UTF8String;
            use triblespace::prelude::inlineencodings::{GenId, Handle};
            use triblespace::prelude::*;
            attributes! {
                "838CC157FFDD37C6AC7CC5A472E43ADB" unsafe as pub author: GenId;
                "E63EE961ABDB1D1BEC0789FDAFFB9501" unsafe as pub author_name: Handle<UTF8String>;
            }
        }
    }
}
use schemas::archive::archive as legacy_archive_schema;

/// Minimal Files schema subset for `memory_create(image_file_id)`.
mod files_schema {
    use super::*;

    pub const DEFAULT_SCOPE_ID: Id = id_hex!("56002AB0A2A7D56753EE20C61900BFB0");
    pub const KIND_FILE: Id = id_hex!("1F9C9DCA69504452F318BA11E81D47D1");
    pub const KIND_IMPORT: Id = id_hex!("89655D039A90634F09207BFEB5BE65AD");

    pub mod file {
        use super::*;
        attributes! {
            "C1E3A12230595280F22ABEB8733D082C" unsafe as pub content: Handle<RawBytes>;
            "7B36A7A304C26C5504EA54F5723FA135" unsafe as pub root: GenId;
        }
    }
}

/// Built-in Knowledge tag specs mirrored from `faculties/src/schemas/wiki.rs`
/// so `memory_create --tag` produces identical tag entity IDs across faculties.
const WIKI_TAG_SPECS: [(Id, &str); 9] = [
    (id_hex!("1AA0310347EDFED7874E8BFECC6438CF"), "version"),
    (id_hex!("1A7FB717FBFCA81CA3AA7D3D186ACC8F"), "hypothesis"),
    (id_hex!("72CE6B03E39A8AAC37BC0C4015ED54E2"), "critique"),
    (id_hex!("243AE22C5E020F61EBBC8C0481BF05A4"), "finding"),
    (id_hex!("8871C1709EBFCDD2588369003D3964DE"), "paper"),
    (id_hex!("7D58EBA4E1E4A1EF868C3C4A58AEC22E"), "source"),
    (id_hex!("C86BCF906D270403A0A2083BB95B3552"), "concept"),
    (id_hex!("F8172CC4E495817AB52D2920199EF4BD"), "experiment"),
    (id_hex!("480CB6A663C709478A26A8B49F366C3F"), "archived"),
];

use files_schema::{
    file as file_attrs, DEFAULT_SCOPE_ID as FILES_SCOPE_ID, KIND_FILE, KIND_IMPORT,
};
use memory_schema::{
    correction, ctx, DEFAULT_SCOPE_ID as MEMORY_SCOPE_ID, KIND_CHUNK_ID, KIND_CORRECTION,
    KIND_RETRACTION,
};

type TextHandle = Inline<Handle<UTF8String>>;
type ImageHandle = Inline<Handle<RawBytes>>;
type IntervalValue = Inline<NsTAIInterval>;

const NANOS_PER_SECOND: i128 = 1_000_000_000;
const SECS_PER_DAY: i128 = 86_400;
const UNIX_DAYS_1900_01_01: i128 = -25_567;
const MOMENT_SECONDS: f64 = 3.0;
const MOMENT_NS: i128 = 3 * NANOS_PER_SECOND;
const MAX_CALL_INPUT_BYTES: u64 = 1 << 30;

erlkonig_guest::export_faculty! {
    "erlkonig_memory_raw" => memory_raw,
    "erlkonig_memory_meta" => memory_meta,
    "erlkonig_memory_create" => memory_create,
    "erlkonig_memory_correct" => memory_correct,
    "erlkonig_memory_respan" => memory_respan,
    "erlkonig_memory_respan_instants" => memory_respan_instants,
    "erlkonig_memory_respan_seams" => memory_respan_seams,
    "erlkonig_memory_tag" => memory_tag,
    "erlkonig_memory_list" => memory_list,
    "erlkonig_memory_check" => memory_check,
    "erlkonig_memory_density" => memory_density,
    "erlkonig_memory_provenance" => memory_provenance,
    "erlkonig_memory_consolidate" => memory_consolidate,
    "erlkonig_memory_replay" => memory_replay,
}

// ---------------------------------------------------------------------------
// Formatting & pure-Rust TAI Gregorian calendar helpers
// ---------------------------------------------------------------------------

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

/// Howard Hinnant's proleptic Gregorian days since 1970-01-01.
fn unix_days_from_civil(year: i32, month: u8, day: u8) -> i128 {
    let y = i128::from(year) - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i128::from(month);
    let d = i128::from(day);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Inverse of [`unix_days_from_civil`].
fn civil_from_unix_days(z: i128) -> (i32, u8, u8) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u8, d as u8)
}

fn tai_ns_from_gregorian(y: i32, m: u8, d: u8, hh: u8, mm: u8, ss: u8) -> Result<i128, String> {
    if !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) || hh >= 24 || mm >= 60 || ss >= 60 {
        return Err(format!("invalid date/time {y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}"));
    }
    let tai_days = unix_days_from_civil(y, m, d) - UNIX_DAYS_1900_01_01;
    let total_secs = tai_days * SECS_PER_DAY
        + i128::from(hh) * 3_600
        + i128::from(mm) * 60
        + i128::from(ss);
    Ok(total_secs * NANOS_PER_SECOND)
}

fn fmt_tai_ns(tai_ns: i128) -> String {
    let total_secs = tai_ns.div_euclid(NANOS_PER_SECOND);
    let days_since_1900 = total_secs.div_euclid(SECS_PER_DAY);
    let rem_secs = total_secs.rem_euclid(SECS_PER_DAY) as u32;
    let (y, m, d) = civil_from_unix_days(days_since_1900 + UNIX_DAYS_1900_01_01);
    let hh = rem_secs / 3_600;
    let mm = (rem_secs % 3_600) / 60;
    let ss = rem_secs % 60;
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}")
}

fn format_time_range(start_ns: i128, end_ns: i128) -> String {
    format!("{}..{}", fmt_tai_ns(start_ns), fmt_tai_ns(end_ns))
}

fn point_interval(ns: i128) -> Result<IntervalValue, String> {
    (ns, ns)
        .try_to_inline()
        .map_err(|_| format!("TAI timestamp out of range: {ns}"))
}

fn interval_lower(interval: IntervalValue) -> i128 {
    let (lower, _): (i128, i128) = interval.try_from_inline().expect("valid NsTAIInterval");
    lower
}

fn interval_upper(interval: IntervalValue) -> i128 {
    let (_, upper): (i128, i128) = interval.try_from_inline().expect("valid NsTAIInterval");
    upper
}

fn parse_tai_timestamp(s: &str) -> Result<i128, String> {
    let parts: Vec<&str> = s.split('T').collect();
    if parts.len() != 2 {
        return Err(format!("invalid timestamp: {s}"));
    }
    let date_parts: Vec<&str> = parts[0].split('-').collect();
    let time_parts: Vec<&str> = parts[1].split(':').collect();
    if date_parts.len() != 3 || time_parts.len() != 3 {
        return Err(format!("invalid timestamp: {s}"));
    }
    let y: i32 = date_parts[0].parse().map_err(|_| format!("invalid year in {s}"))?;
    let m: u8 = date_parts[1].parse().map_err(|_| format!("invalid month in {s}"))?;
    let d: u8 = date_parts[2].parse().map_err(|_| format!("invalid day in {s}"))?;
    let hh: u8 = time_parts[0].parse().map_err(|_| format!("invalid hour in {s}"))?;
    let mm: u8 = time_parts[1].parse().map_err(|_| format!("invalid minute in {s}"))?;
    let ss: u8 = time_parts[2].parse().map_err(|_| format!("invalid second in {s}"))?;
    tai_ns_from_gregorian(y, m, d, hh, mm, ss).map_err(|e| format!("invalid timestamp {s}: {e}"))
}

fn parse_written_stamp(raw: &str) -> Option<i128> {
    let raw = raw.trim();
    let bytes = raw.as_bytes();
    let (body, offset_secs): (&str, i64) = if let Some(body) = raw.strip_suffix('Z') {
        (body, 0)
    } else if raw.len() > 6
        && (bytes[raw.len() - 6] == b'+' || bytes[raw.len() - 6] == b'-')
        && bytes[raw.len() - 3] == b':'
    {
        let (body, off) = raw.split_at(raw.len() - 6);
        if !off.is_ascii() {
            return None;
        }
        let sign: i64 = if off.starts_with('-') { -1 } else { 1 };
        let hh: i64 = off[1..3].parse().ok()?;
        let mm: i64 = off[4..6].parse().ok()?;
        (body, sign * (hh * 3600 + mm * 60))
    } else {
        (raw, 0)
    };
    let mut body = body.replacen(' ', "T", 1);
    if body.len() == 16 && body.as_bytes()[13] == b':' {
        body.push_str(":00");
    }
    let ns = parse_tai_timestamp(&body).ok()?;
    Some(ns - i128::from(offset_secs) * NANOS_PER_SECOND)
}

fn parse_time_range(s: &str) -> Result<(i128, i128), String> {
    let Some((from_str, to_str)) = s.split_once("..") else {
        return Err(format!("invalid time range (expected `from..to`): {s}"));
    };
    let from = parse_tai_timestamp(from_str)
        .or_else(|_| parse_written_stamp(from_str).ok_or_else(|| format!("invalid timestamp: {from_str}")))
        .map_err(|e| format!("parsing range start: {e}"))?;
    let to = parse_tai_timestamp(to_str)
        .or_else(|_| parse_written_stamp(to_str).ok_or_else(|| format!("invalid timestamp: {to_str}")))
        .map_err(|e| format!("parsing range end: {e}"))?;
    if to < from {
        return Err(format!(
            "a time range runs forward, and this one ends before it starts: {s}"
        ));
    }
    Ok((from, to))
}

fn require_duration(range: (i128, i128)) -> Result<(), String> {
    if range.1 <= range.0 {
        return Err(format!(
            "a memory lasts: {} is an instant. Give the span it covers (from..to), or leave the \
             range out to mean the moment ending now ({}s).",
            format_time_range(range.0, range.1),
            MOMENT_SECONDS
        ));
    }
    Ok(())
}

fn parse_grain(s: &str) -> Result<i128, String> {
    let split = s
        .char_indices()
        .next_back()
        .map(|(index, _)| index)
        .ok_or_else(|| "grain must be a positive duration like 2h".to_owned())?;
    let (num, unit) = s.split_at(split);
    let n: i128 = num.parse().map_err(|_| format!("invalid grain: {s}"))?;
    if n <= 0 {
        return Err(format!("grain must be positive: {s}"));
    }
    let ns_per = match unit {
        "m" => 60_i128 * NANOS_PER_SECOND,
        "h" => 3_600_i128 * NANOS_PER_SECOND,
        "d" => SECS_PER_DAY * NANOS_PER_SECOND,
        "w" => 7 * SECS_PER_DAY * NANOS_PER_SECOND,
        _ => return Err(format!("grain unit must be m/h/d/w: {s}")),
    };
    n.checked_mul(ns_per)
        .ok_or_else(|| format!("grain is too large: {s}"))
}

fn humanize_ns(ns: i128) -> String {
    let secs = ns / NANOS_PER_SECOND;
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3600;
    let mins = (secs % 3600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m")
    } else {
        format!("{secs}s")
    }
}

// ---------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------

fn required_string(host: &Host, name: &str) -> Result<String, String> {
    host.string(name)?
        .ok_or_else(|| format!("missing required string argument `{name}`"))
}

// ---------------------------------------------------------------------------
// Memory projections, respanning & correction register
// ---------------------------------------------------------------------------

fn chunk_summary_handle<P: TriblePattern>(space: &P, id: Id) -> Option<TextHandle> {
    find!(h: TextHandle, pattern!(space, [{ id @ ctx::summary: ?h }])).min()
}

fn chunk_image_handle<P: TriblePattern>(space: &P, id: Id) -> Option<ImageHandle> {
    find!(h: ImageHandle, pattern!(space, [{ id @ ctx::image: ?h }])).min()
}

fn chunk_lens_handle<P: TriblePattern>(space: &P, id: Id) -> Option<TextHandle> {
    find!(h: TextHandle, pattern!(space, [{ id @ ctx::lens: ?h }])).min()
}

fn chunk_start_at<P: TriblePattern>(space: &P, id: Id) -> Option<IntervalValue> {
    find!(v: IntervalValue, pattern!(space, [{ id @ ctx::start_at: ?v }])).min()
}

fn chunk_end_at<P: TriblePattern>(space: &P, id: Id) -> Option<IntervalValue> {
    find!(v: IntervalValue, pattern!(space, [{ id @ ctx::end_at: ?v }])).max()
}

fn chunk_span_str<P: TriblePattern>(space: &P, id: Id) -> String {
    match (chunk_start_at(space, id), chunk_end_at(space, id)) {
        (Some(s), Some(e)) => format_time_range(interval_lower(s), interval_upper(e)),
        _ => "?".to_owned(),
    }
}

fn chunk_about_exec_result<P: TriblePattern>(space: &P, id: Id) -> Option<Id> {
    find!(v: Id, pattern!(space, [{ id @ ctx::about_exec_result: ?v }])).min()
}

fn chunk_about_archive_message<P: TriblePattern>(space: &P, id: Id) -> Option<Id> {
    find!(v: Id, pattern!(space, [{ id @ ctx::about_archive_message: ?v }])).min()
}

fn chunk_aliases<P: TriblePattern>(space: &P, id: Id) -> Vec<Id> {
    find!(v: Id, pattern!(space, [{ id @ metadata::anchor: ?v }]))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn all_chunk_ids<P: TriblePattern>(space: &P) -> Vec<Id> {
    find!(id: Id, pattern!(space, [{ ?id @ metadata::tag: &KIND_CHUNK_ID }]))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn chunk_references<P: TriblePattern>(space: &P, id: Id) -> Vec<Id> {
    let mut children: Vec<Id> =
        find!(c: Id, pattern!(space, [{ id @ ctx::reference: ?c }])).collect();
    children.sort_by_key(|child_id| {
        chunk_start_at(space, *child_id)
            .map(interval_lower)
            .unwrap_or(i128::MAX)
    });
    children.dedup();
    children
}

fn chunk_observed_at<P: TriblePattern>(space: &P, id: Id) -> Vec<IntervalValue> {
    find!(v: IntervalValue, pattern!(space, [{ id @ metadata::created_at: ?v }]))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn chunk_writers<P: TriblePattern>(space: &P, chunk_id: Id) -> BTreeSet<Id> {
    find!(
        writer: Id,
        pattern!(space, [{ chunk_id @ legacy_archive_schema::author: ?writer }])
    )
    .collect()
}

fn chunk_content<P: TriblePattern>(space: &P, id: Id) -> Option<[u8; 32]> {
    chunk_summary_handle(space, id)
        .map(|h| h.raw)
        .or_else(|| chunk_image_handle(space, id).map(|h| h.raw))
}

fn respan_pairs<P: TriblePattern>(space: &P) -> Vec<(Id, Id)> {
    find!(
        (newer: Id, older: Id),
        pattern!(space, [{
            ?newer @ metadata::tag: &KIND_CHUNK_ID,
            metadata::supersedes: ?older,
        }])
    )
    .filter(|(newer, older)| {
        let newer = chunk_content(space, *newer);
        newer.is_some() && newer == chunk_content(space, *older)
    })
    .collect()
}

fn respan_root_in(pairs: &[(Id, Id)], id: Id) -> Id {
    let mut root = id;
    let mut seen = BTreeSet::from([id]);
    while let Some(&(_, older)) = pairs
        .iter()
        .filter(|(newer, older)| *newer == root && !seen.contains(older))
        .min_by_key(|(_, older)| *older)
    {
        seen.insert(older);
        root = older;
    }
    root
}

fn respan_root<P: TriblePattern>(space: &P, id: Id) -> Id {
    respan_root_in(&respan_pairs(space), id)
}

fn standing_respan<P: TriblePattern>(space: &P, id: Id) -> Id {
    let pairs = respan_pairs(space);
    let mut standing = id;
    let mut seen = BTreeSet::from([id]);
    while let Some(&(newer, _)) = pairs
        .iter()
        .filter(|(newer, older)| *older == standing && !seen.contains(newer))
        .max()
    {
        seen.insert(newer);
        standing = newer;
    }
    standing
}

fn correction_records<P: TriblePattern>(space: &P) -> Vec<(Id, Id)> {
    find!(
        (record: Id, of: Id),
        pattern!(space, [{ ?record @ metadata::tag: &KIND_CORRECTION, correction::of: ?of }])
    )
    .collect()
}

fn correction_registers(pairs: &[(Id, Id)], records: &[(Id, Id)]) -> HashMap<Id, BTreeSet<Id>> {
    let mut registers: HashMap<Id, BTreeSet<Id>> = HashMap::new();
    for &(record, of) in records {
        registers
            .entry(respan_root_in(pairs, of))
            .or_default()
            .insert(record);
    }
    registers
}

fn register_heads<P: TriblePattern>(space: &P, members: &BTreeSet<Id>) -> BTreeSet<Id> {
    let followed: BTreeSet<Id> = members
        .iter()
        .flat_map(|&record| {
            find!(earlier: Id, pattern!(space, [{ record @ correction::after: ?earlier }]))
                .collect::<Vec<_>>()
        })
        .filter(|earlier| members.contains(earlier))
        .collect();
    members.difference(&followed).copied().collect()
}

fn correction_heads<P: TriblePattern>(space: &P, of: Id) -> BTreeSet<Id> {
    let pairs = respan_pairs(space);
    let root = respan_root_in(&pairs, of);
    let records = correction_records(space);
    correction_registers(&pairs, &records)
        .get(&root)
        .map(|members| register_heads(space, members))
        .unwrap_or_default()
}

fn correction_aside<P: TriblePattern>(space: &P) -> BTreeSet<Id> {
    let records = correction_records(space);
    if records.is_empty() {
        return BTreeSet::new();
    }
    let pairs = respan_pairs(space);
    let registers = correction_registers(&pairs, &records);
    let presented = |record: Id| -> BTreeSet<Id> {
        find!(chunk: Id, pattern!(space, [{ record @ correction::presents: ?chunk }])).collect()
    };
    let mut aside = BTreeSet::new();
    let mut shown = BTreeSet::new();
    for (root, members) in &registers {
        aside.insert(*root);
        for &record in members {
            for chunk in presented(record) {
                aside.insert(respan_root_in(&pairs, chunk));
            }
        }
        let heads = register_heads(space, members);
        for &head in &heads {
            for chunk in presented(head) {
                shown.insert(respan_root_in(&pairs, chunk));
            }
        }
    }
    aside.retain(|chunk| !shown.contains(chunk));
    let mut frontier: Vec<Id> = aside.iter().copied().collect();
    while let Some(older) = frontier.pop() {
        for &(newer, _) in pairs.iter().filter(|(_, o)| *o == older) {
            if aside.insert(newer) {
                frontier.push(newer);
            }
        }
    }
    aside
}

fn collect_chunk_spans<P: TriblePattern>(space: &P) -> Vec<(i128, i128, Id)> {
    let mut spans: Vec<_> = find!(
        (id: Id, start: IntervalValue, end: IntervalValue),
        pattern!(space, [{
            ?id @ metadata::tag: &KIND_CHUNK_ID,
            ctx::start_at: ?start,
            ctx::end_at: ?end,
        }])
    )
    .map(|(id, start, end)| (interval_lower(start), interval_lower(end), id))
    .filter(|(start, end, _)| start <= end)
    .collect();
    spans.sort_unstable();
    spans.dedup();

    let respanned: BTreeSet<Id> = respan_pairs(space)
        .into_iter()
        .map(|(_, older)| older)
        .collect();
    let aside = correction_aside(space);
    if !respanned.is_empty() || !aside.is_empty() {
        spans.retain(|(_, _, id)| !respanned.contains(id) && !aside.contains(id));
    }
    spans
}

fn find_chunk_by_time_range<P: TriblePattern>(
    space: &P,
    query_start_ns: i128,
    query_end_ns: i128,
) -> Option<Id> {
    let spans = collect_chunk_spans(space);
    let mut best: Option<(Id, i128)> = None;
    for &(chunk_start, chunk_end, chunk_id) in &spans {
        if chunk_start > query_end_ns || chunk_end < query_start_ns {
            continue;
        }
        let overlap_start = chunk_start.max(query_start_ns);
        let overlap_end = chunk_end.min(query_end_ns);
        let overlap = overlap_end.saturating_sub(overlap_start);
        let width = chunk_end - chunk_start;
        let score = 2 * overlap - width;
        match best {
            Some((prev_id, prev_score))
                if prev_score > score || (prev_score == score && prev_id <= chunk_id) => {}
            _ => best = Some((chunk_id, score)),
        }
    }
    best.map(|(id, _)| id)
}

fn normalize_prefix(raw: &str) -> Result<String, String> {
    let mut prefix = raw.trim().to_ascii_lowercase();
    if let Some(rest) = prefix.strip_prefix("0x") {
        prefix = rest.to_owned();
    }
    if prefix.is_empty() {
        return Err("id prefix is empty".to_owned());
    }
    Ok(prefix)
}

fn id_starts_with(id: Id, prefix: &str) -> bool {
    format!("{id:x}").starts_with(prefix)
}

fn resolve_chunk_id<P: TriblePattern>(space: &P, raw: &str) -> Result<Id, String> {
    let prefix = normalize_prefix(raw)?;
    let all = all_chunk_ids(space);
    if let Some(&chunk_id) = all.iter().find(|&&chunk_id| format!("{chunk_id:x}") == prefix) {
        return Ok(chunk_id);
    }

    let mut chunk_matches = BTreeSet::new();
    for &chunk_id in &all {
        if id_starts_with(chunk_id, &prefix) {
            chunk_matches.insert(chunk_id);
        }
    }
    for &chunk_id in &all {
        if chunk_aliases(space, chunk_id)
            .into_iter()
            .any(|alias| id_starts_with(alias, &prefix))
        {
            chunk_matches.insert(chunk_id);
        }
    }
    match chunk_matches.len() {
        1 => return Ok(*chunk_matches.first().unwrap()),
        n if n > 1 => {
            return Err(format!(
                "multiple chunk ids or aliases match prefix '{prefix}' (use a longer prefix)"
            ))
        }
        _ => {}
    }

    for &chunk_id in &all {
        if let Some(turn_id) = chunk_about_exec_result(space, chunk_id) {
            if id_starts_with(turn_id, &prefix) {
                return Err(format!(
                    "turn id `{prefix}` is not a chunk id; use `memory turn {prefix}`"
                ));
            }
        }
    }

    Err(format!("no chunk id matches prefix '{prefix}'"))
}

fn invalid_memory_id_error(raw: &str, cause: String) -> String {
    format!(
        "memory lookup failed for id `{raw}`: {cause}\n\
         hint: that id is wrong here.\n\
         hint: only call `memory <id>` when you want to inspect an id that already appeared in prior output.\n\
         hint: do not guess memory ids or loop lookups; switch to a concrete non-memory action if no valid id is available."
    )
}

fn scan_hard_references(text: &str) -> Vec<String> {
    let mut refs = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("](memory:") {
        let after = &rest[start + 9..];
        if let Some(end) = after.find(')') {
            let value = after[..end].trim();
            if !value.is_empty()
                && !value.contains("..")
                && value.chars().all(|c| c.is_ascii_hexdigit())
            {
                refs.push(value.to_owned());
            }
        }
        rest = &rest[start + 9..];
    }
    refs
}

fn resolve_hard_references<P: TriblePattern>(
    space: &P,
    summary_text: &str,
) -> Result<BTreeSet<Id>, String> {
    let mut reference_ids = BTreeSet::new();
    for hex in &scan_hard_references(summary_text) {
        let target = resolve_chunk_id(space, hex)
            .map_err(|e| format!("hard reference (memory:{hex}): {e}"))?;
        reference_ids.insert(target);
    }
    Ok(reference_ids)
}

// ---------------------------------------------------------------------------
// Fragment builders (exact identity cores matching `faculties/src/memory.rs`)
// ---------------------------------------------------------------------------

fn tag_record(name: &str) -> Result<(Fragment, Id), String> {
    let normalized = name.trim().to_lowercase();
    if normalized.is_empty() {
        return Err("memory tag must not be empty".to_owned());
    }
    let mut fragment = Fragment::empty();
    let handle = fragment.put::<UTF8String, _>(normalized.clone());
    if let Some((id, _)) = WIKI_TAG_SPECS.iter().find(|(_, label)| *label == normalized) {
        fragment += entity! { ExclusiveId::force_ref(id) @ metadata::name: handle };
        Ok((fragment, *id))
    } else {
        fragment += entity! { metadata::name: handle };
        let id = fragment.root().expect("intrinsic tag root");
        Ok((fragment, id))
    }
}

fn tag_fragment(chunk: Id, name: &str) -> Result<Fragment, String> {
    if name.trim().is_empty() {
        return Err("memory tag must not be empty".to_owned());
    }
    let (mut fragment, tag) = tag_record(name)?;
    fragment += entity! { ExclusiveId::force_ref(&chunk) @ metadata::tag: &tag };
    Ok(fragment)
}

fn author_fragment(chunk: Id, author: Id) -> Fragment {
    entity! { ExclusiveId::force_ref(&chunk) @ legacy_archive_schema::author: author }
}

fn respan_edge(newer: Id, older: Id) -> Fragment {
    entity! { ExclusiveId::force_ref(&newer) @ metadata::supersedes: older }
}

fn correction_fragment(of: Id, presents: Option<Id>, after: &BTreeSet<Id>) -> (Fragment, Id) {
    let fragment = entity! {
        metadata::tag: &KIND_CORRECTION,
        correction::of: of,
        correction::presents?: presents.as_ref(),
        correction::after*: after.iter(),
    };
    let id = fragment
        .root()
        .expect("a correction record has one intrinsic root");
    (fragment, id)
}

#[allow(clippy::too_many_arguments)]
fn build_text_chunk_fragment(
    summary: String,
    image: Option<Vec<u8>>,
    start_at: IntervalValue,
    end_at: IntervalValue,
    tags: &BTreeSet<String>,
    references: &BTreeSet<Id>,
    about_exec_result: Option<Id>,
    about_archive_message: Option<Id>,
    observed_at: &BTreeSet<IntervalValue>,
    corrects: Option<Id>,
) -> Result<(Fragment, Id), String> {
    if summary.is_empty() {
        return Err("memory summary must not be empty".to_owned());
    }
    if let Some(bytes) = &image {
        if bytes.is_empty() {
            return Err("memory image must not be empty".to_owned());
        }
    }
    let mut fragment = Fragment::empty();
    let summary_handle = fragment.put::<UTF8String, _>(summary);
    let image_handle = image.map(|bytes| fragment.put::<RawBytes, _>(bytes));
    let predecessors: BTreeSet<Id> = BTreeSet::new();
    let mut core = entity! {
        metadata::tag: &KIND_CHUNK_ID,
        ctx::summary?: Some(&summary_handle),
        ctx::image?: image_handle.as_ref(),
        ctx::start_at: start_at,
        ctx::end_at: end_at,
        ctx::reference*: references.iter(),
        ctx::about_exec_result?: about_exec_result.as_ref(),
        ctx::about_archive_message?: about_archive_message.as_ref(),
        metadata::supersedes*: predecessors.iter(),
        correction::of?: corrects.as_ref(),
    };
    let id = core
        .root()
        .expect("canonical Memory chunk core has one intrinsic root");
    for tag in tags {
        core += tag_fragment(id, tag)?;
    }
    for at in observed_at {
        core += entity! { ExclusiveId::force_ref(&id) @ metadata::created_at: at };
    }
    fragment += core;
    Ok((fragment, id))
}

// ---------------------------------------------------------------------------
// Files `image_file_id` lookup (exact Files entity or single-file import)
// ---------------------------------------------------------------------------

fn read_image_file_id(host: &Host, id: &str) -> Result<Vec<u8>, String> {
    let Some(eid) = (id.len() == 32).then(|| Id::from_hex(id)).flatten() else {
        return Err(
            "file_id must be an exact 32-character Files entity or single-file import id"
                .to_owned(),
        );
    };
    if !host.role_present(FILES_SCOPE_ID)? {
        return Err("workspace collection role files is unconfigured".to_owned());
    }
    let files_facts = host.facts(FILES_SCOPE_ID);
    let target = if exists!(pattern!(&files_facts, [{ eid @ metadata::tag: &KIND_IMPORT }])) {
        let roots: Vec<Id> = find!(
            r: Id,
            pattern!(&files_facts, [{ eid @ file_attrs::root: ?r }])
        )
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
        match roots.as_slice() {
            [] => return Err("import has no root".to_owned()),
            [root] => *root,
            many => {
                return Err(format!(
                    "import {eid:x} has {} roots; select one: {}",
                    many.len(),
                    fmt_ids(many)
                ));
            }
        }
    } else {
        eid
    };
    if !exists!(pattern!(&files_facts, [{ target @ metadata::tag: &KIND_FILE }])) {
        return Err(format!(
            "{id} is a directory or folder import, not one file; give a single file's id (files_tree lists them), or use CLI extraction for the tree"
        ));
    }
    let contents: Vec<ImageHandle> = find!(
        h: ImageHandle,
        pattern!(&files_facts, [{ target @ file_attrs::content: ?h }])
    )
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect();
    let content = match contents.as_slice() {
        [] => return Err("no content for file".to_owned()),
        [one] => *one,
        many => {
            return Err(format!(
                "file {target:x} has {} contents; select one: {}",
                many.len(),
                many.iter()
                    .map(|h| format!("files:{}", hex_encode(&h.raw)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    };
    let bytes: Bytes = host
        .texts()
        .get(content)
        .map_err(|error| format!("get file blob: {error}"))?;
    if bytes.len() as u64 > MAX_CALL_INPUT_BYTES {
        return Err(format!(
            "file_id {id} would exceed the {MAX_CALL_INPUT_BYTES}-byte input budget of one call \
             (0 bytes already read by its other inputs)"
        ));
    }
    Ok(bytes.to_vec())
}

// ---------------------------------------------------------------------------
// Relations persona resolution & display labels (active only on writes)
// ---------------------------------------------------------------------------

mod relations {
    use super::{
        fmt_ids, hex_encode, lifecycle, profile, TextHandle, KIND_PERSON_ID,
        KIND_PERSON_LIFECYCLE, KIND_PERSON_PROFILE,
    };
    use anybytes::View;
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
                Self::Invalid(reason) => Err(format!("invalid {kind} selector '{input}': {reason}")),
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

    pub fn resolve_person<Store, P>(
        reader: &Store,
        facts: &P,
        input: &str,
        include_retired: bool,
    ) -> Result<SelectorOutcome, String>
    where
        Store: BlobStoreGet + ?Sized,
        P: TriblePattern,
    {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Ok(SelectorOutcome::Invalid("empty selector".to_owned()));
        }
        let anchors = person_anchors(facts);
        let normalized = trimmed.to_ascii_lowercase();
        let (exact_id, id_matches) = id_candidates(&normalized, &anchors);
        if exact_id && id_matches.is_empty() {
            return Ok(SelectorOutcome::Missing);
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
            if !id_matches.contains(&person) && (exact_id || !label_matches) {
                continue;
            }
            let lifecycle_state = lifecycle_head(facts, person);
            let retired_state = retired_verdict(facts, person, &lifecycle_state)?;
            if !include_retired && retired_state == Some(true) {
                retired.insert(person);
                continue;
            }
            if matches!(profile_state, Head::Forked(_)) || retired_state.is_none() {
                forked.insert(person);
                continue;
            }
            settled.insert(person);
        }
        Ok(selector_outcome(settled, forked, retired))
    }

    pub fn entry_label<Store, P>(reader: &Store, facts: &P, anchor: Id) -> String
    where
        Store: BlobStoreGet + ?Sized,
        P: TriblePattern,
    {
        if let Head::Unique(profile_id) = profile_head(facts, anchor) {
            if let Ok((label, _)) = profile_label_and_aliases(facts, profile_id) {
                if let Ok(text) = load_text(reader, label) {
                    return text;
                }
            }
        }
        format!("{anchor:x}")
    }
}

fn resolve_writer(host: &Host, selector: &str) -> Result<Id, String> {
    if !host.role_present(RELATIONS_SCOPE_ID)? {
        return Err("workspace collection role relations is unconfigured".to_owned());
    }
    let rel_facts = host.facts(RELATIONS_SCOPE_ID);
    let texts = host.texts();
    relations::resolve_person(&texts, &rel_facts, selector, false)?
        .require_unique("persona", selector)
}

fn writer_labels(host: &Host, writers: &BTreeSet<Id>) -> Vec<String> {
    if writers.is_empty() {
        return Vec::new();
    }
    match host.role_present(RELATIONS_SCOPE_ID) {
        Ok(true) => {
            let rel_facts = host.facts(RELATIONS_SCOPE_ID);
            let texts = host.texts();
            writers
                .iter()
                .map(|&writer| relations::entry_label(&texts, &rel_facts, writer))
                .collect()
        }
        _ => writers.iter().map(|writer| format!("{writer:x}")).collect(),
    }
}

// ---------------------------------------------------------------------------
// Exported tool implementations
// ---------------------------------------------------------------------------

fn memory_raw(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id"])?;
    let raw_id = required_string(host, "id")?;
    let id = (raw_id.len() == 32)
        .then(|| Id::from_hex(&raw_id))
        .flatten()
        .ok_or_else(|| "id must be a full nonzero 32-hex memory id".to_owned())?;
    if !host.role_present(MEMORY_SCOPE_ID)? {
        return Err("workspace collection role memory is unconfigured".to_owned());
    }
    let space = host.facts(MEMORY_SCOPE_ID);
    let handle = chunk_summary_handle(&space, id)
        .ok_or_else(|| format!("memory {id:x} has no text summary"))?;
    let summary: View<str> = host
        .texts()
        .get(handle)
        .map_err(|e| format!("read raw Memory summary: {e}"))?;
    Ok(summary.as_ref().to_owned())
}

fn memory_meta(host: &Host) -> Result<String, String> {
    host.only_arguments(&["selector"])?;
    let raw = required_string(host, "selector")?;
    if !host.role_present(MEMORY_SCOPE_ID)? {
        return Err("workspace collection role memory is unconfigured".to_owned());
    }
    let space = host.facts(MEMORY_SCOPE_ID);
    let chunk_id = if raw.contains("..") {
        let (start, end) = parse_time_range(&raw)?;
        find_chunk_by_time_range(&space, start, end)
            .ok_or_else(|| format!("no memory covers range {raw}"))?
    } else {
        resolve_chunk_id(&space, &raw).map_err(|e| invalid_memory_id_error(&raw, e))?
    };

    let mut out = String::new();
    if let (Some(start_v), Some(end_v)) = (
        chunk_start_at(&space, chunk_id),
        chunk_end_at(&space, chunk_id),
    ) {
        writeln!(
            out,
            "range: {}",
            format_time_range(interval_lower(start_v), interval_upper(end_v))
        )
        .unwrap();
    }
    writeln!(out, "id: {chunk_id:x}").unwrap();
    let written: Vec<String> = chunk_observed_at(&space, chunk_id)
        .into_iter()
        .map(|at| fmt_tai_ns(interval_lower(at)))
        .collect();
    if !written.is_empty() {
        writeln!(out, "written_at: {}", written.join(", ")).unwrap();
    }
    let writers = writer_labels(host, &chunk_writers(&space, chunk_id));
    if !writers.is_empty() {
        writeln!(out, "written_by: {}", writers.join(", ")).unwrap();
    }

    let span_of = |id: Id| match (chunk_start_at(&space, id), chunk_end_at(&space, id)) {
        (Some(s), Some(e)) => format!(
            "{} ({:x})",
            format_time_range(interval_lower(s), interval_upper(e)),
            id
        ),
        _ => format!("{id:x}"),
    };
    let retractions: Vec<Id> = find!(
        r: Id,
        pattern!(&space, [{ ?r @ metadata::tag: &KIND_RETRACTION, metadata::supersedes: chunk_id }])
    )
    .collect();
    if !retractions.is_empty() {
        writeln!(
            out,
            "retraction_records: {} (historical; the journal shows every memory)",
            fmt_ids(&retractions)
        )
        .unwrap();
    }
    let edges_out: Vec<Id> =
        find!(o: Id, pattern!(&space, [{ chunk_id @ metadata::supersedes: ?o }])).collect();
    if !edges_out.is_empty() {
        writeln!(
            out,
            "supersedes: {} (a respan when the text is identical)",
            edges_out
                .iter()
                .map(|id| span_of(*id))
                .collect::<Vec<_>>()
                .join(", ")
        )
        .unwrap();
    }
    let edges_in: Vec<Id> = find!(
        n: Id,
        pattern!(&space, [{ ?n @ metadata::tag: &KIND_CHUNK_ID, metadata::supersedes: chunk_id }])
    )
    .collect();
    if !edges_in.is_empty() {
        writeln!(
            out,
            "superseded_by: {} (a respan when the text is identical)",
            edges_in
                .iter()
                .map(|id| span_of(*id))
                .collect::<Vec<_>>()
                .join(", ")
        )
        .unwrap();
    }

    let outgoing = chunk_references(&space, chunk_id);
    if !outgoing.is_empty() {
        let refs: Vec<String> = outgoing.iter().map(|cid| span_of(*cid)).collect();
        writeln!(out, "references: {}", refs.join(", ")).unwrap();
    }
    let incoming: Vec<Id> =
        find!(s: Id, pattern!(&space, [{ ?s @ ctx::reference: chunk_id }])).collect();
    if !incoming.is_empty() {
        writeln!(out, "referenced_by: {}", fmt_ids(&incoming)).unwrap();
    }
    if let Some(exec_id) = chunk_about_exec_result(&space, chunk_id) {
        writeln!(out, "about_exec_result: {exec_id:x}").unwrap();
    }
    if let Some(archive_id) = chunk_about_archive_message(&space, chunk_id) {
        writeln!(out, "about_archive_message: {archive_id:x}").unwrap();
        if host.role_present(ARCHIVE_SCOPE_ID)? {
            let archive = host.facts(ARCHIVE_SCOPE_ID);
            let texts = host.texts();
            let mut native_projection = false;
            if let Some((block,)) = find!(
                (block: Id),
                pattern!(&archive, [{ archive_id @ source_projection::projects_to: ?block }])
            )
            .next()
            {
                native_projection = true;
                writeln!(out, "  projects_to: {block:x}").unwrap();
            }
            if let Some((author,)) = find!(
                (author: Id),
                pattern!(&archive, [{ archive_id @ source_projection::author: ?author }])
            )
            .next()
            {
                native_projection = true;
                writeln!(out, "  author: {author:x}").unwrap();
            }
            if let Some((handle,)) = find!(
                (handle: TextHandle),
                pattern!(&archive, [{ archive_id @ source_projection::raw_author: ?handle }])
            )
            .next()
            {
                native_projection = true;
                let value: View<str> = texts
                    .get(handle)
                    .map_err(|e| format!("read Archive raw author: {e}"))?;
                writeln!(out, "  raw_author: {}", value.as_ref()).unwrap();
            }
            if let Some((namespace,)) = find!(
                (namespace: Id),
                pattern!(&archive, [{ archive_id @ source_projection::source_namespace: ?namespace }])
            )
            .next()
            {
                native_projection = true;
                writeln!(out, "  source_namespace: {namespace:x}").unwrap();
            }
            if let Some((handle,)) = find!(
                (handle: TextHandle),
                pattern!(&archive, [{ archive_id @ source_projection::source_locator: ?handle }])
            )
            .next()
            {
                native_projection = true;
                let value: View<str> = texts
                    .get(handle)
                    .map_err(|e| format!("read Archive source locator: {e}"))?;
                writeln!(out, "  source_locator: {}", value.as_ref()).unwrap();
            }
            if !native_projection {
                if let Some(author) = find!(
                    author: Id,
                    pattern!(&archive, [{ archive_id @ legacy_archive_schema::author: ?author }])
                )
                .next()
                {
                    writeln!(out, "  legacy_author: {author:x}").unwrap();
                }
                if let Some(handle) = find!(
                    handle: TextHandle,
                    pattern!(&archive, [{ archive_id @ legacy_archive_schema::author_name: ?handle }])
                )
                .next()
                {
                    let value: View<str> = texts
                        .get(handle)
                        .map_err(|e| format!("read legacy Archive author name: {e}"))?;
                    writeln!(out, "  legacy_author_name: {}", value.as_ref()).unwrap();
                }
            }
        }
    }
    Ok(out)
}

fn memory_create(host: &Host) -> Result<String, String> {
    host.only_arguments(&["summary", "range", "tags", "persona", "image_file_id"])?;
    let summary = required_string(host, "summary")?;
    if summary.is_empty() {
        return Err("memory summary must not be empty".to_owned());
    }
    let explicit_range = host
        .string("range")?
        .as_deref()
        .map(parse_time_range)
        .transpose()?;
    let tags = host.strings("tags")?;
    let persona = host.string("persona")?;
    let image_file_id = host.string("image_file_id")?;

    if !host.role_present(MEMORY_SCOPE_ID)? {
        return Err("workspace collection role memory is unconfigured".to_owned());
    }
    let image_bytes = match image_file_id.as_deref() {
        Some(file_id) => {
            let bytes = read_image_file_id(host, file_id)?;
            if bytes.is_empty() {
                return Err("memory image must not be empty".to_owned());
            }
            Some(bytes)
        }
        None => None,
    };
    let now_interval = host.now_tai()?;
    let now_ns = interval_lower(now_interval);
    let range = explicit_range.unwrap_or((now_ns - MOMENT_NS, now_ns));
    require_duration(range)?;

    let author = persona
        .as_deref()
        .map(|writer| resolve_writer(host, writer))
        .transpose()?;
    let references = if scan_hard_references(&summary).is_empty() {
        BTreeSet::new()
    } else {
        let space = host.facts(MEMORY_SCOPE_ID);
        resolve_hard_references(&space, &summary)?
    };

    let tag_set: BTreeSet<String> = tags.into_iter().collect();
    let (mut fragment, id) = build_text_chunk_fragment(
        summary,
        image_bytes,
        point_interval(range.0)?,
        point_interval(range.1)?,
        &tag_set,
        &references,
        None,
        None,
        &BTreeSet::from([now_interval]),
        None,
    )?;
    if let Some(author) = author {
        fragment += author_fragment(id, author);
    }
    host.stage_fragment(MEMORY_SCOPE_ID, &fragment)?;

    let mut out = String::new();
    writeln!(out, "range: {}", format_time_range(range.0, range.1)).unwrap();
    writeln!(out, "id: {id:x}").unwrap();
    Ok(out)
}

fn memory_correct(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "text", "withdraw", "restore", "persona"])?;
    let selector = required_string(host, "id")?;
    let text = host.string("text")?;
    let withdraw = host.flag("withdraw")?.unwrap_or(false);
    let restore = host.flag("restore")?.unwrap_or(false);
    let persona = host.string("persona")?;

    enum Action<'a> {
        Replace(&'a str),
        Withdraw,
        Restore,
    }
    let action = match (text.as_deref(), withdraw, restore) {
        (Some(t), false, false) => {
            if t.is_empty() {
                return Err("a correction needs its words: memory correct <id> <text>".to_owned());
            }
            Action::Replace(t)
        }
        (None, true, false) => Action::Withdraw,
        (None, false, true) => Action::Restore,
        _ => {
            return Err(
                "memory_correct takes exactly one of text, withdraw or restore".to_owned(),
            );
        }
    };

    if !host.role_present(MEMORY_SCOPE_ID)? {
        return Err("workspace collection role memory is unconfigured".to_owned());
    }
    let author = persona
        .as_deref()
        .map(|writer| resolve_writer(host, writer))
        .transpose()?;
    host.require_complete(MEMORY_SCOPE_ID)?;
    let space = host.facts(MEMORY_SCOPE_ID);

    let named = respan_root(&space, resolve_chunk_id(&space, &selector)?);
    let originals: BTreeSet<Id> = find!(
        of: Id,
        pattern!(&space, [{
            _?record @ metadata::tag: &KIND_CORRECTION,
            correction::presents: named,
            correction::of: ?of,
        }])
    )
    .map(|of| respan_root(&space, of))
    .filter(|of| *of != named)
    .collect();
    let of = match originals.len() {
        0 => named,
        1 => *originals.first().unwrap(),
        _ => {
            let list: Vec<Id> = originals.into_iter().collect();
            return Err(format!(
                "memory {named:x} stands in for several originals ({}); name the one to correct",
                fmt_ids(&list)
            ));
        }
    };
    let heads = correction_heads(&space, of);
    let mut fragment = Fragment::empty();
    let mut replacement: Option<(Id, i128, i128)> = None;
    let presents = match action {
        Action::Replace(words) => {
            let standing = standing_respan(&space, of);
            let (Some(start_at), Some(end_at)) = (
                chunk_start_at(&space, standing),
                chunk_end_at(&space, standing),
            ) else {
                return Err(format!("memory {of:x} has no span to stand in"));
            };
            let now_interval = host.now_tai()?;
            let references = resolve_hard_references(&space, words)?;
            let (chunk, id) = build_text_chunk_fragment(
                words.to_owned(),
                None,
                start_at,
                end_at,
                &BTreeSet::new(),
                &references,
                None,
                None,
                &BTreeSet::from([now_interval]),
                Some(of),
            )?;
            fragment += chunk;
            if let Some(author) = author {
                fragment += author_fragment(id, author);
            }
            replacement = Some((id, interval_lower(start_at), interval_upper(end_at)));
            Some(id)
        }
        Action::Withdraw => None,
        Action::Restore => {
            if heads.is_empty() {
                return Err(format!("memory {of:x} has no correction to undo"));
            }
            Some(of)
        }
    };
    let (record_facts, record) = correction_fragment(of, presents, &heads);
    fragment += record_facts;
    host.stage_fragment(MEMORY_SCOPE_ID, &fragment)?;

    let after: Vec<Id> = heads.into_iter().collect();
    let mut out = String::new();
    if let Some((id, start_ns, end_ns)) = replacement {
        writeln!(out, "range: {}", format_time_range(start_ns, end_ns)).unwrap();
        writeln!(out, "id: {id:x}").unwrap();
        writeln!(
            out,
            "  stands in the place of {of:x} in recall (record {record:x}); the original stays readable by id"
        )
        .unwrap();
    } else if matches!(action, Action::Restore) {
        writeln!(out, "restored {of:x} to recall (record {record:x})").unwrap();
    } else {
        writeln!(
            out,
            "withdrew {of:x} from recall (record {record:x}); it stays readable by id"
        )
        .unwrap();
    }
    if after.len() > 1 {
        writeln!(
            out,
            "  settles a conflict of {} corrections: {}",
            after.len(),
            fmt_ids(&after)
        )
        .unwrap();
    }
    Ok(out)
}

fn respan_fragment_for<P: TriblePattern>(
    space: &P,
    texts: &HostTexts<'_>,
    old: Id,
    range: (i128, i128),
) -> Result<(Fragment, Id), String> {
    if let (Some(s), Some(e)) = (chunk_start_at(space, old), chunk_end_at(space, old)) {
        if (interval_lower(s), interval_upper(e)) == range {
            return Err(format!(
                "memory {old:x} already spans {}",
                format_time_range(range.0, range.1)
            ));
        }
    }
    let Some(summary_handle) = chunk_summary_handle(space, old) else {
        return Err(format!(
            "memory {old:x} has no text summary; respanning an image memory is not supported yet"
        ));
    };
    let summary: View<str> = texts
        .get(summary_handle)
        .map_err(|e| format!("read the memory's text: {e}"))?;
    let mut tags = BTreeSet::new();
    if let Some(handle) = chunk_lens_handle(space, old) {
        let lens: View<str> = texts
            .get(handle)
            .map_err(|e| format!("read the memory's lens: {e}"))?;
        tags.insert(lens.as_ref().to_owned());
    }
    let corrects = find!(
        of: Id,
        pattern!(space, [{
            old @ metadata::tag: &KIND_CHUNK_ID,
            correction::of: ?of,
        }])
    )
    .min();
    let references: BTreeSet<Id> = chunk_references(space, old).into_iter().collect();
    let (mut fragment, moved) = build_text_chunk_fragment(
        summary.as_ref().to_owned(),
        None,
        point_interval(range.0)?,
        point_interval(range.1)?,
        &tags,
        &references,
        chunk_about_exec_result(space, old),
        chunk_about_archive_message(space, old),
        &BTreeSet::new(),
        corrects,
    )?;
    if moved == old {
        return Err(format!(
            "memory {old:x} already spans {}",
            format_time_range(range.0, range.1)
        ));
    }
    let carried: BTreeSet<Id> =
        find!(tag: Id, pattern!(space, [{ old @ metadata::tag: ?tag }])).collect();
    fragment += entity! { ExclusiveId::force_ref(&moved) @ metadata::tag*: carried.iter() };
    let written = chunk_observed_at(space, old);
    fragment += entity! { ExclusiveId::force_ref(&moved) @ metadata::created_at*: written.iter() };
    fragment += respan_edge(moved, old);
    Ok((fragment, moved))
}

fn memory_respan(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "range"])?;
    let selector = required_string(host, "id")?;
    let raw_range = required_string(host, "range")?;
    let range = parse_time_range(&raw_range)?;
    require_duration(range)?;

    if !host.role_present(MEMORY_SCOPE_ID)? {
        return Err("workspace collection role memory is unconfigured".to_owned());
    }
    host.require_complete(MEMORY_SCOPE_ID)?;
    let space = host.facts(MEMORY_SCOPE_ID);
    let texts = host.texts();
    let old = resolve_chunk_id(&space, &selector)?;
    let previous_range = chunk_span_str(&space, old);
    let (fragment, moved) = respan_fragment_for(&space, &texts, old, range)?;
    host.stage_fragment(MEMORY_SCOPE_ID, &fragment)?;

    let mut out = String::new();
    writeln!(out, "range: {}", format_time_range(range.0, range.1)).unwrap();
    writeln!(out, "id: {moved:x}").unwrap();
    writeln!(
        out,
        "  the same memory as {old:x} ({previous_range}), which stands aside"
    )
    .unwrap();
    Ok(out)
}

fn leading_range(text: &str, stamp: i128) -> Option<(i128, i128)> {
    let text = text.trim_start();
    let tokens: Vec<&str> = text.split_whitespace().take(4).collect();
    let first = *tokens.first()?;
    if let Some(number) = first
        .strip_suffix('m')
        .or_else(|| first.strip_suffix('h'))
        .or_else(|| first.strip_suffix('s'))
    {
        if let Ok(n) = number.parse::<f64>() {
            if n > 0.0 && n.is_finite() && tokens.len() > 1 {
                let unit = match first.chars().last()? {
                    'h' => 3600.0,
                    'm' => 60.0,
                    _ => 1.0,
                };
                let dur_ns = (n * unit * (NANOS_PER_SECOND as f64)).round() as i128;
                return Some((stamp - dur_ns, stamp));
            }
        }
    }
    let looks_like_date =
        |t: &str| t.len() >= 10 && t.as_bytes()[4] == b'-' && t.as_bytes()[7] == b'-';
    let mut joined = String::new();
    let mut i = 0;
    while i < tokens.len() {
        let t = tokens[i];
        if looks_like_date(t) && t.len() == 10 && i + 1 < tokens.len() {
            joined.push_str(t);
            joined.push('T');
            joined.push_str(tokens[i + 1]);
            i += 2;
        } else {
            joined.push_str(t);
            i += 1;
        }
        if joined.contains("..") || joined.contains('/') {
            break;
        }
        joined.push(' ');
    }
    let head = joined.split_whitespace().next()?;
    if !looks_like_date(head) {
        return None;
    }
    let (a, b) = head.split_once("..").or_else(|| head.split_once('/'))?;
    let from = parse_written_stamp(a)?;
    let to = parse_written_stamp(b)?;
    (from < to).then_some((from, to))
}

fn memory_respan_instants(host: &Host) -> Result<String, String> {
    host.only_arguments(&["dry_run"])?;
    let dry_run = host.flag("dry_run")?.unwrap_or(false);

    if !host.role_present(MEMORY_SCOPE_ID)? {
        return Err("workspace collection role memory is unconfigured".to_owned());
    }
    host.require_complete(MEMORY_SCOPE_ID)?;
    let space = host.facts(MEMORY_SCOPE_ID);
    let texts = host.texts();

    let two_days_ns: i128 = 2 * SECS_PER_DAY * NANOS_PER_SECOND;
    let mut counts = BTreeMap::<&str, usize>::new();
    let mut examples = BTreeMap::<&str, Vec<String>>::new();
    let mut batch = Fragment::empty();
    let mut planned = 0usize;

    for id in all_chunk_ids(&space) {
        let (Some(s), Some(e)) = (chunk_start_at(&space, id), chunk_end_at(&space, id)) else {
            continue;
        };
        let (start, end) = (interval_lower(s), interval_upper(e));
        if start < end {
            continue;
        }
        let Some(summary_handle) = chunk_summary_handle(&space, id) else {
            *counts.entry("image (skipped)").or_default() += 1;
            continue;
        };
        let already = find!(
            n: Id,
            pattern!(&space, [{ ?n @ metadata::tag: &KIND_CHUNK_ID, metadata::supersedes: id }])
        )
        .any(|n| chunk_summary_handle(&space, n) == Some(summary_handle));
        if already {
            *counts.entry("already respanned").or_default() += 1;
            continue;
        }
        let text: View<str> = texts
            .get(summary_handle)
            .map_err(|e| format!("read a memory's text: {e}"))?;
        let (category, range) = if start > end {
            ("inverted, turned forward", (end, start))
        } else if let Some(range) = leading_range(text.as_ref(), start) {
            let near = |t: i128| (t - start).abs() < two_days_ns;
            if near(range.0) || near(range.1) {
                ("range in its own text", range)
            } else {
                (
                    "far-off range in text (given a moment; review)",
                    (start - MOMENT_NS, start),
                )
            }
        } else {
            ("a moment ending at the stamp", (start - MOMENT_NS, start))
        };
        *counts.entry(category).or_default() += 1;
        let shown = examples.entry(category).or_default();
        if shown.len() < 3 {
            let head: String = text.as_ref().chars().take(70).collect();
            shown.push(format!(
                "  {:x} {} -> {}  {:?}",
                id,
                format_time_range(start, end),
                format_time_range(range.0, range.1),
                head
            ));
        }
        if !dry_run {
            let (fragment, _) = respan_fragment_for(&space, &texts, id, range)?;
            batch += fragment;
        }
        planned += 1;
    }

    let mut out = String::new();
    for (category, n) in &counts {
        writeln!(out, "{n:>6}  {category}").unwrap();
        for line in examples.get(category).into_iter().flatten() {
            writeln!(out, "{line}").unwrap();
        }
    }
    if dry_run {
        writeln!(
            out,
            "dry run: {planned} respan(s) would be written as one commit"
        )
        .unwrap();
        return Ok(out);
    }
    if planned == 0 {
        writeln!(out, "nothing to do").unwrap();
        return Ok(out);
    }
    host.stage_fragment(MEMORY_SCOPE_ID, &batch)?;
    writeln!(out, "{planned} respan(s) written as one commit").unwrap();
    Ok(out)
}

fn memory_respan_seams(host: &Host) -> Result<String, String> {
    host.only_arguments(&["dry_run"])?;
    let dry_run = host.flag("dry_run")?.unwrap_or(false);

    if !host.role_present(MEMORY_SCOPE_ID)? {
        return Err("workspace collection role memory is unconfigured".to_owned());
    }
    host.require_complete(MEMORY_SCOPE_ID)?;
    let space = host.facts(MEMORY_SCOPE_ID);
    let texts = host.texts();

    let spans = collect_chunk_spans(&space);
    let mut starts: Vec<i128> = spans.iter().map(|s| s.0).collect();
    starts.sort_unstable();
    starts.dedup();
    let hour: i128 = 3_600 * NANOS_PER_SECOND;
    let minute: i128 = 60 * NANOS_PER_SECOND;
    let mut batch = Fragment::empty();
    let mut planned = Vec::new();

    for &(start, end, id) in &spans {
        if end - start < hour {
            continue;
        }
        let next = match starts.binary_search(&end) {
            Ok(k) => starts.get(k + 1).copied(),
            Err(k) => starts.get(k).copied(),
        };
        let Some(next) = next else { continue };
        if next <= end || next - end > minute {
            continue;
        }
        let range = (start, next);
        planned.push((
            id,
            format_time_range(start, end),
            format_time_range(range.0, range.1),
        ));
        if !dry_run {
            let (fragment, _) = respan_fragment_for(&space, &texts, id, range)?;
            batch += fragment;
        }
    }

    let mut out = String::new();
    for (id, from, to) in planned.iter().take(12) {
        writeln!(out, "  {id:x} {from} -> {to}").unwrap();
    }
    if planned.len() > 12 {
        writeln!(out, "  ... {} more", planned.len() - 12).unwrap();
    }
    if dry_run {
        writeln!(
            out,
            "dry run: {} seam(s) would be closed as one commit",
            planned.len()
        )
        .unwrap();
        return Ok(out);
    }
    if planned.is_empty() {
        writeln!(out, "nothing to do").unwrap();
        return Ok(out);
    }
    host.stage_fragment(MEMORY_SCOPE_ID, &batch)?;
    writeln!(out, "{} seam(s) closed as one commit", planned.len()).unwrap();
    Ok(out)
}

fn try_read_utf8(texts: &HostTexts<'_>, handle: TextHandle) -> Result<Option<String>, String> {
    let Some(bytes) = texts
        .try_get_raw(handle.raw)
        .map_err(|e| format!("read Memory text blob: {e}"))?
    else {
        return Ok(None);
    };
    Ok(std::str::from_utf8(bytes.as_ref()).ok().map(str::to_owned))
}

fn memory_tag(host: &Host) -> Result<String, String> {
    host.only_arguments(&["tag"])?;
    let wanted = host.string("tag")?.map(|tag| tag.trim().to_lowercase());
    if !host.role_present(MEMORY_SCOPE_ID)? {
        return Err("workspace collection role memory is unconfigured".to_owned());
    }
    let space = host.facts(MEMORY_SCOPE_ID);
    let texts = host.texts();
    let mut names: BTreeMap<TextHandle, String> = BTreeMap::new();
    let mut tagged: BTreeMap<String, BTreeSet<Id>> = BTreeMap::new();
    for (chunk, tag, handle) in find!(
        (chunk: Id, tag: Id, handle: TextHandle),
        pattern!(&space, [
            { ?chunk @ metadata::tag: &KIND_CHUNK_ID, metadata::tag: ?tag },
            { ?tag @ metadata::name: ?handle },
        ])
    ) {
        if tag == KIND_CHUNK_ID {
            continue;
        }
        let name = match names.get(&handle) {
            Some(name) => name.clone(),
            None => {
                let Some(text) = try_read_utf8(&texts, handle)? else {
                    continue;
                };
                names.insert(handle, text.clone());
                text
            }
        };
        tagged.entry(name).or_default().insert(chunk);
    }

    let mut out = String::new();
    let Some(wanted) = wanted else {
        if tagged.is_empty() {
            writeln!(
                out,
                "no tagged memories -- tag one with `memory create --tag <tag> [<from>..<to>] <summary>`"
            )
            .unwrap();
            return Ok(out);
        }
        for (name, chunks) in &tagged {
            writeln!(out, "{name}  {}", chunks.len()).unwrap();
        }
        return Ok(out);
    };
    let Some(chunks) = tagged.get(&wanted) else {
        writeln!(out, "no memories tagged \"{wanted}\"").unwrap();
        return Ok(out);
    };
    let mut rows: Vec<(i128, i128, Id)> = chunks
        .iter()
        .filter_map(|&id| {
            let start = chunk_start_at(&space, id)?;
            let end = chunk_end_at(&space, id)?;
            Some((interval_lower(start), interval_lower(end), id))
        })
        .collect();
    rows.sort();
    for (start, end, id) in rows {
        let first = match chunk_summary_handle(&space, id) {
            Some(h) => try_read_utf8(&texts, h)?
                .map(|v| v.lines().next().unwrap_or("").to_owned())
                .unwrap_or_else(|| "[image memory]".to_owned()),
            None => "[image memory]".to_owned(),
        };
        writeln!(out, "{}  ({id:x})  {first}", format_time_range(start, end)).unwrap();
    }
    Ok(out)
}

fn memory_list(host: &Host) -> Result<String, String> {
    host.only_arguments(&["grain"])?;
    let grain: Option<(String, i128)> = match host.string("grain")? {
        Some(raw) => {
            let ns = parse_grain(&raw)?;
            Some((raw, ns))
        }
        None => None,
    };
    if !host.role_present(MEMORY_SCOPE_ID)? {
        return Err("workspace collection role memory is unconfigured".to_owned());
    }
    let space = host.facts(MEMORY_SCOPE_ID);
    let mut chunks = collect_chunk_spans(&space);
    let mut out = String::new();
    if chunks.is_empty() {
        writeln!(out, "no memory chunks").unwrap();
        return Ok(out);
    }

    match grain {
        Some((raw, grain_ns)) => {
            let fitting: Vec<(i128, i128, Id)> = chunks
                .iter()
                .copied()
                .filter(|(s, e, _)| e - s <= grain_ns)
                .collect();
            let mut layer: Vec<(i128, i128, Id)> = fitting
                .iter()
                .copied()
                .filter(|(s, e, id)| {
                    !fitting
                        .iter()
                        .any(|(os, oe, oid)| oid != id && os <= s && oe >= e && (oe - os) > (e - s))
                })
                .collect();
            layer.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
            writeln!(
                out,
                "layer at grain {raw}: {} chunk(s) of {} total",
                layer.len(),
                chunks.len()
            )
            .unwrap();
            for (s, e, id) in &layer {
                writeln!(
                    out,
                    "  {}  [{}]  ({id:x})",
                    format_time_range(*s, *e),
                    humanize_ns(e - s),
                )
                .unwrap();
            }
        }
        None => {
            chunks.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
            writeln!(
                out,
                "{} chunk(s) (indent = containment by time range)",
                chunks.len()
            )
            .unwrap();
            for (s, e, id) in &chunks {
                let depth = chunks
                    .iter()
                    .filter(|(os, oe, oid)| oid != id && os <= s && oe >= e && (oe - os) > (e - s))
                    .count();
                let indent = "  ".repeat(depth + 1);
                writeln!(out, "{indent}{}  ({id:x})", format_time_range(*s, *e)).unwrap();
            }
        }
    }
    Ok(out)
}

fn memory_check(host: &Host) -> Result<String, String> {
    host.only_arguments(&["grain"])?;
    let grain_raw = required_string(host, "grain")?;
    let grain_ns = parse_grain(&grain_raw)?;
    if !host.role_present(MEMORY_SCOPE_ID)? {
        return Err("workspace collection role memory is unconfigured".to_owned());
    }
    let space = host.facts(MEMORY_SCOPE_ID);
    let all = collect_chunk_spans(&space);
    let mut out = String::new();
    if all.is_empty() {
        writeln!(out, "no memory chunks").unwrap();
        return Ok(out);
    }
    let global_start = all.iter().map(|(s, _, _)| *s).min().unwrap();
    let global_end = all.iter().map(|(_, e, _)| *e).max().unwrap();

    let mut covering: Vec<(i128, i128)> = all
        .iter()
        .filter(|(s, e, _)| e - s <= grain_ns)
        .map(|(s, e, _)| (*s, *e))
        .collect();
    covering.sort_by_key(|(s, _)| *s);

    let mut gaps: Vec<(i128, i128)> = Vec::new();
    let mut cursor = global_start;
    for (s, e) in &covering {
        if *s > cursor {
            gaps.push((cursor, *s));
        }
        if *e > cursor {
            cursor = *e;
        }
    }
    if cursor < global_end {
        gaps.push((cursor, global_end));
    }
    gaps.retain(|(s, e)| e - s >= grain_ns);

    writeln!(
        out,
        "extent {}  ({} chunk(s) of width <= {grain_raw})",
        format_time_range(global_start, global_end),
        covering.len()
    )
    .unwrap();
    if gaps.is_empty() {
        writeln!(
            out,
            "OK no gaps >= {grain_raw} — coverage is contiguous at this zoom"
        )
        .unwrap();
    } else {
        writeln!(out, "{} gap(s) at grain {grain_raw}:", gaps.len()).unwrap();
        for (s, e) in &gaps {
            writeln!(
                out,
                "  GAP {}  ({})",
                format_time_range(*s, *e),
                humanize_ns(e - s)
            )
            .unwrap();
        }
    }
    Ok(out)
}

fn memory_density(host: &Host) -> Result<String, String> {
    const BUSHY_LEAVES: usize = 5;
    host.only_arguments(&["grain"])?;
    let grain = host.string("grain")?;
    let grain_ns: Option<i128> = match grain.as_deref() {
        Some(raw) => Some(parse_grain(raw)?),
        None => None,
    };
    if !host.role_present(MEMORY_SCOPE_ID)? {
        return Err("workspace collection role memory is unconfigured".to_owned());
    }
    let space = host.facts(MEMORY_SCOPE_ID);
    let spans = collect_chunk_spans(&space);
    let mut out = String::new();
    if spans.is_empty() {
        writeln!(out, "no memory chunks").unwrap();
        return Ok(out);
    }
    let n = spans.len();

    let strict_contains = |a: usize, b: usize| -> bool {
        spans[a].0 <= spans[b].0
            && spans[a].1 >= spans[b].1
            && (spans[a].1 - spans[a].0) > (spans[b].1 - spans[b].0)
    };
    let width = |i: usize| spans[i].1 - spans[i].0;
    let mut parent: Vec<Option<usize>> = vec![None; n];
    for (i, parent_slot) in parent.iter_mut().enumerate() {
        let mut best: Option<usize> = None;
        for j in 0..n {
            if j != i && strict_contains(j, i) {
                best = Some(match best {
                    Some(b) if width(b) <= width(j) => b,
                    _ => j,
                });
            }
        }
        *parent_slot = best;
    }
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, parent) in parent.iter().copied().enumerate() {
        if let Some(p) = parent {
            children[p].push(i);
        }
    }

    let mut depth = vec![0usize; n];
    let mut subtree = vec![1usize; n];
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| width(i));
    for &i in &order {
        if let Some(p) = parent[i] {
            depth[p] = depth[p].max(depth[i] + 1);
            subtree[p] += subtree[i];
        }
    }
    let leaf_kids = |i: usize| {
        children[i]
            .iter()
            .filter(|&&c| children[c].is_empty())
            .count()
    };

    let mut forks: Vec<usize> = (0..n)
        .filter(|&i| children[i].len() >= 2)
        .filter(|&i| grain_ns.is_none_or(|g| width(i) <= g))
        .collect();

    let classify = |i: usize| -> &'static str {
        if leaf_kids(i) >= BUSHY_LEAVES {
            "BUSHY"
        } else if children[i].len() <= 3 {
            "coarse"
        } else {
            "balanced"
        }
    };

    let total_forks = forks.len();
    let bushy_count = forks.iter().filter(|&&i| classify(i) == "BUSHY").count();
    writeln!(
        out,
        "memory density — {n} chunk(s), {total_forks} fork(s) (>=2 children){}",
        grain
            .as_deref()
            .map(|raw| format!(" of width <= {raw}"))
            .unwrap_or_default(),
    )
    .unwrap();
    writeln!(
        out,
        "  BUSHY = >= {BUSHY_LEAVES} direct leaf-children with no intermediate arc (expensive to expand → comb leaves into arcs); {bushy_count} found"
    )
    .unwrap();
    if forks.is_empty() {
        writeln!(out, "  (no forks at this zoom)").unwrap();
        return Ok(out);
    }

    forks.sort_by(|&a, &b| {
        leaf_kids(b)
            .cmp(&leaf_kids(a))
            .then(spans[b].1.cmp(&spans[a].1))
    });
    let render = |i: usize| -> String {
        format!(
            "{:8} {}  ({:x})  children={} leaf={} depth={} subtree={}",
            classify(i),
            format_time_range(spans[i].0, spans[i].1),
            spans[i].2,
            children[i].len(),
            leaf_kids(i),
            depth[i],
            subtree[i],
        )
    };

    writeln!(out, "\nBushiest forks (worst first):").unwrap();
    for &i in forks.iter().take(15) {
        writeln!(out, "  {}", render(i)).unwrap();
    }

    let newest_end = spans.iter().map(|(_, e, _)| *e).max().unwrap();
    let recent_cutoff = newest_end - parse_grain("2w").unwrap_or(0);
    let mut recent: Vec<usize> = forks
        .iter()
        .copied()
        .filter(|&i| spans[i].0 >= recent_cutoff)
        .collect();
    recent.sort_by(|&a, &b| spans[b].1.cmp(&spans[a].1));
    writeln!(out, "\nRecent edge (forks starting within 2w, newest first):").unwrap();
    if recent.is_empty() {
        writeln!(out, "  (none)").unwrap();
    } else {
        for &i in &recent {
            writeln!(out, "  {}", render(i)).unwrap();
        }
    }
    Ok(out)
}

fn memory_provenance(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id"])?;
    let raw = required_string(host, "id")?;
    let memory = host.facts(MEMORY_SCOPE_ID);
    let id =
        resolve_chunk_id(&memory, &raw).map_err(|e| format!("resolve chunk id `{raw}`: {e}"))?;
    let start =
        chunk_start_at(&memory, id).ok_or_else(|| format!("chunk {id:x} has no start_at"))?;
    let end = chunk_end_at(&memory, id).ok_or_else(|| format!("chunk {id:x} has no end_at"))?;
    let range = interval_lower(start)..=interval_upper(end);
    let mut out = format!(
        "chunk: {id:x}\nrange: {}\n",
        format_time_range(*range.start(), *range.end())
    );

    let cognition = host.facts(cognition_schema::DEFAULT_SCOPE_ID);
    let execs = find!(
        (result: Id, finished: IntervalValue),
        pattern!(&cognition, [{
            ?result @ metadata::tag: &triage_schema::KIND_EXEC_RESULT_ID,
            metadata::finished_at: ?finished,
        }])
    );
    append_events(&mut out, "cognition exec results", &range, execs);

    // A projection's own time takes precedence even if it falls outside the range.
    let archive = host.facts(ARCHIVE_SCOPE_ID);
    let mut times = BTreeMap::new();
    for (id, t) in find!(
        (projection: Id, time: IntervalValue),
        pattern!(&archive, [{
            ?projection @ metadata::tag: &source_projection::KIND,
            source_projection::source_timestamp: ?time,
        }])
    )
    .chain(find!(
        (projection: Id, time: IntervalValue),
        pattern!(&archive, [
            { ?projection @ metadata::tag: &source_projection::KIND,
              source_projection::projects_to: _?block },
            { _?block @ blockdag_schema::block::timestamp: ?time },
        ])
    )) {
        times.entry(id).or_insert(t);
    }
    append_events(&mut out, "archive projections", &range, times);
    Ok(out)
}

fn append_events(
    out: &mut String,
    label: &str,
    range: &std::ops::RangeInclusive<i128>,
    events: impl IntoIterator<Item = (Id, IntervalValue)>,
) {
    let mut rows: Vec<_> = events
        .into_iter()
        .map(|(id, t)| (interval_lower(t), id))
        .filter(|(t, _)| range.contains(t))
        .collect();
    rows.sort_unstable();
    writeln!(out, "\n{label} in range: {}", rows.len()).unwrap();
    for (t, id) in rows {
        writeln!(out, "  {id:x}  {}", fmt_tai_ns(t)).unwrap();
    }
}

use schemas::memory::comb::DEFAULT_COMB_SCOPE_ID as COMB;
const CONSOLIDATE: &str = "consolidate-edge";
const REPLAY: &str = "memory-replay";

fn cursor_persona(host: &Host) -> Result<String, String> {
    let persona = required_string(host, "persona")?;
    if persona.is_empty() {
        return Err("persona must be explicit and nonempty".into());
    }
    Ok(persona)
}

fn cursor(
    host: &Host,
    stream: &str,
    persona: &str,
) -> Result<comb_model::CursorResolution, String> {
    host.require_complete(MEMORY_SCOPE_ID)?;
    host.require_complete(COMB)?;
    comb_model::resolution(&host.facts(COMB), stream, persona)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| closed_cursor(stream, persona))
}

fn closed_cursor(stream: &str, persona: &str) -> String {
    if stream == CONSOLIDATE {
        format!(
            "no open consolidation edge for persona {persona}: use `memory consolidate start <ts>`"
        )
    } else {
        format!(
            "no active memory replay for persona {persona}: use `memory replay start <grain> [<from>]`"
        )
    }
}

fn advance(
    host: &Host,
    cursor: &comb_model::CursorResolution,
    stream: &str,
    persona: String,
    position: i128,
    grain: Option<String>,
) -> Result<(), String> {
    let (fragment, _) = comb_model::cursor_fragment(comb_model::CursorDraft {
        stream: stream.into(),
        persona,
        position: Some(point_interval(position)?),
        anchor: None,
        grain,
        predecessors: cursor.head_ids().into_iter().collect(),
        observed_at: BTreeSet::from([host.now_tai()?]),
    })
    .map_err(|e| e.to_string())?;
    host.stage_fragment(COMB, &fragment)
}

fn memory_consolidate(host: &Host) -> Result<String, String> {
    host.only_arguments(&["persona", "until", "summary"])?;
    let raw = required_string(host, "until")?;
    let until = parse_tai_timestamp(&raw)?;
    let persona = cursor_persona(host)?;
    let summary = required_string(host, "summary")?;
    if summary.is_empty() {
        return Err("consolidation summary must not be empty".into());
    }
    let cursor = cursor(host, CONSOLIDATE, &persona)?;
    let state = cursor.settled_state().map_err(|e| e.to_string())?;
    let start = state
        .position
        .ok_or_else(|| closed_cursor(CONSOLIDATE, &persona))?;
    let edge = interval_lower(start);
    if until <= edge {
        return Err(format!(
            "consolidate target {} is not after the open edge {}",
            fmt_tai_ns(until),
            fmt_tai_ns(edge)
        ));
    }
    // Like hosted create_chunk, persona selects a track, not a Relations author.
    let references = resolve_hard_references(&host.facts(MEMORY_SCOPE_ID), &summary)?;
    let (fragment, id) = build_text_chunk_fragment(
        summary,
        None,
        start,
        point_interval(until)?,
        &BTreeSet::new(),
        &references,
        None,
        None,
        &BTreeSet::from([host.now_tai()?]),
        None,
    )?;
    host.stage_fragment(MEMORY_SCOPE_ID, &fragment)?;
    advance(host, &cursor, CONSOLIDATE, persona, until, None)?;
    Ok(format!(
        "range: {}\nid: {id:x}\nedge → {raw}\n",
        format_time_range(edge, until)
    ))
}

fn memory_replay(host: &Host) -> Result<String, String> {
    host.only_arguments(&["persona", "count"])?;
    let persona = cursor_persona(host)?;
    let count = host.integer("count")?.unwrap_or(5);
    if count <= 0 {
        return Err("memory replay batch count must be greater than zero".into());
    }
    let cursor = cursor(host, REPLAY, &persona)?;
    let state = cursor.settled_state().map_err(|e| e.to_string())?;
    let (Some(position), Some(grain)) = (state.position, state.grain) else {
        return Err(closed_cursor(REPLAY, &persona));
    };
    let texts = host.texts();
    let grain: View<str> = texts
        .get(grain)
        .map_err(|e| format!("read memory replay grain: {e:?}"))?;
    let grain = grain.to_string();
    let width = parse_grain(&grain)?;
    let after = interval_lower(position);
    let memory = host.facts(MEMORY_SCOPE_ID);
    let fitting: Vec<_> = collect_chunk_spans(&memory)
        .into_iter()
        .filter(|(s, e, _)| e - s <= width)
        .collect();
    // Containment is evaluated before the cursor cut: an earlier arc can
    // still hide a later leaf. Equal-span siblings remain separate readings.
    let mut batch: Vec<_> = fitting
        .iter()
        .copied()
        .filter(|(s, e, id)| {
            *s > after
                && !fitting
                    .iter()
                    .any(|(a, b, other)| other != id && a <= s && b >= e && b - a > e - s)
        })
        .collect();
    batch.sort_by_key(|&(s, e, _)| (s, std::cmp::Reverse(e)));
    if batch.is_empty() {
        return Ok(format!(
            "memory replay complete at grain {grain}: nothing after the cursor.\n"
        ));
    }
    let last = batch[batch.len().min(count as usize) - 1].0;
    let take = batch.partition_point(|(s, _, _)| *s <= last);
    let mut out = String::new();
    for &(s, e, id) in &batch[..take] {
        writeln!(out, "── {} ({id:x})", format_time_range(s, e)).unwrap();
        if let Some(handle) = chunk_summary_handle(&memory, id) {
            let text: View<str> = texts.get(handle).map_err(|_| "read chunk summary")?;
            out.push_str(text.trim_end());
        }
        out.push_str("\n\n");
    }
    host.emit_before_commit(&out)?;
    let status = format!(
        "— batch: {take} chunk(s) at grain {grain}; {} remaining\n",
        batch.len() - take
    );
    advance(host, &cursor, REPLAY, persona, last, Some(grain))?;
    Ok(status)
}
