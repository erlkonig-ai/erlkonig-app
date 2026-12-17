//! Narrow access to ERP piles and their durable signing identity.
//!
//! This is intentionally local rather than a dependency on the complete
//! Faculties office suite. Its behavior is the same small seam used there:
//! explicit signer initialization, strict signer loading, and strict pile
//! opening without implicit tail repair.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use ed25519_dalek::SigningKey;
pub use faculties::storage::{Commit, Host, NodeId, NodeKey};
use triblespace::core::collection::CollectionStoreExt;
use triblespace::core::repo::pile::{Pile, PileSnapshot, ReadError};
use triblespace::core::signing_key_file;
use triblespace::prelude::Fragment;

/// Resolve the durable signer path without touching the filesystem.
pub fn signer_path(pile: &Path, explicit: Option<&Path>) -> PathBuf {
    signing_key_file::resolve_path(explicit, pile)
}

/// Load the node's active durable key (legacy Ed25519 or typed ML-DSA-44),
/// refusing unfinished key switches.
pub fn load_node_key(pile: &Path, explicit: Option<&Path>) -> Result<NodeKey> {
    NodeKey::load(pile, explicit)
}

/// Load an existing durable legacy Ed25519 signer without ever creating one.
pub fn load_signer(pile: &Path, explicit: Option<&Path>) -> Result<SigningKey> {
    let path = signer_path(pile, explicit);
    signing_key_file::load_existing(&path)
        .with_context(|| format!("load durable signing key {}", path.display()))
}

/// Explicitly initialize a durable signer, or load the valid concurrent winner.
pub fn initialize_signer(pile: &Path, explicit: Option<&Path>) -> Result<SigningKey> {
    let path = signer_path(pile, explicit);
    signing_key_file::init(&path)
        .with_context(|| format!("initialize durable signing key {}", path.display()))
}

/// Open and refresh an existing pile without automatic repair, believing the
/// fold host appropriate for `host` (legacy, keyed, or switched).
pub fn open_pile_strict_as(path: &Path, host: Host) -> Result<Pile> {
    let mut pile = match host {
        Host::Legacy(key) => Pile::open_as(path, key),
        Host::Keyed(handle) => Pile::open_as_keyed(path, handle),
        Host::Switched { place, handle } => Pile::open_as_switched(path, place, handle),
    }
    .with_context(|| format!("open pile {}", path.display()))?;
    if let Err(error) = pile.refresh() {
        let close = pile.close();
        let mut failure = read_error(path, error);
        if let Err(close_error) = close {
            failure = failure.context(format!(
                "closing pile after failed refresh also failed: {close_error}"
            ));
        }
        return Err(failure);
    }
    Ok(pile)
}

/// Open and refresh an existing pile without automatic repair.
pub fn open_pile_strict(path: &Path) -> Result<Pile> {
    let mut pile = Pile::open(path).with_context(|| format!("open pile {}", path.display()))?;
    if let Err(error) = pile.refresh() {
        let close = pile.close();
        let mut failure = read_error(path, error);
        if let Err(close_error) = close {
            failure = failure.context(format!(
                "closing pile after failed refresh also failed: {close_error}"
            ));
        }
        return Err(failure);
    }
    Ok(pile)
}

fn read_error(path: &Path, error: ReadError) -> anyhow::Error {
    match error {
        ReadError::CorruptPile { valid_length } => anyhow!(
            "pile {} is corrupt at byte {valid_length}; refusing to auto-repair. \
             If and only if the tail is a genuinely torn write, repair it \
             explicitly with `trible pile amputate {}`",
            path.display(),
            path.display(),
        ),
        other => anyhow!("refresh pile {}: {other}", path.display()),
    }
}

/// Parse the ordinary faculty exact-descriptor syntax: 64 hex digits, with
/// optional `blake3:` prefix. Never derive a collection identity from a name.
pub fn parse_collection(
    text: &str,
) -> Result<triblespace::core::collection::records::CollectionHandle> {
    use triblespace::prelude::Inline;
    let text = text.trim().strip_prefix("blake3:").unwrap_or(text.trim());
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        anyhow::bail!(
            "collection must be one exact 64-hex descriptor handle, optionally prefixed blake3:"
        );
    }
    let mut bytes = [0u8; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16)?;
    }
    Ok(Inline::new(bytes))
}

