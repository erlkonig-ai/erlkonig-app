//! Ordinary node evaluation of the Avalanche rules a workspace routes here.
//!
//! The engine is triblespace's [`CollectionDriver`]; this module only decides
//! which exact roots this node steps and when, inside the node session that
//! already owns the store, the snapshot loop and shutdown. There is no timer,
//! thread, queue or effector here.
//!
//! - **Which roots.** A current enrolled workspace that routes the Faculties
//!   Rules role to an exact root. Each root gets its own driver; facts never
//!   cross roots, so two workspaces cannot see each other's observations.
//! - **Which rules.** Whatever that root's own sole reading of
//!   [`ENVIRONMENT_ANCHOR`] selects. A new reading is a new selection; old
//!   conclusions stay. No reading is no work, a forked reading is reported.
//! - **Which authority.** The node signer, and only where the root admits it
//!   as a WRITER: conclusions are this node's authored commits. Where it is
//!   not admitted, the root's writers evaluate it, and this node says so.
//!   Positive rules with content-derived conclusions converge, so two admitted
//!   nodes stepping one root publish the same facts. That is not exclusivity,
//!   and nothing here may act on a conclusion: a conclusion is a declarative
//!   request. Placement rechecks idle requests against current Goals and Spawn.
//! - **When.** Once per session iteration, each driver polls once with its
//!   own [`Bounds`]. Clock matches can become due on an unchanged read-set. A
//!   self-producing rule stops at its bound and continues next iteration, so
//!   it cannot starve sync, maintenance or the stop signal. Pacing between
//!   firings is a rule policy, not a timeout here.
//!
//! Drivers are disposable. A restart builds new ones that observe the complete
//! durable frame, so input that arrived while the node was down is evaluated,
//! and conclusions already held publish nothing.

use anyhow::{Context, Result, bail};
use faculties::schemas::rules::{DEFAULT_SCOPE_ID as RULES_ROLE, ENVIRONMENT_ANCHOR};
use faculties::storage::NodeKey;
use std::error::Error as StdError;
use std::time::Duration;
use triblespace::core::collection::observed_store::ObservedStore;
use triblespace::core::collection::{Collection, CollectionHandle};
use triblespace::core::query::register::Resolution;
use triblespace::core::reactive::collection::AdvanceError;
use triblespace::core::reactive::driver::{Bounds, CollectionDriver, DriverError, Outcome};
use triblespace::core::repo::{
    KeyedCommitStore, KeyedProofRead, SnapshotSource, StorageFlush, Store, StoreRead, StoreSnapshot,
};
use triblespace::prelude::*;

use crate::node_store::ConfigView;

/// One poll's limits per root. Small enough that a session iteration stays
/// responsive with a few roots; a pending root resumes on the next iteration.
pub(crate) const BOUNDS: Bounds = Bounds {
    firings: 256,
    chunk: 32,
    time: Duration::from_millis(200),
};

/// Rules roots routed by the current enrolled workspaces, at the point of use.
/// An unresolvable workspace contributes nothing, as `enrolled_roots` has it.
pub(crate) fn routed_roots(view: &ConfigView) -> Result<Vec<CollectionHandle>> {
    let mut roots = Vec::new();
    for revision in view.workspace_ids()? {
        if let Ok(Some(workspace)) = view.runtime_workspace(revision) {
            roots.extend(workspace.routes.get(&RULES_ROLE).copied());
        }
    }
    roots.sort_unstable();
    roots.dedup();
    Ok(roots)
}

/// The exact root, if this node may publish its conclusions.
fn admitted<S: StoreRead + KeyedProofRead>(
    snapshot: &S,
    root: CollectionHandle,
    signer: &NodeKey,
) -> Result<Collection<blobencodings::SimpleArchive>> {
    let collection =
        Collection::open(snapshot, root).context("rules root descriptor unavailable")?;
    if !crate::node_keys::writes(&signer.id(), snapshot, collection)
        .context("check WRITE admission")?
    {
        bail!("this node is not admitted to write here; the root's writers evaluate it");
    }
    Ok(collection)
}

struct Evaluator<T> {
    collection: Collection<blobencodings::SimpleArchive>,
    driver: CollectionDriver<T, NodeKey>,
    /// The last poll's problem, kept while the driver reports `Unchanged`.
    problem: Option<String>,
}

/// The session's live evaluators, in root order. Owned execution machinery
/// for this session only (like its worker handles), not retained data: each
/// driver is rebuilt from the store whenever it is dropped.
pub(crate) struct Evaluators<T> {
    signer: NodeKey,
    evaluators: Vec<Evaluator<T>>,
    skipped: Vec<String>,
    /// Why the routed roots could not be read; the previous set stays.
    routing: Option<String>,
}

/// What one round of polls did.
#[derive(Debug, Default)]
pub(crate) struct Round {
    pub(crate) firings: usize,
    pub(crate) publications: u64,
    pub(crate) published: Vec<Collection<blobencodings::SimpleArchive>>,
}

