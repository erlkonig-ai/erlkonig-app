//! A placement read that cannot see all of Spawn is an incomplete
//! observation. It says nothing about who is placed here, so the children
//! the node is running stay as they are. A known loss of authority still
//! fences them.
use super::*;
#[cfg(feature = "embedded-drive")]
use crate::runtime::placement::embedded;
use crate::runtime::placement::{hosted::Children, observe};
use faculties::relations::ProfileInput;
use faculties::storage::IncompleteAttachedRead;
use triblespace::core::blob::encodings::UnknownBlob;
use triblespace::core::repo::memoryrepo::MemoryRepo;
use triblespace::core::repo::{BlobStoreList, BlobStorePut};

const NAME: &str = "fixture-hosted";

/// A hosted provider stands behind every placement here, so a placed zooid
/// meets the live fixture child (busy) instead of a launcher. The node is
/// unswitched (no sync runs here): stranding a foundation is the legacy
/// record path these reads are about, unchanged by the keyed writer.
fn hosted_scratch(directory: &Path) -> Result<Scratch> {
    let (layout, signer) = unswitched_identity(&directory.join("node"))?;
    let policy = triblespace::core::collection::private_policy(signer.verifying_key());
    let mut fixture = Scratch::configure(
        layout,
        signer,
        policy,
        genid().id,
        &Fragment::empty(),
        false,
    )?;
    fixture.provision.provider = Provider::Claude;
    fixture.provision.launch.claude = "/bin/false".into();
    Ok(fixture)
}

fn parent_of(fixture: &Scratch, spawn: &Spawn) -> Spawn {
    Spawn::new(
        spawn.storage().clone(),
        LaunchConfig {
            parent_owned: true,
            ..fixture.provision.launch.clone()
        },
    )
    .with_launcher(fixture.launcher.clone())
}

fn spawn_scope(
    storage: &Storage,
) -> Result<
    triblespace::core::collection::Collection<
        triblespace::core::blob::encodings::simplearchive::SimpleArchive,
    >,
> {
    storage.with_pile(|pile, signer| {
        storage.open_collection_local(pile, schema::DEFAULT_SCOPE_ID, signer.verifying_key())
    })
}

fn stranded_facts() -> Result<Fragment> {
    let (late, _, _) = person_fragment(
        genid().id,
        ProfileInput {
            label: "fixture-late".into(),
            ..Default::default()
        },
    )?;
    Ok(late)
}

/// A Spawn commit arrives ahead of its bytes, and the views are maintained
/// past it, as other traffic does on a host: reads now select a foundation
/// they cannot read.
fn strand(storage: &Storage, late: &Fragment) -> Result<()> {
    let source = spawn_scope(storage)?;
    let upkeep = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    storage.with_pile(|pile, signer| {
        let arriving = MemoryRepo::default().commit(source, signer, late.clone())?;
        pile.insert(CollectionRecord::Commit(arriving))?;
        upkeep.block_on(faculties::storage::ensure_downstream(pile, source, signer))?;
        Ok(())
    })
}

/// The stranded commit's bytes arrive, as a sync would bring them, and the
/// views are maintained past them again.
fn bytes_arrive(storage: &Storage, late: &Fragment) -> Result<()> {
    let source = spawn_scope(storage)?;
    let upkeep = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    storage.with_pile(|pile, signer| {
        let mut elsewhere = MemoryRepo::default();
        elsewhere.commit(source, signer, late.clone())?;
        let carried = elsewhere.snapshot()?;
        for blob in carried.blobs() {
            let handle = blob?.handle;
            pile.put::<UnknownBlob, _>(carried.get::<triblespace::core::blob::Bytes, _>(handle)?)?;
        }
        upkeep.block_on(faculties::storage::ensure_downstream(pile, source, signer))?;
        Ok(())
    })
}

fn owner(fixture: &Scratch) -> Result<std::fs::File> {
    Ok(std::fs::File::create(
        fixture.layout.dir.join(".fixture-hosted.owner"),
    )?)
}

/// One pass of the placement loop over `children`, with what `run` hands
/// `observe`: this node's key as the host, an unset stop, and, where the
/// node embeds Drive, its (here empty) residents.
fn one_pass(
    fixture: &Scratch,
    spawn: &Spawn,
    parent: &Spawn,
    children: &mut Children,
) -> Result<()> {
    one_pass_with_maintenance(fixture, spawn, parent, children, false)
}