/// An exact route for non-CLI callers such as the read-only examples. Missing
/// or invalid configuration is an error, never a private-root fallback.
pub fn configured_collection() -> Result<triblespace::core::collection::records::CollectionHandle> {
    let text = std::env::var("TRIBLESPACE_COLLECTION_ERP")
        .context("set TRIBLESPACE_COLLECTION_ERP to an exact existing ERP descriptor")?;
    parse_collection(&text)
}

/// Open the supplied native ERP descriptor in this same immutable observation
/// for either a legacy Ed25519 or keyed/switched ML-DSA-44 identity.
/// On keyed nodes, WRITE checks active ML-DSA-44 authority strictly and never
/// borrows the retained legacy key.
pub fn open_collection_as(
    snapshot: &PileSnapshot,
    handle: triblespace::core::collection::records::CollectionHandle,
    node: &NodeId,
    write: bool,
) -> Result<
    triblespace::core::collection::Collection<
        triblespace::core::blob::encodings::simplearchive::SimpleArchive,
    >,
> {
    let collection = faculties::collection_names::open_workspace_read_as(snapshot, node, handle)
        .context("open exact ERP descriptor")?;
    if write {
        faculties::collection_names::open_workspace_write_as(snapshot, node, handle)
            .context("durable signer is not admitted to WRITE the supplied ERP collection")?;
    }
    Ok(collection)
}

/// Commit `fragment` to `collection` using the active `NodeKey` (legacy
/// Ed25519 `CollectionCommit` or ML-DSA-44 `KeyedCommit`). Keyed writes verify
/// WRITE admission on a frozen snapshot before appending any bytes.
pub fn commit_as(
    pile: &mut Pile,
    collection: triblespace::core::collection::Collection<
        triblespace::core::blob::encodings::simplearchive::SimpleArchive,
    >,
    key: &NodeKey,
    fragment: Fragment,
) -> Result<Commit> {
    use triblespace::core::reactive::collection::Publisher;
    use triblespace::core::repo::SnapshotSource;
    let snapshot = pile.snapshot().context("freeze ERP pile before commit")?;
    faculties::collection_names::open_workspace_write_as(&snapshot, &key.id(), collection.handle())?;
    drop(snapshot);
    key.publish_batch(pile, collection, fragment)
        .map_err(|error| anyhow!("commit as ERP node key: {error}"))
}

/// Open the supplied native ERP descriptor in this same immutable observation.
/// The configured role binding selects the descriptor; its human name is not
/// authority. There is no registration, migration, rebind, or name fallback.
pub fn open_collection(
    snapshot: &PileSnapshot,
    handle: triblespace::core::collection::records::CollectionHandle,
    signer: &SigningKey,
    write: bool,
) -> Result<
    triblespace::core::collection::Collection<
        triblespace::core::blob::encodings::simplearchive::SimpleArchive,
    >,
> {
    open_collection_as(snapshot, handle, &NodeId::Legacy(signer.verifying_key()), write)
}

