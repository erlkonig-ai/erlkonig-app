//! In-node cross-family Tier-2 immune recruitment worker.
//!
//! Subscribes to [`ToolBoundaryGate::subscribe_pauses`] and
//! [`ToolBoundaryGate::subscribe_settled`]. Whenever an effectful MCP call
//! pauses under a Tier-1 hold:
//! 1. Selects the first operator-configured reviewer whose provider family is
//!    strictly distinct from the paused subject's provider family (and whose
//!    recipient name does not match the paused subject).
//! 2. Provisions a single-hold, least-privilege `ImmuneReview` ephemeral
//!    `0600` bearer token via [`HostedMcpAuthority::provision_immune_review`],
//!    exposing ONLY `immune_status` (scoped to that exact `hold_id`) and
//!    `immune_decide` (pinned to that exact `hold_id`).
//! 3. Dispatches a `message_send` through the owner's single `SharedPile`
//!    [`WorkspaceDispatch`] carrying the exact `hold_id`, pre-intervention
//!    evidence digests, sanitized argument preview, loopback URL, and
//!    single-hold `--credential-file` path.
//! 4. Automatically revokes and unlinks the single-hold credential when the
//!    hold settles, cancels, expires, or the node stops.

use crate::{
    config::NodeBinding,
    node_store::NodeStore,
    runtime::{ActiveWork, SharedNode, hosted_mcp::HostedMcpAuthority, with_node},
    tool_gate::{PausedCallNotice, ToolBoundaryGate},
    workspace_dispatch::WorkspaceDispatch,
};
use anyhow::{Context, Result, bail};
use faculties::{
    mcp::{Bytes, Faculty},
    out::{Out, Part},
    storage::Storage,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::BTreeSet,
    path::Path,
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::sync::watch;

const POLL_INTERVAL: Duration = Duration::from_millis(25);
const KNOWN_FAMILIES: &[&str] = &["anthropic", "openai", "google", "mistral", "local"];

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImmuneTier2Reviewer {
    /// Active Relations recipient label or 32-hex ID (person or group) to
    /// notify via `message_send`.
    pub to: String,
    /// Provider family of this reviewer (`anthropic`, `openai`, `google`,
    /// `mistral`, or `local`). Never selected when it matches the paused
    /// subject's provider family.
    pub provider_family: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImmuneTier2Config {
    /// Workspace label or 32-hex revision holding `message` and `relations`
    /// where Tier-2 recruitment notices are dispatched.
    pub workspace: String,
    /// Active Relations sender label or 32-hex ID recorded as `from` on
    /// outgoing `message_send` recruitment notices.
    pub from: String,
    /// Ordered list of operator-configured Tier-2 reviewers across provider
    /// families.
    pub reviewers: Vec<ImmuneTier2Reviewer>,
}

impl ImmuneTier2Config {
    pub fn from_json_file(path: &Path) -> Result<Self> {
        if !path.is_absolute() {
            bail!("--immune-tier2-config must be an absolute path");
        }
        let raw = std::fs::read_to_string(path).with_context(|| {
            format!("read immune Tier-2 config {}", path.display())
        })?;
        let cfg: Self = serde_json::from_str(&raw).with_context(|| {
            format!("parse immune Tier-2 config {}", path.display())
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if self.workspace.trim().is_empty() || self.workspace.chars().any(char::is_control) {
            bail!("immune Tier-2 config workspace must be non-empty printable text");
        }
        if self.from.trim().is_empty() || self.from.chars().any(char::is_control) {
            bail!("immune Tier-2 config from must be non-empty printable text");
        }
        if self.reviewers.is_empty() {
            bail!("immune Tier-2 config must list at least one reviewer");
        }
        let mut seen = BTreeSet::new();
        for (idx, reviewer) in self.reviewers.iter().enumerate() {
            let to = reviewer.to.trim();
            if to.is_empty() || to.chars().any(char::is_control) {
                bail!("immune Tier-2 reviewer[{idx}].to must be non-empty printable text");
            }
            if !seen.insert(to.to_ascii_lowercase()) {
                bail!("immune Tier-2 config contains duplicate reviewer target {to:?}");
            }
            let Some(family) = canonical_provider_family(&reviewer.provider_family) else {
                bail!(
                    "immune Tier-2 reviewer[{idx}].provider_family {:?} must be one of {:?}",
                    reviewer.provider_family,
                    KNOWN_FAMILIES
                );
            };
            let _ = family;
        }
        Ok(())
    }
}

/// Normalize a provider or family label (`claude`, `codex`, `agy`, `mistral`,
/// `local`, etc.) into its canonical model family.
pub fn canonical_provider_family(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" | "anthropic" => Some("anthropic"),
        "codex" | "openai" | "gpt" => Some("openai"),
        "agy" | "gemini" | "google" => Some("google"),
        "mistral" | "vibe" => Some("mistral"),
        "local" | "mini" | "nano" | "drive" => Some("local"),
        _ => None,
    }
}

fn subject_persona_name(subject_label: &str) -> &str {
    subject_label
        .split_once(" (")
        .map(|(head, _)| head.trim())
        .unwrap_or_else(|| subject_label.trim())
}

/// Choose the first configured reviewer strictly outside the paused subject's
/// provider family and distinct from the paused subject's persona name.
pub fn select_cross_family_reviewer<'a>(
    reviewers: &'a [ImmuneTier2Reviewer],
    subject_label: &str,
    subject_provider: Option<&str>,
) -> Option<&'a ImmuneTier2Reviewer> {
    let subject_name = subject_persona_name(subject_label);
    let subject_family = subject_provider.and_then(canonical_provider_family);
    let subject_raw_provider = subject_provider.map(|p| p.trim().to_ascii_lowercase());

    reviewers.iter().find(|reviewer| {
        if !subject_name.is_empty() && reviewer.to.trim().eq_ignore_ascii_case(subject_name) {
            return false;
        }
        let reviewer_family = canonical_provider_family(&reviewer.provider_family);
        if let (Some(sf), Some(rf)) = (subject_family, reviewer_family)
            && sf == rf
        {
            return false;
        }
        if let Some(raw) = &subject_raw_provider
            && !raw.is_empty()
            && reviewer.provider_family.trim().eq_ignore_ascii_case(raw)
        {
            return false;
        }
        true
    })
}

fn call_dispatch_json(
    dispatch: &dyn Faculty,
    tool: &str,
    payload: serde_json::Value,
) -> Result<String> {
    let encoded = serde_json::to_vec(&payload)?;
    let mut text = String::new();
    let mut emit = |part: Part| -> Result<()> {
        if let Part::Text { text: chunk } = part {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&chunk);
        }
        Ok(())
    };
    let mut out = Out::new(&mut emit);
    dispatch.call(tool, Bytes::from(encoded), &mut out)?;
    Ok(text)
}

