//! A locally provisioned executor for one exact workspace.

use super::{SharedNode, with_node};
use crate::{config::NodeBinding, status::Status};
use anyhow::{Context, Result, ensure};
use ed25519_dalek::VerifyingKey;
use faculties::spawn::{
    CoverWish, LaunchConfig, Launcher, Provider, RealiseRequest, Realised, Refusal, Spawn,
    Standing,
};
#[cfg(target_os = "linux")]
use faculties::spawn::SystemdLauncher;
#[cfg(not(target_os = "linux"))]
use faculties::spawn::{UnitSpec, WaiterSpec};
use faculties::storage::Storage;
use std::path::PathBuf;
use std::sync::{
    Arc, Condvar, Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{mpsc as tokio_mpsc, watch};
use triblespace::core::id::Id;
use triblespace::core::repo::SnapshotSource;
use triblespace::prelude::IntoInline;

#[cfg(feature = "embedded-drive")]
pub(super) mod embedded;
#[cfg(unix)]
mod hosted;
#[cfg(all(any(feature = "embedded-mini", feature = "embedded-nano"), target_os = "linux"))]
pub(crate) mod local_mind;
#[cfg(all(feature = "embedded-mini", target_os = "linux"))]
mod mini;
#[cfg(all(feature = "embedded-nano", target_os = "linux"))]
mod nano;
#[cfg(all(any(feature = "embedded-mini", feature = "embedded-nano"), target_os = "linux"))]
mod resource;

/// Non-Linux hosts have no standalone systemd user unit layer: cross-process
/// exclusion for hosted zooids is enforced by the flock lease in
/// `hosted::process` and by `unfinished_parented` in Spawn. `state()` therefore
/// reports `"inactive"` so `Spawn::commit` can reuse existing personas without
/// invoking `systemctl`, while standalone unit start/stop remain refused.
#[cfg(not(target_os = "linux"))]
#[derive(Clone, Copy, Debug, Default)]
struct NoSystemdLauncher;

#[cfg(not(target_os = "linux"))]
impl Launcher for NoSystemdLauncher {
    fn start(&self, unit: &UnitSpec) -> Result<()> {
        anyhow::bail!(
            "standalone systemd unit {} is unavailable on this platform",
            unit.unit
        )
    }

    fn start_waiter(&self, waiter: &WaiterSpec) -> Result<()> {
        anyhow::bail!(
            "standalone systemd waiter {} is unavailable on this platform",
            waiter.unit
        )
    }

    fn state(&self, _unit: &str) -> Result<String> {
        Ok("inactive".to_owned())
    }

    fn stop(&self, unit: &str) -> Result<()> {
        anyhow::bail!("standalone systemd unit {unit} is unavailable on this platform")
    }
}

/// Convert a workspace label (e.g. `"work"`, `"work/management"`) into a
/// harness-safe MCP server name (`"work"`, `"work-management"`), failing closed
/// if the result is empty, reserved (`"faculties"`), or invalid.
pub fn mcp_server_name_for_workspace(label: &str) -> Result<String> {
    let mut sanitized = String::with_capacity(label.len());
    let mut pending_dash = false;
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            if pending_dash && !sanitized.is_empty() {
                sanitized.push('-');
            }
            pending_dash = false;
            sanitized.push(ch);
        } else if !sanitized.is_empty() {
            pending_dash = true;
        }
    }
    let sanitized = sanitized.trim_matches(|c| c == '-' || c == '_').to_owned();
    faculties::spawn::validate_mcp_server_name(&sanitized)?;
    Ok(sanitized)
}

/// Only the node operator supplies this binding. A replicated placement
/// cannot choose a local executable, account or workspace. Portable declaration
/// directories resolve under this operator's root; host-local occurrence paths
/// retain their explicit host binding. Provider names use local LaunchConfig.
#[derive(Clone)]
pub struct PlacementExecutor<W = Id> {
    workspace: W,
    extra_mcp_workspaces: Vec<W>,
    workdir: PathBuf,
    provider: Provider,
    launch: LaunchConfig,
    launcher: Arc<dyn Launcher>,
    mcp_bridge: Option<PathBuf>,
    #[cfg(feature = "embedded-drive")]
    model: Option<Arc<dyn embedded::ResidentModel>>,
    #[cfg(test)]
    renderer: Option<Arc<dyn faculties::spawn::Renderer>>,
}

impl PlacementExecutor {
    pub fn workspace(&self) -> Id {
        self.workspace
    }
}

impl From<PlacementExecutor> for PlacementExecutor<String> {
    fn from(executor: PlacementExecutor) -> Self {
        let selector = format!("{:X}", executor.workspace);
        let extra = executor
            .extra_mcp_workspaces
            .iter()
            .map(|id| format!("{id:X}"))
            .collect();
        executor.bind_all(selector, extra)
    }
}

impl PlacementExecutor<String> {
    pub fn from_local_account(workspace: &str, workdir: PathBuf, provider: &str) -> Result<Self> {
        ensure!(
            cfg!(unix),
            "the zooid executor requires Unix"
        );
        ensure!(!workspace.trim().is_empty(), "zooid executor needs a workspace");
        #[allow(unused_mut)]
        let mut launch = LaunchConfig::from_home_env()?;
        #[cfg(target_os = "macos")]
        if !launch.path.split(':').any(|entry| entry == "/opt/homebrew/bin") {
            launch.path = format!("{}:/opt/homebrew/bin", launch.path);
        }
        let self_exe = std::env::current_exe()
            .context("resolve running erlkonig executable for embedded zooid tools")?
            .canonicalize()
            .context("canonicalize running erlkonig executable for embedded zooid tools")?;
        launch.spawn = self_exe
            .to_str()
            .context("running erlkonig executable path is not UTF-8")?
            .to_owned();
        launch.spawn_args = vec!["zooid".to_owned()];
        Self::new(workspace.to_owned(), workdir, Provider::parse(provider)?, launch)
    }

    pub(super) fn pin(self, node: &SharedNode) -> Result<PlacementExecutor> {
        // Preserve the existing exact-ID path, including the owner's ability
        // to report a missing enrollment through placement diagnostics.
        let (id, extra_ids) = with_node(node, |node| {
            let config = node.config()?;
            let primary_id = config.workspace_pin(&self.workspace)?;
            let primary_anchor = config.runtime_workspace(primary_id)?.map(|w| w.anchor);
            let mut seen_ids = std::collections::BTreeSet::from([primary_id]);
            let mut seen_anchors = std::collections::BTreeSet::new();
            if let Some(anchor) = primary_anchor {
                seen_anchors.insert(anchor);
            }
            let mut seen_names = std::collections::BTreeSet::new();
            let mut pinned_extra = Vec::with_capacity(self.extra_mcp_workspaces.len());
            for selector in &self.extra_mcp_workspaces {
                let extra_id = config
                    .workspace_pin(selector)
                    .with_context(|| format!("extra hosted MCP workspace {selector:?}"))?;
                ensure!(
                    seen_ids.insert(extra_id),
                    "duplicate hosted MCP workspace {selector:?} ({extra_id:X})"
                );
                let ws = config.runtime_workspace(extra_id)?.with_context(|| {
                    format!("extra hosted MCP workspace {selector:?} ({extra_id:X}) is unavailable")
                })?;
                ensure!(
                    seen_anchors.insert(ws.anchor),
                    "duplicate hosted MCP workspace anchor {:X} for {selector:?}",
                    ws.anchor
                );
                let server = mcp_server_name_for_workspace(&ws.label)
                    .with_context(|| format!("extra hosted MCP workspace {:?}", ws.label))?;
                ensure!(
                    seen_names.insert(server.to_ascii_lowercase()),
                    "hosted MCP server name collision for workspace {:?} ({server:?})",
                    ws.label
                );
                pinned_extra.push(extra_id);
            }
            Ok((primary_id, pinned_extra))
        })?;
        Ok(self.bind_all(id, extra_ids))
    }
}

impl<W> PlacementExecutor<W> {
    #[cfg(test)]
    fn bind<T>(self, workspace: T) -> PlacementExecutor<T> {
        self.bind_all(workspace, Vec::new())
    }

    fn bind_all<T>(self, workspace: T, extra_mcp_workspaces: Vec<T>) -> PlacementExecutor<T> {
        PlacementExecutor {
            workspace,
            extra_mcp_workspaces,
            workdir: self.workdir,
            provider: self.provider,
            launch: self.launch,
            launcher: self.launcher,
            mcp_bridge: self.mcp_bridge,
            #[cfg(feature = "embedded-drive")]
            model: self.model,
            #[cfg(test)]
            renderer: self.renderer,
        }
    }

