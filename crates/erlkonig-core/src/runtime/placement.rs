//! A locally provisioned executor for one exact workspace.

use super::{SharedNode, with_node};
use crate::{config::NodeBinding, status::Status};
use anyhow::{Context, Result, ensure};
use ed25519_dalek::VerifyingKey;
use faculties::spawn::{
    CoverWish, LaunchConfig, Launcher, Provider, RealiseRequest, Realised, Refusal, Spawn,
    Standing, SystemdLauncher,
};
use faculties::storage::Storage;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
use triblespace::core::id::Id;
use triblespace::core::repo::SnapshotSource;
use triblespace::prelude::IntoInline;

#[cfg(feature = "embedded-drive")]
pub(super) mod embedded;
#[cfg(target_os = "linux")]
mod hosted;
#[cfg(all(feature = "embedded-mini", target_os = "linux"))]
mod mini;

/// Only the node operator supplies this binding. A replicated placement
/// cannot choose a local executable, account or workspace. Portable declaration
/// directories resolve under this operator's root; host-local occurrence paths
/// retain their explicit host binding. Provider names use local LaunchConfig.
#[derive(Clone)]
pub struct PlacementExecutor {
    workspace: Id,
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
    #[cfg(feature = "embedded-drive")]
    pub fn with_model(mut self, model: Arc<dyn embedded::ResidentModel>) -> Result<Self> {
        ensure!(model.slots() > 0, "the local model needs a resident slot");
        self.model = Some(model);
        Ok(self)
    }

    /// Pin the operator-selected tool generation rather than using installed
    /// cohort aliases. Resolving each executable also freezes symlink targets.
    pub fn with_tools(mut self, directory: &std::path::Path) -> Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            directory.is_absolute(),
            "zooid tools directory must be absolute"
        );
        let directory = directory
            .canonicalize()
            .context("resolve zooid tools directory")?;
        let executable = |name: &str| -> Result<PathBuf> {
            let path = directory
                .join(name)
                .canonicalize()
                .with_context(|| format!("resolve provisioned {name}"))?;
            let metadata = std::fs::metadata(&path)?;
            ensure!(
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
                "provisioned {name} is not an executable file"
            );
            Ok(path)
        };
        self.launch.spawn = executable("zooid")?
            .to_str()
            .context("zooid path is not UTF-8")?
            .to_owned();
        self.launch.faculties = executable("faculties")?;
        self.launch.secrets = executable("secrets")?
            .to_str()
            .context("secrets path is not UTF-8")?
            .to_owned();
        self.launch.path = format!(
            "{}:{}",
            directory.to_str().context("tools path is not UTF-8")?,
            self.launch.path
        );
        Ok(self)
    }

    pub fn from_local_account(workspace: &str, workdir: PathBuf, provider: &str) -> Result<Self> {
        ensure!(
            cfg!(target_os = "linux"),
            "the zooid executor requires Linux systemd"
        );
        let workspace = Id::from_hex(workspace)
            .context("zooid executor needs an exact workspace revision ID")?;
        Self::new(
            workspace,
            workdir,
            Provider::parse(provider)?,
            LaunchConfig::from_home_env()?,
        )
    }

    pub fn new(
        workspace: Id,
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
            workdir,
            provider,
            launch,
            launcher: Arc::new(SystemdLauncher),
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

    #[cfg(target_os = "linux")]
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
    /// and the adapter. An explicit with_tools selection is already absolute.
    #[cfg(target_os = "linux")]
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

    /// The executor's Storage: the node's one pile as its host, and the key
    /// path the node writes as (the typed self.key on a switched node), pinned
    /// to the node's identity and exact workspace revision.
    fn open(&self, node: &SharedNode, binding: &NodeBinding) -> Result<Storage> {
        let (workspace, shared_pile, id) = with_node(node, |node| {
            let workspace = node
                .config()?
                .workspace(self.workspace)?
                .with_context(|| format!("zooid workspace {:X} is unavailable", self.workspace))?;
            Ok((workspace, node.pile.clone(), node.writer.id()))
        })?;
        Ok(
            Storage::shared_local_from_pile(
                binding.pile.clone(),
                Some(binding.storage_key()?),
                shared_pile,
                id.host(),
            )
            .with_workspace(
                faculties::workspace::Workspace {
                    id: workspace.id,
                    anchor: workspace.anchor,
                    label: workspace.label,
                    routes: workspace.routes,
                },
                id,
            ),
        )
    }
}

