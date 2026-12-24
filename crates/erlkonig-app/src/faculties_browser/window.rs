//! Workspace choice and the shared Faculties viewer over native observations.
use GORBIE::widgets::{Column, TableBuilder};
use GORBIE::{prelude::CardCtx, state::StateId};
use erlkonig_core::{
    faculties_browser::{
        CollectionHandle, GrantedCollection, LocalWorkspace, PendingListing, ViewerInterest,
        ViewerNode, ViewerWorker, WorkspaceAccess,
    },
    node_store::ConfigView,
    runtime::Runtime,
    secret_entry::Id,
    workspace::Workspace,
};
use faculties::viewer::{self, Host, HostAction, Target};
use faculties::widgets::storage::WorkspaceObservation;
use faculties::widgets::{FilesViewer, GameWrite, KnowledgeViewer, SourceKey, WidgetContext};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};
use std::time::Duration;

#[derive(Clone, Default)]
struct Observation {
    generation: u64,
    ready: bool,
    choices: Vec<Workspace>, // transient choice labels/routes, never faculty rows
    access: BTreeMap<Id, WorkspaceAccess>,
    unavailable: usize,
    requested: Option<Workspace>,
    data: Option<Arc<WorkspaceObservation>>,
    file_status: Option<String>,
    error: Option<String>,
    invalidated: bool,
    replacement: Option<Workspace>,
    // The configuration the choices were read from; actions write against it.
    config: Option<Arc<ConfigView>>,
    available: Available,
    available_failed: bool,
    workspace_status: Option<String>,
}

/// How Activate publishes one Available row.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Activation {
    /// A role-less root: a project collection, activated as itself.
    Project(CollectionHandle),
    /// A legacy share: the unrouted roots the listing shows for its anchor.
    Share { anchor: Id, roots: BTreeSet<CollectionHandle> },
}

/// A workspace this device has been granted but does not use yet.
#[derive(Clone, Debug, PartialEq, Eq)]
struct AvailableWorkspace {
    name: String,
    access: &'static str,
    activation: Activation,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Available {
    rows: Vec<AvailableWorkspace>,
    /// Unrouted granted roots this window cannot activate (yet).
    skipped: usize,
}

enum WorkspaceAction {
    Create(String),
    Activate(AvailableWorkspace),
}

// Request generations identify transient UI intent, not pile identities.
enum Request {
    Observe {
        generation: u64,
        selected: Option<Workspace>,
    },
    File {
        generation: u64,
        selected: Workspace,
        files: Arc<WorkspaceObservation>,
        action: HostAction,
    },
    Changed { generation: u64, observation: u64 },
    Workspace {
        expected: Arc<ConfigView>,
        action: WorkspaceAction,
    },
    Stop,
}

/// This source cell owns selection, cancellation and immutable observations.
/// Runtime owns the worker's join; the window retains its completion receipt.
/// Each shared card owns its navigation state independently.
struct Source {
    selected: Option<Workspace>,
    notice: Option<String>,
    new_name: String,
    generation: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    output: Arc<Mutex<Observation>>,
    sender: mpsc::Sender<Request>,
    worker: Option<ViewerWorker>,
}
impl Source {
    fn new(runtime: &mut Runtime, context: &egui::Context, stop: Arc<AtomicBool>) -> Self {
        let output = Arc::new(Mutex::new(Observation::default()));
        let generation = Arc::new(AtomicU64::new(0));
        let (sender, receiver) = mpsc::channel();
        let shared = output.clone();
        let desired = generation.clone();
        let worker_stop = stop.clone();
        let notifications = sender.clone();
        let repaint = context.clone();
        let worker = runtime.spawn_faculties(stop.clone(), move |node| {
            work(node, worker_stop, desired, receiver, notifications, shared, repaint);
        });
        let worker = match worker {
            Ok(worker) => Some(worker),
            Err(_) => {
                output.lock().unwrap().error =
                    Some("Cannot start the local Faculties reader.".into());
                None
            }
        };
        Self {
            selected: None,
            notice: None,
            new_name: String::new(),
            generation,
            stop,
            output,
            sender,
            worker,
        }
    }
    fn snapshot(&self) -> Observation {
        self.output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    fn reconcile(&mut self, observed: &Observation) {
        if observed.generation != self.generation.load(Ordering::Acquire) { return; }
        if observed.invalidated {
            if let Some(next) = &observed.replacement {
                // The same opaque workspace now has a different binding. Keep
                // its selection, but cancel actions against the previous one.
                self.select(Some(next.clone()));
            }
            // A removed/unreadable choice stays selected and unavailable. Never
            // choose another workspace just because it occupies the old row.
            self.notice = observed.error.clone();
        } else {
            if observed.ready && observed.error.is_none() { self.notice = None; }
            if let (Some(selected), Some(current)) = (&self.selected, &observed.requested) {
                if selected.id == current.id && selected.anchor == current.anchor && selected.routes == current.routes {
                    self.selected = Some(current.clone()); // Label-only update keeps navigation.
                }
            }
        }
    }

    fn select(&mut self, workspace: Option<Workspace>) {
        self.selected = workspace.clone();
        self.notice = None;
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let mut output = self.output.lock().unwrap_or_else(|e| e.into_inner());
        // Clear immediately, and distinguish Refresh/A→B→A from the old A.
        *output = Observation {
            generation,
            ready: output.ready,
            choices: output.choices.clone(),
            unavailable: output.unavailable,
            requested: workspace.clone(),
            config: output.config.clone(),
            available: output.available.clone(),
            available_failed: output.available_failed,
            workspace_status: output.workspace_status.clone(),
            ..Default::default()
        };
        drop(output);
        if self
            .sender
            .send(Request::Observe {
                generation,
                selected: workspace,
            })
            .is_err()
        {
            let mut output = self.output.lock().unwrap_or_else(|e| e.into_inner());
            output.ready = true;
            output.error = Some(
                "The Faculties reader stopped. Close this window and choose View data again.".into(),
            );
        }
    }
}
impl Source {
    /// Queue a workspace write against the configuration the person saw.
    /// Nothing is shown as Active until an observation reads it back.
    fn act(&mut self, expected: Option<Arc<ConfigView>>, action: WorkspaceAction) {
        let status = |text: &str| {
            self.output.lock().unwrap_or_else(|e| e.into_inner()).workspace_status = Some(text.into());
        };
        let Some(expected) = expected else {
            return status("Workspaces are unavailable.");
        };
        status(match action {
            WorkspaceAction::Create(_) => "Creating workspace…",
            WorkspaceAction::Activate(_) => "Activating workspace…",
        });
        if self.sender.send(Request::Workspace { expected, action }).is_err() {
            status("The Faculties reader stopped. Close this window and choose View data again.");
        }
    }
}
impl Drop for Source {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.sender.send(Request::Stop);
        // Runtime owns the join handle and settles it before NodeStore closes.
    }
}

fn publish(output: &Mutex<Observation>, desired: &AtomicU64, result: Observation) {
    let mut output = output.lock().unwrap_or_else(|e| e.into_inner());
    if desired.load(Ordering::Acquire) == result.generation {
        // The last workspace action's answer outlives refreshes.
        let status = output.workspace_status.take();
        *output = result;
        output.workspace_status = status;
    }
}

fn observe(
    node: &ViewerNode,
    stop: &AtomicBool,
    desired: &AtomicU64,
    generation: u64,
    selected: Option<Workspace>,
    interest: &ViewerInterest,
    serial: u64,
) -> Observation {
    let mut result = Observation {
        generation, ready: true, requested: selected.clone(), ..Default::default()
    };
    let cancelled = || stop.load(Ordering::Acquire) || generation != desired.load(Ordering::Acquire);
    // Keep this baseline fixed, including across unrelated appends. Readers
    // add interests later while rendering. Advancing it on an idle comparison
    // would lose a blob that arrived before its first lazy read.
    let baseline = node.snapshot(cancelled).ok();
    let tracker = Arc::new(Mutex::new(Default::default()));
    let mut config_view = None;
    let read = (|| -> Result<(), String> {
        let config = node.config(cancelled).map_err(|_| "Workspaces are unavailable.".to_owned())?;
        config_view = Some(config.clone());
        for id in config.workspace_ids().map_err(|_| "Workspace choices are unavailable.".to_owned())? {
            match config.runtime_workspace(id) {
                Ok(Some(workspace)) => result.choices.push(workspace),
                _ => result.unavailable += 1,
            }
        }
        result.choices.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.id.cmp(&b.id)));
        if let Ok(access) = node.workspace_access(&result.choices, &tracker, cancelled) {
            result.access = access;
        }
        match node.granted_shares(&config, &tracker, cancelled) {
            Ok(shares) => result.available = available(&shares),
            Err(_) => result.available_failed = true,
        }
        result.config = Some(Arc::new(config.clone()));
        let Some(choice) = selected.as_ref() else { return Ok(()); };
        let current = config.runtime_workspace(choice.id).ok().flatten();
        let Some(current) = current else {
            result.invalidated = true;
            return Err("The selected workspace is unavailable.".into());
        };
        if current.anchor != choice.anchor || current.routes != choice.routes {
            result.invalidated = true;
            result.replacement = Some(current);
            return Err("Workspace binding changed; updating its views.".into());
        }
        result.requested = Some(current.clone());
        let choice = &current;
        let data = node.with_workspace(choice, cancelled, |pile, signer| {
            pollster::block_on(WorkspaceObservation::observe_tracked_as(pile, signer, &choice.routes, tracker.clone()))
                .map_err(|error| std::io::Error::other(error).into())
        }).map_err(|_| "These views are unavailable on this device. Waiting for local data.".to_owned())?;
        node.revalidate(choice, cancelled).map_err(|_| {
            result.invalidated = true;
            "Workspace changed; choose it again.".to_owned()
        })?;
        result.data = Some(Arc::new(data.with_presentation_revision(serial)));
        Ok(())
    })();
    if let Err(error) = read { result.error = Some(error); result.data = None; }
    if !cancelled() {
        if node.arm(interest, generation, serial, baseline, config_view, tracker, cancelled).is_err() && !cancelled() {
            result.error = Some("Live updates are unavailable. Close this window and choose View data again.".into());
        }
    }
    result
}

