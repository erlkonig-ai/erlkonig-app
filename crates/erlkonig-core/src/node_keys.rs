//! The node's key files across the /38 key switch.
//!
//! `trible pile signing-key switch` moves the node's legacy Ed25519 key from
//! `self.key` to `self.ed25519.key` and the prepared ML-DSA-44 key from
//! `self.key.next` to `self.key`. This module reads which of those layouts a
//! node's key directory holds, never by file name alone, and changes nothing:
//!
//! - **unswitched**: `self.key` is the untyped legacy Ed25519 key and neither
//!   other name exists. It signs pile content as it always has, runs resident
//!   work and MCP as before, and syncs on `/39` with that Ed25519 key as a
//!   typed `/39` endpoint and [`SyncAuthority::Legacy`].
//! - **switched**: `self.key` is a typed ML-DSA-44 key and `self.ed25519.key`
//!   the retained legacy Ed25519 key. The sync owner's `/39` endpoint, its keyed
//!   [`SyncAuthority`] and everything the node itself writes ([`NodeWriter`]:
//!   configuration, Spawn, health, telemetry, metrics, keyed ATTACH) are
//!   `self.key`. The retained key's public half is the node's placement name
//!   only. Faculties not yet on the keyed writer (goal 5924d7ad) still sign
//!   their own content with the retained secret, through faculties'
//!   compatibility path; the app hands them the typed key path, never the
//!   retained one. The retained key is never the peer's sync authority.
//! - **interrupted**: a switch was started and not finished
//!   (`self.key.next` still present, or `self.key` absent beside the other
//!   two). Resident work continues with the legacy Ed25519 key wherever the
//!   switch left it; `/39` sync refuses until the switch is finished or rolled
//!   back.
//!
//! A typed ML-DSA-44 `self.key` with no retained `self.ed25519.key` (a fresh
//! typed-only layout) is refused as a missing dependency of the legacy
//! content path: nothing is generated or substituted for it. Anything else
//! is refused.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use ed25519_dalek::{SigningKey, VerifyingKey};
use faculties::storage::{Author, Host, NodeId, SharedPile};
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::blob::Blob;
use triblespace::core::capability::keyed::Principal;
use triblespace::core::capability::{CapabilityResource, QuorumOutcome, capability_action};
use triblespace::core::collection::successor::{
    decide_authenticated_peer, decide_keyed_writer, keyed_private_descriptor,
    links_ml_dsa_44_quorum, quorum_binding,
};
use triblespace::core::collection::{
    ACTION_READ, ACTION_WRITE, Collection, CollectionHandle, CollectionStoreExt,
    KeyedCommitStoreExt,
};
use triblespace::core::repo::pile::Pile;
use triblespace::core::repo::{BlobStoreGet, BlobStorePut, KeyedProofRead, SnapshotSource};
use triblespace::core::signing::{SCHEME_ML_DSA_44, Signer, SigningPublicKey};
use triblespace::core::trible::{Fragment, TribleSet};
use triblespace::prelude::entity;
use triblespace::core::signing_key_file::switch::{NEXT_NAME, RETIRED_NAME};
use triblespace::core::signing_key_file::{self, LoadedKey};
use triblespace_net::host::SyncAuthority;

/// The switch command, as diagnostics name it.
pub const SWITCH: &str = "trible pile signing-key switch";

/// Which key layout a node's key directory holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyLayout {
    /// `self.key` is the untyped legacy Ed25519 key; no switch has started.
    Unswitched,
    /// `self.key` is the typed ML-DSA-44 key; `retained` is the legacy
    /// Ed25519 key the switch moved aside.
    Switched { retained: PathBuf },
    /// A switch is unfinished. `content` holds the legacy Ed25519 key.
    Interrupted { content: PathBuf, state: String },
}

impl KeyLayout {
    /// The legacy Ed25519 key file that signs pile content.
    pub fn content_key(&self, key: &Path) -> PathBuf {
        match self {
            Self::Unswitched => key.to_owned(),
            Self::Switched { retained } => retained.clone(),
            Self::Interrupted { content, .. } => content.clone(),
        }
    }
}

fn sibling(key: &Path, name: &str) -> PathBuf {
    key.with_file_name(name)
}

fn load(path: &Path) -> Result<Option<LoadedKey>> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(Some(signing_key_file::load_any(path)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(anyhow!("cannot inspect {}: {error}", path.display())),
    }
}

fn legacy(path: &Path, key: &Option<LoadedKey>) -> Result<()> {
    match key {
        Some(LoadedKey::Legacy(_)) => Ok(()),
        Some(LoadedKey::Typed(_)) => bail!(
            "{} is a typed key, not the retained legacy Ed25519 key the switch leaves there; \
             this key layout is refused and nothing was changed",
            path.display()
        ),
        None => unreachable!("only a present key is checked"),
    }
}

