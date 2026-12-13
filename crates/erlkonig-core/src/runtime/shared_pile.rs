//! One opened [`Pile`] shared between `Peer` (network/sync) and the dedicated
//! maintenance thread inside one session.
//!
//! Each `Store` operation holds the inner `Mutex<Pile>` only for O(1) snapshot
//! capture, delta refresh, or microsecond append — never across Succinct,
//! Rank9, BM25, or `.await` work, which all run against owned immutable
//! [`PileSnapshot`]s.

use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex};

use triblespace::core::{
    blob::{BlobEncoding, Bytes, IntoBlob, encodings::UnknownBlob},
    capability::{CapabilityProof, keyed::KeyedCapabilityProof},
    collection::{
        CollectionHandle, CollectionRecord, KeyedCommit,
        held::{HeldStore, HeldWork},
        store::CollectionStore,
    },
    inline::{Inline, InlineEncoding, encodings::hash::Handle},
    repo::{
        BlobStoreGet, BlobStoreList, BlobStorePut, CapabilityProofStore, KeyedCommitStore,
        KeyedProofStore, SnapshotSource,
        StorageClose, StorageFlush, WantRequest, WantStore,
        async_store::AsyncBlobStoreAcquire,
        pile::{Pile, PileSnapshot, ReadError},
    },
};

/// Cloneable handle to one opened [`Pile`].
///
/// The session creates one `SharedPile`, hands one clone to `Peer` and one to
/// `maintenance_worker`, joins the maintenance thread before closing `Peer`,
/// and closes the sole underlying [`Pile`] once via [`StorageClose::close`].
#[derive(Clone)]
pub(super) struct SharedPile(Arc<Mutex<Pile>>);

#[derive(Debug)]
pub(super) enum SharedPileCloseError {
    StillShared { strong_count: usize },
    Poisoned,
    Close(<Pile as StorageClose>::Error),
}

impl fmt::Display for SharedPileCloseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StillShared { strong_count } => write!(
                f,
                "cannot close shared pile while {strong_count} handle(s) remain live"
            ),
            Self::Poisoned => write!(f, "shared pile mutex was poisoned"),
            Self::Close(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for SharedPileCloseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Close(error) => Some(error),
            Self::StillShared { .. } | Self::Poisoned => None,
        }
    }
}

#[derive(Debug)]
pub(super) struct SharedPileAcquireError {
    operation: &'static str,
    source: Box<dyn std::error::Error + Send + Sync + 'static>,
}

impl SharedPileAcquireError {
    fn new(
        operation: &'static str,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            operation,
            source: Box::new(source),
        }
    }
}

impl fmt::Display for SharedPileAcquireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.operation, self.source)
    }
}

impl std::error::Error for SharedPileAcquireError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

impl SharedPile {
    pub(super) fn new(pile: Pile) -> Self {
        Self(Arc::new(Mutex::new(pile)))
    }

    pub(super) fn refresh(&self) -> Result<(), ReadError> {
        self.0.lock().expect("shared pile mutex poisoned").refresh()
    }
}

impl SnapshotSource for SharedPile {
    type Snapshot = PileSnapshot;
    type SnapshotError = <Pile as SnapshotSource>::SnapshotError;

    fn snapshot(&mut self) -> Result<Self::Snapshot, Self::SnapshotError> {
        self.0.lock().expect("shared pile mutex poisoned").snapshot()
    }
}

impl BlobStorePut for SharedPile {
    type PutError = <Pile as BlobStorePut>::PutError;

    fn put<S, T>(&mut self, item: T) -> Result<Inline<Handle<S>>, Self::PutError>
    where
        S: BlobEncoding + 'static,
        T: IntoBlob<S>,
        Handle<S>: InlineEncoding,
    {
        self.0.lock().expect("shared pile mutex poisoned").put(item)
    }
}

impl CollectionStore for SharedPile {
    type InsertError = <Pile as CollectionStore>::InsertError;

    fn insert(&mut self, record: CollectionRecord) -> Result<(), Self::InsertError> {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .insert(record)
    }
}

impl CapabilityProofStore for SharedPile {
    type InsertError = <Pile as CapabilityProofStore>::InsertError;

    fn insert_proof(&mut self, proof: CapabilityProof) -> Result<(), Self::InsertError> {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .insert_proof(proof)
    }
}

impl KeyedProofStore for SharedPile {
    type KeyedInsertError = <Pile as KeyedProofStore>::KeyedInsertError;

    fn insert_keyed_proof(
        &mut self,
        proof: &KeyedCapabilityProof,
    ) -> Result<(), Self::KeyedInsertError> {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .insert_keyed_proof(proof)
    }
}

impl KeyedCommitStore for SharedPile {
    type KeyedCommitInsertError = <Pile as KeyedCommitStore>::KeyedCommitInsertError;

    fn insert_keyed_commit(&mut self, commit: &KeyedCommit) -> Result<(), Self::KeyedCommitInsertError> {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .insert_keyed_commit(commit)
    }
}

impl WantStore for SharedPile {
    type WantError = <Pile as WantStore>::WantError;

    fn want(&mut self, request: WantRequest) -> Result<(), Self::WantError> {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .want(request)
    }
}

impl HeldStore for SharedPile {
    fn track_held(&mut self, collections: impl IntoIterator<Item = CollectionHandle>) {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .track_held(collections);
    }

