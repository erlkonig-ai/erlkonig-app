//! The viewer borrows the application's already-loaded NodeStore.
//! The shared faculty loader retains its normal signer and trust checks.
use anyhow::{Result, bail};
use faculties::storage::{FactArchive, Storage};
use crate::loaded_faculty::{self, FACULTY_SCOPE_ID, FACULTY_SELECTION_SCOPE_ID, WorkspaceFacultyRuntime};
pub use crate::loaded_faculty::{FilesView, FilesViewRow};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, Weak, atomic::{AtomicBool, Ordering}, TryLockError};
use std::time::Duration;
use triblespace::core::capability::QuorumOutcome;
use triblespace::core::collection::observed_store::DependencyTracker;
use triblespace::core::collection::{
    ACTION_READ, ACTION_WRITE, CollectionRecordSelector, collection_action_is_admitted_by_descriptor,
};
use triblespace::core::id::Id;
use triblespace::core::repo::pile::{Pile, PileSnapshot};
use triblespace::core::repo::{
    BlobStoreGet, CapabilityProofRead, ObservedStore, SnapshotSource, StoreChanges, StoreSnapshot,
};
use triblespace::core::trible::TribleSet;
use triblespace::prelude::blobencodings::SimpleArchive;
use crate::{node_store::ConfigView, runtime::SharedNode, workspace::Workspace};
pub use triblespace::core::collection::CollectionHandle;
// The pending-shares listing itself, read-only outside this crate.
pub use crate::workspace_grants::{
    GrantedCollection, LocalRoute, LocalWorkspace, PendingListing, PendingShare,
};
pub use crate::workspace_sharing::ActionAdmission;

/// Read-only per-workspace summary of configured collections and this node's
/// locally provable READ/WRITE admission. Unresident descriptors or missing
/// capability definitions are counted honestly as `unknown`, never denied.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceAccess {
    pub collections: usize,
    pub readable: usize,
    pub writable: usize,
    pub unknown: usize,
}

#[derive(Clone)]
pub struct ViewerNode {
    pub(crate) node: SharedNode,
    pub(crate) shutdown: tokio::sync::watch::Receiver<bool>,
    pub(crate) interests: ViewerInterests,
    pub(crate) storage: Storage,
    pub(crate) faculty_runtime: Arc<WorkspaceFacultyRuntime>,
}


// One window may subscribe to the already-running owner's refresh cycle. The
// slot is weak: neither the controller nor a late notification keeps it alive.
pub(crate) type ViewerInterests = Arc<Mutex<Option<Weak<ViewerInterest>>>>;

pub struct ViewerInterest {
    stop: Arc<AtomicBool>,
    state: Mutex<Option<ReadInterest>>,
    notify: Box<dyn Fn(u64, u64) + Send + Sync>,
}

struct ReadInterest {
    generation: u64,
    observation: u64,
    baseline: Option<PileSnapshot>,
    config: Option<ConfigView>,
    dependencies: DependencyTracker,
    owner_unavailable: bool,
    queued: bool,
}

impl ViewerInterest {
    /// Called from the controller loop on an immutable snapshot. The callback
    /// may only queue/flag work; it must not acquire the owner again or invoke UI code.
    pub(crate) fn check(&self, snapshot: Option<&PileSnapshot>, unavailable: bool) {
        if self.stop.load(Ordering::Acquire) { return; }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = state.as_mut() else { return; };
        if state.queued { return; }
        let changed = state.owner_unavailable != unavailable || match (snapshot, &state.baseline) {
            (Some(now), Some(before)) => {
                let reads = state.dependencies.lock().unwrap_or_else(|e| e.into_inner());
                now.changes_for(before, &reads) != StoreChanges::NONE
                    || state.config.as_ref().is_some_and(|view| !view.is_current(now))
            }
            (None, None) => false,
            _ => true,
        };
        if changed {
            state.queued = true;
            (self.notify)(state.generation, state.observation);
        }
    }
}

impl ViewerNode {
    pub fn is_stopping(&self) -> bool { *self.shutdown.borrow() }