impl<T: StoreSnapshot> Evaluators<T> {
    pub(crate) fn new(signer: NodeKey) -> Self {
        Self {
            signer,
            evaluators: Vec::new(),
            skipped: Vec::new(),
            routing: None,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.evaluators.len()
    }

    /// Routed roots this node does not evaluate, each with its reason.
    pub(crate) fn skipped(&self) -> &[String] {
        &self.skipped
    }

    /// Current per-root problems, rendered.
    pub(crate) fn problem(&self) -> Option<String> {
        let roots = self.evaluators.iter().filter_map(|e| {
            let problem = e.problem.as_ref()?;
            Some(format!(
                "blake3:{}: {problem}",
                hex::encode(e.collection.handle().raw)
            ))
        });
        let problems: Vec<_> = self
            .routing
            .iter()
            .map(|p| format!("routing: {p}"))
            .chain(roots)
            .collect();
        (!problems.is_empty()).then(|| problems.join("; "))
    }

    /// Keep the current evaluators when the routing itself cannot be read.
    pub(crate) fn routing_failed(&mut self, error: impl std::fmt::Display) {
        self.routing = Some(format!("{error:#}"));
    }

    /// Follow a new routing/admission observation. A root that stays keeps its
    /// driver; a root that leaves drops it; a new root starts a fresh one.
    pub(crate) fn retarget<S: StoreRead + KeyedProofRead>(
        &mut self,
        snapshot: &S,
        routed: &[CollectionHandle],
    ) {
        self.routing = None;
        let mut current = std::mem::take(&mut self.evaluators);
        self.skipped.clear();
        for &root in routed {
            match admitted(snapshot, root, &self.signer) {
                Ok(collection) => {
                    let kept = current.iter().position(|e| e.collection.handle() == root);
                    self.evaluators.push(match kept {
                        Some(index) => current.swap_remove(index),
                        None => Evaluator {
                            collection,
                            driver: CollectionDriver::new(
                                collection,
                                ENVIRONMENT_ANCHOR,
                                self.signer.clone(),
                                BOUNDS,
                            ),
                            problem: None,
                        },
                    });
                }
                Err(error) => self
                    .skipped
                    .push(format!("blake3:{}: {error:#}", hex::encode(root.raw))),
            }
        }
        self.evaluators.sort_by_key(|e| e.collection.handle());
    }

    /// Keep the ordinary maintenance cadence unless a sooner clock match is
    /// pending. A failed or already-due driver must not cause a busy loop.
    pub(crate) fn wait_after(&self, tai_ns: i128, elapsed: Duration) -> Duration {
        let delay = self.evaluators.iter()
            .filter(|e| e.problem.is_none())
            .filter_map(|e| e.driver.next_deadline())
            .filter(|deadline| *deadline > tai_ns)
            .min()
            .map(|deadline| deadline.saturating_sub(tai_ns))
            .unwrap_or(i128::MAX);
        Duration::from_nanos(u64::try_from(delay).unwrap_or(u64::MAX))
            .saturating_sub(elapsed)
            .min(Duration::from_secs(1))
    }

    /// Poll every evaluator once. Failures are per root and never end the
    /// session: an unpublished batch stays in its driver and is retried first.
    pub(crate) fn poll_at<S>(&mut self, store: &mut S, tai_ns: i128) -> Round
    where
        S: SnapshotSource<Snapshot = T> + Store + KeyedCommitStore + StorageFlush,
        T: StoreRead + KeyedProofRead,
        AdvanceError<
            <ObservedStore<T> as BlobStoreGet>::GetError<
                <View<str> as TryFromBlob<blobencodings::UTF8String>>::Error,
            >,
        >: StdError + Send + Sync + 'static,
    {
        let mut round = Round::default();
        for evaluator in &mut self.evaluators {
            match evaluator.driver.poll_at(store, tai_ns) {
                Ok(step) => {
                    round.firings += step.firings;
                    if !step.commits.is_empty() {
                        round.publications += step.commits.len() as u64;
                        round.published.push(evaluator.collection);
                    }
                    match step.outcome {
                        Outcome::Unchanged => {}
                        Outcome::Quiescent
                        | Outcome::Bounded(_)
                        | Outcome::Unresolved(Resolution::Empty) => {
                            evaluator.problem = None;
                        }
                        Outcome::Unresolved(reading) => {
                            evaluator.problem =
                                Some(format!("execution reading is unresolved: {reading:?}"));
                        }
                        Outcome::Blocked(cause) => {
                            evaluator.problem = Some(format!("blocked: {cause}"))
                        }
                    }
                }
                Err(DriverError::Reset(error)) => {
                    // Support shrank: reopen deliberately over the complete frame.
                    evaluator.driver = CollectionDriver::new(
                        evaluator.collection,
                        ENVIRONMENT_ANCHOR,
                        self.signer.clone(),
                        BOUNDS,
                    );
                    evaluator.problem = Some(format!("reopened: {error}"));
                }
                Err(error) => evaluator.problem = Some(error.to_string()),
            }
        }
        round
    }
}

#[cfg(test)]
mod tests;