/// Read the layout of the node key directory holding `key` (`self.key`).
/// Nothing is written, created or moved.
pub fn classify(key: &Path) -> Result<KeyLayout> {
    let retained_path = sibling(key, RETIRED_NAME);
    let next_path = sibling(key, NEXT_NAME);
    let active = load(key)?;
    let retained = load(&retained_path)?;
    let next = load(&next_path)?;
    let interrupted = |content: &Path, state: &str| KeyLayout::Interrupted {
        content: content.to_owned(),
        state: state.to_owned(),
    };
    match (&active, &retained, &next) {
        (Some(LoadedKey::Legacy(_)), None, None) => Ok(KeyLayout::Unswitched),
        (Some(LoadedKey::Legacy(_)), _, _) => Ok(interrupted(
            key,
            &format!(
                "{} is still the legacy Ed25519 key, beside {}",
                key.display(),
                if retained.is_some() {
                    RETIRED_NAME
                } else {
                    NEXT_NAME
                }
            ),
        )),
        (None, Some(_), Some(_)) => {
            legacy(&retained_path, &retained)?;
            Ok(interrupted(
                &retained_path,
                &format!("{} is absent between the two moves", key.display()),
            ))
        }
        (Some(LoadedKey::Typed(signer)), _, _) if signer.scheme() == SCHEME_ML_DSA_44 => {
            match (&retained, &next) {
                (Some(_), None) => {
                    legacy(&retained_path, &retained)?;
                    Ok(KeyLayout::Switched {
                        retained: retained_path,
                    })
                }
                (Some(_), Some(_)) => {
                    legacy(&retained_path, &retained)?;
                    Ok(interrupted(
                        &retained_path,
                        &format!("{} is still present", next_path.display()),
                    ))
                }
                (None, _) => bail!(
                    "{} is a typed ML-DSA-44 key, and no retained legacy Ed25519 key {} is beside \
                     it: the app's legacy content path (node pile commits, workspace and \
                     delivery writes) depends on that key until the keyed writer exists. \
                     Nothing was generated or substituted; restore the retained key, or \
                     provision the node through {SWITCH}",
                    key.display(),
                    retained_path.display()
                ),
            }
        }
        (Some(LoadedKey::Typed(_)), _, _) => bail!(
            "{} is a typed key of a scheme a node does not run as; refused, nothing was changed",
            key.display()
        ),
        (None, _, _) => bail!(
            "node key {} is absent{}; refused, nothing was created",
            key.display(),
            if retained.is_some() || next.is_some() {
                " and the switch's other names do not form a known state"
            } else {
                ""
            }
        ),
    }
}

/// The legacy Ed25519 key file that signs the node's pile content, for any
/// layout the app runs with.
pub fn content_key(key: &Path) -> Result<PathBuf> {
    Ok(classify(key)?.content_key(key))
}

/// The key path a node's faculties Storage is given: the typed `self.key`
/// on a switched node (faculties reads the retained key beside it for its
/// compatibility path), the legacy key wherever it is otherwise.
pub fn storage_key(key: &Path) -> Result<PathBuf> {
    Ok(match classify(key)? {
        KeyLayout::Switched { .. } => key.to_owned(),
        layout => layout.content_key(key),
    })
}

/// What a node itself writes as: its configuration, Spawn's placement
/// records, health, telemetry, metrics and maintenance.
///
/// An unswitched node (and an interrupted switch, wherever it left the
/// legacy key) writes exactly as before with its Ed25519 key. A switched node
/// writes keyed COMMITs and keyed ATTACHes as its typed ML-DSA-44 `self.key`,
/// each only after WRITE was decided Met for that key on the exact
/// destination; nothing it writes through this type is signed with Ed25519.
#[derive(Clone)]
pub enum NodeWriter {
    Legacy(SigningKey),
    Keyed(KeyedWriter),
}

/// A switched node's writer: the typed key, and the retained key's public
/// half as its placement name. The retained secret is not held.
#[derive(Clone)]
pub struct KeyedWriter {
    signer: Arc<Signer>,
    public: Blob<SigningPublicKey>,
    place: VerifyingKey,
}

impl KeyedWriter {
    /// Refuses any scheme but ML-DSA-44.
    pub fn new(signer: Signer, place: VerifyingKey) -> Result<Self> {
        if signer.scheme() != SCHEME_ML_DSA_44 {
            bail!("a switched node writes as an ML-DSA-44 key");
        }
        let public = signer.public_key();
        Ok(Self {
            signer: Arc::new(signer),
            public,
            place,
        })
    }

    pub fn signer(&self) -> &Arc<Signer> {
        &self.signer
    }

    /// The canonical public key blob, from which the keyed configuration and
    /// keyed private descriptors are derived.
    pub fn public_key(&self) -> &Blob<SigningPublicKey> {
        &self.public
    }