// Revalidate the selected workspace before opening a file or writing to Compass.
fn admit_viewer_action(
    stop: &AtomicBool,
    desired: &AtomicU64,
    generation: u64,
    revalidate: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let cancelled =
        || stop.load(Ordering::Acquire) || generation != desired.load(Ordering::Acquire);
    if cancelled() {
        return Err("The viewer request was cancelled.".into());
    }
    revalidate()?;
    if cancelled() {
        return Err("The viewer request was cancelled.".into());
    }
    Ok(())
}

/// Displayed names are presentation only; control characters are dropped.
fn display_name(name: Option<&str>, fallback: impl FnOnce() -> String) -> String {
    let name: String = name.unwrap_or_default().chars().filter(|c| !c.is_control()).take(160).collect();
    if name.trim().is_empty() { fallback() } else { name.trim().to_owned() }
}

fn short_handle(root: &CollectionHandle) -> String {
    let short: String = root.raw.iter().take(4).map(|byte| format!("{byte:02x}")).collect();
    format!("blake3:{short}")
}

/// Admitted access only; a root no READ admits is not offered.
fn admitted_access(roots: &[&GrantedCollection]) -> Option<&'static str> {
    let admitted: Vec<(bool, bool)> = roots.iter()
        .map(|root| if root.descriptor_resident { root.admitted().unwrap_or((false, false)) } else { (false, false) })
        .collect();
    if admitted.is_empty() || !admitted.iter().any(|(read, _)| *read) {
        None
    } else if admitted.iter().all(|(read, write)| *read && *write) {
        Some("Read and write")
    } else if admitted.iter().all(|(read, _)| *read) {
        Some("Read only")
    } else {
        Some("Partial")
    }
}

