//! Patience tool (`patience_extend`) as a native Rust guest.
//!
//! Publishes one intrinsically identified timeout-extension request into the
//! shared Cognition collection, matching hosted `faculties::patience::mcp::Patience`.

use erlkonig_guest::Host;
use triblespace::core::id::Id;
use triblespace::core::inline::RawInline;
use triblespace::core::metadata;
use triblespace::prelude::{inlineencodings, Inline, IntoInline};

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/cognition.rs"]
mod cognition_schema;

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/patience.rs"]
mod patience_schema;

use cognition_schema::DEFAULT_SCOPE_ID as COGNITION_SCOPE_ID;
use patience_schema::{exec_schema, KIND_TIMEOUT_EXTENSION_ID};

erlkonig_guest::export_faculty! {
    "erlkonig_patience_extend" => extend,
}

fn id_raw(id: Id) -> RawInline {
    let inline: Inline<inlineencodings::GenId> = id.to_inline();
    inline.raw
}

fn u256be_raw(value: u64) -> RawInline {
    let mut raw = [0u8; 32];
    raw[24..].copy_from_slice(&value.to_be_bytes());
    raw
}

fn extend(host: &Host) -> Result<String, String> {
    host.only_arguments(&["turn_id", "worker_id", "duration_ms"])?;
    let turn_arg = host
        .string("turn_id")?
        .ok_or_else(|| "missing required argument `turn_id`".to_owned())?;
    let worker_arg = host
        .string("worker_id")?
        .ok_or_else(|| "missing required argument `worker_id`".to_owned())?;
    let duration_arg = host
        .integer("duration_ms")?
        .ok_or_else(|| "missing required argument `duration_ms`".to_owned())?;

    if duration_arg <= 0 {
        return Err("duration_ms must be greater than zero".to_owned());
    }
    let duration_ms =
        u64::try_from(duration_arg).map_err(|_| "duration_ms out of range".to_owned())?;
    let turn = Id::from_hex(turn_arg.trim()).ok_or_else(|| "invalid turn id".to_owned())?;
    let worker = Id::from_hex(worker_arg.trim()).ok_or_else(|| "invalid worker id".to_owned())?;

    if !host.role_present(COGNITION_SCOPE_ID)? {
        return Err("Cognition role is not present in this workspace".to_owned());
    }

    let now = host.now_tai()?;
    let event_id = host.stage_intrinsic(
        COGNITION_SCOPE_ID,
        &[
            (metadata::tag.id(), id_raw(KIND_TIMEOUT_EXTENSION_ID)),
            (exec_schema::about_request.id(), id_raw(turn)),
            (exec_schema::worker.id(), id_raw(worker)),
            (exec_schema::timeout_ms.id(), u256be_raw(duration_ms)),
            (exec_schema::requested_at.id(), now.raw),
        ],
    )?;

    Ok(format!("[{event_id:x}] timeout extended by {duration_ms} ms\n"))
}
