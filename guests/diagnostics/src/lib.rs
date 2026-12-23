//! Pure-pile Diagnostics read tools (`diagnostics_loops`,
//! `diagnostics_timeline`, `diagnostics_turn`, `diagnostics_chunk`) as a
//! native Rust guest.
//!
//! Leaves `diagnostics_scan` (reads `SecretsSnapshot` and `pile_path`) and
//! `diagnostics_cover` / `diagnostics_context` (call `snapshot.profiles()` ->
//! `profiles::validate_current_secret_references` against `SECRETS`) on
//! built-in Rust.
//!
//! Compiles `faculties/src/schemas/cognition.rs` and `faculties/src/schemas/triage.rs`
//! directly via `#[path]` (plus the minimal `memory_schema::ctx` subset without
//! `triblespace_search::succinct::SuccinctBM25Blob`, zero new `RustDepKit` crates)
//! and enforces strict per-tool read scoping: `diagnostics_loops`, `diagnostics_timeline`,
//! and `diagnostics_turn` touch only `COGNITION`, while `diagnostics_chunk` touches
//! only `MEMORY` — zero `Secrets`, `Profiles`, `Relations`, or `Message`
//! access. Preserves exact open-world projections, competing-attempt fork and
//! mixed-numbering exclusion, non-fatal missing-blob absence vs loud
//! corrupt-UTF8 failure on Cognition projections via `OP_TRY_GET_BLOB`, strict
//! blob reads on context JSON and Memory chunks, O(log N) chunk-ID + alias
//! prefix lookup via `HostFacts::domain_in_range`, pure-Rust strict JSON
//! `Vec<ChatMessage>` parsing (rejecting duplicate `role`/`content` fields),
//! and byte-for-byte presentation parity with hosted
//! `faculties::diagnostics::mcp::Diagnostics`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anybytes::{Bytes, View};
use erlkonig_guest::{Host, HostFacts, HostTexts};
use triblespace::core::id::{Id, RawId};
use triblespace::core::inline::Encodes;
use triblespace::core::metadata;
use triblespace::core::query::{temp, TriblePattern};
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{find, id_hex, pattern};
use triblespace::prelude::{
    and, attributes,
    blobencodings::{RawBytes, UTF8String},
    inlineencodings::{GenId, Handle, NsTAIInterval, U256BE},
    Inline,
};

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/cognition.rs"]
mod cognition_schema;

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/triage.rs"]
mod triage_schema;

/// Minimal Memory schema subset without `triblespace_search::succinct::SuccinctBM25Blob`,
/// mirroring the exact published attribute identities from `faculties/src/schemas/memory.rs`.
mod memory_schema {
    use super::*;

    pub const DEFAULT_SCOPE_ID: Id = id_hex!("E2C3B4C4BE14218DE4B3EAC63EC1DEB5");
    pub const KIND_CHUNK_ID: Id = id_hex!("40E6004417F9B767AFF1F138DE3D3AAC");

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

use cognition_schema::DEFAULT_SCOPE_ID as COGNITION_SCOPE_ID;
use memory_schema::{ctx, DEFAULT_SCOPE_ID as MEMORY_SCOPE_ID, KIND_CHUNK_ID};
use triage_schema::{
    cog, exec, model_chat, reason, KIND_EXEC_IN_PROGRESS_ID, KIND_EXEC_REQUEST_ID,
    KIND_EXEC_RESULT_ID, KIND_MODEL_REQUEST_ID, KIND_MODEL_RESULT_ID, KIND_REASON_EVENT_ID,
};

type TextHandle = Inline<Handle<UTF8String>>;
type RawHandle = Inline<Handle<RawBytes>>;
type Interval = Inline<NsTAIInterval>;

const NANOS_PER_SECOND: i128 = 1_000_000_000;
const SECS_PER_DAY: i128 = 86_400;
const UNIX_DAYS_1900_01_01: i128 = -25_567;

/// IERS TAI - UTC leap-second table (1972-01-01..2017-01-01), matching
/// `hifitime` 4.3.3 `Epoch::to_gregorian_utc`.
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
    "erlkonig_diagnostics_loops" => diagnostics_loops,
    "erlkonig_diagnostics_timeline" => diagnostics_timeline,
    "erlkonig_diagnostics_turn" => diagnostics_turn,
    "erlkonig_diagnostics_chunk" => diagnostics_chunk,
}

// ---------------------------------------------------------------------------
// Helpers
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

fn require_role(host: &Host, role: Id, label: &str) -> Result<(), String> {
    if !host.role_present(role)? {
        return Err(format!("workspace collection role {label} is unconfigured"));
    }
    Ok(())
}

fn interval_key(interval: Interval) -> Result<i128, String> {
    let (lower, _): (i128, i128) = interval
        .try_from_inline()
        .map_err(|e| format!("decode NsTAIInterval: {e:?}"))?;
    Ok(lower)
}

fn now_key(host: &Host) -> Result<i128, String> {
    interval_key(host.now_tai()?)
}

/// A value wider than `u64` reads as absent rather than wrapping or failing.
fn u256be_to_u64(value: Inline<U256BE>) -> Option<u64> {
    let bytes = value.raw;
    if bytes[..24].iter().any(|byte| *byte != 0) {
        return None;
    }
    let mut lower = [0; 8];
    lower.copy_from_slice(&bytes[24..]);
    Some(u64::from_be_bytes(lower))
}

fn optional_u64(values: impl Iterator<Item = Inline<U256BE>>) -> Option<u64> {
    values.min().and_then(u256be_to_u64)
}

/// A missing blob reads as absent (`Ok(None)`); a resident blob that fails
/// UTF-8 decoding is damage and fails loudly.
fn read_text(texts: &HostTexts<'_>, handle: TextHandle) -> Result<Option<String>, String> {
    let Some(raw) = texts
        .try_get_raw(handle.raw)
        .map_err(|e| format!("read UTF8String {}: {e}", hex_encode(&handle.raw)))?
    else {
        return Ok(None);
    };
    let text = std::str::from_utf8(raw.as_ref())
        .map_err(|e| format!("read UTF8String {}: {e}", hex_encode(&handle.raw)))?;
    Ok(Some(text.to_owned()))
}