    /// Mount additional named workspace-scoped MCP server connections alongside
    /// the primary `"faculties"` server for every hosted zooid run.
    pub fn with_extra_mcp_workspaces(mut self, workspaces: Vec<W>) -> Self {
        self.extra_mcp_workspaces = workspaces;
        self
    }

    pub fn extra_mcp_workspaces(&self) -> &[W] {
        &self.extra_mcp_workspaces
    }

    #[cfg(feature = "embedded-drive")]
    pub fn with_model(mut self, model: Arc<dyn embedded::ResidentModel>) -> Result<Self> {
        ensure!(model.slots() > 0, "the local model needs a resident slot");
        self.model = Some(model);
        Ok(self)
    }

    #[cfg(feature = "embedded-drive")]
    pub(super) fn organ_sender(&self) -> Option<iroh_base::EndpointId> {
        self.model.as_ref()?.organ_sender()
    }

    #[cfg(feature = "embedded-drive")]
    pub(crate) fn embedded_tier1_watcher(&self) -> Option<Arc<dyn crate::tool_gate::Tier1Watcher>> {
        self.model.as_ref().and_then(|model| model.tier1_watcher())
    }

    #[cfg(feature = "embedded-drive")]
    pub(crate) fn embedded_gaze_prober(&self) -> Option<Arc<dyn crate::runtime::GazeProber>> {
        self.model.as_ref().and_then(|model| model.gaze_prober())
    }

    pub fn new(
        workspace: W,
        workdir: PathBuf,
        provider: Provider,
        mut launch: LaunchConfig,
    ) -> Result<Self> {
        ensure!(
            workdir.is_absolute() && workdir.is_dir(),
            "zooid executor needs an existing absolute working directory"
        );
        ensure!(
            provider != Provider::Auto,
            "zooid executor needs one locally configured provider"
        );
        // The workspace supplies the full role map. A separate colony route
        // file may refer to a different pile or to unselected roles.
        launch.colony_env = None;
        Ok(Self {
            workspace,
            extra_mcp_workspaces: Vec::new(),
            workdir,
            provider,
            launch,
            #[cfg(target_os = "linux")]
            launcher: Arc::new(SystemdLauncher),
            #[cfg(not(target_os = "linux"))]
            launcher: Arc::new(NoSystemdLauncher),
            mcp_bridge: None,
            #[cfg(feature = "embedded-drive")]
            model: None,
            #[cfg(test)]
            renderer: None,
        })
    }

    /// Pin an explicit executable as the hosted `erlkonig mcp-stdio` bridge.
    /// When unset, the node resolves its own running executable.
    pub fn with_mcp_bridge(mut self, program: PathBuf) -> Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        ensure!(program.is_absolute(), "hosted MCP bridge path must be absolute");
        let canonical = program
            .canonicalize()
            .with_context(|| format!("resolve hosted MCP bridge {}", program.display()))?;
        let metadata = std::fs::metadata(&canonical)?;
        ensure!(
            metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
            "hosted MCP bridge {} is not an executable file",
            canonical.display()
        );
        self.mcp_bridge = Some(canonical);
        Ok(self)
    }

    #[cfg(unix)]
    pub(super) fn resolve_mcp_bridge(&self) -> Result<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let path = match &self.mcp_bridge {
            Some(path) => path.clone(),
            None => std::env::current_exe()
                .context("resolve running erlkonig executable for hosted MCP bridge")?,
        };
        let canonical = path
            .canonicalize()
            .with_context(|| format!("canonicalize hosted MCP bridge {}", path.display()))?;
        let metadata = std::fs::metadata(&canonical)?;
        ensure!(
            metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
            "hosted MCP bridge {} is not an executable file",
            canonical.display()
        );
        Ok(canonical)
    }

    fn spawn(&self, storage: Storage, launch: LaunchConfig) -> Spawn {
        let spawn = Spawn::new(storage, launch).with_launcher(self.launcher.clone());
        #[cfg(test)]
        let spawn = match &self.renderer {
            Some(renderer) => spawn.with_renderer(renderer.clone()),
            None => spawn,
        };
        spawn
    }

    /// Take one snapshot for the launch script (including its inbox hook)
    /// and the adapter. An embedded `erlkonig` path is already absolute.
    #[cfg(unix)]
    fn hosted_launch(
        &self,
        hosted_mcp: Option<faculties::spawn::HostedMcp>,
    ) -> Result<LaunchConfig> {
        let mut launch = self.launch.clone();
        launch.parent_owned = true;
        launch.hosted_mcp = hosted_mcp;
        launch.spawn = super::spawn_delivery::resolve_tool(&launch.spawn, &launch.path)?
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow::anyhow!("the zooid path is not UTF-8"))?;
        Ok(launch)
    }
}

impl PlacementExecutor {
    /// The executor's Storage: the node's one pile as its host, and the key
    /// path the node writes as (the typed self.key on a switched node), pinned
    /// to the node's identity and exact workspace revision.
    fn sessions(&self, node: &SharedNode, binding: &NodeBinding) -> Result<impl Fn() -> Storage + use<>> {
        let (workspace, shared_pile, id, host_models) = with_node(node, |node| {
            let workspace = node
                .config()?
                .runtime_workspace(self.workspace)?
                .with_context(|| format!("zooid workspace {:X} is unavailable", self.workspace))?;
            Ok((
                workspace,
                node.pile.clone(),
                node.writer.id(),
                node.host_models_collection(),
            ))
        })?;
        let pile = binding.pile.clone();
        let key = binding.storage_key()?;
        // Pin once. Each call borrows the same open pile with its own session mutex
        // and asks this pile's owner socket on a miss (matching `runtime.rs`), never
        // opening a second pile FD or network endpoint.
        Ok(move || {
            let mut storage = Storage::shared_from_pile(
                pile.clone(),
                Some(key.clone()),
                shared_pile.clone(),
                id.host(),
            )
            .with_workspace(workspace.clone(), id.clone());
            if let Some(models) = host_models {
                storage = storage.with_host_models_collection(models);
            }
            storage
        })
    }

    #[cfg(test)]
    fn open(&self, node: &SharedNode, binding: &NodeBinding) -> Result<Storage> {
        Ok(self.sessions(node, binding)?())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DrainMode {
    /// Workspace is being edited or extended: tag running hosted children as
    /// parent-stopped before stopping them so successors resume on the new
    /// owner revision.
    Shutdown,
    /// Workspace is being withdrawn: cancel and finish running hosted children
    /// without parent-stopped so they do not auto-resume.
    Cancel,
    /// The node stops placing for now: running children end as for
    /// `Shutdown`, and the workspace and its declarations stay as they are.
    Pause,
}

/// A run a pause ended, read back from the pile after it settled.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub(crate) struct StoppedRun {
    pub(crate) name: String,
    /// The hosted run. Absent for a local resident.
    pub(crate) run: Option<String>,
    /// Whether the recorded end brings the zooid back when placement resumes.
    /// Recording the marker can fail while the run itself ends well. Absent
    /// for a local resident, which continues from its Archive without one.
    pub(crate) returns: Option<bool>,
}

pub(crate) enum DrainCommand {
    Drain {
        mode: DrainMode,
        reply: std::sync::mpsc::SyncSender<Result<Vec<StoppedRun>>>,
    },
    Commit,
    Resume,
}

pub(crate) struct DrainControl {
    workspace: Id,
    stop: watch::Receiver<bool>,
    tx: tokio_mpsc::UnboundedSender<DrainCommand>,
    committed: AtomicBool,
    slot: (Mutex<DrainSlot>, Condvar),
}

/// Who has placement drained. One at a time.
enum DrainSlot {
    Free,
    /// A workspace edit, or a pause on its way in.
    Busy,
    /// Paused until someone resumes it or this process ends.
    Paused(Vec<StoppedRun>),
}

impl DrainControl {
    pub(crate) fn new(
        workspace: Id,
        stop: watch::Receiver<bool>,
    ) -> (Arc<Self>, tokio_mpsc::UnboundedReceiver<DrainCommand>) {
        let (tx, rx) = tokio_mpsc::unbounded_channel();
        (
            Arc::new(Self {
                workspace,
                stop,
                tx,
                committed: AtomicBool::new(false),
                slot: (Mutex::new(DrainSlot::Free), Condvar::new()),
            }),
            rx,
        )
    }

    pub(crate) fn workspace(&self) -> Id {
        self.workspace
    }

    fn set_slot(&self, slot: DrainSlot) {
        let (lock, cvar) = &self.slot;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = slot;
        cvar.notify_all();
    }

    /// The slot once no drain is in progress: free, or paused.
    fn settled_slot(&self) -> MutexGuard<'_, DrainSlot> {
        let (lock, cvar) = &self.slot;
        let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
        while matches!(*slot, DrainSlot::Busy) {
            slot = cvar.wait(slot).unwrap_or_else(|e| e.into_inner());
        }
        slot
    }

