//! Maintenance demand from current workspace routes and installed mappings.
//! Read admission permits a view; it does not request merging every readable
//! root. Registration seeds first use without asking a reader to do upkeep.
use super::AllAccessible;
use anyhow::Result;
use ed25519_dalek::VerifyingKey;
use triblespace::core::capability::QuorumOutcome;
use triblespace::core::collection::{
    Collection, CollectionHandle, collection_reader_is_admitted_by, descriptor, registered_targets,
    selection::{self, Selection},
};
use triblespace::core::repo::{Store, StoreRead, async_store::AsyncBlobStoreAcquire};
use triblespace::prelude::*;

pub(crate) fn register_workspace_targets<S>(
    store: &mut S,
    signer: VerifyingKey,
    selection: &mut AllAccessible,
    routes: impl IntoIterator<Item = (Id, CollectionHandle)>,
) -> Result<()>
where
    S: Store + AsyncBlobStoreAcquire + Send,
{
    let snapshot = store.snapshot()?;
    let routes = discover_workspace_targets(&snapshot, signer, selection, routes)?;
    for (role, root) in routes {
        let source = Collection::<blobencodings::SimpleArchive>::open(&snapshot, root)?;
        selection
            .maintenance
            .extend(faculties::maintenance::workspace::register(
                store, role, source,
            )?);
    }
    selection.maintenance.sort_unstable();
    selection.maintenance.dedup();
    Ok(())
}

/// Read-only scope discovery. Returns eligible cold workspace declarations;
/// existing registered targets are appended to selection.maintenance.
pub(crate) fn discover_workspace_targets<S: StoreRead>(
    snapshot: &S,
    signer: VerifyingKey,
    selection: &mut AllAccessible,
    routes: impl IntoIterator<Item = (Id, CollectionHandle)>,
) -> Result<Vec<(Id, CollectionHandle)>> {
    let config = selection::config_facts(snapshot, signer)?;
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
        Ok(requested
            && matches!(
                collection_reader_is_admitted_by(snapshot, root, signer, &proofs)?,
                QuorumOutcome::Met
            ))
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
    selection.maintenance.sort_unstable();
    selection.maintenance.dedup();
    Ok(cold)
}

/// A host-private service root is scoped by its declared READ/WRITE policies,
/// never by recomputing its identity. Workspace-marked or known workspace roots cannot enter via
/// this exception merely because the same host owns them.
fn host_local<S: StoreRead>(snapshot: &S, root: CollectionHandle, signer: VerifyingKey) -> bool {
    let Ok(facts) = snapshot.get::<TribleSet, blobencodings::SimpleArchive>(root) else {
        return false;
    };
    if exists!(pattern!(&facts, [{ _?descriptor @ crate::node_schema::collection_role: _?role }])) {
        return false;
    }
    let Ok(policy) = descriptor::policy(&facts) else {
        return false;
    };
    let local = triblespace::core::collection::AdmissionPolicy::direct(signer);
    policy.read() == &local && policy.write() == &local
}