/// Strict UTF-8 blob read (missing or corrupt fails loudly), matching
/// `diagnostics::operations::read_text` and `memory::read_text`.
fn read_text_required(texts: &HostTexts<'_>, handle: TextHandle) -> Result<String, String> {
    let view: View<str> = texts
        .get(handle)
        .map_err(|e| format!("read UTF8String {}: {e}", hex_encode(&handle.raw)))?;
    Ok(view.to_string())
}

/// Strict raw bytes blob read (missing fails loudly), matching
/// `memory::read_image`.
fn read_raw_required(texts: &HostTexts<'_>, handle: RawHandle) -> Result<Bytes, String> {
    texts
        .get::<Bytes, RawBytes>(handle)
        .map_err(|e| format!("read RawBytes {}: {e}", hex_encode(&handle.raw)))
}

fn one_text(
    texts: &HostTexts<'_>,
    values: impl Iterator<Item = TextHandle>,
) -> Result<Option<String>, String> {
    match values.min() {
        Some(handle) => read_text(texts, handle),
        None => Ok(None),
    }
}

fn tagged_entities<P: TriblePattern>(space: &P, kind: Id) -> BTreeSet<Id> {
    find!(id: Id, pattern!(space, [{ ?id @ metadata::tag: kind }])).collect()
}

fn days_from_civil(year: i32, month: u8, day: u8) -> i128 {
    let y = i128::from(year) - i128::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i128::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i128::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn days_since_1900(year: i32, month: u8, day: u8) -> i128 {
    days_from_civil(year, month, day) - UNIX_DAYS_1900_01_01
}

fn civil_from_unix_days(unix_days: i128) -> (i32, u8, u8) {
    let z = unix_days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i128::from(m <= 2);
    (year as i32, m as u8, d as u8)
}

/// Match `diagnostics::operations::format_tai_ns` (`Epoch::to_gregorian_utc`,
/// no trailing `Z`).
fn format_tai_ns(ns: i128) -> String {
    let tai_ns = ns.clamp(i64::MIN as i128, i64::MAX as i128);
    let mut offset = 0i128;
    let mut on_leap_second = false;
    for &(ly, lm, ld, secs) in LEAP_SECONDS {
        let transition_tai_ns =
            (days_since_1900(ly, lm, ld) * SECS_PER_DAY + secs) * NANOS_PER_SECOND;
        if tai_ns >= transition_tai_ns {
            offset = secs;
            on_leap_second = false;
        } else {
            if secs > 10 && tai_ns >= transition_tai_ns - NANOS_PER_SECOND {
                on_leap_second = true;
            }
            break;
        }
    }
    let adjusted_tai_ns = if on_leap_second {
        tai_ns - NANOS_PER_SECOND
    } else {
        tai_ns
    };
    let utc_secs_1900 = (adjusted_tai_ns - offset * NANOS_PER_SECOND).div_euclid(NANOS_PER_SECOND);
    let unix_secs = utc_secs_1900 + UNIX_DAYS_1900_01_01 * SECS_PER_DAY;
    let unix_days = unix_secs.div_euclid(SECS_PER_DAY);
    let rem = unix_secs.rem_euclid(SECS_PER_DAY) as u32;
    let (year, month, day) = civil_from_unix_days(unix_days);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = (rem % 60) + u32::from(on_leap_second);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}")
}

fn format_duration_ns(ns: i128) -> String {
    let ns = ns.max(0);
    let milliseconds = ns / 1_000_000;
    if milliseconds < 1_000 {
        format!("{milliseconds}ms")
    } else if milliseconds < 60_000 {
        format!("{:.2}s", milliseconds as f64 / 1_000.0)
    } else {
        format!("{:.1}m", milliseconds as f64 / 60_000.0)
    }
}

fn format_age(now: i128, past: i128) -> String {
    let seconds = (now.saturating_sub(past) / 1_000_000_000).max(0) as i64;
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h", seconds / 3_600)
    } else {
        format!("{}d", seconds / 86_400)
    }
}

fn format_exit_code(code: Option<u64>) -> String {
    code.map(|c| c.to_string())
        .unwrap_or_else(|| "-".to_owned())
}

fn truncate_single_line(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(max + 3);
    for ch in text.chars() {
        if out.chars().count() >= max {
            out.push_str("...");
            break;
        }
        out.push(if ch == '\n' || ch == '\r' { ' ' } else { ch });
    }
    out
}

fn first_line(text: &str) -> String {
    text.lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(text)
        .trim()
        .to_owned()
}

// ---------------------------------------------------------------------------
// Cognition projections (Exec, ModelChat, Reason)
// ---------------------------------------------------------------------------

struct ExecRequestRow {
    id: Id,
    command: String,
    requested_at: i128,
}

struct ExecInProgressRow {
    about_request: Id,
    attempt: Option<u64>,
}

struct ExecResultRow {
    id: Id,
    about_request: Id,
    attempt: Option<u64>,
    finished_at: i128,
    exit_code: Option<u64>,
    stdout_text: Option<String>,
    stderr_text: Option<String>,
    error: Option<String>,
    about_thought: Option<Id>,
}

#[derive(Default)]
struct ExecState {
    requests: BTreeMap<Id, ExecRequestRow>,
    in_progress: Vec<ExecInProgressRow>,
    results: Vec<ExecResultRow>,
}

