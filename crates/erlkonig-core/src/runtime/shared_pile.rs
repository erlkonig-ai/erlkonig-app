//! Re-export [`faculties::storage::SharedPile`] for the runtime's single-pile
//! sharing across `NodeStore`, `Peer`, `maintenance_worker`, `Storage`, and
//! `PlacementExecutor`.

pub(super) use faculties::storage::SharedPile;

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use faculties::storage::SharedPileCloseError;
    use trible::maintenance::{Driver, SuccinctBackend, Target};
    use triblespace::core::{
        collection::{
            AdmissionPolicy, CollectionPolicy, CollectionSnapshotExt, CollectionStoreExt,
            succinctarchive_union::{raw_to_rank9, read_attached, simple_to_succinct},
        },
        metadata,
        repo::{BlobStoreGet, SnapshotSource, StorageClose, pile::Pile},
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

        let snapshot = foreground.snapshot().unwrap();
        let attached = snapshot.attached(rank9).unwrap();
        let read = read_attached(&attached).unwrap();
        assert!(read.unread().is_empty(), "expected Rank9 built on shared handle");
        let names: Vec<String> = find!(
            name: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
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
        leaked.close().unwrap();
    }
}