    /// H, the active /38 identity: the key blob's handle.
    pub fn handle(&self) -> Principal {
        self.public.get_handle()
    }
}

impl From<SigningKey> for NodeWriter {
    fn from(key: SigningKey) -> Self {
        Self::Legacy(key)
    }
}

impl From<&SigningKey> for NodeWriter {
    fn from(key: &SigningKey) -> Self {
        Self::Legacy(key.clone())
    }
}

impl From<&NodeWriter> for NodeId {
    fn from(writer: &NodeWriter) -> Self {
        writer.id()
    }
}

impl From<&NodeWriter> for NodeWriter {
    fn from(writer: &NodeWriter) -> Self {
        writer.clone()
    }
}

/// The configuration facts of the node `id` as `snapshot` admits them: its
/// legacy configuration, or a switched node's keyed successor.
pub fn config_facts<S>(id: &NodeId, snapshot: &S) -> Result<TribleSet>
where
    S: triblespace::core::repo::StoreRead,
{
    use triblespace::core::collection::selection;
    match id {
        NodeId::Legacy(key) => Ok(selection::config_facts(snapshot, *key)?),
        NodeId::Keyed { .. } => Ok(selection::keyed_config_facts(snapshot, id.config_handle()?)?),
    }
}

/// Whether the node `id` may WRITE `collection` in `snapshot`, as the writer
/// it is: legacy WRITE admission, or keyed WRITE decided for H.
pub fn writes<S>(id: &NodeId, snapshot: &S, collection: Collection<SimpleArchive>) -> Result<bool>
where
    S: triblespace::core::repo::StoreSnapshot
        + BlobStoreGet
        + triblespace::core::repo::CapabilityProofRead
        + KeyedProofRead,
{
    match id {
        NodeId::Legacy(key) => Ok(collection.writer_is_admitted(snapshot, *key)?),
        NodeId::Keyed { public, .. } => {
            let proofs = snapshot
                .keyed_proofs(CapabilityResource::from(collection.handle()))
                .map_err(|error| anyhow!("read keyed proofs: {error}"))?;
            Ok(
                decide_keyed_writer(snapshot, collection.handle(), public.get_handle(), &proofs)
                    == QuorumOutcome::Met,
            )
        }
    }
}

/// Representation-agnostic WRITE admission for `id` on any descriptor `handle`
/// whose facts are already loaded (for example a derived collection whose
/// encoding is not `SimpleArchive`).
pub fn writes_handle<S>(
    id: &NodeId,
    snapshot: &S,
    handle: CollectionHandle,
    facts: &TribleSet,
    legacy_proofs: &[triblespace::core::capability::CapabilityProof],
) -> Result<bool>
where
    S: triblespace::core::repo::StoreSnapshot + BlobStoreGet + KeyedProofRead,
{
    match id {
        NodeId::Legacy(key) => {
            use triblespace::core::collection::{
                ACTION_WRITE, collection_action_is_admitted_by_descriptor,
            };
            Ok(matches!(
                collection_action_is_admitted_by_descriptor(
                    snapshot,
                    handle,
                    facts,
                    None,
                    ACTION_WRITE,
                    *key,
                    legacy_proofs,
                ),
                QuorumOutcome::Met
            ))
        }
        NodeId::Keyed { public, .. } => {
            let proofs = snapshot
                .keyed_proofs(CapabilityResource::from(handle))
                .map_err(|error| anyhow!("read keyed proofs: {error}"))?;
            Ok(
                decide_keyed_writer(snapshot, handle, public.get_handle(), &proofs)
                    == QuorumOutcome::Met,
            )
        }
    }
}

/// READ admission for the node `id` on `handle`: `Some(true)` admitted,
/// `Some(false)` refused, `None` undecidable from what is here. A switched
/// node decides a keyed descriptor for H, and reads a legacy one as its
/// retained public key, the historical subject legacy READ policies name
/// (it signs nothing); with no retained key a legacy descriptor is refused.
pub fn reads<S>(
    id: &NodeId,
    snapshot: &S,
    handle: CollectionHandle,
    legacy_proofs: &[triblespace::core::capability::CapabilityProof],
) -> Result<Option<bool>>
where
    S: triblespace::core::repo::StoreSnapshot + BlobStoreGet + KeyedProofRead,
{
    use triblespace::core::collection::collection_reader_is_admitted_by;
    let decided = |outcome: QuorumOutcome| match outcome {
        QuorumOutcome::Met => Some(true),
        QuorumOutcome::Unmet => Some(false),
        QuorumOutcome::Undefined(_) => None,
    };
    match id {
        NodeId::Legacy(key) => Ok(decided(collection_reader_is_admitted_by(
            snapshot,
            handle,
            *key,
            legacy_proofs,
        )?)),
        NodeId::Keyed { public, place } => {
            let facts: TribleSet = snapshot
                .get(handle)
                .map_err(|error| anyhow!("read the descriptor: {error:?}"))?;
            // The fold's own predicate: a linked quorum binding, however
            // malformed, makes a successor, decided for H only.
            if !links_ml_dsa_44_quorum(&facts) {
                let Some(place) = place else {
                    return Ok(Some(false));
                };
                return Ok(decided(collection_reader_is_admitted_by(
                    snapshot,
                    handle,
                    *place,
                    legacy_proofs,
                )?));
            }
            let proofs = snapshot
                .keyed_proofs(CapabilityResource::from(handle))
                .map_err(|error| anyhow!("read keyed proofs: {error}"))?;
            Ok(match decide_authenticated_peer(
                snapshot,
                handle,
                public.get_handle(),
                ACTION_READ,
                &proofs,
            ) {
                QuorumOutcome::Met => Some(true),
                QuorumOutcome::Unmet => Some(false),
                QuorumOutcome::Undefined(_) => None,
            })
        }
    }
}

