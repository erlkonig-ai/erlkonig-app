//! Workspace choice and the shared Faculties viewer over native observations.
use GORBIE::widgets::{Column, TableBuilder};
use GORBIE::{prelude::CardCtx, state::StateId};
use erlkonig_core::{
    faculties_browser::{
        CollectionHandle, FilesView, GrantedCollection, LocalWorkspace, PendingListing, ViewerInterest,
        ViewerNode, ViewerWorker, WorkspaceAccess,
    },
    runtime::Runtime,
    secret_entry::Id,
    workspace::Workspace,
};
use faculties::viewer::{self, Host, HostAction, Target};
use faculties::widgets::storage::{WidgetReader, WorkspaceObservation};
use faculties::widgets::{SourceKey, WidgetContext};
use std::collections::BTreeMap;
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
    files_view: Option<Arc<FilesView>>,
    files_view_unavailable: bool,
    file_status: Option<String>,
    error: Option<String>,
    invalidated: bool,
    replacement: Option<Workspace>,
    available: Option<Available>,
}

/// A workspace this device has been granted but does not use yet.
#[derive(Clone, Debug, PartialEq, Eq)]
struct AvailableWorkspace {
    name: String,
    access: &'static str,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Available {
    rows: Vec<AvailableWorkspace>,
    /// Unrouted granted roots without a displayable workspace.
    skipped: usize,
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
    Stop,
}

/// This source cell owns selection, cancellation and immutable observations.
/// Runtime owns the worker's join; the window retains its completion receipt.
/// Each shared card owns its navigation state independently.
struct Source {
    selected: Option<Workspace>,
    notice: Option<String>,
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

    fn current(&self, observed: &Observation) -> bool {
        self.selected.is_some()
            && observed.requested == self.selected
            && observed.generation == self.generation.load(Ordering::Acquire)
    }

    // Keep the exact observation that supplied the clicked row. A subsequent
    // refresh may already have published a different root at the same path.
    fn open(&self, observed: &Observation, action: HostAction) -> Result<(), String> {
        if !self.current(observed) {
            return Err("Workspace selection changed.".into());
        }
        let Some((selected, files)) = observed.requested.as_ref().zip(observed.data.as_ref()) else {
            return Err("No workspace data is available.".into());
        };
        if !files.loaded_context().contains(SourceKey::Files) {
            return Err("Files are unavailable in this workspace.".into());
        }
        self.output.lock().unwrap_or_else(|e| e.into_inner()).file_status = Some("Opening file…".into());
        self.sender
            .send(Request::File {
                generation: observed.generation,
                selected: selected.clone(),
                files: files.clone(),
                action,
            })
            .map_err(|_| "The viewer worker is unavailable.".to_owned())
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
            access: output.access.clone(),
            available: output.available.clone(),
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
        *output = result;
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
        result.available = node.granted_shares(&config, &tracker, cancelled)
            .ok().map(|shares| available(&shares));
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
        // The guest runs on this worker, outside the node borrow. Its rows
        // and any subsequent Open share the same immutable Files observation.
        let files_view = if let Some(files) = data.loaded_context().dataset(SourceKey::Files)
            && let WidgetReader::Resident(reader) = files.reader
        {
            let snapshot = reader.clone().into_inner();
            match node.files_view(choice, files.facts, &snapshot, &reader.tracker(), cancelled) {
                Ok(view) => view.map(Arc::new),
                Err(_) => {
                    result.files_view_unavailable = true;
                    None
                }
            }
        } else {
            None
        };
        node.revalidate(choice, cancelled).map_err(|_| {
            result.invalidated = true;
            "Workspace changed; choose it again.".to_owned()
        })?;
        result.data = Some(Arc::new(data.with_presentation_revision(serial)));
        result.files_view = files_view;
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

// Revalidate the selected workspace before exporting a file.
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
/// excluding routed roots already shown under Active.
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
            }),
            _ => out.skipped += legacy.len(),
        }
    }
    out.skipped += listing.ungrouped.iter().filter(|root| root.routed_in.is_empty()).count();
    out.rows.sort_by(|a, b| a.name.cmp(&b.name));
    out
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
    // All storage observations borrow the existing app owner.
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
                let result = action.open_with(sources, || {
                    admit_viewer_action(&stop, &desired, generation, || {
                        node.revalidate(&selected, || stop.load(Ordering::Acquire) || generation != desired.load(Ordering::Acquire))
                            .map_err(|e| {
                                binding_invalidated = true;
                                e.to_string()
                            })
                    })
                });
                let mut output = output.lock().unwrap_or_else(|e| e.into_inner());
                if !stop.load(Ordering::Acquire)
                    && generation == desired.load(Ordering::Acquire)
                    && output.generation == generation
                {
                    output.file_status = Some(match result {
                        Ok(()) => "Sent to the system viewer.".into(),
                        Err(error) => error,
                    });
                    if binding_invalidated {
                        output.invalidated = true;
                        output.error = output.file_status.clone();
                        output.data = None;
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
        let source = self.0.read(ctx);
        let observed = source.snapshot();
        if !source.current(&observed) {
            return;
        }
        let Some(data) = &observed.data else {
            return;
        };
        render(ctx, data.loaded_context(), observed.generation, &mut |action| source.open(&observed, action));
    }
}

