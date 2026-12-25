//! In-process periodic Faculty tool runner sharing the Erlkönig owner's single
//! open `SharedPile`.
//!
//! Replaces external systemd timer + shell wrapper loops (`teams-pull.sh`,
//! `provider-status.sh`, `code-ingest-main.sh`, and any future periodic hosted
//! tool call) with one `Runtime`-owned worker thread executing configured jobs
//! directly through `WorkspaceDispatch`. Operator-supplied configuration only;
//! replicated facts never provision or alter periodic jobs.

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
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, RwLock},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

const MAX_ERROR_CHARS: usize = 240;
const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_GIT_CAPTURE_BYTES: u64 = 64 * 1024;
const MAX_CODE_INGEST_CAPTURE_BYTES: usize = 256 * 1024;

fn default_empty_object() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

fn default_true() -> bool {
    true
}

fn default_origin() -> String {
    "origin".to_owned()
}

fn default_main() -> String {
    "main".to_owned()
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
    #[serde(default)]
    kind: Option<String>,
    // `kind: "tool"` (default) fields:
    #[serde(default)]
    tool: Option<String>,
    #[serde(default)]
    arguments: Option<serde_json::Value>,
    // `kind: "code_ingest_git"` fields:
    #[serde(default)]
    repos: Option<Vec<PathBuf>>,
    #[serde(default)]
    remote: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    refs: Option<Vec<String>>,
    #[serde(default)]
    fetch: Option<bool>,
    #[serde(default)]
    index_on_change: Option<bool>,
    every_secs: u64,
    #[serde(default)]
    initial_delay_secs: u64,
}

/// Action performed on each tick of a [`PeriodicToolJob`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PeriodicJobAction {
    /// Invoke a single hosted Faculty tool with static JSON arguments.
    Tool {
        tool: String,
        arguments: serde_json::Value,
    },
    /// Optionally `git fetch` and resolve `<remote>/<branch>` (or local branch)
    /// across operator-configured Git checkouts, call `code_ingest` directly
    /// over `WorkspaceDispatch`, and run `code_index` once if any repo parsed
    /// new units. Replaces external `code-ingest-main.sh` timers.
    CodeIngestGit {
        repos: Vec<PathBuf>,
        remote: String,
        branch: String,
        refs: Vec<String>,
        fetch: bool,
        index_on_change: bool,
    },
}