impl NodeWriter {
    /// Read the writer of the node key directory holding `key` by what its
    /// files hold ([`classify`]). Nothing is created or moved.
    pub fn load(key: &Path) -> Result<Self> {
        match classify(key)? {
            KeyLayout::Unswitched => Ok(Self::Legacy(signing_key_file::load_existing(key)?)),
            KeyLayout::Interrupted { content, .. } => {
                Ok(Self::Legacy(signing_key_file::load_existing(&content)?))
            }
            KeyLayout::Switched { retained } => {
                let LoadedKey::Typed(signer) = signing_key_file::load_any(key)? else {
                    bail!("{} changed while it was read", key.display());
                };
                let place = signing_key_file::load_existing(&retained)
                    .with_context(|| format!("load retained key {}", retained.display()))?
                    .verifying_key();
                Ok(Self::Keyed(KeyedWriter::new(signer, place)?))
            }
        }
    }

    /// Share the active signer with a faculty borrowing the open store.
    pub(crate) fn faculty_key(&self) -> Result<faculties::storage::NodeKey> {
        use faculties::storage::{KeyedNode, NodeKey};
        Ok(match self {
            Self::Legacy(key) => NodeKey::Legacy(key.clone()),
            Self::Keyed(key) => NodeKey::Keyed(KeyedNode::new(key.signer.clone(), Some(key.place))?),
        })
    }

    /// Legacy fixtures which seed data directly before a switch.
    #[cfg(test)]
    pub(crate) fn compat_signer(&self) -> Result<SigningKey> {
        match self {
            Self::Legacy(key) => Ok(key.clone()),
            Self::Keyed(_) => bail!("a switched writer has no legacy signer"),
        }
    }

    pub fn keyed(&self) -> Option<&KeyedWriter> {
        match self {
            Self::Legacy(_) => None,
            Self::Keyed(keyed) => Some(keyed),
        }
    }

    /// The placement name: the legacy key, or the retained key's public
    /// half on a switched node. A name only; it grants nothing.
    pub fn place(&self) -> VerifyingKey {
        match self {
            Self::Legacy(key) => key.verifying_key(),
            Self::Keyed(keyed) => keyed.place,
        }
    }

    /// The node's identity without its secret.
    pub fn id(&self) -> NodeId {
        match self {
            Self::Legacy(key) => NodeId::Legacy(key.verifying_key()),
            Self::Keyed(keyed) => NodeId::Keyed {
                public: keyed.public.clone(),
                place: Some(keyed.place),
            },
        }
    }

    /// The host the node's one opened pile believes.
    pub fn host(&self) -> Host {
        self.id().host()
    }

    pub fn author(&self) -> Author {
        self.id().author()
    }

    /// The node id status, `config_inspect` and health report: the legacy
    /// key, or H on a switched node, never the retained key.
    pub fn node_id(&self) -> String {
        match self {
            Self::Legacy(key) => hex::encode(key.verifying_key().as_bytes()),
            Self::Keyed(keyed) => hex::encode(keyed.handle().raw),
        }
    }

    /// The node's own configuration collection.
    pub fn config_handle(&self) -> Result<CollectionHandle> {
        self.id().config_handle()
    }

    /// The node's configuration facts as `snapshot` admits them.
    pub fn config_facts<S>(&self, snapshot: &S) -> Result<TribleSet>
    where
        S: triblespace::core::repo::StoreRead,
    {
        config_facts(&self.id(), snapshot)
    }

    /// Open the node's pile as its host: the legacy key's MERGEs and
    /// ATTACHes, or H's keyed ATTACHes only.
    pub fn open_pile(&self, path: &Path) -> Result<Pile> {
        match self {
            Self::Legacy(key) => faculties::storage::open_pile_strict_as(path, key.verifying_key()),
            Self::Keyed(keyed) => {
                faculties::storage::open_pile_strict_as_keyed(path, keyed.handle())
            }
        }
    }

