//! Bounded foreground preparation for the routed Message list operation.
//!
//! This is an owning writer step, before the ordinary stored-only reader.
//! It neither selects replication nor changes background service settings.

use anyhow::{Context, Result};
use faculties::mcp::{Bytes, decode_arguments, invalid_arguments};
use faculties::schemas::{message, relations};
use faculties::storage::Storage;
use serde::Deserialize;
use triblespace::core::budget::Budget;
use triblespace::core::collection::CollectionSnapshotExt;
use triblespace::core::repo::{BlobStoreList, SnapshotSource};

const MAX_MISSING_FOUNDATIONS_PER_ROOT: usize = 8;
// The existing attachment budget prices successful source bytes per pass.
// One oversized leaf may progress; this is not a memory or wall-clock cap.
const SOURCE_BYTES_PER_PASS: u64 = 16 * 1024 * 1024;

/// Mirror the native Message list input shape solely to refuse invalid input
/// before preparation. Dispatch still passes the original bytes to its normal
/// adapter for validation and rendering; no alternate Message implementation.
pub(super) fn validate_list_arguments(arguments: Bytes) -> Result<()> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct List {
        reader: String,
        #[serde(default, rename = "unread")]
        _unread: bool,
        #[serde(default, rename = "limit")]
        _limit: usize,
    }
    let args: List = decode_arguments(arguments)?;
    if args.reader.trim().is_empty() {
        return Err(invalid_arguments("reader must not be empty"));
    }
    Ok(())
}

#[derive(Debug)]
pub(super) struct Pending {
    pub(super) relations: usize,
    pub(super) messages: usize,
}

impl Pending {
    pub(super) fn note(&self) -> Option<String> {
        (self.relations != 0 || self.messages != 0).then(|| format!(
            "Bounded foreground preparation remains partial: {} Relations and {} Message foundation(s) pending; unavailable inputs or the per-request budget may leave results incomplete.",
            self.relations, self.messages,
        ))
    }
}

pub(super) fn prepare(storage: &Storage) -> Result<Pending> {
    prepare_with_limits(
        storage,
        MAX_MISSING_FOUNDATIONS_PER_ROOT,
        SOURCE_BYTES_PER_PASS,
    )
}

pub(super) fn prepare_with_limits(
    storage: &Storage,
    fetch_limit: usize,
    source_bytes: u64,
) -> Result<Pending> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        // Check BOTH exact source admissions before publishing any attachment.
        // READ suffices for host-local MAPs; never request source WRITE.
        let relations = storage.open_collection_read_as(
            writer.store(),
            relations::DEFAULT_SCOPE_ID,
            &node,
            runtime,
        )?;
        let messages = storage.open_collection_read_as(
            writer.store(),
            message::DEFAULT_SCOPE_ID,
            &node,
            runtime,
        )?;
        let mut pending = [0; 2];
        let shared = relations.handle() == messages.handle();
        let sources: &[(usize, _)] = if shared {
            &[(0, relations)]
        } else {
            &[(0, relations), (1, messages)]
        };
        for &(i, source) in sources {
            let store = writer.store();
            let (succinct, rank9) = faculties::storage::attach_fact_indexes(store, source)?;
            let before = store.snapshot()?;
            let selected = before.attached(rank9)?;
            if selected.residual().is_empty() {
                continue;
            }
            // Capture only a bounded set of exact missing parent handles from
            // the selected residual. No scan of other workspace collections,
            // broad hydration, WANT, or retry loop. Ok(None) stays pending.
            let mut missing = Vec::new();
            for member in selected.residual().members() {
                if missing.len() == fetch_limit {
                    break;
                }
                if !before.contains_blob(member)? {
                    missing.push(member.transmute());
                }
            }
            drop(selected);
            drop(before);
            for member in missing {
                drop(
                    runtime
                        .block_on(store.acquire(member))
                        .context("acquire an exact foreground Message/Relations foundation")?,
                );
            }
            // Resident-only preparation cannot fetch every missing input as a
            // side effect. Existing mappings and publication are reused; no
            // queryable ephemeral image escapes this explicit owner step.
            let budget = Budget::SourceBytes(source_bytes);
            let _ = writer.prepare_attached(succinct, budget)?;
            let _ = writer.prepare_attached(rank9, budget)?;
            pending[i] = writer.store().snapshot()?.attached(rank9)?.residual().len();
        }
        if shared {
            pending[1] = pending[0];
        }
        Ok(Pending {
            relations: pending[0],
            messages: pending[1],
        })
    })
}