fn collect_exec_state<P: TriblePattern>(
    texts: &HostTexts<'_>,
    space: &P,
) -> Result<ExecState, String> {
    let mut state = ExecState::default();
    for id in tagged_entities(space, KIND_EXEC_REQUEST_ID) {
        let Some((command, requested_at)) = find!(
            (command: TextHandle, requested_at: Interval),
            pattern!(space, [{ id @
                exec::command_text: ?command,
                metadata::created_at: ?requested_at,
            }])
        )
        .min() else {
            continue;
        };
        let Some(command) = read_text(texts, command)? else {
            continue;
        };
        state.requests.insert(
            id,
            ExecRequestRow {
                id,
                command,
                requested_at: interval_key(requested_at)?,
            },
        );
    }
    for id in tagged_entities(space, KIND_EXEC_IN_PROGRESS_ID) {
        let Some((about_request, _started_at)) = find!(
            (about_request: Id, started_at: Interval),
            pattern!(space, [{ id @
                exec::about_request: ?about_request,
                metadata::started_at: ?started_at,
            }])
        )
        .min() else {
            continue;
        };
        state.in_progress.push(ExecInProgressRow {
            about_request,
            attempt: optional_u64(
                find!(value: Inline<U256BE>, pattern!(space, [{ id @ exec::attempt: ?value }])),
            ),
        });
    }
    for id in tagged_entities(space, KIND_EXEC_RESULT_ID) {
        let Some((about_request, finished_at)) = find!(
            (about_request: Id, finished_at: Interval),
            pattern!(space, [{ id @
                exec::about_request: ?about_request,
                metadata::finished_at: ?finished_at,
            }])
        )
        .min() else {
            continue;
        };
        let stdout_text = one_text(
            texts,
            find!(value: TextHandle, pattern!(space, [{ id @ exec::stdout_text: ?value }])),
        )?;
        state.results.push(ExecResultRow {
            id,
            about_request,
            attempt: optional_u64(
                find!(value: Inline<U256BE>, pattern!(space, [{ id @ exec::attempt: ?value }])),
            ),
            finished_at: interval_key(finished_at)?,
            exit_code: optional_u64(
                find!(value: Inline<U256BE>, pattern!(space, [{ id @ exec::exit_code: ?value }])),
            ),
            stdout_text,
            stderr_text: one_text(
                texts,
                find!(value: TextHandle, pattern!(space, [{ id @ exec::stderr_text: ?value }])),
            )?,
            error: one_text(
                texts,
                find!(value: TextHandle, pattern!(space, [{ id @ exec::error: ?value }])),
            )?,
            about_thought: find!(
                value: Id,
                pattern!(space, [{ id @ exec::about_thought: ?value }])
            )
            .min(),
        });
    }
    Ok(state)
}

struct ModelRequestRow {
    id: Id,
    requested_at: i128,
    about_thought: Option<Id>,
}

struct ModelResultRow {
    id: Id,
    about_request: Id,
    finished_at: i128,
    error: Option<String>,
    output_text: Option<String>,
    reasoning_text: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
}

#[derive(Default)]
struct ModelChatState {
    requests: BTreeMap<Id, ModelRequestRow>,
    results: Vec<ModelResultRow>,
}

fn collect_model_chat_state<P: TriblePattern>(
    texts: &HostTexts<'_>,
    space: &P,
) -> Result<ModelChatState, String> {
    let mut state = ModelChatState::default();
    for id in tagged_entities(space, KIND_MODEL_REQUEST_ID) {
        let Some(requested_at) = find!(
            value: Interval,
            pattern!(space, [{ id @ metadata::created_at: ?value }])
        )
        .min() else {
            continue;
        };
        state.requests.insert(
            id,
            ModelRequestRow {
                id,
                requested_at: interval_key(requested_at)?,
                about_thought: find!(
                    value: Id,
                    pattern!(space, [{ id @ model_chat::about_thought: ?value }])
                )
                .min(),
            },
        );
    }
    for id in tagged_entities(space, KIND_MODEL_RESULT_ID) {
        let Some((about_request, finished_at)) = find!(
            (about_request: Id, finished_at: Interval),
            pattern!(space, [{ id @
                model_chat::about_request: ?about_request,
                metadata::finished_at: ?finished_at,
            }])
        )
        .min() else {
            continue;
        };
        let error = one_text(
            texts,
            find!(value: TextHandle, pattern!(space, [{ id @ model_chat::error: ?value }])),
        )?;
        let output_text = one_text(
            texts,
            find!(value: TextHandle, pattern!(space, [{ id @ model_chat::output_text: ?value }])),
        )?;
        let reasoning_text = one_text(
            texts,
            find!(value: TextHandle, pattern!(space, [{ id @ model_chat::reasoning_text: ?value }])),
        )?;
        let token = |attribute: &triblespace::core::attribute::Attribute<U256BE>| {
            optional_u64(
                find!(value: Inline<U256BE>, pattern!(space, [{ id @ attribute: ?value }])),
            )
        };
        state.results.push(ModelResultRow {
            id,
            about_request,
            finished_at: interval_key(finished_at)?,
            error,
            output_text,
            reasoning_text,
            input_tokens: token(&model_chat::input_tokens),
            output_tokens: token(&model_chat::output_tokens),
            cache_creation_input_tokens: token(&model_chat::cache_creation_input_tokens),
            cache_read_input_tokens: token(&model_chat::cache_read_input_tokens),
        });
    }
    Ok(state)
}

struct ReasonEventRow {
    id: Id,
    created_at: Option<i128>,
    text: Option<String>,
    about_turn: Option<Id>,
    command_text: Option<String>,
}

fn collect_reason_state<P: TriblePattern>(
    texts: &HostTexts<'_>,
    space: &P,
) -> Result<Vec<ReasonEventRow>, String> {
    let mut rows = Vec::new();
    for id in tagged_entities(space, KIND_REASON_EVENT_ID) {
        let created_at = find!(
            value: Interval,
            pattern!(space, [{ id @ metadata::created_at: ?value }])
        )
        .min()
        .map(interval_key)
        .transpose()?;
        rows.push(ReasonEventRow {
            id,
            created_at,
            text: one_text(
                texts,
                find!(value: TextHandle, pattern!(space, [{ id @ reason::text: ?value }])),
            )?,
            about_turn: find!(value: Id, pattern!(space, [{ id @ reason::about_turn: ?value }]))
                .min(),
            command_text: one_text(
                texts,
                find!(value: TextHandle, pattern!(space, [{ id @ reason::command_text: ?value }])),
            )?,
        });
    }
    rows.sort_by_key(|row| (row.created_at.unwrap_or(i128::MIN), row.id));
    rows.reverse();
    Ok(rows)
}

// ---------------------------------------------------------------------------
// Loop report & timeline assembly
// ---------------------------------------------------------------------------

struct ExecAttempt {
    request_id: Id,
    result_id: Id,
    finished_at: i128,
    command: String,
    exit_code: Option<u64>,
    fingerprint: String,
}

