//! The node maintenance owner's typed targets for saved workspace roles.
//!
//! Registration stores descriptors only. The existing Driver publishes host
//! MAPs, including the first one: record-based discovery cannot find a target
//! which has never had a MAP. Workspace facts reconstruct these interests
//! after restart; request routing and ordinary readers remain read-only.

use super::AllAccessible;
use anyhow::Result;
use faculties::schemas;
use triblespace::core::collection::{
    Collection, CollectionHandle, CollectionStoreExt, lww_register::register_coordinates,
};
use triblespace::core::metadata;
use triblespace::core::repo::Store;
use triblespace::core::repo::async_store::AsyncBlobStoreAcquire;
use triblespace::prelude::{Id, blobencodings::SimpleArchive};

pub(crate) fn register_workspace_targets<S>(
    store: &mut S,
    selection: &mut AllAccessible,
    routes: impl IntoIterator<Item = (Id, CollectionHandle)>,
) -> Result<()>
where
    S: Store + AsyncBlobStoreAcquire + Send,
{
    let snapshot = store.snapshot()?;
    for (role, root) in routes {
        // AllAccessible already verified READ against this host and frozen
        // proof set. Its maintenance set remains independent when the caller
        // replaces selection.sync with the explicit Selected relation.
        // These ordinary views require stored fact cover. Config and ERP use
        // raw views; unrelated roles are not new maintenance demands here.
        if !selection.maintenance.contains(&root)
            || ![
                schemas::compass::DEFAULT_SCOPE_ID,
                schemas::files::DEFAULT_SCOPE_ID,
                schemas::relations::DEFAULT_SCOPE_ID,
                schemas::message::DEFAULT_SCOPE_ID,
            ]
            .contains(&role)
        {
            continue;
        }
        let source = Collection::<SimpleArchive>::open(&snapshot, root)?;
        let (succinct, rank9) = faculties::storage::attach_fact_indexes(store, source)?;
        selection
            .maintenance
            .extend([succinct.handle(), rank9.handle()]);
        // These are the exact additional positive projections selected by
        // the corresponding normal Faculty views, not alternate fact readers.
        let extra = if role == schemas::compass::DEFAULT_SCOPE_ID {
            Some(
                store
                    .attach(
                        source,
                        register_coordinates(
                            schemas::compass::board::status_of.id(),
                            metadata::created_at.id(),
                        ),
                    )?
                    .handle(),
            )
        } else {
            None
        };
        selection.maintenance.extend(extra);
    }
    selection.maintenance.sort_unstable();
    selection.maintenance.dedup();
    Ok(())
}