    /// The READ and WRITE bindings of a collection private to this node:
    /// the legacy `private_policy`, or one ML-DSA-44 quorum binding per action
    /// with the node's own key as the only root.
    pub fn private_bindings(&self) -> Result<Fragment> {
        match self {
            Self::Legacy(key) => {
                Ok(faculties::collection_names::private_policy(key.verifying_key()).fragment())
            }
            Self::Keyed(keyed) => {
                let read = quorum_binding(
                    entity! { capability_action: ACTION_READ },
                    [keyed.public.clone()],
                    1,
                )
                .map_err(|error| anyhow!("keyed READ binding: {error}"))?;
                let write = quorum_binding(
                    entity! { capability_action: ACTION_WRITE },
                    [keyed.public.clone()],
                    1,
                )
                .map_err(|error| anyhow!("keyed WRITE binding: {error}"))?;
                Ok(read + write)
            }
        }
    }

    /// Build READ and WRITE quorum bindings for a newly minted collection on
    /// either a keyed ML-DSA-44 or legacy Ed25519 node.
    ///
    /// Rejects empty roots, duplicate roots, out-of-range thresholds, missing
    /// resident public key blobs (keyed), or quorum sets omitting this node.
    pub fn quorum_bindings<S>(&self, snapshot: &S, roots: &[String], threshold: u32) -> Result<Fragment>
    where
        S: BlobStoreGet,
    {
        if roots.is_empty() {
            bail!("quorum requires at least one root identity");
        }
        match self {
            Self::Legacy(key) => {
                let own = key.verifying_key();
                let mut seen = std::collections::BTreeSet::new();
                let mut keys = Vec::with_capacity(roots.len());
                for raw in roots {
                    let vk = crate::workspace_sharing::public_identity(raw)
                        .with_context(|| format!("invalid legacy quorum root {raw:?}"))?;
                    if !seen.insert(vk.to_bytes()) {
                        bail!("duplicate quorum root {raw}");
                    }
                    keys.push(vk);
                }
                if !seen.contains(&own.to_bytes()) {
                    bail!(
                        "quorum roots must include this node's own identity {}",
                        hex::encode(own.to_bytes())
                    );
                }
                let count = u32::try_from(keys.len()).unwrap_or(u32::MAX);
                if threshold == 0 || threshold > count {
                    bail!(
                        "quorum threshold {threshold} must be between 1 and {}",
                        keys.len()
                    );
                }
                let read = triblespace::core::collection::AdmissionPolicy::quorum(
                    keys.clone(),
                    threshold,
                    None,
                )
                .map_err(|error| anyhow!("legacy READ quorum policy: {error}"))?;
                let write =
                    triblespace::core::collection::AdmissionPolicy::quorum(keys, threshold, None)
                        .map_err(|error| anyhow!("legacy WRITE quorum policy: {error}"))?;
                Ok(triblespace::core::collection::CollectionPolicy::new(read, write).fragment())
            }
            Self::Keyed(keyed) => {
                let own = keyed.handle();
                let mut seen = std::collections::BTreeSet::new();
                let mut blobs = Vec::with_capacity(roots.len());
                for raw in roots {
                    let principal = crate::workspace_sharing::keyed_principal(raw)
                        .with_context(|| format!("invalid keyed quorum root {raw:?}"))?;
                    if !seen.insert(principal.raw) {
                        bail!("duplicate quorum root {raw}");
                    }
                    let blob = if principal == own {
                        keyed.public.clone()
                    } else {
                        snapshot
                            .get::<Blob<SigningPublicKey>, SigningPublicKey>(principal)
                            .map_err(|error| {
                                anyhow!(
                                    "quorum root public key blob {} is not resident locally: {error:?}",
                                    hex::encode(principal.raw)
                                )
                            })?
                    };
                    blobs.push(blob);
                }
                if !seen.contains(&own.raw) {
                    bail!(
                        "quorum roots must include this node's own identity {}",
                        hex::encode(own.raw)
                    );
                }
                let count = u32::try_from(blobs.len()).unwrap_or(u32::MAX);
                if threshold == 0 || threshold > count {
                    bail!(
                        "quorum threshold {threshold} must be between 1 and {}",
                        blobs.len()
                    );
                }
                let read = quorum_binding(
                    entity! { capability_action: ACTION_READ },
                    blobs.iter().cloned(),
                    threshold,
                )
                .map_err(|error| anyhow!("keyed READ quorum binding: {error}"))?;
                let write = quorum_binding(
                    entity! { capability_action: ACTION_WRITE },
                    blobs,
                    threshold,
                )
                .map_err(|error| anyhow!("keyed WRITE quorum binding: {error}"))?;
                Ok(read + write)
            }
        }
    }

