//! Owner-mediated native import of an external read-only pile's collection into
//! an admitted destination collection, preserving exact committed `(data, metadata)`
//! pairs and their transitive blob closure, plus read-only post-sync closure
//! inspection on any peer without the external pile file.

use super::*;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use triblespace::core::blob::{Blob, Bytes};
use triblespace::core::blob::encodings::UnknownBlob;
use triblespace::core::blob::encodings::simplearchive::{CanonicalTribles, SimpleArchive};
use triblespace::core::collection::held::HeldRead;
use triblespace::core::collection::migration::{self, CommitPair, Scope};
use triblespace::core::collection::records::{KeyedCommit, KeyedCommitVerificationError};
use triblespace::core::collection::{
    Collection, CollectionHandle, CollectionRead, CollectionRecordSelector,
};
use triblespace::core::inline::encodings::hash::Handle;
use triblespace::core::repo::pile::{Pile, PileFile, PileSnapshot};
use triblespace::core::repo::{
    BlobStoreGet, BlobStorePut, KeyedCommitRead, KeyedCommitStore, SnapshotSource,
};
use triblespace::core::signing::{SigningPublicKey, SigningSignature};

const MAX_REPORTED_COMMIT_PAIRS: usize = 256;

fn unknown_handle(raw: [u8; 32]) -> Inline<Handle<UnknownBlob>> {
    Inline::new(raw)
}

fn format_handle(raw: [u8; 32]) -> String {
    format!("blake3:{}", hex::encode(raw))
}

/// Deterministic digest over a canonical sorted set of `(data, metadata)` commit pairs.
pub(crate) fn commit_pairs_digest(pairs: &BTreeSet<CommitPair>) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"erlkonig/collection-commit-pairs/v1\0");
    hasher.update(&(pairs.len() as u64).to_le_bytes());
    for (data, metadata) in pairs {
        hasher.update(&data.raw);
        hasher.update(&metadata.raw);
    }
    format!("blake3:{}", hasher.finalize().to_hex())
}

/// Deterministic digest over a canonical sorted set of 32-byte blob handles.
pub(crate) fn closure_blobs_digest(handles: &BTreeSet<[u8; 32]>) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"erlkonig/collection-blob-closure/v1\0");
    hasher.update(&(handles.len() as u64).to_le_bytes());
    for raw in handles {
        hasher.update(raw);
    }
    format!("blake3:{}", hasher.finalize().to_hex())
}

/// Return a collection handle guaranteed not to appear in `avoid`, so
/// `migration::survey` / `survey_keyed` surveys `avoid` strictly as sources.
fn sentinel_not_in(avoid: &[CollectionHandle]) -> CollectionHandle {
    let mut byte = 0u8;
    loop {
        let candidate = CollectionHandle::new([byte; 32]);
        if !avoid.contains(&candidate) {
            return candidate;
        }
        byte = byte.wrapping_add(1);
    }
}

/// Unix `(dev, ino)` file identity used to refuse reopening the owner's own pile.
#[cfg(unix)]
pub(crate) fn file_identity(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(unix)]
pub(crate) fn same_backing_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    file_identity(a) == file_identity(b)
}

#[cfg(not(unix))]
pub(crate) fn same_backing_file(_a: &std::fs::Metadata, _b: &std::fs::Metadata) -> bool {
    false
}

/// Exact transitive blob closure walked from a set of `(data, metadata)` commit pairs.
/// Matches `triblespace_core::collection::held`'s 32-byte aligned word scan over every
/// reachable resident blob so sync held sets and external imports agree byte-for-byte.
#[derive(Clone, Debug)]
pub(crate) struct BlobClosure {
    pub(crate) handles: BTreeSet<[u8; 32]>,
    pub(crate) total_bytes: u64,
    pub(crate) unresident_archives: usize,
    pub(crate) invalid_archives: usize,
    pub(crate) unreadable_blobs: usize,
    pub(crate) commit_pairs_digest: String,
    pub(crate) closure_blobs_digest: String,
}

fn check_cancelled(cancelled: &AtomicBool, label: &str) -> Result<()> {
    if cancelled.load(Ordering::Acquire) {
        bail!("{label} cancelled");
    }
    Ok(())
}

pub(crate) fn collect_blob_closure(
    snapshot: &PileSnapshot,
    pairs: &BTreeSet<CommitPair>,
) -> Result<BlobClosure> {
    collect_blob_closure_cancellable(snapshot, pairs, &AtomicBool::new(false))
}

pub(crate) fn collect_blob_closure_cancellable(
    snapshot: &PileSnapshot,
    pairs: &BTreeSet<CommitPair>,
    cancelled: &AtomicBool,
) -> Result<BlobClosure> {
    check_cancelled(cancelled, "blob closure walk")?;
    let mut seeds: BTreeSet<Inline<Handle<SimpleArchive>>> = BTreeSet::new();
    for &(data, metadata) in pairs {
        seeds.insert(data.into());
        seeds.insert(metadata);
    }

    let mut unresident_archives = 0usize;
    let mut invalid_archives = 0usize;
    let mut unreadable_blobs = 0usize;
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();

    for archive in seeds {
        check_cancelled(cancelled, "blob closure walk")?;
        if !snapshot
            .contains_blob(archive)
            .map_err(|error| anyhow::anyhow!("check archive residency: {error:?}"))?
        {
            unresident_archives += 1;
            continue;
        }
        if snapshot
            .get::<View<CanonicalTribles>, SimpleArchive>(archive)
            .is_err()
        {
            invalid_archives += 1;
        }
        if visited.insert(archive.raw) {
            queue.push_back(archive.raw);
        }
    }

    let mut handles = BTreeSet::new();
    let mut total_bytes = 0u64;
    while let Some(raw) = queue.pop_front() {
        check_cancelled(cancelled, "blob closure walk")?;
        let Ok(body) = snapshot.get::<Bytes, UnknownBlob>(unknown_handle(raw)) else {
            unreadable_blobs += 1;
            continue;
        };
        handles.insert(raw);
        total_bytes = total_bytes.saturating_add(body.len() as u64);
        for chunk in body.as_ref().chunks_exact(32) {
            let child: [u8; 32] = chunk.try_into().expect("32-byte chunk");
            if !visited.contains(&child)
                && snapshot
                    .contains_blob(unknown_handle(child))
                    .map_err(|error| anyhow::anyhow!("check child blob residency: {error:?}"))?
            {
                visited.insert(child);
                queue.push_back(child);
            }
        }
    }

    let commit_pairs_digest = commit_pairs_digest(pairs);
    let closure_blobs_digest = closure_blobs_digest(&handles);
    Ok(BlobClosure {
        handles,
        total_bytes,
        unresident_archives,
        invalid_archives,
        unreadable_blobs,
        commit_pairs_digest,
        closure_blobs_digest,
    })
}