struct PatternSummary {
    command: String,
    exit_code: Option<u64>,
    fingerprint: String,
    count: usize,
    latest: i128,
}

struct LoopReport {
    recent: Vec<ExecAttempt>,
    top_patterns: Vec<PatternSummary>,
    contiguous_head: Option<PatternSummary>,
}

fn collect_exec_attempts(state: &ExecState, recent: usize) -> Vec<ExecAttempt> {
    let mut numbering = BTreeMap::<Id, (bool, bool)>::new();
    for (request, attempt) in state
        .in_progress
        .iter()
        .map(|row| (row.about_request, row.attempt))
        .chain(
            state
                .results
                .iter()
                .map(|row| (row.about_request, row.attempt)),
        )
    {
        if !state.requests.contains_key(&request) {
            continue;
        }
        let flags = numbering.entry(request).or_default();
        if attempt.is_some() {
            flags.1 = true;
        } else {
            flags.0 = true;
        }
    }
    let invalid_requests: BTreeSet<_> = numbering
        .into_iter()
        .filter_map(|(request, (unnumbered, numbered))| (unnumbered && numbered).then_some(request))
        .collect();

    let mut by_attempt = BTreeMap::<(Id, Option<u64>), Vec<&ExecResultRow>>::new();
    let mut start_counts = BTreeMap::<(Id, Option<u64>), usize>::new();
    for start in &state.in_progress {
        *start_counts
            .entry((start.about_request, start.attempt))
            .or_default() += 1;
    }
    for result in &state.results {
        by_attempt
            .entry((result.about_request, result.attempt))
            .or_default()
            .push(result);
    }
    let mut rows = Vec::new();
    for ((request_id, attempt), results) in by_attempt {
        if invalid_requests.contains(&request_id) {
            continue;
        }
        let [result] = results.as_slice() else {
            continue;
        };
        if start_counts
            .get(&(request_id, attempt))
            .copied()
            .unwrap_or(0)
            > 1
        {
            continue;
        }
        let Some(request) = state.requests.get(&request_id) else {
            continue;
        };
        let fingerprint = result
            .error
            .as_deref()
            .map(first_line)
            .or_else(|| result.stderr_text.as_deref().map(first_line))
            .unwrap_or_else(|| {
                if result.exit_code == Some(0) {
                    "<ok>".to_owned()
                } else {
                    "<no stderr text>".to_owned()
                }
            });
        rows.push(ExecAttempt {
            request_id: request.id,
            result_id: result.id,
            finished_at: result.finished_at,
            command: request.command.clone(),
            exit_code: result.exit_code,
            fingerprint,
        });
    }
    rows.sort_by_key(|row| (row.finished_at, row.result_id));
    rows.reverse();
    rows.truncate(recent);
    rows
}

fn build_loop_report(state: &ExecState, recent: usize, min_repeat: usize) -> LoopReport {
    let recent_rows = collect_exec_attempts(state, recent);
    let mut patterns: BTreeMap<(String, Option<u64>, String), PatternSummary> = BTreeMap::new();
    for row in &recent_rows {
        let entry = patterns
            .entry((row.command.clone(), row.exit_code, row.fingerprint.clone()))
            .or_insert_with(|| PatternSummary {
                command: row.command.clone(),
                exit_code: row.exit_code,
                fingerprint: row.fingerprint.clone(),
                count: 0,
                latest: row.finished_at,
            });
        entry.count += 1;
        entry.latest = entry.latest.max(row.finished_at);
    }
    let mut top_patterns: Vec<_> = patterns.into_values().collect();
    top_patterns.sort_by_key(|pattern| (pattern.count, pattern.latest));
    top_patterns.reverse();
    let contiguous_head = recent_rows.first().and_then(|head| {
        let count = recent_rows
            .iter()
            .take_while(|row| {
                row.command == head.command
                    && row.exit_code == head.exit_code
                    && row.fingerprint == head.fingerprint
            })
            .count();
        (count >= min_repeat).then_some(PatternSummary {
            command: head.command.clone(),
            exit_code: head.exit_code,
            fingerprint: head.fingerprint.clone(),
            count,
            latest: head.finished_at,
        })
    });
    LoopReport {
        recent: recent_rows,
        top_patterns,
        contiguous_head,
    }
}

struct TimelineRow {
    at: i128,
    source: &'static str,
    detail: String,
}

fn build_timeline_rows(
    exec_state: &ExecState,
    model_state: &ModelChatState,
    reason_rows: &[ReasonEventRow],
    recent: usize,
) -> Vec<TimelineRow> {
    let mut rows = Vec::new();
    for request in exec_state.requests.values() {
        rows.push(TimelineRow {
            at: request.requested_at,
            source: "exec",
            detail: format!(
                "[{:x}] {}",
                request.id,
                truncate_single_line(&request.command, 120)
            ),
        });
    }
    for result in &exec_state.results {
        let command = exec_state
            .requests
            .get(&result.about_request)
            .map(|request| request.command.as_str())
            .unwrap_or("<missing request>");
        let status = result
            .error
            .as_deref()
            .map(|error| format!("error {}", truncate_single_line(error, 72)))
            .or_else(|| {
                result.stderr_text.as_deref().map(|stderr| {
                    format!(
                        "exit {} stderr {}",
                        format_exit_code(result.exit_code),
                        truncate_single_line(&first_line(stderr), 72)
                    )
                })
            })
            .unwrap_or_else(|| format!("exit {}", format_exit_code(result.exit_code)));
        rows.push(TimelineRow {
            at: result.finished_at,
            source: "exec-result",
            detail: format!(
                "[{:x}:{:x}] {} | {status}",
                result.about_request,
                result.id,
                truncate_single_line(command, 100)
            ),
        });
    }
    for request in model_state.requests.values() {
        rows.push(TimelineRow {
            at: request.requested_at,
            source: "model",
            detail: format!("[{:x}] request", request.id),
        });
    }
    for result in &model_state.results {
        if let Some(error) = &result.error {
            rows.push(TimelineRow {
                at: result.finished_at,
                source: "model-error",
                detail: format!("[{:x}] {}", result.id, truncate_single_line(error, 130)),
            });
        }
    }
    for row in reason_rows {
        let mut detail = format!("[{:x}] ", row.id);
        if let Some(turn) = row.about_turn {
            let _ = write!(detail, "[turn {turn:x}] ");
        }
        detail.push_str(&truncate_single_line(
            row.text.as_deref().unwrap_or("<missing>"),
            120,
        ));
        if let Some(command) = &row.command_text {
            detail.push_str(" | ");
            detail.push_str(&truncate_single_line(command, 96));
        }
        rows.push(TimelineRow {
            at: row.created_at.unwrap_or(i128::MIN),
            source: "reason",
            detail,
        });
    }
    rows.sort_by_key(|row| row.at);
    rows.reverse();
    rows.truncate(recent);
    rows
}