    pub(crate) fn is_paused(&self) -> bool {
        let slot = self.slot.0.lock().unwrap_or_else(|e| e.into_inner());
        matches!(*slot, DrainSlot::Paused(_))
    }

    /// End every run this node parents and place nothing until [`Self::resume`]
    /// or the end of this process. Pausing again reports the same runs.
    pub(crate) fn pause(self: &Arc<Self>) -> Result<Vec<StoppedRun>> {
        let mut slot = self.settled_slot();
        if let DrainSlot::Paused(stopped) = &*slot {
            return Ok(stopped.clone());
        }
        *slot = DrainSlot::Busy;
        drop(slot);
        let (guard, stopped) = self
            .drain(DrainMode::Pause)
            .context("pause zooid placement")?
            .context("placement has already ended here; restart this node to place zooids again")?;
        guard.pause(stopped.clone());
        Ok(stopped)
    }

    /// Place zooids again. False if placement wasn't paused.
    pub(crate) fn resume(&self) -> bool {
        let mut slot = self.settled_slot();
        if !matches!(*slot, DrainSlot::Paused(_)) {
            return false;
        }
        let _ = self.tx.send(DrainCommand::Resume);
        *slot = DrainSlot::Free;
        self.slot.1.notify_all();
        true
    }

    /// If `target` is this node's provisioned zooid workspace, pause placement
    /// and drain active hosted and embedded runs under the still-valid binding.
    /// Callers must NOT hold the node/config mutex while calling this.
    pub(crate) fn drain_if_provisioned(
        self: &Arc<Self>,
        target: Id,
        mode: DrainMode,
    ) -> Result<Option<PlacementDrainGuard>> {
        if target != self.workspace {
            return Ok(None);
        }
        let mut slot = self.settled_slot();
        // Waiting would hang the edit for as long as the pause stands, and
        // committing it would end a pause someone else is holding.
        if matches!(*slot, DrainSlot::Paused(_)) {
            anyhow::bail!("zooid placement is paused; resume it before changing its workspace");
        }
        *slot = DrainSlot::Busy;
        drop(slot);
        Ok(self
            .drain(mode)
            .context("drain provisioned zooid workspace before reconfiguration")?
            .map(|(guard, _)| guard))
    }

    /// The caller has taken the slot; the guard gives it back.
    fn drain(
        self: &Arc<Self>,
        mode: DrainMode,
    ) -> Result<Option<(PlacementDrainGuard, Vec<StoppedRun>)>> {
        let guard = PlacementDrainGuard {
            control: Arc::clone(self),
            resume_on_drop: false,
            holds_slot: true,
        };
        if self.committed.load(Ordering::Acquire) {
            drop(guard);
            return Ok(None);
        }
        if *self.stop.borrow() {
            drop(guard);
            anyhow::bail!("application is shutting down");
        }
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        if self
            .tx
            .send(DrainCommand::Drain {
                mode,
                reply: reply_tx,
            })
            .is_err()
        {
            drop(guard);
            if *self.stop.borrow() {
                anyhow::bail!("application is shutting down");
            }
            return Ok(None);
        }
        match reply_rx.recv() {
            Ok(Ok(stopped)) => {
                let mut guard = guard;
                guard.resume_on_drop = true;
                Ok(Some((guard, stopped)))
            }
            Ok(Err(error)) => {
                let _ = self.tx.send(DrainCommand::Resume);
                drop(guard);
                Err(error)
            }
            Err(_) => {
                drop(guard);
                if *self.stop.borrow() {
                    anyhow::bail!("application is shutting down");
                }
                Ok(None)
            }
        }
    }
}

pub(crate) struct PlacementDrainGuard {
    control: Arc<DrainControl>,
    resume_on_drop: bool,
    holds_slot: bool,
}

impl PlacementDrainGuard {
    pub(crate) fn commit(mut self) {
        self.control.committed.store(true, Ordering::Release);
        self.resume_on_drop = false;
        let _ = self.control.tx.send(DrainCommand::Commit);
    }

    /// Keep placement drained after this guard is gone.
    fn pause(mut self, stopped: Vec<StoppedRun>) {
        self.control.set_slot(DrainSlot::Paused(stopped));
        self.resume_on_drop = false;
        self.holds_slot = false;
    }
}

impl Drop for PlacementDrainGuard {
    fn drop(&mut self) {
        if self.resume_on_drop {
            let _ = self.control.tx.send(DrainCommand::Resume);
        }
        if self.holds_slot {
            self.control.set_slot(DrainSlot::Free);
        }
    }
}

#[derive(Debug)]
struct ProvisionLost(anyhow::Error);

impl std::fmt::Display for ProvisionLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for ProvisionLost {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

fn is_provision_lost(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<ProvisionLost>())
}

/// Join placement and rule-observer outcomes from one pass so a non-fatal
/// placement warning (such as a legacy declaration error) never swallows a
/// quiet-goal, peer-silence, or scheduled-occurrence failure, while preserving
/// `ProvisionLost` classification whenever any error carries it.
fn combine_pass_outcomes(
    observe_result: Result<()>,
    idle_result: Result<()>,
    peer_silence_result: Result<()>,
    schedule_result: Result<()>,
) -> Result<()> {
    let mut errors = Vec::new();
    if let Err(err) = observe_result {
        errors.push(err);
    }
    for res in [
        idle_result.context("observing quiet goals"),
        peer_silence_result.context("observing peer silence"),
        schedule_result.context("observing scheduled occurrences"),
    ] {
        if let Err(err) = res {
            errors.push(err);
        }
    }
    if errors.is_empty() {
        return Ok(());
    }
    let provision_lost = errors.iter().any(is_provision_lost);
    let joined = errors
        .iter()
        .map(|err| format!("{err:#}"))
        .collect::<Vec<_>>()
        .join("; ");
    if provision_lost {
        Err(anyhow::Error::new(ProvisionLost(anyhow::anyhow!(joined))))
    } else {
        Err(anyhow::anyhow!(joined))
    }
}

