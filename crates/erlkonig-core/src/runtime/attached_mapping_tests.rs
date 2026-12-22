//! CPU-only driver and maintenance scope tests.
//! Scope invalidation uses scratch native piles for precise dependency comparison.

use super::{
    AllAccessible, Event, Target, discovery_due, maintenance_driver, register_workspace_targets,
};
use ed25519_dalek::SigningKey;
use faculties::archive_bm25::ArchiveTextBm25Mapping;
use faculties::schemas::blockdag::content_fact;
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;
use triblespace::core::collection::{
    AdmissionPolicy, CollectionPolicy, CollectionSnapshotExt, CollectionStoreExt,
    registered_targets,
};
use triblespace::core::metadata;
use triblespace::core::repo::{SnapshotSource, memoryrepo::MemoryRepo};
use triblespace::macros::entity;

#[test]
fn saved_workspace_targets_create_first_local_cover_without_source_write() {
    use super::register_workspace_targets;
    use faculties::schemas::compass;
    use triblespace::core::collection::{CollectionRead, CollectionRecordSelector, attached_to};
    use triblespace::macros::{exists, pattern};

    let host = SigningKey::from_bytes(&[91; 32]);
    let author = SigningKey::from_bytes(&[92; 32]);
    let mut store = MemoryRepo::for_host(host.verifying_key());
    let source = store
        .collection(
            "received Goals",
            CollectionPolicy::new(
                AdmissionPolicy::direct(host.verifying_key()),
                AdmissionPolicy::direct(author.verifying_key()),
            ),
        )
        .unwrap();
    let denied = store
        .collection(
            "not admitted",
            CollectionPolicy::new(
                AdmissionPolicy::direct(author.verifying_key()),
                AdmissionPolicy::direct(author.verifying_key()),
            ),
        )
        .unwrap();
    store
        .commit(
            source,
            &author,
            entity! { metadata::name: "received evidence" },
        )
        .unwrap();
    let before = store.snapshot().unwrap();
    assert!(
        !source
            .writer_is_admitted(&before, host.verifying_key())
            .unwrap()
    );
    assert!(attached_to(&before, source.handle()).unwrap().is_empty());
    let selectors = [CollectionRecordSelector::Foundations(source.handle())]
        .into_iter()
        .collect();
    let originals = before.select_records(&selectors).unwrap();
    let mut selected = AllAccessible::discover(
        &before,
        host.verifying_key(),
        [source.handle(), denied.handle()],
    )
    .unwrap();
    let routes = [
        (compass::DEFAULT_SCOPE_ID, source.handle()),
        (compass::DEFAULT_SCOPE_ID, denied.handle()),
    ];
    register_workspace_targets(&mut store, host.verifying_key(), &mut selected, routes).unwrap();
    let (succinct, rank9) = faculties::storage::attach_fact_indexes(&mut store, source).unwrap();
    assert!(selected.maintenance.contains(&rank9.handle()));
    assert!(!selected.maintenance.contains(&denied.handle()));
    assert!(
        attached_to(&store.snapshot().unwrap(), source.handle())
            .unwrap()
            .is_empty(),
        "registration alone publishes no image or source record"
    );
    assert_eq!(
        store
            .snapshot()
            .unwrap()
            .select_records(&selectors)
            .unwrap(),
        originals
    );

    let mut driver =
        maintenance_driver(selected.maintenance.into_iter().map(Target::Handle)).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let pass = driver
            .tick(&mut store, &host, &mut |_| {})
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pass.failures, 0);
    });
    let after = store.snapshot().unwrap();
    assert!(after.attached(succinct).unwrap().residual().is_empty());
    assert!(after.attached(rank9).unwrap().residual().is_empty());
    let facts: faculties::storage::FactArchive = after.attached(rank9).unwrap().view().unwrap();
    assert!(exists!(
        pattern!(&facts, [{ metadata::name: "received evidence" }])
    ));
    assert_eq!(
        after.select_records(&selectors).unwrap(),
        originals,
        "local host upkeep does not republish the author's foundations"
    );
    assert!(attached_to(&after, denied.handle()).unwrap().is_empty());
    assert!(
        attached_to(&before, source.handle()).unwrap().is_empty(),
        "old snapshot stays frozen"
    );
}