fn one_pass_with_maintenance(
    fixture: &Scratch,
    spawn: &Spawn,
    parent: &Spawn,
    children: &mut Children,
    maintenance_enabled: bool,
) -> Result<()> {
    let (_stop_sender, stop) = watch::channel(false);
    let state = Arc::new(Mutex::new(Status::default()));
    #[cfg(feature = "embedded-drive")]
    let mut residents = embedded::Residents::new(
        Default::default(),
        Arc::new(crate::loaded_faculty::MigratedGoalsListRuntime::new()),
    );
    let mut lost_runs = None;
    let mut placement_watch = PlacementWatch::default();
    observe(
        spawn,
        &fixture.provision,
        fixture.signer.verifying_key().to_inline(),
        maintenance_enabled,
        &stop,
        &state,
        &mut lost_runs,
        &mut placement_watch,
        (parent, children),
        #[cfg(feature = "embedded-drive")]
        (&mut residents, &|| unreachable!("no embedded placement in this fixture")),
    )
}

#[test]
fn placement_prepares_uncovered_resident_commit_only_when_maintenance_enabled() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let fixture = hosted_scratch(directory.path())?;
    let spawn = fixture.fixture_spawn()?;
    let parent = parent_of(&fixture, &spawn);
    let declared = publish(&spawn, NAME, PlaceWish::Here)?;
    let mut children = Children::default();
    let release = children.fixture_live(
        &declared.name,
        genid().id,
        declared.declaring.declaration,
        owner(&fixture)?,
    )?;

    // Commit a resident, unindexed foundation onto the Spawn root (simulating
    // a newly synced health/message commit on unified D_private).
    let root = spawn.storage().with_authored(|writer, runtime| {
        let signer = writer.key().id();
        let root = spawn.storage().open_collection_write_as(
            writer.store(),
            faculties::schemas::spawn::DEFAULT_SCOPE_ID,
            &signer,
            runtime,
        )?;
        writer.commit(
            root,
            entity! { triblespace::core::metadata::name: "fresh health report" },
        )?;
        writer.store().flush()?;
        Ok(root)
    })?;

    // With maintenance_enabled = false (e.g. Mac), placement must NOT publish
    // any index records and must fail closed with IncompleteAttachedRead.
    let before_records = spawn
        .storage()
        .with_authored(|writer, _| Ok(writer.store().snapshot()?.records()?.count()))?;
    let err = one_pass_with_maintenance(&fixture, &spawn, &parent, &mut children, false)
        .expect_err("maintenance_enabled=false must fail closed without writing");
    assert!(incomplete(&err), "{err:#}");
    let after_disabled = spawn
        .storage()
        .with_authored(|writer, _| Ok(writer.store().snapshot()?.records()?.count()))?;
    assert_eq!(after_disabled, before_records);

    // With maintenance_enabled = true (Sparks), owning placement runs bounded
    // durable prepare_fact_indexes and succeeds cleanly on the same pass.
    one_pass_with_maintenance(&fixture, &spawn, &parent, &mut children, true)?;
    assert_eq!(children.fixture_stopping(&declared.name), Some(false));

    // Confirm the index publication persisted durably (0 residual on fresh read).
    spawn.storage().with_authored(|writer, _| {
        let _facts = faculties::storage::stored_canonical_facts_complete(
            &writer.store().snapshot()?,
            root,
        )?;
        Ok(())
    })?;

    let _ = release.send(());
    Ok(())
}

