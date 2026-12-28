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
    Discovery::observed(observed, signer).unwrap()
}

#[test]
fn workspace_and_manual_sync_roots_require_descriptors_independently() {
    use triblespace::prelude::blobencodings::SimpleArchive;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scope.pile");
    std::fs::File::create(&path).unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&[70; 32]);
    let mut node = NodeStore::open(&path, key.clone()).unwrap();
    let routed = node.pile.put::<SimpleArchive, _>(TribleSet::new()).unwrap();
    let manual = node
        .pile
        .put::<SimpleArchive, _>(entity! { metadata::tag: metadata::KIND_MULTI }.facts().clone())
        .unwrap();
    let mut workspace = Workspace::new("route only");
    workspace.routes.insert(crate::workspace::roles()[0].0, routed);
    let view = node.config().unwrap();
    node.put_workspace(&view, &workspace).unwrap();
    // Saving a workspace also selects its roots for sync. Separate the two paths.
    selection::write_sync_selection(&mut node.pile, node.config, &key, routed, false).unwrap();
    selection::write_sync_selection(&mut node.pile, node.config, &key, manual, true).unwrap();
    assert_eq!(node.workspace_roots().unwrap(), [routed]);

    let snapshot = node.pile.snapshot().unwrap();
    let (next, _, _) = prepare(node.pile.clone(), snapshot, key.verifying_key(), false).unwrap();
    assert_eq!(next.sync, [manual]);
    assert_eq!(next.pending.len(), 2);
    for root in [routed, manual] {
        assert!(next.pending.contains(&format!(
            "blake3:{}: collection record is missing metadata::tag",
            hex::encode(root.raw)
        )));
    }
    node.close().unwrap();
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

#[test]
fn discovery_rechecks_configuration_when_only_its_signature_arrives() {
    use triblespace::core::{
        collection::{KeyedCommit, PreparedCollectionCommit, successor::keyed_private_descriptor},
        repo::KeyedCommitStore,
        signing::{Signer, SigningSignature},
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scope.pile");
    std::fs::File::create(&path).unwrap();
    let key = Signer::ml_dsa_44_from_seed(&[71; 32]).unwrap();
    let public = key.public_key();
    let mut store = Pile::open_as_keyed(&path, public.get_handle()).unwrap();
    let config = store
        .register_collection::<blobencodings::SimpleArchive>(
            selection::keyed_config_descriptor(&public).unwrap(),
        )
        .unwrap();
    let data = store
        .register_collection::<blobencodings::SimpleArchive>(
            keyed_private_descriptor("data", &public).unwrap(),
        )
        .unwrap();
    // Materialize the exact payload and metadata outside the config first.
    let staged = PreparedCollectionCommit::from_fragment(entity! {
        selection::sync_collection: data.handle(),
        selection::sync_selected: true,
    })
    .commit_keyed(&mut store, data, &key)
    .unwrap();
    let (claim, _, signature) =
        KeyedCommit::sign(&key, config.handle(), staged.data(), staged.metadata()).unwrap();
    store.insert_keyed_commit(&claim).unwrap();
    let id = faculties::storage::NodeId::Keyed {
        public,
        place: None,
    };
    let observed = ObservedStore::new(store.snapshot().unwrap());
    assert!(
        crate::node_keys::config_facts(&id, &observed)
            .unwrap()
            .is_empty()
    );
    AllAccessible::discover(&observed, id.clone(), []).unwrap();
    let discovery = Discovery::observed(observed, id.clone()).unwrap();
    store
        .put::<blobencodings::UTF8String, _>("unrelated")
        .unwrap();
    assert!(
        !discovery.due(&store.snapshot().unwrap()).unwrap(),
        "unrelated blob"
    );
    store.put::<SigningSignature, _>(signature).unwrap();
    let after = store.snapshot().unwrap();
    let facts = crate::node_keys::config_facts(&id, &after).unwrap();
    assert_eq!(
        selection::sync_selection(&facts, data.handle()),
        selection::Selection::Selected
    );
    assert!(
        discovery.due(&after).unwrap(),
        "newly admitted configuration"
    );
    let refreshed = ObservedStore::new(after);
    crate::node_keys::config_facts(&id, &refreshed).unwrap();
    AllAccessible::discover(&refreshed, id.clone(), []).unwrap();
    let discovery = Discovery::observed(refreshed, id).unwrap();
    store
        .put::<blobencodings::UTF8String, _>("another unrelated blob")
        .unwrap();
    let due = discovery.due(&store.snapshot().unwrap()).unwrap();
    store.close().unwrap();
    assert!(!due, "unrelated blob after admission");
}
