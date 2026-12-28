//! Hosted provider process ownership for the node's placement worker.

mod process;

use super::super::hosted_mcp::HostedMcpAuthority;
use super::super::spawn_delivery::{self, SpawnDelivery};
use crate::workspace::Workspace;
use anyhow::{Context, Result, ensure};
use faculties::spawn::declaration::Rights;
use faculties::spawn::{
    ChildExit, ChildSpec, Commit, FeedEnd, HostKey, HostedMcp, LaunchConfig, LaunchRequest,
    Placement, Provider, RealiseRequest, Realised, Refusal, Spawn, require_zooid_name, next_context_due,
    unit_for,
};
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    process::{ExitStatus, Stdio},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};
use triblespace::core::id::Id;

use self::process::{OwnerLock, Process, Reaped, Stop, claim, scope_idle, supervise};

fn scope(name: &str) -> Result<String> {
    require_zooid_name(name)?;
    Ok(format!("{}.scope", unit_for(name)))
}

/// The two names share the existing Faculty launch lock. On Linux, an old
/// user service and a hosted scope must both be idle before the node offers a
/// launch; on non-Linux Unix (macOS), there is no systemd service layer and
/// cross-process ownership is enforced by the flock lease in `claim`.
fn vacant(spawn: &Spawn, name: &str) -> Result<bool> {
    let scope = scope(name)?;
    #[cfg(target_os = "linux")]
    {
        let state = spawn.unit_state(&unit_for(name))?;
        if matches!(state.trim(), "inactive" | "failed") {
            return scope_idle(&scope);
        }
        ensure!(
            faculties::spawn::operations::is_running(&state),
            "unexpected legacy provider state for {name}: {state:?}"
        );
        Ok(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = spawn;
        scope_idle(&scope)
    }
}

pub(super) struct RealiseOutcome {
    pub(super) realised: Realised,
    /// The zooid's latest run ended lost and is not due a next context
    /// ([`next_context_due`]), with why: left for a person.
    pub(super) lost_run: Option<(Id, String)>,
    /// True when occupancy came from an external lock/unit/scope rather than
    /// a tracked child of this `Children` instance, so vacancy changes outside
    /// the pile and quiet caching must keep polling.
    pub(super) external_busy: bool,
}

/// Only process handles, cancellation and pending end observations live
/// here. Run and conversation identity stay in Spawn's native collection.
pub(super) struct HostedMcpSession {
    pub(super) url: String,
    pub(super) authority: Arc<HostedMcpAuthority>,
    pub(super) workspace: Arc<dyn Fn() -> Result<Workspace> + Send + Sync>,
    pub(super) extra_workspaces: Arc<dyn Fn() -> Result<Vec<(String, Workspace)>> + Send + Sync>,
}

#[derive(Default)]
pub(super) struct Children {
    live: Vec<Active>,
    recovered: bool,
    /// The node's own delivery for the fed children it parents.
    delivery: Option<Arc<SpawnDelivery>>,
    /// The node's own hosted MCP endpoint and per-run grant authority.
    hosted_mcp: Option<HostedMcpSession>,
}

impl Drop for Children {
    fn drop(&mut self) {
        self.cancel();
        if let Some(session) = &self.hosted_mcp {
            session.authority.revoke_all();
        }
        for child in &mut self.live {
            child.ready(true);
        }
    }
}

struct Active {
    name: String,
    run: Id,
    declaration: Id,
    stop: Arc<OnceLock<Stop>>,
    hosted_mcp: Option<Arc<HostedMcpAuthority>>,
    child: Child,
    _owner: OwnerLock,
}

enum Child {
    Running(JoinHandle<Result<Reaped>>),
    Reaped(ExitStatus),
    NotStarted(String),
    Lost,
}

impl Active {
    fn revoke_mcp(&self) {
        if let Some(authority) = &self.hosted_mcp {
            authority.revoke(self.run);
        }
    }

    fn cancel(&self) {
        // Revoke at the run fence immediately, before waiting for reap or settlement.
        self.revoke_mcp();
        let _ = self.stop.set(Stop::Cancelled);
    }

    fn ready(&mut self, wait: bool) -> bool {
        if matches!(&self.child, Child::Running(child) if wait || child.is_finished()) {
            let Child::Running(worker) = std::mem::replace(&mut self.child, Child::Lost) else {
                unreachable!("worker just matched");
            };
            let joined = worker.join();
            // Revoke immediately upon exit/reap, even if settlement later fails
            // and retains this child in `live`.
            self.revoke_mcp();
            match joined {
                Ok(Ok(reaped)) => {
                    if let Some(error) = &reaped.input_problem {
                        eprintln!("Zooid {} run {:x} input: {error:#}", self.name, self.run);
                    }
                    match &reaped.oom_killed {
                        Ok(Some(true)) => eprintln!(
                            "Zooid {} run {:x}: scope reported an OOM kill",
                            self.name, self.run
                        ),
                        Err(error) => {
                            eprintln!("Zooid {} run {:x}: {error:#}", self.name, self.run)
                        }
                        _ => (),
                    }
                    self.child = Child::Reaped(reaped.status);
                }
                Ok(Err(error)) => eprintln!(
                    "Zooid {} run {:x} process custody: {error:#}",
                    self.name, self.run
                ),
                Err(_) => eprintln!(
                    "Zooid {} run {:x} process owner panicked",
                    self.name, self.run
                ),
            }
        }
        !matches!(self.child, Child::Running(_))
    }
}

/// What the pile says about runs a pause has just settled.
pub(super) fn ended_runs(
    spawn: &Spawn,
    runs: Vec<(String, Id)>,
) -> Result<Vec<super::StoppedRun>> {
    runs.into_iter()
        .map(|(name, id)| {
            let view = spawn.show(&name)?;
            let returns = view
                .runs
                .iter()
                .any(|run| run.id == id && run.ended() && run.parent_stopped);
            Ok(super::StoppedRun {
                name,
                run: Some(format!("{id:x}")),
                returns: Some(returns),
            })
        })
        .collect()
}

impl Children {
    pub(super) fn with_services(
        delivery: Option<Arc<SpawnDelivery>>,
        hosted_mcp: Option<HostedMcpSession>,
    ) -> Self {
        Self {
            live: Vec::new(),
            recovered: false,
            delivery,
            hosted_mcp,
        }
    }

    /// Run `run` of `name` ends, before its fence: its delivery profile
    /// dispatches nothing more until a successor binds. Until this holds,
    /// the run's end is not recorded.
    fn end(&self, name: &str, run: Id) -> Result<()> {
        match &self.delivery {
            Some(delivery) => delivery
                .end(name, run)
                .with_context(|| format!("retiring {name}'s delivery profile")),
            None => Ok(()),
        }
    }

    pub(super) fn runs(&self) -> Vec<(String, Id)> {
        self.live
            .iter()
            .map(|child| (child.name.clone(), child.run))
            .collect()
    }

    fn busy(&self, name: &str) -> bool {
        self.live.iter().any(|child| child.name == name)
    }

    pub(super) fn cancel(&self) {
        for child in &self.live {
            child.cancel();
        }
    }

    /// First request wins. A declaration or placement fault may have
    /// already fenced this run. The supervisor decides whether the
    /// provider is still running when it observes the request.
    pub(super) fn stop_for_shutdown(&self) {
        for child in &self.live {
            child.revoke_mcp();
            let _ = child.stop.set(Stop::Shutdown);
        }
    }

    fn fence_unplaced(&self, placements: &[&Placement]) {
        for child in &self.live {
            if !placements
                .iter()
                .any(|p| p.name == child.name && p.declaration == child.declaration)
            {
                child.cancel();
            }
        }
    }

    pub(super) fn recover(
        &mut self,
        spawn: &Spawn,
        launch: &LaunchConfig,
        maintenance_enabled: bool,
    ) -> Result<()> {
        if self.recovered {
            return Ok(());
        }
        let mut waiting = false;
        for ended in super::retry_incomplete_with_prepare(spawn, maintenance_enabled, || {
            spawn.unfinished()
        })? {
            if self.busy(&ended.name) {
                continue;
            }
            let Some(_owner) = claim(&launch.state_dir, &scope(&ended.name)?)? else {
                waiting = true;
                continue;
            };
            if !vacant(spawn, &ended.name)? {
                waiting = true;
                continue;
            }
            if let Some(session) = &self.hosted_mcp {
                session.authority.cleanup_stale_credential(&ended.name, ended.run);
            }
            self.end(&ended.name, ended.run)?;
            let finished = spawn.finish(&ended.name, ended.run, ChildExit::Lost)?;
            ensure!(
                finished.next.is_none(),
                "unknown exit authorized another context for {:x}",
                ended.run
            );
        }
        self.recovered = !waiting;
        Ok(())
    }

    pub(super) fn needs_attention(&mut self) -> bool {
        !self.recovered || self.live.iter_mut().any(|child| child.ready(false))
    }

    pub(super) fn set_incomplete(&self, incomplete: bool) {
        if let Some(session) = &self.hosted_mcp {
            session.authority.set_incomplete(incomplete);
        }
    }

    pub(super) fn reconcile(&mut self, spawn: &Spawn, placements: &[&Placement]) -> Vec<String> {
        self.fence_unplaced(placements);
        self.set_incomplete(false);
        self.finish_ready(spawn, false)
    }

    pub(super) fn finish(&mut self, spawn: &Spawn) -> Result<()> {
        self.cancel();
        let problems = self.finish_ready(spawn, true);
        ensure!(problems.is_empty(), "{}", problems.join("\n"));
        Ok(())
    }

    fn finish_ready(&mut self, spawn: &Spawn, wait: bool) -> Vec<String> {
        let mut problems = Vec::new();
        let delivery = self.delivery.clone();
        self.live.retain_mut(|child| {
            if !child.ready(wait) {
                return true;
            }
            let result = (|| {
                let exit = match &child.child {
                    Child::Reaped(exit) => ChildExit::from_status(*exit),
                    Child::NotStarted(error) => ChildExit::NotStarted {
                        error: error.clone(),
                    },
                    Child::Lost => {
                        ensure!(
                            vacant(spawn, &child.name)?,
                            "the previous scope is still populated"
                        );
                        ChildExit::Lost
                    }
                    Child::Running(_) => unreachable!("process is ready to settle"),
                };
                // The next placement iteration reads the now-recorded end
                // and revalidates the exact predecessor before opening it.
                // Before the fence: the run's grant is retired once a bind in
                // progress has published, and a successor's own bind resumes
                // it, with this binding as its predecessor.
                if let Some(delivery) = &delivery {
                    delivery
                        .end(&child.name, child.run)
                        .with_context(|| format!("retiring {}'s delivery profile", child.name))?;
                }
                spawn.finish(&child.name, child.run, exit)?;
                Ok::<_, anyhow::Error>(())
            })();
            if let Err(error) = result {
                problems.push(format!("{} run {:x}: {error:#}", child.name, child.run));
                return true;
            }
            false
        });
        problems
    }
}

impl Children {
    pub(super) fn realise(
        &mut self,
        spawn: &Spawn,
        provision: &super::PlacementExecutor,
        host: HostKey,
        placement: &Placement,
        request: RealiseRequest,
        maintenance_enabled: bool,
    ) -> Result<RealiseOutcome> {
        let launch = &provision.launch;
        let unit = scope(&request.name)?;
        let in_use = |external_busy| {
            Ok(RealiseOutcome {
                realised: Realised::Refused(Refusal::AlreadyRunning {
                    unit: unit.clone(),
                    state: "in use".to_owned(),
                }),
                lost_run: None,
                external_busy,
            })
        };
        if self.busy(&request.name) {
            return in_use(false);
        }
        let Some(owner) = claim(&launch.state_dir, &unit)? else {
            self.recovered = false;
            return in_use(true);
        };
        if !vacant(spawn, &request.name)? {
            return in_use(true);
        }
        // A busy child keeps the binary selected at its commit. Resolve only
        // after acquiring the launch lock and before rendering any scripts.
        // Hosted MCP failures fail closed before commit; never fall back to
        // standalone `faculties mcp` or a node bearer.
        let rights = self
            .hosted_mcp
            .as_ref()
            .map(|_| {
                super::retry_incomplete_with_prepare(spawn, maintenance_enabled, || {
                    Rights::for_placement(spawn.storage(), placement)
                })
            })
            .transpose()?;
        ensure!(
            rights.is_some() || placement.launch.rights.is_none(),
            "restricted declarations require scoped MCP"
        );
        let (hosted_mcp_spec, hosted_workspace, hosted_extra_workspaces) = match &self.hosted_mcp {
            Some(session) => {
                let bridge = provision.resolve_mcp_bridge()?;
                let workspace = (session.workspace)()?;
                let rights = rights.as_ref().context("missing run authority")?;
                let access = rights
                    .access(&workspace.routes)
                    .context("no access to hosted workspace")?;
                let extra: Vec<_> = (session.extra_workspaces)()?
                    .into_iter()
                    .filter_map(|(name, ws)| rights.access(&ws.routes).map(|a| (name, (ws, a))))
                    .collect();
                let extra_servers = extra.iter().map(|(name, _)| name.clone()).collect();
                (
                    Some(HostedMcp {
                        program: bridge,
                        url: session.url.clone(),
                        credential_dir: session.authority.credential_dir().to_path_buf(),
                        extra_servers,
                    }),
                    Some((workspace, access)),
                    extra,
                )
            }
            None => (None, None, Vec::new()),
        };
        let pinned;
        let (spawn, launch) = if self.delivery.is_some() || hosted_mcp_spec.is_some() {
            let config = provision.hosted_launch(hosted_mcp_spec)?;
            pinned = (
                provision.spawn(spawn.storage().clone(), config.clone()),
                config,
            );
            (&pinned.0, &pinned.1)
        } else {
            (spawn, launch)
        };
        let committed = match super::retry_prewrite_incomplete_with_prepare(
            spawn,
            maintenance_enabled,
            || spawn.commit(&LaunchRequest::Realise(request.clone())),
        )? {
            Commit::Refused(refusal @ Refusal::AlreadyRealised { .. }) => {
                let view = super::retry_incomplete_with_prepare(spawn, maintenance_enabled, || {
                    spawn.show(&placement.name)
                })?;
                let Some(previous) = view.runs.last() else {
                    return Ok(RealiseOutcome {
                        realised: Realised::Refused(refusal),
                        lost_run: None,
                        external_busy: false,
                    });
                };
                if previous.parent_owned && previous.parent_host == [host] && !previous.ended() {
                    // A second node may have committed after our startup scan.
                    // Its lease or scope still has to clear before recovery.
                    self.recovered = false;
                }
                let due = if previous.parent_owned {
                    next_context_due(&view, previous.id, host).map(drop)
                } else {
                    Err("its node does not parent it".to_owned())
                };
                if let Err(why) = due {
                    let lost_run = (placement.pending.is_none()
                        && previous.ended()
                        && previous.result.iter().any(|res| res == "lost"))
                    .then_some((previous.id, why));
                    return Ok(RealiseOutcome {
                        realised: Realised::Refused(refusal),
                        lost_run,
                        external_busy: false,
                    });
                }
                match super::retry_prewrite_incomplete_with_prepare(
                    spawn,
                    maintenance_enabled,
                    || {
                        spawn.commit(&LaunchRequest::Next {
                            name: placement.name.clone(),
                            after: previous.id,
                        })
                    },
                ) {
                    Ok(committed) => committed,
                    Err(error) => {
                        if super::prewrite_incomplete_read(&error) {
                            let _ = spawn.notify_next_context_error(
                                &placement.name,
                                previous.id,
                                &error,
                            );
                        }
                        return Err(error);
                    }
                }
            }
            committed => committed,
        };
        let mut launched = match committed {
            Commit::Committed(launched) => launched,
            Commit::Refused(refusal) => {
                return Ok(RealiseOutcome {
                    realised: Realised::Refused(refusal),
                    lost_run: None,
                    external_busy: false,
                });
            }
            Commit::AlreadyStarted(run) => {
                return Ok(RealiseOutcome {
                    realised: Realised::Refused(Refusal::AlreadyRealised { run }),
                    lost_run: None,
                    external_busy: false,
                });
            }
        };
        let run = launched.run;
        // A fed child the node delivers to: its profile is provisioned
        // before any process exists. One that cannot be provisioned still
        // runs, undelivered, and says why.
        let delivery = match (&self.delivery, launched.provider, &launched.child) {
            (Some(delivery), provider, Some(spec)) if spec.fed => {
                let provisioned = (|| {
                    let root = match provider {
                        Provider::Agy => launch.agy_home(&launched.name),
                        Provider::Codex => launch.state_dir.clone(),
                        Provider::Claude => launch.claude_projects.clone().context(
                            "claimed Claude delivery needs its transcript projects root",
                        )?,
                        provider => anyhow::bail!(
                            "claimed delivery has no recipient locator for {provider:?}"
                        ),
                    };
                    delivery.provision(&spawn_delivery::Child {
                        zooid: Path::new(&launch.spawn),
                        zooid_args: &launch.spawn_args,
                        name: &launched.name,
                        run,
                        persona: launched.persona,
                        addressed_only: placement.launch.addressed_only,
                        provider,
                        transcript_root: &root,
                    })
                })();
                match provisioned {
                    Ok(_) => Some(delivery.clone()),
                    Err(error) => {
                        eprintln!(
                            "Zooid {} run {run:x}: its delivery profile was not provisioned, \
                             so nothing is delivered to it: {error:#}",
                            launched.name
                        );
                        None
                    }
                }
            }
            _ => None,
        };
        let mcp_authority = self.hosted_mcp.as_ref().map(|s| s.authority.clone());
        let launched_provider = format!("{:?}", launched.provider).to_ascii_lowercase();
        let provisioned_mcp = match (&self.hosted_mcp, hosted_workspace) {
            (Some(session), Some((workspace, access))) => session
                .authority
                .provision_scoped_with_provider(
                    &launched.name,
                    launched.persona,
                    run,
                    Some(launched_provider.as_str()),
                    workspace,
                    access,
                )
                .and_then(|_| {
                    for (server, (extra_ws, extra_access)) in hosted_extra_workspaces {
                        session.authority.provision_server_scoped_with_provider(
                            &launched.name,
                            launched.persona,
                            run,
                            Some(launched_provider.as_str()),
                            &server,
                            extra_ws,
                            extra_access,
                        )?;
                    }
                    Ok(())
                }),
            (Some(_), None) => Err(anyhow::anyhow!(
                "hosted MCP session had no resolved workspace binding"
            )),
            (None, _) => Ok(()),
        };
        let started = provisioned_mcp.and_then(|()| {
            launched
                .child
                .take()
                .context("committed hosted run has no child")
                .and_then(|spec| {
                    start_provider(spawn, launch, spec, &unit, delivery, mcp_authority.clone())
                })
        });
        match started {
            Ok((stop, worker)) => {
                self.live.push(Active {
                    name: placement.name.clone(),
                    run,
                    declaration: placement.declaration,
                    stop,
                    hosted_mcp: mcp_authority,
                    child: Child::Running(worker),
                    _owner: owner,
                });
                Ok(RealiseOutcome {
                    realised: Realised::Started(launched),
                    lost_run: None,
                    external_busy: false,
                })
            }
            Err(error) => {
                // Guard the commit-to-start gap: revoke before recording NotStarted
                // or pushing into `live` on settlement failure.
                if let Some(authority) = &mcp_authority {
                    authority.revoke(run);
                }
                let why = format!("{error:#}");
                if let Err(failure) = spawn.finish(
                    &placement.name,
                    run,
                    ChildExit::NotStarted { error: why.clone() },
                ) {
                    self.live.push(Active {
                        name: placement.name.clone(),
                        run,
                        declaration: placement.declaration,
                        stop: Arc::new(OnceLock::from(Stop::Cancelled)),
                        hosted_mcp: mcp_authority,
                        child: Child::NotStarted(why),
                        _owner: owner,
                    });
                    return Err(error.context(format!("recording start failure: {failure:#}")));
                }
                Err(error)
            }
        }
    }
}

fn start_provider(
    spawn: &Spawn,
    launch: &LaunchConfig,
    spec: ChildSpec,
    unit: &str,
    delivery: Option<Arc<SpawnDelivery>>,
    hosted_mcp: Option<Arc<HostedMcpAuthority>>,
) -> Result<(Arc<OnceLock<Stop>>, JoinHandle<Result<Reaped>>)> {
    ensure!(
        spec.unit == unit,
        "the committed child uses {} instead of {unit}",
        spec.unit
    );
    let mut process = Process::prepare(unit, &spec.memory_max, |command| {
        command
            .arg(&spec.program)
            .args(&spec.args)
            .current_dir(&spec.workdir)
            .env_clear()
            .env("HOME", &launch.real_home);
        // Preserve Linux user-manager transport vars and macOS temp/user vars.
        #[cfg(target_os = "linux")]
        let inherited = ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"];
        #[cfg(target_os = "macos")]
        let inherited = ["TMPDIR", "USER", "LOGNAME"];
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let inherited: [&str; 0] = [];
        for name in inherited {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        if !spec.fed {
            command.stdin(Stdio::null());
        }
        command
            .stdout(open_log(&spec.log)?)
            .stderr(open_log(&spec.log)?);
        Ok(())
    })?;
    // Scope admission can block on systemd. Recheck the exact workspace's
    // write authority before we allow the command to cross that boundary.
    super::require_placement_write(spawn)?;
    let pid = process.id();
    let stop = Arc::new(OnceLock::new());
    let stop_worker = stop.clone();
    let spawn = spawn.clone();
    let name = spec.name.clone();
    let (ready, launched) = std::sync::mpsc::sync_channel(1);
    let worker = std::thread::Builder::new()
        .name(format!("hosted-{:x}", spec.run))
        .spawn(move || {
            let started = process.start();
            ready.send(
                started
                    .as_ref()
                    .map(|_| ())
                    .map_err(|error| format!("{error:#}")),
            )?;
            started?;
            struct RevokeOnExit(Option<Arc<HostedMcpAuthority>>, Id);
            impl Drop for RevokeOnExit {
                fn drop(&mut self) {
                    if let Some(authority) = &self.0 {
                        authority.revoke(self.1);
                    }
                }
            }
            let _revoke_on_exit = RevokeOnExit(hosted_mcp, spec.run);
            let context_over = AtomicBool::new(false);
            supervise(
                process,
                &stop_worker,
                spec.grace,
                |pipe, fence| {
                    let request = spec.feed_request(Duration::from_secs(1));
                    let end = match &delivery {
                        // The run's own provider names its conversation; the
                        // node binds it while the run holds custody.
                        Some(delivery) => spawn.feed_until_observed(
                            &request,
                            pipe,
                            fence,
                            &mut |run, conversation| {
                                let binding = delivery.bind(&spec.name, run, conversation)?;
                                eprintln!(
                                    "Zooid {} run {run:x} is delivered to as conversation \
                                     {conversation} (binding {binding:x}).",
                                    spec.name
                                );
                                Ok(())
                            },
                        )?,
                        None => spawn.feed_until(&request, pipe, fence)?,
                    };
                    context_over.store(records_outlived_input(end), Ordering::Release);
                    Ok(())
                },
                || {
                    if let Err(error) = spawn.parent_stopped(&spec.name, spec.run) {
                        eprintln!(
                            "Zooid {} run {:x}: recording shutdown failed, so it may not \
                             come back by itself: {error:#}",
                            spec.name, spec.run
                        );
                    }
                },
                || {
                    if context_over.load(Ordering::Acquire) && stop_worker.get().is_none() {
                        spawn.outlived_input(&spec.name, spec.run)?;
                    }
                    Ok(())
                },
            )
        })?;
    match launched.recv() {
        Ok(Ok(())) => {
            eprintln!(
                "Zooid {} uses node-owned provider PID {pid} in {unit}.",
                name
            );
            Ok((stop, worker))
        }
        Ok(Err(error)) => {
            let _ = worker.join();
            anyhow::bail!("{error}");
        }
        Err(error) => {
            let _ = worker.join();
            Err(error).context("provider owner stopped before reporting startup")
        }
    }
}

fn records_outlived_input(end: FeedEnd) -> bool {
    matches!(end, FeedEnd::ContextOver | FeedEnd::TurnFailed)
}

/// A live child with no provider process or scope behind it, for the
/// placement loop's decisions about running children. Its worker runs until
/// the returned sender is dropped; drop the sender before the `Children`.
#[cfg(test)]
impl Children {
    pub(super) fn fixture_live(
        &mut self,
        name: &str,
        run: Id,
        declaration: Id,
        owner: File,
    ) -> Result<std::sync::mpsc::Sender<()>> {
        use std::os::unix::process::ExitStatusExt;
        let (release, released) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::Builder::new()
            .name(format!("fixture-{run:x}"))
            .spawn(move || {
                let _ = released.recv();
                Ok(Reaped {
                    status: ExitStatus::from_raw(0),
                    oom_killed: Ok(None),
                    input_problem: None,
                })
            })?;
        self.live.push(Active {
            name: name.to_owned(),
            run,
            declaration,
            stop: Arc::new(OnceLock::new()),
            hosted_mcp: None,
            child: Child::Running(worker),
            _owner: OwnerLock::from_file(owner),
        });
        Ok(release)
    }

    /// `None` if no child named `name` is live; otherwise whether the node
    /// has asked it to stop (fenced, or stopped for shutdown).
    pub(super) fn fixture_stopping(&self, name: &str) -> Option<bool> {
        self.live
            .iter()
            .find(|child| child.name == name)
            .map(|child| child.stop.get().is_some())
    }
}

#[cfg(test)]
mod outlived_tests {
    use super::*;

    #[test]
    fn turn_failed_and_context_over_record_outlived_input() {
        assert!(records_outlived_input(FeedEnd::ContextOver));
        assert!(records_outlived_input(FeedEnd::TurnFailed));
        assert!(!records_outlived_input(FeedEnd::Stopped));
        assert!(!records_outlived_input(FeedEnd::Despawned));
        assert!(!records_outlived_input(FeedEnd::AgentGone));
    }
}

#[cfg(test)]
mod hosted_mcp_fence_tests {
    use super::*;
    use crate::node_store::NodeStore;
    use faculties::mcp::http::ScopedAuth;
    use std::sync::mpsc;
    use triblespace::core::{id::genid, signing_key_file};

    fn test_workspace(dir: &Path) -> Workspace {
        let pile = dir.join("node.pile");
        std::fs::File::create(&pile).unwrap();
        let key = dir.join("node.key");
        let signer = signing_key_file::init(&key).unwrap();
        let mut store = NodeStore::open(&pile, signer).unwrap();
        let view = store.config().unwrap();
        let id = store.create_workspace(&view, "FenceWS").unwrap();
        let view = store.config().unwrap();
        let ws = view.workspace(id).unwrap().unwrap();
        store.close().unwrap();
        ws
    }

    #[test]
    fn fence_unplaced_and_shutdown_revoke_still_running_child_before_reap_or_settlement() {
        let dir = tempfile::tempdir().unwrap();
        let ws = test_workspace(dir.path());
        let authority = Arc::new(HostedMcpAuthority::new(dir.path().join("hosted-mcp")));
        let run = *genid();
        let cred = authority
            .provision("still-running", *genid(), run, ws)
            .unwrap();
        let token = std::fs::read_to_string(&cred).unwrap();
        assert_eq!(authority.authenticate(&token), Some(run));
        assert!(cred.exists());

        let (release_tx, release_rx) = mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            let _ = release_rx.recv();
            Ok(Reaped {
                status: std::process::Command::new("/bin/sh")
                    .args(["-c", "exit 0"])
                    .status()
                    .unwrap(),
                input_problem: None,
                oom_killed: Ok(None),
            })
        });
        let owner_lock = OpenOptions::new()
            .create(true)
            .write(true)
            .open(dir.path().join("owner.lock"))
            .unwrap();
        let mut children = Children::with_services(
            None,
            Some(HostedMcpSession {
                url: "http://127.0.0.1:41234/".into(),
                authority: authority.clone(),
                workspace: Arc::new(|| anyhow::bail!("unused")),
                extra_workspaces: Arc::new(|| Ok(Vec::new())),
            }),
        );
        // Bind sender after `children` so unwind disconnects the channel before `Children::drop` joins.
        let release_tx = release_tx;
        children.live.push(Active {
            name: "still-running".into(),
            run,
            declaration: *genid(),
            stop: Arc::new(OnceLock::new()),
            hosted_mcp: Some(authority.clone()),
            child: Child::Running(worker),
            _owner: OwnerLock::from_file(owner_lock),
        });

        // Fence while the child worker is STILL running (neither reaped nor settled).
        children.fence_unplaced(&[]);
        assert_eq!(children.live.len(), 1, "child has not been reaped or settled yet");
        assert!(!authority.is_active(run), "grant must be revoked immediately at cancel fence");
        assert_eq!(authority.authenticate(&token), None, "bearer must fail immediately");
        assert!(!cred.exists(), "per-run credential file must be unlinked at cancel fence");

        release_tx.send(()).unwrap();
        assert!(children.live[0].ready(true));
        children.live.clear();
    }

    #[test]
    fn ready_revokes_on_exit_even_before_settlement_and_drop_revokes_all() {
        let dir = tempfile::tempdir().unwrap();
        let ws = test_workspace(dir.path());
        let authority = Arc::new(HostedMcpAuthority::new(dir.path().join("hosted-mcp")));
        let run_exit = *genid();
        let cred_exit = authority
            .provision("exit-child", *genid(), run_exit, ws.clone())
            .unwrap();
        let run_shut = *genid();
        let cred_shut = authority
            .provision("shut-child", *genid(), run_shut, ws)
            .unwrap();

        let worker_exit = std::thread::spawn(|| {
            Ok(Reaped {
                status: std::process::Command::new("/bin/sh")
                    .args(["-c", "exit 0"])
                    .status()
                    .unwrap(),
                input_problem: None,
                oom_killed: Ok(None),
            })
        });
        let (tx, rx) = mpsc::channel::<()>();
        let worker_shut = std::thread::spawn(move || {
            let _ = rx.recv();
            Ok(Reaped {
                status: std::process::Command::new("/bin/sh")
                    .args(["-c", "exit 0"])
                    .status()
                    .unwrap(),
                input_problem: None,
                oom_killed: Ok(None),
            })
        });
        let lock1 = OpenOptions::new().create(true).write(true).open(dir.path().join("l1")).unwrap();
        let lock2 = OpenOptions::new().create(true).write(true).open(dir.path().join("l2")).unwrap();
        let mut children = Children::with_services(
            None,
            Some(HostedMcpSession {
                url: "http://127.0.0.1:41234/".into(),
                authority: authority.clone(),
                workspace: Arc::new(|| anyhow::bail!("unused")),
                extra_workspaces: Arc::new(|| Ok(Vec::new())),
            }),
        );
        // Bind sender after `children` so unwind disconnects the channel before `Children::drop` joins.
        let tx = tx;
        children.live.push(Active {
            name: "exit-child".into(),
            run: run_exit,
            declaration: *genid(),
            stop: Arc::new(OnceLock::new()),
            hosted_mcp: Some(authority.clone()),
            child: Child::Running(worker_exit),
            _owner: OwnerLock::from_file(lock1),
        });
        children.live.push(Active {
            name: "shut-child".into(),
            run: run_shut,
            declaration: *genid(),
            stop: Arc::new(OnceLock::new()),
            hosted_mcp: Some(authority.clone()),
            child: Child::Running(worker_shut),
            _owner: OwnerLock::from_file(lock2),
        });

        // Reaping exit-child revokes its grant immediately, before any settlement runs.
        assert!(children.live[0].ready(true));
        assert!(!authority.is_active(run_exit));
        assert!(!cred_exit.exists());
        // shut-child is still active until stop_for_shutdown!
        assert!(authority.is_active(run_shut));
        assert!(cred_shut.exists());

        children.stop_for_shutdown();
        assert!(!authority.is_active(run_shut), "stop_for_shutdown must revoke before reap");
        assert!(!cred_shut.exists());

        tx.send(()).unwrap();
        drop(children);
    }
}

fn open_log(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?)
}