pub(super) fn run(
    provision: PlacementExecutor,
    binding: NodeBinding,
    node: SharedNode,
    state: Arc<Mutex<Status>>,
    mut stop: watch::Receiver<bool>,
    mut refresh: watch::Receiver<()>,
    mut drain_rx: tokio_mpsc::UnboundedReceiver<DrainCommand>,
    delivery: Option<(PathBuf, Arc<super::parented_runs::ParentedRuns>)>,
    hosted_mcp: Option<(String, Arc<super::hosted_mcp::HostedMcpAuthority>)>,
    #[cfg(feature = "embedded-drive")] resident_stops: embedded::Stops,
    #[cfg(feature = "embedded-drive")] resident_faculties: Arc<dyn crate::loaded_faculty::LoadedFacultyRuntime>,
    #[cfg(feature = "embedded-drive")] organ: Option<super::organ::OrganIntake>,
) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    let result = (|| {
        // The placement name: the legacy key, or on a switched node its
        // retained key's public half. A name only (see Spawn::local_host).
        let signer = VerifyingKey::from_bytes(&binding.signer)?;
        let session = provision.sessions(&node, &binding)?;
        let storage = session();
        let spawn = provision.spawn(storage.clone(), provision.launch.clone());
        #[cfg(unix)]
        let hosted_spawn = provision.spawn(
            storage,
            LaunchConfig {
                parent_owned: true,
                ..provision.launch.clone()
            },
        );
        let mut idle = spawn.storage().collection_routes()
            .filter(|routes| routes.contains_key(&faculties::schemas::rules::DEFAULT_SCOPE_ID))
            .map(|_| faculties::rules::idle::Observer::default());
        let mut peer_silence = spawn.storage().collection_routes()
            .filter(|routes| {
                routes.contains_key(&faculties::schemas::rules::DEFAULT_SCOPE_ID)
                    && routes.contains_key(&faculties::schemas::swarm_health::DEFAULT_SCOPE_ID)
            })
            .map(|_| faculties::rules::peer_silence::Observer::default());
        let mut schedule = spawn.storage().collection_routes()
            .filter(|routes| routes.contains_key(&faculties::schemas::rules::DEFAULT_SCOPE_ID))
            .map(|_| faculties::rules::schedule::Observer::default());
        let mut last_problem = None;
        #[cfg(feature = "embedded-drive")]
        let mut residents = embedded::Residents::new(resident_stops, resident_faculties);
        #[cfg(feature = "embedded-drive")]
        if let Some(sender) = provision.organ_sender() {
            let intake = organ.as_ref().context("missing resident organ intake")?;
            residents.camera = Some(drive::perception::CameraFeed(intake.camera_watch(sender)?));
        }
        #[cfg(feature = "embedded-drive")]
        if let Some(model) = provision.model.as_ref() {
            if model.eager_bind_for_watcher() {
                if let Err(error) = residents.warm_model_for_watcher(model) {
                    eprintln!("embedded Tier-1 watcher eager bind failed: {error:#}");
                }
            }
        }
        #[cfg(unix)]
        let hosted_mcp_session = hosted_mcp.map(|(url, authority)| {
            let (node_primary, primary_ws) = (node.clone(), provision.workspace);
            let (node_extra, extra_ids) = (node.clone(), provision.extra_mcp_workspaces.clone());
            hosted::HostedMcpSession {
                url,
                authority,
                workspace: Arc::new(move || {
                    with_node(&node_primary, |node| node.config()?.runtime_workspace(primary_ws))?
                        .with_context(|| format!("zooid workspace {primary_ws:x} is unavailable"))
                }),
                extra_workspaces: Arc::new(move || {
                    if extra_ids.is_empty() {
                        return Ok(Vec::new());
                    }
                    with_node(&node_extra, |node| {
                        let config = node.config()?;
                        let primary_anchor = config.runtime_workspace(primary_ws)?.map(|w| w.anchor);
                        let mut seen_ids = std::collections::BTreeSet::from([primary_ws]);
                        let mut seen_anchors = std::collections::BTreeSet::new();
                        if let Some(anchor) = primary_anchor {
                            seen_anchors.insert(anchor);
                        }
                        let mut seen_names = std::collections::BTreeSet::new();
                        let mut resolved = Vec::with_capacity(extra_ids.len());
                        for &extra_id in &extra_ids {
                            ensure!(
                                seen_ids.insert(extra_id),
                                "duplicate hosted MCP workspace {extra_id:X}"
                            );
                            let ws = config.runtime_workspace(extra_id)?.with_context(|| {
                                format!("extra hosted MCP workspace {extra_id:X} is unavailable")
                            })?;
                            ensure!(
                                seen_anchors.insert(ws.anchor),
                                "duplicate hosted MCP workspace anchor {:X} ({:?})",
                                ws.anchor,
                                ws.label
                            );
                            let server = mcp_server_name_for_workspace(&ws.label)
                                .with_context(|| format!("extra hosted MCP workspace {:?}", ws.label))?;
                            ensure!(
                                seen_names.insert(server.to_ascii_lowercase()),
                                "hosted MCP server name collision for workspace {:?} ({server:?})",
                                ws.label
                            );
                            resolved.push((server, ws));
                        }
                        Ok(resolved)
                    })
                }),
            }
        });
        #[cfg(unix)]
        let mut hosted_children = hosted::Children::with_services(
            delivery.and_then(|(data, parented)| {
                let made = (|| -> Result<_> {
                    let (node, workspace) = (node.clone(), provision.workspace);
                    Ok(std::sync::Arc::new(
                        super::spawn_delivery::SpawnDelivery::new(
                            &data,
                            &binding.pile,
                            binding.signer,
                            workspace,
                            &provision.launch.state_dir,
                            Box::new(move || {
                                let workspace =
                                    with_node(&node, |node| node.config()?.runtime_workspace(workspace))?
                                        .with_context(|| {
                                        format!("zooid workspace {workspace:x} is unavailable")
                                    })?;
                                Ok(workspace
                                    .routes
                                    .get(&faculties::schemas::orient::RECEIPTS_SCOPE_ID)
                                    .context("the zooid workspace has no Orient receipt route")?
                                    .raw)
                            }),
                            parented,
                        )?,
                    ))
                })();
                // Without it the node still parents its children; nothing
                // is delivered to them, and the node says why.
                made.map_err(|error| {
                    eprintln!(
                        "Zooid placement: the node does not deliver to its hosted children: {error:#}"
                    )
                })
                .ok()
            }),
            hosted_mcp_session,
        );
        let mut paused = false;
        let mut observe_now = false;
        let mut placement_watch = PlacementWatch::default();
        let mut rule_incomplete_gates = RuleIncompleteGates::default();
        enum LoopEvent {
            Stop,
            Drain(DrainCommand),
            Refresh,
        }
        loop {
            let event = if observe_now && !paused {
                observe_now = false;
                if *stop.borrow() {
                    LoopEvent::Stop
                } else {
                    LoopEvent::Refresh
                }
            } else {
                let retry_deadline = (!paused)
                    .then_some(placement_watch.retry_at)
                    .flatten()
                    .map(tokio::time::Instant::from_std);
                runtime.block_on(async {
                    if *stop.borrow() {
                        return LoopEvent::Stop;
                    }
                    tokio::select! {
                        biased;
                        _ = stop.changed() => LoopEvent::Stop,
                        cmd = drain_rx.recv() => match cmd {
                            Some(cmd) => LoopEvent::Drain(cmd),
                            None => LoopEvent::Stop,
                        },
                        pending = refresh.changed(), if !paused => {
                            if pending.is_ok() {
                                LoopEvent::Refresh
                            } else {
                                LoopEvent::Stop
                            }
                        }
                        _ = async {
                            match retry_deadline {
                                Some(deadline) => tokio::time::sleep_until(deadline).await,
                                None => std::future::pending().await,
                            }
                        }, if !paused && retry_deadline.is_some() => LoopEvent::Refresh,
                    }
                })
            };
            match event {
                LoopEvent::Stop => break,
                LoopEvent::Drain(DrainCommand::Drain { mode, reply }) => {
                    paused = true;
                    placement_watch.clear();
                    rule_incomplete_gates.clear();
                    let mut stopped = Vec::new();
                    #[cfg(unix)]
                    let hosted_runs = hosted_children.runs();
                    #[cfg(feature = "embedded-drive")]
                    stopped.extend(residents.names().into_iter().map(|name| StoppedRun {
                        name,
                        run: None,
                        returns: None,
                    }));
                    #[cfg(unix)]
                    match mode {
                        DrainMode::Shutdown | DrainMode::Pause => {
                            hosted_children.stop_for_shutdown()
                        }
                        DrainMode::Cancel => hosted_children.cancel(),
                    }
                    #[cfg(feature = "embedded-drive")]
                    let residents_result = residents.drain_sessions();
                    #[cfg(unix)]
                    let hosted_result = hosted_children.finish(&hosted_spawn);
                    let mut drain_result = Ok(());
                    #[cfg(feature = "embedded-drive")]
                    if let Err(error) = residents_result {
                        drain_result = Err(error);
                    }
                    #[cfg(unix)]
                    if let Err(error) = hosted_result {
                        drain_result = match drain_result {
                            Ok(()) => Err(error),
                            Err(prev) => Err(anyhow::anyhow!("{prev:#}; {error:#}")),
                        };
                    }
                    #[cfg(unix)]
                    if drain_result.is_ok() && mode == DrainMode::Pause {
                        match hosted::ended_runs(&hosted_spawn, hosted_runs) {
                            Ok(runs) => stopped.extend(runs),
                            Err(error) => drain_result = Err(error),
                        }
                    }
                    if drain_result.is_ok() {
                        let problem = Some(match mode {
                            DrainMode::Pause => {
                                "paused on request; nothing is placed until it is resumed"
                                    .to_owned()
                            }
                            DrainMode::Shutdown | DrainMode::Cancel => format!(
                                "the provisioned zooid workspace {:x} is draining for \
                                 reconfiguration",
                                provision.workspace
                            ),
                        });
                        super::update(&state, |status| {
                            status.zooid_placement_problem = problem.clone();
                            status.zooid_placement_provision_lost = true;
                            status.zooid_placement_lost_runs = 0;
                        });
                        last_problem = problem;
                    }
                    let _ = reply.send(drain_result.map(|()| stopped));
                    continue;
                }
                LoopEvent::Drain(DrainCommand::Commit) => {
                    let problem = Some(format!(
                        "the provisioned zooid workspace {:x} is no longer enrolled",
                        provision.workspace
                    ));
                    super::update(&state, |status| {
                        status.zooid_placement_problem = problem.clone();
                        status.zooid_placement_provision_lost = true;
                        status.zooid_placement_lost_runs = 0;
                    });
                    break;
                }
                LoopEvent::Drain(DrainCommand::Resume) => {
                    paused = false;
                    observe_now = true;
                    placement_watch.clear();
                    rule_incomplete_gates.clear();
                    last_problem = None;
                    super::update(&state, |status| {
                        status.zooid_placement_problem = None;
                        status.zooid_placement_provision_lost = false;
                        status.zooid_placement_lost_runs = 0;
                    });
                    continue;
                }
                LoopEvent::Refresh => {}
            }
            let mut lost_runs_observed: Option<usize> = None;
            let outcome = (|| {
                let workspace_and_maint = with_node(&node, |node| {
                    let config = node.config()?;
                    let workspace = config.runtime_workspace(provision.workspace)?;
                    let maintenance_enabled = config
                        .settings()
                        .map(|settings| settings.maintenance_enabled)
                        .unwrap_or(false);
                    Ok((workspace, maintenance_enabled))
                });
                let maintenance_enabled = match workspace_and_maint.and_then(|(workspace, maint)| {
                    ensure!(
                        workspace.is_some(),
                        "the provisioned zooid workspace {:x} is no longer enrolled",
                        provision.workspace
                    );
                    Ok(maint)
                }) {
                    Ok(maint) => maint,
                    Err(error) => {
                        placement_watch.clear();
                        rule_incomplete_gates.clear();
                        #[cfg(feature = "embedded-drive")]
                        residents.cancel_sessions();
                        #[cfg(unix)]
                        let error = placement_fault(&hosted_spawn, &mut hosted_children, error);
                        #[cfg(not(unix))]
                        let error = anyhow::Error::new(ProvisionLost(error));
                        return Err(error);
                    }
                };
                // Run placement first so bounded acquisition/indexing prepares
                // fresh D_private commits and keeps hosted MCP authority current
                // before the three rule observers read the same collection.
                // A failed observation must not suspend unrelated placement.
                let observe_result = observe(
                    &spawn,
                    &provision,
                    signer.to_inline(),
                    maintenance_enabled,
                    &stop,
                    &state,
                    &mut lost_runs_observed,
                    &mut placement_watch,
                    #[cfg(unix)]
                    (&hosted_spawn, &mut hosted_children),
                    #[cfg(feature = "embedded-drive")]
                    (&mut residents, &session),
                );
                // Reuse the placement clock, including while Goals or Health is quiet.
                // When maintenance_enabled is false, gate each rule observer on O(1)
                // changes to the uncovered collection's canonical Rank9 attachment so
                // incoming raw commits do not trigger repeated full-collection scans.
                let idle_result = idle.as_mut().map_or(Ok(()), |observer| {
                    observe_rule_with_gate(
                        &spawn,
                        maintenance_enabled,
                        &mut rule_incomplete_gates.idle,
                        || {
                            let now = faculties::clock::now()?;
                            observer.observe(&spawn, signer.to_inline(), now)
                        },
                    )
                });
                let peer_silence_result = peer_silence.as_mut().map_or(Ok(()), |observer| {
                    observe_rule_with_gate(
                        &spawn,
                        maintenance_enabled,
                        &mut rule_incomplete_gates.peer_silence,
                        || {
                            let now = faculties::clock::now()?;
                            observer.observe(&spawn, signer.to_inline(), now)
                        },
                    )
                });
                let schedule_result = schedule.as_mut().map_or(Ok(()), |observer| {
                    observe_rule_with_gate(
                        &spawn,
                        maintenance_enabled,
                        &mut rule_incomplete_gates.schedule,
                        || {
                            let now = faculties::clock::now()?;
                            observer.observe(&spawn, signer.to_inline(), now)
                        },
                    )
                });
                combine_pass_outcomes(
                    observe_result,
                    idle_result,
                    peer_silence_result,
                    schedule_result,
                )
            })();
            let (problem, provision_lost) = match outcome {
                Ok(()) => (None, false),
                Err(error) => (Some(format!("{error:#}")), is_provision_lost(&error)),
            };
            if problem != last_problem {
                if let Some(problem) = &problem {
                    eprintln!("Zooid placement: {problem}");
                }
                last_problem = problem.clone();
            }
            super::update(&state, |status| {
                status.zooid_placement_problem = problem.clone();
                status.zooid_placement_provision_lost = provision_lost;
                if let Some(lost_runs) = lost_runs_observed {
                    status.zooid_placement_lost_runs = lost_runs;
                }
            });
        }
        #[cfg(unix)]
        hosted_children.stop_for_shutdown();
        #[cfg(feature = "embedded-drive")]
        let residents_result = residents.finish();
        #[cfg(unix)]
        let hosted_result = hosted_children.finish(&hosted_spawn);
        let closed = spawn.storage().close();
        #[cfg(feature = "embedded-drive")]
        residents_result?;
        #[cfg(unix)]
        hosted_result?;
        closed
    })();
    if let Err(error) = &result {
        eprintln!("Zooid placement worker: {error:#}");
        super::update(&state, |status| {
            status.zooid_placement_problem = Some(format!("{error:#}"));
            status.zooid_placement_provision_lost = true;
        });
    }
    result
}

