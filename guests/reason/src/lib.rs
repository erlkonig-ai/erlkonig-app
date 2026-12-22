//! Reason tool (`reason_record`) as a native Rust guest.
//!
//! Records literal reasoning notes and optional intended-action metadata events
//! into the shared Cognition collection, matching hosted
//! `faculties::reason::mcp::Reason`. Never executes commands.

use erlkonig_guest::Host;
use triblespace::core::id::Id;
use triblespace::core::inline::RawInline;
use triblespace::core::metadata;
use triblespace::prelude::{
    blobencodings::UTF8String,
    inlineencodings::{self, NsTAIInterval},
    Inline, IntoInline,
};

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/cognition.rs"]
mod cognition_schema;

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/reason.rs"]
mod reason_schema;

use cognition_schema::DEFAULT_SCOPE_ID as COGNITION_SCOPE_ID;
use reason_schema::{reason_schema as attrs, KIND_REASON_ID};

erlkonig_guest::export_faculty! {
    "erlkonig_reason_record" => record,
}

fn id_raw(id: Id) -> RawInline {
    let inline: Inline<inlineencodings::GenId> = id.to_inline();
    inline.raw
}

fn parse_optional_id(value: Option<String>, label: &str) -> Result<Option<Id>, String> {
    value
        .map(|s| Id::from_hex(s.trim()).ok_or_else(|| format!("invalid {label}")))
        .transpose()
}

fn stage_reason_event(
    host: &Host,
    text: &str,
    command_text: Option<&str>,
    turn: Option<Id>,
    worker: Option<Id>,
    created_at: Inline<NsTAIInterval>,
) -> Result<Id, String> {
    let text_handle = host.put::<UTF8String, _>(text.to_owned())?;
    let command_handle = command_text
        .map(|cmd| host.put::<UTF8String, _>(cmd.to_owned()))
        .transpose()?;

    let mut rows = vec![
        (metadata::tag.id(), id_raw(KIND_REASON_ID)),
        (attrs::text.id(), text_handle.raw),
        (metadata::created_at.id(), created_at.raw),
    ];
    if let Some(turn_id) = turn {
        rows.push((attrs::about_turn.id(), id_raw(turn_id)));
    }
    if let Some(worker_id) = worker {
        rows.push((attrs::worker.id(), id_raw(worker_id)));
    }
    if let Some(cmd_handle) = command_handle {
        rows.push((attrs::command_text.id(), cmd_handle.raw));
    }
    host.stage_intrinsic(COGNITION_SCOPE_ID, &rows)
}

fn record(host: &Host) -> Result<String, String> {
    host.only_arguments(&["text", "turn_id", "worker_id", "command_text"])?;
    let text = host
        .string("text")?
        .ok_or_else(|| "missing required argument `text`".to_owned())?;
    if text.trim().is_empty() {
        return Err("reason text is empty".to_owned());
    }
    let turn = parse_optional_id(host.string("turn_id")?, "turn id")?;
    let worker = parse_optional_id(host.string("worker_id")?, "worker id")?;
    let command = host.string("command_text")?;
    if let Some(ref cmd) = command {
        if cmd.trim().is_empty() {
            return Err("command text is empty".to_owned());
        }
    }
    if !host.role_present(COGNITION_SCOPE_ID)? {
        return Err("Cognition role is not present in this workspace".to_owned());
    }

    let created = host.now_tai()?;
    match command {
        Some(cmd) => {
            let reason_id = stage_reason_event(host, &text, None, turn, worker, created)?;
            let action_id = stage_reason_event(host, &cmd, Some(&cmd), turn, worker, created)?;
            Ok(format!(
                "reason_id: {reason_id:x}\nreason_action_id: {action_id:x}\n"
            ))
        }
        None => {
            let reason_id = stage_reason_event(host, &text, None, turn, worker, created)?;
            Ok(format!("reason_id: {reason_id:x}\n"))
        }
    }
}