fn open_external_read_only(
    source_path: &Path,
    owner_meta: &std::fs::Metadata,
) -> Result<PileSnapshot> {
    if !source_path.is_absolute() {
        bail!("source_pile must be an absolute path");
    }
    let file = PileFile::open_read_only(source_path)
        .with_context(|| format!("open external pile read-only {}", source_path.display()))?;
    let source_meta = file
        .backing_file_metadata()
        .with_context(|| format!("stat external pile {}", source_path.display()))?;
    if same_backing_file(owner_meta, &source_meta) {
        bail!(
            "source_pile {} is this node's own pile; use local carry tools instead of external import",
            source_path.display()
        );
    }
    let mut pile = Pile::with_host(file, None);
    let snapshot = pile.snapshot().map_err(anyhow::Error::from);
    let closed = pile.close().context("close external read-only pile");
    match (snapshot, closed) {
        (Ok(snapshot), Ok(())) => Ok(snapshot),
        (Ok(_), Err(close)) => Err(close),
        (Err(error), closed) => Err(with_close_error(error, closed)),
    }
}

/// Inspect existing commits in `destination` on `dest_snap` for admission health
/// and which pairs `writer` has already signed.
struct DestinationState {
    admitted: BTreeSet<CommitPair>,
    signer_held: BTreeSet<CommitPair>,
    signer_undecided: BTreeSet<CommitPair>,
    target_unavailable: usize,
    target_undecided: usize,
    target_unresident_archives: usize,
}

fn inspect_destination_state(
    dest_snap: &PileSnapshot,
    destination: CollectionHandle,
    signer: &faculties::storage::NodeId,
) -> Result<DestinationState> {
    let sentinel = sentinel_not_in(&[destination]);
    let target_survey = match signer {
        faculties::storage::NodeId::Keyed { .. } => {
            migration::survey_keyed(dest_snap, &[destination], sentinel, None)
                .map_err(|error| anyhow::anyhow!("survey keyed destination: {error}"))?
        }
        faculties::storage::NodeId::Legacy(_) => {
            migration::survey(dest_snap, &[destination], sentinel, None)
                .map_err(|error| anyhow::anyhow!("survey legacy destination: {error:?}"))?
        }
    };
    let admitted = target_survey.carried(Scope::Admitted);
    let target_unavailable = target_survey.source_unavailable();
    let target_undecided = target_survey.source_undecided().len();
    let target_unresident_archives = migration::unresident(dest_snap, &admitted)
        .map_err(|error| anyhow::anyhow!("check destination archive residency: {error:?}"))?;

    let mut signer_held = BTreeSet::new();
    let mut signer_undecided = BTreeSet::new();
    match signer {
        faculties::storage::NodeId::Keyed { public, .. } => {
            let my_handle = public.get_handle();
            for commit in dest_snap
                .keyed_commits(destination)
                .map_err(|error| anyhow::anyhow!("read destination keyed commits: {error:?}"))?
            {
                if commit.public_key() != my_handle {
                    continue;
                }
                let pair = (commit.data(), commit.metadata());
                match commit.verify(dest_snap) {
                    Ok(()) => {
                        signer_held.insert(pair);
                    }
                    Err(
                        KeyedCommitVerificationError::KeyUnavailable
                        | KeyedCommitVerificationError::SignatureUnavailable,
                    ) => {
                        signer_undecided.insert(pair);
                    }
                    Err(_) => {}
                }
            }
            for held in &signer_held {
                signer_undecided.remove(held);
            }
        }
        faculties::storage::NodeId::Legacy(my_vk) => {
            let my_bytes = my_vk.to_bytes();
            let selectors = BTreeSet::from([CollectionRecordSelector::Foundations(destination)]);
            for record in dest_snap
                .select_records(&selectors)
                .map_err(|error| anyhow::anyhow!("read destination legacy commits: {error:?}"))?
            {
                if let triblespace::core::collection::CollectionRecord::Commit(commit) = record
                    && commit.public_key().raw == my_bytes
                    && let Some(pair) = migration::carried_pair(&commit)
                {
                    signer_held.insert(pair);
                }
            }
        }
    }

    Ok(DestinationState {
        admitted,
        signer_held,
        signer_undecided,
        target_unavailable,
        target_undecided,
        target_unresident_archives,
    })
}

