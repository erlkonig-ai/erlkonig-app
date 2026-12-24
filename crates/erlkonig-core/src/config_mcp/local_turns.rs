//! Numeric diagnostics only, on one frozen node observation.
use super::*;
use drive::schema::session;
use drive::telemetry::inkling::{InklingTurn, session_drive_turn_count, turn_measurements};
use faculties::schemas::spawn;
use triblespace::core::collection::Collection;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    workspace: String,
    run: String,
}

fn tai_ns_i64(ns: Option<i128>) -> Option<i64> {
    ns.and_then(|value| i64::try_from(value).ok())
}

fn wall_coverage_json(returned_desc: &[InklingTurn]) -> Value {
    // Check monotonicity in ascending Drive coordinate order (reverse of descending slice).
    let mut prev_end: Option<i128> = None;
    let mut clock_monotone = true;
    let mut first_start: Option<i128> = None;
    let mut last_end: Option<i128> = None;
    let mut stamped = 0usize;
    let mut unstamped = 0usize;
    for row in returned_desc.iter().rev() {
        if let Some(end) = row.drive_turn_ended_at_tai_ns {
            if let Some(prev) = prev_end
                && end < prev
            {
                clock_monotone = false;
            }
            prev_end = Some(end);
        }
        if let Some((start, end)) = row.drive_turn_wall_window_tai_ns() {
            stamped += 1;
            first_start = Some(first_start.map_or(start, |cur| cur.min(start)));
            last_end = Some(last_end.map_or(end, |cur| cur.max(end)));
        } else {
            unstamped += 1;
        }
    }
    let known = clock_monotone && stamped > 0;
    json!({
        "known": known,
        "clock_monotone": clock_monotone,
        "tail_open": true,
        "stamped_sample_count": stamped,
        "unstamped_sample_count": unstamped,
        "first_started_at_tai_ns": if known { tai_ns_i64(first_start) } else { None },
        "last_ended_at_tai_ns": if known { tai_ns_i64(last_end) } else { None },
    })
}

pub(super) fn inspect(
    view: &ConfigView,
    args: Request,
    signer: faculties::storage::NodeId,
) -> Result<Value> {
    let workspace = view
        .runtime_workspace(revision(&args.workspace)?)?
        .context("workspace is not current")?;
    let root = workspace
        .routes
        .get(&spawn::DEFAULT_SCOPE_ID)
        .context("workspace has no Spawn route")?;
    if args.run.len() != 32 || !args.run.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(mcp::invalid_arguments(
            "run must be an exact 32-hex Spawn run ID",
        ));
    }
    let run = Id::from_hex(&args.run).context("invalid run ID")?;
    let snapshot = view.observed.snapshot();
    let runs = Collection::<blobencodings::SimpleArchive>::open(snapshot, *root)
        .context("cannot open workspace Spawn collection")?;
    let (runs, _) = faculties::storage::read_fact_collection(runs, snapshot)
        .context("cannot read workspace Spawn collection")?;
    let sessions: BTreeSet<_> = find!(id: Id, pattern!(&runs, [{
        run @ metadata::tag: spawn::KIND_RUN, session::in_session: ?id
    }]))
    .collect();
    if sessions.is_empty() {
        bail!("no Drive session linked to that run in this workspace");
    }
    let facts = drive::telemetry::turn_facts(snapshot, signer)
        .context("local Drive measurements unavailable")?;
    let mut results = Vec::new();
    for session in sessions {
        let turns = session_drive_turn_count(&facts, session);
        let model = turn_measurements(&facts, session);
        let count = model.len();
        let returned: Vec<InklingTurn> = model.rev().take(50).collect();
        let coverage = wall_coverage_json(&returned);
        let samples = returned
            .iter()
            .map(|row| {
                let started = row.drive_turn_wall_window_tai_ns().map(|(s, _)| s);
                json!({
                    "coord": row.coord,
                    "drive_turn_started_at_tai_ns": tai_ns_i64(started),
                    "drive_turn_ended_at_tai_ns": tai_ns_i64(row.drive_turn_ended_at_tai_ns),
                    "drive_turn_ns": row.drive_turn_ns,
                    "observe_ns": row.observe_ns,
                    "input_tokens": row.input_tokens,
                    "generated_tokens": row.generated_tokens,
                    "carried_tokens": row.carried_tokens,
                    "position": row.position,
                    "first_token_seconds": row.first_token_seconds,
                    "turn_seconds": row.turn_seconds,
                    "prefill_tokens_per_second": row.prefill_tokens_per_second(),
                    "continuation_tokens_per_second": row.continuation_tokens_per_second(),
                    "speculative_steps": row.speculative_steps,
                    "draft_proposed_tokens": row.draft_proposed_tokens,
                    "draft_accepted_tokens": row.draft_accepted_tokens,
                    "draft_acceptance_rate": row.draft_acceptance_rate(),
                })
            })
            .collect::<Vec<_>>();
        results.push(json!({
            "session": format!("{session:X}"),
            "drive_turn_count": turns,
            "model_sample_count": count,
            "returned_sample_count": returned.len(),
            "truncated": count > returned.len(),
            "wall_coverage": coverage,
            "samples": samples,
        }));
    }
    Ok(json!({"run":format!("{run:X}"), "sessions":results}))
}