fn format_recruitment_message(
    notice: &PausedCallNotice,
    mcp_url: &str,
    credential_path: &Path,
    reviewer: &ImmuneTier2Reviewer,
) -> String {
    let hold_hex = format!("{:X}", notice.hold_id);
    let subject_hex = format!("{:X}", notice.subject);
    let provider_str = notice
        .subject_provider
        .as_deref()
        .unwrap_or("unknown");
    let trigger_digest = hex::encode(notice.trigger_evidence_digest);
    let args_digest = hex::encode(notice.arguments_digest);
    let cred = credential_path.display();
    format!(
        "Tier-2 cross-family immune review requested (reviewer family: {}).\n\
         - hold_id: {hold_hex}\n\
         - subject: {} ({subject_hex}, provider: {provider_str})\n\
         - paused_tool: {}\n\
         - watcher: {} ({})\n\
         - trigger_evidence_digest: {trigger_digest}\n\
         - arguments_digest: {args_digest}\n\
         - arguments_preview: {}\n\
         - remaining_ms: {}\n\
         - single_hold_credential: {cred}\n\
         Inspect: erlkonig call immune_status --url {mcp_url} --credential-file {cred}\n\
         Decide: erlkonig call immune_decide --url {mcp_url} --credential-file {cred} \
         --json '{{\"hold_id\":\"{hold_hex}\",\"decision\":\"release|quarantine\",\"reviewer\":\"{}\",\"note\":\"...\"}}'",
        reviewer.provider_family,
        notice.subject_label,
        notice.tool_name,
        notice.watcher,
        notice.reason,
        notice.arguments_preview,
        notice.remaining_ms,
        reviewer.to.trim(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn(
    config: ImmuneTier2Config,
    binding: NodeBinding,
    shared_storage: Storage,
    node: SharedNode,
    gate: ToolBoundaryGate,
    hosted_mcp: Arc<HostedMcpAuthority>,
    mcp_url: String,
    activity: ActiveWork,
    stop: watch::Receiver<bool>,
) -> Result<JoinHandle<Result<()>>> {
    config.validate()?;
    let pause_rx = gate.subscribe_pauses();
    let settled_rx = gate.subscribe_settled();
    thread::Builder::new()
        .name("erlkonig-immune-tier2".into())
        .spawn(move || {
            let node_dispatch = node.clone();
            // Deliberately omit `tool_gate` on the recruiter's own internal
            // WorkspaceDispatch so Tier-2 escalation can never self-pause.
            let dispatch = WorkspaceDispatch::with_shared_storage(
                binding,
                shared_storage,
                move || with_node(&node_dispatch, NodeStore::config),
            )?;
            let tracked = activity.faculty(&dispatch);

            let result = (|| -> Result<()> {
                loop {
                    while let Ok(settled_hold) = settled_rx.try_recv() {
                        hosted_mcp.revoke_immune_review_for_hold(settled_hold);
                    }
                    if *stop.borrow() {
                        break;
                    }
                    match pause_rx.recv_timeout(POLL_INTERVAL) {
                        Ok(notice) => {
                            handle_pause(
                                &config,
                                &tracked,
                                &gate,
                                &hosted_mcp,
                                &mcp_url,
                                &notice,
                            );
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                while let Ok(settled_hold) = settled_rx.try_recv() {
                    hosted_mcp.revoke_immune_review_for_hold(settled_hold);
                }
                Ok(())
            })();
            dispatch.finish(result)
        })
        .context("spawn immune Tier-2 recruitment worker")
}

fn handle_pause(
    config: &ImmuneTier2Config,
    dispatch: &dyn Faculty,
    gate: &ToolBoundaryGate,
    hosted_mcp: &HostedMcpAuthority,
    mcp_url: &str,
    notice: &PausedCallNotice,
) {
    if !gate.is_hold_active(notice.hold_id) {
        return;
    }
    let Some(reviewer) = select_cross_family_reviewer(
        &config.reviewers,
        &notice.subject_label,
        notice.subject_provider.as_deref(),
    ) else {
        gate.record_tier2_recruitment_failed(
            notice.subject,
            notice.hold_id,
            format!(
                "no eligible cross-family reviewer for subject {:?} (provider {:?})",
                notice.subject_label, notice.subject_provider
            ),
        );
        return;
    };

    let (review_grant, cred_path) = match hosted_mcp.provision_immune_review(
        notice.hold_id,
        notice.subject,
        reviewer.to.trim(),
    ) {
        Ok(pair) => pair,
        Err(error) => {
            gate.record_tier2_recruitment_failed(
                notice.subject,
                notice.hold_id,
                format!("provision single-hold review credential: {error:#}"),
            );
            return;
        }
    };
    if !gate.is_hold_active(notice.hold_id) {
        hosted_mcp.revoke_immune_review_grant(review_grant);
        return;
    }

    let text = format_recruitment_message(notice, mcp_url, &cred_path, reviewer);
    match call_dispatch_json(
        dispatch,
        "message_send",
        json!({
            "workspace": config.workspace,
            "from": config.from,
            "to": reviewer.to.trim(),
            "text": text,
        }),
    ) {
        Ok(sent) => {
            let note = format!(
                "credential={} sent={}",
                cred_path.display(),
                sent.lines().next().unwrap_or("ok")
            );
            gate.record_tier2_recruited(
                notice.subject,
                notice.hold_id,
                reviewer.to.trim(),
                reviewer.provider_family.trim(),
                note,
            );
        }
        Err(error) => {
            hosted_mcp.revoke_immune_review_grant(review_grant);
            gate.record_tier2_recruitment_failed(
                notice.subject,
                notice.hold_id,
                format!("dispatch recruitment message to {:?}: {error:#}", reviewer.to),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cross_family_selection_excludes_same_family_and_same_subject() {
        let reviewers = vec![
            ImmuneTier2Reviewer {
                to: "reviewer-anthropic".into(),
                provider_family: "anthropic".into(),
            },
            ImmuneTier2Reviewer {
                to: "reviewer-openai".into(),
                provider_family: "openai".into(),
            },
            ImmuneTier2Reviewer {
                to: "reviewer-google".into(),
                provider_family: "google".into(),
            },
        ];

        // Claude subject skips anthropic and picks openai.
        let picked = select_cross_family_reviewer(&reviewers, "worker-a (private)", Some("claude"))
            .expect("openai reviewer selected");
        assert_eq!(picked.to, "reviewer-openai");

        // Codex subject picks anthropic.
        let picked = select_cross_family_reviewer(&reviewers, "worker-b (private)", Some("codex"))
            .expect("anthropic reviewer selected");
        assert_eq!(picked.to, "reviewer-anthropic");

        // Subject whose persona matches the first non-matching-family reviewer skips self too.
        let picked = select_cross_family_reviewer(
            &reviewers,
            "reviewer-anthropic (private)",
            Some("codex"),
        )
        .expect("google reviewer selected after skipping self and same-family");
        assert_eq!(picked.to, "reviewer-google");

        // Single same-family reviewer fails closed (None).
        let same_only = vec![ImmuneTier2Reviewer {
            to: "other-claude".into(),
            provider_family: "anthropic".into(),
        }];
        assert!(select_cross_family_reviewer(&same_only, "worker-a (private)", Some("claude")).is_none());
    }

    #[test]
    fn config_validation_rejects_bad_families_and_duplicates() {
        let valid = ImmuneTier2Config {
            workspace: "private".into(),
            from: "node-sender".into(),
            reviewers: vec![
                ImmuneTier2Reviewer {
                    to: "peer-a".into(),
                    provider_family: "openai".into(),
                },
                ImmuneTier2Reviewer {
                    to: "peer-b".into(),
                    provider_family: "google".into(),
                },
            ],
        };
        valid.validate().expect("valid config");

        let mut bad_family = valid.clone();
        bad_family.reviewers[0].provider_family = "unknown-vendor".into();
        assert!(bad_family.validate().is_err());

        let mut dup_target = valid.clone();
        dup_target.reviewers[1].to = "PEER-A".into();
        assert!(dup_target.validate().is_err());

        let mut empty = valid;
        empty.reviewers.clear();
        assert!(empty.validate().is_err());
    }
}