/// Structured dry-run / apply audit receipt for [`NodeStore::import_external_collection`].
#[derive(Clone, Debug)]
pub(crate) struct ExternalImportReport {
    pub(crate) applied: bool,
    pub(crate) source_collection: CollectionHandle,
    pub(crate) destination: CollectionHandle,
    pub(crate) admitted_pairs: usize,
    pub(crate) carried_net_new: usize,
    pub(crate) already_in_target: usize,
    pub(crate) unadmitted_skipped: usize,
    pub(crate) source_invalid_signatures: usize,
    pub(crate) source_unavailable: usize,
    pub(crate) source_undecided: usize,
    pub(crate) unresident_source_archives: usize,
    pub(crate) invalid_source_archives: usize,
    pub(crate) unreadable_source_blobs: usize,
    pub(crate) target_unavailable: usize,
    pub(crate) target_undecided: usize,
    pub(crate) target_signer_undecided: usize,
    pub(crate) target_unresident_archives: usize,
    pub(crate) closure_blob_count: usize,
    pub(crate) closure_blob_bytes: u64,
    pub(crate) already_resident_blobs: usize,
    pub(crate) missing_in_destination_blobs: usize,
    pub(crate) missing_in_destination_bytes: u64,
    pub(crate) copied_blob_count: usize,
    pub(crate) copied_blob_bytes: u64,
    pub(crate) commit_pairs_digest: String,
    pub(crate) closure_blobs_digest: String,
    pub(crate) commit_pairs: Vec<CommitPair>,
    pub(crate) commit_pairs_truncated: bool,
    pub(crate) missing_after: Option<usize>,
    pub(crate) outstanding_after: Option<usize>,
    pub(crate) missing_blobs_after: Option<usize>,
    pub(crate) attached_views_settled: Option<bool>,
    pub(crate) blockers: Vec<String>,
}

/// Precomputed read-only analysis of an external pile's collection against one
/// frozen owner snapshot, reusable without holding the node mutex during dry-run.
pub(crate) struct PreparedExternalImport {
    pub(crate) source_snapshot: PileSnapshot,
    pub(crate) source_collection: CollectionHandle,
    pub(crate) destination: CollectionHandle,
    pub(crate) source_admitted: BTreeSet<CommitPair>,
    pub(crate) net_new: BTreeSet<CommitPair>,
    pub(crate) already_in_target: usize,
    pub(crate) unadmitted_skipped: usize,
    pub(crate) source_invalid_signatures: usize,
    pub(crate) source_unavailable: usize,
    pub(crate) source_undecided: usize,
    pub(crate) target_unavailable: usize,
    pub(crate) target_undecided: usize,
    pub(crate) target_signer_undecided: usize,
    pub(crate) target_unresident_archives: usize,
    pub(crate) closure: BlobClosure,
    pub(crate) already_resident_blobs: usize,
    pub(crate) missing_in_destination_blobs: usize,
    pub(crate) missing_in_destination_bytes: u64,
    pub(crate) blockers: Vec<String>,
}

impl PreparedExternalImport {
    pub(crate) fn into_dry_run_report(self) -> ExternalImportReport {
        let total_pairs = self.source_admitted.len();
        let commit_pairs_truncated = total_pairs > MAX_REPORTED_COMMIT_PAIRS;
        let commit_pairs = self
            .source_admitted
            .into_iter()
            .take(MAX_REPORTED_COMMIT_PAIRS)
            .collect();
        ExternalImportReport {
            applied: false,
            source_collection: self.source_collection,
            destination: self.destination,
            admitted_pairs: total_pairs,
            carried_net_new: self.net_new.len(),
            already_in_target: self.already_in_target,
            unadmitted_skipped: self.unadmitted_skipped,
            source_invalid_signatures: self.source_invalid_signatures,
            source_unavailable: self.source_unavailable,
            source_undecided: self.source_undecided,
            unresident_source_archives: self.closure.unresident_archives,
            invalid_source_archives: self.closure.invalid_archives,
            unreadable_source_blobs: self.closure.unreadable_blobs,
            target_unavailable: self.target_unavailable,
            target_undecided: self.target_undecided,
            target_signer_undecided: self.target_signer_undecided,
            target_unresident_archives: self.target_unresident_archives,
            closure_blob_count: self.closure.handles.len(),
            closure_blob_bytes: self.closure.total_bytes,
            already_resident_blobs: self.already_resident_blobs,
            missing_in_destination_blobs: self.missing_in_destination_blobs,
            missing_in_destination_bytes: self.missing_in_destination_bytes,
            copied_blob_count: 0,
            copied_blob_bytes: 0,
            commit_pairs_digest: self.closure.commit_pairs_digest,
            closure_blobs_digest: self.closure.closure_blobs_digest,
            commit_pairs,
            commit_pairs_truncated,
            missing_after: None,
            outstanding_after: None,
            missing_blobs_after: None,
            attached_views_settled: None,
            blockers: self.blockers,
        }
    }
}

pub(crate) fn prepare_external_import(
    dest_snap: &PileSnapshot,
    owner_meta: &std::fs::Metadata,
    signer: &faculties::storage::NodeId,
    source_pile: &Path,
    source_collection: CollectionHandle,
    destination: CollectionHandle,
) -> Result<PreparedExternalImport> {
    prepare_external_import_cancellable(
        dest_snap,
        owner_meta,
        signer,
        source_pile,
        source_collection,
        destination,
        &AtomicBool::new(false),
    )
}