// ---------------------------------------------------------------------------
// Exported MCP tools
// ---------------------------------------------------------------------------

fn non_negative_usize(host: &Host, name: &str, default: usize) -> Result<usize, String> {
    let raw = host.integer(name)?.unwrap_or(default as i64);
    if raw < 0 {
        return Err(format!("{name} must be non-negative"));
    }
    Ok(raw as usize)
}

fn diagnostics_loops(host: &Host) -> Result<String, String> {
    host.only_arguments(&["recent", "min_repeat"])?;
    let recent = non_negative_usize(host, "recent", 40)?;
    let min_repeat = non_negative_usize(host, "min_repeat", 3)?;

    require_role(host, COGNITION_SCOPE_ID, "cognition")?;
    let facts = host.facts(COGNITION_SCOPE_ID);
    let texts = host.texts();

    let state = collect_exec_state(&texts, &facts)?;
    let report = build_loop_report(&state, recent, min_repeat);
    let now = now_key(host)?;

    let mut out = String::new();
    let _ = writeln!(out, "Diagnostics loops");
    let _ = writeln!(out, "- recent attempts: {}", report.recent.len());
    if let Some(head) = &report.contiguous_head {
        let _ = writeln!(
            out,
            "- contiguous head loop: {}x, exit={}, command={}",
            head.count,
            format_exit_code(head.exit_code),
            truncate_single_line(&head.command, 90)
        );
    } else {
        let _ = writeln!(out, "- contiguous head loop: none (threshold {min_repeat})");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "Top patterns");
    for pattern in report.top_patterns.iter().take(5) {
        let _ = writeln!(
            out,
            "- {}x | exit={} | {} | {}",
            pattern.count,
            format_exit_code(pattern.exit_code),
            truncate_single_line(&pattern.command, 70),
            truncate_single_line(&pattern.fingerprint, 80)
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "Recent attempts");
    for row in report.recent {
        let _ = writeln!(
            out,
            "- [{:x}:{:x}] {} | exit={} | {} | {}",
            row.request_id,
            row.result_id,
            format_age(now, row.finished_at),
            format_exit_code(row.exit_code),
            truncate_single_line(&row.command, 70),
            truncate_single_line(&row.fingerprint, 90)
        );
    }
    Ok(out)
}

fn diagnostics_timeline(host: &Host) -> Result<String, String> {
    host.only_arguments(&["recent"])?;
    let recent = non_negative_usize(host, "recent", 80)?;

    require_role(host, COGNITION_SCOPE_ID, "cognition")?;
    let facts = host.facts(COGNITION_SCOPE_ID);
    let texts = host.texts();

    let exec_state = collect_exec_state(&texts, &facts)?;
    let model_state = collect_model_chat_state(&texts, &facts)?;
    let reason_state = collect_reason_state(&texts, &facts)?;
    let rows = build_timeline_rows(&exec_state, &model_state, &reason_state, recent);
    let now = now_key(host)?;

    let mut out = String::new();
    let _ = writeln!(out, "Diagnostics timeline");
    let _ = writeln!(out, "- rows: {}", rows.len());
    let _ = writeln!(out);
    for row in rows {
        let _ = writeln!(
            out,
            "- {:>5} {:>11} | {}",
            format_age(now, row.at),
            row.source,
            row.detail
        );
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Strict pure-Rust JSON parser for `Vec<ChatMessage>` (matching `serde_json`
// deserialization on `ChatMessage { role: ChatRole, content: String }`:
// lowercase roles, unknown fields ignored, duplicate known fields rejected).
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum ChatRole {
    System,
    User,
    Assistant,
}

impl ChatRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

struct ChatMessage {
    role: ChatRole,
    content: String,
}

struct ContextCandidate {
    result: Id,
    thought: Id,
    messages: Vec<ChatMessage>,
}

struct JsonCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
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

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), String> {
        self.skip_ws();
        match self.bytes.get(self.pos) {
            Some(&b) if b == expected => {
                self.pos += 1;
                Ok(())
            }
            Some(&other) => Err(format!(
                "expected '{}' at byte {}, found '{}'",
                expected as char, self.pos, other as char
            )),
            None => Err(format!("unexpected EOF expecting '{}'", expected as char)),
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("truncated \\uXXXX escape".to_owned());
        }
        let s = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| "invalid UTF-8 in \\uXXXX escape".to_owned())?;
        let val = u16::from_str_radix(s, 16)
            .map_err(|_| format!("invalid hex in \\u{s}"))?;
        self.pos += 4;
        Ok(val)
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| "truncated string escape".to_owned())?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                return Err("unpaired high UTF-16 surrogate".to_owned());
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err("invalid low UTF-16 surrogate".to_owned());
                            }
                            let cp = 0x10000
                                + (((u32::from(code) - 0xD800) << 10)
                                    | (u32::from(low) - 0xDC00));
                            let ch = char::from_u32(cp)
                                .ok_or_else(|| "invalid Unicode scalar".to_owned())?;
                            out.push(ch);
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return Err("unpaired low UTF-16 surrogate".to_owned());
                        } else {
                            let ch = char::from_u32(u32::from(code))
                                .ok_or_else(|| "invalid Unicode scalar".to_owned())?;
                            out.push(ch);
                        }
                    }
                    other => return Err(format!("invalid string escape '\\{}'", other as char)),
                }
            } else if b < 0x20 {
                return Err(format!("unescaped control byte 0x{b:02x} in JSON string"));
            } else {
                let start = self.pos;
                while self.pos < self.bytes.len() {
                    let c = self.bytes[self.pos];
                    if c == b'"' || c == b'\\' || c < 0x20 {
                        break;
                    }
                    self.pos += 1;
                }
                let slice = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|e| format!("invalid UTF-8 in JSON string: {e}"))?;
                out.push_str(slice);
            }
        }
        Err("unterminated JSON string".to_owned())
    }

    fn skip_value(&mut self, depth: usize) -> Result<(), String> {
        if depth > 128 {
            return Err("JSON nesting depth exceeded".to_owned());
        }
        let b = self
            .peek()
            .ok_or_else(|| "unexpected EOF in JSON value".to_owned())?;
        match b {
            b'"' => {
                let _ = self.parse_string()?;
                Ok(())
            }
            b'{' => {
                self.pos += 1;
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    let _ = self.parse_string()?;
                    self.expect_byte(b':')?;
                    self.skip_value(depth + 1)?;
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err("expected ',' or '}' in JSON object".to_owned()),
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_value(depth + 1)?;
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err("expected ',' or ']' in JSON array".to_owned()),
                    }
                }
            }
            b't' => self.expect_literal(b"true"),
            b'f' => self.expect_literal(b"false"),
            b'n' => self.expect_literal(b"null"),
            b'-' | b'0'..=b'9' => self.skip_number(),
            other => Err(format!("unexpected JSON token '{}'", other as char)),
        }
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<(), String> {
        self.skip_ws();
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!(
                "invalid JSON literal at byte {}",
                self.pos
            ))
        }
    }

    fn skip_number(&mut self) -> Result<(), String> {
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        match self.bytes.get(self.pos) {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err("invalid JSON number".to_owned()),
        }
        if self.bytes.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            if !matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                return Err("invalid JSON fraction".to_owned());
            }
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                return Err("invalid JSON exponent".to_owned());
            }
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(())
    }

    fn parse_chat_message(&mut self) -> Result<ChatMessage, String> {
        self.expect_byte(b'{')?;
        let mut role: Option<ChatRole> = None;
        let mut content: Option<String> = None;
        if self.peek() != Some(b'}') {
            loop {
                let key = self.parse_string()?;
                self.expect_byte(b':')?;
                match key.as_str() {
                    "role" => {
                        if role.is_some() {
                            return Err("duplicate field `role`".to_owned());
                        }
                        let val = self.parse_string()?;
                        role = Some(match val.as_str() {
                            "system" => ChatRole::System,
                            "user" => ChatRole::User,
                            "assistant" => ChatRole::Assistant,
                            other => {
                                return Err(format!(
                                    "unknown variant `{other}`, expected `system`, `user`, or `assistant`"
                                ))
                            }
                        });
                    }
                    "content" => {
                        if content.is_some() {
                            return Err("duplicate field `content`".to_owned());
                        }
                        content = Some(self.parse_string()?);
                    }
                    _ => {
                        self.skip_value(1)?;
                    }
                }
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b'}') => break,
                    _ => return Err("expected ',' or '}' in ChatMessage object".to_owned()),
                }
            }
        }
        self.expect_byte(b'}')?;
        let role = role.ok_or_else(|| "missing field `role`".to_owned())?;
        let content = content.ok_or_else(|| "missing field `content`".to_owned())?;
        Ok(ChatMessage { role, content })
    }

    fn parse_chat_messages(&mut self) -> Result<Vec<ChatMessage>, String> {
        self.expect_byte(b'[')?;
        let mut out = Vec::new();
        if self.peek() != Some(b']') {
            loop {
                out.push(self.parse_chat_message()?);
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b']') => break,
                    _ => return Err("expected ',' or ']' in messages array".to_owned()),
                }
            }
        }
        self.expect_byte(b']')?;
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return Err("trailing characters after JSON array".to_owned());
        }
        Ok(out)
    }
}

