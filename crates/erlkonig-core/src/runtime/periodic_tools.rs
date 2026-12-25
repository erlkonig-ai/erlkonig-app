//! In-process periodic Faculty tool runner sharing the Erlkönig owner's single
//! open `SharedPile`.
//!
//! Replaces external systemd timer + shell wrapper loops (`teams-pull.sh`,
//! `provider-status.sh`, and any future periodic hosted tool call) with one
//! `Runtime`-owned worker thread executing configured tools directly through
//! `WorkspaceDispatch`. Operator-supplied configuration only; replicated facts
//! never provision or alter periodic jobs.

use super::{SharedNode, update, with_node};
use crate::{
    active_work::ActiveWork,
    code_analyze::RustcAnalyzerConfig,
    config::NodeBinding,
    loaded_faculty::WorkspaceFacultyRuntime,
    node_store::NodeStore,
    rust_faculty::RustDepKit,
    status::{PeriodicToolStatus, Status},
    tool_gate::ToolBoundaryGate,
    workspace_dispatch::WorkspaceDispatch,
};
use anyhow::{Context, Result, bail, ensure};
use faculties::{mcp::Faculty, out::Out, storage::Storage};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    sync::{Arc, Mutex, RwLock},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

const MAX_ERROR_CHARS: usize = 240;

fn default_empty_object() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPeriodicToolsConfig {
    jobs: Vec<RawPeriodicToolJob>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPeriodicToolJob {
    name: String,
    workspace: String,
    tool: String,
    #[serde(default = "default_empty_object")]
    arguments: serde_json::Value,
    every_secs: u64,
    #[serde(default)]
    initial_delay_secs: u64,
}

/// One host-owned periodic Faculty tool invocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PeriodicToolJob {
    pub name: String,
    pub workspace: String,
    pub tool: String,
    pub arguments: serde_json::Value,
    pub every_secs: u64,
    pub initial_delay_secs: u64,
    #[serde(skip)]
    interval_override: Option<Duration>,
    #[serde(skip)]
    initial_delay_override: Option<Duration>,
}

impl PeriodicToolJob {
    pub fn new(
        name: impl Into<String>,
        workspace: impl Into<String>,
        tool: impl Into<String>,
        arguments: serde_json::Value,
        every_secs: u64,
    ) -> Self {
        Self {
            name: name.into(),
            workspace: workspace.into(),
            tool: tool.into(),
            arguments,
            every_secs,
            initial_delay_secs: 0,
            interval_override: None,
            initial_delay_override: None,
        }
    }

    pub fn with_initial_delay_secs(mut self, secs: u64) -> Self {
        self.initial_delay_secs = secs;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_durations(mut self, interval: Duration, initial_delay: Duration) -> Self {
        self.interval_override = Some(interval);
        self.initial_delay_override = Some(initial_delay);
        self
    }

    fn interval(&self) -> Duration {
        self.interval_override
            .unwrap_or_else(|| Duration::from_secs(self.every_secs))
    }

    fn initial_delay(&self) -> Duration {
        self.initial_delay_override
            .unwrap_or_else(|| Duration::from_secs(self.initial_delay_secs))
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(!self.name.trim().is_empty(), "periodic tool job name is required");
        ensure!(
            !self.workspace.trim().is_empty(),
            "periodic tool job {:?}: workspace is required",
            self.name
        );
        ensure!(
            !self.tool.trim().is_empty(),
            "periodic tool job {:?}: tool is required",
            self.name
        );
        let obj = self.arguments.as_object().with_context(|| {
            format!(
                "periodic tool job {:?}: arguments must be a JSON object",
                self.name
            )
        })?;
        ensure!(
            !obj.contains_key("workspace"),
            "periodic tool job {:?}: arguments must not contain reserved \"workspace\" key",
            self.name
        );
        ensure!(
            self.every_secs >= 1 || self.interval_override.is_some_and(|d| !d.is_zero()),
            "periodic tool job {:?}: every_secs must be at least 1",
            self.name
        );
        Ok(())
    }
}

/// Operator-supplied configuration for the in-process periodic tool runner.
/// Replicated facts never provision or alter this configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PeriodicToolsConfig {
    pub jobs: Vec<PeriodicToolJob>,
}