pub(crate) fn prepare_external_import_cancellable(
    dest_snap: &PileSnapshot,
    owner_meta: &std::fs::Metadata,
    signer: &faculties::storage::NodeId,
    source_pile: &Path,
    source_collection: CollectionHandle,
    destination: CollectionHandle,
    cancelled: &AtomicBool,
) -> Result<PreparedExternalImport> {
    check_cancelled(cancelled, "external collection import")?;
    let discovery = crate::workspace::Discovery::from_snapshot(dest_snap.clone(), signer.clone());
    let choice = discovery.select_root(destination)?;
    if !choice.read {
        bail!(
            "this node is not admitted to READ destination collection {}; refusing before import",
            format_handle(destination.raw)
        );
    }
    let dest_col = Collection::<SimpleArchive>::open(dest_snap, destination).map_err(|error| {
        anyhow::anyhow!(
            "destination collection {} is not an openable SimpleArchive collection: {error:?}",
            format_handle(destination.raw)
        )
    })?;
    if !crate::node_keys::writes(signer, dest_snap, dest_col)? {
        bail!(
            "this node's writer is not admitted to WRITE destination collection {}",
            format_handle(destination.raw)
        );
    }

    let source_snapshot = open_external_read_only(source_pile, owner_meta)?;
    let source_sentinel = sentinel_not_in(&[source_collection]);
    let source_survey =
        migration::survey_keyed(&source_snapshot, &[source_collection], source_sentinel, None)
            .map_err(|error| anyhow::anyhow!("survey external source collection: {error}"))?;

    let policy_readable = source_survey
        .sources()
        .first()
        .is_some_and(|s| s.policy_readable());
    let source_invalid_signatures: usize = source_survey
        .sources()
        .iter()
        .map(|s| s.invalid_signatures())
        .sum();
    let source_unavailable = source_survey.source_unavailable();
    let source_undecided = source_survey.source_undecided().len();
    let unadmitted_skipped = source_survey.unadmitted().len();
    let source_admitted = source_survey.carried(Scope::Admitted);

    let closure = collect_blob_closure_cancellable(&source_snapshot, &source_admitted, cancelled)?;
    check_cancelled(cancelled, "external collection import")?;
    let dest_state = inspect_destination_state(dest_snap, destination, signer)?;

    let already_in_target = source_admitted
        .iter()
        .filter(|pair| dest_state.admitted.contains(*pair))
        .count();
    let net_new: BTreeSet<CommitPair> = source_admitted
        .iter()
        .copied()
        .filter(|pair| {
            !dest_state.signer_held.contains(pair) && !dest_state.signer_undecided.contains(pair)
        })
        .collect();
    let target_signer_undecided = source_admitted
        .iter()
        .filter(|pair| {
            dest_state.signer_undecided.contains(*pair) && !dest_state.signer_held.contains(*pair)
        })
        .count();

    let mut already_resident_blobs = 0usize;
    let mut missing_in_destination_blobs = 0usize;
    let mut missing_in_destination_bytes = 0u64;
    for &raw in &closure.handles {
        check_cancelled(cancelled, "external collection import")?;
        let h = unknown_handle(raw);
        if dest_snap
            .contains_blob(h)
            .map_err(|error| anyhow::anyhow!("check destination blob residency: {error:?}"))?
        {
            already_resident_blobs += 1;
        } else {
            missing_in_destination_blobs += 1;
            if let Some(info) = source_snapshot
                .blob_info(h)
                .map_err(|error| anyhow::anyhow!("stat external blob: {error:?}"))?
            {
                missing_in_destination_bytes =
                    missing_in_destination_bytes.saturating_add(info.length);
            }
        }
    }

    let mut blockers = Vec::new();
    if !policy_readable {
        blockers.push(format!(
            "source collection {} has an unreadable WRITE policy in {}",
            format_handle(source_collection.raw),
            source_pile.display()
        ));
    }
    if source_unavailable > 0 {
        blockers.push(format!(
            "{source_unavailable} keyed source commit(s) await detached key/signature blobs"
        ));
    }
    if source_undecided > 0 {
        blockers.push(format!(
            "{source_undecided} keyed source pair(s) have undecided writer admission"
        ));
    }
    if closure.unresident_archives > 0 {
        blockers.push(format!(
            "{} source commit archive blob(s) are not resident in {}",
            closure.unresident_archives,
            source_pile.display()
        ));
    }
    if closure.invalid_archives > 0 {
        blockers.push(format!(
            "{} source commit archive blob(s) failed canonical SimpleArchive validation",
            closure.invalid_archives
        ));
    }
    if closure.unreadable_blobs > 0 {
        blockers.push(format!(
            "{} source closure blob(s) failed integrity verification or could not be read",
            closure.unreadable_blobs
        ));
    }
    if dest_state.target_unavailable > 0 {
        blockers.push(format!(
            "{} existing destination commit(s) await detached key/signature blobs",
            dest_state.target_unavailable
        ));
    }
    if dest_state.target_undecided > 0 {
        blockers.push(format!(
            "{} existing destination pair(s) have undecided writer admission",
            dest_state.target_undecided
        ));
    }
    if target_signer_undecided > 0 {
        blockers.push(format!(
            "{target_signer_undecided} destination claim(s) by this signer await detached key/signature blobs"
        ));
    }
    if dest_state.target_unresident_archives > 0 {
        blockers.push(format!(
            "{} existing destination commit archive blob(s) are not resident locally",
            dest_state.target_unresident_archives
        ));
    }

    Ok(PreparedExternalImport {
        source_snapshot,
        source_collection,
        destination,
        source_admitted,
        net_new,
        already_in_target,
        unadmitted_skipped,
        source_invalid_signatures,
        source_unavailable,
        source_undecided,
        target_unavailable: dest_state.target_unavailable,
        target_undecided: dest_state.target_undecided,
        target_signer_undecided,
        target_unresident_archives: dest_state.target_unresident_archives,
        closure,
        already_resident_blobs,
        missing_in_destination_blobs,
        missing_in_destination_bytes,
        blockers,
    })
}

/// Copy every closure blob not yet resident in `dest_pile` from `prepared.source_snapshot`,
/// flushing before returning. Runs without holding `NodeStore`'s outer mutex so concurrent
/// `config_inspect` calls stay responsive across multi-gigabyte model transfers.
pub(crate) fn stage_missing_closure_blobs(
    dest_pile: &mut faculties::storage::SharedPile,
    prepared: &PreparedExternalImport,
) -> Result<(usize, u64)> {
    stage_missing_closure_blobs_cancellable(dest_pile, prepared, &AtomicBool::new(false))
}