/// Explicit creation boundary used only by `init` and isolated test fixtures.
/// Returns the exact descriptor that subsequent operations must supply.
pub fn initialize_collection(
    pile_path: &Path,
    key_path: Option<&Path>,
) -> Result<triblespace::core::collection::records::CollectionHandle> {
    use triblespace::core::collection::policy::private_policy;
    let key = load_node_key(pile_path, key_path)?;
    let mut pile = open_pile_strict_as(pile_path, key.id().host())?;
    let result = match &key {
        NodeKey::Legacy(signer) => pile
            .collection("erp", private_policy(signer.verifying_key()))
            .map(|collection| collection.handle())
            .context("explicitly initialize private ERP descriptor"),
        NodeKey::Keyed(node) => {
            faculties::storage::Storage::register_keyed_private_named(
                &mut pile,
                "erp",
                node.public_key(),
            )
            .map(|collection| collection.handle())
            .context("explicitly initialize keyed private ERP descriptor")
        }
    };
    let close = pile.close().context("close initialized ERP pile");
    match (result, close) {
        (Ok(handle), Ok(())) => Ok(handle),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(close)) => {
            Err(error.context(format!("also failed closing pile: {close}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use triblespace::core::collection::{
        CollectionRead, CollectionRecord, CollectionRecordSelector, CollectionSnapshotExt,
    };
    use triblespace::core::metadata;
    use triblespace::core::repo::{KeyedCommitRead, SnapshotSource};
    use triblespace::core::signing::SCHEME_ML_DSA_44;
    use triblespace::prelude::*;

    #[test]
    fn typed_ml_dsa_44_access_initializes_commits_reads_and_refuses_outsider() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pile_path = dir.path().join("erp.pile");
        fs::File::create(&pile_path)?;
        let owner_key = dir.path().join("owner.key");
        let outsider_key = dir.path().join("outsider.key");
        let owner_signer = signing_key_file::init_typed(&owner_key, SCHEME_ML_DSA_44)?;
        let _outsider_signer = signing_key_file::init_typed(&outsider_key, SCHEME_ML_DSA_44)?;

        let handle = initialize_collection(&pile_path, Some(&owner_key))?;
        let key = load_node_key(&pile_path, Some(&owner_key))?;
        assert!(matches!(key, NodeKey::Keyed(_)));

        let mut pile = open_pile_strict_as(&pile_path, key.id().host())?;
        let snap = pile.snapshot()?;
        let col = open_collection_as(&snap, handle, &key.id(), true)?;
        drop(snap);

        let entry = genid();
        let committed = commit_as(
            &mut pile,
            col,
            &key,
            entity! { &entry @ metadata::name: "typed erp record" },
        )?;
        assert!(matches!(committed, Commit::Keyed(_)));
        pile.close()?;

        // Cold reopen: facts visible, exactly one verified ML-DSA-44 commit, zero legacy commits.
        let mut reopened = open_pile_strict_as(&pile_path, key.id().host())?;
        let snap = reopened.snapshot()?;
        let col = open_collection_as(&snap, handle, &key.id(), false)?;
        let facts: TribleSet = snap.collection(col)?.view()?;
        assert!(exists!(pattern!(&facts, [{ entry.id @ metadata::name: "typed erp record" }])));
        let selection = [CollectionRecordSelector::Collection(handle)]
            .into_iter()
            .collect();
        assert!(!snap
            .select_records(&selection)?
            .into_iter()
            .any(|record| matches!(record, CollectionRecord::Commit(_))));
        let keyed = snap.keyed_commits(handle)?;
        assert_eq!(keyed.len(), 1);
        keyed[0].verify(&snap)?;
        assert_eq!(keyed[0].public_key(), owner_signer.public_key().get_handle());
        reopened.close()?;

        // Outsider ML-DSA-44 key is refused for both READ and WRITE with zero bytes appended.
        let before = fs::read(&pile_path)?;
        let outsider = load_node_key(&pile_path, Some(&outsider_key))?;
        let mut out_pile = open_pile_strict_as(&pile_path, outsider.id().host())?;
        let out_snap = out_pile.snapshot()?;
        assert!(open_collection_as(&out_snap, handle, &outsider.id(), false).is_err());
        assert!(open_collection_as(&out_snap, handle, &outsider.id(), true).is_err());
        let raw_col = triblespace::core::collection::Collection::<
            triblespace::core::blob::encodings::simplearchive::SimpleArchive,
        >::open(&out_snap, handle)?;
        drop(out_snap);
        assert!(commit_as(
            &mut out_pile,
            raw_col,
            &outsider,
            entity! { metadata::name: "must not commit" },
        )
        .is_err());
        out_pile.close()?;
        assert_eq!(fs::read(&pile_path)?, before);
        Ok(())
    }
}