pub(super) fn run(
    provision: PlacementExecutor,
    binding: NodeBinding,
    node: SharedNode,
    state: Arc<Mutex<Status>>,
    mut stop: watch::Receiver<bool>,
    mut refresh: watch::Receiver<()>,
    delivery: Option<(PathBuf, Arc<super::parented_runs::ParentedRuns>)>,
    hosted_mcp: Option<(String, Arc<super::hosted_mcp::HostedMcpAuthority>)>,
    #[cfg(feature = "embedded-drive")] resident_stops: embedded::Stops,
) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    let result = (|| {
        // The placement name: the legacy key, or on a switched node its
        // retained key's public half. A name only (see Spawn::local_host).
        let signer = VerifyingKey::from_bytes(&binding.signer)?;
        let storage = provision.open(&node, &binding)?;
        let spawn = provision.spawn(storage.clone(), provision.launch.clone());
        #[cfg(target_os = "linux")]
        let hosted_spawn = provision.spawn(
            storage,
            LaunchConfig {
                parent_owned: true,
                ..provision.launch.clone()
            },
        );
        let mut last_problem = None;
        #[cfg(feature = "embedded-drive")]
        let mut residents = embedded::Residents::new(resident_stops);
        #[cfg(target_os = "linux")]
        let hosted_mcp_session = hosted_mcp.map(|(url, authority)| {
            let (node, workspace) = (node.clone(), provision.workspace);
            hosted::HostedMcpSession {
                url,
                authority,
                workspace: Arc::new(move || {
                    with_node(&node, |node| node.config()?.workspace(workspace))?.with_context(
                        || format!("zooid workspace {workspace:x} is unavailable"),
                    )
                }),
            }
        });
        #[cfg(target_os = "linux")]
        let mut hosted_children = hosted::Children::with_services(
            delivery.and_then(|(data, parented)| {
                let made = (|| -> Result<_> {
                    let (node, workspace) = (node.clone(), provision.workspace);
                    Ok(std::sync::Arc::new(
                        super::spawn_delivery::SpawnDelivery::new(
                            &data,
                            binding.signer,
                            workspace,
                            &provision.launch.state_dir,
                            Box::new(move || {
                                let workspace =
                                    with_node(&node, |node| node.config()?.workspace(workspace))?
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
        while runtime.block_on(async {
            if *stop.borrow() {
                return false;
            }
            tokio::select! {
                biased;
                _ = stop.changed() => false,
                pending = refresh.changed() => pending.is_ok(),
            }
        }) {
            let problem = (|| {
                let workspace =
                    with_node(&node, |node| node.config()?.workspace(provision.workspace));
                let authority = workspace.and_then(|workspace| {
                    ensure!(
                        workspace.is_some(),
                        "the provisioned zooid workspace {:x} is no longer enrolled",
                        provision.workspace
                    );
                    Ok(())
                });
                if let Err(error) = authority {
                    #[cfg(feature = "embedded-drive")]
                    residents.cancel_sessions();
                    #[cfg(target_os = "linux")]
                    let error = placement_fault(&hosted_spawn, &mut hosted_children, error);
                    return Err(error);
                }
                observe(
                    &spawn,
                    &provision,
                    signer.to_inline(),
                    &stop,
                    &state,
                    #[cfg(target_os = "linux")]
                    (&hosted_spawn, &mut hosted_children),
                    #[cfg(feature = "embedded-drive")]
                    &mut residents,
                )
            })()
            .err()
            .map(|error| format!("{error:#}"));
            if problem != last_problem {
                if let Some(problem) = &problem {
                    eprintln!("Zooid placement: {problem}");
                }
                super::update(&state, |status| {
                    status.zooid_placement_problem = problem.clone()
                });
                last_problem = problem;
            }
        }
        #[cfg(target_os = "linux")]
        hosted_children.stop_for_shutdown();
        #[cfg(feature = "embedded-drive")]
        let residents_result = residents.finish();
        #[cfg(target_os = "linux")]
        let hosted_result = hosted_children.finish(&hosted_spawn);
        let closed = spawn.storage().close();
        #[cfg(feature = "embedded-drive")]
        residents_result?;
        #[cfg(target_os = "linux")]
        hosted_result?;
        closed
    })();
    if let Err(error) = &result {
        eprintln!("Zooid placement worker: {error:#}");
        super::update(&state, |status| {
            status.zooid_placement_problem = Some(format!("{error:#}"))
        });
    }
    result
}

#[cfg(test)]
mod tests;

/// The executor writes each of its routes as the writer that will actually
/// write it. Spawn is on the keyed writer: as the node, so on a switched node
/// WRITE is decided for its typed key H on the exact route. Archive,
/// Relations and Message are not yet (goal 5924d7ad): faculties' compatibility
/// path signs them with the legacy key, on a switched node the retained one,
/// so their legacy WRITE is checked for that key.
fn require_placement_write(spawn: &Spawn) -> Result<()> {
    let storage = spawn.storage();
    let workspace = storage
        .selected_workspace()
        .context("missing zooid workspace binding")?;
    let node = storage.node_key()?.id();
    storage.with_store(|store, signer, _| {
        use triblespace::core::capability::{CapabilityResource, QuorumOutcome};
        use triblespace::core::collection::successor::decide_keyed_writer;
        use triblespace::core::repo::KeyedProofRead;
        let snapshot = store.snapshot()?;
        for (role, label, moved) in [
            (faculties::schemas::spawn::DEFAULT_SCOPE_ID, "Spawn", true),
            (faculties::schemas::blockdag::DEFAULT_SCOPE_ID, "Archive", false),
            (faculties::schemas::relations::DEFAULT_SCOPE_ID, "Relations", false),
            (faculties::schemas::message::DEFAULT_SCOPE_ID, "Message", false),
        ] {
            let root = *workspace
                .routes
                .get(&role)
                .with_context(|| format!("zooid workspace has no {label} route"))?;
            match (&node, moved) {
                (faculties::storage::NodeId::Keyed { public, .. }, true) => {
                    let collection =
                        faculties::collection_names::open_workspace_in(&snapshot, root)
                            .with_context(|| format!("zooid executor needs {label} WRITE"))?;
                    let proofs = snapshot
                        .keyed_proofs(CapabilityResource::from(collection.handle()))
                        .map_err(|error| anyhow::anyhow!("read keyed proofs: {error:?}"))?;
                    match decide_keyed_writer(&snapshot, root, public.get_handle(), &proofs) {
                        QuorumOutcome::Met => {}
                        outcome => anyhow::bail!(
                            "zooid executor needs {label} WRITE: route blake3:{} does not admit \
                             this node's typed key ({outcome:?})",
                            hex::encode(root.raw)
                        ),
                    }
                }
                _ => {
                    faculties::collection_names::open_workspace_write_in(
                        &snapshot,
                        signer.verifying_key(),
                        root,
                    )
                    .with_context(|| format!("zooid executor needs {label} WRITE"))?;
                }
            }
        }
        Ok(())
    })
}

/// A started run's Relations, Message and Archive writes go through the
/// compatibility path (those faculties are not on the keyed writer yet, goal
/// 5924d7ad): signed with the retained key, with no ATTACH a switched node's
/// store believes, so its own indexed reads would omit them until its
/// maintenance attaches them. On a switched node, keyed-attach those routes'
/// fact indexes now, as the node: keyed ATTACH by H only, nothing legacy. An
/// unswitched node does nothing here; its writes attach as they always did.
fn keyed_upkeep(spawn: &Spawn) -> Result<()> {
    let storage = spawn.storage();
    let Some(workspace) = storage.selected_workspace() else {
        return Ok(());
    };
    storage.with_authored(|authored, _| {
        if matches!(authored.key(), faculties::storage::NodeKey::Legacy(_)) {
            return Ok(());
        }
        let snapshot = authored.store().snapshot()?;
        let mut routes = Vec::new();
        for role in [
            faculties::schemas::relations::DEFAULT_SCOPE_ID,
            faculties::schemas::message::DEFAULT_SCOPE_ID,
            faculties::schemas::blockdag::DEFAULT_SCOPE_ID,
        ] {
            if let Some(root) = workspace.routes.get(&role) {
                routes.push(faculties::collection_names::open_workspace_in(&snapshot, *root)?);
            }
        }
        drop(snapshot);
        for collection in routes {
            authored.ensure_downstream(collection).with_context(|| {
                format!(
                    "keyed upkeep of blake3:{}",
                    hex::encode(collection.handle().raw)
                )
            })?;
        }
        Ok(())
    })
}

/// Whether `error` is an observation that selected a foundation it could not
/// read, rather than a failure of what this executor is allowed to do.
#[cfg(target_os = "linux")]
fn incomplete_read(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.is::<faculties::storage::IncompleteAttachedRead>())
}

/// A loss of authority (the workspace is no longer enrolled or its binding
/// changed, or this node can no longer write its placement routes): fence
/// every hosted child.
#[cfg(target_os = "linux")]
fn placement_fault(
    spawn: &Spawn,
    children: &mut hosted::Children,
    error: anyhow::Error,
) -> anyhow::Error {
    let problems = children.reconcile(spawn, &[]);
    if problems.is_empty() {
        error
    } else {
        error.context(format!("draining hosted runs: {}", problems.join("\n")))
    }
}

fn observe(
    spawn: &Spawn,
    provision: &PlacementExecutor,
    host: faculties::spawn::HostKey,
    stop: &watch::Receiver<bool>,
    state: &Arc<Mutex<Status>>,
    #[cfg(target_os = "linux")] hosted: (&Spawn, &mut hosted::Children),
    #[cfg(feature = "embedded-drive")] residents: &mut embedded::Residents,
) -> Result<()> {
    #[cfg(target_os = "linux")]
    let (parent, children) = hosted;
    let placed = spawn.placed(host);
    // A read that selects a foundation it cannot read is an incomplete
    // observation: it says nothing about who is placed here, so the running
    // children stay as they are, nothing starts on it, and the next complete
    // read reconciles. Any other failure (a changed workspace binding among
    // them) drains as a loss of authority.
    #[cfg(target_os = "linux")]
    let placed = placed.map_err(|error| {
        if incomplete_read(&error) {
            error
        } else {
            placement_fault(parent, children, error)
        }
    });
    let placed = placed?;
    #[cfg(feature = "embedded-drive")]
    residents.reconcile(&placed)?;
    if placed.here().next().is_some() {
        let authority = require_placement_write(spawn);
        #[cfg(target_os = "linux")]
        let authority = authority.map_err(|error| placement_fault(parent, children, error));
        authority?;
    }
    #[cfg(target_os = "linux")]
    let mut problems = {
        children.recover(parent, &provision.launch)?;
        children.reconcile(parent, &placed.here().collect::<Vec<_>>())
    };
    #[cfg(not(target_os = "linux"))]
    let mut problems = Vec::new();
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
        #[cfg(feature = "embedded-drive")]
        if let (Some(model), Some(spec)) = (&provision.model, placement.model_spec) {
            if model.spec() != spec {
                problems.push(format!("{} binds model {spec:x}, absent from this node", placement.name));
            } else if let Err(error) = residents.start(spawn, placement, model.clone(), host, provision.launcher.clone(), state.clone()) {
                problems.push(format!("{}: {error:#}", placement.name));
            }
            continue;
        }
        let occurrence_workdir = match placement.pending {
            Some(id) => spawn
                .occurrences(placement.zooid)?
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
        #[cfg(target_os = "linux")]
        let result = if placement.launch.provider.unwrap_or(provision.provider) == Provider::Local {
            spawn.realise(&request)
        } else {
            children.realise(parent, provision, host, placement, request)
        };
        #[cfg(not(target_os = "linux"))]
        let result = spawn.realise(&request);
        match result {
            Ok(Realised::Started(run)) => {
                // Before the start is reported, so the run's settlement
                // reads what its start wrote.
                if let Err(error) = keyed_upkeep(spawn) {
                    problems.push(format!("run {:x}: {error:#}", run.run));
                }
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
            Ok(Realised::Refused(_)) => {}
            Err(error) => problems.push(format!(
                "declaration {:x}: {error:#}",
                placement.declaration
            )),
        }
    }
    ensure!(problems.is_empty(), "{}", problems.join("\n"));
    Ok(())
}