fn select_request(state: &ExecState, turn: usize) -> Result<&ExecRequestRow, String> {
    if turn == 0 {
        return Err("turn is one-based".to_owned());
    }
    let mut requests: Vec<_> = state.requests.values().collect();
    requests.sort_by_key(|request| (request.requested_at, request.id));
    requests.reverse();
    requests.get(turn - 1).copied().ok_or_else(|| {
        format!(
            "turn #{turn} not found; only {} request(s) exist",
            requests.len()
        )
    })
}

fn contexts_for_turn<P: TriblePattern>(
    texts: &HostTexts<'_>,
    space: &P,
    exec_state: &ExecState,
    request: Id,
) -> Result<Vec<ContextCandidate>, String> {
    let mut pairs = BTreeSet::new();
    for result in exec_state
        .results
        .iter()
        .filter(|result| result.about_request == request)
    {
        if let Some(thought) = result.about_thought {
            pairs.insert((result.id, thought));
        }
    }
    let mut contexts = Vec::new();
    for (result, thought) in pairs {
        let handles: BTreeSet<TextHandle> =
            find!(value: TextHandle, pattern!(space, [{ thought @ cog::context: ?value }]))
                .collect();
        for handle in handles {
            let json = read_text_required(texts, handle)?;
            let messages = JsonCursor::new(&json)
                .parse_chat_messages()
                .map_err(|e| format!("parse context JSON for thought {thought:x}: {e}"))?;
            contexts.push(ContextCandidate {
                result,
                thought,
                messages,
            });
        }
    }
    Ok(contexts)
}

fn print_model_result(row: &ModelResultRow, full: bool, out: &mut String) {
    let _ = writeln!(out, "  Model result {:x}", row.id);
    let _ = writeln!(out, "    finished: {}", format_tai_ns(row.finished_at));
    if let Some(error) = &row.error {
        let _ = writeln!(
            out,
            "    error: {}",
            if full {
                error.clone()
            } else {
                truncate_single_line(error, 120)
            }
        );
    }
    if row.input_tokens.is_some() || row.output_tokens.is_some() {
        let token = |value: Option<u64>| value.map_or_else(|| "-".to_owned(), |n| n.to_string());
        let _ = writeln!(
            out,
            "    tokens: in={} out={} cache_create={} cache_read={}",
            token(row.input_tokens),
            token(row.output_tokens),
            token(row.cache_creation_input_tokens),
            token(row.cache_read_input_tokens)
        );
    }
    for (label, text) in [
        ("reasoning", row.reasoning_text.as_ref()),
        ("output", row.output_text.as_ref()),
    ] {
        if let Some(text) = text {
            if full {
                let _ = writeln!(out, "    {label} ({} chars):", text.len());
                for line in text.lines() {
                    let _ = writeln!(out, "      {line}");
                }
            } else {
                let _ = writeln!(
                    out,
                    "    {label}: {} chars \"{}\"",
                    text.len(),
                    truncate_single_line(text, 80)
                );
            }
        }
    }
}