/// Classify by descriptor: a role-less root is a project collection, one
/// row each. Roots declaring a role are a legacy share, one row per anchor,
/// enrolled as the listing shows them. Unknown entries are skipped and
/// counted; routed roots are already Active.
fn available(listing: &PendingListing) -> Available {
    let mut out = Available::default();
    for share in &listing.shares {
        let unrouted: Vec<&GrantedCollection> =
            share.collections.iter().filter(|root| root.routed_in.is_empty()).collect();
        for root in unrouted.iter().filter(|root| root.role.is_none()) {
            match admitted_access(&[root]) {
                Some(access) => out.rows.push(AvailableWorkspace {
                    name: display_name(root.name.as_deref(), || short_handle(&root.root)),
                    access,
                    activation: Activation::Project(root.root),
                }),
                None => out.skipped += 1,
            }
        }
        let legacy: Vec<&GrantedCollection> = unrouted.iter().copied().filter(|root| root.role.is_some()).collect();
        if legacy.is_empty() {
            continue;
        }
        match (&share.local, admitted_access(&legacy)) {
            (LocalWorkspace::None, Some(access)) => out.rows.push(AvailableWorkspace {
                name: display_name(share.label.as_deref(), || format!("{:X}", share.anchor).chars().take(8).collect()),
                access,
                activation: Activation::Share {
                    anchor: share.anchor,
                    roots: unrouted.iter().map(|root| root.root).collect(),
                },
            }),
            _ => out.skipped += legacy.len(),
        }
    }
    out.skipped += listing.ungrouped.iter().filter(|root| root.routed_in.is_empty()).count();
    out.rows.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Runs on the worker only. The owner refuses a changed configuration.
fn workspace_action(
    node: &ViewerNode,
    expected: &ConfigView,
    action: &WorkspaceAction,
    cancelled: impl Fn() -> bool,
) -> String {
    match action {
        WorkspaceAction::Create(name) => {
            let name = name.trim();
            match node.create_project(expected, name, None, &cancelled) {
                Ok(_) => format!("Created {name}"),
                Err(error) => format!("Could not create {name}: {error:#}"),
            }
        }
        WorkspaceAction::Activate(row) => {
            let activated = match &row.activation {
                Activation::Project(root) => node.create_project(expected, &row.name, Some(*root), &cancelled),
                Activation::Share { anchor, roots } => node.enroll_share(expected, *anchor, roots, &row.name, &cancelled),
            };
            match activated {
                Ok(_) => format!("Activated {}", row.name),
                Err(error) => format!("Could not activate {}: {error:#}", row.name),
            }
        }
    }
}

fn work(
    node: ViewerNode,
    stop: Arc<AtomicBool>,
    desired: Arc<AtomicU64>,
    requests: mpsc::Receiver<Request>,
    notifications: mpsc::Sender<Request>,
    output: Arc<Mutex<Observation>>,
    repaint: egui::Context,
) {
    let interest = match node.watch(stop.clone(), move |generation, observation| {
        let _ = notifications.send(Request::Changed { generation, observation });
    }) {
        Ok(interest) => interest,
        Err(_) => {
            output.lock().unwrap_or_else(|e| e.into_inner()).error = Some("The local viewer is unavailable.".into());
            repaint.request_repaint();
            return;
        }
    };
    let mut serial = 0u64;
    // All storage observations and writes borrow the existing app owner.
    let mut initial = Some(Request::Observe {
        generation: 0,
        selected: None,
    });
    'work: loop {
        if stop.load(Ordering::Acquire) || node.is_stopping() {
            break;
        }
        let request = if let Some(initial) = initial.take() {
            initial
        } else {
            loop {
                if stop.load(Ordering::Acquire) || node.is_stopping() {
                    break 'work;
                }
                match requests.recv_timeout(Duration::from_millis(250)) {
                    Ok(request) => break request,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break 'work,
                    Err(mpsc::RecvTimeoutError::Timeout) => {} // Lifetime only; no idle storage polling.
                }
            }
        };
        let request = match request {
            Request::Changed { generation, observation } => {
                if generation != desired.load(Ordering::Acquire) || observation != serial { continue; }
                let selected = output.lock().unwrap_or_else(|e| e.into_inner()).requested.clone();
                Request::Observe { generation, selected }
            }
            request => request,
        };
        match request {
            Request::Stop => break,
            Request::Changed { .. } => unreachable!(),
            Request::Workspace { expected, action } => {
                let status = workspace_action(&node, &expected, &action, || stop.load(Ordering::Acquire));
                // Read the outcome back from config; nothing is inserted here.
                let (generation, selected) = {
                    let output = output.lock().unwrap_or_else(|e| e.into_inner());
                    (output.generation, output.requested.clone())
                };
                serial = serial.wrapping_add(1);
                let result = observe(&node, &stop, &desired, generation, selected, &interest, serial);
                if !stop.load(Ordering::Acquire) {
                    publish(&output, &desired, result);
                    output.lock().unwrap_or_else(|e| e.into_inner()).workspace_status = Some(status);
                }
            }
            Request::Observe {
                generation,
                selected,
            } => {
                if generation != desired.load(Ordering::Acquire) {
                    continue;
                }
                serial = serial.wrapping_add(1);
                let result = observe(&node, &stop, &desired, generation, selected, &interest, serial);
                if !stop.load(Ordering::Acquire) {
                    publish(&output, &desired, result);
                }
            }
            Request::File {
                generation,
                selected,
                files,
                action,
            } => {
                if generation != desired.load(Ordering::Acquire) {
                    continue;
                }
                // Resolve only against the immutable observation clicked by
                // the person, not the result of a later Refresh/selection.
                let sources = files.loaded_context();
                let mut binding_invalidated = false;
                let result = (|| {
                    let mut before_export = || {
                        admit_viewer_action(&stop, &desired, generation, || {
                            node.revalidate(&selected, || stop.load(Ordering::Acquire) || generation != desired.load(Ordering::Acquire))
                                .map_err(|e| {
                                    binding_invalidated = true;
                                    e.to_string()
                                })
                        })
                    };
                    let files_view = || {
                        sources
                            .dataset(SourceKey::Files)
                            .ok_or_else(|| "Files are unavailable in this workspace.".to_owned())
                    };
                    let write = match action {
                        HostAction::KnowledgeLink(selector) => {
                            KnowledgeViewer::open_file_with(files_view()?, &selector, &mut before_export)?;
                            return Ok(None);
                        }
                        HostAction::Entity(entity) => {
                            FilesViewer::open_entity_with(files_view()?, entity, &mut before_export)?;
                            return Ok(None);
                        }
                        HostAction::Prioritize { higher, lower } => GameWrite::Prioritize { higher, lower },
                        HostAction::MarkGoalUnclear { goal } => GameWrite::Unclear(goal),
                        HostAction::MarkGoalRecheck { goal } => GameWrite::Recheck(goal),
                    };
                    before_export()?;
                    let cancelled = || stop.load(Ordering::Acquire)
                        || node.is_stopping() || generation != desired.load(Ordering::Acquire);
                    node.with_workspace(&selected, cancelled, |pile, signer| {
                        use faculties::goals::operations;
                        let route = selected.routes.get(&faculties::schemas::compass::DEFAULT_SCOPE_ID)
                            .ok_or_else(|| std::io::Error::other("Goals are unavailable in this workspace."))?;
                        let before_commit = || {
                            if cancelled() {
                                return Err(std::io::Error::other("The Goals request was cancelled.").into());
                            }
                            Ok(())
                        };
                        match write {
                            GameWrite::Prioritize { higher, lower } => {
                                pollster::block_on(operations::prioritize_in(
                                    pile, signer, *route, higher, lower, before_commit,
                                ))?;
                                Ok(Some("Priority recorded."))
                            }
                            GameWrite::Unclear(goal) => {
                                pollster::block_on(operations::mark_unclear_in(
                                    pile, signer, *route, goal, None, before_commit,
                                ))?;
                                Ok(Some("Goal marked unclear."))
                            }
                            GameWrite::Recheck(goal) => {
                                pollster::block_on(operations::mark_recheck_in(
                                    pile, signer, *route, goal, None, before_commit,
                                ))?;
                                Ok(Some("Goal flagged for recheck."))
                            }
                        }
                    }).map_err(|e| format!("{e:#}"))
                })();
                let output_handle = output.clone();
                let mut output = output.lock().unwrap_or_else(|e| e.into_inner());
                if !stop.load(Ordering::Acquire)
                    && generation == desired.load(Ordering::Acquire)
                    && output.generation == generation
                {
                    let confirmation = result.as_ref().ok().copied().flatten();
                    output.file_status = Some(match result {
                        Ok(message) => message.unwrap_or("Sent to the system viewer.").into(),
                        Err(error) => error,
                    });
                    if binding_invalidated {
                        output.invalidated = true;
                        output.error = output.file_status.clone();
                        output.data = None;
                    }
                    if let Some(message) = confirmation {
                        // Refresh the visible Compass data after either kind of write.
                        drop(output);
                        serial = serial.wrapping_add(1);
                        let result = observe(&node, &stop, &desired, generation, Some(selected), &interest, serial);
                        if !stop.load(Ordering::Acquire) {
                            publish(&output_handle, &desired, result);
                            // The fresh observation starts without a status;
                            // keep the answer's confirmation on screen.
                            let mut output =
                                output_handle.lock().unwrap_or_else(|e| e.into_inner());
                            if output.generation == generation {
                                output.file_status = Some(message.into());
                            }
                        }
                    }
                }
            }
        }
        // Outside every owner borrow: the existing egui callback wakes winit.
        if !stop.load(Ordering::Acquire) { repaint.request_repaint(); }
    }
}

