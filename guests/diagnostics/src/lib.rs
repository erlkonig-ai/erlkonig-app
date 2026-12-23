//! Pure-pile `COGNITION`-only Diagnostics read tools (`diagnostics_loops`,
//! `diagnostics_timeline`) as a native Rust guest.
//!
//! Leaves `diagnostics_scan` (reads `SecretsSnapshot` and `pile_path`),
//! `diagnostics_cover` / `diagnostics_chunk` (`MEMORY` + `HEADSPACE`), and
//! `diagnostics_turn` / `diagnostics_context` (`serde_json` context parsing and
//! formatting) on built-in Rust.
//!
//! Compiles `faculties/src/schemas/cognition.rs` and
//! `faculties/src/schemas/triage.rs` directly via `#[path]` (zero new
//! `RustDepKit` crates, zero `unsafe as` pins) and operates strictly on the
//! `COGNITION` collection role with zero `Secrets`, `Profiles`, `Memory`,
//! `Relations`, or `Message` access. Preserves exact open-world projections,
//! competing-attempt fork and mixed-numbering exclusion, non-fatal missing-blob
//! absence vs loud corrupt-UTF8 failure via `OP_TRY_GET_BLOB`, and
//! byte-for-byte presentation parity with hosted
//! `faculties::diagnostics::mcp::Diagnostics`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use erlkonig_guest::{Host, HostTexts};
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::macros::{find, pattern};
use triblespace::prelude::{
    blobencodings::UTF8String,
    inlineencodings::{Handle, NsTAIInterval, U256BE},
    Inline,
};

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/cognition.rs"]
mod cognition_schema;

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/triage.rs"]
mod triage_schema;

use cognition_schema::DEFAULT_SCOPE_ID as COGNITION_SCOPE_ID;
use triage_schema::{
    exec, model_chat, reason, KIND_EXEC_IN_PROGRESS_ID, KIND_EXEC_REQUEST_ID, KIND_EXEC_RESULT_ID,
    KIND_MODEL_REQUEST_ID, KIND_MODEL_RESULT_ID, KIND_REASON_EVENT_ID,
};

type TextHandle = Inline<Handle<UTF8String>>;
type Interval = Inline<NsTAIInterval>;

erlkonig_guest::export_faculty! {
    "erlkonig_diagnostics_loops" => diagnostics_loops,
    "erlkonig_diagnostics_timeline" => diagnostics_timeline,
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
    stderr_text: Option<String>,
    error: Option<String>,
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
        // Read stdout_text too so corrupt resident stdout blobs fail loudly just
        // like hosted `collect_exec_state`.
        let _ = one_text(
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
            stderr_text: one_text(
                texts,
                find!(value: TextHandle, pattern!(space, [{ id @ exec::stderr_text: ?value }])),
            )?,
            error: one_text(
                texts,
                find!(value: TextHandle, pattern!(space, [{ id @ exec::error: ?value }])),
            )?,
        });
    }
    Ok(state)
}

struct ModelRequestRow {
    id: Id,
    requested_at: i128,
}

struct ModelResultRow {
    id: Id,
    finished_at: i128,
    error: Option<String>,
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
            },
        );
    }
    for id in tagged_entities(space, KIND_MODEL_RESULT_ID) {
        let Some((_about_request, finished_at)) = find!(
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
        // Read output_text / reasoning_text too so resident corrupt UTF-8 fails
        // loudly just like hosted `collect_model_chat_state`.
        let _ = one_text(
            texts,
            find!(value: TextHandle, pattern!(space, [{ id @ model_chat::output_text: ?value }])),
        )?;
        let _ = one_text(
            texts,
            find!(value: TextHandle, pattern!(space, [{ id @ model_chat::reasoning_text: ?value }])),
        )?;
        state.results.push(ModelResultRow {
            id,
            finished_at: interval_key(finished_at)?,
            error,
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