#[test]
fn registered_archive_mapping_retargets_with_ordinary_app_targets() {
    let host = SigningKey::from_bytes(&[81; 32]);
    let author = SigningKey::from_bytes(&[82; 32]);
    let mut store = MemoryRepo::for_host(host.verifying_key());
    let archive = store
        .collection(
            "readable Archive",
            CollectionPolicy::new(
                AdmissionPolicy::Open,
                AdmissionPolicy::direct(author.verifying_key()),
            ),
        )
        .unwrap();
    let ordinary = store
        .collection(
            "ordinary app root",
            faculties::collection_names::private_policy(host.verifying_key()),
        )
        .unwrap();
    select(&mut store, &host, archive.handle());
    let index = store.attach(archive, ArchiveTextBm25Mapping).unwrap();
    let ordinary_index = store.attach(ordinary, simple_to_succinct()).unwrap();
    store
        .commit(
            archive,
            &author,
            entity! { content_fact::payload: "first comet" },
        )
        .unwrap();
    store
        .commit(
            ordinary,
            &host,
            entity! { metadata::name: "first ordinary" },
        )
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        // Initial MAPs name the attachments. Registration supplies executable
        // mappings; the app's discovery does not invent index declarations.
        store
            .maintain_attached_with::<ArchiveTextBm25Mapping>(index, &host)
            .await
            .unwrap();
        store
            .maintain_attached(ordinary_index, &host)
            .await
            .unwrap();
        store
            .commit(
                archive,
                &author,
                entity! { content_fact::payload: "second comet" },
            )
            .unwrap();
        store
            .commit(
                ordinary,
                &host,
                entity! { metadata::name: "second ordinary" },
            )
            .unwrap();
        let snapshot = store.snapshot().unwrap();
        assert!(!snapshot.attached(index).unwrap().residual().is_empty());
        assert!(
            !snapshot
                .attached(ordinary_index)
                .unwrap()
                .residual()
                .is_empty()
        );
        let mut selected = AllAccessible::discover(&snapshot, host.verifying_key(), []).unwrap();
        register_workspace_targets(&mut store, host.verifying_key(), &mut selected, []).unwrap();
        assert!(selected.maintenance.contains(&index.handle()));
        assert!(
            !selected.maintenance.contains(&ordinary.handle()),
            "roots enter only as driver dependencies"
        );
        assert!(selected.maintenance.contains(&ordinary_index.handle()));
        let mut driver =
            maintenance_driver(selected.maintenance.into_iter().map(Target::Handle)).unwrap();
        assert_eq!(
            registered_targets(&snapshot, driver.registered())
                .unwrap()
                .len(),
            2
        );
        drop(snapshot);
        let mut events = Vec::new();
        let pass = driver
            .tick(&mut store, &host, &mut |event| events.push(event))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pass.failures, 0, "{events:?}");
        assert!(events.iter().any(|event| matches!(event,
            Event::HopFinished { collection, publications, .. }
                if *collection == index.handle() && publications.attaches > 0)));
        assert!(
            store
                .snapshot()
                .unwrap()
                .attached(index)
                .unwrap()
                .residual()
                .is_empty()
        );
        assert!(
            store
                .snapshot()
                .unwrap()
                .attached(ordinary_index)
                .unwrap()
                .residual()
                .is_empty()
        );

        // A newly saved root changes the target set. Retarget keeps the
        // original ordinary root and attachment alongside the Faculty index.
        let saved = store
            .collection(
                "new saved app root",
                faculties::collection_names::private_policy(host.verifying_key()),
            )
            .unwrap();
        store
            .commit(
                archive,
                &author,
                entity! { content_fact::payload: "third comet" },
            )
            .unwrap();
        store
            .commit(
                ordinary,
                &host,
                entity! { metadata::name: "third ordinary" },
            )
            .unwrap();
        let mut selected = AllAccessible::discover(
            &store.snapshot().unwrap(),
            host.verifying_key(),
            [saved.handle()],
        )
        .unwrap();
        register_workspace_targets(&mut store, host.verifying_key(), &mut selected, []).unwrap();
        assert!(
            !selected.maintenance.contains(&saved.handle()),
            "unindexed roots are not maintenance requests"
        );
        assert!(
            !selected.maintenance.contains(&ordinary.handle()),
            "roots enter only as driver dependencies"
        );
        assert!(selected.maintenance.contains(&ordinary_index.handle()));
        assert!(selected.maintenance.contains(&index.handle()));
        driver.retarget(selected.maintenance.into_iter().map(Target::Handle));
        let pass = driver
            .tick(&mut store, &host, &mut |_| {})
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pass.failures, 0);
        assert!(
            store
                .snapshot()
                .unwrap()
                .attached(index)
                .unwrap()
                .residual()
                .is_empty()
        );
        assert!(
            store
                .snapshot()
                .unwrap()
                .attached(ordinary_index)
                .unwrap()
                .residual()
                .is_empty()
        );
    });
}