fn label(workspace: &Workspace, choices: &[Workspace]) -> String {
    let name: String = workspace
        .label
        .chars()
        .filter(|c| !c.is_control())
        .take(160)
        .collect();
    if choices
        .iter()
        .filter(|other| other.label == workspace.label)
        .count()
        > 1
    {
        format!(
            "{} · {}",
            name,
            format!("{:X}", workspace.id)
                .chars()
                .take(8)
                .collect::<String>()
        )
    } else {
        name
    }
}

#[derive(Clone, Copy)]
struct WorkspaceHost(StateId<Source>);

impl Host for WorkspaceHost {
    fn with_context(
        &self,
        ctx: &mut CardCtx<'_>,
        render: impl FnOnce(
            &mut CardCtx<'_>,
            WidgetContext<'_>,
            u64,
            &mut dyn FnMut(HostAction) -> Result<(), String>,
        ),
    ) {
        let (selected, observed, generation, sender, output) = {
            let source = self.0.read(ctx);
            (
                source.selected.clone(),
                source.snapshot(),
                source.generation.load(Ordering::Acquire),
                source.sender.clone(),
                source.output.clone(),
            )
        };
        let Some(selected) = selected else {
            return;
        };
        if observed.generation != generation || observed.requested.as_ref() != Some(&selected) {
            return;
        }
        let Some(data) = observed.data else {
            return;
        };
        let mut open = |action: HostAction| {
            let status = match action {
                HostAction::Prioritize { .. } => "Recording priority…",
                HostAction::MarkGoalUnclear { .. } => "Marking goal unclear…",
                HostAction::MarkGoalRecheck { .. } => "Flagging goal for recheck…",
                HostAction::KnowledgeLink(_) | HostAction::Entity(_) => {
                    if !data.loaded_context().contains(SourceKey::Files) {
                        return Err("Files are unavailable in this workspace.".into());
                    }
                    "Opening file…"
                }
            };
            output.lock().unwrap_or_else(|e| e.into_inner()).file_status = Some(status.into());
            sender
                .send(Request::File {
                    generation,
                    selected: selected.clone(),
                    files: data.clone(),
                    action,
                })
                .map_err(|_| "The viewer worker is unavailable.".to_owned())
        };
        render(ctx, data.loaded_context(), generation, &mut open);
    }
}

pub(crate) fn format_workspace_access(access: Option<&WorkspaceAccess>) -> String {
    let Some(access) = access else {
        return "—".to_owned();
    };
    if access.collections == 0 {
        return "0".to_owned();
    }
    if access.unknown > 0 {
        format!(
            "{} R / {} W · {} ?",
            access.readable, access.writable, access.unknown
        )
    } else {
        format!("{} R / {} W", access.readable, access.writable)
    }
}

