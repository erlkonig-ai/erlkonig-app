//! Host-only (`Principal::Node`) Tier-2 immune review MCP surface.
//!
//! Mounted alongside `ConfigMcp` on the node principal only when the node is
//! configured with a [`ToolBoundaryGate`]. Scoped hosted zooids never see these
//! tools and cannot release or lift their own quarantines.

use anyhow::{Result, bail};
use faculties::{
    mcp::{self, Bytes, DynamicTool, Faculty, Tool},
    out::Out,
};
use serde::Deserialize;
use serde_json::json;
use triblespace::core::id::Id;

use crate::tool_gate::{GateDecision, ToolBoundaryGate};

const DEFAULT_AUDIT_LIMIT: usize = 20;
const MAX_AUDIT_LIMIT: usize = 200;

const TOOLS: &[Tool] = &[
    Tool {
        name: "immune_status",
        description: "Inspect active Tier-1 immune holds, paused effectful MCP calls awaiting Tier-2 review (with exact hold_id, pre-intervention evidence digest, and sanitized argument preview), active quarantines, and recent boundary audit events. Host-only; no workspace required.",
        input_schema: r#"{"type":"object","properties":{"audit_limit":{"type":"integer","minimum":0,"maximum":200}},"additionalProperties":false}"#,
    },
    Tool {
        name: "immune_decide",
        description: "Deliver a Tier-2 reviewer verdict ('release' or 'quarantine') for one paused effectful MCP call identified by its exact 32-hex hold_id from immune_status. 'release' disarms the hold and lets the exact paused call execute; 'quarantine' refuses the call without executing it and blocks subsequent effectful calls for that subject until explicitly lifted. Host-only.",
        input_schema: r#"{"type":"object","properties":{"hold_id":{"type":"string","minLength":32,"maxLength":32},"decision":{"type":"string","enum":["release","quarantine"]},"reviewer":{"type":"string","minLength":1,"maxLength":160},"note":{"type":"string","maxLength":1024}},"required":["hold_id","decision","reviewer","note"],"additionalProperties":false}"#,
    },
    Tool {
        name: "immune_lift_quarantine",
        description: "Explicitly lift an active immune quarantine on one subject (32-hex workspace or hosted run ID from immune_status) after outside review. Host-only.",
        input_schema: r#"{"type":"object","properties":{"subject":{"type":"string","minLength":32,"maxLength":32},"reviewer":{"type":"string","minLength":1,"maxLength":160},"note":{"type":"string","maxLength":1024}},"required":["subject","reviewer","note"],"additionalProperties":false}"#,
    },
];

/// Least-privilege single-hold review tools exposed ONLY on an ephemeral
/// `ImmuneReview` grant (`immune_status` scoped to one `hold_id` +
/// `immune_decide` pinned to that exact `hold_id`). Deliberately omits
/// `immune_lift_quarantine`.
pub(crate) fn scoped_review_tools() -> Vec<DynamicTool> {
    TOOLS
        .iter()
        .filter(|tool| matches!(tool.name, "immune_status" | "immune_decide"))
        .map(|tool| DynamicTool {
            name: tool.name.to_owned(),
            description: tool.description.to_owned(),
            input_schema: tool.input_schema.to_owned(),
        })
        .collect()
}

/// Dispatch one call on an ephemeral single-hold `ImmuneReview` grant.
/// Returns `Ok(true)` when `immune_decide` succeeded so the caller revokes the
/// single-use review grant immediately.
pub(crate) fn call_scoped_review(
    gate: &ToolBoundaryGate,
    allowed_hold_id: Id,
    name: &str,
    arguments: Bytes,
    out: &mut Out<'_>,
) -> Result<bool> {
    match name {
        "immune_status" => {
            let args: StatusArgs = mcp::decode_arguments(arguments)?;
            let limit = args
                .audit_limit
                .unwrap_or(DEFAULT_AUDIT_LIMIT)
                .min(MAX_AUDIT_LIMIT);
            let snapshot = gate.snapshot_for_hold(allowed_hold_id, limit);
            out.text(serde_json::to_string(&snapshot)?)?;
            Ok(false)
        }
        "immune_decide" => {
            let args: DecideArgs = mcp::decode_arguments(arguments)?;
            let hold_id = parse_id(&args.hold_id, "hold_id")?;
            if hold_id != allowed_hold_id {
                return Err(mcp::invalid_arguments(format!(
                    "scoped immune review credential is bound to hold {:X}; refusing hold {:X}",
                    allowed_hold_id, hold_id
                )));
            }
            let reviewer = validate_reviewer(&args.reviewer)?;
            let note = validate_note(&args.note)?;
            let decision = match args.decision.as_str() {
                "release" => GateDecision::Release { reviewer, note },
                "quarantine" => GateDecision::Quarantine { reviewer, note },
                other => {
                    return Err(mcp::invalid_arguments(format!(
                        "decision must be 'release' or 'quarantine', got {other:?}"
                    )));
                }
            };
            let decided = gate.decide_by_hold_id(hold_id, decision)?;
            if !decided {
                bail!("no active paused call matches hold_id {:X}", hold_id);
            }
            out.text(serde_json::to_string(&json!({
                "decided": true,
                "hold_id": format!("{hold_id:X}"),
                "decision": args.decision,
            }))?)?;
            Ok(true)
        }
        _ => bail!("tool {name:?} is not permitted on a scoped immune review credential"),
    }
}