pub(crate) fn stage_missing_closure_blobs_cancellable(
    dest_pile: &mut faculties::storage::SharedPile,
    prepared: &PreparedExternalImport,
    cancelled: &AtomicBool,
) -> Result<(usize, u64)> {
    check_cancelled(cancelled, "external collection import")?;
    if !prepared.blockers.is_empty() {
        bail!(
            "cannot import external collection {} into {}: {}",
            format_handle(prepared.source_collection.raw),
            format_handle(prepared.destination.raw),
            prepared.blockers.join("; ")
        );
    }
    let dest_snap = dest_pile.snapshot()?;
    let mut copied_blob_count = 0usize;
    let mut copied_blob_bytes = 0u64;
    for &raw in &prepared.closure.handles {
        check_cancelled(cancelled, "external collection import")?;
        let h = unknown_handle(raw);
        if dest_snap
            .contains_blob(h)
            .map_err(|error| anyhow::anyhow!("check destination blob residency: {error:?}"))?
        {
            continue;
        }
        let body: Bytes = prepared
            .source_snapshot
            .get::<Bytes, UnknownBlob>(h)
            .map_err(|error| {
                anyhow::anyhow!(
                    "read external blob {} during import: {error:?}",
                    format_handle(raw)
                )
            })?;
        let len = body.len() as u64;
        let written = dest_pile
            .put::<UnknownBlob, _>(Blob::<UnknownBlob>::new(body))
            .map_err(|error| {
                anyhow::anyhow!(
                    "write imported blob {} to owner pile: {error:?}",
                    format_handle(raw)
                )
            })?;
        if written.raw != raw {
            bail!(
                "imported blob handle mismatch: expected {}, got {}",
                format_handle(raw),
                format_handle(written.raw)
            );
        }
        copied_blob_count += 1;
        copied_blob_bytes = copied_blob_bytes.saturating_add(len);
    }
    drop(dest_snap);
    check_cancelled(cancelled, "external collection import")?;
    if copied_blob_count > 0 {
        dest_pile
            .flush()
            .context("flush imported closure blobs before appending commits")?;
    }
    Ok((copied_blob_count, copied_blob_bytes))
}

/// Verify destination health and compute net-new `(data, metadata)` commits against
/// one live snapshot without holding `NodeStore`'s outer mutex or the MCP worker.
pub(crate) fn precheck_live_destination_cancellable(
    dest_snap: &PileSnapshot,
    prepared: &PreparedExternalImport,
    signer: &faculties::storage::NodeId,
    cancelled: &AtomicBool,
) -> Result<BTreeSet<CommitPair>> {
    check_cancelled(cancelled, "external collection import")?;
    if !prepared.blockers.is_empty() {
        bail!(
            "cannot import external collection {} into {}: {}",
            format_handle(prepared.source_collection.raw),
            format_handle(prepared.destination.raw),
            prepared.blockers.join("; ")
        );
    }
    let live_dest = inspect_destination_state(dest_snap, prepared.destination, signer)?;
    check_cancelled(cancelled, "external collection import")?;
    if live_dest.target_unavailable > 0
        || live_dest.target_undecided > 0
        || live_dest.target_unresident_archives > 0
    {
        bail!(
            "destination collection {} became incomplete before apply (unavailable={}, undecided={}, unresident_archives={})",
            format_handle(prepared.destination.raw),
            live_dest.target_unavailable,
            live_dest.target_undecided,
            live_dest.target_unresident_archives
        );
    }
    let net_new: BTreeSet<CommitPair> = prepared
        .source_admitted
        .iter()
        .copied()
        .filter(|pair| {
            !live_dest.signer_held.contains(pair) && !live_dest.signer_undecided.contains(pair)
        })
        .collect();
    let signer_undecided_live = prepared
        .source_admitted
        .iter()
        .filter(|pair| {
            live_dest.signer_undecided.contains(*pair) && !live_dest.signer_held.contains(*pair)
        })
        .count();
    if signer_undecided_live > 0 {
        bail!(
            "{signer_undecided_live} destination claim(s) by this signer await detached key/signature blobs"
        );
    }
    Ok(net_new)
}