    /// Open (registering it) the collection named `name` private to this node.
    pub fn private_collection(
        &self,
        pile: &mut SharedPile,
        name: &str,
    ) -> Result<Collection<SimpleArchive>> {
        match self {
            Self::Legacy(key) => Ok(pile.collection(
                name,
                faculties::collection_names::private_policy(key.verifying_key()),
            )?),
            Self::Keyed(keyed) => {
                let descriptor = keyed_private_descriptor(name, &keyed.public)
                    .map_err(|error| anyhow!("build the keyed {name} descriptor: {error}"))?;
                pile.register_collection::<SimpleArchive>(descriptor)
                    .map_err(|error| anyhow!("register the keyed {name} collection: {error:?}"))
            }
        }
    }

    /// Whether this node may WRITE `collection` ([`writes`]).
    pub fn writes<S>(&self, snapshot: &S, collection: Collection<SimpleArchive>) -> Result<bool>
    where
        S: triblespace::core::repo::StoreSnapshot
            + BlobStoreGet
            + triblespace::core::repo::CapabilityProofRead
            + KeyedProofRead,
    {
        writes(&self.id(), snapshot, collection)
    }

    /// READ admission for this node on `handle` ([`reads`]).
    pub fn reads<S>(
        &self,
        snapshot: &S,
        handle: CollectionHandle,
        legacy_proofs: &[triblespace::core::capability::CapabilityProof],
    ) -> Result<Option<bool>>
    where
        S: triblespace::core::repo::StoreSnapshot + BlobStoreGet + KeyedProofRead,
    {
        reads(&self.id(), snapshot, handle, legacy_proofs)
    }

    /// Sign `fragment` into `collection` as the node. Legacy: the legacy
    /// COMMIT, as before. Keyed: the node's key blob is stored (a first write
    /// has not stored it yet), WRITE is decided for H on a fresh snapshot of
    /// the exact destination, and only a Met decision appends a keyed COMMIT;
    /// a refusal or missing evidence appends nothing.
    pub fn commit(
        &self,
        pile: &mut SharedPile,
        collection: Collection<SimpleArchive>,
        fragment: Fragment,
    ) -> Result<()> {
        match self {
            Self::Legacy(key) => {
                pile.commit(collection, key, fragment)?;
                Ok(())
            }
            Self::Keyed(keyed) => {
                pile.put::<SigningPublicKey, _>(keyed.public.clone())
                    .map_err(|error| anyhow!("store the node's public key blob: {error:?}"))?;
                let snapshot = pile
                    .snapshot()
                    .context("freeze WRITE evidence for a keyed commit")?;
                let proofs = snapshot
                    .keyed_proofs(CapabilityResource::from(collection.handle()))
                    .map_err(|error| anyhow!("read the collection's keyed proofs: {error:?}"))?;
                match decide_keyed_writer(&snapshot, collection.handle(), keyed.handle(), &proofs)
                {
                    QuorumOutcome::Met => {}
                    outcome => bail!(
                        "collection {} does not admit this node's typed key {} to WRITE \
                         ({outcome:?}); nothing was appended",
                        hex::encode(collection.handle().raw),
                        hex::encode(keyed.handle().raw)
                    ),
                }
                drop(snapshot);
                pile.commit_keyed_fragment(collection, &keyed.signer, fragment)
                    .map(|_| ())
                    .map_err(|error| anyhow!("keyed commit as the node: {error}"))
            }
        }
    }
}

/// The `/39` endpoint identity and sync authority of a node with a settled
/// key layout (`Unswitched` legacy Ed25519 or `Switched` ML-DSA-44).
///
/// An interrupted switch is explicitly refused naming what is left to do;
/// a typed-only layout with no retained Ed25519 key is refused by [`classify`].
/// On a switched node the retained Ed25519 key is never returned as an authority.
pub fn sync_identity(key: &Path) -> Result<(iroh_base::Identity, SyncAuthority)> {
    match classify(key)? {
        KeyLayout::Unswitched => {
            let loaded = signing_key_file::load_any(key)?;
            let authority = match &loaded {
                LoadedKey::Legacy(signing) => SyncAuthority::Legacy(signing.verifying_key()),
                LoadedKey::Typed(_) => bail!("{} changed while it was read", key.display()),
            };
            let identity = triblespace_net::identity::sync_identity_of_loaded(key, loaded)?;
            if *identity.endpoint_id().as_bytes() != authority.principal() {
                bail!(
                    "{}: /39 endpoint identity does not match its legacy sync authority",
                    key.display()
                );
            }
            Ok((identity, authority))
        }
        KeyLayout::Switched { .. } => {
            let LoadedKey::Typed(signer) = signing_key_file::load_any(key)? else {
                bail!("{} changed while it was read", key.display());
            };
            let authority = SyncAuthority::keyed(&signer.public_key())
                .map_err(|error| anyhow!("{}: no keyed sync authority: {error}", key.display()))?;
            let identity =
                triblespace_net::identity::sync_identity_of_loaded(key, LoadedKey::Typed(signer))?;
            if *identity.endpoint_id().as_bytes() != authority.principal() {
                bail!(
                    "{}: /39 endpoint identity does not match its keyed sync authority",
                    key.display()
                );
            }
            Ok((identity, authority))
        }
        KeyLayout::Interrupted { state, .. } => bail!(
            "the key switch beside {} is unfinished ({state}): /39 sync starts only once \
             `{SWITCH} run` has finished it or it was rolled back. Resident work continues \
             with the legacy Ed25519 key",
            key.display()
        ),
    }
}