impl PeriodicToolsConfig {
    pub fn from_json_file(path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "periodic-tools config path must be absolute: {}",
            path.display()
        );
        let raw = fs::read_to_string(path)
            .with_context(|| format!("read periodic-tools config {}", path.display()))?;
        let parsed: RawPeriodicToolsConfig = serde_json::from_str(&raw)
            .with_context(|| format!("parse periodic-tools config {}", path.display()))?;
        let config = Self {
            jobs: parsed
                .jobs
                .into_iter()
                .map(|j| PeriodicToolJob {
                    name: j.name,
                    workspace: j.workspace,
                    tool: j.tool,
                    arguments: j.arguments,
                    every_secs: j.every_secs,
                    initial_delay_secs: j.initial_delay_secs,
                    interval_override: None,
                    initial_delay_override: None,
                })
                .collect(),
        };
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.jobs.is_empty(),
            "periodic-tools config requires at least one job"
        );
        let mut names = BTreeSet::new();
        for job in &self.jobs {
            job.validate()?;
            if !names.insert(job.name.as_str()) {
                bail!("duplicate periodic tool job name {:?}", job.name);
            }
        }
        Ok(())
    }
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn truncate_error(error: &anyhow::Error) -> String {
    let raw = format!("{error:#}");
    let single_line: String = raw
        .chars()
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .collect();
    if single_line.chars().count() <= MAX_ERROR_CHARS {
        single_line
    } else {
        let mut out: String = single_line.chars().take(MAX_ERROR_CHARS).collect();
        out.push('…');
        out
    }
}

struct JobState {
    job: PeriodicToolJob,
    next_due: Instant,
    status: PeriodicToolStatus,
}

impl JobState {
    fn new(job: PeriodicToolJob, now: Instant) -> Self {
        let next_due = now + job.initial_delay();
        let status = PeriodicToolStatus {
            name: job.name.clone(),
            tool: job.tool.clone(),
            workspace: job.workspace.clone(),
            every_secs: job.every_secs,
            runs: 0,
            ok: 0,
            errors: 0,
            last_ok_at: None,
            last_error_at: None,
            last_error: None,
        };
        Self {
            job,
            next_due,
            status,
        }
    }
}

fn publish_status(status: &Arc<Mutex<Status>>, states: &[JobState]) {
    let snapshot: Vec<PeriodicToolStatus> = states.iter().map(|s| s.status.clone()).collect();
    update(status, |s| s.periodic_tools = snapshot);
}

