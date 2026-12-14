//! Explicit query workspace bindings and user-triggered local discovery.
//!
//! Discovery projects names and admission from one read-only local snapshot.
//! It never opens a faculty, materializes collection contents, asks a peer,
//! registers descriptors, changes a pile, or starts maintenance/replication.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use triblespace::core::collection::{Collection, CollectionHandle, descriptor};
use triblespace::core::metadata;
use triblespace::core::repo::pile::PileSnapshot;
use triblespace::core::repo::{BlobStoreGet, StoreRead};
use triblespace::prelude::*;

use crate::config::NodeBinding;

/// Names label roles; they never resolve a collection by themselves.
pub fn roles() -> Vec<(Id, &'static str)> {
    let mut roles = faculties::collection_names::table();
    roles.push((faculties_erp::bookkeeping::DEFAULT_SCOPE_ID, "erp"));
    roles
}

/// Report the names supported by the native workspace dispatcher.
pub(crate) fn role_name(role: Id) -> Option<&'static str> {
    if role == faculties_erp::bookkeeping::DEFAULT_SCOPE_ID {
        Some("erp")
    } else {
        faculties::collection_names::name_for(role)
    }
}

/// One edit request / native-fact projection, not a catalog of the store.
/// `id` is the only request-facing ID. `anchor` exists for explicit UI edits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Workspace {
    pub id: Id,
    pub anchor: Id,
    pub label: String,
    pub routes: BTreeMap<Id, CollectionHandle>,
}

impl Workspace {
    pub fn new(label: impl Into<String>) -> Self {
        let anchor = genid().id;
        Self {
            id: anchor,
            anchor,
            label: label.into(),
            routes: BTreeMap::new(),
        }
    }
}

/// Display row from one explicit discovery/probe, not persisted configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RootChoice {
    pub handle: CollectionHandle,
    pub name: String,
    pub read: bool,
    pub write: bool,
}

impl RootChoice {
    pub fn description(&self) -> String {
        format!(
            "{} · READ {} · WRITE {} · blake3:{}",
            self.name,
            if self.read { "yes" } else { "no" },
            if self.write { "yes" } else { "no" },
            hex::encode(self.handle.raw)
        )
    }
}

/// Keeps only the immutable source snapshot. Callers query it as needed.
/// Admission is the node's: its legacy key, or on a switched node its typed
/// key (and its retained key as the historical subject of legacy READ).
pub struct Discovery {
    snapshot: PileSnapshot,
    signer: faculties::storage::NodeId,
}

impl Discovery {
    pub(crate) fn from_snapshot(
        snapshot: PileSnapshot,
        signer: impl Into<faculties::storage::NodeId>,
    ) -> Self {
        Self { snapshot, signer: signer.into() }
    }

    /// Explicit picker action only. The key is loaded, never created, and the
    /// data file is opened read-only, so even a future accidental write fails.
    pub fn open(node: &NodeBinding) -> Result<Self> {
        let signer = crate::node_keys::NodeWriter::load(&node.key)
            .context("load selected workspace signing key")?;
        if signer.place().to_bytes() != node.signer {
            bail!("node signing identity changed; restart only after an explicit identity handoff");
        }
        let snapshot = crate::node_store::read_only_snapshot_as(&node.pile, signer.host())
            .context("freeze local workspace discovery")?;
        Ok(Self { snapshot, signer: signer.id() })
    }

    /// The pinned legacy public key: the node's key, or its placement name.
    pub fn signer(&self) -> [u8; 32] {
        self.signer.place().map_or([0; 32], |key| key.to_bytes())
    }

