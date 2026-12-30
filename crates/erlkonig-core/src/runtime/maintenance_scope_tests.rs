//! Cold, remote-authored workspaces: no foreground reader primes an index.
use super::{AllAccessible, Target, maintenance_driver, register_workspace_targets};
use ed25519_dalek::SigningKey;
use faculties::schemas;
use triblespace::core::collection::{
    AdmissionPolicy, CollectionPolicy, CollectionSnapshotExt, CollectionStoreExt,
};
use triblespace::core::metadata;
use triblespace::core::repo::{SnapshotSource, memoryrepo::MemoryRepo};
use triblespace::prelude::*;

#[test]
fn cold_workspace_covers_every_stored_role_after_remote_appends() {
    let host = SigningKey::from_bytes(&[101; 32]);
    let author = SigningKey::from_bytes(&[102; 32]);
    let mut store = MemoryRepo::for_host(host.verifying_key());
    let roles = [
        schemas::compass::DEFAULT_SCOPE_ID,
        schemas::files::DEFAULT_SCOPE_ID,
        schemas::relations::DEFAULT_SCOPE_ID,
        schemas::message::DEFAULT_SCOPE_ID,
        schemas::wiki::DEFAULT_SCOPE_ID,
        schemas::mail::DEFAULT_SCOPE_ID,
        schemas::teams::DEFAULT_SCOPE_ID,
        schemas::discord::DEFAULT_SCOPE_ID,
        schemas::blockdag::DEFAULT_SCOPE_ID,
        schemas::memory::DEFAULT_SCOPE_ID,
        schemas::memory::DEFAULT_COMB_SCOPE_ID,
        schemas::habit::DEFAULT_SCOPE_ID,
        schemas::status::DEFAULT_SCOPE_ID,
        schemas::cognition::DEFAULT_SCOPE_ID,
        schemas::decide::DEFAULT_SCOPE_ID,
        schemas::posture::DEFAULT_POLICY_SCOPE_ID,
        schemas::posture::DEFAULT_SCAN_SCOPE_ID,
        schemas::swarm_health::DEFAULT_SCOPE_ID,
        schemas::body::DEFAULT_SCOPE_ID,
        schemas::atlas::DEFAULT_SCOPE_ID,
        schemas::quota::DEFAULT_SCOPE_ID,
        schemas::headspace::DEFAULT_SCOPE_ID,
        schemas::planner::DEFAULT_SCOPE_ID,
        schemas::alarm::DEFAULT_SCOPE_ID,
        schemas::spawn::DEFAULT_SCOPE_ID,
    ];
    let sources: Vec<_> = roles
        .iter()
        .map(|role| {
            let source = store
                .collection(
                    &format!("remote workspace {role:X}"),
                    CollectionPolicy::new(
                        AdmissionPolicy::direct(host.verifying_key()),
                        AdmissionPolicy::direct(author.verifying_key()),
                    ),
                )
                .unwrap();
            store
                .commit(source, &author, entity! { metadata::name: "first" })
                .unwrap();
            (*role, source)
        })
        .collect();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for round in 0..2 {
        if round == 1 {
            for (_, source) in &sources {
                // Eight additional foundations also cross a carry boundary.
                for n in 0..8 {
                    store
                        .commit(
                            *source,
                            &author,
                            entity! { metadata::name: format!("later {n}") },
                        )
                        .unwrap();
                }
            }
        }
        let snapshot = store.snapshot().unwrap();
        let mut selected = AllAccessible::discover(
            &snapshot,
            host.verifying_key(),
            sources.iter().map(|(_, c)| c.handle()),
        )
        .unwrap();
        register_workspace_targets(
            &mut store,
            host.verifying_key(),
            &mut selected,
            sources.iter().map(|(r, c)| (*r, c.handle())),
        )
        .unwrap();
        let mut driver =
            maintenance_driver(selected.maintenance.iter().copied().map(Target::Handle)).unwrap();
        let pass = rt
            .block_on(driver.tick(&mut store, &host, &mut |_| {}))
            .unwrap()
            .unwrap();
        assert_eq!(pass.failures, 0);
        for (role, source) in &sources {
            // Constructing a descriptor AFTER upkeep cannot supply missing MAPs.
            let (_, rank9) = faculties::storage::attach_fact_indexes(&mut store, *source).unwrap();
            let after = store.snapshot().unwrap();
            let stored = after.attached(rank9).unwrap();
            assert!(
                stored.residual().is_empty(),
                "role {} still unread on pass {round}",
                faculties::collection_names::require_name(*role)
            );
            // The projections used by actual readers, constructed independently
            // of the registration table after the pass has already finished.
            use triblespace::core::collection::{Mappings as _, descriptor};
            use triblespace::core::collection::{
                latest::latest_states, lww_register::register_coordinates,
            };
            let mut extras = Vec::new();
            if *role == schemas::compass::DEFAULT_SCOPE_ID {
                // Goals status is read from the facts as DAG heads: the old
                // status register is never scheduled. Its handle is computed,
                // not registered.
                let obsolete = descriptor::attachment_handle_to_read(
                    source.handle(),
                    &register_coordinates(
                        schemas::compass::board::status_of.id(),
                        metadata::created_at.id(),
                    ),
                );
                assert!(!selected.maintenance.contains(&obsolete));
            } else if *role == schemas::wiki::DEFAULT_SCOPE_ID {
                extras.push(
                    store
                        .attach(*source, latest_states(metadata::supersedes.id()))
                        .unwrap()
                        .handle(),
                );
            } else if *role == schemas::body::DEFAULT_SCOPE_ID && round == 1 {
                // Body reads tagged intent facts from the index checked above.
                // A register over every tag would also consume unrelated records.
                // Construct its descriptor only after the final maintenance pass.
                let obsolete = store
                    .attach(
                        *source,
                        register_coordinates(metadata::tag.id(), metadata::created_at.id()),
                    )
                    .unwrap();
                assert!(!selected.maintenance.contains(&obsolete.handle()));
            } else if *role == schemas::swarm_health::DEFAULT_SCOPE_ID {
                extras.push(
                    store
                        .attach(
                            *source,
                            register_coordinates(
                                schemas::swarm_health::attrs::node.id(),
                                metadata::created_at.id(),
                            ),
                        )
                        .unwrap()
                        .handle(),
                );
            } else if *role == schemas::blockdag::DEFAULT_SCOPE_ID {
                extras.push(
                    store
                        .attach(*source, faculties::archive_bm25::ArchiveTextBm25Mapping)
                        .unwrap()
                        .handle(),
                );
            }
            // These are the fields queried by the lexical APIs, not a call
            // back into the new table we are testing.
            let attrs = if *role == schemas::wiki::DEFAULT_SCOPE_ID {
                vec![
                    schemas::wiki::attrs::title.id(),
                    schemas::wiki::attrs::content.id(),
                ]
            } else if *role == schemas::memory::DEFAULT_SCOPE_ID {
                vec![schemas::memory::ctx::summary.id()]
            } else if *role == schemas::mail::DEFAULT_SCOPE_ID {
                faculties::mail::index::text_attributes().to_vec()
            } else if *role == schemas::teams::DEFAULT_SCOPE_ID
                || *role == schemas::discord::DEFAULT_SCOPE_ID
            {
                vec![schemas::archive::archive::content.id()]
            } else {
                Vec::new()
            };
            for attribute in attrs {
                use triblespace_search::text_bm25::{Bm25Tokenizer, TextAttributeToBm25};
                for tokenizer in [Bm25Tokenizer::Word, Bm25Tokenizer::Trigram] {
                    extras.push(
                        store
                            .attach(
                                *source,
                                TextAttributeToBm25 {
                                    attribute,
                                    tokenizer,
                                },
                            )
                            .unwrap()
                            .handle(),
                    );
                }
            }
            let after = store.snapshot().unwrap();
            for target in extras {
                assert!(
                    selected.maintenance.contains(&target),
                    "projection was not cold seeded for {role:X}"
                );
                let desc: TribleSet = after.get(target).unwrap();
                let algorithm = descriptor::mapping_algorithm(&desc).unwrap().unwrap();
                assert_eq!(
                    driver
                        .registered()
                        .pending(&after, target, algorithm)
                        .unwrap(),
                    0,
                    "projection still unread for {role:X}"
                );
            }
            let facts: faculties::storage::FactArchive = stored.view().unwrap();
            assert_eq!(find!(name: Inline<inlineencodings::Handle<blobencodings::UTF8String>>, pattern!(&facts, [{ metadata::name: ?name }])).count(), if round == 0 {1} else {9});
        }
    }
}

