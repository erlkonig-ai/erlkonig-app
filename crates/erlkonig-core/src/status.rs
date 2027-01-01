//! In-memory application status. The UI never guesses liveness from another PID.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceState {
    #[default]
    Starting,
    Running,
    Stopping,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupFailure {
    EndpointShutdownFailed,
    EndpointShutdownTimeout,
    StoreCloseFailed,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct NodeStatus {
    pub pile: String,
    pub key: String,
    /// The active identity: the legacy key, or H, the typed /38 endpoint
    /// handle, on a switched node.
    pub node_id: Option<String>,
    /// A switched node's placement name, the retained Ed25519 public key: a
    /// name only, never an identity or authority. Absent before the switch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    pub bound_sockets: Vec<String>,
    pub maintenance_enabled: bool,
    /// The relay URLs the node's settings give its sync endpoint (the app
    /// default while unset); empty means relays off.
    #[serde(default)]
    pub relays: Vec<String>,
    /// The `iroh-mesh` seed invites configured for this node's sync endpoint;
    /// empty means the peer-layer mesh is off.
    #[serde(default)]
    pub mesh_seeds: Vec<String>,
    pub sync_running: bool,
    /// Elapsed since the controller first observed this sync outage.
    #[serde(default)]
    pub sync_off_secs: Option<u64>,
    #[serde(default)]
    pub sync_alert_active: bool,
    pub maintenance_running: bool,
    pub services: ServiceState,
    /// The initiating cancellation, kept independently of session/cleanup errors.
    pub stop_reason: Option<String>,
    /// A replacement stopped before readiness; the original cause stays above.
    pub retry_stop_reason: Option<String>,
    pub cleanup_failures: Vec<CleanupFailure>,
    pub retry_pending: bool,
    pub problem: Option<String>,
    pub transfer_bytes: u64,
    pub maintenance_publications: u64,
    pub sessions_started: u64,
    /// Collections named by grants to this node that wait in the sync
    /// daemon's memory for their descriptor (`blake3:` handles). Published by
    /// native grant exchange; nothing is fetched or enrolled by listing them.
    pub grants_waiting: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Status {
    pub running: bool,
    pub node_id: Option<String>,
    pub mcp_url: Option<String>,
    pub problem: Option<String>,
    pub warnings: Vec<String>,
    /// Profile and delivery worker errors, independently of configuration
    /// warnings and the health of other recipients or services. The serialized
    /// field name is retained for existing status readers.
    pub codex_delivery_problems: Vec<String>,
    pub sync_collections: usize,
    pub maintenance_targets: usize,
    /// Rules roots this node evaluates: routed by a current workspace and
    /// admitting this node as a writer. Evaluation follows maintenance.
    #[serde(default)]
    pub rule_roots: usize,
    /// Routed rules roots this node does not evaluate, each with its reason.
    #[serde(default)]
    pub rule_roots_skipped: Vec<String>,
    /// Commits of concluded facts published by this node's evaluators.
    #[serde(default)]
    pub rule_publications: u64,
    /// App-owned reconciliation, index maintenance and executing Faculty calls.
    /// Overlapping scopes count independently; idle service loops do not count.
    pub active_work: usize,
    /// Actual payload bytes transferred. Connection/idle events never advance it.
    pub transfer_bytes: u64,
    pub maintenance_publications: u64,
    pub node: NodeStatus,
    pub config_generation: u64,
    pub config_problem: Option<String>,
    pub metrics_problem: Option<String>,
    pub health_reporting_problem: Option<String>,
    pub sync_telemetry_problem: Option<String>,
    /// Per-root evaluation failures; evaluation never stops the session.
    #[serde(default)]
    pub rules_problem: Option<String>,
    /// Failure of the locally provisioned declaration executor.
    pub zooid_placement_problem: Option<String>,
    /// True when the provisioned zooid workspace itself is unavailable,
    /// superseded, drained, or missing placement WRITE authority (distinct
    /// from per-zooid problems such as occupied local model slots).
    #[serde(default)]
    pub zooid_placement_provision_lost: bool,
    /// Count of standing zooids on this host currently blocked behind a run
    /// that ended `lost` (distinct from occupied local model slots).
    #[serde(default)]
    pub zooid_placement_lost_runs: usize,
    /// The last launch the executor observed. Presence does not imply liveness.
    pub last_zooid_start: Option<ZooidStart>,
    /// Service-event persistence is separate from periodic counter samples.
    /// A successful sample must not erase a lost failure diagnostic.
    pub service_events_problem: Option<String>,
    /// Maintenance targets a switched node leaves without upkeep, each with
    /// its reason (no keyed MERGE or DERIVE, or an attachment kind without a
    /// keyed path): missing index coverage, shown rather than hidden.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_maintained: Vec<String>,
    /// True while the in-process Discord live worker is running.
    #[serde(default)]
    pub discord_live_running: bool,
    #[serde(default)]
    pub room_hearing_running: bool,
    #[serde(default)]
    pub room_hearing_state: String,
    #[serde(default)]
    pub room_hearing_utterances: u64,
    #[serde(default)]
    pub room_hearing_wakes: u64,
    #[serde(default)]
    pub room_hearing_reconnects: u64,
    #[serde(default)]
    pub room_hearing_problem: Option<String>,
    /// The room this owner speaks for and through which body, with its
    /// workspace: one room speaker per (workspace, room).
    #[serde(default)]
    pub room_voice: Option<String>,
    #[serde(default)]
    pub gaze_reflex_running: bool,
    #[serde(default)]
    pub gaze_reflex_state: String,
    #[serde(default)]
    pub gaze_reflex_ticks: u64,
    #[serde(default)]
    pub gaze_reflex_gotos: u64,
    #[serde(default)]
    pub gaze_reflex_holds_attn: u64,
    #[serde(default)]
    pub gaze_reflex_holds_static: u64,
    #[serde(default)]
    pub gaze_reflex_declined_frames: u64,
    #[serde(default)]
    pub gaze_reflex_reconnects: u64,
    #[serde(default)]
    pub gaze_reflex_problem: Option<String>,
    /// Number of unexpected stops/restarts of the in-process Discord live worker.
    #[serde(default)]
    pub discord_live_restarts: u64,
    /// Latest failure/restart diagnostic from the in-process Discord live worker.
    #[serde(default)]
    pub discord_live_problem: Option<String>,
    /// Live health of the in-process Discord speech and hearing workers,
    /// independent of text gateway liveness.
    #[serde(default)]
    pub discord_media: faculties::discord::live::MediaHealthSnapshot,
    /// Status of host-owned periodic Faculty tool jobs running inside this node.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub periodic_tools: Vec<PeriodicToolStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeriodicToolStatus {
    pub name: String,
    pub tool: String,
    pub workspace: String,
    pub every_secs: u64,
    pub runs: u64,
    pub ok: u64,
    pub errors: u64,
    pub last_ok_at: Option<i64>,
    pub last_error_at: Option<i64>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZooidStart {
    pub name: String,
    pub declaration: Option<String>,
    pub run: String,
    pub unit: String,
    pub resumes: Option<String>,
    pub warnings: Vec<String>,
}

impl Status {
    /// Menu width must never depend on diagnostic text.
    pub fn attention_label(&self) -> Option<&'static str> {
        if self.node.services == ServiceState::Stopped {
            return Some(if !self.node.maintenance_enabled {
                "Sync paused"
            } else {
                "Services paused"
            });
        }
        if self.problem.is_some() || self.config_problem.is_some()
            || self.metrics_problem.is_some() || self.service_events_problem.is_some()
            || self.health_reporting_problem.is_some() || self.sync_telemetry_problem.is_some()
            || self.rules_problem.is_some()
            || self.node.problem.is_some() || self.zooid_placement_problem.is_some()
            || !self.codex_delivery_problems.is_empty()
            || self.discord_live_problem.is_some()
            || self.room_hearing_state == "failed"
            || self.gaze_reflex_state == "failed"
            || self.discord_media.any_failed()
        {
            Some("Attention needed")
        } else {
            None
        }
    }

    pub fn summary(&self) -> String {
        let sync = if self.node.services == ServiceState::Stopped {
            "services stopped · Retry services to recover"
        } else if self.node.services == ServiceState::Stopping {
            "services stopping"
        } else if self.node.services == ServiceState::Starting {
            "services starting"
        } else if self.node.sync_running {
            "syncing selected collections"
        } else {
            "sync inactive"
        };
        let mut text = if self.running {
            format!("Running · {sync} · {}", if self.problem.is_none() && self.mcp_url.is_some() {
                "authenticated MCP"
            } else { "MCP unavailable" })
        } else { "Erlkonig is stopped".into() };
        if self.node.maintenance_running {
            text.push_str(" · maintenance running");
        }
        if let Some(reason) = &self.node.stop_reason {
            text.push_str(&format!(" · {reason}"));
        }
        if let Some(reason) = &self.node.retry_stop_reason {
            text.push_str(&format!(" · retry stopped: {reason}"));
        }
        if let Some(problem) = &self.node.problem {
            text.push_str(&format!(" · {problem}"));
        }
        if let Some(problem) = &self.problem {
            text.push_str(&format!(" · Problem: {problem}"));
        }
        if let Some(problem) = &self.config_problem {
            text.push_str(&format!(" · Configuration: {problem}"));
        }
        if let Some(problem) = &self.metrics_problem {
            text.push_str(&format!(" · metrics could not be saved: {problem}"));
        }
        if let Some(problem) = &self.health_reporting_problem {
            text.push_str(&format!(" · health report could not be saved: {problem}"));
        }
        if let Some(problem) = &self.sync_telemetry_problem {
            text.push_str(&format!(" · sync telemetry could not be saved: {problem}"));
        }
        if let Some(problem) = &self.zooid_placement_problem {
            text.push_str(&format!(" · Zooid placement: {problem}"));
        }
        if let Some(problem) = &self.service_events_problem {
            text.push_str(&format!(" · service diagnostics could not be saved: {problem}"));
        }
        if let Some(problem) = &self.rules_problem {
            text.push_str(&format!(" · rules: {problem}"));
        }
        if let Some(problem) = &self.discord_live_problem {
            text.push_str(&format!(" · discord: {problem}"));
        }
        if self.room_hearing_state == "failed" {
            if let Some(problem) = &self.room_hearing_problem { text.push_str(&format!(" · room hearing: {problem}")); }
        }
        if self.gaze_reflex_state == "failed" {
            if let Some(problem) = &self.gaze_reflex_problem { text.push_str(&format!(" · gaze reflex: {problem}")); }
        }
        for (label, state) in [
            ("discord speech", &self.discord_media.speech),
            ("discord hearing", &self.discord_media.hearing),
        ] {
            match state {
                faculties::discord::live::MediaWorkerState::Disabled => {}
                faculties::discord::live::MediaWorkerState::Loading => {
                    text.push_str(&format!(" · {label} loading"));
                }
                faculties::discord::live::MediaWorkerState::Ready { .. } => {
                    text.push_str(&format!(" · {label} ready"));
                }
                faculties::discord::live::MediaWorkerState::Failed { error } => {
                    text.push_str(&format!(" · {label} failed: {error}"));
                }
            }
        }
        for problem in &self.codex_delivery_problems {
            text.push_str(&format!(" · {problem}"));
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_attention_is_short_and_absent_during_normal_operation() {
        let mut status = Status::default();
        for services in [ServiceState::Starting, ServiceState::Running] {
            status.node.services = services;
            assert_eq!(status.attention_label(), None);
        }
        status.node.services = ServiceState::Stopped;
        status.node.problem = Some("a very long diagnostic that must not be a menu title".into());
        assert_eq!(status.attention_label(), Some("Sync paused"));
        status.node.maintenance_enabled = true;
        assert_eq!(status.attention_label(), Some("Services paused"));
        status.node.services = ServiceState::Running;
        assert_eq!(status.attention_label(), Some("Attention needed"));
        status.node.problem = None;
        status.metrics_problem = Some("metrics failed".into());
        assert_eq!(status.attention_label(), Some("Attention needed"));
        status.metrics_problem = None;
        status.config_problem = Some("configuration failed".into());
        assert_eq!(status.attention_label(), Some("Attention needed"));
    }

    #[test]
    fn concurrent_failures_do_not_hide_stopped_service_diagnostics() {
        let status = Status {
            running: true, mcp_url: Some("http://127.0.0.1:1/".into()),
            config_problem: Some("bad config".into()),
            metrics_problem: Some("metrics append failed".into()),
            node: NodeStatus {
                services: ServiceState::Stopped,
                stop_reason: Some("original stop".into()),
                retry_stop_reason: Some("retry guard refused".into()),
                problem: Some("endpoint cleanup failed".into()),
                ..NodeStatus::default()
            }, ..Status::default()
        };
        let text = status.summary();
        for expected in ["services stopped", "authenticated MCP", "original stop",
            "retry guard refused", "endpoint cleanup failed", "bad config", "metrics append failed"] {
            assert!(text.contains(expected), "{text}");
        }
    }

    #[test]
    fn discord_media_failures_surface_in_attention_and_summary_while_text_runs() {
        use faculties::discord::live::MediaWorkerState;
        let mut status = Status::default();
        status.running = true;
        status.node.services = ServiceState::Running;
        status.discord_live_running = true;
        status.discord_media.speech = MediaWorkerState::Ready { detail: None };
        status.discord_media.hearing = MediaWorkerState::Loading;
        assert_eq!(status.attention_label(), None);
        let loading_summary = status.summary();
        assert!(loading_summary.contains("discord speech ready"), "{loading_summary}");
        assert!(loading_summary.contains("discord hearing loading"), "{loading_summary}");

        status.discord_media.hearing = MediaWorkerState::Failed {
            error: "CUDA_ERROR_OUT_OF_MEMORY".to_owned(),
        };
        assert_eq!(status.attention_label(), Some("Attention needed"));
        let failed_summary = status.summary();
        assert!(
            failed_summary.contains("discord hearing failed: CUDA_ERROR_OUT_OF_MEMORY"),
            "{failed_summary}"
        );
    }
}

/// Writes a private sibling then renames. Never follows a pre-existing temp link.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_checked(path, bytes, || Ok(()))
}

/// The callback runs after the private temp file is durable, immediately
/// before rename. It is a cooperative publication boundary, not exclusion of
/// arbitrary external writers. A rejected publication removes its temp file.
pub(crate) fn write_atomic_checked(
    path: &Path,
    bytes: &[u8],
    before_publish: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("no file name"))?;
    let nonce = getrandom::u64().map_err(io::Error::other)?;
    let tmp = path.with_file_name(format!(".{}.tmp-{nonce:x}", name.to_string_lossy()));
    let result = (|| {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        before_publish()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}