    /// Record roots, invitation resources and exact saved workspace routes.
    /// Unavailable/unrecognized roots do not become empty candidates.
    pub fn roots(&self) -> Result<(Vec<RootChoice>, Vec<String>)> {
        let mut roots = Vec::new();
        let mut unavailable = Vec::new();
        let mut candidates = candidates(&self.snapshot, [])?;
        // Saved roles keep empty descriptor-only roots discoverable.
        let config = self.signer.config_handle().and_then(|handle| {
            Ok(Collection::<blobencodings::SimpleArchive>::open(&self.snapshot, handle)?)
        });
        use triblespace::core::collection::CollectionSnapshotExt;
        if let Ok(config) = config {
            if let Ok(observed) = self.snapshot.collection(config) {
                if let Ok(facts) = observed.view::<TribleSet>() {
                    candidates.extend(find!(root: CollectionHandle, pattern!(&facts, [
                        { _?workspace @ metadata::tag: crate::node_schema::WORKSPACE,
                            crate::node_schema::workspace_route: _?route },
                        { _?route @ faculties::schemas::config::config::selects: ?root },
                    ])));
                }
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        for handle in candidates {
            match self.probe(handle) {
                Ok(root) => roots.push(root),
                Err(error) => {
                    unavailable.push(format!("blake3:{}: {error:#}", hex::encode(handle.raw)))
                }
            }
        }
        roots.sort_by(|a, b| a.name.cmp(&b.name).then(a.handle.cmp(&b.handle)));
        roots.dedup_by_key(|root| root.handle);
        Ok((roots, unavailable))
    }

    /// Probe an exact descriptor already present locally; no full blob scan,
    /// hydration or name-based inference. READ and WRITE remain independent.
    pub fn probe(&self, handle: CollectionHandle) -> Result<RootChoice> {
        let collection = Collection::<blobencodings::SimpleArchive>::open(&self.snapshot, handle)
            .context("root descriptor unavailable or unsupported")?;
        let facts: TribleSet = self.snapshot.get(handle).context("read root descriptor")?;
        let name_handle = descriptor::name(&facts)?.context("descriptor is not a named root")?;
        let name: View<str> = self
            .snapshot
            .get(name_handle)
            .context("read descriptor name")?;
        let (read, write) = match &self.signer {
            faculties::storage::NodeId::Legacy(key) => (
                collection
                    .reader_is_admitted(&self.snapshot, *key)
                    .context("check local READ evidence")?,
                collection
                    .writer_is_admitted(&self.snapshot, *key)
                    .context("check local WRITE evidence")?,
            ),
            keyed => {
                use triblespace::core::repo::CapabilityProofRead;
                let proofs = self
                    .snapshot
                    .proofs()?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                (
                    crate::node_keys::reads(keyed, &self.snapshot, handle, &proofs)
                        .context("check local READ evidence")?
                        .unwrap_or(false),
                    crate::node_keys::writes(keyed, &self.snapshot, collection)
                        .context("check local WRITE evidence")?,
                )
            }
        };
        Ok(RootChoice {
            handle,
            name: name.to_string(),
            read,
            write,
        })
    }

    /// A picker selection must name a root compatible with the selected role
    /// and usable by this signer. This does not confer missing permissions.
    pub fn select(&self, role: Id, handle: CollectionHandle) -> Result<RootChoice> {
        role_name(role).context("unknown faculty role")?;
        let root = self.probe(handle)?;
        if !root.read && !root.write {
            bail!("selected signer has neither READ nor WRITE admission to this exact root");
        }
        Ok(root)
    }
}

/// Discovery starts from record handles, explicit saved roots, and resources
/// mentioned by proofs. A proof is only a candidate, never an admission grant.
pub fn candidates<S: StoreRead>(
    snapshot: &S,
    extra: impl IntoIterator<Item = CollectionHandle>,
) -> Result<Vec<CollectionHandle>> {
    let mut values = snapshot.collections()?;
    values.extend(extra);
    for proof in snapshot.proofs()? {
        values.push(CollectionHandle::new(proof?.resource().into_bytes()));
    }
    values.sort_unstable();
    values.dedup();
    Ok(values)
}

/// Disposable projection of one frozen snapshot into an activation request.
/// It is recomputed on new snapshot evidence, not a store mirror.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AllAccessible {
    pub sync: Vec<CollectionHandle>,
    pub maintenance: Vec<CollectionHandle>,
    pub pending: Vec<String>,
    pub denied: Vec<CollectionHandle>,
}

/// Sync follows the native selection relation, not admitted record/proof roots
/// or the grouping used by a particular MCP request. Conflicted states select
/// nothing; manual selections outside saved bundles remain authoritative.
pub fn selected_sync_roots<S: StoreRead>(
    snapshot: &S,
    signer: impl Into<faculties::storage::NodeId>,
) -> Result<Vec<CollectionHandle>> {
    use triblespace::core::collection::selection::{self, Selection};
    let facts = crate::node_keys::config_facts(&signer.into(), snapshot)?;
    Ok(find!(root: CollectionHandle,
        pattern!(&facts, [{ _?state @ selection::sync_collection: ?root }]))
        .filter(|root| selection::sync_selection(&facts, *root) == Selection::Selected)
        .collect::<std::collections::BTreeSet<_>>().into_iter().collect())
}

impl AllAccessible {
    pub fn discover<S: StoreRead + triblespace::core::repo::KeyedProofRead>(
        snapshot: &S,
        signer: impl Into<faculties::storage::NodeId>,
        extra: impl IntoIterator<Item = CollectionHandle>,
    ) -> Result<Self> {
        let signer = signer.into();
        let proofs = snapshot
            .proofs()?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut selected = Self::default();
        for handle in candidates(snapshot, extra)? {
            let result = (|| -> Result<Option<bool>> {
                let facts: TribleSet = snapshot.get(handle).context("descriptor unavailable")?;
                // Attachments have no READ/WRITE policy. Parent admission below
                // determines which host-local maintenance to schedule.
                if !descriptor::parents(&facts)?.is_empty() {
                    return Ok(None);
                }
                match crate::node_keys::reads(&signer, snapshot, handle, &proofs)? {
                    Some(admitted) => Ok(Some(admitted)),
                    None => bail!("invitation capability metadata pending"),
                }
            })();
            match result {
                Ok(Some(true)) => selected.sync.push(handle),
                Ok(Some(false)) => selected.denied.push(handle),
                Ok(None) => {}
                Err(error) => selected
                    .pending
                    .push(format!("blake3:{}: {error:#}", hex::encode(handle.raw))),
            }
        }
        // Maintenance demand is resolved separately from current workspace
        // routes and installed mappings by runtime::workspace_upkeep.
        Ok(selected)
    }
}

#[cfg(test)]
mod tests;