/// One host-owned periodic Faculty tool invocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PeriodicToolJob {
    pub name: String,
    pub workspace: String,
    pub tool: String,
    pub arguments: serde_json::Value,
    pub action: PeriodicJobAction,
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
        let tool = tool.into();
        Self {
            name: name.into(),
            workspace: workspace.into(),
            tool: tool.clone(),
            arguments: arguments.clone(),
            action: PeriodicJobAction::Tool { tool, arguments },
            every_secs,
            initial_delay_secs: 0,
            interval_override: None,
            initial_delay_override: None,
        }
    }

    pub fn code_ingest_git(
        name: impl Into<String>,
        workspace: impl Into<String>,
        repos: Vec<PathBuf>,
        remote: impl Into<String>,
        branch: impl Into<String>,
        refs: Vec<String>,
        fetch: bool,
        index_on_change: bool,
        every_secs: u64,
    ) -> Self {
        let remote = remote.into();
        let branch = branch.into();
        let refs = if refs.is_empty() {
            vec![branch.clone()]
        } else {
            refs
        };
        Self {
            name: name.into(),
            workspace: workspace.into(),
            tool: "code_ingest_git".to_owned(),
            arguments: default_empty_object(),
            action: PeriodicJobAction::CodeIngestGit {
                repos,
                remote,
                branch,
                refs,
                fetch,
                index_on_change,
            },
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

    fn tool_label(&self) -> &str {
        match &self.action {
            PeriodicJobAction::Tool { tool, .. } => tool.as_str(),
            PeriodicJobAction::CodeIngestGit { .. } => "code_ingest_git",
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.name.trim().is_empty(),
            "periodic tool job name is required"
        );
        ensure!(
            !self.workspace.trim().is_empty(),
            "periodic tool job {:?}: workspace is required",
            self.name
        );
        ensure!(
            self.every_secs >= 1 || self.interval_override.is_some_and(|d| !d.is_zero()),
            "periodic tool job {:?}: every_secs must be at least 1",
            self.name
        );
        match &self.action {
            PeriodicJobAction::Tool { tool, arguments } => {
                ensure!(
                    !tool.trim().is_empty(),
                    "periodic tool job {:?}: tool is required",
                    self.name
                );
                let obj = arguments.as_object().with_context(|| {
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
            }
            PeriodicJobAction::CodeIngestGit {
                repos,
                remote,
                branch,
                refs,
                fetch,
                ..
            } => {
                ensure!(
                    !repos.is_empty(),
                    "periodic tool job {:?}: code_ingest_git requires at least one repo path",
                    self.name
                );
                for repo in repos {
                    ensure!(
                        repo.is_absolute(),
                        "periodic tool job {:?}: repo path must be absolute: {}",
                        self.name,
                        repo.display()
                    );
                }
                validate_git_token(&self.name, "branch", branch)?;
                if *fetch || !remote.is_empty() {
                    validate_git_token(&self.name, "remote", remote)?;
                }
                for r in refs {
                    ensure!(
                        !r.trim().is_empty() && !r.chars().any(char::is_control),
                        "periodic tool job {:?}: invalid code_ingest ref {:?}",
                        self.name,
                        r
                    );
                }
            }
        }
        Ok(())
    }
}

fn validate_git_token(job_name: &str, field: &str, value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && !value.starts_with('-')
            && !value.chars().any(|c| c.is_whitespace() || c.is_control()),
        "periodic tool job {job_name:?}: invalid git {field} {value:?}"
    );
    Ok(())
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
        let mut jobs = Vec::with_capacity(parsed.jobs.len());
        for j in parsed.jobs {
            let kind = j.kind.as_deref().unwrap_or("tool");
            let job = match kind {
                "tool" => {
                    ensure!(
                        j.repos.is_none()
                            && j.remote.is_none()
                            && j.branch.is_none()
                            && j.refs.is_none()
                            && j.fetch.is_none()
                            && j.index_on_change.is_none(),
                        "periodic tool job {:?}: code_ingest_git fields are not valid for kind \"tool\"",
                        j.name
                    );
                    let tool = j.tool.with_context(|| {
                        format!("periodic tool job {:?}: tool is required", j.name)
                    })?;
                    let arguments = j.arguments.unwrap_or_else(default_empty_object);
                    PeriodicToolJob::new(j.name, j.workspace, tool, arguments, j.every_secs)
                        .with_initial_delay_secs(j.initial_delay_secs)
                }
                "code_ingest_git" => {
                    ensure!(
                        j.tool.is_none() && j.arguments.is_none(),
                        "periodic tool job {:?}: tool/arguments fields are not valid for kind \"code_ingest_git\"",
                        j.name
                    );
                    let repos = j.repos.unwrap_or_default();
                    let fetch = j.fetch.unwrap_or_else(default_true);
                    let remote = j.remote.unwrap_or_else(|| {
                        if fetch {
                            default_origin()
                        } else {
                            String::new()
                        }
                    });
                    let branch = j.branch.unwrap_or_else(default_main);
                    let refs = j.refs.unwrap_or_else(|| vec![branch.clone()]);
                    let index_on_change = j.index_on_change.unwrap_or_else(default_true);
                    PeriodicToolJob::code_ingest_git(
                        j.name,
                        j.workspace,
                        repos,
                        remote,
                        branch,
                        refs,
                        fetch,
                        index_on_change,
                        j.every_secs,
                    )
                    .with_initial_delay_secs(j.initial_delay_secs)
                }
                other => bail!(
                    "periodic tool job {:?}: unsupported kind {:?}",
                    j.name,
                    other
                ),
            };
            jobs.push(job);
        }
        let config = Self { jobs };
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

/// Extract total parsed files reported by `code_ingest` output lines
/// (`"... <N> file(s) seen, <P> parsed, ..."` where `<P>` may contain commas).
fn parsed_files_count(output: &str) -> u64 {
    let mut total = 0u64;
    for line in output.lines() {
        let mut rest = line;
        while let Some(idx) = rest.find(" parsed") {
            let prefix = &rest[..idx];
            if let Some(tok) = prefix.split_whitespace().last() {
                let digits: String = tok.chars().filter(|c| *c != ',').collect();
                if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                    if let Ok(n) = digits.parse::<u64>() {
                        total = total.saturating_add(n);
                    }
                }
            }
            rest = &rest[idx + " parsed".len()..];
        }
    }
    total
}

fn run_git_bounded(
    repo: &Path,
    args: &[&str],
    timeout: Duration,
    stop: &watch::Receiver<bool>,
) -> Result<String> {
    if *stop.borrow() {
        bail!("cancelled before git invocation");
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn git in {}", repo.display()))?;

    let stdout_reader = child.stdout.take().map(|out| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.take(MAX_GIT_CAPTURE_BYTES).read_to_end(&mut buf);
            buf
        })
    });
    let stderr_reader = child.stderr.take().map(|err| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = err.take(MAX_GIT_CAPTURE_BYTES).read_to_end(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().context("poll git child")? {
            break status;
        }
        if *stop.borrow() {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(h) = stdout_reader {
                let _ = h.join();
            }
            if let Some(h) = stderr_reader {
                let _ = h.join();
            }
            bail!("git command cancelled during shutdown");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(h) = stdout_reader {
                let _ = h.join();
            }
            if let Some(h) = stderr_reader {
                let _ = h.join();
            }
            bail!("git {:?} timed out after {}s", args, timeout.as_secs());
        }
        thread::sleep(Duration::from_millis(25));
    };

    let stdout = stdout_reader
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_reader
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    if !status.success() {
        let msg = String::from_utf8_lossy(&stderr).trim().to_owned();
        bail!(
            "git {:?} failed ({}): {}",
            args,
            status,
            if msg.is_empty() { "no stderr" } else { &msg }
        );
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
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
            tool: job.tool_label().to_owned(),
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
    stop: &watch::Receiver<bool>,
) -> Result<()> {
    let workspace = with_node(node, |node| {
        node.config()?
            .select_workspace(&job.workspace)
            .with_context(|| format!("select workspace {:?}", job.workspace))
    })?;
    let ws_hex = format!("{:X}", workspace.id);
    match &job.action {
        PeriodicJobAction::Tool { tool, arguments } => {
            let mut map = arguments.as_object().cloned().unwrap_or_default();
            map.insert("workspace".to_owned(), serde_json::Value::String(ws_hex));
            let payload = serde_json::to_vec(&serde_json::Value::Object(map))
                .context("serialize periodic tool arguments")?;
            // Discard tool output text so private content (e.g. Teams messages) is
            // never printed or logged by the runner.
            dispatch.call(tool, payload.into(), &mut Out::new(&mut |_| Ok(())))
        }
        PeriodicJobAction::CodeIngestGit {
            repos,
            remote,
            branch,
            refs,
            fetch,
            index_on_change,
        } => {
            let mut total_parsed = 0u64;
            let mut failures: Vec<String> = Vec::new();
            for repo in repos {
                if *stop.borrow() {
                    bail!("cancelled during code_ingest_git");
                }
                let label = repo
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| repo.display().to_string());
                let repo_outcome: Result<u64> = (|| {
                    if *fetch {
                        run_git_bounded(
                            repo,
                            &["fetch", "-q", "--", remote, branch],
                            GIT_COMMAND_TIMEOUT,
                            stop,
                        )?;
                    }
                    let revspec = if !remote.is_empty() {
                        format!("refs/remotes/{remote}/{branch}")
                    } else {
                        format!("refs/heads/{branch}")
                    };
                    let sha = run_git_bounded(
                        repo,
                        &["rev-parse", "--verify", "--quiet", &revspec],
                        GIT_COMMAND_TIMEOUT,
                        stop,
                    )?
                    .trim()
                    .to_owned();
                    ensure!(
                        sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()),
                        "unexpected git rev-parse output for {revspec}"
                    );
                    let repo_str = repo
                        .to_str()
                        .with_context(|| format!("non-UTF-8 repo path {}", repo.display()))?;
                    let payload = serde_json::to_vec(&serde_json::json!({
                        "workspace": ws_hex,
                        "dirs": [repo_str],
                        "commit": sha,
                        "refs": refs,
                    }))
                    .context("serialize code_ingest arguments")?;
                    let mut captured = Vec::new();
                    dispatch.call(
                        "code_ingest",
                        payload.into(),
                        &mut Out::new(&mut |part| {
                            if let faculties::out::Part::Text { text } = part
                                && captured.len() < MAX_CODE_INGEST_CAPTURE_BYTES
                            {
                                let remaining = MAX_CODE_INGEST_CAPTURE_BYTES - captured.len();
                                let bytes = text.as_bytes();
                                captured.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
                            }
                            Ok(())
                        }),
                    )?;
                    let rendered = String::from_utf8_lossy(&captured);
                    Ok(parsed_files_count(&rendered))
                })();
                match repo_outcome {
                    Ok(parsed) => total_parsed = total_parsed.saturating_add(parsed),
                    Err(err) => failures.push(format!("{label}: {err:#}")),
                }
            }
            if *index_on_change && total_parsed > 0 && !*stop.borrow() {
                let idx_payload = serde_json::to_vec(&serde_json::json!({
                    "workspace": ws_hex,
                }))
                .context("serialize code_index arguments")?;
                if let Err(err) = dispatch.call(
                    "code_index",
                    idx_payload.into(),
                    &mut Out::new(&mut |_| Ok(())),
                ) {
                    failures.push(format!("code_index: {err:#}"));
                }
            }
            if !failures.is_empty() {
                bail!("{}", failures.join("; "));
            }
            Ok(())
        }
    }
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
                        let outcome = invoke_job(&node, &tracked, &state.job, &stop);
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

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test Author")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test Author")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} in {} failed:\nstdout: {}\nstderr: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    fn call_mcp_text(
        layout: &Layout,
        mcp_url: &str,
        tool: &str,
        workspace: Option<&str>,
        json_args: &str,
    ) -> Result<String> {
        let mut argv: Vec<std::ffi::OsString> = vec![
            "call".into(),
            tool.into(),
            "--data-dir".into(),
            layout.dir.clone().into(),
            "--url".into(),
            mcp_url.into(),
            "--json".into(),
            json_args.into(),
        ];
        if let Some(ws) = workspace {
            argv.push("--workspace".into());
            argv.push(ws.into());
        }
        let parsed = client_cli::parse(argv)?;
        let mut out = Vec::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let ok = rt.block_on(async {
            let mut client = crate::transport::client::Client::connect(layout, mcp_url).await?;
            let res =
                client_cli::execute_with_io(&mut client, &parsed, std::io::empty(), &mut out).await;
            client.close().await;
            res
        })?;
        ensure!(ok, "MCP call {tool} returned non-ok");
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    #[test]
    fn parsed_files_count_handles_grouped_numbers_and_zero() {
        assert_eq!(parsed_files_count(""), 0);
        assert_eq!(
            parsed_files_count("faculties@abc: 625 file(s) seen, 0 parsed, 625 skipped"),
            0
        );
        assert_eq!(
            parsed_files_count("faculties@abc: 625 file(s) seen, 1,234 parsed, 0 skipped"),
            1234
        );
        assert_eq!(
            parsed_files_count(
                "repo_a@111: 10 file(s) seen, 3 parsed, 7 skipped\nrepo_b@222: 20 file(s) seen, 0 parsed, 20 skipped\nrepo_c@333: 5 file(s) seen, 5 parsed, 0 skipped"
            ),
            8
        );
    }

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
            json!({ "jobs": [{ "name": "bad-kind", "workspace": "private", "kind": "unknown", "every_secs": 10 }] }),
            json!({ "jobs": [{ "name": "empty-repos", "workspace": "private", "kind": "code_ingest_git", "repos": [], "every_secs": 10 }] }),
            json!({ "jobs": [{ "name": "rel-repo", "workspace": "private", "kind": "code_ingest_git", "repos": ["relative/repo"], "every_secs": 10 }] }),
            json!({ "jobs": [{ "name": "flag-remote", "workspace": "private", "kind": "code_ingest_git", "repos": ["/abs/repo"], "remote": "--upload-pack=bad", "every_secs": 10 }] }),
            json!({ "jobs": [{ "name": "flag-branch", "workspace": "private", "kind": "code_ingest_git", "repos": ["/abs/repo"], "branch": "-bad", "every_secs": 10 }] }),
            json!({ "jobs": [{ "name": "mixed-fields", "workspace": "private", "kind": "code_ingest_git", "tool": "code_ingest", "repos": ["/abs/repo"], "every_secs": 10 }] }),
            json!({ "jobs": [{ "name": "mixed-tool", "workspace": "private", "tool": "goals_list", "repos": ["/abs/repo"], "every_secs": 10 }] }),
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
                },
                {
                    "name": "code-ingest-main",
                    "workspace": "private",
                    "kind": "code_ingest_git",
                    "repos": ["/srv/repos/faculties", "/srv/repos/triblespace-rs"],
                    "remote": "origin",
                    "branch": "main",
                    "refs": ["main"],
                    "fetch": true,
                    "index_on_change": true,
                    "every_secs": 900,
                    "initial_delay_secs": 30
                }
            ]
        });
        fs::write(&file, serde_json::to_vec(&good).unwrap()).unwrap();
        let parsed = PeriodicToolsConfig::from_json_file(&file).unwrap();
        assert_eq!(parsed.jobs.len(), 3);
        assert_eq!(parsed.jobs[0].name, "teams-pull");
        assert_eq!(parsed.jobs[0].initial_delay_secs, 180);
        assert_eq!(parsed.jobs[1].arguments, json!({ "host": "sky" }));
        assert_eq!(parsed.jobs[1].initial_delay_secs, 0);
        assert_eq!(parsed.jobs[2].tool_label(), "code_ingest_git");
        assert_eq!(parsed.jobs[2].initial_delay_secs, 30);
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

    #[test]
    fn runtime_runs_periodic_code_ingest_git_fetches_indexes_and_isolates_broken_repo() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let layout = Layout::new(root.join("node"));
        fs::create_dir(&layout.dir)?;
        let signer = init::prepare(&layout.bootstrap()).map_err(anyhow::Error::msg)?;

        // Prepare real local bare remote + pusher + watched checkout (good-repo)
        // plus a second healthy repo paired with a missing/broken sibling repo.
        let bare1 = root.join("bare1.git");
        let pusher1 = root.join("pusher1");
        let watched1 = root.join("good-repo");
        fs::create_dir(&bare1)?;
        git_ok(&bare1, &["init", "--bare", "-b", "main"]);
        git_ok(&root, &["clone", bare1.to_str().unwrap(), pusher1.to_str().unwrap()]);
        fs::create_dir_all(pusher1.join("src"))?;
        fs::write(
            pusher1.join("src/lib.rs"),
            "pub fn alpha_periodic_marker() -> u32 { 1 }\n",
        )?;
        git_ok(&pusher1, &["add", "src/lib.rs"]);
        git_ok(&pusher1, &["commit", "-m", "initial alpha"]);
        git_ok(&pusher1, &["push", "origin", "HEAD:main"]);
        git_ok(&root, &["clone", bare1.to_str().unwrap(), watched1.to_str().unwrap()]);

        let bare2 = root.join("bare2.git");
        let watched2 = root.join("sibling-repo");
        let broken_repo = root.join("not-a-git-repo");
        fs::create_dir(&bare2)?;
        fs::create_dir(&broken_repo)?;
        git_ok(&bare2, &["init", "--bare", "-b", "main"]);
        git_ok(&root, &["clone", bare2.to_str().unwrap(), watched2.to_str().unwrap()]);
        fs::create_dir_all(watched2.join("src"))?;
        fs::write(
            watched2.join("src/lib.rs"),
            "pub fn gamma_sibling_marker() -> u32 { 3 }\n",
        )?;
        git_ok(&watched2, &["add", "src/lib.rs"]);
        git_ok(&watched2, &["commit", "-m", "initial gamma"]);
        git_ok(&watched2, &["push", "origin", "HEAD:main"]);

        // Seed isolated offline workspace with all faculty routes.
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
            settings.relays = Some(BTreeSet::new());
            store.put_settings(&view, &settings)?;
            let view = store.config()?;
            store.put_workspace(&view, &ws)?;
            store.close()?;
        }

        let config = PeriodicToolsConfig {
            jobs: vec![
                PeriodicToolJob::code_ingest_git(
                    "code-ingest-main",
                    "private",
                    vec![watched1.clone()],
                    "origin",
                    "main",
                    vec!["main".to_owned()],
                    true,
                    true,
                    1,
                )
                .with_durations(Duration::from_millis(120), Duration::ZERO),
                PeriodicToolJob::code_ingest_git(
                    "code-ingest-partial",
                    "private",
                    vec![broken_repo.clone(), watched2.clone()],
                    "origin",
                    "main",
                    vec!["main".to_owned()],
                    true,
                    true,
                    1,
                )
                .with_durations(Duration::from_millis(200), Duration::ZERO),
            ],
        };

        let control = StartupControl::new(false).with_periodic_tools(config);
        let mut runtime = Runtime::start_controlled(&layout, &control)?;
        let mcp_url = runtime.status().mcp_url.context("missing mcp_url")?;

        // 1. Wait for first healthy pass (alpha ingested + indexed) AND partial isolation pass (gamma ingested despite broken sibling).
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let status = runtime.status();
            let main_job = status.periodic_tools.iter().find(|j| j.name == "code-ingest-main");
            let partial = status
                .periodic_tools
                .iter()
                .find(|j| j.name == "code-ingest-partial");
            if let (Some(m), Some(p)) = (main_job, partial)
                && m.ok >= 2
                && p.errors >= 1
            {
                assert_eq!(m.errors, 0, "main job should have 0 errors: {m:?}");
                assert_eq!(m.tool, "code_ingest_git");
                assert!(
                    p.last_error
                        .as_deref()
                        .is_some_and(|e| e.contains("not-a-git-repo")),
                    "expected broken repo name in error: {:?}",
                    p.last_error
                );
                break;
            }
            if Instant::now() > deadline {
                let snapshot = runtime.status().periodic_tools;
                let _ = runtime.finish();
                bail!("periodic code_ingest_git did not finish initial passes: {snapshot:?}");
            }
            thread::sleep(Duration::from_millis(50));
        }

        let alpha_find = call_mcp_text(
            &layout,
            &mcp_url,
            "code_find",
            Some("private"),
            r#"{"name":"alpha_periodic_marker"}"#,
        )?;
        assert!(
            alpha_find.contains("alpha_periodic_marker"),
            "alpha_periodic_marker missing from code_find: {alpha_find}"
        );
        let gamma_find = call_mcp_text(
            &layout,
            &mcp_url,
            "code_find",
            Some("private"),
            r#"{"name":"gamma_sibling_marker"}"#,
        )?;
        assert!(
            gamma_find.contains("gamma_sibling_marker"),
            "healthy sibling repo must still ingest when broken sibling fails: {gamma_find}"
        );

        // 2. Push a new commit to bare1 from pusher1 without touching watched1;
        // the next periodic tick must fetch origin/main, ingest, and re-index it.
        fs::write(
            pusher1.join("src/lib.rs"),
            "pub fn alpha_periodic_marker() -> u32 { 1 }\npub fn beta_fetched_marker() -> u32 { 2 }\n",
        )?;
        git_ok(&pusher1, &["add", "src/lib.rs"]);
        git_ok(&pusher1, &["commit", "-m", "add beta"]);
        git_ok(&pusher1, &["push", "origin", "HEAD:main"]);

        let fetch_deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let beta_find = call_mcp_text(
                &layout,
                &mcp_url,
                "code_find",
                Some("private"),
                r#"{"name":"beta_fetched_marker"}"#,
            )?;
            if beta_find.contains("beta_fetched_marker") {
                break;
            }
            if Instant::now() > fetch_deadline {
                let _ = runtime.finish();
                bail!("periodic git fetch + code_ingest never surfaced beta_fetched_marker: {beta_find}");
            }
            thread::sleep(Duration::from_millis(100));
        }

        // Verify code_search (lexical index) also sees the newly fetched function.
        let beta_search = call_mcp_text(
            &layout,
            &mcp_url,
            "code_search",
            Some("private"),
            r#"{"query":"beta_fetched_marker"}"#,
        )?;
        assert!(
            beta_search.contains("beta_fetched_marker"),
            "code_index should have indexed newly fetched commit: {beta_search}"
        );

        runtime.finish()?;
        Ok(())
    }
}