/// Complete post-commit completeness verification, closure residency check,
/// archive validation, and bounded `Succinct` + `Rank9` attached-view warm-up
/// without holding `NodeStore`'s outer mutex or the single MCP worker.
pub(crate) fn finalize_external_import_cancellable(
    dest_pile: &mut faculties::storage::SharedPile,
    writer: &NodeWriter,
    post_snap: PileSnapshot,
    prepared: PreparedExternalImport,
    staged_blobs: (usize, u64),
    carried_count: usize,
    cancelled: &AtomicBool,
) -> Result<ExternalImportReport> {
    check_cancelled(cancelled, "external collection import finalization")?;
    let (copied_blob_count, copied_blob_bytes) = staged_blobs;
    let target_hex = hex::encode(prepared.destination.raw);
    let import_prefix = format!(
        "{copied_blob_count} blob(s) ({copied_blob_bytes} B) and {carried_count} commit(s) were already appended to destination blake3:{target_hex}"
    );

    // Phase 3: Post-import completeness proof on the post-commit snapshot.
    let post_dest = inspect_destination_state(&post_snap, prepared.destination, &writer.id())
        .with_context(|| format!("post-import destination survey failed ({import_prefix})"))?;
    check_cancelled(cancelled, "external collection import finalization")?;
    let missing_after = prepared
        .source_admitted
        .iter()
        .filter(|pair| !post_dest.admitted.contains(*pair))
        .count();
    let outstanding_after = prepared
        .source_admitted
        .iter()
        .filter(|pair| !post_dest.signer_held.contains(*pair))
        .count();
    if missing_after != 0 || outstanding_after != 0 {
        bail!(
            "post-import completeness proof failed for destination blake3:{target_hex}: \
             missing={missing_after}, outstanding={outstanding_after} ({import_prefix})"
        );
    }
    let mut missing_blobs_after = 0usize;
    for &raw in &prepared.closure.handles {
        check_cancelled(cancelled, "external collection import finalization")?;
        if !post_snap
            .contains_blob(unknown_handle(raw))
            .map_err(|error| {
                anyhow::anyhow!(
                    "verify imported blob residency ({import_prefix}): {error:?}"
                )
            })?
        {
            missing_blobs_after += 1;
        }
    }
    if missing_blobs_after != 0 {
        bail!(
            "post-import blob closure check failed for destination blake3:{target_hex}: \
             {missing_blobs_after} closure blob(s) missing ({import_prefix})"
        );
    }
    for &(data, metadata) in &prepared.source_admitted {
        check_cancelled(cancelled, "external collection import finalization")?;
        let data_handle: Inline<Handle<SimpleArchive>> = data.into();
        for archive in [data_handle, metadata] {
            let _: View<CanonicalTribles> = post_snap.get(archive).with_context(|| {
                format!(
                    "validate imported archive {} in blake3:{target_hex} ({import_prefix})",
                    format_handle(archive.raw)
                )
            })?;
        }
    }
    let target_col =
        Collection::<SimpleArchive>::open(&post_snap, prepared.destination).map_err(|error| {
            anyhow::anyhow!(
                "reopen destination blake3:{target_hex} after import ({import_prefix}): {error:?}"
            )
        })?;
    drop(post_snap);

    // Phase 4: Bounded attached-view warm-up (`Succinct` + `Rank9`) so
    // indexed readers can immediately query the imported graph without
    // blocking indefinitely on unrelated backlog.
    check_cancelled(cancelled, "external collection import finalization")?;
    let (succinct, rank9) = faculties::storage::attach_fact_indexes(dest_pile, target_col)
        .with_context(|| {
            format!(
                "attach fact indexes for destination blake3:{target_hex} ({import_prefix})"
            )
        })?;
    let mut attached_targets = vec![succinct.handle(), rank9.handle()];
    let config_facts = writer.config_facts(&dest_pile.snapshot()?)?;
    crate::runtime::retain_maintained(&config_facts, &mut attached_targets);
    attached_targets.sort_unstable();
    attached_targets.dedup();
    let attached_views_settled = if attached_targets.is_empty() {
        true
    } else {
        let driver = crate::runtime::maintenance_driver(
            attached_targets
                .into_iter()
                .map(trible::maintenance::Target::Handle),
        )
        .with_context(|| {
            format!(
                "build attached view upkeep driver for blake3:{target_hex} ({import_prefix})"
            )
        })?;
        let upkeep_target_hex = target_hex.clone();
        let upkeep_note = import_prefix.clone();
        let run_upkeep = move |pile: &mut faculties::storage::SharedPile,
                               writer: &NodeWriter|
              -> Result<bool> {
            run_attached_view_upkeep(
                pile,
                writer,
                driver,
                4,
                false,
                &upkeep_target_hex,
                &upkeep_note,
            )
        };
        let settled = if tokio::runtime::Handle::try_current().is_ok() {
            let pile = &mut *dest_pile;
            std::thread::scope(|scope| {
                scope
                    .spawn(move || run_upkeep(pile, writer))
                    .join()
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "external import view upkeep thread panicked ({import_prefix})"
                        )
                    })?
            })?
        } else {
            run_upkeep(dest_pile, writer)?
        };
        dest_pile
            .flush()
            .with_context(|| format!("flush imported attached views ({import_prefix})"))?;
        settled
    };

    let total_pairs = prepared.source_admitted.len();
    let commit_pairs_truncated = total_pairs > MAX_REPORTED_COMMIT_PAIRS;
    let commit_pairs = prepared
        .source_admitted
        .into_iter()
        .take(MAX_REPORTED_COMMIT_PAIRS)
        .collect();

    Ok(ExternalImportReport {
        applied: true,
        source_collection: prepared.source_collection,
        destination: prepared.destination,
        admitted_pairs: total_pairs,
        carried_net_new: carried_count,
        already_in_target: prepared.already_in_target,
        unadmitted_skipped: prepared.unadmitted_skipped,
        source_invalid_signatures: prepared.source_invalid_signatures,
        source_unavailable: prepared.source_unavailable,
        source_undecided: prepared.source_undecided,
        unresident_source_archives: prepared.closure.unresident_archives,
        invalid_source_archives: prepared.closure.invalid_archives,
        unreadable_source_blobs: prepared.closure.unreadable_blobs,
        target_unavailable: prepared.target_unavailable,
        target_undecided: prepared.target_undecided,
        target_signer_undecided: prepared.target_signer_undecided,
        target_unresident_archives: prepared.target_unresident_archives,
        closure_blob_count: prepared.closure.handles.len(),
        closure_blob_bytes: prepared.closure.total_bytes,
        already_resident_blobs: prepared.already_resident_blobs,
        missing_in_destination_blobs: prepared.missing_in_destination_blobs,
        missing_in_destination_bytes: prepared.missing_in_destination_bytes,
        copied_blob_count,
        copied_blob_bytes,
        commit_pairs_digest: prepared.closure.commit_pairs_digest,
        closure_blobs_digest: prepared.closure.closure_blobs_digest,
        commit_pairs,
        commit_pairs_truncated,
        missing_after: Some(missing_after),
        outstanding_after: Some(outstanding_after),
        missing_blobs_after: Some(missing_blobs_after),
        attached_views_settled: Some(attached_views_settled),
        blockers: Vec::new(),
    })
}

