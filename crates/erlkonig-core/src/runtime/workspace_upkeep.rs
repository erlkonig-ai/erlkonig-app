//! Maintenance demand from current workspace routes and installed mappings.
//! Read admission permits a view; it does not request merging every readable
//! root. Registration seeds first use without asking a reader to do upkeep.
use super::AllAccessible;
use anyhow::Result;
use faculties::storage::NodeId;
use triblespace::core::collection::{
    Collection, CollectionHandle, descriptor, registered_targets,
    selection::{self, Selection},
};
use triblespace::core::repo::{
    KeyedProofRead, Store, StoreRead, async_store::AsyncBlobStoreAcquire,
};
use triblespace::prelude::*;

pub(crate) fn register_workspace_targets<S>(
    store: &mut S,
    signer: impl Into<NodeId>,
    selection: &mut AllAccessible,
    routes: impl IntoIterator<Item = (Id, CollectionHandle)>,
) -> Result<()>
where
    S: Store + AsyncBlobStoreAcquire + Send,
    S::Snapshot: KeyedProofRead,
{
    let signer: NodeId = signer.into();
    let snapshot = store.snapshot()?;
    let routes = discover_workspace_targets(&snapshot, signer.clone(), selection, routes)?;
    for (role, root) in routes {
        let source = Collection::<blobencodings::SimpleArchive>::open(&snapshot, root)?;
        selection
            .maintenance
            .extend(faculties::maintenance::workspace::register(
                store, role, source,
            )?);
    }
    // A cold declaration stores only a descriptor; whether this node then
    // builds it is the node's own choice, read from its configuration.
    let config = crate::node_keys::config_facts(&signer, &store.snapshot()?)?;
    retain_maintained(&config, &mut selection.maintenance);
    selection.maintenance.sort_unstable();
    selection.maintenance.dedup();
    Ok(())
}

/// Read-only scope discovery. Returns eligible cold workspace declarations;
/// existing registered targets are appended to selection.maintenance.
pub(crate) fn discover_workspace_targets<S: StoreRead + KeyedProofRead>(
    snapshot: &S,
    signer: impl Into<NodeId>,
    selection: &mut AllAccessible,
    routes: impl IntoIterator<Item = (Id, CollectionHandle)>,
) -> Result<Vec<(Id, CollectionHandle)>> {
    let signer = &signer.into();
    let config = crate::node_keys::config_facts(signer, snapshot)?;
    let routes: Vec<_> = routes.into_iter().collect();
    let enrolled: std::collections::BTreeSet<_> = routes.iter().map(|(_, root)| *root).collect();
    let workspace_roots: std::collections::BTreeSet<_> = find!(root: CollectionHandle,
    pattern!(&config, [
        { _?workspace @ triblespace::core::metadata::tag: crate::node_schema::WORKSPACE,
            crate::node_schema::workspace_route: _?route },
        { _?route @ faculties::schemas::config::config::selects: ?root },
    ]))
    .collect();
    let proofs = snapshot
        .proofs()?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let eligible = |root| -> Result<bool> {
        let requested = match selection::sync_selection(&config, root) {
            Selection::Selected => true,
            Selection::Unset => {
                enrolled.contains(&root)
                    || (!workspace_roots.contains(&root) && host_local(snapshot, root, signer))
            }
            _ => false,
        };
        Ok(requested && crate::node_keys::reads(signer, snapshot, root, &proofs)? == Some(true))
    };
    selection.maintenance.clear();
    let mut cold = Vec::new();
    for (role, root) in routes {
        match eligible(root) {
            Ok(true) => cold.push((role, root)),
            Ok(false) => (),
            Err(error) => selection.pending.push(format!(
                "maintenance blake3:{}: {error:#}",
                hex::encode(root.raw)
            )),
        }
    }
    // Existing installed attachments include host services (e.g. WeMM queries)
    // and ad-hoc indexes a reader already declared. Parents, not MAP signers,
    // determine scope; every admitted host builds its own usable coverage.
    for (target, _) in registered_targets(snapshot, &faculties::maintenance::cpu_mappings())? {
        let facts: TribleSet = snapshot.get(target)?;
        let mut roots = descriptor::parents(&facts)?;
        roots.extend(descriptor::source(&facts)?);
        let mut allowed = !roots.is_empty();
        for root in roots {
            match eligible(root) {
                Ok(true) => (),
                Ok(false) => allowed = false,
                Err(error) => {
                    allowed = false;
                    selection.pending.push(format!(
                        "maintenance blake3:{}: {error:#}",
                        hex::encode(root.raw)
                    ));
                }
            }
        }
        if allowed {
            selection.maintenance.push(target);
        }
    }
    retain_maintained(&config, &mut selection.maintenance);
    selection.maintenance.sort_unstable();
    selection.maintenance.dedup();
    Ok(cold)
}

/// Drop every target this node's configuration declines to maintain
/// (`selection::declines_maintenance`). An already registered target stays
/// registered and readable; it is only left out of this node's upkeep.
pub(crate) fn retain_maintained(config: &TribleSet, targets: &mut Vec<CollectionHandle>) {
    targets.retain(|target| {
        !triblespace::core::collection::selection::declines_maintenance(config, *target)
    });
}

/// A host-private service root is scoped by its declared READ/WRITE policies,
/// never by recomputing its identity. Workspace-marked or known workspace roots cannot enter via
/// this exception merely because the same host owns them.
fn host_local<S: StoreRead>(snapshot: &S, root: CollectionHandle, signer: &NodeId) -> bool {
    let Ok(facts) = snapshot.get::<TribleSet, blobencodings::SimpleArchive>(root) else {
        return false;
    };
    if exists!(pattern!(&facts, [{ _?descriptor @ crate::node_schema::collection_role: _?role }])) {
        return false;
    }
    match signer {
        NodeId::Legacy(key) => {
            let Ok(policy) = descriptor::policy(&facts) else {
                return false;
            };
            let local = triblespace::core::collection::AdmissionPolicy::direct(*key);
            policy.read() == &local && policy.write() == &local
        }
        // A keyed private descriptor: every ML-DSA-44 binding roots on H alone.
        NodeId::Keyed { public, .. } => {
            use triblespace::core::collection::successor::ml_dsa_44_quorum_roots;
            ml_dsa_44_quorum_roots(&facts) == [public.get_handle()].into_iter().collect()
        }
    }
}
