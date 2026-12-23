//! Pure-pile Comb cursor lifecycle tools (`memory_consolidate_start`,
//! `memory_consolidate_stop`, `memory_replay_start`, `memory_replay_stop`,
//! `archive_replay_start`, `archive_replay_stop`) as a native Rust guest.
//!
//! Leaves two-collection `memory_consolidate` (`MEMORY` + `COMB`),
//! `Out::emit`-before-advance `memory_replay` (per Pisib `24df685b`: a
//! response-budget or cancellation error during `Out::emit` must fail before
//! advancing the Comb cursor), and `blockdag`-coupled `archive_replay` on
//! built-in Rust.
//!
//! Scoped strictly to `COMB` (`DEFAULT_COMB_SCOPE_ID`), zero new `RustDepKit`
//! crates, zero `host_abi.rs` changes, and preserving exact hosted semantics:
//! - strict `OP_REQUIRE_COMPLETE` on `COMB` before reading/superseding any
//!   cursor head (matching `stored_facts_complete` in `load_comb`),
//! - open-world `(stream, persona)` cursor DAG resolution with fork detection
//!   and multi-head supersession on new cursor writes,
//! - exact TAI Gregorian `YYYY-MM-DDTHH:MM:SS` timestamp parsing with
//!   calendar leap-year validation and 1-ns inclusive-to-exclusive shift on
//!   `memory_replay_start` and `archive_replay_start`,
//! - exact `m`/`h`/`d`/`w` positive grain validation on `memory_replay_start`,
//! - idempotent zero-write no-op on `archive_replay_start`/`archive_replay_stop`
//!   when `CursorResolution::Unique(row)` already holds the exact target state.

use std::collections::BTreeSet;

use erlkonig_guest::Host;
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::macros::{entity, exists, find, id_hex, pattern};
use triblespace::prelude::{
    attributes,
    blobencodings::UTF8String,
    inlineencodings::{GenId, Handle, NsTAIInterval},
    ExclusiveId, Fragment, Inline, TryFromInline,
};

/// Minimal Comb cursor schema subset from `faculties/src/schemas/memory.rs`
/// (omitting `SuccinctBM25Blob` so `triblespace_search` stays out of `RustDepKit`).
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

type TextHandle = Inline<Handle<UTF8String>>;
type IntervalValue = Inline<NsTAIInterval>;

const CONSOLIDATE_STREAM: &str = "consolidate-edge";
const MEMORY_REPLAY_STREAM: &str = "memory-replay";
const ARCHIVE_REPLAY_STREAM: &str = "archive-replay";

const SECS_PER_DAY: i128 = 86_400;
const NANOS_PER_SECOND: i128 = 1_000_000_000;
const UNIX_DAYS_1900_01_01: i128 = -25_567;
const SIGN_BIT: u128 = 1u128 << 127;

erlkonig_guest::export_faculty! {
    "erlkonig_memory_consolidate_start" => memory_consolidate_start,
    "erlkonig_memory_consolidate_stop" => memory_consolidate_stop,
    "erlkonig_memory_replay_start" => memory_replay_start,
    "erlkonig_memory_replay_stop" => memory_replay_stop,
    "erlkonig_archive_replay_start" => archive_replay_start,
    "erlkonig_archive_replay_stop" => archive_replay_stop,
}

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

fn point_from_interval(interval: IntervalValue) -> Result<IntervalValue, String> {
    let (lower, _) = <(i128, i128)>::try_from_inline(&interval)
        .map_err(|e| format!("invalid host clock interval: {e:?}"))?;
    Ok(tai_point(lower))
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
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

/// Parse Gregorian TAI timestamp `YYYY-MM-DDTHH:MM:SS` into TAI nanoseconds
/// since 1900-01-01T00:00:00 TAI, matching `Epoch::maybe_from_gregorian_tai`.
fn parse_tai_timestamp_ns(s: &str) -> Result<i128, String> {
    let parts: Vec<&str> = s.split('T').collect();
    if parts.len() != 2 {
        return Err(format!("invalid timestamp: {s}"));
    }
    let date_parts: Vec<&str> = parts[0].split('-').collect();
    let time_parts: Vec<&str> = parts[1].split(':').collect();
    if date_parts.len() != 3 || time_parts.len() != 3 {
        return Err(format!("invalid timestamp: {s}"));
    }
    let y: i32 = date_parts[0]
        .parse()
        .map_err(|e| format!("invalid timestamp {s}: year: {e}"))?;
    let m: u8 = date_parts[1]
        .parse()
        .map_err(|e| format!("invalid timestamp {s}: month: {e}"))?;
    let d: u8 = date_parts[2]
        .parse()
        .map_err(|e| format!("invalid timestamp {s}: day: {e}"))?;
    let hh: u8 = time_parts[0]
        .parse()
        .map_err(|e| format!("invalid timestamp {s}: hour: {e}"))?;
    let mm: u8 = time_parts[1]
        .parse()
        .map_err(|e| format!("invalid timestamp {s}: minute: {e}"))?;
    let ss: u8 = time_parts[2]
        .parse()
        .map_err(|e| format!("invalid timestamp {s}: second: {e}"))?;
    if !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) || hh > 23 || mm > 59 || ss > 59
    {
        return Err(format!("invalid Gregorian TAI timestamp: {s}"));
    }
    let days_since_1900 = days_from_civil_unix(y, m, d) - UNIX_DAYS_1900_01_01;
    let total_secs = days_since_1900 * SECS_PER_DAY
        + i128::from(hh) * 3_600
        + i128::from(mm) * 60
        + i128::from(ss);
    Ok(total_secs * NANOS_PER_SECOND)
}

