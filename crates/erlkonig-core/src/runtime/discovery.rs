//! Scope depends on declarations and admission, not on data/maintenance writes.
use super::*;
use triblespace::core::{
    collection::{
        CollectionRead, CollectionRecordSelector, observed_store::ObservedStore, selection,
    },
    repo::{StoreDependencies, StoreRead},
};

pub(super) struct Discovery<R> {
    snapshot: R,
    dependencies: StoreDependencies,
}

impl<R: StoreRead> Discovery<R> {
    pub(super) fn due(&self, snapshot: &R) -> Result<bool> {
        Ok(
            snapshot.changes_for(&self.snapshot, &self.dependencies) != StoreChanges::NONE
                || snapshot.collections()? != self.snapshot.collections()?,
        )
    }

    pub(super) fn observed(
        snapshot: ObservedStore<R>,
        signer: ed25519_dalek::VerifyingKey,
    ) -> Self {
        let mut dependencies = snapshot.dependencies();
        // Discovery enumerates collection identities, not their record contents.
        // Compare that projection above; ATTACH and MERGE do not change scope.
        dependencies.all_records = false;
        dependencies.records = [CollectionRecordSelector::Foundations(
            selection::config_handle(signer),
        )]
        .into();
        dependencies.capability_proofs = true;
        Self {
            snapshot: snapshot.into_inner(),
            dependencies,
        }
    }
}

impl<R> Discovery<R> {
    pub(super) fn add_dependencies(&mut self, dependencies: StoreDependencies) {
        self.dependencies.blobs.union(dependencies.blobs);
    }
}

pub(super) fn prepare(
    store: shared_pile::SharedPile,
    snapshot: PileSnapshot,
    signer: ed25519_dalek::VerifyingKey,
    maintenance: bool,
) -> Result<(
    AllAccessible,
    Discovery<PileSnapshot>,
    maintenance_worker::WorkerDemand,
)> {
    use triblespace::core::collection::Collection;
    #[cfg(test)]
    super::maintenance_tests::on_discovery(signer);
    let observed = ObservedStore::new(snapshot.clone());
    let config = Collection::open(&observed, faculties::config::handle(signer))?;
    let view = ConfigView::from_snapshot(snapshot, config)?;
    selection::config_facts(&observed, signer)?;
    let mut next = AllAccessible::discover(&observed, signer, view.workspace_roots()?)?;
    next.sync = crate::workspace::selected_sync_roots(&observed, signer)?;
    let mut demand = maintenance_worker::WorkerDemand::default();
    if maintenance {
        let mut store = ObservedStore::with_tracker(store, observed.tracker());
        register_workspace_targets(&mut store, signer, &mut next, view.maintenance_routes()?)?;
        demand.maintenance = next.maintenance.clone();
        demand.rule_roots =
            crate::rule_evaluation::routed_roots(&view).map_err(|error| format!("{error:#}"));
    }
    let mut discovery = Discovery::observed(observed, signer);
    discovery.add_dependencies(view.text_dependencies());
    Ok((next, discovery, demand))
}

/// The result is awaited asynchronously, but its owner always joins the thread.
/// Dropping an in-flight future on session cancellation must not detach a writer.
pub(super) struct Job<T> {
    thread: Option<thread::JoinHandle<Result<T>>>,
    done: tokio::sync::oneshot::Receiver<()>,
}
impl<T: Send + 'static> Job<T> {
    pub(super) fn start(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<Self> {
        let (completed, done) = tokio::sync::oneshot::channel();
        let thread = thread::Builder::new()
            .name("erlkonig-discovery".into())
            .spawn(move || {
                crate::resource_guard::background();
                // Discovery must not spill onto an unrestricted global Rayon pool.
                let result = rayon::ThreadPoolBuilder::new()
                    .num_threads(4)
                    .start_handler(|_| crate::resource_guard::background())
                    .build()
                    .map_err(anyhow::Error::from)
                    .and_then(|pool| pool.install(work));
                let _ = completed.send(());
                result
            })?;
        Ok(Self {
            thread: Some(thread),
            done,
        })
    }
    pub(super) fn join(&mut self) -> Result<Option<T>> {
        self.thread
            .take()
            .map(|thread| {
                thread
                    .join()
                    .map_err(|_| anyhow::anyhow!("scope discovery panicked"))?
            })
            .transpose()
    }

    pub(super) async fn finish(&mut self) -> Result<T> {
        let _ = (&mut self.done).await;
        Ok(self.join()?.expect("job joined once"))
    }
}
impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        // Unwind fallback. Ordinary cancellation joins explicitly and returns
        // the worker's error before the session closes its pile.
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
#[path = "discovery_tests.rs"]
mod tests;