    fn with_node<T>(
        &self,
        cancelled: impl Fn() -> bool,
        operation: impl FnOnce(&mut crate::node_store::NodeStore) -> Result<T>,
    ) -> Result<T> {
        loop {
            if self.is_stopping() || cancelled() { bail!("The viewer request was cancelled."); }
            match self.node.try_lock() {
                Ok(mut guard) => {
                    if self.is_stopping() || cancelled() { bail!("The viewer request was cancelled."); }
                    let node = guard.as_mut().ok_or_else(|| anyhow::anyhow!("Erlkonig is unavailable."))?;
                    return operation(node);
                }
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
                Err(TryLockError::Poisoned(_)) => bail!("Erlkonig’s local data is unavailable."),
            }
        }
    }

    pub fn watch(
        &self,
        stop: Arc<AtomicBool>,
        notify: impl Fn(u64, u64) + Send + Sync + 'static,
    ) -> Result<Arc<ViewerInterest>> {
        let interest = Arc::new(ViewerInterest {
            stop, state: Mutex::new(None), notify: Box::new(notify),
        });
        self.with_node(|| interest.stop.load(Ordering::Acquire), |_| {
            *self.interests.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(&interest));
            Ok(())
        })?;
        Ok(interest)
    }

    pub fn snapshot(&self, cancelled: impl Fn() -> bool) -> Result<PileSnapshot> {
        self.with_node(cancelled, |node| Ok(node.pile.snapshot()?))
    }

    pub fn arm(
        &self,
        interest: &ViewerInterest,
        generation: u64,
        observation: u64,
        baseline: Option<PileSnapshot>,
        config: Option<ConfigView>,
        dependencies: DependencyTracker,
        cancelled: impl Fn() -> bool,
    ) -> Result<()> {
        // Failed Config construction has no interpreted view to retain. Native
        // root comparisons conservatively detect its recovery, without scans.
        if config.is_none() {
            let mut reads = dependencies.lock().unwrap_or_else(|e| e.into_inner());
            reads.all_records = true;
            reads.all_blobs = true;
            reads.capability_proofs = true;
        }
        self.with_node(cancelled, |_| {
            let owner_unavailable = baseline.is_none() || config.is_none();
            *interest.state.lock().unwrap_or_else(|e| e.into_inner()) = Some(ReadInterest {
                generation, observation, baseline, config, dependencies, owner_unavailable, queued: false,
            });
            Ok(())
        })
    }

    pub fn config(&self, cancelled: impl Fn() -> bool) -> Result<ConfigView> {
        self.with_node(cancelled, |node| node.config())
    }

    /// Check this node's locally provable READ/WRITE admission across each
    /// workspace's configured collections from one pile snapshot, recording
    /// every descriptor and capability-proof dependency in `tracker` so live
    /// sync arrivals refresh the workspace table automatically.
    pub fn workspace_access(
        &self,
        workspaces: &[Workspace],
        tracker: &DependencyTracker,
        cancelled: impl Fn() -> bool,
    ) -> Result<BTreeMap<Id, WorkspaceAccess>> {
        self.with_node(cancelled, |node| {
            let snapshot = node.pile.snapshot()?;
            let writer = node.writer.clone();
            let subject = writer.place();
            let observed = ObservedStore::with_tracker(snapshot, tracker.clone());
            tracker.lock().unwrap_or_else(|e| e.into_inner()).capability_proofs = true;
            let proofs: Vec<_> = observed
                .proofs()?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut out = BTreeMap::new();
            for workspace in workspaces {
                let roots: BTreeSet<_> = workspace.routes.values().collect();
                let mut summary = WorkspaceAccess {
                    collections: roots.len(),
                    readable: 0,
                    writable: 0,
                    unknown: 0,
                };
                for handle in roots {
                    let Ok(facts) = observed.get::<TribleSet, SimpleArchive>(*handle) else {
                        summary.unknown += 1;
                        continue;
                    };
                    let (read, write) = match &writer {
                        crate::node_keys::NodeWriter::Legacy(_) => (
                            collection_action_is_admitted_by_descriptor(
                                &observed,
                                *handle,
                                &facts,
                                None,
                                ACTION_READ,
                                subject,
                                &proofs,
                            ),
                            collection_action_is_admitted_by_descriptor(
                                &observed,
                                *handle,
                                &facts,
                                None,
                                ACTION_WRITE,
                                subject,
                                &proofs,
                            ),
                        ),
                        // A switched node: keyed READ/WRITE for H, a legacy
                        // descriptor read as the retained key's public half.
                        keyed => {
                            let read = match keyed.reads(&observed, *handle, &proofs) {
                                Ok(Some(true)) => QuorumOutcome::Met,
                                Ok(Some(false)) => QuorumOutcome::Unmet,
                                _ => QuorumOutcome::Undefined(Vec::new()),
                            };
                            let write = match triblespace::core::collection::Collection::open(&observed, *handle)
                                .map_err(anyhow::Error::from)
                                .and_then(|collection| keyed.writes(&observed, collection))
                            {
                                Ok(true) => QuorumOutcome::Met,
                                Ok(false) => QuorumOutcome::Unmet,
                                Err(_) => QuorumOutcome::Undefined(Vec::new()),
                            };
                            (read, write)
                        }
                    };
                    let mut coll_unknown = false;
                    match read {
                        QuorumOutcome::Met => summary.readable += 1,
                        QuorumOutcome::Undefined(_) => coll_unknown = true,
                        QuorumOutcome::Unmet => {}
                    }
                    match write {
                        QuorumOutcome::Met => summary.writable += 1,
                        QuorumOutcome::Undefined(_) => coll_unknown = true,
                        QuorumOutcome::Unmet => {}
                    }
                    if coll_unknown {
                        summary.unknown += 1;
                    }
                }
                out.insert(workspace.id, summary);
            }
            Ok(out)
        })
    }

    /// On the observation worker, after releasing the workspace borrow. The
    /// facts and reader belong to the same Files dataset retained for OPEN.
    pub fn files_view(
        &self,
        selected: &Workspace,
        facts: &FactArchive,
        reader: &PileSnapshot,
        tracker: &DependencyTracker,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<FilesView>> {
        let (Some(&definitions), Some(&selections)) = (
            selected.routes.get(&FACULTY_SCOPE_ID),
            selected.routes.get(&FACULTY_SELECTION_SCOPE_ID),
        ) else {
            return Ok(None);
        };
        // Even a missing or disabled reader must wake on the first pin.
        // Live catalog reads inside the loader do not pass through our observer.
        {
            let mut reads = tracker.lock().unwrap_or_else(|e| e.into_inner());
            reads.capability_proofs = true;
            reads.records.extend([definitions, selections].map(CollectionRecordSelector::Collection));
        }
        let signer = self.with_node(&cancelled, |node| {
            if node.config()?.runtime_workspace(selected.id)?.as_ref() != Some(selected) {
                bail!("Workspace changed; choose it again.");
            }
            Ok(node.writer.id())
        })?;
        let storage = self.storage.clone().with_workspace(selected.clone(), signer);
        let observed = ObservedStore::with_tracker(reader.clone(), tracker.clone());
        // Loading can itself consult the owner for current trust. Neither
        // the owner nor the read-set lock may span loading or invocation.
        let view = loaded_faculty::files_view(
            self.faculty_runtime.as_ref(), selected.id, &storage, facts, &observed,
        )?;
        if view.is_some() {
            let current = self.snapshot(&cancelled)?;
            storage.validate_workspace_in(&current)?;
            let reads = tracker.lock().unwrap_or_else(|e| e.into_inner());
            if current.changes_for(reader, &reads) != StoreChanges::NONE {
                bail!("Files view changed during observation.");
            }
        }
        if self.is_stopping() || cancelled() { bail!("The viewer request was cancelled."); }
        Ok(view)
    }

    /// The full selected value, not just its id, must still be current while
    /// the owner's borrow is held. Never call an external opener in this scope.
    pub fn with_workspace<T>(
        &self,
        selected: &Workspace,
        cancelled: impl Fn() -> bool,
        operation: impl FnOnce(&mut Pile, &faculties::storage::NodeKey) -> Result<T>,
    ) -> Result<T> {
        self.with_node(&cancelled, |node| {
            let current = node.config()?.runtime_workspace(selected.id)?;
            if current.as_ref() != Some(selected) { bail!("Workspace changed; choose it again."); }
            if self.is_stopping() || cancelled() { bail!("The viewer request was cancelled."); }
            let shared = node.pile.clone();
            let signer = node.writer.faculty_key()?;
            shared.with_pile(|pile| operation(pile, &signer))
        })
    }

    pub fn revalidate(&self, selected: &Workspace, cancelled: impl Fn() -> bool) -> Result<()> {
        self.with_workspace(selected, cancelled, |_, _| Ok(()))
    }

    /// Read-only: the same listing as config_list_pending_shares. Proof,
    /// descriptor and name arrivals are recorded in `tracker` so sync
    /// refreshes the view, including a name that lands after its descriptor.
    pub fn granted_shares(
        &self,
        expected: &ConfigView,
        tracker: &DependencyTracker,
        cancelled: impl Fn() -> bool,
    ) -> Result<PendingListing> {
        self.with_node(cancelled, |node| {
            let listing = node.pending_shares(expected, false)?;
            let mut reads = tracker.lock().unwrap_or_else(|e| e.into_inner());
            reads.capability_proofs = true;
            let rows = listing.shares.iter().flat_map(|share| share.collections.iter());
            for row in rows.chain(listing.ungrouped.iter()) {
                reads.blobs.insert(triblespace::core::inline::Inline::new(row.root.raw));
                if let Some(name) = row.name_blob {
                    reads.blobs.insert(triblespace::core::inline::Inline::new(name.raw));
                }
            }
            drop(reads);
            Ok(listing)
        })
    }

    #[cfg(test)]
    fn scratch(node: crate::node_store::NodeStore) -> Self {
        Self::test_reader(Arc::new(Mutex::new(Some(node))))
    }

    #[cfg(test)]
    fn test_reader(node: SharedNode) -> Self {
        Self {
            node,
            shutdown: tokio::sync::watch::channel(false).1,
            interests: Default::default(),
            storage: Storage::shared(Default::default(), None),
            faculty_runtime: Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([])),
        }
    }
}