#[test]
fn readable_unindexed_roots_are_not_maintenance_demand() {
    let host = SigningKey::from_bytes(&[103; 32]);
    let foreign = SigningKey::from_bytes(&[104; 32]);
    let mut store = MemoryRepo::for_host(host.verifying_key());
    let telemetry = store
        .collection(
            "foreign telemetry",
            CollectionPolicy::new(
                AdmissionPolicy::Open,
                AdmissionPolicy::direct(foreign.verifying_key()),
            ),
        )
        .unwrap();
    for n in 0..9 {
        store
            .commit(
                telemetry,
                &foreign,
                entity! { metadata::name: format!("sample {n}") },
            )
            .unwrap();
    }
    let mut selected =
        AllAccessible::discover(&store.snapshot().unwrap(), host.verifying_key(), []).unwrap();
    register_workspace_targets(&mut store, host.verifying_key(), &mut selected, []).unwrap();
    assert!(
        selected.sync.contains(&telemetry.handle()),
        "read admission is unchanged"
    );
    assert!(
        !selected.maintenance.contains(&telemetry.handle()),
        "readability is not a request to merge telemetry"
    );
}

#[test]
fn registered_services_are_maintained_but_foreign_and_withdrawn_workspaces_are_not() {
    use super::Event;
    use triblespace::core::collection::succinctarchive_union::simple_to_succinct;
    use triblespace::core::collection::{CollectionRead, CollectionRecordSelector, selection};
    let host = SigningKey::from_bytes(&[105; 32]);
    let peer = SigningKey::from_bytes(&[106; 32]);
    let mut store = MemoryRepo::for_host(host.verifying_key());
    let local_policy = faculties::collection_names::private_policy(host.verifying_key());
    let shared_policy = CollectionPolicy::new(
        AdmissionPolicy::Open,
        AdmissionPolicy::direct(peer.verifying_key()),
    );
    let config = store.collection("config", local_policy.clone()).unwrap();
    let queries = store
        .collection("wemm-queries", local_policy.clone())
        .unwrap();
    let archive = store
        .collection("selected shared archive", shared_policy.clone())
        .unwrap();
    let foreign = store
        .collection("unenrolled shared workspace", shared_policy)
        .unwrap();
    let withdrawn = store
        .collection("withdrawn private workspace", local_policy.clone())
        .unwrap();
    let unselected = store
        .collection("explicitly unselected workspace", local_policy)
        .unwrap();
    let unseen: triblespace::core::collection::Collection<blobencodings::SimpleArchive> = store.register_collection(entity! {
        metadata::tag: triblespace::core::collection::records::KIND_COLLECTION_DESCRIPTOR,
        triblespace::core::collection::records::collection_name: "private workspace never enrolled here",
        crate::node_schema::collection_role: schemas::message::DEFAULT_SCOPE_ID,
        triblespace::core::capability::policy::resource_policy*: faculties::collection_names::private_policy(host.verifying_key()).fragment(),
        triblespace::core::collection::records::collection_representation*: <blobencodings::SimpleArchive as triblespace::core::metadata::MetaDescribe>::describe(),
    }).unwrap();
    // A previous local workspace route must not be reclassified as a host service.
    let route = genid();
    store
        .commit(
            config,
            &host,
            entity! {
                &route @ schemas::config::config::selects: withdrawn.handle()
            } + entity! {
                metadata::tag: crate::node_schema::WORKSPACE,
                crate::node_schema::workspace_route: route.id
            },
        )
        .unwrap();
    selection::write_sync_selection(&mut store, config, &host, archive.handle(), true).unwrap();
    selection::write_sync_selection(&mut store, config, &host, unselected.handle(), false).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut indexes = Vec::new();
    for (source, author) in [
        (queries, &host),
        (archive, &peer),
        (foreign, &peer),
        (withdrawn, &host),
        (unselected, &host),
        (unseen, &host),
    ] {
        store
            .commit(source, author, entity! { metadata::name: "first" })
            .unwrap();
        let index = store.attach(source, simple_to_succinct()).unwrap();
        runtime
            .block_on(store.maintain_attached(index, &host))
            .unwrap();
        for n in 0..8 {
            store
                .commit(
                    source,
                    author,
                    entity! { metadata::name: format!("new {n}") },
                )
                .unwrap();
        }
        indexes.push(index);
    }
    let ignored = [foreign, withdrawn, unselected, unseen];
    let selectors = ignored
        .iter()
        .map(|root| CollectionRecordSelector::Collection(root.handle()))
        .chain(
            indexes[2..]
                .iter()
                .map(|index| CollectionRecordSelector::Collection(index.handle())),
        )
        .collect();
    let before = store.snapshot().unwrap();
    let records = before.select_records(&selectors).unwrap();
    let mut selected = AllAccessible::discover(&before, host.verifying_key(), []).unwrap();
    // Even a current role route cannot override an explicit opt-out.
    register_workspace_targets(
        &mut store,
        host.verifying_key(),
        &mut selected,
        [(schemas::message::DEFAULT_SCOPE_ID, unselected.handle())],
    )
    .unwrap();
    assert_eq!(selected.maintenance, {
        let mut expected = vec![indexes[0].handle(), indexes[1].handle()];
        expected.sort();
        expected
    });
    let mut driver =
        maintenance_driver(selected.maintenance.into_iter().map(Target::Handle)).unwrap();
    let mut hops = Vec::new();
    let pass = runtime
        .block_on(driver.tick(&mut store, &host, &mut |event| {
            if let Event::HopStarted { collection } = event {
                hops.push(collection);
            }
        }))
        .unwrap()
        .unwrap();
    assert_eq!(pass.failures, 0);
    assert!(ignored.iter().all(|root| !hops.contains(&root.handle())));
    let after = store.snapshot().unwrap();
    assert_eq!(
        after.select_records(&selectors).unwrap(),
        records,
        "excluded roots and images are not merged or published"
    );
    for index in &indexes[..2] {
        assert!(after.attached(*index).unwrap().residual().is_empty());
    }
    for index in &indexes[2..] {
        assert!(!after.attached(*index).unwrap().residual().is_empty());
    }
}

#[test]
fn raw_roles_do_not_create_index_demand() {
    let host = SigningKey::from_bytes(&[107; 32]);
    let mut store = MemoryRepo::for_host(host.verifying_key());
    let config = store
        .collection(
            "raw config",
            faculties::collection_names::private_policy(host.verifying_key()),
        )
        .unwrap();
    let erp = store
        .collection(
            "raw ERP",
            faculties::collection_names::private_policy(host.verifying_key()),
        )
        .unwrap();
    let mut selected =
        AllAccessible::discover(&store.snapshot().unwrap(), host.verifying_key(), []).unwrap();
    register_workspace_targets(
        &mut store,
        host.verifying_key(),
        &mut selected,
        [
            (schemas::config::DEFAULT_SCOPE_ID, config.handle()),
            (faculties_erp::bookkeeping::DEFAULT_SCOPE_ID, erp.handle()),
        ],
    )
    .unwrap();
    assert!(selected.maintenance.is_empty());
}