impl NodeStore {
    pub(crate) fn backing_file_metadata(&self) -> Result<std::fs::Metadata> {
        self.pile
            .with_pile(|pile| pile.backing_file_metadata())
            .context("stat owner pile backing file")
    }

    /// Small live-authorized commit critical section for external import:
    /// checks cancellation, `config_changed`, live destination READ/WRITE
    /// admission, signs and appends `net_new` commits, flushes, and returns
    /// the post-commit snapshot plus a cloned `NodeWriter` so all broad
    /// verification and index warm-up stay off the node mutex and MCP worker.
    pub(crate) fn commit_prepared_external_import(
        &mut self,
        expected: &ConfigView,
        prepared: &PreparedExternalImport,
        net_new: &BTreeSet<CommitPair>,
        staged_blobs: (usize, u64),
        cancelled: &AtomicBool,
    ) -> Result<(usize, PileSnapshot, NodeWriter)> {
        check_cancelled(cancelled, "external collection import")?;
        if !prepared.blockers.is_empty() {
            bail!(
                "cannot import external collection {} into {}: {}",
                format_handle(prepared.source_collection.raw),
                format_handle(prepared.destination.raw),
                prepared.blockers.join("; ")
            );
        }
        if self.config_changed(expected)? {
            bail!("node configuration changed before external import; call config_inspect and retry");
        }
        let dest_snap = self.pile.snapshot()?;
        let discovery =
            crate::workspace::Discovery::from_snapshot(dest_snap.clone(), self.writer.id());
        let choice = discovery.select_root(prepared.destination)?;
        if !choice.read {
            bail!(
                "this node is not admitted to READ destination collection {}; refusing before import",
                format_handle(prepared.destination.raw)
            );
        }
        let dest_col =
            Collection::<SimpleArchive>::open(&dest_snap, prepared.destination).map_err(|error| {
                anyhow::anyhow!(
                    "destination collection {} is not an openable SimpleArchive collection: {error:?}",
                    format_handle(prepared.destination.raw)
                )
            })?;
        if !self.writer.writes(&dest_snap, dest_col)? {
            bail!(
                "this node's writer is not admitted to WRITE destination collection {}",
                format_handle(prepared.destination.raw)
            );
        }
        drop(dest_snap);
        check_cancelled(cancelled, "external collection import")?;

        let (copied_blob_count, copied_blob_bytes) = staged_blobs;
        let carried_count = match &self.writer {
            NodeWriter::Keyed(keyed) => {
                if !net_new.is_empty() {
                    self.pile
                        .put::<SigningPublicKey, _>(keyed.signer().public_key())
                        .map_err(|error| {
                            anyhow::anyhow!("store keyed external import public key: {error:?}")
                        })?;
                    for &(data, metadata) in net_new {
                        let (commit, _, signature) = KeyedCommit::sign(
                            keyed.signer(),
                            prepared.destination,
                            data,
                            metadata,
                        )
                        .map_err(|error| {
                            anyhow::anyhow!("sign keyed external import commit: {error}")
                        })?;
                        self.pile
                            .put::<SigningSignature, _>(signature)
                            .map_err(|error| {
                                anyhow::anyhow!("store keyed external import signature: {error:?}")
                            })?;
                        self.pile
                            .insert_keyed_commit(&commit)
                            .map_err(|error| {
                                anyhow::anyhow!("insert keyed external import claim: {error:?}")
                            })?;
                    }
                }
                net_new.len()
            }
            NodeWriter::Legacy(signing_key) => {
                migration::carry(&mut self.pile, prepared.destination, signing_key, net_new)
                    .map_err(|error| {
                        anyhow::anyhow!("carry legacy external import commits: {error:?}")
                    })?
            }
        };
        let target_hex = hex::encode(prepared.destination.raw);
        let import_prefix = format!(
            "{copied_blob_count} blob(s) ({copied_blob_bytes} B) and {carried_count} commit(s) were already appended to destination blake3:{target_hex}"
        );
        self.pile
            .flush()
            .with_context(|| format!("flush imported commits ({import_prefix})"))?;
        let post_snap = self
            .pile
            .snapshot()
            .with_context(|| format!("post-import snapshot failed ({import_prefix})"))?;
        Ok((carried_count, post_snap, self.writer.clone()))
    }

    /// Apply a pre-validated external collection import synchronously (for direct
    /// non-HTTP callers). HTTP callers run precheck, blob staging, commit, and
    /// finalization through the off-worker `PendingWork` path so neither the single
    /// MCP worker nor `NodeStore`'s mutex is held during broad scans or warm-up.
    pub(crate) fn apply_external_import(
        &mut self,
        expected: &ConfigView,
        prepared: PreparedExternalImport,
        staged_blobs: (usize, u64),
    ) -> Result<ExternalImportReport> {
        let never = AtomicBool::new(false);
        let (extra_count, extra_bytes) =
            stage_missing_closure_blobs_cancellable(&mut self.pile, &prepared, &never)?;
        let total_staged = (
            staged_blobs.0 + extra_count,
            staged_blobs.1.saturating_add(extra_bytes),
        );
        let live_snap = self.pile.snapshot()?;
        let net_new = precheck_live_destination_cancellable(
            &live_snap,
            &prepared,
            &self.writer.id(),
            &never,
        )?;
        drop(live_snap);
        let (carried_count, post_snap, writer) = self.commit_prepared_external_import(
            expected,
            &prepared,
            &net_new,
            total_staged,
            &never,
        )?;
        finalize_external_import_cancellable(
            &mut self.pile,
            &writer,
            post_snap,
            prepared,
            total_staged,
            carried_count,
            &never,
        )
    }
}