#[cfg(test)]
mod tests;

/// Placement and settlement publish all four routes as the active node.
fn require_placement_write_observed(
    spawn: &Spawn,
) -> Result<triblespace::core::repo::StoreDependencies> {
    use triblespace::core::collection::observed_store::ObservedStore;
    let storage = spawn.storage();
    let workspace = storage
        .selected_workspace()
        .context("missing zooid workspace binding")?;
    storage.with_authored(|writer, runtime| {
        let snapshot = writer.store().snapshot()?;
        let observed = ObservedStore::new(snapshot);
        for (role, label) in [
            (faculties::schemas::spawn::DEFAULT_SCOPE_ID, "Spawn"),
            (faculties::schemas::blockdag::DEFAULT_SCOPE_ID, "Archive"),
            (faculties::schemas::relations::DEFAULT_SCOPE_ID, "Relations"),
            (faculties::schemas::message::DEFAULT_SCOPE_ID, "Message"),
        ] {
            let root = *workspace
                .routes
                .get(&role)
                .with_context(|| format!("zooid workspace has no {label} route"))?;
            let collection = faculties::collection_names::open_workspace_in(&observed, root)
                .with_context(|| format!("zooid executor needs {label} WRITE"))?;
            writer
                .preflight_write(collection, runtime)
                .with_context(|| format!("zooid executor needs {label} WRITE"))?;
            // `open_workspace_in` records the descriptor blob in `observed.blobs`,
            // and `preflight_write` checks admission from descriptor + capability
            // proofs (never COMMIT/DERIVE/ATTACH/MERGE records). `ScopeWatch`
            // always watches `capability_proofs` (both legacy and keyed), so
            // unrelated Message/Archive/Relations commits must not invalidate
            // placement.
        }
        Ok(observed.dependencies())
    })
}

fn require_placement_write(spawn: &Spawn) -> Result<()> {
    require_placement_write_observed(spawn).map(drop)
}

/// Whether `error` is an observation that selected a foundation it could not
/// read, rather than a failure of what this executor is allowed to do.
pub(super) fn incomplete_read(error: &anyhow::Error) -> bool {
    incomplete_unread(error).is_some()
}

/// Whether `error` is an [`faculties::storage::IncompleteAttachedRead`]
/// explicitly attested as [`faculties::spawn::PendingBeforeWrite`] (strictly
/// before the called operation wrote anything).
pub(super) fn prewrite_incomplete_read(error: &anyhow::Error) -> bool {
    incomplete_read(error) && error.is::<faculties::spawn::PendingBeforeWrite>()
}

fn incomplete_unread(
    error: &anyhow::Error,
) -> Option<
    &triblespace::core::collection::Support<
        triblespace::core::blob::encodings::simplearchive::SimpleArchive,
    >,
> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<faculties::storage::IncompleteAttachedRead>())
        .map(|incomplete| &incomplete.unread)
}

const PLACEMENT_PREPARE_SOURCE_BYTES: u64 = 16 * 1024 * 1024;
const PLACEMENT_PREPARE_MAX_ATTEMPTS: usize = 3;
const PLACEMENT_ACQUIRE_MAX_FOUNDATIONS: usize = 16;
const PLACEMENT_ACQUIRE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// Explicit owning-caller bounded durable Succinct+Rank9 preparation for
/// placement's strict scopes when background maintenance is enabled on this
/// node. When a small set of remote commit records arrived ahead of their
/// `SimpleArchive` blobs, asks the pile's owner acquisition socket to pull
/// those missing foundations within a short bounded deadline before indexing.
/// Keeps `observe_scope` and all ordinary reads completely free of
/// maintenance, and never writes or acquires when `maintenance_enabled` is
/// false (e.g. Mac).
fn prepare_placement_fact_indexes(
    spawn: &Spawn,
    unread: &triblespace::core::collection::Support<
        triblespace::core::blob::encodings::simplearchive::SimpleArchive,
    >,
) -> Result<()> {
    use faculties::schemas::{blockdag, relations, spawn as spawn_schema};
    let storage = spawn.storage();
    storage.with_authored(|writer, runtime| {
        let _ = writer.acquire_unread_foundations(
            runtime,
            unread,
            PLACEMENT_ACQUIRE_MAX_FOUNDATIONS,
            PLACEMENT_ACQUIRE_DEADLINE,
        )?;
        let node = writer.key().id();
        let mut seen = Vec::new();
        let budget = triblespace::core::budget::Budget::SourceBytes(PLACEMENT_PREPARE_SOURCE_BYTES);
        let mut prepared_any = false;
        for scope in [
            spawn_schema::DEFAULT_SCOPE_ID,
            blockdag::DEFAULT_SCOPE_ID,
            relations::DEFAULT_SCOPE_ID,
        ] {
            let Ok(source) = storage.open_collection_read_as(writer.store(), scope, &node, runtime)
            else {
                continue;
            };
            if seen.contains(&source.handle()) {
                continue;
            }
            seen.push(source.handle());
            let _progress = writer.prepare_fact_indexes(source, budget)?;
            prepared_any = true;
        }
        if prepared_any {
            triblespace::core::repo::StorageFlush::flush(writer.store())?;
        }
        Ok(())
    })
}