/// One-click Lissajous workspace selector table: shows name, configured
/// collection count, and locally provable READ/WRITE/unknown access with no
/// dropdown and no nested vertical scroll trap.
pub(crate) fn workspace_picker_ui(
    ui: &mut egui::Ui,
    choices: &[Workspace],
    access: &BTreeMap<Id, WorkspaceAccess>,
    selected_id: Option<Id>,
) -> Option<Workspace> {
    let mut clicked = None;
    TableBuilder::new(ui)
        .id_salt("faculties-workspace-table")
        .striped(true)
        .vscroll(false)
        .sense(egui::Sense::click())
        .column(Column::remainder().at_least(180.0))
        .column(Column::auto().at_least(84.0))
        .column(Column::auto().at_least(140.0))
        .header(24.0, |mut header| {
            header.col(|ui| {
                ui.strong("Workspace");
            });
            header.col(|ui| {
                ui.strong("Collections");
            });
            header.col(|ui| {
                ui.strong("Access");
            });
        })
        .body(|mut body| {
            for workspace in choices {
                let is_selected = selected_id.is_some_and(|id| id == workspace.id);
                let name = label(workspace, choices);
                let count = workspace.routes.len().to_string();
                let access_text = format_workspace_access(access.get(&workspace.id));
                let mut row_clicked = false;
                body.row(26.0, |mut row| {
                    row.set_selected(is_selected);
                    let (_, r0) = row.col(|ui| {
                        let text = if is_selected {
                            egui::RichText::new(&name).strong()
                        } else {
                            egui::RichText::new(&name)
                        };
                        ui.add(egui::Label::new(text).selectable(false));
                    });
                    let (_, r1) = row.col(|ui| {
                        ui.add(egui::Label::new(&count).selectable(false));
                    });
                    let (_, r2) = row.col(|ui| {
                        ui.add(egui::Label::new(&access_text).selectable(false));
                    });
                    row_clicked = row.response().clicked()
                        || r0.clicked()
                        || r1.clicked()
                        || r2.clicked();
                });
                if row_clicked {
                    clicked = Some(workspace.clone());
                }
            }
        });
    clicked
}

/// Granted workspaces this device does not use yet, each with Activate.
fn available_ui(ui: &mut egui::Ui, available: &Available, failed: bool) -> Option<AvailableWorkspace> {
    ui.strong("Available");
    if failed {
        ui.label("Available workspaces could not be read.");
        return None;
    }
    let mut clicked = None;
    if available.rows.is_empty() {
        ui.label("No other workspaces are shared with this device.");
    } else {
        TableBuilder::new(ui)
            .id_salt("faculties-available-table")
            .striped(true)
            .vscroll(false)
            .column(Column::remainder().at_least(180.0))
            .column(Column::auto().at_least(120.0))
            .column(Column::auto().at_least(84.0))
            .body(|mut body| {
                for row in &available.rows {
                    body.row(26.0, |mut cells| {
                        cells.col(|ui| { ui.add(egui::Label::new(&row.name).selectable(false)); });
                        cells.col(|ui| { ui.add(egui::Label::new(row.access).selectable(false)); });
                        cells.col(|ui| {
                            if ui.button("Activate").clicked() { clicked = Some(row.clone()); }
                        });
                    });
                }
            });
    }
    if available.skipped > 0 {
        ui.label(format!("{} granted collection(s) cannot be activated here yet.", available.skipped));
    }
    clicked
}

/// A blank name never reaches the worker.
fn new_workspace_name(text: &str) -> Option<String> {
    Some(text.trim()).filter(|name| !name.is_empty()).map(str::to_owned)
}

fn new_workspace_ui(ui: &mut egui::Ui, text: &mut String) -> Option<String> {
    ui.strong("New workspace");
    let mut created = None;
    ui.horizontal(|ui| {
        ui.add(egui::TextEdit::singleline(text).hint_text("Name"));
        let name = new_workspace_name(text);
        if ui.add_enabled(name.is_some(), egui::Button::new("Create")).clicked() {
            created = name;
            text.clear();
        }
    });
    created
}