/// Read-only post-sync residency, blob-closure, held-set, and Rank9 index
/// inspection for a named set of `(data, metadata)` commit pairs inside one
/// readable collection on this node's frozen snapshot. Never mutates the pile
/// and never materializes unrelated commits in the collection.
#[derive(Clone, Debug)]
pub(crate) struct CollectionClosureInspection {
    pub(crate) collection: CollectionHandle,
    pub(crate) requested_pairs: usize,
    pub(crate) admitted_pairs: usize,
    pub(crate) missing_commit_pairs: Vec<CommitPair>,
    pub(crate) collection_unavailable: usize,
    pub(crate) collection_undecided: usize,
    pub(crate) unresident_archives: usize,
    pub(crate) invalid_archives: usize,
    pub(crate) unreadable_blobs: usize,
    pub(crate) closure_blob_count: usize,
    pub(crate) closure_blob_bytes: u64,
    pub(crate) commit_pairs_digest: String,
    pub(crate) closure_blobs_digest: String,
    pub(crate) rank9_available: bool,
    pub(crate) indexed_requested_commits: usize,
    pub(crate) uncovered_requested_commits: usize,
    pub(crate) held_set_ready: bool,
    pub(crate) held_set_missing_closure_blobs: Option<usize>,
}

pub(crate) fn inspect_collection_closure(
    snapshot: &PileSnapshot,
    signer: faculties::storage::NodeId,
    collection: CollectionHandle,
    requested: &BTreeSet<CommitPair>,
) -> Result<CollectionClosureInspection> {
    inspect_collection_closure_cancellable(
        snapshot,
        signer,
        collection,
        requested,
        &AtomicBool::new(false),
    )
}

pub(crate) fn inspect_collection_closure_cancellable(
    snapshot: &PileSnapshot,
    signer: faculties::storage::NodeId,
    collection: CollectionHandle,
    requested: &BTreeSet<CommitPair>,
    cancelled: &AtomicBool,
) -> Result<CollectionClosureInspection> {
    check_cancelled(cancelled, "collection closure inspection")?;
    if requested.is_empty() {
        bail!("commit_pairs must contain at least one (data, metadata) pair");
    }
    let discovery = crate::workspace::Discovery::from_snapshot(snapshot.clone(), signer.clone());
    let choice = discovery.select_root(collection)?;
    if !choice.read {
        bail!(
            "this node is not admitted to READ collection {}",
            format_handle(collection.raw)
        );
    }
    let col = Collection::<SimpleArchive>::open(snapshot, collection).map_err(|error| {
        anyhow::anyhow!(
            "collection {} is not an openable SimpleArchive collection: {error:?}",
            format_handle(collection.raw)
        )
    })?;

    let sentinel = sentinel_not_in(&[collection]);
    let survey = match signer {
        faculties::storage::NodeId::Keyed { .. } => {
            migration::survey_keyed(snapshot, &[collection], sentinel, None)
                .map_err(|error| anyhow::anyhow!("survey keyed collection: {error}"))?
        }
        faculties::storage::NodeId::Legacy(_) => {
            migration::survey(snapshot, &[collection], sentinel, None)
                .map_err(|error| anyhow::anyhow!("survey legacy collection: {error:?}"))?
        }
    };
    let collection_admitted = survey.carried(Scope::Admitted);
    let missing_commit_pairs: Vec<CommitPair> = requested
        .iter()
        .copied()
        .filter(|pair| !collection_admitted.contains(pair))
        .collect();
    let admitted_pairs = requested.len().saturating_sub(missing_commit_pairs.len());

    let closure = collect_blob_closure_cancellable(snapshot, requested, cancelled)?;
    check_cancelled(cancelled, "collection closure inspection")?;

    // Check Rank9 index coverage strictly for the requested `data` archives
    // without decompressing the full FactArchive or unioning unrelated foundations.
    let requested_data: BTreeSet<[u8; 32]> = requested.iter().map(|(d, _)| d.raw).collect();
    let admitted_requested_data: BTreeSet<[u8; 32]> = requested
        .iter()
        .filter(|pair| collection_admitted.contains(*pair))
        .map(|(d, _)| d.raw)
        .collect();
    let (rank9_available, indexed_requested_commits, uncovered_requested_commits) =
        match faculties::storage::stored_facts(snapshot, col) {
            Ok(attached) => {
                let residual_raw: BTreeSet<[u8; 32]> =
                    attached.residual().members().map(|m| m.raw).collect();
                let indexed = requested_data
                    .iter()
                    .filter(|raw| {
                        admitted_requested_data.contains(*raw) && !residual_raw.contains(*raw)
                    })
                    .count();
                let uncovered = requested_data.len().saturating_sub(indexed);
                (true, indexed, uncovered)
            }
            Err(_) => (false, 0, requested_data.len()),
        };

    let (held_set_ready, held_set_missing_closure_blobs) = match snapshot.held(collection) {
        Some(held) => {
            let missing = closure
                .handles
                .iter()
                .filter(|raw| !held.has_prefix(*raw))
                .count();
            (true, Some(missing))
        }
        None => (false, None),
    };

    Ok(CollectionClosureInspection {
        collection,
        requested_pairs: requested.len(),
        admitted_pairs,
        missing_commit_pairs,
        collection_unavailable: survey.source_unavailable(),
        collection_undecided: survey.source_undecided().len(),
        unresident_archives: closure.unresident_archives,
        invalid_archives: closure.invalid_archives,
        unreadable_blobs: closure.unreadable_blobs,
        closure_blob_count: closure.handles.len(),
        closure_blob_bytes: closure.total_bytes,
        commit_pairs_digest: closure.commit_pairs_digest,
        closure_blobs_digest: closure.closure_blobs_digest,
        rank9_available,
        indexed_requested_commits,
        uncovered_requested_commits,
        held_set_ready,
        held_set_missing_closure_blobs,
    })
}