#[test]
fn retry_incomplete_with_prepare_retries_on_progress_and_stops_on_unchanged_missing_blob() -> Result<()> {
    use crate::runtime::placement::retry_incomplete_with_prepare;
    let directory = tempfile::tempdir()?;
    let fixture = hosted_scratch(directory.path())?;
    let spawn = fixture.fixture_spawn()?;
    let declared = publish(&spawn, NAME, PlaceWish::Here)?;
    let host = fixture.signer.verifying_key().to_inline();

    let commit_uncovered = |label: &str| -> Result<()> {
        spawn.storage().with_authored(|writer, runtime| {
            let signer = writer.key().id();
            let root = spawn.storage().open_collection_write_as(
                writer.store(),
                faculties::schemas::spawn::DEFAULT_SCOPE_ID,
                &signer,
                runtime,
            )?;
            writer.commit(root, entity! { triblespace::core::metadata::name: label })?;
            writer.store().flush()?;
            Ok(())
        })
    };

    // Arm A: maintenance_enabled = false never prepares and fails closed immediately.
    commit_uncovered("burst-a")?;
    let mut calls = 0usize;
    let err = retry_incomplete_with_prepare(&spawn, false, || {
        calls += 1;
        spawn.placed(host)
    })
    .expect_err("maintenance_enabled=false must fail closed");
    assert!(incomplete(&err), "{err:#}");
    assert_eq!(calls, 1);

    // Arm B: maintenance_enabled = true retries across consecutive distinct
    // uncovered resident commits (burst-a, then burst-b arriving mid-retry)
    // and succeeds once caught up.
    let mut calls = 0usize;
    let placed = retry_incomplete_with_prepare(&spawn, true, || {
        calls += 1;
        if calls == 2 {
            commit_uncovered("burst-b")?;
        }
        spawn.placed(host)
    })?;
    assert_eq!(calls, 3, "expected attempt 1 (burst-a), attempt 2 (burst-b), attempt 3 (ok)");
    assert!(placed.here().any(|p| p.zooid == declared.zooid));

    // Arm C: a genuinely stranded unresident blob repeats the exact same
    // IncompleteAttachedRead after one prepare and stops immediately without
    // spinning through the remaining attempts.
    let late = stranded_facts()?;
    strand(spawn.storage(), &late)?;
    let mut stranded_calls = 0usize;
    let err = retry_incomplete_with_prepare(&spawn, true, || {
        stranded_calls += 1;
        spawn.placed(host)
    })
    .expect_err("unresident blob must still fail closed");
    assert!(incomplete(&err), "{err:#}");
    assert_eq!(
        stranded_calls, 2,
        "unchanged IncompleteAttachedRead must stop after 1 prepare instead of spinning"
    );
    Ok(())
}

#[test]
fn hosted_and_embedded_reads_prepare_uncovered_commit_only_when_maintenance_enabled() -> Result<()> {
    use crate::runtime::placement::retry_incomplete_with_prepare;
    let directory = tempfile::tempdir()?;
    let fixture = hosted_scratch(directory.path())?;
    let spawn = fixture.fixture_spawn()?;
    let declared = publish(&spawn, NAME, PlaceWish::Here)?;
    let people = faculties::relations::Relations::with_storage(spawn.storage().clone());

    let commit_uncovered = |label: &str| -> Result<()> {
        spawn.storage().with_authored(|writer, runtime| {
            let signer = writer.key().id();
            let root = spawn.storage().open_collection_write_as(
                writer.store(),
                faculties::schemas::spawn::DEFAULT_SCOPE_ID,
                &signer,
                runtime,
            )?;
            writer.commit(root, entity! { triblespace::core::metadata::name: label })?;
            writer.store().flush()?;
            Ok(())
        })
    };

    commit_uncovered("uncovered-for-show-and-occurrences")?;
    let err = retry_incomplete_with_prepare(&spawn, false, || spawn.show(&declared.name))
        .expect_err("maintenance_enabled=false must refuse unindexed spawn.show");
    assert!(incomplete(&err), "{err:#}");
    let view = retry_incomplete_with_prepare(&spawn, true, || spawn.show(&declared.name))?;
    assert_eq!(view.id, declared.zooid);

    commit_uncovered("uncovered-for-occurrences")?;
    let err = retry_incomplete_with_prepare(&spawn, false, || spawn.occurrences(declared.zooid))
        .expect_err("maintenance_enabled=false must refuse unindexed spawn.occurrences");
    assert!(incomplete(&err), "{err:#}");
    let _occs = retry_incomplete_with_prepare(&spawn, true, || spawn.occurrences(declared.zooid))?;

    commit_uncovered("uncovered-for-person-state")?;
    let _person = retry_incomplete_with_prepare(&spawn, true, || {
        people.person_state(&declared.name)
    })?;
    Ok(())
}

fn incomplete(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<IncompleteAttachedRead>().is_some())
}