/// Cancellation/completion only. Runtime owns and joins the actual worker
/// before closing NodeStore; dropping a viewer never closes that store.
#[derive(Clone)]
pub struct ViewerWorker {
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) done: Arc<AtomicBool>,
}
impl ViewerWorker {
    pub fn stop(&self) { self.stop.store(true, Ordering::Release); }
    pub fn is_finished(&self) -> bool { self.done.load(Ordering::Acquire) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use crate::{config::Bootstrap, init, node_store::NodeStore};

    #[test]
    fn tracked_lazy_read_after_arrival_queues_once_and_rearms_without_idle_work() {
        use triblespace::core::repo::{BlobStoreGet, BlobStorePut, ObservedStore};
        use triblespace::prelude::*;
        let dir = tempfile::tempdir().unwrap();
        let bootstrap = Bootstrap::new(dir.path());
        let signer = init::prepare(&bootstrap).unwrap();
        let node = NodeStore::open(&bootstrap.pile, signer).unwrap();
        let reader = ViewerNode::scratch(node);
        let stop = Arc::new(AtomicBool::new(false));
        let (sender, notifications) = std::sync::mpsc::channel();
        let interest = reader.watch(stop.clone(), move |generation, serial| {
            sender.send((generation, serial)).unwrap();
        }).unwrap();
        let baseline = reader.snapshot(|| false).unwrap();
        let tracker = DependencyTracker::default();
        let lazy = ObservedStore::with_tracker(baseline.clone(), tracker.clone());
        let config = reader.config(|| false).unwrap();
        reader.arm(&interest, 3, 7, Some(baseline), Some(config), tracker.clone(), || false).unwrap();
        let body: Blob<blobencodings::UTF8String> = "late widget body".to_blob();
        let handle = body.get_handle();
        reader.with_node(|| false, |node| {
            node.pile.put::<blobencodings::UTF8String, _>("unrelated payload")?;
            node.pile.put::<blobencodings::UTF8String, _>(body)?;
            Ok(())
        }).unwrap();
        let now = reader.snapshot(|| false).unwrap();
        interest.check(Some(&now), false);
        assert!(notifications.try_recv().is_err(), "unread payloads do not invalidate views");
        // The immutable reader misses even though bytes arrived before its
        // first lazy read. Its new interest must compare to the old baseline.
        assert!(lazy.clone().get::<Blob<blobencodings::UTF8String>, _>(handle).is_err());
        interest.check(Some(&now), false);
        interest.check(Some(&now), false);
        assert_eq!(notifications.try_recv().unwrap(), (3, 7));
        assert!(notifications.try_recv().is_err(), "bursts coalesce until rearmed");
        let config = reader.config(|| false).unwrap();
        reader.arm(&interest, 3, 8, Some(now.clone()), Some(config), tracker, || false).unwrap();
        interest.check(Some(&now), false);
        assert!(notifications.try_recv().is_err(), "fresh observation converges");
        interest.check(None, true);
        assert_eq!(notifications.try_recv().unwrap(), (3, 8));
        let config = reader.config(|| false).unwrap();
        reader.arm(&interest, 3, 9, None, Some(config), Default::default(), || false).unwrap();
        interest.check(None, true);
        assert!(notifications.try_recv().is_err(), "unchanged errors do not spin");
        interest.check(Some(&now), false);
        assert_eq!(notifications.try_recv().unwrap(), (3, 9));
        let config = reader.config(|| false).unwrap();
        reader.arm(&interest, 3, 10, Some(now), Some(config), Default::default(), || false).unwrap();
        stop.store(true, Ordering::Release);
        interest.check(None, true);
        assert!(notifications.try_recv().is_err(), "close suppresses work");
        drop(interest);
        assert!(reader.interests.lock().unwrap().as_ref().unwrap().upgrade().is_none());
        reader.node.lock().unwrap().take().unwrap().close().unwrap();
    }

    #[test]
    fn config_choices_invalidate_without_widget_reads() {
        let dir = tempfile::tempdir().unwrap();
        let bootstrap = Bootstrap::new(dir.path());
        let signer = init::prepare(&bootstrap).unwrap();
        let node = NodeStore::open(&bootstrap.pile, signer).unwrap();
        let reader = ViewerNode::scratch(node);
        let (sender, notifications) = std::sync::mpsc::channel();
        let interest = reader.watch(Arc::new(AtomicBool::new(false)), move |generation, serial| {
            sender.send((generation, serial)).unwrap();
        }).unwrap();
        let config = reader.config(|| false).unwrap();
        config.workspace_ids().unwrap();
        let baseline = reader.snapshot(|| false).unwrap();
        reader.arm(&interest, 1, 1, Some(baseline), Some(config.clone()), Default::default(), || false).unwrap();
        reader.with_node(|| false, |node| node.create_workspace(&config, "New choice")).unwrap();
        interest.check(Some(&reader.snapshot(|| false).unwrap()), false);
        assert_eq!(notifications.try_recv().unwrap(), (1, 1));
        reader.node.lock().unwrap().take().unwrap().close().unwrap();
    }

    #[test]
    fn closed_owner_is_never_bootstrapped() {
        let reader = ViewerNode::test_reader(Arc::new(Mutex::new(None)));
        assert!(reader.config(|| false).is_err());
    }

    #[test]
    fn waiting_for_a_busy_owner_remains_cancellable() {
        let shared = Arc::new(Mutex::new(None));
        let held = shared.lock().unwrap();
        let reader = ViewerNode::test_reader(shared.clone());
        let calls = std::sync::atomic::AtomicUsize::new(0);
        assert!(reader.config(|| calls.fetch_add(1, Ordering::Relaxed) > 0).is_err());
        assert!(calls.load(Ordering::Relaxed) >= 2);
        drop(held);
    }

    #[test]
    fn viewer_reuses_owner_and_revalidates_exact_choices_without_closing_it() {
        let dir = tempfile::tempdir().unwrap();
        let bootstrap = Bootstrap::new(dir.path());
        let signer = init::prepare(&bootstrap).unwrap();
        let mut node = NodeStore::open(&bootstrap.pile, signer).unwrap();
        let view = node.config().unwrap();
        let first = node.create_workspace(&view, "Design").unwrap();
        let view = node.config().unwrap();
        let second = node.create_workspace(&view, "Design").unwrap();
        let shared = Arc::new(Mutex::new(Some(node)));
        let reader = ViewerNode::test_reader(shared.clone());
        assert!(Arc::ptr_eq(&shared, &reader.node));
        let view = reader.config(|| false).unwrap();
        let selected = view.workspace(first).unwrap().unwrap();
        assert_eq!(view.workspace(second).unwrap().unwrap().label, selected.label);
        assert_ne!(first, second);
        reader.revalidate(&selected, || false).unwrap();
        let mut changed = selected.clone();
        changed.routes.clear();
        assert!(reader.revalidate(&changed, || false).is_err());
        assert!(reader.with_workspace::<()>(&selected, || true, |_, _| panic!("cancelled")).is_err());
        drop(reader);
        let mut guard = shared.lock().unwrap();
        let node = guard.as_mut().unwrap();
        assert!(node.config().unwrap().workspace(first).unwrap().is_some());
        guard.take().unwrap().close().unwrap();
    }

    #[test]
    fn switched_viewer_borrows_the_active_key_without_reopening_the_retired_secret() {
        let dir = tempfile::tempdir().unwrap();
        let bootstrap = Bootstrap::new(dir.path());
        init::prepare(&bootstrap).unwrap();
        crate::node_keys::switched_fixture(&bootstrap.key);
        let mut node = NodeStore::open_node(&bootstrap.pile, &bootstrap.key).unwrap();
        let view = node.config().unwrap();
        let id = node.create_workspace(&view, "Switched").unwrap();
        let selected = node.config().unwrap().workspace(id).unwrap().unwrap();
        let expected = node.writer.keyed().unwrap().handle();
        std::fs::rename(
            bootstrap.key.with_file_name(triblespace::core::signing_key_file::switch::RETIRED_NAME),
            dir.path().join("offline"),
        ).unwrap();
        let reader = ViewerNode::scratch(node);
        reader.revalidate(&selected, || false).unwrap();
        reader.with_workspace(&selected, || false, |_, key| {
            assert_eq!(key.author(), faculties::storage::Author::Keyed(expected));
            Ok(())
        }).unwrap();
        reader.node.lock().unwrap().take().unwrap().close().unwrap();
    }

    #[test]
    fn files_view_tracks_an_empty_selection_on_the_borrowed_pile() -> Result<()> {
        use triblespace::core::collection::Collection;
        let dir = tempfile::tempdir()?;
        let bootstrap = Bootstrap::new(dir.path());
        let signer = init::prepare(&bootstrap).unwrap();
        let mut node = NodeStore::open(&bootstrap.pile, signer)?;
        let config = node.config()?;
        let id = node.create_direct_workspace(&config, "Files", None)?;
        let selected = node.config()?.runtime_workspace(id)?.unwrap();
        let storage = Storage::shared_from_pile(
            bootstrap.pile, Some(bootstrap.key), node.pile.clone(), node.writer.host(),
        );
        let mut viewer = ViewerNode::scratch(node);
        viewer.storage = storage;
        let before = viewer.snapshot(|| false)?;
        let root = selected.routes[&FACULTY_SELECTION_SCOPE_ID];
        let collection = Collection::open(&before, root)?;
        let facts = faculties::storage::stored_canonical_facts_view(&before, collection)?;
        let tracker = DependencyTracker::default();
        let observe = |workspace: &Workspace, cancelled| {
            viewer.files_view(workspace, &facts, &before, &tracker, || cancelled)
        };
        assert!(observe(&selected, true).is_err());
        let mut stale = selected.clone();
        stale.label.push('!');
        assert!(observe(&stale, false).is_err());
        assert!(observe(&selected, false)?.is_none());
        let (sender, notifications) = std::sync::mpsc::channel();
        let interest = viewer.watch(Arc::new(AtomicBool::new(false)), move |g, n| {
            sender.send((g, n)).unwrap();
        })?;
        viewer.arm(&interest, 1, 2, Some(before.clone()), Some(viewer.config(|| false)?),
            tracker, || false)?;
        interest.check(Some(&before), false);
        assert!(notifications.try_recv().is_err());
        loaded_faculty::select_workspace_tool(
            &viewer.storage, collection, "files_imports", None, &[],
        )?;
        interest.check(Some(&viewer.snapshot(|| false)?), false);
        assert_eq!(notifications.try_recv()?, (1, 2));
        viewer.storage.close()?;
        viewer.node.lock().unwrap().take().unwrap().close()?;
        Ok(())
    }

    #[test]
    fn direct_workspace_viewer_counts_one_root_and_revalidates_its_selection() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let bootstrap = Bootstrap::new(dir.path());
        init::prepare(&bootstrap).unwrap();
        crate::node_keys::switched_fixture(&bootstrap.key);
        let mut node = NodeStore::open_node(&bootstrap.pile, &bootstrap.key)?;
        let view = node.config()?;
        let id = node.create_direct_workspace(&view, "Studio", None)?;
        let reader = ViewerNode::scratch(node);
        let selected = reader.config(|| false)?.select_workspace("Studio")?;
        assert_eq!(selected.id, id);
        assert!(selected.routes.len() > 1);
        reader.revalidate(&selected, || false)?;
        let access = reader.workspace_access(&[selected], &DependencyTracker::default(), || false)?;
        assert_eq!(access[&id], WorkspaceAccess {
            collections: 1, readable: 1, writable: 1, unknown: 0,
        });
        reader.node.lock().unwrap().take().unwrap().close()?;
        Ok(())
    }