fn diagnostics_turn(host: &Host) -> Result<String, String> {
    host.only_arguments(&["turn", "full"])?;
    let raw_turn = host.integer("turn")?.unwrap_or(1);
    if raw_turn <= 0 {
        return Err("turn is one-based".to_owned());
    }
    let turn = raw_turn as usize;
    let full = host.flag("full")?.unwrap_or(false);

    require_role(host, COGNITION_SCOPE_ID, "cognition")?;
    let facts = host.facts(COGNITION_SCOPE_ID);
    let texts = host.texts();

    let exec_state = collect_exec_state(&texts, &facts)?;
    let model_state = collect_model_chat_state(&texts, &facts)?;
    let request = select_request(&exec_state, turn)?;
    let now = now_key(host)?;

    let mut out = String::new();
    let _ = writeln!(out, "Turn #{turn}");
    let _ = writeln!(out, "- request: {:x}", request.id);
    let _ = writeln!(
        out,
        "- requested: {} ({})",
        format_tai_ns(request.requested_at),
        format_age(now, request.requested_at)
    );
    let _ = writeln!(
        out,
        "- command: {}",
        if full {
            request.command.clone()
        } else {
            truncate_single_line(&request.command, 100)
        }
    );

    let mut results: Vec<_> = exec_state
        .results
        .iter()
        .filter(|result| result.about_request == request.id)
        .collect();
    results.sort_by_key(|result| (result.finished_at, result.id));
    if results.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "Exec results: none (turn may still be in progress)");
        return Ok(out);
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "Exec results ({})", results.len());
    for result in results {
        let _ = writeln!(out, "- result {:x}", result.id);
        let _ = writeln!(
            out,
            "  exit: {}",
            result
                .exit_code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "-".to_owned())
        );
        let _ = writeln!(
            out,
            "  finished: {} (latency {})",
            format_tai_ns(result.finished_at),
            format_duration_ns(result.finished_at.saturating_sub(request.requested_at))
        );
        for (label, text) in [
            ("error", result.error.as_ref()),
            ("stderr", result.stderr_text.as_ref()),
            ("stdout", result.stdout_text.as_ref()),
        ] {
            if let Some(text) = text {
                if full {
                    let _ = writeln!(out, "  {label} ({} chars):", text.len());
                    for line in text.lines() {
                        let _ = writeln!(out, "    {line}");
                    }
                } else {
                    let _ = writeln!(out, "  {label}: {}", truncate_single_line(text, 120));
                }
            }
        }
        if let Some(thought) = result.about_thought {
            let _ = writeln!(out, "  thought: {thought:x}");
            let mut model_requests: Vec<_> = model_state
                .requests
                .values()
                .filter(|candidate| candidate.about_thought == Some(thought))
                .collect();
            model_requests.sort_by_key(|candidate| (candidate.requested_at, candidate.id));
            for model_request in model_requests {
                let _ = writeln!(out, "  Model request {:x}", model_request.id);
                let mut model_results: Vec<_> = model_state
                    .results
                    .iter()
                    .filter(|candidate| candidate.about_request == model_request.id)
                    .collect();
                model_results.sort_by_key(|candidate| (candidate.finished_at, candidate.id));
                for model_result in model_results {
                    print_model_result(model_result, full, &mut out);
                }
            }
        }
    }

    let contexts = contexts_for_turn(&texts, &facts, &exec_state, request.id)?;
    let _ = writeln!(out);
    let _ = writeln!(out, "Context candidates ({})", contexts.len());
    for candidate in contexts {
        let chars: usize = candidate
            .messages
            .iter()
            .map(|message| message.content.len())
            .sum();
        let _ = writeln!(
            out,
            "- result {:x} thought {:x}: {} messages, {} chars",
            candidate.result,
            candidate.thought,
            candidate.messages.len(),
            chars
        );
        for (index, message) in candidate.messages.iter().enumerate() {
            if full {
                let _ = writeln!(
                    out,
                    "  #{index} [{}] ({} chars)",
                    message.role.as_str(),
                    message.content.len()
                );
                for line in message.content.lines() {
                    let _ = writeln!(out, "    {line}");
                }
            } else {
                let _ = writeln!(
                    out,
                    "  #{index} [{:<9}] ({:>5} chars) \"{}\"",
                    message.role.as_str(),
                    message.content.len(),
                    truncate_single_line(&message.content, 60)
                );
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Memory chunk inspection (`diagnostics_chunk`, strictly `MEMORY`-only)
// ---------------------------------------------------------------------------

fn prefix_range(prefix: &str) -> (RawId, RawId) {
    let pad = |filled: String| -> RawId {
        u128::from_str_radix(&filled, 16)
            .expect("a normalized hex prefix parses as u128")
            .to_be_bytes()
    };
    (pad(format!("{prefix:0<32}")), pad(format!("{prefix:F<32}")))
}

fn matching_memory_nodes(facts: &HostFacts<'_>, raw_prefix: &str) -> BTreeSet<Id> {
    let prefix = raw_prefix.trim().to_ascii_uppercase();
    if prefix.is_empty() {
        return find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: &KIND_CHUNK_ID }])).collect();
    }
    if prefix.len() > 32 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        return BTreeSet::new();
    }
    let (min, max) = prefix_range(&prefix);
    let min_val = GenId::encode(min);
    let max_val = GenId::encode(max);

    let mut matches: BTreeSet<Id> = find!(
        id: Id,
        and!(
            pattern!(facts, [{ ?id @ metadata::tag: &KIND_CHUNK_ID }]),
            facts.domain_in_range(id, min_val, max_val),
        )
    )
    .collect();
    for id in find!(
        id: Id,
        temp!((alias), and!(
            pattern!(facts, [{
                ?id @ metadata::tag: &KIND_CHUNK_ID,
                metadata::anchor: ?alias,
            }]),
            facts.domain_in_range(alias, min_val, max_val),
        ))
    ) {
        matches.insert(id);
    }
    matches
}

