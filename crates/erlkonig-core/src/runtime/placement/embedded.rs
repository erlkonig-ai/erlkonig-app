//! Model-bound declarations in the provisioned workspace. The placement
//! observer owns the workers; the model owner never chooses a storage route.
use super::super::{Status, update};
use crate::loaded_faculty::{self, LoadedFacultyRuntime};
use anyhow::{Context, Result, ensure};
use drive::context::{MemoryConfig, ModelBudget};
use drive::mind::Mind;
use drive::native_faculties::NativeFaculties;
use drive::shell::{Extent, PreparedShell, Shell};
use faculties::mcp::{self, catalog::NativeTools};
use faculties::relations::{ProfileInput, Relations};
use faculties::schemas::{blockdag, spawn as schema};
use faculties::spawn::{
    Exit, HostKey, Launcher, Placed, Placement, Reported, Spawn, declaration::realises_fragment,
    occurrence::started_fragment, settlement_fragment,
};
use faculties::storage::Storage;
use std::sync::{
    Arc, Mutex, OnceLock, Weak,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use triblespace::core::metadata;
use triblespace::core::repo::{StorageFlush, async_store::AcquiringReadControl};
use triblespace::prelude::*;

/// One local, operator-provisioned model selection per node.
pub trait ResidentModel: Send + Sync {
    fn spec(&self) -> Id;
    fn slots(&self) -> usize;
    fn system(&self, name: &str) -> String;
    fn memory_budget(&self) -> Option<(ModelBudget, usize)>;
    /// Optional `(model_root, hidden_width)` pair for resolving and maintaining
    /// `KIND_VISUAL_IMPRESSION_NVFP4` cover memories (`2304` for Mini, `3072` for Nano).
    fn visual_impression_model(&self) -> Option<(Id, usize)> {
        None
    }
    fn folds(&self) -> bool;
    fn tool_presentation(&self) -> drive::tool_index::ToolPresentation {
        drive::tool_index::ToolPresentation::Indexed
    }
    /// Optional scene-change policy for waking a parked resident.
    fn camera_wake(&self) -> Option<drive::perception::CameraWakeConfig> {
        None
    }
    /// Body whose live camera the owner subscribes to for this model.
    fn organ_sender(&self) -> Option<iroh_base::EndpointId> {
        None
    }
    /// Optional Soma HTTP(S) origin attached as ephemeral camera perception (`with_soma`).
    fn soma_url(&self) -> Option<&str> {
        None
    }
    /// Optional in-process Tier-1 prompt-injection watcher sharing this model's weights.
    fn tier1_watcher(&self) -> Option<Arc<dyn crate::tool_gate::Tier1Watcher>> {
        None
    }
    /// Optional in-process stateless gaze prober sharing this model's weights.
    fn gaze_prober(&self) -> Option<Arc<dyn crate::runtime::GazeProber>> {
        None
    }
    /// Whether the placement worker should bind the model on startup so its
    /// embedded Tier-1 watcher is live before any local resident attaches.
    fn eager_bind_for_watcher(&self) -> bool {
        false
    }
    fn bind(&self, stop: ResidentStop) -> Result<Arc<dyn ResidentSessions>>;
}

/// One successful bind serves all compatible prepared contexts.
pub trait ResidentSessions: Send + Sync {
    fn attach(
        &self,
        prepared: PreparedShell,
        stop: ResidentStop,
    ) -> Result<(PreparedShell, Box<dyn Mind>)>;
    /// Start background visual-impression maintenance once the model is bound,
    /// using an independent workspace `Storage` borrow. Called at most once
    /// when [`ResidentModel::visual_impression_model`] is `Some(_)`.
    fn start_visual_impressions(&self, storage: Storage) -> Result<()> {
        storage.finish(Ok(()))
    }
    /// Trigger non-blocking background binding of the shared model owner so an
    /// embedded Tier-1 watcher becomes live without waiting for a resident.
    fn warm_watcher(&self) -> Result<()> {
        Ok(())
    }
    /// Persist a consented learning resident's changed experts (Mini L20..L22 MXFP8 or Nano E67 MXFP4)
    /// into the model collection on clean context exit/rest/rollover.
    fn persist_learned_weights(
        &self,
        _storage: &Storage,
        _persona: &str,
        _archive_tail: Option<Id>,
        _session_steps: u64,
        _experts: Vec<drive::mind::LearnedExpertPatch>,
    ) -> Result<Option<(Id, usize)>> {
        Ok(None)
    }
    fn finish(&self) -> Result<()> {
        Ok(())
    }
}

#[derive(Clone)]
pub struct ResidentStop(Arc<Signal>);
struct Signal {
    flag: AtomicBool,
    read: AcquiringReadControl,
    children: Mutex<Vec<Weak<Signal>>>,
}
impl Default for ResidentStop {
    fn default() -> Self {
        Self(Arc::new(Signal {
            flag: AtomicBool::new(false),
            read: AcquiringReadControl::new(None),
            children: Default::default(),
        }))
    }
}
impl ResidentStop {
    pub fn flag(&self) -> &AtomicBool {
        &self.0.flag
    }
    pub fn reads(&self) -> &AcquiringReadControl {
        &self.0.read
    }
    pub(super) fn cancel(&self) {
        let children = self.0.children.lock().unwrap_or_else(|p| p.into_inner());
        self.0.flag.store(true, Ordering::Release);
        self.0.read.cancel();
        for child in children.iter().filter_map(Weak::upgrade) {
            ResidentStop(child).cancel();
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Stops {
    owner: ResidentStop,
}
impl Stops {
    fn session(&self) -> Result<ResidentStop> {
        let mut sessions = self
            .owner
            .0
            .children
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.owner.reads().check()?;
        sessions.retain(|session| session.strong_count() > 0);
        let stop = ResidentStop::default();
        sessions.push(Arc::downgrade(&stop.0));
        Ok(stop)
    }
    pub(crate) fn close(&self) {
        self.owner.cancel();
    }
}

#[derive(Debug)]
enum LifeEnd {
    RolloverStopped(String),
    Stopped,
    ContextFull { run: Id },
}

struct Worker {
    zooid: Id,
    name: String,
    declaration: Id,
    stop: ResidentStop,
    join: Option<JoinHandle<Result<LifeEnd>>>,
}

/// Only reads made before attempting to publish a run can defer its opening.
#[derive(Debug)]
pub(super) struct Opening;

impl Opening {
    pub(super) fn incomplete(error: &anyhow::Error) -> bool {
        error.is::<Self>() && error.is::<faculties::storage::IncompleteAttachedRead>()
    }
}

impl std::fmt::Display for Opening {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("opening embedded resident")
    }
}

pub(super) fn unretire_opening(
    spawn: &Spawn,
    people: &Relations,
    person: Id,
    maintenance_enabled: bool,
) -> Result<()> {
    // `Relations::unretire` loads its strict Rank9 view in
    // `with_relations_view` before `RelationsStorage::update` runs; `commit`
    // and `ensure_downstream` never return `IncompleteAttachedRead`, so a
    // typed incomplete read here is strictly pre-write and safe to retry or
    // evict via `Opening`. Any other (including post-write) error stays
    // unmarked.
    super::retry_incomplete_with_prepare(spawn, maintenance_enabled, || {
        people.unretire(&format!("{person:x}"))
    })
    .map_err(|error| {
        if super::incomplete_read(&error) {
            error.context(Opening)
        } else {
            error
        }
    })?;
    Ok(())
}

type Bound = Arc<OnceLock<Result<Arc<dyn ResidentSessions>, String>>>;
pub(super) struct Residents {
    pub(super) camera: Option<drive::perception::CameraFeed>,
    workers: Vec<Worker>,
    stops: Stops,
    faculties: Arc<dyn LoadedFacultyRuntime>,
    bound: Bound,
    visual_started: Arc<AtomicBool>,
}
pub(super) enum StartOutcome {
    Started,
    AlreadyRunning,
    CapacityFull,
}

impl Residents {
    pub fn new(stops: Stops, faculties: Arc<dyn LoadedFacultyRuntime>) -> Self {
        Self {
            camera: None,
            workers: Vec::new(),
            stops,
            faculties,
            bound: Default::default(),
            visual_started: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Eagerly initialize the shared model owner in the background for an
    /// embedded Tier-1 watcher before any local resident is declared.
    pub(super) fn warm_model_for_watcher(&self, model: &Arc<dyn ResidentModel>) -> Result<()> {
        let sessions = self
            .bound
            .get_or_init(|| model.bind(self.stops.owner.clone()).map_err(|e| format!("{e:#}")))
            .as_ref()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        sessions.warm_watcher()
    }

    pub(super) fn needs_attention(&self) -> bool {
        self.workers
            .iter()
            .any(|worker| worker.join.as_ref().is_some_and(JoinHandle::is_finished))
    }

    pub fn reconcile(&mut self, placed: &Placed) -> Result<bool> {
        let mut failures = Vec::new();
        let mut evicted_context_full = false;
        self.workers.retain_mut(|worker| {
            let current = placed
                .here()
                .any(|p| p.zooid == worker.zooid && p.declaration == worker.declaration);
            if !current {
                worker.stop.cancel();
            }
            if worker.join.as_ref().is_some_and(JoinHandle::is_finished) {
                match join_worker(worker) {
                    Ok(LifeEnd::Stopped) => {}
                    Ok(LifeEnd::RolloverStopped(why)) => {
                        if current {
                            failures.push(format!("{}: context-limit rollover stopped: {why}", worker.name));
                        }
                    }
                    Ok(LifeEnd::ContextFull { .. }) => {
                        // The worker checked the rollover guard on its retirement
                        // snapshot. Re-sample placement for the new Archive tail.
                        evicted_context_full |= current;
                        return false;
                    }
                    Err(error) => {
                        failures.push(format!("{}: {error:#}", worker.name));
                        // Report the gap, then let the next placement observation
                        // reconsider the declaration and its current Archive tail.
                        // A finished life still occupies its declaration.
                        if Opening::incomplete(&error) {
                            return false;
                        }
                    }
                }
            }
            current || worker.join.is_some()
        });
        ensure!(failures.is_empty(), "{}", failures.join("; "));
        Ok(evicted_context_full)
    }

    pub fn names(&self) -> Vec<String> {
        self.workers.iter().map(|worker| worker.name.clone()).collect()
    }

    pub fn cancel_sessions(&self) {
        for worker in &self.workers {
            worker.stop.cancel();
        }
    }

    /// Stop and join every active resident worker while keeping the owner stop
    /// and bound model alive so placement can resume if a workspace edit aborts.
    pub fn drain_sessions(&mut self) -> Result<()> {
        self.cancel_sessions();
        let mut failures = Vec::new();
        for worker in &mut self.workers {
            if let Err(error) = join_worker(worker) {
                failures.push(format!("{error:#}"));
            }
        }
        self.workers.clear();
        ensure!(failures.is_empty(), "{}", failures.join("; "));
        Ok(())
    }

    pub fn start(
        &mut self,
        spawn: &Spawn,
        placement: &Placement,
        model: Arc<dyn ResidentModel>,
        host: HostKey,
        launcher: Arc<dyn Launcher>,
        session: &dyn Fn() -> Storage,
        state: Arc<Mutex<Status>>,
        maintenance_enabled: bool,
    ) -> Result<StartOutcome> {
        if self.workers.iter().any(|w| w.zooid == placement.zooid) {
            return Ok(StartOutcome::AlreadyRunning);
        }
        if self.workers.iter().filter(|w| w.join.is_some()).count() >= model.slots() {
            return Ok(StartOutcome::CapacityFull);
        }
        let stop = self.stops.session()?;
        let life_stop = stop.clone();
        let owner_stop = self.stops.owner.clone();
        let bound = self.bound.clone();
        let visual_started = self.visual_started.clone();
        let named = placement.clone();
        // Keep lifecycle writes (including Relations retire/unretire) on
        // placement's session. Each mind borrows independently for its tools.
        let spawn = spawn.clone();
        let tools = session();
        let faculties = self.faculties.clone();
        let camera = self.camera.clone();
        let mut visual_storage = if model.visual_impression_model().is_some()
            && !visual_started.swap(true, Ordering::AcqRel)
        {
            Some(session())
        } else {
            None
        };
        let join = std::thread::Builder::new()
            .name(format!("resident-{:x}", placement.zooid))
            .spawn(move || {
                let result = live(
                    &spawn,
                    &tools,
                    faculties,
                    camera,
                    &named,
                    model.as_ref(),
                    &bound,
                    &mut visual_storage,
                    owner_stop,
                    &life_stop,
                    host,
                    launcher.as_ref(),
                    maintenance_enabled,
                );
                if let Some(unused) = visual_storage.take() {
                    visual_started.store(false, Ordering::Release);
                    let _ = unused.finish(Ok(()));
                }
                let result = tools.finish(result);
                if let Err(error) = &result {
                    if !life_stop.flag().load(Ordering::Acquire) {
                        update(&state, |s| {
                            s.zooid_placement_problem = Some(format!("{}: {error:#}", named.name))
                        });
                    }
                }
                result
            })?;
        self.workers.push(Worker {
            zooid: placement.zooid,
            name: placement.name.clone(),
            declaration: placement.declaration,
            stop,
            join: Some(join),
        });
        Ok(StartOutcome::Started)
    }

    pub fn finish(&mut self) -> Result<()> {
        self.stops.close();
        let mut failures = Vec::new();
        for worker in &mut self.workers {
            if let Err(error) = join_worker(worker) {
                failures.push(format!("{error:#}"));
            }
        }
        if let Some(Ok(bound)) = self.bound.get() {
            if let Err(error) = bound.finish() {
                failures.push(format!("{error:#}"));
            }
        }
        ensure!(failures.is_empty(), "{}", failures.join("; "));
        Ok(())
    }
}
fn join_worker(worker: &mut Worker) -> Result<LifeEnd> {
    let Some(join) = worker.join.take() else {
        return Ok(LifeEnd::Stopped);
    };
    match join
        .join()
        .map_err(|_| anyhow::anyhow!("resident {:x} panicked", worker.zooid))?
    {
        Err(error)
            if worker.stop.flag().load(Ordering::Acquire)
                && error
                    .root_cause()
                    .downcast_ref::<triblespace::core::repo::async_store::AcquiringReadInterrupted>(
                ) == Some(
                    &triblespace::core::repo::async_store::AcquiringReadInterrupted::Cancelled,
                ) =>
        {
            Ok(LifeEnd::Stopped)
        }
        result => result,
    }
}

#[cfg(test)]
#[test]
fn joining_a_stopped_life_accepts_only_its_wrapped_cancellation() {
    use triblespace::core::{
        collection::CollectionDescriptorError, repo::async_store::AcquiringReadInterrupted,
    };
    let join = |error: anyhow::Error, stopped: bool| {
        let stop = ResidentStop::default();
        if stopped {
            stop.cancel();
        }
        join_worker(&mut Worker {
            zooid: genid().id,
            name: "stopped".into(),
            declaration: genid().id,
            stop,
            join: Some(std::thread::spawn(move || Err(error))),
        })
    };
    let wrapped = || {
        anyhow::Error::new(CollectionDescriptorError::Get {
            collection: Inline::new([0; 32]),
            source: AcquiringReadInterrupted::Cancelled,
        })
        .context("open exact workspace root")
    };
    assert!(join(wrapped(), true).is_ok());
    assert!(join(wrapped(), false).is_err());
    assert!(join(std::io::Error::other("storage read failed").into(), true).is_err());
}

/// Keep the prompt stable for one resident life. The node still resolves
/// selection, host trust and role admission afresh for each call.
struct ResidentGuests {
    runtime: Arc<dyn LoadedFacultyRuntime>,
    definitions: Vec<(mcp::DynamicTool, bool)>,
    access: faculties::spawn::declaration::Access,
}

impl ResidentGuests {
    // Roll out Goals first. In particular, never route the host's Orient
    // wait, its deferred acknowledgement or lifecycle calls through a guest.
    fn enabled(name: &str) -> bool {
        name.starts_with("goals_")
    }

    fn prepare(
        storage: &Storage,
        access: faculties::spawn::declaration::Access,
        runtime: Arc<dyn LoadedFacultyRuntime>,
    ) -> Result<Option<Arc<dyn NativeTools>>> {
        if !storage
            .collection_routes()
            .is_some_and(|routes| routes.contains_key(&loaded_faculty::FACULTY_SCOPE_ID))
        {
            return Ok(None);
        }
        let definitions = loaded_faculty::active_workspace_tools(storage)?
            .into_iter()
            .filter(|(name, _)| Self::enabled(name))
            .map(|(name, rev)| {
                let allowed = loaded_faculty::allows_loaded_tool(access, &rev);
                let tool = mcp::DynamicTool {
                    name,
                    description: rev.description,
                    input_schema: rev.input_schema,
                };
                (tool, allowed)
            })
            .collect();
        Ok(Some(Arc::new(Self {
            runtime,
            definitions,
            access,
        })))
    }
}

impl NativeTools for ResidentGuests {
    fn definitions(&self) -> &[(mcp::DynamicTool, bool)] {
        &self.definitions
    }

    fn try_call(
        &self,
        storage: &Storage,
        name: &str,
        arguments: &mcp::Bytes,
        out: &mut faculties::out::Out<'_>,
    ) -> Result<Option<()>> {
        if !Self::enabled(name) {
            return Ok(None);
        }
        let workspace = storage
            .selected_workspace()
            .context("missing resident workspace")?;
        let (_, _, writable) = storage.run_scope().context("unbound resident call")?;
        let active = loaded_faculty::active_workspace_tools(storage)?;
        let Some(revision) = active.get(name) else {
            return Ok(None);
        };
        let mut access = self.access;
        access.writable &= writable;
        ensure!(
            loaded_faculty::allows_loaded_tool(access, revision),
            "run lacks permission for loaded writer {name}"
        );
        let host = loaded_faculty::prepare_scoped_host_with_access(
            workspace.id, storage, revision, access.delegate,
        )?;
        let handler = self.runtime.load(revision, storage)?;
        handler.invoke(&host, arguments.clone(), out)?;
        Ok(Some(()))
    }
}

fn live(
    spawn: &Spawn,
    tools: &Storage,
    faculties: Arc<dyn LoadedFacultyRuntime>,
    camera: Option<drive::perception::CameraFeed>,
    placement: &Placement,
    model: &dyn ResidentModel,
    bound: &Bound,
    visual_storage: &mut Option<Storage>,
    owner_stop: ResidentStop,
    stop: &ResidentStop,
    host: HostKey,
    launcher: &dyn Launcher,
    maintenance_enabled: bool,
) -> Result<LifeEnd> {
    let storage = spawn.storage();
    let workspace = storage
        .selected_workspace()
        .context("missing admitted workspace")?;
    let destination = *workspace
        .routes
        .get(&blockdag::DEFAULT_SCOPE_ID)
        .context("missing Archive route")?;
    let rights = super::retry_incomplete_with_prepare(spawn, maintenance_enabled, || {
        faculties::spawn::declaration::Rights::for_placement(storage, placement)
    })
    .context(Opening)?;
    let access = rights
        .access(tools.collection_routes().context("missing tool routes")?)
        .context("no declared access to embedded tools")?;
    let binding = Arc::new(OnceLock::new());
    let guests = ResidentGuests::prepare(tools, access, faculties).context(Opening)?;
    let mut native =
        NativeFaculties::with_storage(tools.clone(), placement.name.clone(), destination)?
            .with_workspace_tools(binding.clone(), access.writable, access.delegate, guests)
            .with_read_control(stop.reads().clone())
            .with_prepare_fact_indexes(maintenance_enabled);
    if let Some(tail) = placement.tip {
        native = native.resuming(tail);
    }
    stop.reads().check()?;
    let view = super::retry_incomplete_with_prepare(spawn, maintenance_enabled, || {
        spawn.show(&placement.name)
    })
    .context(Opening)?;
    let people = Relations::with_storage(storage.clone());
    let existing = super::retry_incomplete_with_prepare(spawn, maintenance_enabled, || {
        people.person_state(&placement.name)
    })
    .context(Opening)?;
    let memory = model.memory_budget().map(|(budget, chars)| {
        let mut config = MemoryConfig::new(storage.path());
        config.budget = budget;
        config.recall_budget_chars = Some(chars);
        config.wake_selection.about = view.briefed.current_text.clone();
        config.wake_selection.preferred_author = existing.as_ref().map(|state| state.person);
        config.wake_selection.neutral_sealed_min_level = Some(1);
        if let Some((root, hidden)) = model.visual_impression_model() {
            config.wake_selection.visual_impression_model_root = Some(root);
            config.wake_selection.visual_impression_hidden = Some(hidden);
        }
        config
    });
    ensure!(
        placement
            .launch
            .provider
            .is_none_or(|p| p == faculties::spawn::Provider::Local)
            && placement.launch.effort.is_none()
            && placement.launch.relative_workdir.is_none(),
        "the provisioned embedded model cannot satisfy this provider, effort or working directory"
    );
    if let Some(id) = placement.pending {
        let occurrence = super::retry_incomplete_with_prepare(spawn, maintenance_enabled, || {
            spawn.occurrences(placement.zooid)
        })
        .context(Opening)?
        .into_iter()
        .find(|item| item.id == id)
        .context("pending occurrence unavailable")?;
        ensure!(
            occurrence.workdir_on(host)?.is_none(),
            "the embedded session has no command working directory"
        );
    }
    let hosted = || -> Result<()> {
        let ordinary = faculties::spawn::unit_for(&placement.name);
        for unit in std::iter::once(&ordinary).chain(
            view.runs
                .iter()
                .filter(|r| r.finished.is_empty())
                .flat_map(|r| &r.unit),
        ) {
            let state = launcher.state(unit)?;
            ensure!(
                !faculties::spawn::operations::is_running(&state),
                "hosted unit {unit} is {state}"
            );
        }
        Ok(())
    };
    hosted()?;
    let sessions = bound
        .get_or_init(|| model.bind(owner_stop).map_err(|e| format!("{e:#}")))
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some(storage) = visual_storage.take() {
        if let Err(error) = sessions.start_visual_impressions(storage) {
            eprintln!("Local visual impression maintainer start failed: {error:#}");
        }
    }
    let mut prepared = PreparedShell::workspace_with_presentation(
        native,
        model.system(&placement.name),
        memory,
        model.folds(),
        model.tool_presentation(),
    )
    .context(Opening)?
    .with_stop_on_context_exhaustion(true);
    prepared = prepared.with_camera_feed(camera).context(Opening)?;
    if let Some(url) = model.soma_url() {
        prepared = prepared.with_soma(Some(url)).context(Opening)?;
    }
    if let Some(cw) = model.camera_wake() {
        prepared = prepared.with_camera_wake(Some(cw)).context(Opening)?;
    }
    if placement.tip.is_none() {
        let brief = view
            .briefed
            .current_text
            .clone()
            .context("the declaration's brief cannot be read")?;
        prepared = prepared.with_brief("declaration", brief)?;
    }
    stop.reads().check()?;
    let (prepared, mind) = sessions.attach(prepared, stop.clone()).context(Opening)?;
    ensure!(
        mind.archive_model().and_then(|f| f.root()) == placement.model_spec,
        "attached model differs from declaration"
    );
    let current = super::retry_incomplete_with_prepare(spawn, maintenance_enabled, || {
        spawn.placed(host)
    })
    .context(Opening)?;
    ensure!(
        current.here().any(|now| now == placement),
        "declaration or Archive tail changed during preparation"
    );
    stop.reads().check()?;
    hosted()?;
    let (person, made_live) = match super::retry_incomplete_with_prepare(
        spawn,
        maintenance_enabled,
        || people.person_state(&placement.name),
    )
    .context(Opening)?
    {
        Some(state) => {
            if state.retired {
                unretire_opening(spawn, &people, state.person, maintenance_enabled)?;
            }
            (state.person, state.retired)
        }
        None => {
            ensure!(
                placement.tip.is_none(),
                "a continuation requires its existing person"
            );
            let person = people
                .add(
                    ProfileInput {
                        label: placement.name.clone(),
                        ..Default::default()
                    },
                    None,
                    &[],
                )?
                .value
                .person;
            (person, true)
        }
    };
    let previous_context = view
        .runs
        .last()
        .filter(|run| {
            run.ended() && run.context_full && run.realises.contains(&placement.declaration)
        })
        .map(|run| run.id);
    let mut started = None;
    let result: Result<LifeEnd> = drive::resident::caught("resident opening and life", || {
        stop.reads().check()?;
        let mut startup =
            drive::telemetry::SessionStartup::workspace(&prepared.config().pile, storage)?;
        let label = mind.label().to_owned();
        let shell = Shell::open_prepared(prepared, mind, &mut startup).context(Opening)?;
        drive::resident::live(shell, |shell| {
            stop.reads().check()?;
            record_start(
                storage,
                placement,
                person,
                &label,
                shell.session(),
                previous_context,
                &mut started,
            )?;
            let run = started.context("missing run after start")?;
            binding
                .set((person, run))
                .map_err(|_| anyhow::anyhow!("duplicate run binding"))?;
            shell.run_each(Extent::Live, stop.flag(), |_| {})?;
            let learned_steps = shell.learned_steps();
            if learned_steps > 0
                && let Some(experts) = shell.export_learned_experts()?
                && !experts.is_empty()
            {
                let tail = shell.native_archive_tail();
                match sessions.persist_learned_weights(
                    storage,
                    &placement.name,
                    tail,
                    learned_steps,
                    experts,
                ) {
                    Ok(Some((ov_root, leaves))) => {
                        eprintln!(
                            "Mini online learning persisted for {}: root={ov_root:X} ({leaves} leaves, +{learned_steps} steps)",
                            placement.name
                        );
                    }
                    Ok(None) => {}
                    Err(error) => {
                        eprintln!(
                            "Mini online learning persistence failed for {}: {error:#}",
                            placement.name
                        );
                    }
                }
            }
            Ok(if shell.context_exhausted() {
                LifeEnd::ContextFull { run }
            } else {
                LifeEnd::Stopped
            })
        })
    });
    let settled = (|| -> Result<()> {
        if let Some(run) = started {
            let context_full = matches!(result, Ok(LifeEnd::ContextFull { .. }));
            let exit = Exit {
                code: Some(u64::from(result.is_err())),
                signal: None,
                result: Some(if result.is_ok() { "success" } else { "failure" }.into()),
            };
            let mut end = settlement_fragment(
                run,
                faculties::clock::point_now()?,
                &exit,
                None,
                None,
                &Reported::default(),
            )
            .0;
            if context_full {
                end += entity! { ExclusiveId::force_ref(&run) @
                    metadata::tag: schema::TAG_CONTEXT_FULL_RUN,
                };
            }
            publish(storage, end, || {})?;
        }
        Ok(())
    })();
    let mut blocked = None;
    let retire = || -> Result<()> {
        if made_live || started.is_some() {
            let current = spawn.show(&placement.name)?;
            let successor = current.runs.iter().any(|r| {
                r.finished.is_empty()
                    && Some(r.id) != started
                    && !view.runs.iter().any(|old| old.id == r.id)
            });
            let unit = faculties::spawn::unit_for(&placement.name);
            if !successor && !faculties::spawn::operations::is_running(&launcher.state(&unit)?) {
                people.retire(&format!("{person:x}"))?;
            }
            // The same post-settlement read that checks for a successor can
            // decide rollover. A second read after consuming the join handle
            // could strand a finished worker on a transient index gap.
            if let Ok(LifeEnd::ContextFull { run }) = &result
                && settled.is_ok()
                && !stop.flag().load(Ordering::Acquire)
            {
                // A guard refusal is a clean end. Only a still-current
                // declaration should report it, never shutdown or drain.
                blocked = faculties::spawn::operations::next_context_due(&current, *run, host).err();
            }
        }
        Ok(())
    };
    let retired = retire_after_life(&placement.name, stop, started, &result, &settled, retire);
    match (result, settled, retired) {
        (result, Ok(()), Ok(())) => blocked.map_or(result, |why| Ok(LifeEnd::RolloverStopped(why))),
        (result, settled, retired) => anyhow::bail!(
            "{}",
            [result.map(|_| ()), settled, retired]
                .into_iter()
                .filter_map(Result::err)
                .map(|e| format!("{e:#}"))
                .collect::<Vec<_>>()
                .join("; ")
        ),
    }
}

// Retry only a typed incomplete read during retirement. Never repeat the
// publication of a run end. Recheck the successor and host on each attempt.
fn retire_after_life(
    name: &str,
    stop: &ResidentStop,
    started: Option<Id>,
    result: &Result<LifeEnd>,
    settled: &Result<()>,
    mut retire: impl FnMut() -> Result<()>,
) -> Result<()> {
    let retry = (started.is_none() && result.as_ref().is_err_and(Opening::incomplete))
        || (settled.is_ok() && matches!(result, Ok(LifeEnd::ContextFull { .. })));
    let mut delay = std::time::Duration::from_millis(250);
    loop {
        let Err(error) = retire() else { return Ok(()) };
        if !retry || !super::incomplete_read(&error) || stop.flag().load(Ordering::Acquire) {
            return Err(error);
        }
        if delay == std::time::Duration::from_millis(250) {
            eprintln!("{name}: waiting for indexed retirement: {error:#}");
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(std::time::Duration::from_secs(2));
    }
}

fn record_start(
    storage: &Storage,
    placement: &Placement,
    person: Id,
    label: &str,
    session: Id,
    previous_context: Option<Id>,
    started: &mut Option<Id>,
) -> Result<()> {
    let core = entity! { _ @ metadata::tag: schema::KIND_RUN, schema::spawn::of: placement.zooid,
    metadata::started_at: faculties::clock::point_now()? };
    let run = core.root().context("missing run identity")?;
    let mut fragment = core;
    let provider = fragment.put::<blobencodings::UTF8String, _>("local".to_owned());
    let model = fragment.put::<blobencodings::UTF8String, _>(label.to_owned());
    fragment += entity! { ExclusiveId::force_ref(&run) @ schema::spawn::persona: person,
    drive::schema::session::in_session: session,
    schema::spawn::provider: provider, schema::spawn::model: model,
    schema::spawn::resumes?: placement.tip,
    schema::spawn::previous_life?: previous_context };
    fragment += realises_fragment(run, placement.declaration);
    if let Some(occurrence) = placement.pending {
        fragment += started_fragment(run, occurrence);
    }
    publish(storage, fragment, || *started = Some(run))
}

fn publish(storage: &Storage, fragment: Fragment, flushed: impl FnOnce()) -> Result<()> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let collection = storage.open_collection_write_as(
            writer.store(),
            schema::DEFAULT_SCOPE_ID,
            &node,
            runtime,
        )?;
        writer.commit(collection, fragment)?;
        writer.store().flush()?;
        flushed();
        writer.ensure_downstream(collection)
    })
}

#[cfg(test)]
mod publication_tests {
    use super::*;
    use triblespace::core::repo::{KeyedCommitRead, SnapshotSource};
    use triblespace::core::{signing::SCHEME_ML_DSA_44, signing_key_file};

    #[test]
    fn full_context_retries_only_incomplete_retirement_after_successful_settlement() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pile = dir.path().join("embedded.pile");
        let key = dir.path().join("self.key");
        std::fs::File::create(&pile)?;
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let storage = Storage::new(pile, Some(key));
        let run = genid().id;
        publish(&storage, realises_fragment(run, genid().id), || {})?;
        let root = storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            storage.open_collection_read_as(writer.store(), schema::DEFAULT_SCOPE_ID, &node, runtime)
        })?;
        let gap = || {
            anyhow::Error::new(faculties::storage::IncompleteAttachedRead {
                unread: root.cover([triblespace::core::inline::Inline::new([7; 32])]),
            })
            .context("read Spawn Rank9 collection")
        };
        let full = Ok(LifeEnd::ContextFull { run });
        let stop = ResidentStop::default();
        let attempt = |settled: Result<()>, error: anyhow::Error| {
            let mut first = Some(error);
            retire_after_life("fixture", &stop, Some(run), &full, &settled, || {
                first.take().map_or(Ok(()), Err)
            })
        };
        attempt(Ok(()), gap())?;
        assert!(attempt(Err(anyhow::anyhow!("end publication failed")), gap()).is_err());
        assert!(attempt(Ok(()), anyhow::anyhow!("write failed")).is_err());
        stop.cancel();
        assert!(attempt(Ok(()), gap()).is_err());
        storage.close()
    }

    #[test]
    fn embedded_run_flushes_under_the_active_key_without_a_legacy_secret() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pile = dir.path().join("embedded.pile");
        let key = dir.path().join("self.key");
        std::fs::File::create(&pile)?;
        let public = signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?.public_key();
        let storage = Storage::new(pile, Some(key));
        let run = genid().id;
        let mut flushed = false;
        publish(&storage, realises_fragment(run, genid().id), || {
            flushed = true
        })?;
        assert!(flushed);
        storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let root = storage.open_collection_read_as(
                writer.store(),
                schema::DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            let snapshot = writer.store().snapshot()?;
            let commits = snapshot.keyed_commits(root.handle())?;
            assert_eq!(commits.len(), 1);
            for commit in commits {
                commit.verify(&*snapshot)?;
                assert_eq!(commit.public_key(), public.get_handle());
            }
            Ok(())
        })
    }
}