#[test]
fn an_unreadable_spawn_foundation_leaves_running_children_running() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let fixture = hosted_scratch(directory.path())?;
    let spawn = fixture.fixture_spawn()?;
    let parent = parent_of(&fixture, &spawn);
    let declared = publish(&spawn, NAME, PlaceWish::Here)?;
    let mut children = Children::default();
    let release = children.fixture_live(
        &declared.name,
        genid().id,
        declared.declaring.declaration,
        owner(&fixture)?,
    )?;

    // A complete read: the zooid is placed here and its child runs on.
    one_pass(&fixture, &spawn, &parent, &mut children)?;
    assert_eq!(children.fixture_stopping(&declared.name), Some(false));

    // An incomplete read: unknown, not "nobody is placed here".
    let late = stranded_facts()?;
    strand(spawn.storage(), &late)?;
    let error = one_pass(&fixture, &spawn, &parent, &mut children)
        .expect_err("a stranded Spawn foundation must make the placement read fail");
    assert!(incomplete(&error), "{error:#}");
    assert_eq!(
        children.fixture_stopping(&declared.name),
        Some(false),
        "an incomplete placement read stopped a running child: {error:#}"
    );

    // Once the read is complete again it reconciles as usual: the zooid,
    // now at rest, is no longer placed here, and its child is fenced.
    bytes_arrive(spawn.storage(), &late)?;
    one_pass(&fixture, &spawn, &parent, &mut children)?;
    assert_eq!(children.fixture_stopping(&declared.name), Some(false));
    spawn.despawn(&DespawnRequest {
        name: declared.name.clone(),
        persona: PUBLISHER.into(),
        report: None,
        reason: None,
    })?;
    one_pass(&fixture, &spawn, &parent, &mut children)?;
    assert_eq!(children.fixture_stopping(&declared.name), Some(true));

    drop(release);
    drop(children);
    spawn.storage().close()?;
    Ok(())
}

#[test]
fn losing_write_authority_still_fences_running_children() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut fixture = hosted_scratch(directory.path())?;
    let mut node = fixture.node()?;
    let root = node.pile.collection(
        "read-only archive",
        CollectionPolicy::new(
            AdmissionPolicy::Open,
            AdmissionPolicy::direct(SigningKey::from_bytes(&[24; 32]).verifying_key()),
        ),
    )?;
    let config = node.config()?;
    let mut workspace = config.workspace(fixture.provision.workspace)?.unwrap();
    workspace
        .routes
        .insert(blockdag::DEFAULT_SCOPE_ID, root.handle());
    fixture.provision.workspace = node.put_workspace(&config, &workspace)?;
    node.close()?;

    let spawn = fixture.fixture_spawn()?;
    let parent = parent_of(&fixture, &spawn);
    let rights = schema::Rights::requested(spawn.storage(), &["read".into()])?;
    let declared = publish_with_rights(&spawn, NAME, PlaceWish::Here, Some(rights))?;
    let mut children = Children::default();
    let release = children.fixture_live(
        &declared.name,
        genid().id,
        declared.declaring.declaration,
        owner(&fixture)?,
    )?;

    let error = one_pass(&fixture, &spawn, &parent, &mut children)
        .expect_err("a workspace without Archive WRITE must refuse placement");
    assert!(format!("{error:#}").contains("Archive WRITE"), "{error:#}");
    assert_eq!(children.fixture_stopping(&declared.name), Some(true));

    drop(release);
    drop(children);
    spawn.storage().close()?;
    Ok(())
}

#[test]
fn a_binding_changed_under_the_same_id_still_fences_running_children() -> Result<()> {
    use crate::node_schema as attrs;
    use faculties::schemas::config::config;
    let directory = tempfile::tempdir()?;
    let fixture = hosted_scratch(directory.path())?;
    let spawn = fixture.fixture_spawn()?;
    let parent = parent_of(&fixture, &spawn);
    let declared = publish(&spawn, NAME, PlaceWish::Here)?;
    let mut children = Children::default();
    let release = children.fixture_live(
        &declared.name,
        genid().id,
        declared.declaring.declaration,
        owner(&fixture)?,
    )?;
    one_pass(&fixture, &spawn, &parent, &mut children)?;
    assert_eq!(children.fixture_stopping(&declared.name), Some(false));

    // A same-ID annotation adds a route to the enrolled revision: the
    // binding this executor's storage pinned is no longer the current one,
    // so reading placement fails, and that failure is not an incomplete read.
    let revision = fixture.provision.workspace;
    let root = spawn_scope(spawn.storage())?.handle();
    let mut node = fixture.node()?;
    let signer = fixture.signer.clone();
    let settings = faculties::collection_names::open(
        &mut node.pile,
        faculties::schemas::config::DEFAULT_SCOPE_ID,
        signer.verifying_key(),
    )?;
    node.pile.commit(
        settings,
        &signer,
        entity! { ExclusiveId::force_ref(&revision) @ attrs::workspace_route*: entity! {
            config::anchor: genid().id, config::selects: root,
        } },
    )?;
    node.close()?;

    let error = one_pass(&fixture, &spawn, &parent, &mut children)
        .expect_err("a changed binding must refuse placement");
    assert!(!incomplete(&error), "{error:#}");
    assert!(
        format!("{error:#}").contains("changed or is unavailable"),
        "{error:#}"
    );
    assert_eq!(children.fixture_stopping(&declared.name), Some(true));

    drop(release);
    drop(children);
    spawn.storage().close()?;
    Ok(())
}