#[test]
fn registered_archive_mapping_does_not_bypass_parent_read_admission() {
    let owner = SigningKey::from_bytes(&[83; 32]);
    let stranger = SigningKey::from_bytes(&[84; 32]);
    let mut store = MemoryRepo::for_host(owner.verifying_key());
    let archive = store
        .collection(
            "private Archive",
            faculties::collection_names::private_policy(owner.verifying_key()),
        )
        .unwrap();
    let index = store.attach(archive, ArchiveTextBm25Mapping).unwrap();
    store
        .commit(
            archive,
            &owner,
            entity! { content_fact::payload: "private comet" },
        )
        .unwrap();
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(store.maintain_attached_with::<ArchiveTextBm25Mapping>(index, &owner))
        .unwrap();
    let snapshot = store.snapshot().unwrap();
    assert_eq!(
        registered_targets(&snapshot, &faculties::maintenance::mappings())
            .unwrap()
            .len(),
        1
    );
    let mut selected = AllAccessible::discover(&snapshot, stranger.verifying_key(), []).unwrap();
    register_workspace_targets(&mut store, stranger.verifying_key(), &mut selected, []).unwrap();
    assert!(selected.denied.contains(&archive.handle()));
    assert!(!selected.maintenance.contains(&archive.handle()));
    assert!(!selected.maintenance.contains(&index.handle()));
}