pub(crate) struct ImmuneMcp {
    gate: ToolBoundaryGate,
}

impl ImmuneMcp {
    pub(crate) fn new(gate: ToolBoundaryGate) -> Self {
        Self { gate }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusArgs {
    #[serde(default)]
    audit_limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecideArgs {
    hold_id: String,
    decision: String,
    reviewer: String,
    note: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LiftArgs {
    subject: String,
    reviewer: String,
    note: String,
}

fn parse_id(raw: &str, field: &str) -> Result<Id> {
    Id::from_hex(raw)
        .ok_or_else(|| mcp::invalid_arguments(format!("{field} must be a 32-hex ID")))
}

fn validate_reviewer(reviewer: &str) -> Result<String> {
    let trimmed = reviewer.trim();
    if trimmed.is_empty() || trimmed.len() > 160 || trimmed.chars().any(|c| c.is_control()) {
        return Err(mcp::invalid_arguments(
            "reviewer must be 1..=160 printable characters",
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_note(note: &str) -> Result<String> {
    if note.len() > 1024 || note.chars().any(|c| c.is_control() && c != '\n') {
        return Err(mcp::invalid_arguments(
            "note must be at most 1024 printable characters",
        ));
    }
    Ok(note.to_owned())
}

impl Faculty for ImmuneMcp {
    fn tools(&self) -> &[Tool] {
        TOOLS
    }

    fn call(&self, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()> {
        match name {
            "immune_status" => {
                let args: StatusArgs = mcp::decode_arguments(arguments)?;
                let limit = args
                    .audit_limit
                    .unwrap_or(DEFAULT_AUDIT_LIMIT)
                    .min(MAX_AUDIT_LIMIT);
                let snapshot = self.gate.snapshot(limit);
                out.text(serde_json::to_string(&snapshot)?)
            }
            "immune_decide" => {
                let args: DecideArgs = mcp::decode_arguments(arguments)?;
                let hold_id = parse_id(&args.hold_id, "hold_id")?;
                let reviewer = validate_reviewer(&args.reviewer)?;
                let note = validate_note(&args.note)?;
                let decision = match args.decision.as_str() {
                    "release" => GateDecision::Release { reviewer, note },
                    "quarantine" => GateDecision::Quarantine { reviewer, note },
                    other => {
                        return Err(mcp::invalid_arguments(format!(
                            "decision must be 'release' or 'quarantine', got {other:?}"
                        )));
                    }
                };
                let decided = self.gate.decide_by_hold_id(hold_id, decision)?;
                if !decided {
                    bail!("no active paused call matches hold_id {:X}", hold_id);
                }
                out.text(serde_json::to_string(&json!({
                    "decided": true,
                    "hold_id": format!("{hold_id:X}"),
                    "decision": args.decision,
                }))?)
            }
            "immune_lift_quarantine" => {
                let args: LiftArgs = mcp::decode_arguments(arguments)?;
                let subject = parse_id(&args.subject, "subject")?;
                let reviewer = validate_reviewer(&args.reviewer)?;
                let note = validate_note(&args.note)?;
                let lifted = self.gate.lift_quarantine(subject, reviewer, note)?;
                out.text(serde_json::to_string(&json!({
                    "lifted": lifted,
                    "subject": format!("{subject:X}"),
                }))?)
            }
            _ => bail!("unknown immune MCP tool {name:?}"),
        }
    }
}