fn epoch_1970_tai_ns() -> i128 {
    // 1970-01-01T00:00:00 TAI = 25_567 days after 1900-01-01T00:00:00 TAI.
    (-UNIX_DAYS_1900_01_01) * SECS_PER_DAY * NANOS_PER_SECOND
}

fn parse_grain(s: &str) -> Result<i128, String> {
    let split = s
        .char_indices()
        .next_back()
        .map(|(index, _)| index)
        .ok_or_else(|| "grain must be a positive duration like 2h".to_owned())?;
    let (num, unit) = s.split_at(split);
    let n: i128 = num.parse().map_err(|e| format!("invalid grain: {s}: {e}"))?;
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

fn validate_label(field: &str, value: &str) -> Result<(), String> {
    if value.is_empty() || value.trim() != value {
        return Err(format!(
            "{field} must be non-empty and have no surrounding whitespace"
        ));
    }
    if value.as_bytes().contains(&0) {
        return Err(format!("{field} contains a NUL byte"));
    }
    Ok(())
}

fn check_point(field: &str, value: IntervalValue) -> Result<(), String> {
    let (lower, upper): (i128, i128) = value
        .try_from_inline()
        .map_err(|error| format!("decode {field}: {error:?}"))?;
    if lower != upper {
        return Err(format!("{field} must be a point interval"));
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
    let resolution = match heads.as_slice() {
        [] => {
            return Err(format!(
                "Comb cursor track ({stream}, {persona}) has no typed live head"
            ));
        }
        [row] => CursorResolution::Unique(row.clone()),
        rows if rows.iter().all(|row| row.state == rows[0].state) => {
            CursorResolution::Agreed(heads)
        }
        _ => CursorResolution::Forked(heads),
    };
    Ok(Some(resolution))
}

fn build_cursor_fragment(
    stream: &str,
    persona: &str,
    position: Option<IntervalValue>,
    anchor: Option<Id>,
    grain: Option<&str>,
    predecessors: &BTreeSet<Id>,
    observed_at: Option<IntervalValue>,
) -> Result<Fragment, String> {
    validate_label("cursor stream", stream)?;
    validate_label("cursor persona", persona)?;
    if let Some(pos) = position {
        check_point("cursor position", pos)?;
    } else if grain.is_some() || anchor.is_some() {
        return Err("a stopped cursor cannot retain a grain or anchor".to_owned());
    }
    if let Some(g) = grain {
        validate_label("cursor grain", g)?;
    }
    if let Some(at) = observed_at {
        check_point("cursor observation time", at)?;
    }
    let mut fragment = Fragment::empty();
    let grain_handle = grain.map(|g| fragment.put::<UTF8String, _>(g.to_owned()));
    let core = entity! {
        metadata::tag: &kind_comb_cursor,
        cursor_stream: stream,
        cursor_persona: persona,
        cursor_position?: position.as_ref(),
        cursor_anchor?: anchor.as_ref(),
        cursor_grain?: grain_handle.as_ref(),
        metadata::supersedes*: predecessors.iter(),
    };
    let id = core
        .root()
        .ok_or_else(|| "comb cursor fragment has no unique intrinsic root".to_owned())?;
    fragment += core;
    if let Some(at) = observed_at {
        fragment += entity! { ExclusiveId::force_ref(&id) @ metadata::created_at: at };
    }
    Ok(fragment)
}

fn memory_set_cursor(
    host: &Host,
    stream: &str,
    persona: &str,
    position: Option<IntervalValue>,
    grain: Option<&str>,
) -> Result<(), String> {
    if persona.is_empty() {
        return Err("persona must be explicit and nonempty".to_owned());
    }
    host.require_complete(COMB_SCOPE_ID)?;
    let observed_at = point_from_interval(host.now_tai()?)?;
    let comb = host.facts(COMB_SCOPE_ID);
    let predecessors: BTreeSet<Id> = resolve_cursor(&comb, stream, persona)?
        .map(|resolution| resolution.head_ids())
        .unwrap_or_default()
        .into_iter()
        .collect();
    let fragment = build_cursor_fragment(
        stream,
        persona,
        position,
        None,
        grain,
        &predecessors,
        Some(observed_at),
    )?;
    host.stage_fragment(COMB_SCOPE_ID, &fragment)
}

fn archive_set_cursor(
    host: &Host,
    persona: &str,
    position: Option<IntervalValue>,
) -> Result<(), String> {
    if persona.trim().is_empty() {
        return Err("archive replay requires a nonempty explicit persona".to_owned());
    }
    host.require_complete(COMB_SCOPE_ID)?;
    let comb = host.facts(COMB_SCOPE_ID);
    let target_state = CursorState {
        position,
        anchor: None,
        grain: None,
    };
    let predecessors: BTreeSet<Id> = match resolve_cursor(&comb, ARCHIVE_REPLAY_STREAM, persona)? {
        None => BTreeSet::new(),
        Some(CursorResolution::Unique(ref row)) if row.state == target_state => return Ok(()),
        Some(ref resolution) => resolution.head_ids().into_iter().collect(),
    };
    let fragment = build_cursor_fragment(
        ARCHIVE_REPLAY_STREAM,
        persona,
        position,
        None,
        None,
        &predecessors,
        None,
    )?;
    host.stage_fragment(COMB_SCOPE_ID, &fragment)
}

fn memory_consolidate_start(host: &Host) -> Result<String, String> {
    host.only_arguments(&["persona", "timestamp"])?;
    let persona = host
        .string("persona")?
        .ok_or_else(|| "missing required argument \"persona\"".to_owned())?;
    let timestamp = host
        .string("timestamp")?
        .ok_or_else(|| "missing required argument \"timestamp\"".to_owned())?;
    let edge = tai_point(parse_tai_timestamp_ns(&timestamp)?);
    memory_set_cursor(host, CONSOLIDATE_STREAM, &persona, Some(edge), None)?;
    Ok(format!(
        "consolidation edge set to {timestamp} (persona {persona})\n"
    ))
}

fn memory_consolidate_stop(host: &Host) -> Result<String, String> {
    host.only_arguments(&["persona"])?;
    let persona = host
        .string("persona")?
        .ok_or_else(|| "missing required argument \"persona\"".to_owned())?;
    memory_set_cursor(host, CONSOLIDATE_STREAM, &persona, None, None)?;
    Ok(format!("consolidation stopped (persona {persona})\n"))
}

fn memory_replay_start(host: &Host) -> Result<String, String> {
    host.only_arguments(&["persona", "grain", "from"])?;
    let persona = host
        .string("persona")?
        .ok_or_else(|| "missing required argument \"persona\"".to_owned())?;
    let grain = host
        .string("grain")?
        .ok_or_else(|| "missing required argument \"grain\"".to_owned())?;
    let from_raw = host.string("from")?;
    parse_grain(&grain)?;
    let from_ns = match from_raw.as_deref() {
        Some(raw) => parse_tai_timestamp_ns(raw)?,
        None => epoch_1970_tai_ns(),
    };
    let position = tai_point(from_ns - 1);
    memory_set_cursor(
        host,
        MEMORY_REPLAY_STREAM,
        &persona,
        Some(position),
        Some(&grain),
    )?;
    Ok(format!(
        "memory replay started at grain {grain} (persona {persona})\n"
    ))
}

fn memory_replay_stop(host: &Host) -> Result<String, String> {
    host.only_arguments(&["persona"])?;
    let persona = host
        .string("persona")?
        .ok_or_else(|| "missing required argument \"persona\"".to_owned())?;
    memory_set_cursor(host, MEMORY_REPLAY_STREAM, &persona, None, None)?;
    Ok(format!("memory replay stopped (persona {persona})\n"))
}

fn archive_replay_start(host: &Host) -> Result<String, String> {
    host.only_arguments(&["persona", "from"])?;
    let persona = host
        .string("persona")?
        .ok_or_else(|| "missing required argument \"persona\"".to_owned())?;
    let from = host
        .string("from")?
        .ok_or_else(|| "missing required argument \"from\"".to_owned())?;
    let from_ns = parse_tai_timestamp_ns(&from)?;
    let position = tai_point(from_ns - 1);
    archive_set_cursor(host, &persona, Some(position))?;
    Ok(format!("replay started at {from} (persona {persona})\n"))
}

fn archive_replay_stop(host: &Host) -> Result<String, String> {
    host.only_arguments(&["persona"])?;
    let persona = host
        .string("persona")?
        .ok_or_else(|| "missing required argument \"persona\"".to_owned())?;
    archive_set_cursor(host, &persona, None)?;
    Ok(format!("replay stopped (persona {persona})\n"))
}