#[test]
fn attachment_discovery_retargets_maintenance_on_store_changes() {
    use triblespace::core::collection::{CollectionRead, grant_collection_read};
    use triblespace::core::repo::{BlobStoreGet, BlobStorePut, CapabilityProofStore};
    use triblespace::prelude::{TribleSet, blobencodings::SimpleArchive};

    let host = SigningKey::from_bytes(&[85; 32]);
    let owner = SigningKey::from_bytes(&[86; 32]);
    let directory = tempfile::tempdir().unwrap();
    std::fs::File::create(directory.path().join("scope.pile")).unwrap();
    let mut store = triblespace::core::repo::pile::Pile::open_as(
        &directory.path().join("scope.pile"),
        host.verifying_key(),
    )
    .unwrap();
    let visible = store
        .collection(
            "public fixture",
            CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open),
        )
        .unwrap();
    let denied = store
        .collection(
            "denied fixture",
            faculties::collection_names::private_policy(owner.verifying_key()),
        )
        .unwrap();
    store
        .commit(visible, &host, entity! { metadata::name: "initial" })
        .unwrap();
    select(&mut store, &host, visible.handle());
    let index = store.attach(visible, simple_to_succinct()).unwrap();

    let mut remote = MemoryRepo::for_host(owner.verifying_key());
    let invited = remote
        .collection(
            "invited fixture",
            faculties::collection_names::private_policy(owner.verifying_key()),
        )
        .unwrap();
    let proof =
        grant_collection_read(&mut remote, invited.handle(), &owner, host.verifying_key()).unwrap();
    let descriptor: TribleSet = remote.snapshot().unwrap().get(invited.handle()).unwrap();
    store.insert_proof(proof).unwrap();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut driver = maintenance_driver([]).unwrap();
    let mut previous = None;
    let mut poll = |store: &mut triblespace::core::repo::pile::Pile| {
        let snapshot = store.snapshot().unwrap();
        let observed =
            triblespace::core::collection::observed_store::ObservedStore::new(snapshot.clone());
        let selected = discovery_due(&snapshot, previous.as_ref())
            .unwrap()
            .then(|| {
                let mut selected =
                    AllAccessible::discover(&observed, host.verifying_key(), []).unwrap();
                register_workspace_targets(store, host.verifying_key(), &mut selected, []).unwrap();
                driver.retarget(selected.maintenance.iter().copied().map(Target::Handle));
                selected
            });
        if selected.is_some() {
            previous = Some(super::Discovery::observed(observed, host.verifying_key()).unwrap());
        }
        selected
    };

    let initial = poll(&mut store).unwrap();
    assert!(initial.sync.contains(&visible.handle()));
    assert!(initial.maintenance.is_empty());
    assert_eq!(initial.pending.len(), 1);
    assert_eq!(store.snapshot().unwrap().collections().unwrap().len(), 2);
    assert!(poll(&mut store).is_none());

    assert_eq!(
        store.put::<SimpleArchive, _>(descriptor).unwrap(),
        invited.handle()
    );
    let descriptor_arrival = poll(&mut store).unwrap();
    assert_eq!(descriptor_arrival.sync.len(), 3);
    assert!(descriptor_arrival.sync.contains(&invited.handle()));
    assert!(descriptor_arrival.maintenance.is_empty());
    assert!(descriptor_arrival.pending.is_empty());
    assert_eq!(store.snapshot().unwrap().collections().unwrap().len(), 2);

    store
        .commit(denied, &owner, entity! { metadata::name: "unrelated" })
        .unwrap();
    let unrelated = poll(&mut store).unwrap();
    assert_eq!(unrelated.sync, descriptor_arrival.sync);
    assert_eq!(unrelated.maintenance, descriptor_arrival.maintenance);
    assert_eq!(unrelated.denied, [denied.handle()]);
    assert_eq!(store.snapshot().unwrap().collections().unwrap().len(), 3);
    assert!(poll(&mut store).is_none());

    runtime
        .block_on(store.maintain_attached(index, &host))
        .unwrap();
    let first_map = poll(&mut store).unwrap();
    assert_eq!(first_map.sync, unrelated.sync);
    assert_eq!(first_map.maintenance, [index.handle()]);
    assert!(first_map.maintenance.contains(&index.handle()));
    assert_eq!(store.snapshot().unwrap().collections().unwrap().len(), 4);
    store
        .commit(visible, &host, entity! { metadata::name: "second" })
        .unwrap();
    assert!(poll(&mut store).is_none());
    let mut events = Vec::new();
    let pass = runtime
        .block_on(driver.tick(&mut store, &host, &mut |event| events.push(event)))
        .unwrap()
        .unwrap();
    assert_eq!(pass.failures, 0, "{events:?}");
    assert!(events.iter().any(|event| matches!(event,
        Event::HopFinished { collection, publications, .. }
            if *collection == index.handle() && publications.attaches > 0)));
    assert!(
        store
            .snapshot()
            .unwrap()
            .attached(index)
            .unwrap()
            .residual()
            .is_empty()
    );
}

fn select<S: triblespace::core::repo::Store>(
    store: &mut S,
    signer: &SigningKey,
    root: triblespace::core::collection::CollectionHandle,
) {
    let config = store
        .collection(
            "config",
            faculties::collection_names::private_policy(signer.verifying_key()),
        )
        .unwrap();
    triblespace::core::collection::selection::write_sync_selection(
        store, config, signer, root, true,
    )
    .unwrap();
}

#[test]
fn existing_collection_data_does_not_repeat_scope_discovery() {
    let host = SigningKey::from_bytes(&[79; 32]);
    let directory = tempfile::tempdir().unwrap();
    std::fs::File::create(directory.path().join("scope.pile")).unwrap();
    let mut store = triblespace::core::repo::pile::Pile::open_as(
        &directory.path().join("scope.pile"),
        host.verifying_key(),
    )
    .unwrap();
    let root = store
        .collection(
            "data",
            faculties::collection_names::private_policy(host.verifying_key()),
        )
        .unwrap();
    store
        .commit(root, &host, entity! { metadata::name: "first" })
        .unwrap();
    let before = store.snapshot().unwrap();
    store
        .commit(root, &host, entity! { metadata::name: "second" })
        .unwrap();
    let observed = triblespace::core::collection::observed_store::ObservedStore::new(before);
    AllAccessible::discover(&observed, host.verifying_key(), []).unwrap();
    let discovery = super::Discovery::observed(observed, host.verifying_key()).unwrap();
    assert!(
        !discovery_due(&store.snapshot().unwrap(), Some(&discovery)).unwrap(),
        "ordinary data repeated scope discovery"
    );
    // Selection is stored in config, and must still re-run discovery.
    select(&mut store, &host, root.handle());
    assert!(discovery_due(&store.snapshot().unwrap(), Some(&discovery)).unwrap());
}