/// Retry one pure strict owning-caller read when `maintenance_enabled` is true
/// and it fails with `IncompleteAttachedRead`, running bounded remote
/// acquisition (for small missing foundation batches) and durable
/// Succinct+Rank9 preparation between attempts. Stops immediately if the exact
/// same error repeats unchanged (for example, an unresident blob whose peer is
/// unreachable), never retries writes, and never writes or acquires when
/// `maintenance_enabled` is false.
pub(super) fn retry_incomplete_with_prepare<T>(
    spawn: &Spawn,
    maintenance_enabled: bool,
    mut op: impl FnMut() -> Result<T>,
) -> Result<T> {
    let mut last_incomplete: Option<String> = None;
    for attempt in 0..=PLACEMENT_PREPARE_MAX_ATTEMPTS {
        match op() {
            Ok(value) => return Ok(value),
            Err(error)
                if maintenance_enabled
                    && attempt < PLACEMENT_PREPARE_MAX_ATTEMPTS
                    && incomplete_read(&error) =>
            {
                let signature = format!("{error:#}");
                if last_incomplete.as_deref() == Some(signature.as_str()) {
                    return Err(error);
                }
                last_incomplete = Some(signature);
                let unread = incomplete_unread(&error).expect("incomplete_read matched");
                if let Err(prepare_err) = prepare_placement_fact_indexes(spawn, unread) {
                    eprintln!(
                        "Zooid placement: bounded fact-index preparation failed: {prepare_err:#}"
                    );
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!()
}

/// Retry an operation that may write only when `maintenance_enabled` is true
/// and it fails with an [`faculties::storage::IncompleteAttachedRead`]
/// explicitly attested as [`faculties::spawn::PendingBeforeWrite`]. Never
/// retries unattested or post-write errors, stops immediately when the exact
/// same error repeats unchanged, and never writes or acquires when
/// `maintenance_enabled` is false.
pub(super) fn retry_prewrite_incomplete_with_prepare<T>(
    spawn: &Spawn,
    maintenance_enabled: bool,
    mut op: impl FnMut() -> Result<T>,
) -> Result<T> {
    let mut last_incomplete: Option<String> = None;
    for attempt in 0..=PLACEMENT_PREPARE_MAX_ATTEMPTS {
        match op() {
            Ok(value) => return Ok(value),
            Err(error)
                if maintenance_enabled
                    && attempt < PLACEMENT_PREPARE_MAX_ATTEMPTS
                    && prewrite_incomplete_read(&error) =>
            {
                let signature = format!("{error:#}");
                if last_incomplete.as_deref() == Some(signature.as_str()) {
                    return Err(error);
                }
                last_incomplete = Some(signature);
                let unread = incomplete_unread(&error).expect("prewrite_incomplete_read matched");
                if let Err(prepare_err) = prepare_placement_fact_indexes(spawn, unread) {
                    eprintln!(
                        "Zooid placement: bounded fact-index preparation failed: {prepare_err:#}"
                    );
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!()
}

fn placed_observed_or_prepare(
    spawn: &Spawn,
    host: faculties::spawn::HostKey,
    maintenance_enabled: bool,
) -> Result<(
    faculties::spawn::Placed,
    faculties::storage::FacultySnapshot,
    faculties::storage::Host,
    triblespace::core::repo::StoreDependencies,
)> {
    retry_incomplete_with_prepare(spawn, maintenance_enabled, || spawn.placed_observed(host))
}

/// A loss of authority (the workspace is no longer enrolled or its binding
/// changed, or this node can no longer write its placement routes): fence
/// every hosted child.
#[cfg(unix)]
fn placement_fault(
    spawn: &Spawn,
    children: &mut hosted::Children,
    error: anyhow::Error,
) -> anyhow::Error {
    let problems = children.reconcile(spawn, &[]);
    let error = if problems.is_empty() {
        error
    } else {
        error.context(format!("draining hosted runs: {}", problems.join("\n")))
    };
    anyhow::Error::new(ProvisionLost(error))
}

/// Bounded exponential retry backoff when `PlacementWatch` settles with a
/// problem whose watched blobs are still missing locally (e.g. a cross-host
/// `zooid_spawn` commit arriving ahead of its name/brief text blob).
/// `ScopeWatch` still wakes immediately on the next tick if background sync
/// delivers the blob sooner; this timer guarantees periodic on-demand
/// `AcquiringReader` re-attempts without 1 Hz CPU spin if the peer stays away.
const MISSING_BLOB_RETRY_BACKOFF: [std::time::Duration; 5] = [
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(4),
    std::time::Duration::from_secs(8),
    std::time::Duration::from_secs(15),
    std::time::Duration::from_secs(30),
];

/// Pure in-memory derivation of the canonical Rank9 attachment handle
/// (`simple_to_succinct` -> `raw_to_rank9`) for `source`, with zero pile writes.
fn canonical_rank9_handle(
    source: triblespace::core::collection::Collection<
        triblespace::core::blob::encodings::simplearchive::SimpleArchive,
    >,
) -> triblespace::core::collection::CollectionHandle {
    use triblespace::core::collection::CollectionStoreExt;
    use triblespace::core::collection::succinctarchive_union::{raw_to_rank9, simple_to_succinct};
    let mut scratch = triblespace::core::repo::memoryrepo::MemoryRepo::for_host(
        ed25519_dalek::SigningKey::from_bytes(&[0u8; 32]).verifying_key(),
    );
    let succinct = scratch
        .attach(source, simple_to_succinct())
        .expect("canonical simple_to_succinct descriptor");
    scratch
        .attach(source, raw_to_rank9(succinct))
        .expect("canonical raw_to_rank9 descriptor")
        .handle()
}

fn snapshot_and_host(
    spawn: &Spawn,
) -> Option<(faculties::storage::FacultySnapshot, faculties::storage::Host)> {
    use triblespace::core::repo::SnapshotSource;
    spawn
        .storage()
        .with_authored(|authored, _| Ok((authored.store().snapshot()?, authored.key().id().host())))
        .ok()
}

/// O(1) monotone gate for `maintenance_enabled == false` nodes when a strict
/// Rank9 read fails with `IncompleteAttachedRead`.
///
/// While background maintenance is disabled, new commits arriving in the raw
/// `SimpleArchive` collection can never close an existing Rank9 coverage gap
/// (only enabling maintenance or a new local Rank9 attachment/merge record
/// can). Recording a pre-read snapshot over ONLY the uncovered collection's
/// canonical Rank9 attachment handle lets the worker skip redundant full scans
/// across incoming raw commits while waking immediately on any Rank9 progress
/// or when `maintenance_enabled` flips to `true`.
#[derive(Default)]
pub(super) struct IncompleteRank9Gate {
    watch: faculties::storage::ScopeWatch,
    problem: Option<String>,
    #[cfg(test)]
    pub(super) hits: usize,
}

impl IncompleteRank9Gate {
    pub(super) fn clear(&mut self) {
        self.watch.clear();
        self.problem = None;
    }

    fn cached_if_unchanged(&mut self, spawn: &Spawn, maintenance_enabled: bool) -> Option<String> {
        if maintenance_enabled {
            self.clear();
            return None;
        }
        self.problem.as_ref()?;
        if let Some((sampled, host_id)) = snapshot_and_host(spawn)
            && self.watch.is_unchanged(&sampled, host_id)
        {
            #[cfg(test)]
            {
                self.hits += 1;
            }
            return self.problem.clone();
        }
        self.clear();
        None
    }

    fn record_incomplete(
        &mut self,
        pre_snapshot: Option<(
            faculties::storage::FacultySnapshot,
            faculties::storage::Host,
        )>,
        error: &anyhow::Error,
    ) {
        let Some(unread) = incomplete_unread(error) else {
            self.clear();
            return;
        };
        let Some((snapshot, host_id)) = pre_snapshot else {
            self.clear();
            return;
        };
        let rank9 = canonical_rank9_handle(unread.collection());
        let mut deps = triblespace::core::repo::StoreDependencies::default();
        deps.records.insert(
            triblespace::core::collection::CollectionRecordSelector::Collection(rank9),
        );
        self.watch.record_dependencies(snapshot, host_id, deps);
        self.problem = Some(format!("{error:#}"));
    }
}

#[derive(Default)]
struct RuleIncompleteGates {
    idle: IncompleteRank9Gate,
    peer_silence: IncompleteRank9Gate,
    schedule: IncompleteRank9Gate,
}

impl RuleIncompleteGates {
    fn clear(&mut self) {
        self.idle.clear();
        self.peer_silence.clear();
        self.schedule.clear();
    }
}

pub(super) fn observe_rule_with_gate(
    spawn: &Spawn,
    maintenance_enabled: bool,
    gate: &mut IncompleteRank9Gate,
    observe_fn: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if let Some(problem) = gate.cached_if_unchanged(spawn, maintenance_enabled) {
        anyhow::bail!("{problem}");
    }
    let pre_snapshot = (!maintenance_enabled).then(|| snapshot_and_host(spawn)).flatten();
    match observe_fn() {
        Ok(()) => {
            gate.clear();
            Ok(())
        }
        Err(error) => {
            if !maintenance_enabled && incomplete_read(&error) {
                gate.record_incomplete(pre_snapshot, &error);
            } else {
                gate.clear();
            }
            Err(error)
        }
    }
}

#[derive(Default)]
struct PlacementWatch {
    watch: faculties::storage::ScopeWatch,
    /// O(1) attached-Rank9 gate when `maintenance_enabled == false` and the
    /// last placement read failed with `IncompleteAttachedRead`.
    incomplete_rank9: IncompleteRank9Gate,
    /// Deterministic settled outcome `(lost_runs, optional problem text)` for
    /// the watched snapshot, so steady capacity/standing problems preserve
    /// their exact visible status without re-scanning Spawn/Archive every 1 s.
    settled: Option<(usize, Option<String>)>,
    /// Earliest retry instant when a settled problem still depends on one or
    /// more blobs missing from the local pile; `None` once all watched blobs
    /// are resident (or no problem is standing).
    retry_at: Option<std::time::Instant>,
    /// Backoff step preserved across timer-triggered retries while blobs remain
    /// missing, and reset on any store change or clean settlement.
    retry_step: usize,
    #[cfg(test)]
    cache_hits: usize,
}

impl PlacementWatch {
    fn clear(&mut self) {
        self.watch.clear();
        self.incomplete_rank9.clear();
        self.settled = None;
        self.retry_at = None;
        self.retry_step = 0;
    }

    fn clear_for_retry(&mut self) {
        self.watch.clear();
        self.incomplete_rank9.clear();
        self.settled = None;
        self.retry_at = None;
    }

    fn retry_due(&self, now: std::time::Instant) -> bool {
        self.retry_at.is_some_and(|deadline| now >= deadline)
    }

    fn arm_missing_blob_retry(&mut self, now: std::time::Instant) {
        let idx = self.retry_step.min(MISSING_BLOB_RETRY_BACKOFF.len() - 1);
        self.retry_at = Some(now + MISSING_BLOB_RETRY_BACKOFF[idx]);
        self.retry_step = (self.retry_step + 1).min(MISSING_BLOB_RETRY_BACKOFF.len() - 1);
    }
}

fn observe(
    spawn: &Spawn,
    provision: &PlacementExecutor,
    host: faculties::spawn::HostKey,
    maintenance_enabled: bool,
    stop: &watch::Receiver<bool>,
    state: &Arc<Mutex<Status>>,
    lost_runs_out: &mut Option<usize>,
    placement_watch: &mut PlacementWatch,
    #[cfg(unix)] hosted: (&Spawn, &mut hosted::Children),
    #[cfg(feature = "embedded-drive")] embedded: (&mut embedded::Residents, &dyn Fn() -> Storage),
) -> Result<()> {
    observe_at(
        spawn,
        provision,
        host,
        maintenance_enabled,
        stop,
        state,
        lost_runs_out,
        placement_watch,
        std::time::Instant::now(),
        #[cfg(unix)]
        hosted,
        #[cfg(feature = "embedded-drive")]
        embedded,
    )
}

fn observe_at(
    spawn: &Spawn,
    provision: &PlacementExecutor,
    host: faculties::spawn::HostKey,
    maintenance_enabled: bool,
    stop: &watch::Receiver<bool>,
    state: &Arc<Mutex<Status>>,
    lost_runs_out: &mut Option<usize>,
    placement_watch: &mut PlacementWatch,
    now: std::time::Instant,
    #[cfg(unix)] hosted: (&Spawn, &mut hosted::Children),
    #[cfg(feature = "embedded-drive")] embedded: (&mut embedded::Residents, &dyn Fn() -> Storage),
) -> Result<()> {
    #[cfg(unix)]
    let (parent, children) = hosted;
    #[cfg(feature = "embedded-drive")]
    let (residents, session) = embedded;
    if let Some(problem) = placement_watch
        .incomplete_rank9
        .cached_if_unchanged(spawn, maintenance_enabled)
    {
        #[cfg(unix)]
        children.set_incomplete(true);
        anyhow::bail!("{problem}");
    }
    let mut local_attention = false;
    #[cfg(unix)]
    {
        local_attention |= children.needs_attention();
    }
    #[cfg(feature = "embedded-drive")]
    {
        local_attention |= residents.needs_attention();
    }
    let store_unchanged = !local_attention
        && placement_watch.settled.is_some()
        && spawn
            .storage()
            .with_authored(|authored, _| {
                let host_id = authored.key().id().host();
                let sampled = authored.store().snapshot()?;
                Ok(placement_watch.watch.is_unchanged(&sampled, host_id))
            })
            .unwrap_or(false);
    let retry_due = store_unchanged && placement_watch.retry_due(now);
    if store_unchanged
        && !retry_due
        && let Some((lost_runs, ref problem)) = placement_watch.settled
    {
        #[cfg(test)]
        {
            placement_watch.cache_hits += 1;
        }
        *lost_runs_out = Some(lost_runs);
        if let Some(problem) = problem {
            anyhow::bail!("{problem}");
        }
        return Ok(());
    }
    if retry_due {
        placement_watch.clear_for_retry();
    } else {
        placement_watch.clear();
    }
    let pre_snapshot = (!maintenance_enabled)
        .then(|| snapshot_and_host(spawn))
        .flatten();
    let placed = placed_observed_or_prepare(spawn, host, maintenance_enabled);
    // A read that selects a foundation it cannot read is an incomplete
    // observation: it says nothing about who is placed here, so the running
    // children stay as they are, nothing starts on it, and the next complete
    // read reconciles. Any other failure (a changed workspace binding among
    // them) drains as a loss of authority.
    let placed = placed.map_err(|error| {
        if incomplete_read(&error) {
            if !maintenance_enabled {
                placement_watch
                    .incomplete_rank9
                    .record_incomplete(pre_snapshot, &error);
            }
            // Keep the process, but suspend tool authority until a complete
            // observation can fence obsolete runs before resuming the rest.
            #[cfg(unix)]
            children.set_incomplete(true);
            error
        } else {
            #[cfg(unix)]
            {
                placement_fault(parent, children, error)
            }
            #[cfg(not(unix))]
            {
                error
            }
        }
    });
    #[cfg(not(feature = "embedded-drive"))]
    let (placed, sampled_placed, host_id, mut watch_deps) = placed?;
    #[cfg(feature = "embedded-drive")]
    let (placed, sampled_placed, host_id, mut watch_deps) = {
        let (placed, sampled_placed, host_id, watch_deps) = placed?;
        if residents.reconcile(&placed, spawn, host)? {
            // An embedded resident settled ContextFull and was evicted after joining
            // its final Archive publication; re-sample `placed` so the start loop
            // below launches from the fresh tail rather than the pre-exit snapshot.
            let refreshed = placed_observed_or_prepare(spawn, host, maintenance_enabled);
            #[cfg(unix)]
            let refreshed = refreshed.map_err(|error| {
                if incomplete_read(&error) {
                    children.set_incomplete(true);
                    error
                } else {
                    placement_fault(parent, children, error)
                }
            });
            refreshed?
        } else {
            (placed, sampled_placed, host_id, watch_deps)
        }
    };
    if placed.here().next().is_some() {
        let authority = require_placement_write_observed(spawn);
        #[cfg(unix)]
        let authority = authority.map_err(|error| placement_fault(parent, children, error));
        #[cfg(not(unix))]
        let authority = authority.map_err(|error| anyhow::Error::new(ProvisionLost(error)));
        let auth_deps = authority?;
        watch_deps.records.union(auth_deps.records);
        watch_deps.blobs.union(auth_deps.blobs);
        watch_deps.locators.union(auth_deps.locators);
        watch_deps.capability_proofs |= auth_deps.capability_proofs;
        watch_deps.all_records |= auth_deps.all_records;
        watch_deps.all_blobs |= auth_deps.all_blobs;
    }
    #[cfg(unix)]
    let mut problems = {
        children.recover(parent, &provision.launch, maintenance_enabled)?;
        children.reconcile(parent, &placed.here().collect::<Vec<_>>())
    };
    #[cfg(not(unix))]
    let mut problems = Vec::new();
    let mut lost_runs = 0usize;
    let mut started_any = false;
    let mut has_local_provider = false;
    let mut has_external_busy = false;
    let mut has_transient_error = !problems.is_empty();
    for zooid in &placed.zooids {
        if *stop.borrow() {
            break;
        }
        let placement = match &zooid.standing {
            Standing::Here(placement) => placement,
            Standing::Nothing { reason } => {
                if zooid.heads.iter().any(|head| head.host.contains(&host)) {
                    problems.push(format!("zooid {:x}: {reason}", zooid.zooid));
                }
                continue;
            }
        };
        if let Some(refusal) = &placement.pending_refusal {
            problems.push(refusal.line(&placement.name));
            continue;
        }
        if placed.is_settled(placement.zooid) {
            continue;
        }
        if let Some(spec) = placement.model_spec {
            #[cfg(feature = "embedded-drive")]
            if let Some(model) = &provision.model {
                if model.spec() != spec {
                    problems.push(format!("{} binds model {spec:x}, absent from this node", placement.name));
                } else {
                    match residents.start(
                        spawn,
                        placement,
                        model.clone(),
                        host,
                        provision.launcher.clone(),
                        session,
                        state.clone(),
                        maintenance_enabled,
                    ) {
                        Ok(embedded::StartOutcome::Started) => started_any = true,
                        Ok(embedded::StartOutcome::AlreadyRunning) => {}
                        Ok(embedded::StartOutcome::CapacityFull) => {
                            problems.push(format!("{}: all provisioned model sessions are occupied", placement.name));
                        }
                        Err(error) => {
                            has_transient_error = true;
                            problems.push(format!("{}: {error:#}", placement.name));
                        }
                    }
                }
                continue;
            }
            // No matching local model is mounted on this node: record the
            // deterministic standing refusal without falling through into
            // `Provider::Local` (which would leave `PlacementWatch` unarmed).
            problems.push(format!(
                "declaration {:x} binds model {spec:x}, which this provider executor cannot run",
                placement.declaration,
            ));
            continue;
        }
        let occurrence_workdir = match placement.pending {
            Some(id) => retry_incomplete_with_prepare(spawn, maintenance_enabled, || {
                spawn.occurrences(placement.zooid)
            })?
            .into_iter()
            .find(|occurrence| occurrence.id == id)
            .with_context(|| format!("pending occurrence {id:x} is no longer visible"))?
            .workdir_on(host)?,
            None => None,
        };
        let request = RealiseRequest {
            name: placement.name.clone(),
            workdir: (occurrence_workdir.is_none() && placement.launch.relative_workdir.is_none())
                .then(|| provision.workdir.clone()),
            effort: None,
            provider: placement
                .launch
                .provider
                .is_none()
                .then_some(provision.provider),
            cover: CoverWish::default(),
            resident: false,
            spawner: None,
            declaration: Some(placement.declaration),
            first_only: true,
            occurrence: placement.pending,
            workdir_root: Some(provision.workdir.clone()),
        };
        #[cfg(unix)]
        let (result, hosted_lost_run) =
            if placement.launch.provider.unwrap_or(provision.provider) == Provider::Local {
                let res = spawn.realise(&request);
                if !matches!(
                    res,
                    Ok(Realised::Refused(Refusal::BindsModel(_) | Refusal::NotPlacedHere(_)))
                ) {
                    has_local_provider = true;
                }
                (res, None)
            } else {
                match children.realise(
                    parent,
                    provision,
                    host,
                    placement,
                    request,
                    maintenance_enabled,
                ) {
                    Ok(outcome) => {
                        has_external_busy |= outcome.external_busy;
                        (Ok(outcome.realised), outcome.lost_run)
                    }
                    Err(error) => (Err(error), None),
                }
            };
        #[cfg(not(unix))]
        let (result, hosted_lost_run) = {
            let res = spawn.realise(&request);
            if placement.launch.provider.unwrap_or(provision.provider) == Provider::Local
                && !matches!(
                    res,
                    Ok(Realised::Refused(Refusal::BindsModel(_) | Refusal::NotPlacedHere(_)))
                )
            {
                has_local_provider = true;
            }
            (res, None)
        };
        match result {
            Ok(Realised::Started(run)) => {
                started_any = true;
                eprintln!(
                    "Zooid {} started run {:x} in {}.",
                    run.name, run.run, run.unit
                );
                for warning in &run.warnings {
                    eprintln!("Zooid {}: {warning}", run.name);
                }
                super::update(state, |status| {
                    status.last_zooid_start = Some(crate::status::ZooidStart {
                        name: run.name.clone(),
                        declaration: run.realises.map(|id| format!("{id:x}")),
                        run: format!("{:x}", run.run),
                        unit: run.unit.clone(),
                        resumes: run.resumes.map(|id| format!("{id:x}")),
                        warnings: run.warnings.clone(),
                    });
                });
                if run.realises != Some(placement.declaration) {
                    problems.push(format!(
                        "run {:x} started without the expected declaration {:x}",
                        run.run, placement.declaration,
                    ));
                }
            }
            Ok(Realised::Refused(Refusal::BindsModel(model))) => problems.push(format!(
                "declaration {:x} binds model {model:x}, which this provider executor cannot run",
                placement.declaration,
            )),
            Ok(Realised::Refused(refusal @ Refusal::NotPlacedHere(_))) => {
                problems.push(refusal.line(&placement.name));
            }
            Ok(Realised::Refused(Refusal::AlreadyRealised { .. }))
                if placement.pending.is_none() =>
            {
                if let Some((lost_id, why)) = hosted_lost_run {
                    lost_runs += 1;
                    problems.push(format!(
                        "{}: run {lost_id:x} ended lost and was not restarted ({why}); it needs \
                         operator recovery",
                        placement.name
                    ));
                } else if placement.launch.provider.unwrap_or(provision.provider) == Provider::Local
                {
                    match spawn.show(&placement.name) {
                        Ok(view) => {
                            if let Some(previous) = view.runs.last()
                                && previous.ended()
                                && previous.result.iter().any(|res| res == "lost")
                            {
                                lost_runs += 1;
                                problems.push(format!(
                                    "{}: run {:x} ended lost and needs operator recovery",
                                    placement.name, previous.id
                                ));
                            }
                        }
                        Err(error) => problems.push(format!(
                            "{}: inspect realised run: {error:#}",
                            placement.name
                        )),
                    }
                }
            }
            Ok(Realised::Refused(_)) => {}
            Err(error) => {
                has_transient_error = true;
                problems.push(format!(
                    "declaration {:x}: {error:#}",
                    placement.declaration
                ));
            }
        }
    }
    *lost_runs_out = Some(lost_runs);
    let problem_text = (!problems.is_empty()).then(|| problems.join("\n"));
    let mut settle_ready =
        !started_any && !has_local_provider && !has_external_busy && !has_transient_error && !*stop.borrow();
    #[cfg(unix)]
    {
        settle_ready &= !children.needs_attention();
    }
    #[cfg(feature = "embedded-drive")]
    {
        settle_ready &= !residents.needs_attention();
    }
    if settle_ready {
        let has_missing_watched_blob = !problems.is_empty()
            && spawn
                .storage()
                .with_authored(|authored, _| {
                    let current = authored.store().snapshot()?;
                    for data in watch_deps.blobs.iter() {
                        let handle = triblespace::prelude::Inline::<
                            triblespace::prelude::inlineencodings::Handle<
                                triblespace::prelude::blobencodings::UnknownBlob,
                            >,
                        >::new(data.raw);
                        if !matches!(
                            triblespace::core::repo::BlobStoreList::contains_blob(&current, handle),
                            Ok(true)
                        ) {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                })
                .unwrap_or(true);
        placement_watch
            .watch
            .record_dependencies(sampled_placed, host_id, watch_deps);
        placement_watch.settled = Some((lost_runs, problem_text.clone()));
        if has_missing_watched_blob {
            placement_watch.arm_missing_blob_retry(now);
        } else {
            placement_watch.retry_at = None;
            placement_watch.retry_step = 0;
        }
    } else {
        placement_watch.retry_step = 0;
    }
    if let Some(problem) = problem_text {
        anyhow::bail!("{problem}");
    }
    Ok(())
}