pub(super) fn notebook(
    runtime: &mut Runtime,
    context: &egui::Context,
    stop: Arc<AtomicBool>,
) -> (GORBIE::Notebook, Option<ViewerWorker>) {
    let source = Source::new(runtime, context, stop);
    let worker = source.worker.clone();
    let mut source = Some(source);
    let notebook = GORBIE::NotebookConfig::new("Erlkonig · Faculties").without_editor().embedded(context, move |nb| {
        let source = nb.state("workspace", || source.take().expect("source initialized once"), move |ctx, source| {
            let observed = source.snapshot();
            source.reconcile(&observed);
            ctx.heading("Workspace");
            ctx.set_default_section_open(false);
            if observed.ready { ctx.strong("Active on this device"); }
            if !observed.ready {
                ctx.label("Loading workspaces…");
            } else if observed.choices.is_empty() && observed.error.is_none() {
                ctx.label("No workspaces are active on this device yet.");
            } else if !observed.choices.is_empty() {
                let selected_id = source.selected.as_ref().map(|workspace| workspace.id);
                if let Some(workspace) = workspace_picker_ui(
                    ctx,
                    &observed.choices,
                    &observed.access,
                    selected_id,
                ) {
                    if source.selected.as_ref() != Some(&workspace) {
                        source.select(Some(workspace));
                    }
                }
            }
            if let Some(notice) = &source.notice { ctx.label(egui::RichText::new(notice).color(egui::Color32::LIGHT_RED)); }
            if observed.unavailable > 0 { ctx.label(format!("{} workspace revision(s) are unavailable.", observed.unavailable)); }
            if observed.ready {
                let failed = observed.available_failed || observed.config.is_none();
                if let Some(row) = available_ui(ctx, &observed.available, failed) {
                    source.act(observed.config.clone(), WorkspaceAction::Activate(row));
                }
                if let Some(name) = new_workspace_ui(ctx, &mut source.new_name) {
                    source.act(observed.config.clone(), WorkspaceAction::Create(name));
                }
                if let Some(status) = source.snapshot().workspace_status { ctx.label(status); }
            }
            if let Some(error) = &observed.error { ctx.label(egui::RichText::new(error).color(egui::Color32::LIGHT_RED)); }
            if let Some(data) = &observed.data {
                let unavailable: Vec<_> = data.unavailable_labels().collect();
                if !unavailable.is_empty() {
                    ctx.label(format!("Unavailable in this workspace: {}.", unavailable.join(", ")));
                }
                if !SourceKey::ALL.into_iter().any(|key| data.loaded_context().contains(key)) {
                    ctx.label("No views are available in this workspace.");
                }
            } else if source.selected.is_some() && observed.error.is_none() {
                ctx.label("Loading views…");
            }
            if let Some(status) = &observed.file_status { ctx.label(status); }
        });
        viewer::compose_hosted(nb, Target::Dashboard, WorkspaceHost(source));
    });
    (notebook, worker)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn source() -> (Source, mpsc::Receiver<Request>) {
        let (sender, receiver) = mpsc::channel();
        (
            Source {
                selected: None,
                notice: None,
                new_name: String::new(),
                generation: Arc::new(AtomicU64::new(0)),
                stop: Arc::new(AtomicBool::new(false)),
                output: Arc::new(Mutex::new(Observation::default())),
                sender,
                worker: None,
            },
            receiver,
        )
    }
    #[test]
    fn automatic_refresh_and_label_changes_preserve_selection_generation() {
        let (mut source, _requests) = source();
        let mut selected = Workspace::new("Before");
        source.select(Some(selected.clone()));
        let generation = source.generation.load(Ordering::Acquire);
        selected.label = "After".into();
        let observed = Observation { generation, ready: true, requested: Some(selected.clone()),
            choices: vec![selected.clone(), Workspace::new("New choice")], ..Default::default() };
        publish(&source.output, &source.generation, observed.clone());
        source.reconcile(&observed);
        assert_eq!(source.selected, Some(selected));
        assert_eq!(source.generation.load(Ordering::Acquire), generation);
        assert_eq!(source.snapshot().choices.len(), 2);
    }

    #[test]
    fn automatic_recovery_clears_availability_notice_without_erasing_action_status() {
        let (mut source, _requests) = source();
        let selected = Workspace::new("Selected");
        source.select(Some(selected.clone()));
        let generation = source.generation.load(Ordering::Acquire);
        source.reconcile(&Observation { generation, ready: true, invalidated: true,
            error: Some("Unavailable".into()), ..Default::default() });
        assert_eq!(source.notice.as_deref(), Some("Unavailable"));
        let recovered = Observation { generation, ready: true, requested: Some(selected),
            file_status: Some("Priority recorded.".into()), ..Default::default() };
        publish(&source.output, &source.generation, recovered.clone());
        source.reconcile(&recovered);
        assert!(source.notice.is_none());
        assert_eq!(source.snapshot().file_status.as_deref(), Some("Priority recorded."));
        assert_eq!(source.generation.load(Ordering::Acquire), generation);
    }

    #[test]
    fn removed_choice_does_not_fall_back_and_changed_binding_cancels_old_actions() {
        let (mut source, _requests) = source();
        let selected = Workspace::new("Selected");
        source.select(Some(selected.clone()));
        let generation = source.generation.load(Ordering::Acquire);
        let mut observed = Observation { generation, ready: true, requested: Some(selected.clone()),
            choices: vec![Workspace::new("Other")], invalidated: true,
            error: Some("Unavailable".into()), ..Default::default() };
        source.reconcile(&observed);
        assert_eq!(source.selected, Some(selected.clone()));
        assert_eq!(source.generation.load(Ordering::Acquire), generation);
        let mut replacement = selected.clone();
        replacement.anchor = Workspace::new("Different binding").anchor;
        observed.replacement = Some(replacement.clone());
        source.reconcile(&observed);
        assert_eq!(source.selected, Some(replacement));
        assert_eq!(source.generation.load(Ordering::Acquire), generation + 1);
        source.reconcile(&observed); // Stale replacement cannot apply twice.
        assert_eq!(source.generation.load(Ordering::Acquire), generation + 1);
    }

    #[test]
    fn stale_file_action_never_revalidates_or_crosses_the_export_gate() {
        let stop = AtomicBool::new(false);
        let desired = AtomicU64::new(3);
        assert!(admit_viewer_action(&stop, &desired, 1, || panic!("stale action")).is_err());
        stop.store(true, Ordering::Release);
        assert!(admit_viewer_action(&stop, &desired, 3, || panic!("stopped action")).is_err());
    }

    #[test]
    fn selection_or_stop_during_revalidation_cancels_export() {
        let stop = AtomicBool::new(false);
        let desired = AtomicU64::new(1);
        assert!(
            admit_viewer_action(&stop, &desired, 1, || {
                desired.store(2, Ordering::Release);
                Ok(())
            })
            .is_err()
        );
        assert!(
            admit_viewer_action(&stop, &desired, 2, || {
                stop.store(true, Ordering::Release);
                Ok(())
            })
            .is_err()
        );
    }

    #[test]
    fn duplicate_labels_have_distinct_choice_text() {
        let first = Workspace::new("Design");
        let second = Workspace::new("Design");
        let choices = vec![first.clone(), second.clone()];
        assert_ne!(label(&first, &choices), label(&second, &choices));
    }
    #[test]
    fn old_completion_is_rejected_after_same_selection_refresh_and_return() {
        let (mut source, _requests) = source();
        let a = Workspace::new("A");
        let b = Workspace::new("B");
        source.select(Some(a.clone()));
        let old = Observation {
            generation: source.generation.load(Ordering::Acquire),
            requested: Some(a.clone()),
            error: Some("old completion".into()),
            ..Default::default()
        };
        source.select(Some(a.clone())); // Refresh, same exact binding.
        publish(&source.output, &source.generation, old.clone());
        assert!(source.snapshot().error.is_none());
        source.select(Some(b));
        source.select(Some(a)); // A → B → A.
        publish(&source.output, &source.generation, old);
        assert!(source.snapshot().error.is_none());
        let current = source.generation.load(Ordering::Acquire);
        publish(
            &source.output,
            &source.generation,
            Observation {
                generation: current,
                error: Some("new completion".into()),
                ..Default::default()
            },
        );
        assert_eq!(source.snapshot().error.as_deref(), Some("new completion"));
    }
    #[test]
    fn stopped_worker_is_visible_instead_of_loading_forever() {
        let (mut source, requests) = source();
        drop(requests);
        source.select(Some(Workspace::new("Design")));
        assert!(
            source
                .snapshot()
                .error
                .as_deref()
                .unwrap()
                .contains("reader stopped")
        );
        assert!(source.snapshot().data.is_none());
    }

    #[test]
    fn workspace_picker_table_selects_in_one_click_without_refresh_button() {
        let ctx = egui::Context::default();
        ctx.set_fonts(GORBIE::themes::industrial_fonts());
        ctx.set_style_of(egui::Theme::Light, GORBIE::themes::industrial_light());

        let ws_a = Workspace::new("Personal");
        let ws_b = Workspace::new("DESIGN WORKS");
        let choices = vec![ws_a.clone(), ws_b.clone()];
        let mut access = BTreeMap::new();
        access.insert(
            ws_a.id,
            WorkspaceAccess {
                collections: 38,
                readable: 38,
                writable: 38,
                unknown: 0,
            },
        );
        access.insert(
            ws_b.id,
            WorkspaceAccess {
                collections: 38,
                readable: 37,
                writable: 37,
                unknown: 1,
            },
        );

        let find_text_pos = |shapes: &[egui::epaint::ClippedShape], needle: &str| -> Option<egui::Pos2> {
            fn walk(shape: &egui::Shape, needle: &str) -> Option<egui::Pos2> {
                match shape {
                    egui::Shape::Text(t) if t.galley.text() == needle => {
                        Some(t.pos + t.galley.size() * 0.5)
                    }
                    egui::Shape::Vec(children) => children.iter().find_map(|c| walk(c, needle)),
                    _ => None,
                }
            }
            shapes.iter().find_map(|cs| walk(&cs.shape, needle))
        };

        let run = |events: Vec<egui::Event>| {
            let mut raw = egui::RawInput::default();
            raw.screen_rect = Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(720.0, 320.0),
            ));
            raw.events = events;
            let mut picked = None;
            let output = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    picked = workspace_picker_ui(ui, &choices, &access, Some(ws_a.id));
                });
            });
            (picked, output)
        };

        let (picked0, out0) = run(vec![]);
        assert!(picked0.is_none());
        assert!(find_text_pos(&out0.shapes, "Refresh").is_none());
        assert!(find_text_pos(&out0.shapes, "38 R / 38 W").is_some());
        assert!(find_text_pos(&out0.shapes, "37 R / 37 W · 1 ?").is_some());
        let target = find_text_pos(&out0.shapes, "DESIGN WORKS").expect("row rendered");

        // Single click directly selects DESIGN WORKS (no dropdown step).
        let _ = run(vec![
            egui::Event::PointerMoved(target),
            egui::Event::PointerButton {
                pos: target,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        let (picked1, _) = run(vec![
            egui::Event::PointerMoved(target),
            egui::Event::PointerButton {
                pos: target,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        assert_eq!(picked1.map(|w| w.id), Some(ws_b.id));
    }

    fn scratch_node() -> (tempfile::TempDir, ViewerNode) {
        let dir = tempfile::tempdir().unwrap();
        let bootstrap = erlkonig_core::config::Bootstrap::new(dir.path());
        let signer = erlkonig_core::init::prepare(&bootstrap).unwrap();
        let node = erlkonig_core::node_store::NodeStore::open(&bootstrap.pile, signer).unwrap();
        (dir, ViewerNode::scratch(node))
    }

    fn observed(node: &ViewerNode) -> Observation {
        let stop = Arc::new(AtomicBool::new(false));
        let interest = node.watch(stop.clone(), |_, _| {}).unwrap();
        observe(node, &stop, &AtomicU64::new(0), 0, None, &interest, 1)
    }

    fn named<'a>(observed: &'a Observation, label: &str) -> Vec<&'a Workspace> {
        observed.choices.iter().filter(|workspace| workspace.label == label).collect()
    }

    #[test]
    fn create_queues_without_showing_and_appears_in_the_next_observation() {
        let (_dir, node) = scratch_node();
        let before = observed(&node);
        assert!(before.error.is_none() && before.config.is_some());
        assert!(!before.available_failed);
        assert_eq!(before.available, Available::default(), "a scratch node has no grants");
        let (mut source, requests) = source();
        publish(&source.output, &source.generation, before.clone());
        source.act(before.config.clone(), WorkspaceAction::Create("Fresh".into()));
        assert_eq!(source.snapshot().choices, before.choices, "no optimistic Active row");
        assert_eq!(source.snapshot().workspace_status.as_deref(), Some("Creating workspace…"));
        let Ok(Request::Workspace { expected, action }) = requests.try_recv() else { panic!("worker request") };
        assert_eq!(workspace_action(&node, &expected, &action, || false), "Created Fresh");
        assert!(named(&source.snapshot(), "Fresh").is_empty(), "only an observation shows it");
        let after = observed(&node);
        assert_eq!(named(&after, "Fresh").len(), 1);
        assert_eq!(after.choices.len(), before.choices.len() + 1);
    }

    #[test]
    fn worker_reads_a_created_workspace_back_and_keeps_the_status() {
        let (_dir, node) = scratch_node();
        let (sender, receiver) = mpsc::channel();
        let output = Arc::new(Mutex::new(Observation::default()));
        let generation = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let (output, generation, stop, sender) = (output.clone(), generation.clone(), stop.clone(), sender.clone());
            std::thread::spawn(move || work(node, stop, generation, receiver, sender, output, egui::Context::default()))
        };
        let mut source = Source { selected: None, notice: None, new_name: String::new(), generation,
            stop: stop.clone(), output, sender, worker: None };
        let wait = |source: &Source, done: &dyn Fn(&Observation) -> bool| {
            let until = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                let observed = source.snapshot();
                if done(&observed) { return observed; }
                assert!(std::time::Instant::now() < until, "worker timed out");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let before = wait(&source, &|observed| observed.ready && observed.config.is_some());
        source.act(before.config.clone(), WorkspaceAction::Create("  Garden  ".into()));
        let after = wait(&source, &|observed| observed.workspace_status.as_deref() == Some("Created Garden"));
        assert_eq!(named(&after, "Garden").len(), 1);
        // The configuration the person saw is now stale: a second click refuses.
        source.act(before.config.clone(), WorkspaceAction::Create("Garden".into()));
        let refused = wait(&source, &|observed| observed.workspace_status.as_deref()
            .is_some_and(|status| status.starts_with("Could not create")));
        assert!(refused.workspace_status.as_deref().unwrap().contains("Workspaces changed"));
        assert_eq!(named(&refused, "Garden").len(), 1);
        drop(source);
        worker.join().unwrap();
    }

    #[test]
    fn changed_configuration_refuses_create_and_activate() {
        let (_dir, node) = scratch_node();
        let seen = observed(&node).config.unwrap();
        assert_eq!(workspace_action(&node, &seen, &WorkspaceAction::Create("First".into()), || false), "Created First");
        let refused = workspace_action(&node, &seen, &WorkspaceAction::Create("Second".into()), || false);
        assert!(refused.contains("Workspaces changed since this list was shown"), "{refused}");
        let now = observed(&node);
        assert!(named(&now, "Second").is_empty());
        // Activate an admitted root (here this node's own) as a project.
        let root = *named(&now, "First")[0].routes.values().next().unwrap();
        let row = AvailableWorkspace { name: "Again".into(), access: "Read and write",
            activation: Activation::Project(root) };
        let stale = workspace_action(&node, &seen, &WorkspaceAction::Activate(row.clone()), || false);
        assert!(stale.starts_with("Could not activate Again: Workspaces changed"), "{stale}");
        assert!(named(&observed(&node), "Again").is_empty());
        let fresh = now.config.unwrap();
        assert_eq!(workspace_action(&node, &fresh, &WorkspaceAction::Activate(row), || false), "Activated Again");
        let after = observed(&node);
        let again = named(&after, "Again");
        assert_eq!(again.len(), 1);
        assert!(again[0].routes.values().all(|route| *route == root));
    }

    use erlkonig_core::faculties_browser::{ActionAdmission, LocalRoute, PendingShare};

    fn granted(byte: u8, name: Option<&str>, role: Option<Id>, admitted: Option<(bool, bool)>) -> GrantedCollection {
        GrantedCollection { root: CollectionHandle::new([byte; 32]), descriptor_resident: true,
            name: name.map(str::to_owned), name_blob: None, reason: None, anchor: None, role,
            issuers: Default::default(), claimed_read: true, claimed_write: true, claimed_delegate: false,
            definitions_pending: 0,
            admission: admitted.map(|(read, write)| (ActionAdmission::verdict(read), ActionAdmission::verdict(write))),
            routed_in: Vec::new() }
    }

    fn routed(mut row: GrantedCollection) -> GrantedCollection {
        let elsewhere = Workspace::new("elsewhere");
        row.routed_in.push(LocalRoute { workspace: elsewhere.id, anchor: elsewhere.anchor });
        row
    }

    fn share(label: Option<&str>, local: LocalWorkspace, collections: Vec<GrantedCollection>) -> PendingShare {
        PendingShare { anchor: Workspace::new("anchor").anchor, label: label.map(str::to_owned), local, collections }
    }

    #[test]
    fn available_rows_classify_by_descriptor_role_and_skip_what_cannot_activate() {
        let role = Workspace::new("role").anchor;
        let other_role = Workspace::new("other role").anchor;
        let routed_elsewhere = routed(granted(4, Some("Bundle · files"), Some(other_role), Some((true, true))));
        let mut pending = granted(9, None, None, None);
        pending.descriptor_resident = false;
        let routed_project = routed(granted(10, Some("Already active"), None, Some((true, true))));
        let listing = PendingListing {
            shares: vec![
                // A fresh project descriptor: an anchor and no role.
                share(None, LocalWorkspace::None, vec![granted(1, Some("Garden"), None, Some((true, false)))]),
                // A single legacy root that declares a role is legacy, not a project.
                share(Some("Lonely"), LocalWorkspace::None, vec![granted(2, Some("Lonely · compass"), Some(role), Some((true, true)))]),
                // A legacy bundle: one row; enroll the unrouted roots it shows.
                share(Some("Bundle"), LocalWorkspace::None, vec![
                    granted(3, Some("Bundle · compass"), Some(role), Some((true, true))),
                    routed_elsewhere,
                    granted(5, Some("Bundle · notes"), Some(other_role), Some((false, false))),
                ]),
                // Role-less root without a resident name: its own explicit row.
                share(None, LocalWorkspace::None, vec![granted(6, None, None, Some((true, true)))]),
                // Not admitted, admission unknown, and a changed local workspace.
                share(None, LocalWorkspace::None, vec![granted(7, Some("Claimed"), None, Some((false, false)))]),
                share(None, LocalWorkspace::None, vec![granted(8, Some("Unknown"), None, None)]),
                share(Some("Changed"), LocalWorkspace::ChangedOrWithdrawn, vec![granted(11, Some("Changed · compass"), Some(role), Some((true, true)))]),
                share(None, LocalWorkspace::None, vec![routed_project]),
            ],
            ungrouped: vec![pending],
            skipped: 0,
        };
        let shown = available(&listing);
        let rows: Vec<(&str, &str)> = shown.rows.iter().map(|row| (row.name.as_str(), row.access)).collect();
        assert_eq!(rows, vec![("Bundle", "Partial"), ("Garden", "Read only"), ("Lonely", "Read and write"),
            ("blake3:06060606", "Read and write")]);
        let activation = |name: &str| shown.rows.iter().find(|row| row.name == name).unwrap().activation.clone();
        assert_eq!(activation("Garden"), Activation::Project(CollectionHandle::new([1; 32])));
        assert_eq!(activation("Lonely"), Activation::Share { anchor: listing.shares[1].anchor,
            roots: BTreeSet::from([CollectionHandle::new([2; 32])]) });
        assert_eq!(activation("Bundle"), Activation::Share { anchor: listing.shares[2].anchor,
            roots: BTreeSet::from([CollectionHandle::new([3; 32]), CollectionHandle::new([5; 32])]) });
        // Claimed-only, unknown admission, changed local workspace, descriptor pending.
        assert_eq!(shown.skipped, 4);

        // Once a local workspace routes Garden, it is Active and no longer Available.
        let mut activated = listing.clone();
        activated.shares[0].collections[0] = routed(activated.shares[0].collections[0].clone());
        let after = available(&activated);
        assert!(after.rows.iter().all(|row| row.name != "Garden"));
        assert_eq!(after.rows.len(), 3);
        assert_eq!(after.skipped, 4);
    }

    #[test]
    fn create_needs_a_name() {
        assert_eq!(new_workspace_name("  "), None);
        assert_eq!(new_workspace_name(" Garden "), Some("Garden".into()));
    }
}