/// A node that declines the Archive BM25 index leaves it out of upkeep after
/// a restart, whether the index arrives as an already registered target or
/// through a workspace route, while it keeps maintaining everything else; the
/// partly built index stays readable, and re-selecting brings it back.
#[test]
fn a_declined_partly_built_index_leaves_upkeep_across_a_restart() {
    use faculties::schemas::blockdag;
    use triblespace::core::collection::descriptor::attachment_handle_to_read;
    use triblespace::core::collection::selection;
    use triblespace::core::repo::pile::Pile;

    let host = SigningKey::from_bytes(&[71; 32]);
    let author = SigningKey::from_bytes(&[72; 32]);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("decline.pile");
    std::fs::File::create(&path).unwrap();
    let mut store = Pile::open_as(&path, host.verifying_key()).unwrap();
    let archive = store
        .collection(
            "readable Archive",
            CollectionPolicy::new(
                AdmissionPolicy::Open,
                AdmissionPolicy::direct(author.verifying_key()),
            ),
        )
        .unwrap();
    let ordinary = store
        .collection(
            "ordinary app root",
            faculties::collection_names::private_policy(host.verifying_key()),
        )
        .unwrap();
    select(&mut store, &host, archive.handle());
    let index = store.attach(archive, ArchiveTextBm25Mapping).unwrap();
    assert_eq!(
        attachment_handle_to_read(archive.handle(), &ArchiveTextBm25Mapping),
        index.handle()
    );
    let ordinary_index = store.attach(ordinary, simple_to_succinct()).unwrap();
    store
        .commit(
            archive,
            &author,
            entity! { content_fact::payload: "first comet" },
        )
        .unwrap();
    store
        .commit(
            ordinary,
            &host,
            entity! { metadata::name: "first ordinary" },
        )
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        store
            .maintain_attached_with::<ArchiveTextBm25Mapping>(index, &host)
            .await
            .unwrap();
        store
            .maintain_attached(ordinary_index, &host)
            .await
            .unwrap();
    });
    // Partly built: one commit indexed, the next one still residual.
    store
        .commit(
            archive,
            &author,
            entity! { content_fact::payload: "second comet" },
        )
        .unwrap();
    let config = store
        .collection(
            "config",
            faculties::collection_names::private_policy(host.verifying_key()),
        )
        .unwrap();
    selection::write_maintenance_selection(&mut store, config, &host, index.handle(), false)
        .unwrap();
    store.close().unwrap();

    let mut store = Pile::open_as(&path, host.verifying_key()).unwrap();
    let snapshot = store.snapshot().unwrap();
    assert!(!snapshot.attached(index).unwrap().residual().is_empty());
    let routes = [(blockdag::DEFAULT_SCOPE_ID, archive.handle())];
    let mut selected =
        AllAccessible::discover(&snapshot, host.verifying_key(), [archive.handle()]).unwrap();
    register_workspace_targets(&mut store, host.verifying_key(), &mut selected, routes).unwrap();
    assert!(
        !selected.maintenance.contains(&index.handle()),
        "a declined index left upkeep"
    );
    assert!(selected.maintenance.contains(&ordinary_index.handle()));
    let mut selected = AllAccessible::discover(&snapshot, host.verifying_key(), []).unwrap();
    register_workspace_targets(&mut store, host.verifying_key(), &mut selected, []).unwrap();
    assert!(!selected.maintenance.contains(&index.handle()));
    assert!(selected.maintenance.contains(&ordinary_index.handle()));
    drop(snapshot);
    let snapshot = store.snapshot().unwrap();
    assert!(
        snapshot.attached(index).is_ok(),
        "what was built stays readable"
    );
    drop(snapshot);

    selection::write_maintenance_selection(&mut store, config, &host, index.handle(), true)
        .unwrap();
    let snapshot = store.snapshot().unwrap();
    let mut selected = AllAccessible::discover(&snapshot, host.verifying_key(), []).unwrap();
    drop(snapshot);
    register_workspace_targets(&mut store, host.verifying_key(), &mut selected, []).unwrap();
    assert!(
        selected.maintenance.contains(&index.handle()),
        "re-selecting resumes upkeep"
    );
}