#[test]
fn placement_acquires_missing_remote_foundation_only_when_maintenance_enabled() -> Result<()> {
    use crate::runtime::placement::retry_incomplete_with_prepare;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use triblespace::core::blob::Bytes;
    use triblespace::core::repo::pile::Pile;
    use triblespace::core::repo::StorageFlush;
    use triblespace_net::owner::{OwnerAcquisition, OwnerAnswer};

    let directory = tempfile::tempdir()?;
    let fixture = hosted_scratch(directory.path())?;
    let pile_path = fixture.layout.default_pile();
    let socket_path = directory.path().join("owner").join("owner.sock");

    let mut node = fixture.node()?;
    let workspace = node
        .config()?
        .runtime_workspace(fixture.provision.workspace)?
        .expect("workspace enrolled");
    let shared_pile = node.pile.clone();

    let delegating_storage = Storage::shared_from_pile(
        pile_path.clone(),
        Some(crate::node_keys::content_key(&fixture.layout.default_key())?),
        shared_pile.clone(),
        fixture.signer.verifying_key(),
    )
    .with_owner_socket(socket_path.clone())
    .with_workspace(workspace, fixture.signer.verifying_key());

    let spawn = Spawn::new(delegating_storage, fixture.provision.launch.clone())
        .with_launcher(fixture.launcher.clone());
    let parent = parent_of(&fixture, &spawn);
    let declared = publish(&spawn, NAME, PlaceWish::Here)?;
    let host = fixture.signer.verifying_key().to_inline();
    let mut children = Children::default();
    let release = children.fixture_live(
        &declared.name,
        genid().id,
        declared.declaring.declaration,
        owner(&fixture)?,
    )?;

    // Build two stranded remote commits whose bytes live only behind the
    // owner acquisition socket, plus a third whose peer is offline.
    let source = spawn_scope(spawn.storage())?;
    let late_disabled = stranded_facts()?;
    let late_enabled = stranded_facts()?;
    let late_offline = stranded_facts()?;
    let mut remote_blobs: HashMap<[u8; 32], Bytes> = HashMap::new();
    for fragment in [&late_disabled, &late_enabled] {
        let mut elsewhere = MemoryRepo::default();
        elsewhere.commit(source, &fixture.signer, fragment.clone())?;
        let carried = elsewhere.snapshot()?;
        for blob in carried.blobs() {
            let handle = blob?.handle;
            let bytes = carried.get::<Bytes, UnknownBlob>(handle)?;
            remote_blobs.insert(handle.raw, bytes);
        }
    }

    let remote_blobs = Arc::new(remote_blobs);
    let acquire_calls = Arc::new(AtomicUsize::new(0));
    let serve_pile = shared_pile.clone();
    let serve_blobs = Arc::clone(&remote_blobs);
    let serve_calls = Arc::clone(&acquire_calls);
    let owner_acq = OwnerAcquisition::serve_at(
        &pile_path,
        &socket_path,
        move |hash| -> std::pin::Pin<Box<dyn std::future::Future<Output = OwnerAnswer> + Send>> {
            let serve_pile = serve_pile.clone();
            let serve_blobs = Arc::clone(&serve_blobs);
            let serve_calls = Arc::clone(&serve_calls);
            Box::pin(async move {
                serve_calls.fetch_add(1, Ordering::SeqCst);
                let Some(bytes) = serve_blobs.get(&hash).cloned() else {
                    return OwnerAnswer::NoProvider { contacted: vec![] };
                };
                let put: Result<()> = serve_pile.with_pile(|pile: &mut Pile| {
                    pile.put::<UnknownBlob, _>(bytes)?;
                    pile.flush()?;
                    Ok(())
                });
                match put {
                    Ok(()) => OwnerAnswer::Readable,
                    Err(error) => OwnerAnswer::Failed(format!("{error:#}")),
                }
            })
        },
    )?;

    // Arm 1: maintenance_enabled = false must NOT call the owner socket or write.
    strand(spawn.storage(), &late_disabled)?;
    let before_records = spawn
        .storage()
        .with_authored(|writer, _| Ok(writer.store().snapshot()?.records()?.count()))?;
    let err = one_pass_with_maintenance(&fixture, &spawn, &parent, &mut children, false)
        .expect_err("maintenance_enabled=false must fail closed without acquiring");
    assert!(incomplete(&err), "{err:#}");
    assert_eq!(acquire_calls.load(Ordering::SeqCst), 0);
    let after_disabled = spawn
        .storage()
        .with_authored(|writer, _| Ok(writer.store().snapshot()?.records()?.count()))?;
    assert_eq!(after_disabled, before_records);

    // Arm 2: maintenance_enabled = true acquires both stranded remote foundations
    // through the owner socket, prepares durable Rank9, and succeeds on pass 1.
    strand(spawn.storage(), &late_enabled)?;
    one_pass_with_maintenance(&fixture, &spawn, &parent, &mut children, true)?;
    assert!(
        acquire_calls.load(Ordering::SeqCst) >= 2,
        "expected owner acquisition for both stranded remote foundations"
    );
    assert_eq!(children.fixture_stopping(&declared.name), Some(false));
    spawn.storage().with_authored(|writer, _| {
        let _facts = faculties::storage::stored_canonical_facts_complete(
            &writer.store().snapshot()?,
            source,
        )?;
        Ok(())
    })?;

    // Arm 3: when the owner answers NoProvider (offline peer), placement asks
    // once, stops on unchanged IncompleteAttachedRead, and still fails closed.
    let calls_before_offline = acquire_calls.load(Ordering::SeqCst);
    strand(spawn.storage(), &late_offline)?;
    let mut attempts = 0usize;
    let err = retry_incomplete_with_prepare(&spawn, true, || {
        attempts += 1;
        spawn.placed(host)
    })
    .expect_err("offline peer must still fail closed");
    assert!(incomplete(&err), "{err:#}");
    assert_eq!(attempts, 2);
    assert_eq!(
        acquire_calls.load(Ordering::SeqCst),
        calls_before_offline + 1
    );

    drop(release);
    drop(children);
    spawn.storage().close()?;
    drop(spawn);
    drop(parent);
    owner_acq.stop_and_join();
    drop(shared_pile);
    node.close()?;
    Ok(())
}