fn invoke_job(
    node: &SharedNode,
    dispatch: &impl Faculty,
    job: &PeriodicToolJob,
) -> Result<()> {
    let workspace = with_node(node, |node| {
        node.config()?
            .select_workspace(&job.workspace)
            .with_context(|| format!("select workspace {:?}", job.workspace))
    })?;
    let mut map = job
        .arguments
        .as_object()
        .cloned()
        .unwrap_or_default();
    map.insert(
        "workspace".to_owned(),
        serde_json::Value::String(format!("{:X}", workspace.id)),
    );
    let payload = serde_json::to_vec(&serde_json::Value::Object(map))
        .context("serialize periodic tool arguments")?;
    // Discard tool output text so private content (e.g. Teams messages) is
    // never printed or logged by the runner.
    dispatch.call(&job.tool, payload.into(), &mut Out::new(&mut |_| Ok(())))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn(
    config: PeriodicToolsConfig,
    binding: NodeBinding,
    shared_storage: Storage,
    node: SharedNode,
    faculty_runtime: Arc<WorkspaceFacultyRuntime>,
    rust_dep_kits: Arc<RwLock<BTreeMap<String, RustDepKit>>>,
    rustc_analyzer: Arc<RwLock<Option<RustcAnalyzerConfig>>>,
    tool_gate: Option<ToolBoundaryGate>,
    activity: ActiveWork,
    mut stop: watch::Receiver<bool>,
    status: Arc<Mutex<Status>>,
) -> Result<JoinHandle<Result<()>>> {
    config.validate()?;
    thread::Builder::new()
        .name("erlkonig-periodic-tools".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .context("build periodic-tools timer runtime")?;
            let node_dispatch = node.clone();
            let mut dispatch = WorkspaceDispatch::with_shared_storage(
                binding,
                shared_storage,
                move || with_node(&node_dispatch, NodeStore::config),
            )?
            .with_loaded_faculty_runtime(faculty_runtime)
            .with_rust_dep_kits(rust_dep_kits)
            .with_rustc_analyzer(rustc_analyzer);
            if let Some(gate) = tool_gate {
                dispatch = dispatch.with_tool_gate(gate);
            }
            let tracked = activity.faculty(&dispatch);

            let start = Instant::now();
            let mut states: Vec<JobState> = config
                .jobs
                .into_iter()
                .map(|job| JobState::new(job, start))
                .collect();
            publish_status(&status, &states);

            let result = (|| -> Result<()> {
                loop {
                    if *stop.borrow() {
                        break;
                    }
                    let Some(earliest) = states.iter().map(|s| s.next_due).min() else {
                        break;
                    };
                    let now = Instant::now();
                    if earliest > now {
                        let wait = earliest.saturating_duration_since(now);
                        let stopped = rt.block_on(async {
                            tokio::select! {
                                biased;
                                _ = stop.changed() => true,
                                _ = tokio::time::sleep(wait) => *stop.borrow(),
                            }
                        });
                        if stopped {
                            break;
                        }
                    }

                    let check_now = Instant::now();
                    for state in &mut states {
                        if *stop.borrow() {
                            break;
                        }
                        if state.next_due > check_now {
                            continue;
                        }
                        let outcome = invoke_job(&node, &tracked, &state.job);
                        let ts = unix_now_secs();
                        state.status.runs = state.status.runs.saturating_add(1);
                        match outcome {
                            Ok(()) => {
                                state.status.ok = state.status.ok.saturating_add(1);
                                state.status.last_ok_at = Some(ts);
                                state.status.last_error = None;
                            }
                            Err(error) => {
                                state.status.errors = state.status.errors.saturating_add(1);
                                state.status.last_error_at = Some(ts);
                                state.status.last_error = Some(truncate_error(&error));
                            }
                        }
                        state.next_due = Instant::now() + state.job.interval();
                    }
                    publish_status(&status, &states);
                }
                Ok(())
            })();

            dispatch.finish(result)
        })
        .context("spawn periodic-tools worker")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        init,
        paths::Layout,
        pile_upgrade::StartupControl,
        runtime::Runtime,
        transport::client_cli,
        workspace::Workspace,
    };
    use serde_json::json;
    use triblespace::core::collection::CollectionStoreExt;

    #[test]
    fn config_validation_rejects_malformed_inputs_and_accepts_valid_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("periodic.json");

        assert!(PeriodicToolsConfig::from_json_file(Path::new("relative.json")).is_err());

        for bad in [
            json!({ "jobs": [] }),
            json!({ "jobs": [{ "name": "", "workspace": "private", "tool": "goals_list", "every_secs": 10 }] }),
            json!({ "jobs": [{ "name": "a", "workspace": "private", "tool": "goals_list", "every_secs": 0 }] }),
            json!({ "jobs": [{ "name": "a", "workspace": "private", "tool": "goals_list", "every_secs": 10, "arguments": [] }] }),
            json!({ "jobs": [{ "name": "a", "workspace": "private", "tool": "goals_list", "every_secs": 10, "arguments": { "workspace": "private" } }] }),
            json!({ "jobs": [
                { "name": "dup", "workspace": "private", "tool": "goals_list", "every_secs": 10 },
                { "name": "dup", "workspace": "private", "tool": "goals_list", "every_secs": 20 }
            ]}),
            json!({ "jobs": [{ "name": "a", "workspace": "private", "tool": "goals_list", "every_secs": 10, "extra": 1 }] }),
        ] {
            fs::write(&file, serde_json::to_vec(&bad).unwrap()).unwrap();
            assert!(
                PeriodicToolsConfig::from_json_file(&file).is_err(),
                "expected invalid config to fail: {bad}"
            );
        }

        let good = json!({
            "jobs": [
                {
                    "name": "teams-pull",
                    "workspace": "private",
                    "tool": "teams_pull",
                    "arguments": {},
                    "every_secs": 300,
                    "initial_delay_secs": 180
                },
                {
                    "name": "provider-status",
                    "workspace": "private",
                    "tool": "quota_provider_status",
                    "arguments": { "host": "sky" },
                    "every_secs": 1800
                }
            ]
        });
        fs::write(&file, serde_json::to_vec(&good).unwrap()).unwrap();
        let parsed = PeriodicToolsConfig::from_json_file(&file).unwrap();
        assert_eq!(parsed.jobs.len(), 2);
        assert_eq!(parsed.jobs[0].name, "teams-pull");
        assert_eq!(parsed.jobs[0].initial_delay_secs, 180);
        assert_eq!(parsed.jobs[1].arguments, json!({ "host": "sky" }));
        assert_eq!(parsed.jobs[1].initial_delay_secs, 0);
    }

    #[test]
    fn runtime_runs_periodic_tools_isolates_errors_and_reports_via_config_inspect() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let layout = Layout::new(root.join("node"));
        fs::create_dir(&layout.dir)?;
        let signer = init::prepare(&layout.bootstrap()).map_err(anyhow::Error::msg)?;

        // Seed one enrolled "private" workspace with Goals and Quota routes
        // and an ephemeral loopback MCP port so the test never collides with a
        // running owner on the default port.
        {
            let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
            let port = listener.local_addr()?.port();
            drop(listener);

            let mut store = NodeStore::open(&layout.default_pile(), signer.clone())?;
            let policy = faculties::collection_names::private_policy(signer.verifying_key());
            let mut ws = Workspace::new("private");
            for (role, label) in faculties::collection_names::table() {
                let col = store
                    .pile
                    .collection(&format!("scratch {label}"), policy.clone())?;
                ws.routes.insert(role, col.handle());
            }
            let view = store.config()?;
            let mut settings = view.settings()?;
            settings.mcp_port = port;
            settings.maintenance_enabled = false;
            store.put_settings(&view, &settings)?;
            let view = store.config()?;
            store.put_workspace(&view, &ws)?;
            store.close()?;
        }

        let config = PeriodicToolsConfig {
            jobs: vec![
                PeriodicToolJob::new("healthy-goals", "private", "goals_list", json!({}), 1)
                    .with_durations(Duration::from_millis(60), Duration::ZERO),
                PeriodicToolJob::new("missing-tool", "private", "no_such_tool_ever", json!({}), 1)
                    .with_durations(Duration::from_millis(60), Duration::ZERO),
            ],
        };

        let control = StartupControl::new(false).with_periodic_tools(config);
        let mut runtime = Runtime::start_controlled(&layout, &control)?;

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let status = runtime.status();
            let healthy = status.periodic_tools.iter().find(|j| j.name == "healthy-goals");
            let broken = status.periodic_tools.iter().find(|j| j.name == "missing-tool");
            if let (Some(h), Some(b)) = (healthy, broken)
                && h.ok >= 2
                && b.errors >= 1
            {
                assert_eq!(h.errors, 0, "healthy job should have 0 errors: {h:?}");
                assert!(h.last_ok_at.is_some());
                assert!(h.last_error.is_none());
                assert_eq!(b.ok, 0);
                assert!(b.last_error_at.is_some());
                assert!(
                    b.last_error
                        .as_deref()
                        .is_some_and(|e| e.contains("no_such_tool_ever")),
                    "unexpected error text: {:?}",
                    b.last_error
                );
                break;
            }
            if Instant::now() > deadline {
                let snapshot = runtime.status().periodic_tools;
                let _ = runtime.finish();
                bail!("periodic tools did not reach expected counts: {snapshot:?}");
            }
            thread::sleep(Duration::from_millis(30));
        }

        // Verify live config_inspect reports periodic_tools cleanly.
        let mcp_url = runtime.status().mcp_url.context("missing mcp_url")?;
        let mut out = Vec::new();
        let parsed = client_cli::parse(vec![
            "call".into(),
            "config_inspect".into(),
            "--data-dir".into(),
            layout.dir.clone().into(),
            "--url".into(),
            mcp_url.clone().into(),
            "--output".into(),
            "json".into(),
        ])?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let ok = rt.block_on(async {
            let mut client = crate::transport::client::Client::connect(&layout, &mcp_url).await?;
            let res =
                client_cli::execute_with_io(&mut client, &parsed, std::io::empty(), &mut out).await;
            client.close().await;
            res
        })?;
        assert!(ok);
        let envelope: serde_json::Value = serde_json::from_slice(&out)?;
        let inspected: serde_json::Value =
            serde_json::from_str(envelope["content"][0]["text"].as_str().unwrap())?;
        let reported = inspected["runtime"]["periodic_tools"]
            .as_array()
            .context("config_inspect missing runtime.periodic_tools")?;
        assert_eq!(reported.len(), 2, "{reported:?}");
        assert!(reported.iter().any(|j| j["name"] == "healthy-goals" && j["ok"].as_u64().unwrap_or(0) >= 2));
        assert!(reported.iter().any(|j| j["name"] == "missing-tool" && j["errors"].as_u64().unwrap_or(0) >= 1));

        let stop_started = Instant::now();
        runtime.finish()?;
        assert!(
            stop_started.elapsed() < Duration::from_secs(5),
            "runtime shutdown took too long: {:?}",
            stop_started.elapsed()
        );
        Ok(())
    }
}