    #[test]
    fn workspace_access_reports_admitted_denied_and_unknown_descriptors() {
        use ed25519_dalek::SigningKey;
        use triblespace::core::collection::{
            AdmissionPolicy, CollectionHandle, CollectionPolicy, CollectionStoreExt,
        };
        use triblespace::core::id::fucid;

        let dir = tempfile::tempdir().unwrap();
        let bootstrap = Bootstrap::new(dir.path());
        let signer = init::prepare(&bootstrap).unwrap();
        let mut node = NodeStore::open(&bootstrap.pile, signer).unwrap();

        let own_key = node.writer.place();
        let other_key = SigningKey::from_bytes(&[7u8; 32]).verifying_key();

        // 1. Admitted RW collection (our own key is direct root).
        let own_coll = node
            .pile
            .collection(
                "own-rw",
                CollectionPolicy::new(
                    AdmissionPolicy::direct(own_key),
                    AdmissionPolicy::direct(own_key),
                ),
            )
            .unwrap()
            .handle();
        // 2. Read-only collection (open READ, foreign WRITE).
        let ro_coll = node
            .pile
            .collection(
                "ro",
                CollectionPolicy::new(
                    AdmissionPolicy::Open,
                    AdmissionPolicy::direct(other_key),
                ),
            )
            .unwrap()
            .handle();
        // 3. Unadmitted collection (foreign READ & WRITE).
        let foreign_coll = node
            .pile
            .collection(
                "foreign",
                CollectionPolicy::new(
                    AdmissionPolicy::direct(other_key),
                    AdmissionPolicy::direct(other_key),
                ),
            )
            .unwrap()
            .handle();
        // 4. Missing descriptor blob -> must report as unknown, never denied.
        let missing_coll = CollectionHandle::new([0xABu8; 32]);

        let mut workspace = Workspace::new("Mixed access");
        // Two tool roles backed by one root count as one collection.
        workspace.routes.insert(fucid().forget(), own_coll);
        workspace.routes.insert(fucid().forget(), own_coll);
        workspace.routes.insert(fucid().forget(), ro_coll);
        workspace.routes.insert(fucid().forget(), foreign_coll);
        workspace.routes.insert(fucid().forget(), missing_coll);

        let shared = Arc::new(Mutex::new(Some(node)));
        let reader = ViewerNode::test_reader(shared.clone());
        let tracker = DependencyTracker::default();
        let map = reader
            .workspace_access(&[workspace.clone()], &tracker, || false)
            .unwrap();
        let summary = map[&workspace.id];
        assert_eq!(
            summary,
            WorkspaceAccess {
                collections: 4,
                readable: 2,
                writable: 1,
                unknown: 1,
            }
        );
        assert!(tracker.lock().unwrap().capability_proofs);
        drop(reader);
        shared.lock().unwrap().take().unwrap().close().unwrap();
    }