/// When `maintenance_enabled` is false (e.g. Mac with background maintenance off)
/// and an uncovered foundation leaves the canonical Rank9 index incomplete:
/// 1. Pass 1 fails closed (`IncompleteAttachedRead`) and arms the O(1) Rank9 gate,
///    even on cold boot when `children.recovered == false`.
/// 2. Subsequent raw commits into the source collection hit the O(1) gate with
///    zero full re-scans across both `observe` and `observe_rule_with_gate`,
///    keeping `IncompleteAttachedRead` status and fail-closed authority intact.
/// 3. External maintenance publishing into Rank9 invalidates both gates on the
///    very next pass even while `maintenance_enabled` remains false.
/// 4. Flipping `maintenance_enabled` from false to true invalidates both gates
///    immediately and prepares Rank9 on its own.
#[test]
fn maintenance_disabled_incomplete_gate_skips_raw_commits_and_wakes_on_rank9_or_enable()
-> Result<()> {
    use crate::runtime::placement::{
        IncompleteRank9Gate, PlacementWatch, observe_rule_with_gate,
    };

    let dir = tempfile::tempdir()?;
    let fixture = hosted_scratch(dir.path())?;
    let host = fixture.signer.verifying_key().to_inline();
    let spawn = fixture.fixture_spawn()?;
    let parent = parent_of(&fixture, &spawn);
    let mut children = Children::default();
    let mut watch = PlacementWatch::default();
    let mut rule_gate = IncompleteRank9Gate::default();
    let source = spawn_scope(spawn.storage())?;

    let append_unindexed = |label: &str| -> Result<()> {
        let (frag, _, _) = person_fragment(
            genid().id,
            ProfileInput {
                label: label.into(),
                ..Default::default()
            },
        )?;
        spawn.storage().with_pile(|pile, signer| {
            let mut elsewhere = MemoryRepo::default();
            let rec = elsewhere.commit(source, signer, frag)?;
            let snap = elsewhere.snapshot()?;
            for blob in snap.blobs() {
                let handle = blob?.handle;
                pile.put::<UnknownBlob, _>(snap.get::<triblespace::core::blob::Bytes, _>(handle)?)?;
            }
            pile.insert(CollectionRecord::Commit(rec))?;
            Ok(())
        })
    };

    append_unindexed("unindexed-1")?;

    let run_observe = |watch: &mut PlacementWatch,
                       children: &mut Children,
                       maint: bool|
     -> Result<()> {
        let (_stop_tx, stop) = watch::channel(false);
        let state = Arc::new(Mutex::new(Status::default()));
        let mut lost = None;
        #[cfg(feature = "embedded-drive")]
        let mut residents = embedded::Residents::new(
            Default::default(),
            Arc::new(crate::loaded_faculty::MigratedGoalsListRuntime::new()),
        );
        #[cfg(feature = "embedded-drive")]
        let session = || unreachable!("no embedded placement in this fixture");
        observe(
            &spawn,
            &fixture.provision,
            host,
            maint,
            &stop,
            &state,
            &mut lost,
            watch,
            (&parent, children),
            #[cfg(feature = "embedded-drive")]
            (&mut residents, &session),
        )
    };

    let mut rule_scans = 0usize;
    let run_rule = |rule_gate: &mut IncompleteRank9Gate,
                    rule_scans: &mut usize,
                    maint: bool|
     -> Result<()> {
        observe_rule_with_gate(&spawn, maint, rule_gate, || {
            *rule_scans += 1;
            spawn.storage().with_authored(|writer, _| {
                let _facts = faculties::storage::stored_canonical_facts_complete(
                    &writer.store().snapshot()?,
                    source,
                )?;
                Ok(())
            })
        })
    };

    // Pass 1 (cold boot, children.recovered == false, maintenance_enabled == false):
    // both observe and rule observer fail closed and arm their O(1) Rank9 gates.
    let err1 = run_observe(&mut watch, &mut children, false)
        .expect_err("pass 1 must fail closed on unindexed foundation");
    assert!(incomplete(&err1), "{err1:#}");
    assert_eq!(watch.incomplete_rank9.hits, 0);

    let rerr1 = run_rule(&mut rule_gate, &mut rule_scans, false)
        .expect_err("rule pass 1 must fail closed on unindexed foundation");
    assert!(incomplete(&rerr1), "{rerr1:#}");
    assert_eq!(rule_scans, 1);
    assert_eq!(rule_gate.hits, 0);

    // Passes 2 & 3: append two more raw commits while maintenance_enabled == false.
    // Both gates must hit in O(1) without re-scanning the collection.
    for (idx, label) in ["unindexed-2", "unindexed-3"].iter().enumerate() {
        append_unindexed(label)?;
        let err = run_observe(&mut watch, &mut children, false)
            .expect_err("raw commits must stay gated while Rank9 is unchanged");
        assert!(
            format!("{err:#}").contains("cannot read"),
            "cached error must preserve IncompleteAttachedRead text: {err:#}"
        );
        assert_eq!(watch.incomplete_rank9.hits, idx + 1);

        let rerr = run_rule(&mut rule_gate, &mut rule_scans, false)
            .expect_err("rule gate must stay active across raw commits");
        assert!(
            format!("{rerr:#}").contains("cannot read"),
            "cached rule error must preserve IncompleteAttachedRead text: {rerr:#}"
        );
        assert_eq!(rule_scans, 1, "rule observer must not re-scan while Rank9 is unchanged");
        assert_eq!(rule_gate.hits, idx + 1);
    }

    // Pass 4: external maintenance publishes Rank9 while maintenance_enabled is STILL false.
    // Both gates must invalidate immediately and succeed cleanly.
    let upkeep = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    spawn.storage().with_pile(|pile, signer| {
        upkeep.block_on(faculties::storage::ensure_downstream(pile, source, signer))?;
        Ok(())
    })?;

    run_observe(&mut watch, &mut children, false)
        .expect("external Rank9 publication must invalidate observe gate immediately");
    assert_eq!(watch.incomplete_rank9.hits, 2);

    run_rule(&mut rule_gate, &mut rule_scans, false)
        .expect("external Rank9 publication must invalidate rule gate immediately");
    assert_eq!(rule_scans, 2);
    assert_eq!(rule_gate.hits, 2);

    // Pass 5 & 6: append another unindexed commit while maintenance_enabled == false
    // to re-arm both gates, then flip maintenance_enabled -> true (NO external upkeep)
    // and confirm both gates immediately clear and observe self-prepares Rank9.
    append_unindexed("unindexed-4")?;
    assert!(run_observe(&mut watch, &mut children, false).is_err());
    assert!(run_rule(&mut rule_gate, &mut rule_scans, false).is_err());
    assert_eq!(rule_scans, 3);
    // One gated hit while still disabled:
    assert!(run_observe(&mut watch, &mut children, false).is_err());
    assert_eq!(watch.incomplete_rank9.hits, 3);
    assert!(run_rule(&mut rule_gate, &mut rule_scans, false).is_err());
    assert_eq!(rule_gate.hits, 3);
    assert_eq!(rule_scans, 3);

    // Flip maintenance_enabled -> true: observe immediately clears its gate and
    // prepares Rank9 durably, then rule observer immediately clears its gate and succeeds!
    run_observe(&mut watch, &mut children, true)
        .expect("enabling maintenance must immediately clear gate and prepare Rank9");
    assert_eq!(watch.incomplete_rank9.hits, 3);
    run_rule(&mut rule_gate, &mut rule_scans, true)
        .expect("enabling maintenance must immediately clear rule gate");
    assert_eq!(rule_scans, 4);
    assert_eq!(rule_gate.hits, 3);

    drop(children);
    spawn.storage().close()?;
    drop(spawn);
    drop(parent);
    Ok(())
}