/// Rows come from the selected reader. Only the host creates buttons and
/// chooses the action. A rollback to the same revision has a new selection ID.
fn files_view_ui(ui: &mut egui::Ui, generation: u64, view: &FilesView) -> Option<HostAction> {
    let mut action = None;
    ui.push_id(("files_imports", generation, view.selection_id, view.revision_id), |ui| {
        ui.heading("Recent file imports");
        ui.small("Up to 20 shown. Browse Files for the full import history.");
        if view.rows.is_empty() {
            ui.label("The selected view returned no imports.");
        }
        for (index, row) in view.rows.iter().enumerate() {
            ui.push_id((row.import, row.root, index), |ui| {
                ui.horizontal(|ui| {
                    if ui.button("OPEN ↗").clicked() {
                        action = Some(HostAction::Entity(row.root));
                    }
                    ui.add(egui::Label::new(&row.label).truncate())
                        .on_hover_text(format!("{}\nImport {:X}\nRoot {:X}", row.label, row.import, row.root));
                });
            });
        }
    });
    action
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

/// Granted workspaces this device does not use yet.
fn available_ui(ui: &mut egui::Ui, available: Option<&Available>) {
    ui.strong("Available");
    let Some(available) = available else {
        ui.label("Available workspaces could not be read.");
        return;
    };
    if available.rows.is_empty() {
        ui.label("No other workspaces are shared with this device.");
    } else {
        TableBuilder::new(ui)
            .id_salt("faculties-available-table")
            .striped(true)
            .vscroll(false)
            .column(Column::remainder().at_least(180.0))
            .column(Column::auto().at_least(120.0))
            .body(|mut body| {
                for row in &available.rows {
                    body.row(26.0, |mut cells| {
                        cells.col(|ui| { ui.add(egui::Label::new(&row.name).selectable(false)); });
                        cells.col(|ui| { ui.add(egui::Label::new(row.access).selectable(false)); });
                    });
                }
            });
    }
    if available.skipped > 0 {
        ui.label(format!("{} granted collection(s) could not be listed.", available.skipped));
    }
}

/// Only a choice from the active table can change local selection.
fn workspace_choices(ui: &mut egui::Ui, observed: &Observation, selected: Option<Id>) -> Option<Workspace> {
    if !observed.ready {
        ui.label("Loading workspaces…");
        return None;
    }
    ui.strong("Active on this device");
    let choice = if observed.choices.is_empty() {
        if observed.error.is_none() {
            ui.label("No workspaces are active on this device yet.");
        }
        None
    } else {
        workspace_picker_ui(ui, &observed.choices, &observed.access, selected)
    };
    if observed.unavailable > 0 {
        ui.label(format!("{} workspace revision(s) are unavailable.", observed.unavailable));
    }
    available_ui(ui, observed.available.as_ref());
    choice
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
            let selected = source.selected.as_ref().map(|workspace| workspace.id);
            if let Some(workspace) = workspace_choices(ctx, &observed, selected) {
                if source.selected.as_ref() != Some(&workspace) {
                    source.select(Some(workspace));
                }
            }
            if let Some(notice) = &source.notice { ctx.label(egui::RichText::new(notice).color(egui::Color32::LIGHT_RED)); }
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
            if source.current(&observed) && let Some(data) = &observed.data {
                if observed.files_view_unavailable {
                    ctx.label("The selected import view is unavailable. You can still browse Files.");
                }
                if let Some(view) = &observed.files_view {
                    for note in data.loaded_context().notes(SourceKey::Files) {
                        ctx.ui_mut().small(format!("Showing what is here: {note}"));
                    }
                    if let Some(action) = files_view_ui(ctx.ui_mut(), observed.generation, view)
                        && let Err(error) = source.open(&observed, action)
                    {
                        ctx.label(error);
                    }
                }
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
            file_status: Some("Sent to the system viewer.".into()), ..Default::default() };
        publish(&source.output, &source.generation, recovered.clone());
        source.reconcile(&recovered);
        assert!(source.notice.is_none());
        assert_eq!(source.snapshot().file_status.as_deref(), Some("Sent to the system viewer."));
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

    fn find_text_pos(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<egui::Pos2> {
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
    }

    #[test]
    fn held_open_stays_with_the_displayed_import_and_selection() {
        use erlkonig_core::faculties_browser::FilesViewRow;
        let ctx = egui::Context::default();
        let id = || Workspace::new("fixture").id;
        let (selection, revision, import, root) = (id(), id(), id(), id());
        let view = |selection_id, revision_id, import, root| FilesView {
            selection_id,
            revision_id,
            rows: vec![FilesViewRow { import, root, label: "invoice.txt".into() }],
        };
        let first = view(selection, revision, import, root);
        let other = view(id(), id(), import, root);
        let rollback = view(id(), revision, import, root);
        let frame = |generation, shown: &FilesView, events| {
            let mut action = None;
            let output = ctx.run_ui(egui::RawInput { events, ..Default::default() }, |ui| {
                action = files_view_ui(ui, generation, shown);
            });
            let button = find_text_pos(&output.shapes, "OPEN ↗").expect("visible OPEN");
            (button, action)
        };
        let press = |next_generation, next: &FilesView, intermediate: Option<&FilesView>| {
            let (pos, _) = frame(1, &first, vec![]);
            let pointer = |pressed| vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default(),
                },
            ];
            assert!(frame(1, &first, pointer(true)).1.is_none());
            if let Some(between) = intermediate {
                assert!(frame(1, between, vec![]).1.is_none());
            }
            // Same label and screen position, even when the action has changed.
            assert_eq!(frame(next_generation, next, vec![]).0, pos);
            frame(next_generation, next, pointer(false)).1
        };
        assert_eq!(press(1, &first, None), Some(HostAction::Entity(root)));
        assert_eq!(press(1, &view(selection, revision, import, root), None), Some(HostAction::Entity(root)));
        assert_eq!(press(1, &view(selection, revision, import, id()), None), None);
        assert_eq!(press(1, &view(selection, revision, id(), root), None), None);
        assert_eq!(press(2, &first, None), None);
        assert_eq!(press(1, &other, None), None);
        assert_eq!(press(1, &rollback, Some(&other)), None);
        // A fast replacement and rollback can occur entirely between paints.
        assert_eq!(press(1, &rollback, None), None);
        assert_eq!(press(1, &first, None), Some(HostAction::Entity(root)));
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

        let observed = Observation {
            ready: true,
            choices,
            access,
            available: Some(Available {
                rows: vec![AvailableWorkspace { name: "Shared".into(), access: "Read only" }],
                skipped: 0,
            }),
            ..Default::default()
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
                    picked = workspace_choices(ui, &observed, Some(ws_a.id));
                });
            });
            (picked, output)
        };

        let (picked0, out0) = run(vec![]);
        assert!(picked0.is_none());
        assert!(find_text_pos(&out0.shapes, "Shared").is_some());
        for absent in ["New workspace", "Create", "Activate", "Refresh"] {
            assert!(find_text_pos(&out0.shapes, absent).is_none(), "{absent}");
        }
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
    fn available_rows_show_names_and_access_for_unrouted_grants() {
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
                // A legacy bundle shows one row for all its unrouted roots.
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
}