/// Verify that the node's writer, `/39` endpoint identity, and sync/grant
/// authority all agree on the exact same key before starting sync or
/// publishing health/telemetry.
pub fn verify_sync_binding(
    writer: &NodeWriter,
    identity: &iroh_base::Identity,
    authority: &SyncAuthority,
) -> Result<()> {
    let expected = match writer {
        NodeWriter::Legacy(signing) => SyncAuthority::Legacy(signing.verifying_key()),
        NodeWriter::Keyed(keyed) => SyncAuthority::keyed(keyed.public_key())
            .map_err(|error| anyhow!("keyed sync authority: {error}"))?,
    };
    if *authority != expected {
        bail!(
            "the /39 sync authority does not match the key this node writes as ({}); \
             restart the node after the key directory settles",
            writer.node_id()
        );
    }
    if *identity.endpoint_id().as_bytes() != expected.principal() {
        bail!(
            "the /39 endpoint identity does not match the key this node writes as ({}); \
             restart the node after the key directory settles",
            writer.node_id()
        );
    }
    Ok(())
}

/// Test fixtures only: give a freshly prepared node the finished switch
/// layout (state 5), the retained Ed25519 key beside a new typed
/// ML-DSA-44 `self.key`. Never used to provision a real node.
#[cfg(test)]
pub(crate) fn switched_fixture(key: &Path) {
    std::fs::rename(key, sibling(key, RETIRED_NAME)).unwrap();
    signing_key_file::init_typed(key, SCHEME_ML_DSA_44).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use triblespace::core::signing::SCHEME_ML_DSA_44;

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn an_unswitched_node_syncs_as_typed_ed25519_with_legacy_authority() {
        let dir = dir();
        let key = dir.path().join("self.key");
        let legacy = signing_key_file::init(&key).unwrap();
        assert_eq!(classify(&key).unwrap(), KeyLayout::Unswitched);
        assert_eq!(content_key(&key).unwrap(), key);
        let writer = NodeWriter::load(&key).unwrap();
        let (identity, authority) = sync_identity(&key).unwrap();
        assert_eq!(
            authority,
            SyncAuthority::Legacy(legacy.verifying_key()),
            "an unswitched node uses its legacy Ed25519 authority on /39"
        );
        assert_eq!(*identity.endpoint_id().as_bytes(), authority.principal());
        assert_ne!(
            identity.endpoint_id().as_bytes(),
            legacy.verifying_key().as_bytes(),
            "/39 endpoint id is the typed Ed25519 key handle, never raw key bytes"
        );
        verify_sync_binding(&writer, &identity, &authority).unwrap();
    }

    #[test]
    fn verify_sync_binding_refuses_mismatched_writer_endpoint_or_authority() {
        let dir = dir();
        let key_a = dir.path().join("a.key");
        let key_b = dir.path().join("b.key");
        let _ = signing_key_file::init(&key_a).unwrap();
        let _ = signing_key_file::init(&key_b).unwrap();
        let writer_a = NodeWriter::load(&key_a).unwrap();
        let (id_a, auth_a) = sync_identity(&key_a).unwrap();
        let (id_b, auth_b) = sync_identity(&key_b).unwrap();
        verify_sync_binding(&writer_a, &id_a, &auth_a).unwrap();
        assert!(verify_sync_binding(&writer_a, &id_b, &auth_a).is_err());
        assert!(verify_sync_binding(&writer_a, &id_a, &auth_b).is_err());
        assert!(verify_sync_binding(&writer_a, &id_b, &auth_b).is_err());
    }

    #[test]
    fn a_switched_node_syncs_as_its_typed_key_and_signs_content_with_the_retained_one() {
        let dir = dir();
        let key = dir.path().join("self.key");
        let retained = dir.path().join(RETIRED_NAME);
        let legacy = signing_key_file::init(&retained).unwrap();
        let typed = signing_key_file::init_typed(&key, SCHEME_ML_DSA_44).unwrap();
        assert_eq!(
            classify(&key).unwrap(),
            KeyLayout::Switched {
                retained: retained.clone()
            }
        );
        assert_eq!(content_key(&key).unwrap(), retained);
        assert_eq!(
            signing_key_file::load_existing(&content_key(&key).unwrap())
                .unwrap()
                .verifying_key(),
            legacy.verifying_key()
        );
        let (identity, authority) = sync_identity(&key).unwrap();
        assert_eq!(
            *identity.endpoint_id().as_bytes(),
            signing_key_file::signer_handle(&typed)
        );
        assert_eq!(
            authority,
            SyncAuthority::keyed(&typed.public_key()).unwrap(),
            "the peer's authority is the typed key, never the retained Ed25519 one"
        );
    }

    #[test]
    fn a_typed_only_node_is_a_missing_legacy_dependency_not_an_unswitched_one() {
        let dir = dir();
        let key = dir.path().join("self.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44).unwrap();
        let refusal = format!("{:#}", classify(&key).unwrap_err());
        assert!(refusal.contains("legacy content path"), "{refusal}");
        assert!(refusal.contains("Nothing was generated"), "{refusal}");
        assert!(!dir.path().join(RETIRED_NAME).exists());
    }

    /// READ agrees with the fold on what a keyed successor is: a linked
    /// binding tagged as an ML-DSA-44 quorum makes one, however malformed,
    /// even beside a legacy READ policy naming the retained key, so the
    /// retained key is not what reads it. An unlinked tag counts for nothing.
    #[test]
    fn reads_decides_a_linked_malformed_quorum_binding_for_h_and_ignores_an_unlinked_tag() {
        use triblespace::core::collection::successor::KIND_ML_DSA_44_QUORUM;
        use triblespace::core::collection::{
            AdmissionPolicy, CollectionPolicy, CollectionStoreExt, descriptor,
        };
        let dir = dir();
        let path = dir.path().join("self.pile");
        std::fs::File::create(&path).unwrap();
        let retained = SigningKey::from_bytes(&[41; 32]).verifying_key();
        let typed = Signer::ml_dsa_44_from_seed(&[42; 32]).unwrap();
        let id = NodeId::Keyed {
            public: typed.public_key(),
            place: Some(retained),
        };
        let policy = CollectionPolicy::new(
            AdmissionPolicy::direct(retained),
            AdmissionPolicy::direct(retained),
        );
        let tag = || entity! { triblespace::core::metadata::tag: KIND_ML_DSA_44_QUORUM };
        let mut pile = Pile::open(&path).unwrap();
        let malformed = pile
            .register_collection::<SimpleArchive>(descriptor::named_with_policies::<SimpleArchive>(
                "malformed linked binding",
                policy.fragment() + tag(),
            ))
            .unwrap()
            .handle();
        let control = pile
            .register_collection::<SimpleArchive>(
                descriptor::named_with_policies::<SimpleArchive>("unlinked tag", policy.fragment())
                    + tag(),
            )
            .unwrap()
            .handle();
        let snapshot = pile.snapshot().unwrap();
        assert_ne!(
            reads(&id, &snapshot, malformed, &[]).unwrap(),
            Some(true),
            "a linked quorum binding was read as the retained key"
        );
        assert_eq!(reads(&id, &snapshot, control, &[]).unwrap(), Some(true));
        drop(snapshot);
        pile.close().unwrap();
    }

    #[test]
    fn an_interrupted_switch_is_its_own_state() {
        let dir = dir();
        let key = dir.path().join("self.key");
        let retained = dir.path().join(RETIRED_NAME);
        let next = dir.path().join(NEXT_NAME);
        signing_key_file::init(&key).unwrap();
        signing_key_file::init_typed(&next, SCHEME_ML_DSA_44).unwrap();
        // State 1: the old key still active, the new one prepared.
        let layout = classify(&key).unwrap();
        assert!(
            matches!(&layout, KeyLayout::Interrupted { content, .. } if *content == key),
            "{layout:?}"
        );
        // State 3: the old key moved aside, the new one not yet in place.
        std::fs::rename(&key, &retained).unwrap();
        let layout = classify(&key).unwrap();
        assert!(
            matches!(&layout, KeyLayout::Interrupted { content, .. } if *content == retained),
            "{layout:?}"
        );
        let refusal = format!("{:#}", sync_identity(&key).unwrap_err());
        assert!(
            refusal.contains("unfinished") && refusal.contains("switch run"),
            "{refusal}"
        );
        assert!(!refusal.contains("untyped legacy"), "{refusal}");
        // State 4: the new typed key is in place, but self.key.next was not removed.
        std::fs::copy(&next, &key).unwrap();
        let layout = classify(&key).unwrap();
        assert!(
            matches!(&layout, KeyLayout::Interrupted { content, .. } if *content == retained),
            "{layout:?}"
        );
        let refusal = format!("{:#}", sync_identity(&key).unwrap_err());
        assert!(
            refusal.contains("unfinished") && refusal.contains("switch run"),
            "{refusal}"
        );
    }
}