#[test]
fn retry_prewrite_incomplete_with_prepare_only_retries_attested_prewrite_errors() -> Result<()> {
    use crate::runtime::placement::{prewrite_incomplete_read, retry_prewrite_incomplete_with_prepare};
    use faculties::spawn::PendingBeforeWrite;

    let directory = tempfile::tempdir()?;
    let fixture = hosted_scratch(directory.path())?;
    let spawn = fixture.fixture_spawn()?;
    let declared = publish(&spawn, NAME, PlaceWish::Here)?;
    let host = fixture.signer.verifying_key().to_inline();

    let commit_uncovered = |label: &str| -> Result<()> {
        spawn.storage().with_authored(|writer, runtime| {
            let signer = writer.key().id();
            let root = spawn.storage().open_collection_write_as(
                writer.store(),
                faculties::schemas::spawn::DEFAULT_SCOPE_ID,
                &signer,
                runtime,
            )?;
            writer.commit(root, entity! { triblespace::core::metadata::name: label })?;
            writer.store().flush()?;
            Ok(())
        })
    };

    // Negative control: a bare IncompleteAttachedRead WITHOUT PendingBeforeWrite
    // (as a post-write failure would be) is NEVER retried even when maintenance_enabled=true.
    commit_uncovered("unattested-burst")?;
    let mut unattested_calls = 0usize;
    let err = retry_prewrite_incomplete_with_prepare(&spawn, true, || {
        unattested_calls += 1;
        spawn.placed(host)
    })
    .expect_err("unattested IncompleteAttachedRead must not be retried");
    assert!(incomplete(&err), "{err:#}");
    assert!(!prewrite_incomplete_read(&err), "{err:#}");
    assert_eq!(unattested_calls, 1);

    // Positive control: an attested PendingBeforeWrite + IncompleteAttachedRead
    // prepares Rank9 and retries cleanly when maintenance_enabled=true.
    let mut attested_calls = 0usize;
    let placed = retry_prewrite_incomplete_with_prepare(&spawn, true, || {
        attested_calls += 1;
        spawn.placed(host).map_err(|error| {
            if incomplete(&error) {
                error.context(PendingBeforeWrite {
                    stage: "test prewrite read",
                })
            } else {
                error
            }
        })
    })?;
    assert_eq!(attested_calls, 2);
    assert!(placed.here().any(|p| p.zooid == declared.zooid));

    spawn.storage().close()?;
    Ok(())
}
