//! Cold, remote-authored workspaces: no foreground reader primes an index.
use super::{maintenance_driver, register_workspace_targets, AllAccessible, Target};
use ed25519_dalek::SigningKey;
use faculties::schemas;
use triblespace::core::collection::{CollectionPolicy, AdmissionPolicy, CollectionStoreExt, CollectionSnapshotExt};
use triblespace::core::repo::{memoryrepo::MemoryRepo, SnapshotSource};
use triblespace::core::metadata;
use triblespace::prelude::*;

#[test]
fn cold_workspace_covers_every_stored_role_after_remote_appends() {
    let host = SigningKey::from_bytes(&[101;32]);
    let author = SigningKey::from_bytes(&[102;32]);
    let mut store = MemoryRepo::for_host(host.verifying_key());
    let roles = [
        schemas::compass::DEFAULT_SCOPE_ID, schemas::files::DEFAULT_SCOPE_ID,
        schemas::relations::DEFAULT_SCOPE_ID, schemas::message::DEFAULT_SCOPE_ID,
        schemas::wiki::DEFAULT_SCOPE_ID, schemas::mail::DEFAULT_SCOPE_ID,
        schemas::teams::DEFAULT_SCOPE_ID, schemas::discord::DEFAULT_SCOPE_ID,
        schemas::blockdag::DEFAULT_SCOPE_ID, schemas::memory::DEFAULT_SCOPE_ID,
        schemas::memory::DEFAULT_COMB_SCOPE_ID, schemas::habit::DEFAULT_SCOPE_ID,
        schemas::status::DEFAULT_SCOPE_ID, schemas::cognition::DEFAULT_SCOPE_ID,
        schemas::decide::DEFAULT_SCOPE_ID, schemas::posture::DEFAULT_POLICY_SCOPE_ID,
        schemas::posture::DEFAULT_SCAN_SCOPE_ID, schemas::swarm_health::DEFAULT_SCOPE_ID,
        schemas::body::DEFAULT_SCOPE_ID, schemas::atlas::DEFAULT_SCOPE_ID,
        schemas::quota::DEFAULT_SCOPE_ID, schemas::headspace::DEFAULT_SCOPE_ID,
        schemas::planner::DEFAULT_SCOPE_ID, schemas::alarm::DEFAULT_SCOPE_ID,
        schemas::spawn::DEFAULT_SCOPE_ID,
    ];
    let sources: Vec<_> = roles.iter().map(|role| {
        let source = store.collection(&format!("remote workspace {role:X}"), CollectionPolicy::new(
            AdmissionPolicy::direct(host.verifying_key()), AdmissionPolicy::direct(author.verifying_key())
        )).unwrap();
        store.commit(source, &author, entity!{ metadata::name: "first" }).unwrap();
        (*role, source)
    }).collect();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    for round in 0..2 {
        if round == 1 {
            for (_, source) in &sources {
                // Eight additional foundations also cross a carry boundary.
                for n in 0..8 { store.commit(*source, &author, entity!{ metadata::name: format!("later {n}") }).unwrap(); }
            }
        }
        let snapshot = store.snapshot().unwrap();
        let mut selected = AllAccessible::discover(&snapshot, host.verifying_key(), sources.iter().map(|(_,c)| c.handle())).unwrap();
        register_workspace_targets(&mut store, &mut selected, sources.iter().map(|(r,c)| (*r,c.handle()))).unwrap();
        let mut driver = maintenance_driver(selected.maintenance.iter().copied().map(Target::Handle)).unwrap();
        let pass = rt.block_on(driver.tick(&mut store, &host, &mut |_| {})).unwrap().unwrap();
        assert_eq!(pass.failures, 0);
        for (role, source) in &sources {
            // Constructing a descriptor AFTER upkeep cannot supply missing MAPs.
            let (_, rank9) = faculties::storage::attach_fact_indexes(&mut store, *source).unwrap();
            let after = store.snapshot().unwrap();
            let stored = after.attached(rank9).unwrap();
            assert!(stored.residual().is_empty(), "role {} still unread on pass {round}", faculties::collection_names::require_name(*role));
            let facts: faculties::storage::FactArchive = stored.view().unwrap();
            assert_eq!(find!(name: Inline<inlineencodings::Handle<blobencodings::UTF8String>>, pattern!(&facts, [{ metadata::name: ?name }])).count(), if round == 0 {1} else {9});
        }
    }
}

#[test]
fn readable_unindexed_roots_are_not_maintenance_demand() {
    let host = SigningKey::from_bytes(&[103;32]);
    let foreign = SigningKey::from_bytes(&[104;32]);
    let mut store = MemoryRepo::for_host(host.verifying_key());
    let telemetry = store.collection("foreign telemetry", CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::direct(foreign.verifying_key()))).unwrap();
    for n in 0..9 { store.commit(telemetry, &foreign, entity!{ metadata::name: format!("sample {n}") }).unwrap(); }
    let mut selected = AllAccessible::discover(&store.snapshot().unwrap(), host.verifying_key(), []).unwrap();
    register_workspace_targets(&mut store, &mut selected, []).unwrap();
    assert!(selected.sync.contains(&telemetry.handle()), "read admission is unchanged");
    assert!(!selected.maintenance.contains(&telemetry.handle()), "readability is not a request to merge telemetry");
}