fn chunk_summary_handle<P: TriblePattern>(space: &P, id: Id) -> Option<TextHandle> {
    find!(h: TextHandle, pattern!(space, [{ id @ ctx::summary: ?h }])).min()
}

fn chunk_image_handle<P: TriblePattern>(space: &P, id: Id) -> Option<RawHandle> {
    find!(h: RawHandle, pattern!(space, [{ id @ ctx::image: ?h }])).min()
}

fn chunk_lens_handle<P: TriblePattern>(space: &P, id: Id) -> Option<TextHandle> {
    find!(h: TextHandle, pattern!(space, [{ id @ ctx::lens: ?h }])).min()
}

fn chunk_start_at<P: TriblePattern>(space: &P, id: Id) -> Option<Interval> {
    find!(v: Interval, pattern!(space, [{ id @ ctx::start_at: ?v }])).min()
}

fn chunk_end_at<P: TriblePattern>(space: &P, id: Id) -> Option<Interval> {
    find!(v: Interval, pattern!(space, [{ id @ ctx::end_at: ?v }])).max()
}

fn chunk_aliases<P: TriblePattern>(space: &P, id: Id) -> Vec<Id> {
    find!(v: Id, pattern!(space, [{ id @ metadata::anchor: ?v }]))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn chunk_references<P: TriblePattern>(space: &P, id: Id) -> Result<Vec<Id>, String> {
    let mut children: Vec<Id> = find!(c: Id, pattern!(space, [{ id @ ctx::reference: ?c }]))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut keyed = Vec::with_capacity(children.len());
    for child in children.drain(..) {
        let start = match chunk_start_at(space, child) {
            Some(iv) => interval_key(iv)?,
            None => i128::MAX,
        };
        keyed.push((start, child));
    }
    keyed.sort_by_key(|&(start, _)| start);
    Ok(keyed.into_iter().map(|(_, child)| child).collect())
}

fn chunk_about_exec_result<P: TriblePattern>(space: &P, id: Id) -> Option<Id> {
    find!(v: Id, pattern!(space, [{ id @ ctx::about_exec_result: ?v }])).min()
}

fn chunk_about_archive_message<P: TriblePattern>(space: &P, id: Id) -> Option<Id> {
    find!(v: Id, pattern!(space, [{ id @ ctx::about_archive_message: ?v }])).min()
}

fn chunk_observed_at<P: TriblePattern>(space: &P, id: Id) -> Vec<Interval> {
    find!(v: Interval, pattern!(space, [{ id @ metadata::created_at: ?v }]))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn chunk_text<P: TriblePattern>(
    texts: &HostTexts<'_>,
    space: &P,
    id: Id,
) -> Result<String, String> {
    if let Some(handle) = chunk_summary_handle(space, id) {
        return read_text_required(texts, handle);
    }
    if let Some(handle) = chunk_image_handle(space, id) {
        return Ok(format!(
            "<image: {} bytes>",
            read_raw_required(texts, handle)?.len()
        ));
    }
    Ok(String::new())
}

fn format_span<P: TriblePattern>(space: &P, id: Id) -> Result<String, String> {
    let (Some(s), Some(e)) = (chunk_start_at(space, id), chunk_end_at(space, id)) else {
        return Ok("?".to_owned());
    };
    let start = interval_key(s)?;
    let end = interval_key(e)?;
    Ok(format!(
        "{}..{} ({})",
        format_tai_ns(start),
        format_tai_ns(end),
        format_duration_ns(end.saturating_sub(start))
    ))
}

fn write_ids(label: &str, ids: &[Id], out: &mut String) {
    if !ids.is_empty() {
        let formatted: Vec<String> = ids.iter().map(|id| format!("{id:x}")).collect();
        let _ = writeln!(out, "  {label}: {}", formatted.join(", "));
    }
}

fn diagnostics_chunk(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id"])?;
    let prefix = host
        .string("id")?
        .ok_or_else(|| "missing required argument `id`".to_owned())?;

    require_role(host, MEMORY_SCOPE_ID, "memory")?;
    let facts = host.facts(MEMORY_SCOPE_ID);
    let texts = host.texts();

    let matches = matching_memory_nodes(&facts, &prefix);
    if matches.is_empty() {
        return Err(format!(
            "no canonical Memory chunk or alias matches prefix '{prefix}'"
        ));
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "Memory match set for '{prefix}' ({} chunk(s))",
        matches.len()
    );
    for (index, id) in matches.into_iter().enumerate() {
        if index > 0 {
            let _ = writeln!(out);
        }
        let _ = writeln!(out, "Chunk {id:x}");
        let _ = writeln!(out, "  span: {}", format_span(&facts, id)?);
        let refs = chunk_references(&facts, id)?;
        write_ids("references", &refs, &mut out);
        let aliases = chunk_aliases(&facts, id);
        write_ids("aliases", &aliases, &mut out);
        if let Some(exec) = chunk_about_exec_result(&facts, id) {
            let _ = writeln!(out, "  about exec result: {exec:x}");
        }
        if let Some(message) = chunk_about_archive_message(&facts, id) {
            let _ = writeln!(out, "  about archive message: {message:x}");
        }
        if let Some(lens) = chunk_lens_handle(&facts, id) {
            let _ = writeln!(out, "  lens: {}", read_text_required(&texts, lens)?);
        }
        let observations = chunk_observed_at(&facts, id);
        if !observations.is_empty() {
            let _ = writeln!(out, "  observations:");
            for obs in observations {
                let _ = writeln!(out, "    - {}", format_tai_ns(interval_key(obs)?));
            }
        }
        let _ = writeln!(out, "  content:");
        for line in chunk_text(&texts, &facts, id)?.lines() {
            let _ = writeln!(out, "    {line}");
        }
    }
    Ok(out)
}
