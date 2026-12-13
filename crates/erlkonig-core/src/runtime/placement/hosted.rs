//! Hosted provider process ownership for the node's placement worker.

mod process;

use super::super::spawn_delivery::{self, SpawnDelivery};
use anyhow::{Context, Result, ensure};
use faculties::spawn::{
    ChildExit, ChildSpec, Commit, FeedEnd, HostKey, LaunchConfig, LaunchRequest, Placement,
    Provider, RealiseRequest, Realised, Refusal, Spawn, given_name, next_context_due, unit_for,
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

use self::process::{Process, Reaped, Stop, claim, scope_idle, supervise};

fn scope(name: &str) -> Result<String> {
    given_name(name)?;
    Ok(format!("{}.scope", unit_for(name)))
}

/// The two names share the existing Faculty launch lock. An old user service
/// and a hosted scope must both be idle before the node offers a launch.
fn vacant(spawn: &Spawn, name: &str) -> Result<bool> {
    let scope = scope(name)?;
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

/// Only process handles, cancellation and pending end observations live
/// here. Run and conversation identity stay in Spawn's native collection.
#[derive(Default)]
pub(super) struct Children {
    live: Vec<Active>,
    recovered: bool,
    /// The node's own delivery for the fed children it parents.
    delivery: Option<Arc<SpawnDelivery>>,
}

impl Drop for Children {
    fn drop(&mut self) {
        self.cancel();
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
    child: Child,
    _owner: File,
}

enum Child {
    Running(JoinHandle<Result<Reaped>>),
    Reaped(ExitStatus),
    NotStarted(String),
    Lost,
}

impl Active {
    fn cancel(&self) {
        let _ = self.stop.set(Stop::Cancelled);
    }

    fn ready(&mut self, wait: bool) -> bool {
        if matches!(&self.child, Child::Running(child) if wait || child.is_finished()) {
            let Child::Running(worker) = std::mem::replace(&mut self.child, Child::Lost) else {
                unreachable!("worker just matched");
            };
            match worker.join() {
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

impl Children {
    pub(super) fn with_delivery(delivery: Option<Arc<SpawnDelivery>>) -> Self {
        let mut children = Self::default();
        children.delivery = delivery;
        children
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

    pub(super) fn recover(&mut self, spawn: &Spawn, launch: &LaunchConfig) -> Result<()> {
        if self.recovered {
            return Ok(());
        }
        let mut waiting = false;
        for ended in spawn.unfinished()? {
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

    pub(super) fn reconcile(&mut self, spawn: &Spawn, placements: &[&Placement]) -> Vec<String> {
        self.fence_unplaced(placements);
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
    ) -> Result<Realised> {
        let launch = &provision.launch;
        let unit = scope(&request.name)?;
        let in_use = || {
            Ok(Realised::Refused(Refusal::AlreadyRunning {
                unit: unit.clone(),
                state: "in use".to_owned(),
            }))
        };
        if self.busy(&request.name) {
            return in_use();
        }
        let Some(owner) = claim(&launch.state_dir, &unit)? else {
            self.recovered = false;
            return in_use();
        };
        if !vacant(spawn, &request.name)? {
            return in_use();
        }
        // A busy child keeps the binary selected at its commit. Resolve only
        // after acquiring the launch lock and before rendering any scripts.
        let pinned;
        let (spawn, launch) = if self.delivery.is_some() {
            let config = provision.hosted_launch()?;
            pinned = (
                provision.spawn(spawn.storage().clone(), config.clone()),
                config,
            );
            (&pinned.0, &pinned.1)
        } else {
            (spawn, launch)
        };
        let committed = match spawn.commit(&LaunchRequest::Realise(request))? {
            Commit::Refused(refusal @ Refusal::AlreadyRealised { .. }) => {
                let view = spawn.show(&placement.name)?;
                let Some(previous) = view.runs.last() else {
                    return Ok(Realised::Refused(refusal));
                };
                if previous.parent_owned && previous.parent_host == [host] && !previous.ended() {
                    // A second node may have committed after our startup scan.
                    // Its lease or scope still has to clear before recovery.
                    self.recovered = false;
                }
                if !previous.parent_owned || next_context_due(&view, previous.id, host).is_err() {
                    return Ok(Realised::Refused(refusal));
                }
                spawn.commit(&LaunchRequest::Next {
                    name: placement.name.clone(),
                    after: previous.id,
                })?
            }
            committed => committed,
        };
        let mut launched = match committed {
            Commit::Committed(launched) => launched,
            Commit::Refused(refusal) => return Ok(Realised::Refused(refusal)),
            Commit::AlreadyStarted(run) => {
                return Ok(Realised::Refused(Refusal::AlreadyRealised { run }));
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
                        name: &launched.name,
                        run,
                        persona: launched.persona,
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
        let started = launched
            .child
            .take()
            .context("committed hosted run has no child")
            .and_then(|spec| start_provider(spawn, launch, spec, &unit, delivery));
        match started {
            Ok((stop, worker)) => {
                self.live.push(Active {
                    name: placement.name.clone(),
                    run,
                    declaration: placement.declaration,
                    stop,
                    child: Child::Running(worker),
                    _owner: owner,
                });
                Ok(Realised::Started(launched))
            }
            Err(error) => {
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
        // The resource scope's user-manager connection is transport state.
        for name in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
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
            child: Child::Running(worker),
            _owner: owner,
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

fn open_log(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?)
}
