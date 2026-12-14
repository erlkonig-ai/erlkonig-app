use super::*;
use triblespace::core::collection::selection;
use triblespace::core::{
    collection::{
        CollectionStoreExt, grant_collection_read, succinctarchive_union::simple_to_succinct,
    },
    metadata,
    repo::{BlobStorePut, CapabilityProofStore},
};
use triblespace::prelude::*;

fn remember(store: &mut Pile, signer: ed25519_dalek::VerifyingKey) -> Discovery<PileSnapshot> {
    let observed = ObservedStore::new(store.snapshot().unwrap());
    AllAccessible::discover(&observed, signer, []).unwrap();
    selection::config_facts(&observed, signer).unwrap();
    Discovery::observed(observed, signer)
}

#[test]
fn existing_attachments_merges_and_unrelated_blobs_do_not_change_scope() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::File::create(dir.path().join("scope.pile")).unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&[71; 32]);
    let mut store = Pile::open_as(&dir.path().join("scope.pile"), key.verifying_key()).unwrap();
    let root = store
        .collection(
            "data",
            faculties::collection_names::private_policy(key.verifying_key()),
        )
        .unwrap();
    store
        .commit(root, &key, entity! { metadata::name: "first" })
        .unwrap();
    let index = store.attach(root, simple_to_succinct()).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime
        .block_on(store.maintain_attached(index, &key))
        .unwrap();
    let discovery = remember(&mut store, key.verifying_key());
    store
        .commit(root, &key, entity! { metadata::name: "second" })
        .unwrap();
    assert!(
        !discovery.due(&store.snapshot().unwrap()).unwrap(),
        "data append"
    );
    runtime.block_on(store.maintain(root, &key)).unwrap();
    assert!(!discovery.due(&store.snapshot().unwrap()).unwrap(), "MERGE");
    runtime
        .block_on(store.maintain_attached(index, &key))
        .unwrap();
    assert!(
        !discovery.due(&store.snapshot().unwrap()).unwrap(),
        "ATTACH"
    );
    store
        .put::<blobencodings::UTF8String, _>("unrelated payload")
        .unwrap();
    assert!(
        !discovery.due(&store.snapshot().unwrap()).unwrap(),
        "unrelated blob"
    );
    store.close().unwrap();
}

#[test]
fn new_proof_rechecks_existing_collection_admission() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::File::create(dir.path().join("scope.pile")).unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&[72; 32]);
    let owner = ed25519_dalek::SigningKey::from_bytes(&[73; 32]);
    let mut store = Pile::open_as(&dir.path().join("scope.pile"), key.verifying_key()).unwrap();
    let root = store
        .collection(
            "private",
            faculties::collection_names::private_policy(owner.verifying_key()),
        )
        .unwrap();
    store
        .commit(
            root,
            &owner,
            entity! { metadata::name: "visible descriptor" },
        )
        .unwrap();
    let snapshot = store.snapshot().unwrap();
    let selected = AllAccessible::discover(&snapshot, key.verifying_key(), []).unwrap();
    let collections = snapshot.collections().unwrap();
    assert_eq!(selected.denied, [root.handle()]);
    let discovery = remember(&mut store, key.verifying_key());
    let proof =
        grant_collection_read(&mut store, root.handle(), &owner, key.verifying_key()).unwrap();
    store.insert_proof(proof).unwrap();
    let snapshot = store.snapshot().unwrap();
    assert_eq!(
        collections,
        snapshot.collections().unwrap(),
        "proof-only change"
    );
    assert!(discovery.due(&snapshot).unwrap());
    let selected = AllAccessible::discover(&snapshot, key.verifying_key(), []).unwrap();
    assert!(selected.sync.contains(&root.handle()));
    store.close().unwrap();
}

#[test]
fn discovery_job_returns_errors_and_panics_after_join() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut failed = Job::<()>::start(|| anyhow::bail!("discovery error witness")).unwrap();
    assert!(
        runtime
            .block_on(failed.finish())
            .unwrap_err()
            .to_string()
            .contains("discovery error witness")
    );
    let mut panicked = Job::<()>::start(|| panic!("discovery panic witness")).unwrap();
    assert!(
        runtime
            .block_on(panicked.finish())
            .unwrap_err()
            .to_string()
            .contains("scope discovery panicked")
    );
}

#[test]
fn cancelling_discovery_joins_its_writer() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let ended = Arc::new(AtomicBool::new(false));
    let finished = ended.clone();
    let job = Job::start(move || {
        thread::sleep(Duration::from_millis(10));
        finished.store(true, Ordering::SeqCst);
        Ok(())
    })
    .unwrap();
    drop(job);
    assert!(ended.load(Ordering::SeqCst), "writer escaped its owner");
}