    #[test]
    fn a_name_arriving_after_its_descriptor_refreshes_the_listing() {
        use crate::workspace_sharing::Access;
        use triblespace::core::repo::{CapabilityProofStore, StorageFlush, transfer};
        let open = |dir: &std::path::Path| {
            let bootstrap = Bootstrap::new(dir);
            let signer = init::prepare(&bootstrap).unwrap();
            let key = signer.verifying_key();
            (NodeStore::open(&bootstrap.pile, signer).unwrap(), key)
        };
        let (owner_dir, recipient_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (mut owner, _) = open(owner_dir.path());
        let (recipient, subject) = open(recipient_dir.path());
        let before = owner.config().unwrap();
        let revision = owner.create_project(&before, "Garden", None).unwrap();
        let view = owner.config().unwrap();
        owner.share_workspace(&view, revision, subject, Access::ReadOnly, false).unwrap();
        let root = *view.workspace(revision).unwrap().unwrap().routes.values().next().unwrap();
        let source = owner.pile.snapshot().unwrap();
        let overlay = triblespace_net::collection_activation::collection_repair_overlay(&source, root).unwrap();
        let proofs: Vec<_> = overlay.authorization_evidence().proofs().cloned().collect();
        let reader = ViewerNode::scratch(recipient);
        // Grant exchange lands the proofs; sync lands the descriptor first.
        reader.with_node(|| false, |node| {
            for proof in &proofs { node.pile.insert_proof(proof.clone())?; }
            let blobs = proofs.iter().flat_map(|proof| proof.blob_references())
                .chain([root.transmute()]).collect::<Vec<_>>();
            for copied in transfer(&source, &mut node.pile, blobs) { copied.unwrap(); }
            node.pile.flush()?;
            Ok(())
        }).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let (sender, notifications) = std::sync::mpsc::channel();
        let interest = reader.watch(stop.clone(), move |generation, serial| {
            sender.send((generation, serial)).unwrap();
        }).unwrap();
        let baseline = reader.snapshot(|| false).unwrap();
        let tracker = DependencyTracker::default();
        let config = reader.config(|| false).unwrap();
        let listing = reader.granted_shares(&config, &tracker, || false).unwrap();
        assert_eq!(listing.shares.len(), 1);
        let row = &listing.shares[0].collections[0];
        assert_eq!((row.root, row.name.as_deref(), row.reason.as_deref()), (root, None, Some("name pending")));
        assert!(row.role.is_none(), "a project descriptor declares no role");
        let name = row.name_blob.expect("the descriptor references its name");
        reader.arm(&interest, 1, 1, Some(baseline), Some(config), tracker, || false).unwrap();
        let now = reader.snapshot(|| false).unwrap();
        interest.check(Some(&now), false);
        assert!(notifications.try_recv().is_err(), "nothing arrived yet");

        reader.with_node(|| false, |node| {
            for copied in transfer(&source, &mut node.pile, [name.transmute()]) { copied.unwrap(); }
            node.pile.flush()?;
            Ok(())
        }).unwrap();
        let now = reader.snapshot(|| false).unwrap();
        interest.check(Some(&now), false);
        assert_eq!(notifications.try_recv().unwrap(), (1, 1), "the name alone refreshes the view");
        let config = reader.config(|| false).unwrap();
        let listing = reader.granted_shares(&config, &DependencyTracker::default(), || false).unwrap();
        assert_eq!(listing.shares[0].collections[0].name.as_deref(), Some("Garden"));
        owner.close().unwrap();
    }
}
