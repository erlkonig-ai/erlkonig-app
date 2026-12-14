//! Numeric diagnostics only, on one frozen node observation.
use super::*;
use drive::schema::{session, turn};
use faculties::schemas::spawn;
use triblespace::core::collection::Collection;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    workspace: String,
    run: String,
}

pub(super) fn inspect(
    view: &ConfigView,
    args: Request,
    signer: ed25519_dalek::VerifyingKey,
) -> Result<Value> {
    let workspace = view
        .workspace(revision(&args.workspace)?)?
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
        let turns = find!(id: Id, pattern!(&facts, [{
            ?id @ metadata::tag: turn::kind_turn, session::in_session: session
        }]))
        .count();
        let model = drive::telemetry::inkling::turn_measurements(&facts, session);
        let count = model.len();
        let samples = model.rev().take(50).map(|row| json!({
            "coord": row.coord, "drive_turn_ns": row.drive_turn_ns, "observe_ns": row.observe_ns,
            "input_tokens": row.input_tokens, "generated_tokens": row.generated_tokens,
            "carried_tokens": row.carried_tokens, "position": row.position,
            "first_token_seconds": row.first_token_seconds, "turn_seconds": row.turn_seconds,
            "continuation_tokens_per_second": row.continuation_tokens_per_second(),
        })).collect::<Vec<_>>();
        results.push(
            json!({"session":format!("{session:X}"), "drive_turn_count":turns,
            "model_sample_count":count, "samples":samples}),
        );
    }
    Ok(json!({"run":format!("{run:X}"), "sessions":results}))
}