    fn note_held(&mut self, collection: CollectionHandle, handle: Inline<Handle<UnknownBlob>>) {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .note_held(collection, handle);
    }

    fn drive_held(&mut self) -> Option<HeldWork> {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .drive_held()
    }
}

impl StorageFlush for SharedPile {
    type Error = <Pile as StorageFlush>::Error;

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.0.lock().expect("shared pile mutex poisoned").flush()
    }
}

impl StorageClose for SharedPile {
    type Error = SharedPileCloseError;

    fn close(self) -> Result<(), Self::Error> {
        match Arc::try_unwrap(self.0) {
            Ok(mutex) => match mutex.into_inner() {
                Ok(pile) => pile.close().map_err(SharedPileCloseError::Close),
                Err(_) => Err(SharedPileCloseError::Poisoned),
            },
            Err(arc) => Err(SharedPileCloseError::StillShared {
                strong_count: Arc::strong_count(&arc),
            }),
        }
    }
}

impl AsyncBlobStoreAcquire for SharedPile {
    type AcquireError = SharedPileAcquireError;

    fn acquire(
        &mut self,
        handle: Inline<Handle<UnknownBlob>>,
    ) -> impl Future<Output = Result<Option<Bytes>, Self::AcquireError>> + Send {
        // Freeze the snapshot under the mutex, then read and validate blob bytes
        // outside the mutex on the owned PileSnapshot.
        let result = (|| {
            let snapshot = self
                .snapshot()
                .map_err(|error| SharedPileAcquireError::new("freeze a local snapshot", error))?;
            if !snapshot
                .contains_blob(handle)
                .map_err(|error| SharedPileAcquireError::new("inspect local residency", error))?
            {
                return Ok(None);
            }
            snapshot
                .get::<Bytes, UnknownBlob>(handle)
                .map(Some)
                .map_err(|error| {
                    SharedPileAcquireError::new("read validated local bytes", error)
                })
        })();
        std::future::ready(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use trible::maintenance::{Driver, SuccinctBackend, Target};
    use triblespace::core::{
        collection::{
            AdmissionPolicy, CollectionPolicy, CollectionSnapshotExt, CollectionStoreExt,
            succinctarchive_union::{raw_to_rank9, read_attached, simple_to_succinct},
        },
        metadata,
    };
    use triblespace::prelude::*;

    #[test]
    fn shared_pile_shares_in_memory_writes_across_threads_and_closes_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.pile");
        std::fs::File::create(&path).unwrap();
        let signer = SigningKey::from_bytes(&[7u8; 32]);
        let pile = Pile::open_as(&path, signer.verifying_key()).unwrap();
        let mut foreground = SharedPile::new(pile);
        let mut worker = foreground.clone();

        // Create one source collection + Succinct + Rank9 attachments on foreground handle.
        let source = foreground
            .collection(
                "shared-test",
                CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open),
            )
            .unwrap();
        let succinct = foreground.attach(source, simple_to_succinct()).unwrap();
        let rank9 = foreground.attach(source, raw_to_rank9(succinct)).unwrap();

        let fact = entity! { metadata::name: "written-by-foreground".to_owned() };
        foreground.commit(source, &signer, fact).unwrap();

        // Worker thread sees foreground's commit immediately without calling refresh()
        // or opening a second Pile, builds Rank9 on the shared handle, and returns.
        let worker_signer = signer.clone();
        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let mut driver =
                Driver::new([Target::Handle(rank9.handle())], true, SuccinctBackend::Cpu).unwrap();
            rt.block_on(async {
                driver
                    .tick(&mut worker, &worker_signer, &mut |_| {})
                    .await
                    .unwrap();
            });
            drop(driver);
            drop(worker);
        });
        handle.join().unwrap();

        // Foreground immediately sees the Rank9 attachment published by worker without
        // reopening or refreshing from disk.
        let snapshot = foreground.snapshot().unwrap();
        let attached = snapshot.attached(rank9).unwrap();
        let read = read_attached(&attached).unwrap();
        assert!(read.unread().is_empty(), "expected Rank9 built on shared handle");
        let names: Vec<String> = find!(
            name: Inline<Handle<blobencodings::UTF8String>>,
            pattern!(read.value(), [{ _?e @ metadata::name: ?name }])
        )
        .map(|h| {
            snapshot
                .get::<View<str>, blobencodings::UTF8String>(h)
                .unwrap()
                .as_ref()
                .to_owned()
        })
        .collect();
        assert_eq!(names, vec!["written-by-foreground"]);
        drop(snapshot);

        // Once worker dropped its clone, foreground holds the sole Arc and closes cleanly.
        foreground.close().unwrap();
    }

    #[test]
    fn shared_pile_close_refuses_while_second_handle_is_still_live() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("still-shared.pile");
        std::fs::File::create(&path).unwrap();
        let signer = SigningKey::from_bytes(&[9u8; 32]);
        let pile = Pile::open_as(&path, signer.verifying_key()).unwrap();
        let primary = SharedPile::new(pile);
        let leaked = primary.clone();

        let err = primary.close().unwrap_err();
        assert!(
            matches!(err, SharedPileCloseError::StillShared { strong_count: 2 }),
            "expected StillShared(2), got {err:?}"
        );
        // Dropping the failed close left `leaked` as the sole owner; closing it succeeds.
        leaked.close().unwrap();
    }
}
