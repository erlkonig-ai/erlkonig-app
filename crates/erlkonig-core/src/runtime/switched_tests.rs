//! A switched node on its typed key: its configuration is the keyed
//! successor, its own writes are keyed, and it reports H as its identity.
use super::*;
use triblespace::core::collection::selection::{self, Selection};
use triblespace::core::collection::{
    CollectionRead, CollectionRecord, CollectionRecordSelector, CollectionSnapshotExt,
};
use triblespace::core::repo::KeyedCommitRead;
use triblespace::core::signing_key_file::{self, LoadedKey};
use triblespace::prelude::*;

fn wait_for(app: &Runtime, predicate: impl Fn(&Status) -> bool) -> Status {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let status = app.status();
        if predicate(&status) {
            return status;
        }
        assert!(Instant::now() < deadline, "timed out: {status:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// A fresh node through the switch: its legacy key (now retained) and its
/// typed key, read from the key files themselves.
fn switched_node(
    root: &Path,
) -> (
    Layout,
    ed25519_dalek::SigningKey,
    triblespace::core::signing::Signer,
) {
    let layout = Layout::new(root.join("data"));
    std::fs::create_dir(&layout.dir).unwrap();
    let legacy = init::prepare(&layout.bootstrap()).unwrap();
    crate::node_keys::switched_fixture(&layout.default_key());
    let LoadedKey::Typed(typed) = signing_key_file::load_any(&layout.default_key()).unwrap() else {
        panic!("the switch leaves a typed self.key");
    };
    (layout, legacy, typed)
}

fn settings(maintenance_enabled: bool) -> NodeSettings {
    NodeSettings {
        mcp_port: 0,
        maintenance_enabled,
        relays: Some(Default::default()),
        mesh_seeds: Default::default(),
    }
}

/// The cold-config trap: an enrolled root a switched node's keyed
/// configuration leaves Unset stays Unset, and an explicit Unselected stays
/// unselected, across the controller's actual polls, a cold reopen, and an
/// explicit workspace publication that names the unselected root again.
#[test]
fn switched_config_keeps_unset_and_unselected_across_reopen_and_controller_poll() {
    use crate::node_schema as attrs;
    use faculties::schemas::config::config;
    use triblespace::core::metadata;
    let dir = tempfile::tempdir().unwrap();
    let (layout, _, typed) = switched_node(dir.path());
    let mut node = NodeStore::open_node(&layout.default_pile(), &layout.default_key()).unwrap();
    assert_eq!(
        node.config.handle(),
        selection::keyed_config_handle(&typed.public_key()).unwrap(),
        "a switched node's configuration is its keyed successor"
    );
    let view = node.config().unwrap();
    node.put_settings(&view, &settings(false)).unwrap();
    let writer = node.writer.clone();
    let unset = writer.private_collection(&mut node.pile, "unset root").unwrap();
    let unselected = writer
        .private_collection(&mut node.pile, "unselected root")
        .unwrap();
    // An enrolled workspace revision written as a projection writes it: the
    // routes alone, no selection for either root.
    let mut routes = Fragment::empty();
    for (role, root) in [
        (faculties::schemas::message::DEFAULT_SCOPE_ID, unset.handle()),
        (faculties::schemas::files::DEFAULT_SCOPE_ID, unselected.handle()),
    ] {
        routes += entity! { config::anchor: role, config::selects: root };
    }
    let anchor = genid().id;
    let revision = entity! {
        metadata::tag: attrs::WORKSPACE, config::anchor: anchor,
        attrs::enrolled: true, metadata::name: "projected",
        attrs::workspace_route*: routes,
    };
    let revision_id = revision.root().unwrap();
    writer.commit(&mut node.pile, node.config, revision).unwrap();
    let keyed = writer.keyed().unwrap().clone();
    selection::write_keyed_sync_selection(
        &mut node.pile,
        node.config,
        keyed.signer(),
        unselected.handle(),
        false,
    )
    .unwrap();
    node.pile.flush().unwrap();
    assert!(node.config().unwrap().workspace(revision_id).unwrap().is_some());
    assert_eq!(node.initialize_workspace_sync().unwrap(), 0);
    node.close().unwrap();

    let selections = |layout: &Layout| {
        let mut node =
            NodeStore::open_node(&layout.default_pile(), &layout.default_key()).unwrap();
        let facts = node.writer.config_facts(&node.pile.snapshot().unwrap()).unwrap();
        let found = (
            selection::sync_selection(&facts, unset.handle()),
            selection::sync_selection(&facts, unselected.handle()),
        );
        node.close().unwrap();
        found
    };
    for _ in 0..2 {
        // Each start is a cold reopen; the controller polls the
        // configuration every 200 ms and runs its workspace bootstrap.
        let mut app = Runtime::start_with_guard(&layout, Arc::new(|| Ok(()))).unwrap();
        let first = wait_for(&app, |s| s.config_generation >= 1).config_generation;
        thread::sleep(Duration::from_millis(1200));
        app.put_settings(&app.config().unwrap(), &settings(true))
            .unwrap();
        wait_for(&app, |s| s.config_generation > first && s.node.maintenance_running);
        thread::sleep(Duration::from_millis(600));
        app.put_settings(&app.config().unwrap(), &settings(false))
            .unwrap();
        wait_for(&app, |s| !s.node.maintenance_running);
        app.finish().unwrap();
        assert_eq!(
            selections(&layout),
            (Selection::Unset, Selection::Unselected)
        );
    }

    // An explicit publication names the unselected root in a new workspace:
    // an Unset root it names is selected, the explicit Unselected stays.
    let mut node = NodeStore::open_node(&layout.default_pile(), &layout.default_key()).unwrap();
    let fresh = node
        .writer
        .clone()
        .private_collection(&mut node.pile, "fresh root")
        .unwrap();
    let mut workspace = crate::workspace::Workspace::new("explicit");
    workspace
        .routes
        .insert(faculties::schemas::files::DEFAULT_SCOPE_ID, unselected.handle());
    workspace
        .routes
        .insert(faculties::schemas::compass::DEFAULT_SCOPE_ID, fresh.handle());
    let view = node.config().unwrap();
    node.put_workspace(&view, &workspace).unwrap();
    let facts = node.writer.config_facts(&node.pile.snapshot().unwrap()).unwrap();
    assert_eq!(
        selection::sync_selection(&facts, fresh.handle()),
        Selection::Selected
    );
    assert_eq!(
        selection::sync_selection(&facts, unselected.handle()),
        Selection::Unselected
    );
    node.close().unwrap();
    assert_eq!(
        selections(&layout),
        (Selection::Unset, Selection::Unselected)
    );
}

/// Every legacy record (COMMIT, MERGE, DERIVE, ATTACH) `snapshot` holds,
/// with the collection and the Ed25519 key it was signed by.
fn legacy_records(snapshot: &PileSnapshot) -> Vec<(CollectionHandle, [u8; 32])> {
    let mut legacy = Vec::new();
    for handle in snapshot.collections().unwrap() {
        let selection = [CollectionRecordSelector::Collection(handle)]
            .into_iter()
            .collect();
        for record in snapshot.select_records(&selection).unwrap() {
            let key = match record {
                CollectionRecord::Commit(record) => record.public_key(),
                CollectionRecord::Merge(record) => record.public_key(),
                CollectionRecord::Derive(record) => record.public_key(),
                CollectionRecord::Attach(record) => record.public_key(),
            };
            legacy.push((handle, key.raw));
        }
    }
    legacy
}

/// On a switched node, status, `config_inspect` and health name H, the
/// typed /38 endpoint handle, as the node's identity; the retained key is
/// its placement name only. A cold reopen reports the same.
#[test]
fn a_switched_node_reports_its_typed_handle_in_status_config_inspect_and_health_after_a_cold_reopen()
 {
    use faculties::mcp::{Bytes, Faculty};
    use faculties::out::{Out, Part};
    use triblespace_net::health_record::attrs as health;
    let dir = tempfile::tempdir().unwrap();
    let (layout, legacy, typed) = switched_node(dir.path());
    let handle = typed.public_key().get_handle();
    let h = hex::encode(handle.raw);
    let place = hex::encode(legacy.verifying_key().as_bytes());
    let mut node = NodeStore::open_node(&layout.default_pile(), &layout.default_key()).unwrap();
    let writer = node.writer.clone();
    let destination = writer
        .private_collection(&mut node.pile, "health fixture")
        .unwrap();
    let view = node.config().unwrap();
    node.put_settings(&view, &settings(false)).unwrap();
    let view = node.config().unwrap();
    node.set_health_destination(&view, Some(destination.handle()))
        .unwrap();
    node.close().unwrap();

    for _ in 0..2 {
        let mut app = Runtime::start_with_guard(&layout, Arc::new(|| Ok(()))).unwrap();
        let status = wait_for(&app, |s| s.node.sync_running);
        assert_eq!(status.node_id.as_deref(), Some(h.as_str()));
        assert_eq!(status.node.node_id.as_deref(), Some(h.as_str()));
        assert_eq!(status.node.place.as_deref(), Some(place.as_str()));
        let serialized = serde_json::to_string(&status).unwrap();
        assert_eq!(
            serialized.matches(&place).count(),
            1,
            "the retained key appears as the place only: {serialized}"
        );

        let (stop, _) = watch::channel(false);
        let (services, _) = ServiceControl::new(app.status.clone(), stop);
        let config = ConfigMcp::new(
            app.binding().clone(),
            app.node.clone(),
            "http://127.0.0.1:0/".into(),
            0,
            services,
        );
        let mut text = String::new();
        config
            .call(
                "config_inspect",
                Bytes::from(b"{}".to_vec()),
                &mut Out::new(&mut |part| {
                    if let Part::Text { text: value } = part {
                        text.push_str(&value);
                    }
                    Ok(())
                }),
            )
            .unwrap();
        let inspected: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(inspected["node_id"], h.as_str());
        assert_eq!(inspected["place"], place.as_str());

        // Health: keyed reports by H, observer named by its handle, nothing
        // signed or named by the retained key.
        let deadline = Instant::now() + Duration::from_secs(20);
        let facts = loop {
            let facts = with_node(&app.node, |node| {
                let snapshot = node.pile.snapshot()?;
                if snapshot.keyed_commits(destination.handle())?.is_empty() {
                    return Ok(None);
                }
                let facts: TribleSet = snapshot.collection(destination)?.view()?;
                Ok(Some(facts))
            })
            .unwrap();
            if let Some(facts) = facts {
                break facts;
            }
            assert!(Instant::now() < deadline, "no health report: {:?}", app.status());
            thread::sleep(Duration::from_millis(50));
        };
        let observers: Vec<triblespace::core::capability::keyed::Principal> =
            find!(key: triblespace::core::capability::keyed::Principal,
                pattern!(&facts, [{ _?node @ health::endpoint_key: ?key }]))
                .collect();
        assert!(!observers.is_empty() && observers.iter().all(|key| *key == handle));
        assert!(
            find!(key: ed25519_dalek::VerifyingKey, pattern!(&facts, [{ _?node @ health::endpoint: ?key }]))
                .next()
                .is_none(),
            "no health observer is named by an Ed25519 key"
        );
        // Beside H, the observer says its placement name as Spawn's `host`,
        // a name for the peer view to read: the retained key's public half,
        // and only that.
        let places: Vec<ed25519_dalek::VerifyingKey> = find!(
            place: ed25519_dalek::VerifyingKey,
            pattern!(&facts, [{ _?node @
                health::endpoint_key: &handle,
                faculties::schemas::spawn::spawn::host: ?place,
            }])
        )
        .collect();
        assert!(!places.is_empty(), "the observer says its placement name");
        assert!(
            places.iter().all(|key| hex::encode(key.as_bytes()) == place),
            "only the retained key's public half: {places:?}"
        );
        app.finish().unwrap();
    }
    let snapshot = crate::node_store::read_only_snapshot_as(
        &layout.default_pile(),
        faculties::storage::Host::Keyed(handle),
    )
    .unwrap();
    let legacy_records = legacy_records(&snapshot);
    assert!(legacy_records.is_empty(), "{legacy_records:?}");
}

/// What a switched node itself writes while it runs sync and maintenance --
/// configuration, workspaces, health, metrics and service events, and the
/// keyed ATTACHes of its maintenance -- is keyed: the pile holds no legacy
/// COMMIT, MERGE, DERIVE or ATTACH at all.
#[test]
fn a_switched_node_appends_no_legacy_record_while_it_syncs_and_maintains() {
    let dir = tempfile::tempdir().unwrap();
    let (layout, legacy, typed) = switched_node(dir.path());
    let mut node = NodeStore::open_node(&layout.default_pile(), &layout.default_key()).unwrap();
    let writer = node.writer.clone();
    let destination = writer
        .private_collection(&mut node.pile, "health fixture")
        .unwrap();
    let view = node.config().unwrap();
    node.put_settings(&view, &settings(true)).unwrap();
    let view = node.config().unwrap();
    node.set_health_destination(&view, Some(destination.handle()))
        .unwrap();
    let view = node.config().unwrap();
    let revision = node.create_workspace(&view, "Keyed bundle").unwrap();
    let workspace = node.config().unwrap().workspace(revision).unwrap().unwrap();
    let message = workspace.routes[&faculties::schemas::message::DEFAULT_SCOPE_ID];
    let message = triblespace::core::collection::Collection::open(
        &node.pile.snapshot().unwrap(),
        message,
    )
    .unwrap();
    writer
        .commit(
            &mut node.pile,
            message,
            entity! { triblespace::core::metadata::name: "a keyed message" },
        )
        .unwrap();
    let (config, metrics) = (node.config.handle(), node.metrics.handle());
    node.close().unwrap();

    let mut app = Runtime::start_with_guard(&layout, Arc::new(|| Ok(()))).unwrap();
    let status = wait_for(&app, |s| {
        s.node.sync_running && s.node.maintenance_running && s.maintenance_publications > 0
    });
    thread::sleep(Duration::from_millis(500));
    app.finish().unwrap();

    let snapshot = crate::node_store::read_only_snapshot_as(
        &layout.default_pile(),
        faculties::storage::Host::Keyed(typed.public_key().get_handle()),
    )
    .unwrap();
    let legacy_records = legacy_records(&snapshot);
    assert!(
        legacy_records.is_empty(),
        "a switched node appended legacy records: {legacy_records:?} (retained key {})",
        hex::encode(legacy.verifying_key().as_bytes())
    );
    // What it wrote is there, as keyed COMMITs: configuration, metrics and
    // service events, health, and content.
    for (what, handle) in [
        ("configuration", config),
        ("metrics", metrics),
        ("health", destination.handle()),
        ("content", message.handle()),
    ] {
        assert!(
            !snapshot.keyed_commits(handle).unwrap().is_empty(),
            "no keyed COMMIT in the node's {what}"
        );
    }
    // Its maintenance published keyed ATTACHes (counted above, by hop), the
    // only attachments its store believes.
    assert!(status.maintenance_publications > 0);
}

/// Content written before the switch stays readable on the switched node:
/// a legacy collection reads as the retained key, the historical subject
/// its READ policy names, which signs nothing; the legacy configuration
/// stays readable for history; and the node does not take it for its own
/// configuration or write it.
#[test]
fn legacy_content_stays_readable_on_a_switched_node() {
    use triblespace::core::metadata;
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().join("data"));
    std::fs::create_dir(&layout.dir).unwrap();
    let legacy = init::prepare(&layout.bootstrap()).unwrap();
    let mut before = NodeStore::open(&layout.default_pile(), legacy.clone()).unwrap();
    let view = before.config().unwrap();
    before.put_settings(&view, &settings(false)).unwrap();
    let old = before
        .writer
        .clone()
        .private_collection(&mut before.pile, "pre-switch notes")
        .unwrap();
    before
        .pile
        .commit(old, &legacy, entity! { metadata::name: "written before the switch" })
        .unwrap();
    before.close().unwrap();
    crate::node_keys::switched_fixture(&layout.default_key());
    let binding = NodeBinding {
        pile: layout.default_pile(),
        key: layout.default_key(),
        signer: legacy.verifying_key().to_bytes(),
    };

    let discovery = crate::workspace::Discovery::open(&binding).unwrap();
    let probed = discovery.probe(old.handle()).unwrap();
    assert!(probed.read, "legacy content reads as the retained key");
    assert!(!probed.write, "a switched node does not write a legacy collection");

    let mut node = NodeStore::open_node(&layout.default_pile(), &layout.default_key()).unwrap();
    let snapshot = node.pile.snapshot().unwrap();
    let facts: TribleSet = snapshot.collection(old).unwrap().view().unwrap();
    assert!(!facts.is_empty(), "the pre-switch note reads on the switched node");
    // The legacy configuration is history: readable, not this node's.
    let history = triblespace::core::collection::Collection::open(
        &snapshot,
        faculties::config::handle(legacy.verifying_key()),
    )
    .unwrap();
    let history = crate::node_store::ConfigView::from_snapshot(snapshot.clone(), history).unwrap();
    assert!(!history.settings().unwrap().maintenance_enabled);
    assert_eq!(history.settings().unwrap().mcp_port, 0);
    assert_ne!(node.config.handle(), faculties::config::handle(legacy.verifying_key()));
    assert_eq!(node.config().unwrap().settings().unwrap(), NodeSettings::default());
    node.close().unwrap();
}

/// Switched-node background maintenance carries roots with local KeyedMerge
/// records and compresses attached Rank9 covers from 9 foundations down to 2,
/// with zero legacy records and full host isolation for another typed key.
#[test]
fn a_switched_node_keyed_maintenance_merges_roots_and_compresses_rank9_cover() {
    use triblespace::core::blob::encodings::succinctarchive::Rank9AcceleratedSuccinctArchiveBlob;
    use triblespace::core::collection::succinctarchive_union::{
        raw_to_rank9, read_attached, simple_to_succinct,
    };
    use triblespace::core::collection::{Collection, CollectionSnapshotExt, CollectionStoreExt};
    use triblespace::core::metadata;

    let dir = tempfile::tempdir().unwrap();
    let (layout, _legacy, typed) = switched_node(dir.path());
    let mut node = NodeStore::open_node(&layout.default_pile(), &layout.default_key()).unwrap();
    let writer = node.writer.clone();
    let view = node.config().unwrap();
    node.put_settings(&view, &settings(true)).unwrap();
    let view = node.config().unwrap();
    let revision = node.create_workspace(&view, "Keyed merge bundle").unwrap();
    let workspace = node.config().unwrap().workspace(revision).unwrap().unwrap();
    let message_handle = workspace.routes[&faculties::schemas::message::DEFAULT_SCOPE_ID];
    let message =
        Collection::open(&node.pile.snapshot().unwrap(), message_handle).unwrap();
    let succinct = node.pile.attach(message, simple_to_succinct()).unwrap();
    let rank9 = node.pile.attach(message, raw_to_rank9(succinct)).unwrap();
    let mut expected_names = std::collections::BTreeSet::new();
    for i in 0..9 {
        let label = format!("switched-msg-{i}");
        let mut frag = entity! { metadata::name: label.as_str() };
        let h = frag.put(label);
        expected_names.insert(h);
        writer.commit(&mut node.pile, message, frag).unwrap();
    }
    node.close().unwrap();

    let mut app = Runtime::start_with_guard(&layout, Arc::new(|| Ok(()))).unwrap();
    wait_for(&app, |s| {
        if !s.node.maintenance_running {
            return false;
        }
        let Ok(snap) = crate::node_store::read_only_snapshot_as(
            &layout.default_pile(),
            faculties::storage::Host::Keyed(typed.public_key().get_handle()),
        ) else {
            return false;
        };
        let merges = snap.keyed_merges(message_handle).map(|m| m.len()).unwrap_or(0);
        let r9_ok = Collection::<Rank9AcceleratedSuccinctArchiveBlob>::open(&snap, rank9.handle())
            .ok()
            .and_then(|c| snap.attached(c).ok())
            .is_some_and(|a| a.residual().is_empty() && a.cover().members().len() == 2);
        merges >= 1 && r9_ok
    });
    app.finish().unwrap();

    let snapshot = crate::node_store::read_only_snapshot_as(
        &layout.default_pile(),
        faculties::storage::Host::Keyed(typed.public_key().get_handle()),
    )
    .unwrap();
    assert!(
        legacy_records(&snapshot).is_empty(),
        "switched keyed maintenance must append zero legacy records"
    );
    assert_eq!(snapshot.keyed_merges(message_handle).unwrap().len(), 1);
    let r9_col =
        Collection::<Rank9AcceleratedSuccinctArchiveBlob>::open(&snapshot, rank9.handle()).unwrap();
    let attached = snapshot.attached(r9_col).unwrap();
    assert_eq!(attached.cover().members().len(), 2);
    assert_eq!(attached.support().len(), 9);
    assert_eq!(attached.residual().len(), 0);
    let facts = read_attached(&attached).unwrap().into_value();
    let seen: std::collections::BTreeSet<_> = find!(
        h: triblespace::core::inline::Inline<
            triblespace::core::inline::encodings::hash::Handle<
                triblespace::core::blob::encodings::utf8string::UTF8String,
            >,
        >,
        pattern!(&facts, [{ _?e @ metadata::name: ?h }])
    )
    .collect();
    assert_eq!(seen, expected_names);

    // Another typed host believes zero of this node's local merges and still reads all 9 messages.
    let other = triblespace::core::signing::Signer::ml_dsa_44_from_seed(&[211; 32]).unwrap();
    let other_snap = crate::node_store::read_only_snapshot_as(
        &layout.default_pile(),
        faculties::storage::Host::Keyed(other.public_key().get_handle()),
    )
    .unwrap();
    let other_msg = Collection::<
        triblespace::core::blob::encodings::simplearchive::SimpleArchive,
    >::open(&other_snap, message_handle)
    .unwrap();
    assert_eq!(other_snap.collection(other_msg).unwrap().cover().members().len(), 9);
}

/// Switched-node `Driver::tick_keyed` automatically registers and reindexes
/// adopted workspace roots across all CPU index kinds (Rank9, Latest,
/// Word + Trigram BM25, and Archive BM25 v3), carries roots via KeyedMerge,
/// incrementally indexes a subsequent write while running, and survives a cold
/// reopen with the original legacy records unchanged and Host-B isolation.
#[test]
fn switched_owner_reindexes_adopted_workspace_bm25_latest_lww_and_subsequent_writes() {
    use faculties::archive_bm25::ARCHIVE_TEXT_BM25_MAPPING_V3;
    use faculties::schemas::{blockdag, compass, wiki};
    use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
    use triblespace::core::blob::encodings::succinctarchive::{
        Rank9AcceleratedSuccinctArchiveBlob, SuccinctArchiveBlob,
    };
    use triblespace::core::blob::encodings::utf8string::UTF8String;
    use triblespace::core::collection::latest::LatestBlob;
    use triblespace::core::collection::lww_register::LwwRegisterBlob;
    use triblespace::core::collection::succinctarchive_union::read_attached;
    use triblespace::core::collection::{
        attached_to, descriptor, Collection, CollectionHandle, CollectionSnapshotExt,
    };
    use triblespace::core::inline::encodings::hash::Handle;
    use triblespace::core::metadata::{self, MetaDescribe};
    use triblespace::core::repo::BlobStoreGet;
    use triblespace_search::portable_bm25::{PortableBM25Blob, PortableBM25View};
    use triblespace_search::tokens::{hash_tokens, ngram_tokens, NgramHash, WordHash};

    let tai = |s: u32| -> triblespace::core::inline::Inline<
        triblespace::core::inline::encodings::time::NsTAIInterval,
    > {
        use triblespace::core::inline::TryToInline;
        let at = hifitime::Epoch::from_tai_seconds(1_700_000_000.0 + f64::from(s));
        (at, at).try_to_inline().unwrap()
    };

    use crate::config_projection::{self, Manifest, ManifestCollection, MintSpec};
    use clap::Parser;
    use trible::cli::pile::collection::{Command, run};
    use triblespace::core::blob::IntoBlob;
    use triblespace::core::signing::SCHEME_ML_DSA_44;
    use triblespace::core::signing_key_file::switch;

    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().join("data"));
    std::fs::create_dir(&layout.dir).unwrap();
    let legacy = init::prepare(&layout.bootstrap()).unwrap();
    let place = legacy.verifying_key();
    let (old_roots, mut before) = {
        let mut node = NodeStore::open(&layout.default_pile(), legacy).unwrap();
        let writer = node.writer.clone();
        let view = node.config().unwrap();
        node.put_settings(&view, &settings(false)).unwrap();
        let view = node.config().unwrap();
        let mut workspace = crate::workspace::Workspace::new("Switched reindex bundle");
        for (role, label) in [
            (wiki::DEFAULT_SCOPE_ID, "knowledge"),
            (compass::DEFAULT_SCOPE_ID, "goals"),
            (blockdag::DEFAULT_SCOPE_ID, "archive"),
        ] {
            let root = writer.private_collection(&mut node.pile, label).unwrap();
            workspace.routes.insert(role, root.handle());
        }
        node.put_workspace(&view, &workspace).unwrap();

        let wiki_h = workspace.routes[&wiki::DEFAULT_SCOPE_ID];
        let goals_h = workspace.routes[&compass::DEFAULT_SCOPE_ID];
        let archive_h = workspace.routes[&blockdag::DEFAULT_SCOPE_ID];

        let snap = node.pile.snapshot().unwrap();
        let wiki_col = Collection::<SimpleArchive>::open(&snap, wiki_h).unwrap();
        let goals_col = Collection::<SimpleArchive>::open(&snap, goals_h).unwrap();
        let archive_col = Collection::<SimpleArchive>::open(&snap, archive_h).unwrap();
        drop(snap);

        // Seed the old collections before changing keys.
        for i in 0..9u32 {
            let wiki_frag = entity! {
                wiki::attrs::title: format!("Reindex Title {i}"),
                wiki::attrs::content: format!("adopted knowledge entry alpha{i}"),
                metadata::created_at: tai(i + 10),
            };
            writer.commit(&mut node.pile, wiki_col, wiki_frag).unwrap();

            let goal_id = triblespace::core::id::genid();
            let goal_frag = entity! {
                compass::board::title: format!("Goal {i}"),
                metadata::tag: &compass::KIND_STATUS_ID,
                compass::board::status_of: goal_id.raw(),
                compass::board::status: "todo",
                metadata::created_at: tai(i + 20),
            };
            writer.commit(&mut node.pile, goals_col, goal_frag).unwrap();

            let arc_frag = entity! {
                blockdag::content_fact::payload: format!("adopted archive transcript gamma{i}"),
            };
            writer
                .commit(&mut node.pile, archive_col, arc_frag)
                .unwrap();
        }
        node.pile.flush().unwrap();
        let records = legacy_records(&node.pile.snapshot().unwrap());
        node.close().unwrap();
        ([wiki_h, goals_h, archive_h], records)
    };
    before.sort_unstable();
    assert!(before.len() >= 27);
    let next = signing_key_file::init_typed(&layout.dir.join(switch::NEXT_NAME), SCHEME_ML_DSA_44)
        .unwrap();
    let public = next.public_key();
    let host_handle = public.get_handle();
    let manifest = switch::Manifest::parse(
        format!(
            "{}\ncoordinator rehearsal\nhost scratch dir {} old-ed25519 {} new-handle {}\n",
            switch::MANIFEST_VERSION_LINE,
            layout.dir.display(),
            hex::encode(place.to_bytes()),
            hex::encode(host_handle.raw)
        )
        .as_bytes(),
        "scratch",
    )
    .unwrap();
    switch::init(&layout.dir, &manifest).unwrap();
    switch::intend(&layout.dir, &manifest, &switch::Intent::Forward).unwrap();
    assert_eq!(
        switch::run(&layout.dir, &manifest).unwrap(),
        switch::State::Five
    );
    let LoadedKey::Typed(typed) = signing_key_file::load_any(&layout.default_key()).unwrap() else {
        panic!("typed key expected");
    };
    assert_eq!(typed.public_key().get_handle(), host_handle);
    let prior = crate::node_store::read_only_snapshot_as(
        &layout.default_pile(),
        faculties::storage::Host::Switched {
            place,
            handle: host_handle,
        },
    )
    .unwrap();
    let roots = old_roots.map(|old| {
        let (_, d) =
            config_projection::successor_descriptor(&prior, old, std::slice::from_ref(&public), 1)
                .unwrap();
        IntoBlob::<SimpleArchive>::to_blob(d.facts().clone()).get_handle()
    });
    drop(prior);
    let [wiki_handle, goals_handle, archive_handle] = roots;
    let manifest = Manifest {
        host: Some("scratch".into()),
        legacy_public: hex::encode(place.to_bytes()),
        typed_handle: hex::encode(host_handle.raw),
        collections: old_roots
            .into_iter()
            .zip(roots)
            .map(|(old, new)| ManifestCollection {
                legacy: hex::encode(old.raw),
                successor: hex::encode(new.raw),
                mint: Some(MintSpec {
                    roots: vec!["self".into()],
                    threshold: 1,
                }),
                adopt: true,
            })
            .collect(),
        expected_selections: roots.map(|r| hex::encode(r.raw)).to_vec(),
        consumers: vec![],
    };
    let project = |apply| {
        let (report, ok) = config_projection::project(
            &layout.default_pile(),
            &layout.default_key(),
            Some(place.to_bytes()),
            &manifest,
            true,
            apply,
        )
        .unwrap();
        assert!(ok, "{report}");
        report
    };
    let size = || std::fs::metadata(layout.default_pile()).unwrap().len();
    let initial = size();
    project(false);
    assert_eq!(initial, size());
    let report = project(true);
    let plans: Vec<_> = report
        .lines()
        .map(str::trim)
        .filter(|s| s.starts_with("trible pile collection adopt "))
        .collect();
    assert_eq!(plans.len(), 3, "{report}");
    // The dry run and repeat must leave the entire scratch store unchanged.
    for (apply, append) in [(false, false), (true, true), (true, false)] {
        let start = size();
        for line in &plans {
            let mut args = vec!["trible-pile-collection"];
            args.extend(line.split_whitespace().skip(3));
            if apply {
                args.push("--apply");
            }
            run(Command::try_parse_from(args).unwrap()).unwrap();
        }
        if append {
            assert!(size() > start);
        } else {
            assert_eq!(start, size());
        }
    }
    {
        let mut node = NodeStore::open_node(&layout.default_pile(), &layout.default_key()).unwrap();
        let view = node.config().unwrap();
        assert!(!view.settings().unwrap().maintenance_enabled);
        let snap = node.pile.snapshot().unwrap();
        let ws = view.select_workspace("Switched reindex bundle").unwrap();
        let data = |root| {
            let col = Collection::<SimpleArchive>::open(&snap, root).unwrap();
            let facts: TribleSet = snap.collection(col).unwrap().view().unwrap();
            facts
        };
        let roles = [
            wiki::DEFAULT_SCOPE_ID,
            compass::DEFAULT_SCOPE_ID,
            blockdag::DEFAULT_SCOPE_ID,
        ];
        for ((old, root), role) in old_roots.into_iter().zip(roots).zip(roles) {
            assert_eq!(ws.routes[&role], root);
            assert_eq!(snap.keyed_commits(root).unwrap().len(), 9);
            let original = data(old);
            assert!(!original.is_empty());
            assert!(data(root) == original, "adoption changed the visible facts");
        }
        drop(snap);
        node.put_settings(&view, &settings(true)).unwrap();
        node.close().unwrap();
    }

    let all_attached_ready = |snap: &triblespace::core::repo::pile::PileSnapshot,
                              root: CollectionHandle,
                              expected_indexes: usize,
                              expected_support: usize,
                              expected_cover: usize|
     -> bool {
        let Ok(attached) = attached_to(snap, root) else {
            return false;
        };
        if attached.len() != expected_indexes {
            return false;
        }
        attached.iter().all(|info| {
            let Ok(facts) = snap.get::<TribleSet, SimpleArchive>(info.handle) else {
                return false;
            };
            let Ok(repr) = descriptor::representation(&facts) else {
                return false;
            };
            if repr == <SuccinctArchiveBlob as MetaDescribe>::id() {
                Collection::<SuccinctArchiveBlob>::open(snap, info.handle)
                    .ok()
                    .and_then(|c| snap.attached(c).ok())
                    .is_some_and(|a| {
                        a.residual().is_empty()
                            && a.support().len() == expected_support
                            && a.cover().members().len() == expected_cover
                    })
            } else if repr == <Rank9AcceleratedSuccinctArchiveBlob as MetaDescribe>::id() {
                Collection::<Rank9AcceleratedSuccinctArchiveBlob>::open(snap, info.handle)
                    .ok()
                    .and_then(|c| snap.attached(c).ok())
                    .is_some_and(|a| {
                        a.residual().is_empty()
                            && a.support().len() == expected_support
                            && a.cover().members().len() == expected_cover
                    })
            } else if repr == <LatestBlob as MetaDescribe>::id() {
                Collection::<LatestBlob>::open(snap, info.handle)
                    .ok()
                    .and_then(|c| snap.attached(c).ok())
                    .is_some_and(|a| {
                        a.residual().is_empty()
                            && a.support().len() == expected_support
                            && a.cover().members().len() == expected_cover
                    })
            } else if repr == <LwwRegisterBlob as MetaDescribe>::id() {
                Collection::<LwwRegisterBlob>::open(snap, info.handle)
                    .ok()
                    .and_then(|c| snap.attached(c).ok())
                    .is_some_and(|a| {
                        a.residual().is_empty()
                            && a.support().len() == expected_support
                            && a.cover().members().len() == expected_cover
                    })
            } else if repr == <PortableBM25Blob as MetaDescribe>::id() {
                Collection::<PortableBM25Blob>::open(snap, info.handle)
                    .ok()
                    .and_then(|c| snap.attached(c).ok())
                    .is_some_and(|a| {
                        a.residual().is_empty()
                            && a.support().len() == expected_support
                            && a.cover().members().len() == expected_cover
                    })
            } else {
                false
            }
        })
    };

    let mut app = Runtime::start_with_guard(&layout, Arc::new(|| Ok(()))).unwrap();

    // Wait for cold registration + initial reindex across all three roots:
    // Knowledge (7: Succinct, Rank9, Latest, 2x Word BM25, 2x Trigram BM25),
    // Goals (2: Succinct, Rank9), Archive (3: Succinct, Rank9, Archive BM25 v3).
    wait_for(&app, |s| {
        if !s.node.maintenance_running {
            return false;
        }
        let Ok(snap) = crate::node_store::read_only_snapshot_as(
            &layout.default_pile(),
            faculties::storage::Host::Keyed(host_handle),
        ) else {
            return false;
        };
        let merges_ok = snap.keyed_merges(wiki_handle).map(|m| m.len()).unwrap_or(0) >= 1
            && snap.keyed_merges(goals_handle).map(|m| m.len()).unwrap_or(0) >= 1
            && snap.keyed_merges(archive_handle).map(|m| m.len()).unwrap_or(0) >= 1;
        merges_ok
            && all_attached_ready(&snap, wiki_handle, 7, 9, 2)
            && all_attached_ready(&snap, goals_handle, 2, 9, 2)
            && all_attached_ready(&snap, archive_handle, 3, 9, 2)
    });

    // Write a 10th subsequent keyed commit to Knowledge, Goals, and Archive
    // while the switched owner is running; its Driver must wake and index them.
    {
        let mut pile = triblespace::core::repo::pile::Pile::open_as_keyed(
            &layout.default_pile(),
            host_handle,
        )
        .unwrap();
        pile.refresh().unwrap();
        let snap = pile.snapshot().unwrap();
        let wiki_col = Collection::<SimpleArchive>::open(&snap, wiki_handle).unwrap();
        let goals_col = Collection::<SimpleArchive>::open(&snap, goals_handle).unwrap();
        let archive_col = Collection::<SimpleArchive>::open(&snap, archive_handle).unwrap();
        drop(snap);

        pile.commit_keyed(
            wiki_col,
            &typed,
            entity! {
                wiki::attrs::title: "Live Followup Title",
                wiki::attrs::content: "live subsequent zephyrstone knowledge",
                metadata::created_at: tai(500),
            },
        )
        .unwrap();
        let goal_id = triblespace::core::id::genid();
        pile.commit_keyed(
            goals_col,
            &typed,
            entity! {
                compass::board::title: "Live Followup Goal",
                metadata::tag: &compass::KIND_STATUS_ID,
                compass::board::status_of: goal_id.raw(),
                compass::board::status: "doing",
                metadata::created_at: tai(500),
            },
        )
        .unwrap();
        pile.commit_keyed(
            archive_col,
            &typed,
            entity! {
                blockdag::content_fact::payload: "live subsequent quasarlamp archive",
            },
        )
        .unwrap();
        pile.close().unwrap();
    }

    // Wait for incremental Driver wake-up to cover all 10 foundations (3 cover members).
    wait_for(&app, |s| {
        if !s.node.maintenance_running {
            return false;
        }
        let Ok(snap) = crate::node_store::read_only_snapshot_as(
            &layout.default_pile(),
            faculties::storage::Host::Keyed(host_handle),
        ) else {
            return false;
        };
        all_attached_ready(&snap, wiki_handle, 7, 10, 3)
            && all_attached_ready(&snap, goals_handle, 2, 10, 3)
            && all_attached_ready(&snap, archive_handle, 3, 10, 3)
    });

    app.finish().unwrap();

    // Cold reopen as Host A: verify no new legacy records and exact search hits for
    // both adopted records and subsequent live writes across BM25 Word, Trigram,
    // Goals status heads, and Archive BM25 v3.
    let snap = crate::node_store::read_only_snapshot_as(
        &layout.default_pile(),
        faculties::storage::Host::Keyed(host_handle),
    )
    .unwrap();
    let mut after = legacy_records(&snap);
    after.sort_unstable();
    assert_eq!(before, after, "no legacy writes after switch");

    let mut word_hits = 0usize;
    let mut trigram_hits = 0usize;
    let mut first_wiki_bm25 = None;
    for info in attached_to(&snap, wiki_handle).unwrap() {
        let facts: TribleSet = snap.get(info.handle).unwrap();
        if descriptor::representation(&facts).unwrap() == <PortableBM25Blob as MetaDescribe>::id() {
            if first_wiki_bm25.is_none() {
                first_wiki_bm25 = Some(info.handle);
            }
            let col = Collection::<PortableBM25Blob>::open(&snap, info.handle).unwrap();
            let att = snap.attached(col).unwrap();
            let wv = att
                .view::<PortableBM25View<Handle<UTF8String>, WordHash>>()
                .unwrap();
            if let Some(docs) = wv
                .query()
                .unwrap()
                .docs_with_all(&hash_tokens("zephyrstone"))
                .unwrap()
            {
                word_hits += docs.len();
            }
            let tv = att
                .view::<PortableBM25View<Handle<UTF8String>, NgramHash>>()
                .unwrap();
            if let Some(docs) = tv
                .query()
                .unwrap()
                .docs_with_all(&ngram_tokens("zephyr", 3))
                .unwrap()
            {
                trigram_hits += docs.len();
            }
        }
    }
    assert_eq!(word_hits, 1, "expected Word BM25 hit for subsequent wiki write");
    assert!(trigram_hits >= 1, "expected Trigram BM25 hit for subsequent wiki write");

    // Goals status is read from the facts as DAG heads: the switched owner
    // attaches its Succinct and Rank9 indexes and no LWW status register.
    assert!(
        attached_to(&snap, goals_handle).unwrap().iter().all(|info| {
            let facts: TribleSet = snap.get(info.handle).unwrap();
            descriptor::representation(&facts).unwrap() != <LwwRegisterBlob as MetaDescribe>::id()
        }),
        "no Goals LWW status register after the status DAG"
    );
    // The ten status readings, from the reopened Goals Rank9: nine adopted
    // legacy `todo` events and the live `doing`, each its goal's one head.
    let goals_rank9 = attached_to(&snap, goals_handle)
        .unwrap()
        .into_iter()
        .find(|info| {
            let facts: TribleSet = snap.get(info.handle).unwrap();
            descriptor::representation(&facts).unwrap()
                == <Rank9AcceleratedSuccinctArchiveBlob as MetaDescribe>::id()
        })
        .expect("Goals Rank9 registered by switched owner");
    let goals_rank9 =
        Collection::<Rank9AcceleratedSuccinctArchiveBlob>::open(&snap, goals_rank9.handle).unwrap();
    let goals_attached = snap.attached(goals_rank9).unwrap();
    assert!(goals_attached.residual().is_empty());
    let goals_facts = read_attached(&goals_attached).unwrap().into_value();
    let heads = compass::all_status_heads(&goals_facts);
    assert_eq!(heads.len(), 10, "{heads:?}");
    assert!(heads.values().all(|h| h.len() == 1), "{heads:?}");
    let words: Vec<_> = heads.values().map(|h| h[0].1).collect();
    let count = |word: &str| words.iter().filter(|w| **w == compass::text_handle(word)).count();
    assert_eq!((count("todo"), count("doing")), (9, 1), "{heads:?}");

    let archive_bm25 = attached_to(&snap, archive_handle)
        .unwrap()
        .into_iter()
        .find(|info| {
            let facts: TribleSet = snap.get(info.handle).unwrap();
            descriptor::mapping_algorithm(&facts).unwrap() == Some(ARCHIVE_TEXT_BM25_MAPPING_V3)
        })
        .expect("Archive BM25 v3 index registered by switched owner");
    let arc_col = Collection::<PortableBM25Blob>::open(&snap, archive_bm25.handle).unwrap();
    let arc_att = snap.attached(arc_col).unwrap();
    let arc_view = arc_att
        .view::<PortableBM25View<Handle<UTF8String>, WordHash>>()
        .unwrap();
    assert_eq!(
        arc_view
            .query()
            .unwrap()
            .docs_with_all(&hash_tokens("quasarlamp"))
            .unwrap()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        arc_view
            .query()
            .unwrap()
            .docs_with_all(&hash_tokens("adopted"))
            .unwrap()
            .unwrap()
            .len(),
        9
    );

    // Host B isolation: believes zero of Host A's merges or attaches, still reads all 10 raw commits.
    let other = triblespace::core::signing::Signer::ml_dsa_44_from_seed(&[213; 32]).unwrap();
    let other_snap = crate::node_store::read_only_snapshot_as(
        &layout.default_pile(),
        faculties::storage::Host::Keyed(other.public_key().get_handle()),
    )
    .unwrap();
    let other_wiki = Collection::<SimpleArchive>::open(&other_snap, wiki_handle).unwrap();
    assert_eq!(other_snap.collection(other_wiki).unwrap().cover().members().len(), 10);
    let other_word =
        Collection::<PortableBM25Blob>::open(&other_snap, first_wiki_bm25.unwrap()).unwrap();
    let other_word_att = other_snap.attached(other_word).unwrap();
    assert_eq!(other_word_att.cover().members().len(), 0);
    assert_eq!(other_word_att.residual().len(), 10);
}

/// Cutover C7 manifest-checked startup:
/// 1. Explicit missing key refuses without creating a key or touching the pile.
/// 2. Same retained P_old with a different valid ML-DSA-44 H_wrong (empty keyed
///    config) refuses before touching the pile, naming expected and found H,
///    leaving pile bytes unchanged.
/// 3. Matched H_A whose keyed config still has maintenance_enabled=true refuses
///    before opening writable, leaving pile bytes unchanged.
/// 4. Matched H_A with explicit maintenance_enabled=false starts peer sync
///    normally with maintenance off and replicates Peer B's keyed commit over
///    real /38 sync.
#[test]
fn cutover_c7_serve_refuses_mismatch_or_maintenance_on_and_syncs_with_maintenance_off() {
    use crate::config_projection::Manifest;
    use crate::transport::client::Client;
    use std::net::SocketAddr;
    use triblespace::core::capability::capability_action;
    use triblespace::core::collection::successor::quorum_binding;
    use triblespace::core::collection::{
        ACTION_READ, ACTION_WRITE, Collection, CollectionStoreExt, descriptor,
    };
    use triblespace::core::metadata;
    use triblespace::core::repo::BlobStorePut;
    use triblespace::core::signing::{SCHEME_ML_DSA_44, SigningPublicKey};

    let dir = tempfile::tempdir().unwrap();
    let dir_a = dir.path().join("peer-a");
    let dir_b = dir.path().join("peer-b");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    let (layout_a, legacy_a, typed_a) = switched_node(&dir_a);
    let (layout_b, _legacy_b, typed_b) = switched_node(&dir_b);
    let h_a = typed_a.public_key().get_handle();
    let h_b = typed_b.public_key().get_handle();
    let h_a_hex = hex::encode(h_a.raw);
    let place_a_hex = hex::encode(legacy_a.verifying_key().to_bytes());

    // Build shared /38 collection rooted 1-of-2 on [H_A, H_B].
    let shared_policy = quorum_binding(
        entity! { capability_action: ACTION_READ },
        [typed_a.public_key(), typed_b.public_key()],
        1,
    )
    .unwrap()
        + quorum_binding(
            entity! { capability_action: ACTION_WRITE },
            [typed_a.public_key(), typed_b.public_key()],
            1,
        )
        .unwrap();
    let shared_desc = descriptor::named_with_policies::<blobencodings::SimpleArchive>(
        "c7-shared",
        shared_policy,
    );

    // Seed Peer B with the shared collection, a keyed commit from H_B, and maintenance off.
    let shared_handle = {
        let mut node_b =
            NodeStore::open_node(&layout_b.default_pile(), &layout_b.default_key()).unwrap();
        let view = node_b.config().unwrap();
        node_b.put_settings(&view, &settings(false)).unwrap();
        let shared = node_b
            .pile
            .register_collection::<blobencodings::SimpleArchive>(shared_desc.clone())
            .unwrap();
        node_b
            .pile
            .put::<SigningPublicKey, _>(typed_a.public_key())
            .unwrap();
        let keyed_b = node_b.writer.keyed().unwrap().clone();
        selection::write_keyed_sync_selection(
            &mut node_b.pile,
            node_b.config,
            keyed_b.signer(),
            shared.handle(),
            true,
        )
        .unwrap();
        node_b
            .writer
            .commit(
                &mut node_b.pile,
                shared,
                entity! { metadata::name: "from-peer-b-c7" },
            )
            .unwrap();
        node_b.pile.flush().unwrap();
        node_b.close().unwrap();
        shared.handle()
    };

    // Start live Peer B so it is listening and ready to replicate as soon as A connects.
    let mut app_b = Runtime::start_with_guard(&layout_b, Arc::new(|| Ok(()))).unwrap();
    let status_b = wait_for(&app_b, |s| {
        s.node.sync_running && !s.node.bound_sockets.is_empty()
    });
    let addrs_b: Vec<SocketAddr> = status_b
        .node
        .bound_sockets
        .iter()
        .map(|s| s.parse::<SocketAddr>().unwrap())
        .collect();

    // Seed Peer A with maintenance_enabled=true first, shared selected, and Peer B's live
    // bound address, so step 3 tests the read-only maintenance-off refusal before step 4 runs.
    {
        let mut node_a =
            NodeStore::open_node(&layout_a.default_pile(), &layout_a.default_key()).unwrap();
        let view = node_a.config().unwrap();
        node_a.put_settings(&view, &settings(true)).unwrap();
        let shared = node_a
            .pile
            .register_collection::<blobencodings::SimpleArchive>(shared_desc)
            .unwrap();
        assert_eq!(shared.handle(), shared_handle);
        node_a
            .pile
            .put::<SigningPublicKey, _>(typed_b.public_key())
            .unwrap();
        let keyed_a = node_a.writer.keyed().unwrap().clone();
        selection::write_keyed_sync_selection(
            &mut node_a.pile,
            node_a.config,
            keyed_a.signer(),
            shared_handle,
            true,
        )
        .unwrap();
        selection::write_keyed_sync_addresses(
            &mut node_a.pile,
            node_a.config,
            keyed_a.signer(),
            h_b,
            addrs_b.iter().copied(),
        )
        .unwrap();
        node_a.pile.flush().unwrap();
        node_a.close().unwrap();
    }

    // Write Peer A's frozen projection manifest naming P_old_A and H_A.
    let manifest_path = dir.path().join("manifest-a.json");
    let manifest = Manifest {
        host: Some("peer-a".into()),
        legacy_public: place_a_hex.clone(),
        typed_handle: h_a_hex.clone(),
        collections: Vec::new(),
        expected_selections: vec![format!("blake3:{}", hex::encode(shared_handle.raw))],
        consumers: Vec::new(),
    };
    std::fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();

    // Backup A's valid typed self.key bytes for mismatch + missing-key tests.
    let key_a_path = layout_a.default_key();
    let valid_key_bytes = std::fs::read(&key_a_path).unwrap();
    let pile_before_refusals = std::fs::read(&layout_a.default_pile()).unwrap();

    // 1. Explicit missing key: must fail without creating self.key or touching the pile.
    std::fs::remove_file(&key_a_path).unwrap();
    let missing_err = Runtime::start_controlled_with_guard(
        &layout_a,
        &crate::pile_upgrade::StartupControl::new(false)
            .with_cutover_manifest(manifest_path.clone()),
        Arc::new(|| Ok(())),
    )
    .err()
    .expect("missing key must be refused");
    assert!(!key_a_path.exists(), "missing key must never trigger init: {missing_err:#}");
    assert_eq!(
        std::fs::read(&layout_a.default_pile()).unwrap(),
        pile_before_refusals,
        "missing-key refusal must leave pile bytes unchanged"
    );

    // 2. W14 mismatch: same retained P_old_A, different valid ML-DSA-44 H_wrong with empty
    //    keyed config. Must refuse before opening the pile, naming expected H_A and found H_wrong.
    signing_key_file::init_typed(&key_a_path, SCHEME_ML_DSA_44).unwrap();
    let LoadedKey::Typed(wrong_signer) = signing_key_file::load_any(&key_a_path).unwrap() else {
        panic!("expected typed wrong key");
    };
    let h_wrong_hex = hex::encode(wrong_signer.public_key().get_handle().raw);
    assert_ne!(h_wrong_hex, h_a_hex);
    let mismatch_err = Runtime::start_controlled_with_guard(
        &layout_a,
        &crate::pile_upgrade::StartupControl::new(false)
            .with_cutover_manifest(manifest_path.clone()),
        Arc::new(|| Ok(())),
    )
    .err()
    .expect("mismatched typed H must be refused");
    let msg = format!("{mismatch_err:#}");
    assert!(
        msg.contains(&h_a_hex) && msg.contains(&h_wrong_hex),
        "mismatch error must name expected H ({h_a_hex}) and found H ({h_wrong_hex}): {msg}"
    );
    assert_eq!(
        std::fs::read(&layout_a.default_pile()).unwrap(),
        pile_before_refusals,
        "mismatch refusal must leave pile bytes unchanged"
    );

    // 3. Restore H_A while maintenance_enabled=true: cutover serve must refuse read-only.
    std::fs::write(&key_a_path, &valid_key_bytes).unwrap();
    let maint_on_err = Runtime::start_controlled_with_guard(
        &layout_a,
        &crate::pile_upgrade::StartupControl::new(false)
            .with_cutover_manifest(manifest_path.clone()),
        Arc::new(|| Ok(())),
    )
    .err()
    .expect("matched H with maintenance_enabled=true must be refused in C7 serve");
    assert!(
        format!("{maint_on_err:#}").contains("maintenance_enabled=false"),
        "expected maintenance-off error: {maint_on_err:#}"
    );
    assert_eq!(
        std::fs::read(&layout_a.default_pile()).unwrap(),
        pile_before_refusals,
        "maintenance-on refusal must leave pile bytes unchanged"
    );

    // 4. Project explicit maintenance_enabled=false into H_A's keyed config and start
    //    Peer A via cutover serve: starts peer sync normally with maintenance off and
    //    replicates Peer B's keyed commit over real /38 sync.
    {
        let mut node_a =
            NodeStore::open_node(&layout_a.default_pile(), &layout_a.default_key()).unwrap();
        let view = node_a.config().unwrap();
        node_a.put_settings(&view, &settings(false)).unwrap();
        node_a.pile.flush().unwrap();
        node_a.close().unwrap();
    }
    let mut app_a = Runtime::start_controlled_with_guard(
        &layout_a,
        &crate::pile_upgrade::StartupControl::new(false)
            .with_cutover_manifest(manifest_path),
        Arc::new(|| Ok(())),
    )
    .unwrap();
    let live_status = wait_for(&app_a, |s| s.config_generation >= 1 && s.node.sync_running);
    assert!(!live_status.node.maintenance_running);
    let url_a = live_status.mcp_url.clone().unwrap();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let inspected: Result<serde_json::Value> = rt.block_on(async {
        let mut client = Client::connect(&layout_a, &url_a).await?;
        let result = client.call("config_inspect", serde_json::json!({})).await;
        client.close().await;
        let value = result?;
        let text = value["content"][0]["text"]
            .as_str()
            .context("expected text MCP content")?;
        serde_json::from_str(text).map_err(Into::into)
    });
    let inspected = inspected.unwrap();
    assert_eq!(inspected["node_id"], h_a_hex);
    assert_eq!(inspected["place"], place_a_hex);
    assert_eq!(inspected["runtime"]["sync_running"], true);
    assert_eq!(inspected["runtime"]["maintenance_running"], false);

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let snap_a = crate::node_store::read_only_snapshot_as(
            &layout_a.default_pile(),
            faculties::storage::Host::Keyed(h_a),
        )
        .unwrap();
        let col = Collection::<blobencodings::SimpleArchive>::open(&snap_a, shared_handle).unwrap();
        let facts: TribleSet = snap_a.collection(col).unwrap().view().unwrap();
        if !facts.is_empty() {
            assert!(
                find!(
                    h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                    pattern!(&facts, [{ _?e @ metadata::name: ?h }])
                )
                .any(|h| {
                    snap_a
                        .get::<View<str>, _>(h)
                        .is_ok_and(|n| n.as_ref() == "from-peer-b-c7")
                }),
                "expected Peer B's keyed commit to replicate over /38"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Peer B commit to replicate onto Peer A"
        );
        thread::sleep(Duration::from_millis(100));
    }
    let after_sync = app_a.status();
    assert!(after_sync.node.sync_running);
    assert!(!after_sync.node.maintenance_running);

    app_a.finish().unwrap();
    app_b.finish().unwrap();
}

/// On a switched ML-DSA-44 node, `FacultyRouteObserver` wakes strictly the
/// affected workspace on keyed foundation commits, signs zero legacy Ed25519
/// commits, and ignores keyed maintenance `MERGE` records.
#[test]
fn switched_faculty_route_observer_tracks_keyed_foundations_and_ignores_keyed_merges() {
    use triblespace::core::collection::successor::keyed_private_descriptor;
    use triblespace::core::collection::{CollectionStoreExt, KeyedCommitStoreExt};
    use triblespace::core::metadata;
    use triblespace::core::repo::{SnapshotSource, StorageFlush, StoreDependencies};

    let dir = tempfile::tempdir().unwrap();
    let (layout, _, typed) = switched_node(dir.path());
    let pk = typed.public_key();
    let mut node = NodeStore::open_node(&layout.default_pile(), &layout.default_key()).unwrap();

    let fac_a = node
        .pile
        .register_collection::<blobencodings::SimpleArchive>(
            keyed_private_descriptor("fac-a-keyed", &pk).unwrap(),
        )
        .unwrap();
    let sel_a = node
        .pile
        .register_collection::<blobencodings::SimpleArchive>(
            keyed_private_descriptor("sel-a-keyed", &pk).unwrap(),
        )
        .unwrap();
    let fac_b = node
        .pile
        .register_collection::<blobencodings::SimpleArchive>(
            keyed_private_descriptor("fac-b-keyed", &pk).unwrap(),
        )
        .unwrap();

    let mut ws_a_def = crate::workspace::Workspace::new("Keyed WS A");
    ws_a_def
        .routes
        .insert(crate::loaded_faculty::FACULTY_SCOPE_ID, fac_a.handle());
    ws_a_def.routes.insert(
        crate::loaded_faculty::FACULTY_SELECTION_SCOPE_ID,
        sel_a.handle(),
    );
    let view0 = node.config().unwrap();
    let ws_a = node.put_workspace(&view0, &ws_a_def).unwrap();

    let mut ws_b_def = crate::workspace::Workspace::new("Keyed WS B");
    ws_b_def
        .routes
        .insert(crate::loaded_faculty::FACULTY_SCOPE_ID, fac_b.handle());
    let view1 = node.config().unwrap();
    let ws_b = node.put_workspace(&view1, &ws_b_def).unwrap();
    node.pile.flush().unwrap();

    let changes = faculties::mcp::notifications::ToolListChanges::new();
    let mut obs: FacultyRouteObserver<PileSnapshot> = FacultyRouteObserver::default();
    let view = node.config().unwrap();
    assert!(obs.refresh_routes(&view, &changes).unwrap().is_empty());
    let snap0 = node.pile.snapshot().unwrap();
    assert!(obs.check(&snap0, &changes).is_empty());

    for i in 0..9 {
        node.pile
            .commit_keyed_fragment(
                fac_a,
                &typed,
                entity! { metadata::name: format!("keyed-tool-{i}") },
            )
            .unwrap();
    }
    node.pile.flush().unwrap();
    let snap1 = node.pile.snapshot().unwrap();
    assert_eq!(obs.check(&snap1, &changes), vec![ws_a]);
    assert!(obs.check(&snap1, &changes).is_empty());

    // Zero legacy Ed25519 commits on fac_a; 9 keyed commits present.
    let legacy_commits = snap1
        .select_records(&[CollectionRecordSelector::Collection(fac_a.handle())].into())
        .unwrap()
        .into_iter()
        .filter(|r| matches!(r, CollectionRecord::Commit(_)))
        .count();
    assert_eq!(legacy_commits, 0);
    assert_eq!(
        snap1.keyed_commits(fac_a.handle()).unwrap().len(),
        9,
        "expected 9 keyed commits on fac_a"
    );

    // Keyed maintenance MERGE must append a non-foundation record and keep the
    // faculty observer completely silent.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async { node.pile.maintain_keyed(fac_a, &typed).await })
        .unwrap();
    node.pile.flush().unwrap();
    let snap_merged = node.pile.snapshot().unwrap();
    let mut all_fac_a = StoreDependencies::default();
    all_fac_a
        .records
        .insert(CollectionRecordSelector::Collection(fac_a.handle()));
    assert_ne!(
        snap_merged.changes_for(&snap1, &all_fac_a),
        StoreChanges::NONE,
        "non-vacuity: maintain_keyed() must have appended a non-foundation keyed MERGE record"
    );
    assert!(
        obs.check(&snap_merged, &changes).is_empty(),
        "keyed maintenance MERGE must not trigger tools/list_changed"
    );

    node.pile
        .commit_keyed_fragment(sel_a, &typed, entity! { metadata::name: "keyed-pin-1" })
        .unwrap();
    node.pile.flush().unwrap();
    let snap3 = node.pile.snapshot().unwrap();
    assert_eq!(obs.check(&snap3, &changes), vec![ws_a]);

    node.pile
        .commit_keyed_fragment(fac_b, &typed, entity! { metadata::name: "keyed-tool-b" })
        .unwrap();
    node.pile.flush().unwrap();
    let snap4 = node.pile.snapshot().unwrap();
    assert_eq!(obs.check(&snap4, &changes), vec![ws_b]);

    node.close().unwrap();
}

/// On a switched ML-DSA-44 node with a shared single-collection workspace
/// (`goals`, `faculty`, and `faculty-selection` on the exact same root),
/// `FacultyRouteObserver` stays silent on ordinary non-faculty commits, defers
/// keyed faculty commits while detached signature blobs are not yet resident,
/// and wakes automatically via `StoreDependencies::blobs` the moment the
/// missing signature blob lands.
#[test]
fn switched_faculty_route_observer_filters_shared_root_and_defers_unhydrated_keyed_blobs() {
    check_shared_observer(false);
}

#[test]
fn direct_workspace_faculty_route_observer_tracks_one_current_root() {
    check_shared_observer(true);
}

fn check_shared_observer(direct: bool) {
    use crate::loaded_faculty::{FACULTY_SCOPE_ID, FACULTY_SELECTION_SCOPE_ID, TOOL_REVISION_TAG};
    use triblespace::core::collection::successor::keyed_private_descriptor;
    use triblespace::core::collection::{
        CollectionStoreExt, KeyedCommit, KeyedCommitStoreExt,
    };
    use triblespace::core::metadata;
    use triblespace::core::repo::{KeyedCommitStore, SnapshotSource, StorageFlush};

    let dir = tempfile::tempdir().unwrap();
    let (layout, _, typed) = switched_node(dir.path());
    let pk = typed.public_key();
    let mut node = NodeStore::open_node(&layout.default_pile(), &layout.default_key()).unwrap();

    let shared = node
        .pile
        .register_collection::<blobencodings::SimpleArchive>(
            keyed_private_descriptor("shared-project-keyed", &pk).unwrap(),
        )
        .unwrap();
    let ws = if direct {
        use crate::node_schema as attrs;
        use faculties::schemas::{config::config, workspace::PROJECT_DESTINATION};
        let route = entity! { metadata::tag: PROJECT_DESTINATION, config::selects: shared.handle() };
        let edit = entity! {
            metadata::tag: attrs::WORKSPACE, config::anchor: genid().id,
            metadata::name: "Shared Keyed WS", attrs::enrolled: true,
            attrs::workspace_route*: route,
        };
        let id = edit.root().unwrap();
        node.writer.commit(&mut node.pile, node.config, edit).unwrap();
        id
    } else {
        let mut ws_def = crate::workspace::Workspace::new("Shared Keyed WS");
        for role in [faculties::schemas::compass::DEFAULT_SCOPE_ID, FACULTY_SCOPE_ID, FACULTY_SELECTION_SCOPE_ID] {
            ws_def.routes.insert(role, shared.handle());
        }
        let view = node.config().unwrap();
        node.put_workspace(&view, &ws_def).unwrap()
    };
    node.pile.flush().unwrap();

    let changes = faculties::mcp::notifications::ToolListChanges::new();
    let mut obs: FacultyRouteObserver<PileSnapshot> = FacultyRouteObserver::default();
    let view = node.config().unwrap();
    assert!(obs.refresh_routes(&view, &changes).unwrap().is_empty());
    assert!(!obs.is_empty(), "a current workspace must be observed");
    assert_eq!(node.enrolled_roots().unwrap(), [shared.handle()]);
    // Ask the real cold registrar which indexes it scheduled.
    let mut selected = AllAccessible::default();
    register_workspace_targets(
        &mut node.pile,
        node.writer.id(),
        &mut selected,
        view.maintenance_routes().unwrap(),
    ).unwrap();
    // Goals status is read from the facts as DAG heads, so no Goals LWW
    // status register is scheduled (its handle is computed, not registered).
    let status = triblespace::core::collection::descriptor::attachment_handle_to_read(
        shared.handle(),
        &triblespace::core::collection::lww_register::register_coordinates(
            faculties::schemas::compass::board::status_of.id(), metadata::created_at.id(),
        ),
    );
    assert!(!selected.maintenance.contains(&status));
    let snap0 = node.pile.snapshot().unwrap();
    assert!(obs.check(&snap0, &changes).is_empty());

    // 1. Ordinary non-faculty commit (e.g. a goal) on the shared root stays silent.
    node.pile
        .commit_keyed_fragment(
            shared,
            &typed,
            entity! { metadata::name: "ordinary-goal-commit" },
        )
        .unwrap();
    node.pile.flush().unwrap();
    let snap1 = node.pile.snapshot().unwrap();
    assert!(
        obs.check(&snap1, &changes).is_empty(),
        "ordinary non-faculty commit on shared root must NOT emit tools/list_changed"
    );

    // 2. Keyed faculty commit arriving BEFORE its detached signature blob is resident
    //    must wait quietly (no premature notification), then wake automatically once
    //    the signature blob arrives!
    let fac_frag: Fragment = entity! {
        metadata::tag: TOOL_REVISION_TAG,
        crate::loaded_faculty::schema::tool_name: "synced_tool",
        crate::loaded_faculty::schema::enabled: true,
    };
    let data_blob: Blob<blobencodings::SimpleArchive> = fac_frag.facts().to_blob();
    let data_h = node.pile.put::<blobencodings::SimpleArchive, _>(data_blob).unwrap();
    let meta_blob: Blob<blobencodings::SimpleArchive> = TribleSet::new().to_blob();
    let meta_h = node.pile.put::<blobencodings::SimpleArchive, _>(meta_blob).unwrap();
    let (kc, pk_blob, sig_blob) =
        KeyedCommit::sign(&typed, shared.handle(), data_h.transmute(), meta_h).unwrap();
    // Put public key and commit record, deliberately withholding `sig_blob`!
    node.pile
        .put::<triblespace::core::signing::SigningPublicKey, _>(pk_blob)
        .unwrap();
    node.pile.insert_keyed_commit(&kc).unwrap();
    node.pile.flush().unwrap();
    let snap2 = node.pile.snapshot().unwrap();
    assert!(
        obs.check(&snap2, &changes).is_empty(),
        "keyed faculty commit with unresident signature blob must wait before notifying"
    );

    // Unrelated commit while `sig_blob` is still missing must remain silent too.
    node.pile
        .commit_keyed_fragment(
            shared,
            &typed,
            entity! { metadata::name: "another-ordinary-commit" },
        )
        .unwrap();
    node.pile.flush().unwrap();
    let snap3 = node.pile.snapshot().unwrap();
    assert!(
        obs.check(&snap3, &changes).is_empty(),
        "unrelated commit while faculty signature is still pending must remain silent"
    );

    // Now the detached signature blob lands -> observer wakes immediately via `deps.blobs`!
    node.pile
        .put::<triblespace::core::signing::SigningSignature, _>(sig_blob)
        .unwrap();
    node.pile.flush().unwrap();
    let snap4 = node.pile.snapshot().unwrap();
    assert_eq!(
        obs.check(&snap4, &changes),
        vec![ws],
        "observer must wake strictly once the withheld faculty signature blob lands"
    );
    assert!(
        obs.check(&snap4, &changes).is_empty(),
        "subsequent check with no new changes must stay quiet"
    );

    node.remove_workspace_revision(&view, ws).unwrap();
    node.pile.flush().unwrap();
    let removed = node.config().unwrap();
    assert_eq!(obs.refresh_routes(&removed, &changes).unwrap(), vec![ws]);
    assert!(obs.is_empty());
    assert!(node.enrolled_roots().unwrap().is_empty());
    assert!(removed.maintenance_routes().unwrap().is_empty());
    node.close().unwrap();
}

/// On a shared single-collection root (such as unified `D_private`),
/// `FacultyRouteObserver::check` must advance strictly via O(delta)
/// `select_record_view_changes` and `keyed_foundation_changes` — never
/// rescanning the full collection with `select_records` or `keyed_foundations`
/// (`keyed_commits`) — and must fail-notify cleanly on `Rebuild` or removal.
#[test]
fn faculty_route_observer_uses_delta_changes_without_full_root_scans() {
    use crate::loaded_faculty::TOOL_REVISION_TAG;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use triblespace::core::blob::{BlobEncoding, TryFromBlob};
    use triblespace::core::collection::successor::keyed_private_descriptor;
    use triblespace::core::collection::{
        CollectionHandle, CollectionRead, CollectionRecord, CollectionRecordSelector,
        CollectionRecordView, CollectionStoreExt, KeyedCommit, KeyedCommitStoreExt,
        KeyedFoundation, RecordViewChanges,
    };
    use triblespace::core::metadata;
    use triblespace::core::repo::{
        BlobMetadata, BlobStoreGet, BlobStoreMeta, KeyedCommitRead, KeyedCommitStore,
        KeyedFoundationChanges, SnapshotSource, StorageFlush, StoreChanges, StoreDependencies,
        StoreSnapshot,
    };
    use triblespace::prelude::inlineencodings::Handle;
    use triblespace::prelude::{Inline, InlineEncoding};

    #[derive(Default)]
    struct Counts {
        full_select_records: AtomicUsize,
        full_select_record_views: AtomicUsize,
        full_keyed_foundations: AtomicUsize,
        delta_record_view_changes: AtomicUsize,
        delta_keyed_foundation_changes: AtomicUsize,
    }

    #[derive(Clone)]
    struct CountingSnapshot {
        inner: PileSnapshot,
        counts: Arc<Counts>,
        force_keyed_rebuild: bool,
        force_keyed_removal: Option<KeyedFoundation>,
    }

    impl StoreSnapshot for CountingSnapshot {
        fn changes_since(&self, previous: &Self) -> StoreChanges {
            self.inner.changes_since(&previous.inner)
        }
        fn changes_for(&self, previous: &Self, dependencies: &StoreDependencies) -> StoreChanges {
            if self.force_keyed_rebuild || self.force_keyed_removal.is_some() {
                return StoreChanges::COLLECTION_RECORDS;
            }
            self.inner.changes_for(&previous.inner, dependencies)
        }
    }

    impl BlobStoreGet for CountingSnapshot {
        type GetError<E: std::error::Error + Send + Sync + 'static> =
            <PileSnapshot as BlobStoreGet>::GetError<E>;
        fn get<T, S>(&self, handle: Inline<Handle<S>>) -> std::result::Result<T, Self::GetError<T::Error>>
        where
            S: BlobEncoding + 'static,
            T: TryFromBlob<S>,
            Handle<S>: InlineEncoding,
        {
            self.inner.get(handle)
        }
    }

    impl BlobStoreMeta for CountingSnapshot {
        type MetaError = <PileSnapshot as BlobStoreMeta>::MetaError;
        fn metadata<S>(
            &self,
            handle: Inline<Handle<S>>,
        ) -> std::result::Result<Option<BlobMetadata>, Self::MetaError>
        where
            S: BlobEncoding + 'static,
            Handle<S>: InlineEncoding,
        {
            self.inner.metadata(handle)
        }
    }

    impl CollectionRead for CountingSnapshot {
        type RecordsError = <PileSnapshot as CollectionRead>::RecordsError;
        type RecordIter<'a> = <PileSnapshot as CollectionRead>::RecordIter<'a>;
        fn records(&self) -> std::result::Result<Self::RecordIter<'_>, Self::RecordsError> {
            self.counts.full_select_records.fetch_add(1, Ordering::Relaxed);
            self.inner.records()
        }
        fn collections(&self) -> std::result::Result<Vec<CollectionHandle>, Self::RecordsError> {
            self.inner.collections()
        }
        fn select_records(
            &self,
            selectors: &BTreeSet<CollectionRecordSelector>,
        ) -> std::result::Result<Vec<CollectionRecord>, Self::RecordsError> {
            self.counts.full_select_records.fetch_add(1, Ordering::Relaxed);
            self.inner.select_records(selectors)
        }
        fn select_record_views(
            &self,
            selectors: &BTreeSet<CollectionRecordSelector>,
        ) -> std::result::Result<Vec<CollectionRecordView>, Self::RecordsError> {
            self.counts.full_select_record_views.fetch_add(1, Ordering::Relaxed);
            self.inner.select_record_views(selectors)
        }
        fn select_record_view_changes(
            &self,
            previous: &Self,
            selectors: &BTreeSet<CollectionRecordSelector>,
        ) -> std::result::Result<RecordViewChanges, Self::RecordsError> {
            self.counts.delta_record_view_changes.fetch_add(1, Ordering::Relaxed);
            self.inner.select_record_view_changes(&previous.inner, selectors)
        }
    }

    impl KeyedCommitRead for CountingSnapshot {
        type KeyedCommitsError = <PileSnapshot as KeyedCommitRead>::KeyedCommitsError;
        fn keyed_foundations(
            &self,
            collection: CollectionHandle,
        ) -> std::result::Result<Vec<KeyedFoundation>, Self::KeyedCommitsError> {
            self.counts.full_keyed_foundations.fetch_add(1, Ordering::Relaxed);
            self.inner.keyed_foundations(collection)
        }
        fn keyed_foundation_changes(
            &self,
            previous: &Self,
            collection: CollectionHandle,
        ) -> std::result::Result<KeyedFoundationChanges, Self::KeyedCommitsError> {
            self.counts.delta_keyed_foundation_changes.fetch_add(1, Ordering::Relaxed);
            if self.force_keyed_rebuild {
                return Ok(KeyedFoundationChanges::Rebuild);
            }
            if let Some(removed) = self.force_keyed_removal {
                return Ok(KeyedFoundationChanges::Delta {
                    added: Vec::new(),
                    removed: vec![removed],
                });
            }
            self.inner.keyed_foundation_changes(&previous.inner, collection)
        }
        fn keyed_foundation_collections(
            &self,
        ) -> std::result::Result<Vec<CollectionHandle>, Self::KeyedCommitsError> {
            self.inner.keyed_foundation_collections()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let (layout, _, typed) = switched_node(dir.path());
    let pk = typed.public_key();
    let mut node = NodeStore::open_node(&layout.default_pile(), &layout.default_key()).unwrap();
    let shared = node
        .pile
        .register_collection::<blobencodings::SimpleArchive>(
            keyed_private_descriptor("shared-delta-root", &pk).unwrap(),
        )
        .unwrap();
    use crate::node_schema as attrs;
    use faculties::schemas::{config::config, workspace::PROJECT_DESTINATION};
    let route = entity! { metadata::tag: PROJECT_DESTINATION, config::selects: shared.handle() };
    let edit = entity! {
        metadata::tag: attrs::WORKSPACE, config::anchor: genid().id,
        metadata::name: "Shared Delta WS", attrs::enrolled: true,
        attrs::workspace_route*: route,
    };
    let ws = edit.root().unwrap();
    node.writer.commit(&mut node.pile, node.config, edit).unwrap();
    for i in 0..8usize {
        node.pile
            .commit_keyed_fragment(shared, &typed, entity! { metadata::name: format!("seed-{i}") })
            .unwrap();
    }
    node.pile.flush().unwrap();

    let counts = Arc::new(Counts::default());
    let wrap = |snap: PileSnapshot| CountingSnapshot {
        inner: snap,
        counts: counts.clone(),
        force_keyed_rebuild: false,
        force_keyed_removal: None,
    };

    let changes = faculties::mcp::notifications::ToolListChanges::new();
    let mut obs: FacultyRouteObserver<CountingSnapshot> = FacultyRouteObserver::default();
    let view = node.config().unwrap();
    assert!(obs.refresh_routes(&view, &changes).unwrap().is_empty());
    let snap0 = wrap(node.pile.snapshot().unwrap());
    assert!(obs.check(&snap0, &changes).is_empty());

    // 1. Ordinary commit on the shared root: zero full scans, exactly one delta call each.
    node.pile
        .commit_keyed_fragment(shared, &typed, entity! { metadata::name: "ordinary-after-seed" })
        .unwrap();
    node.pile.flush().unwrap();
    let snap1 = wrap(node.pile.snapshot().unwrap());
    assert!(obs.check(&snap1, &changes).is_empty());
    assert_eq!(counts.full_select_records.load(Ordering::Relaxed), 0);
    assert_eq!(counts.full_select_record_views.load(Ordering::Relaxed), 0);
    assert_eq!(counts.full_keyed_foundations.load(Ordering::Relaxed), 0);
    assert_eq!(counts.delta_record_view_changes.load(Ordering::Relaxed), 1);
    assert_eq!(counts.delta_keyed_foundation_changes.load(Ordering::Relaxed), 1);

    // 2. Faculty commit with withheld signature blob -> silent until blob arrives, still zero full scans.
    let fac_frag: Fragment = entity! {
        metadata::tag: TOOL_REVISION_TAG,
        crate::loaded_faculty::schema::tool_name: "delta_tool",
        crate::loaded_faculty::schema::enabled: true,
    };
    let data_h = node
        .pile
        .put::<blobencodings::SimpleArchive, _>(fac_frag.facts().to_blob())
        .unwrap();
    let meta_h = node
        .pile
        .put::<blobencodings::SimpleArchive, _>(TribleSet::new().to_blob())
        .unwrap();
    let (kc, pk_blob, sig_blob) =
        KeyedCommit::sign(&typed, shared.handle(), data_h.transmute(), meta_h).unwrap();
    node.pile
        .put::<triblespace::core::signing::SigningPublicKey, _>(pk_blob)
        .unwrap();
    node.pile.insert_keyed_commit(&kc).unwrap();
    node.pile.flush().unwrap();
    let snap2 = wrap(node.pile.snapshot().unwrap());
    assert!(obs.check(&snap2, &changes).is_empty());
    node.pile
        .put::<triblespace::core::signing::SigningSignature, _>(sig_blob)
        .unwrap();
    node.pile.flush().unwrap();
    let snap3 = wrap(node.pile.snapshot().unwrap());
    assert_eq!(obs.check(&snap3, &changes), vec![ws]);
    assert_eq!(counts.full_select_records.load(Ordering::Relaxed), 0);
    assert_eq!(counts.full_select_record_views.load(Ordering::Relaxed), 0);
    assert_eq!(counts.full_keyed_foundations.load(Ordering::Relaxed), 0);

    // 3. Rebuild and Delta removal both fail-safe notify without full scans.
    let snap_rebuild = CountingSnapshot {
        inner: snap3.inner.clone(),
        counts: counts.clone(),
        force_keyed_rebuild: true,
        force_keyed_removal: None,
    };
    assert_eq!(obs.check(&snap_rebuild, &changes), vec![ws]);
    let snap_removed = CountingSnapshot {
        inner: snap3.inner.clone(),
        counts: counts.clone(),
        force_keyed_rebuild: false,
        force_keyed_removal: Some(KeyedFoundation::Commit(kc)),
    };
    assert_eq!(obs.check(&snap_removed, &changes), vec![ws]);
    assert_eq!(counts.full_select_records.load(Ordering::Relaxed), 0);
    assert_eq!(counts.full_select_record_views.load(Ordering::Relaxed), 0);
    assert_eq!(counts.full_keyed_foundations.load(Ordering::Relaxed), 0);

    node.close().unwrap();
}

#[test]
fn single_collection_workspace_reopens_with_one_keyed_selection() {
    use crate::node_schema as attrs;
    use faculties::schemas::config::config;
    let dir = tempfile::tempdir().unwrap();
    let (layout, _, _) = switched_node(dir.path());
    let open = || NodeStore::open_node(&layout.default_pile(), &layout.default_key()).unwrap();
    let mut node = open();
    let before = node.config().unwrap();
    let revision = node.create_project(&before, "Project", None).unwrap();
    assert!(node.create_project(&before, "Stale", None).is_err());
    node.close().unwrap();

    let mut node = open();
    let view = node.config().unwrap();
    let workspace = view.workspace(revision).unwrap().unwrap();
    let root = workspace.routes[&faculties::schemas::compass::DEFAULT_SCOPE_ID];
    assert!(workspace.routes.contains_key(&faculties::schemas::files::DEFAULT_SCOPE_ID));
    assert!(!workspace.routes.contains_key(&faculties::schemas::orient::RECEIPTS_SCOPE_ID));
    assert!(!workspace.routes.contains_key(&faculties::schemas::blockdag::DEFAULT_SCOPE_ID));
    assert!(!workspace.routes.contains_key(&faculties::schemas::models::COLLECTION_SCOPE_ID));
    assert!(!workspace.routes.contains_key(&faculties::schemas::swarm_health::DEFAULT_SCOPE_ID));
    assert!(workspace.routes.values().all(|other| *other == root));
    let facts = view.facts().unwrap();
    let routes = find!(route: Id, pattern!(&facts, [
        { revision @ attrs::workspace_route: ?route },
        { ?route @ config::selects: root },
    ])).count();
    assert_eq!(routes, 1);
    assert_eq!(selection::sync_selection(&facts, root), Selection::Selected);
    assert_eq!(view.workspace_ids().unwrap(), vec![revision]);
    node.close().unwrap();
}

/// End-to-end incremental workspace carry across two independent switched
/// ML-DSA-44 `Runtime` nodes speaking real `/39` loopback peer sync with live
/// maintenance and live MCP tool dispatch.
///
/// Exercises:
/// 1. Initial carry on writer (keeping old workspace routes and Config intact)
///    replicating over `/39` to a read-only peer whose own live maintenance
///    worker indexes the destination automatically.
/// 2. Partitioned delayed writes: peer adds a remote-only note on the shared
///    old Goals root while offline, writer adds a destination-only note and
///    runs a zero-carry pass before reconnect.
/// 3. Reconnect over `/39`: destination-only note reaches peer, delayed old
///    note reaches writer, catch-up carry picks up the delayed old note and
///    replicates it back over `/39`, and the peer preserves the exact warning-
///    free read across a cold reopen with the writer stopped.
#[test]
fn incremental_carry_syncs_over_keyed_transport_and_catches_delayed_peer_write() {
    use crate::transport::client::Client;
    use anyhow::Context;
    use serde_json::{Value, json};
    use std::net::SocketAddr;
    use triblespace::core::capability::capability_action;
    use triblespace::core::collection::successor::quorum_binding;
    use triblespace::core::collection::{
        ACTION_READ, ACTION_WRITE, CollectionStoreExt, descriptor,
    };
    use triblespace::core::repo::{BlobStorePut, StorageFlush};
    use triblespace::core::signing::SigningPublicKey;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let dir_a = dir.path().join("writer");
    let dir_b = dir.path().join("peer");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    let (layout_a, _, typed_a) = switched_node(&dir_a);
    let (layout_b, _, typed_b) = switched_node(&dir_b);
    let pk_a = typed_a.public_key();
    let pk_b = typed_b.public_key();
    let h_b = pk_b.get_handle();

    let read_cap = entity! { capability_action: ACTION_READ };
    let write_cap = entity! { capability_action: ACTION_WRITE };
    let old_policy = quorum_binding(read_cap.clone(), [pk_a.clone(), pk_b.clone()], 1).unwrap()
        + quorum_binding(write_cap.clone(), [pk_a.clone(), pk_b.clone()], 1).unwrap();
    let old_desc =
        descriptor::named_with_policies::<blobencodings::SimpleArchive>("shared-old-goals", old_policy);
    let dest_policy = quorum_binding(read_cap.clone(), [pk_a.clone(), pk_b.clone()], 1).unwrap()
        + quorum_binding(write_cap.clone(), [pk_a.clone()], 1).unwrap();
    let dest_desc = descriptor::named_with_policies::<blobencodings::SimpleArchive>(
        "shared-destination",
        dest_policy,
    );

    let seed_node = |layout: &Layout| -> (CollectionHandle, CollectionHandle, Id) {
        let mut node = NodeStore::open_node(&layout.default_pile(), &layout.default_key()).unwrap();
        let view = node.config().unwrap();
        node.put_settings(&view, &settings(true)).unwrap();
        for pk in [&pk_a, &pk_b] {
            node.pile.put::<SigningPublicKey, _>(pk.clone()).unwrap();
        }
        node.pile
            .put::<blobencodings::SimpleArchive, _>(read_cap.facts().clone())
            .unwrap();
        node.pile
            .put::<blobencodings::SimpleArchive, _>(write_cap.facts().clone())
            .unwrap();
        let old_col = node
            .pile
            .register_collection::<blobencodings::SimpleArchive>(old_desc.clone())
            .unwrap();
        let dest_col = node
            .pile
            .register_collection::<blobencodings::SimpleArchive>(dest_desc.clone())
            .unwrap();
        let keyed = node.writer.keyed().unwrap().clone();
        for root in [old_col.handle(), dest_col.handle()] {
            selection::write_keyed_sync_selection(
                &mut node.pile,
                node.config,
                keyed.signer(),
                root,
                true,
            )
            .unwrap();
        }
        let mut ws_old = crate::workspace::Workspace::new("Shared Old");
        ws_old
            .routes
            .insert(faculties::schemas::compass::DEFAULT_SCOPE_ID, old_col.handle());
        let view = node.config().unwrap();
        let old_ws_id = node.put_workspace(&view, &ws_old).unwrap();
        node.pile.flush().unwrap();
        node.close().unwrap();
        (old_col.handle(), dest_col.handle(), old_ws_id)
    };

    let (old_goals_a, dest_a, old_ws_a) = seed_node(&layout_a);
    let (old_goals_b, dest_b, old_ws_b) = seed_node(&layout_b);
    assert_eq!(old_goals_a, old_goals_b);
    assert_eq!(dest_a, dest_b);
    let destination = dest_a;
    let dest_str = format!("blake3:{}", hex::encode(destination.raw));
    let old_ws_a_str = format!("{old_ws_a:X}");
    let old_ws_b_str = format!("{old_ws_b:X}");

    let start_live = |layout: &Layout| -> (Runtime, String, Vec<SocketAddr>) {
        let app = Runtime::start_with_guard(layout, Arc::new(|| Ok(()))).unwrap();
        let status = wait_for(&app, |s| {
            s.node.sync_running && !s.node.bound_sockets.is_empty() && s.mcp_url.is_some()
        });
        let addrs: Vec<SocketAddr> = status
            .node
            .bound_sockets
            .iter()
            .map(|s| s.parse::<SocketAddr>().unwrap())
            .collect();
        let url = status.mcp_url.clone().unwrap();
        (app, url, addrs)
    };

    let set_peer_addrs = |layout: &Layout, addrs: &[SocketAddr]| {
        let mut node = NodeStore::open_node(&layout.default_pile(), &layout.default_key()).unwrap();
        let keyed = node.writer.keyed().unwrap().clone();
        selection::write_keyed_sync_addresses(
            &mut node.pile,
            node.config,
            keyed.signer(),
            h_b,
            addrs.iter().copied(),
        )
        .unwrap();
        node.pile.flush().unwrap();
        node.close().unwrap();
    };

    let mcp_raw = |layout: &Layout, url: &str, name: &str, args: Value| -> anyhow::Result<Value> {
        rt.block_on(async {
            let mut client = Client::connect(layout, url).await?;
            let result = client.call(name, args).await;
            client.close().await;
            result
        })
    };

    let strict_text = |value: &Value| -> anyhow::Result<String> {
        if value.get("isError").and_then(Value::as_bool) == Some(true) {
            anyhow::bail!("MCP tool returned error: {value}");
        }
        let parts = value
            .get("content")
            .and_then(Value::as_array)
            .context("expected MCP content array")?;
        if parts.len() != 1 {
            anyhow::bail!("expected single warning-free content part, got {value}");
        }
        let text = parts[0]
            .get("text")
            .and_then(Value::as_str)
            .context("expected text content part")?;
        if text.starts_with("Note:") {
            anyhow::bail!("unexpected warning note part: {text}");
        }
        Ok(text.to_owned())
    };

    let mcp_json = |layout: &Layout, url: &str, name: &str, args: Value| -> Value {
        let raw = mcp_raw(layout, url, name, args).unwrap();
        let text = strict_text(&raw).unwrap();
        serde_json::from_str(&text).unwrap()
    };

    let wait_goal_show = |layout: &Layout,
                          url: &str,
                          ws: &str,
                          goal_id: &str,
                          accept: &dyn Fn(&str) -> bool|
     -> String {
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let last = match mcp_raw(layout, url, "goals_show", json!({"workspace": ws, "id": goal_id})) {
                Ok(raw) => match strict_text(&raw) {
                    Ok(text) if accept(&text) => return text,
                    Ok(text) => format!("not yet matching: {text}"),
                    Err(err) => format!("warning/error: {err:#}"),
                },
                Err(err) => format!("rpc error: {err:#}"),
            };
            assert!(
                Instant::now() < deadline,
                "timed out waiting for goals_show on {ws}: {last}"
            );
            thread::sleep(Duration::from_millis(150));
        }
    };

    let run_carry = || -> usize {
        let mut node =
            NodeStore::open_node(&layout_a.default_pile(), &layout_a.default_key()).unwrap();
        let view = node.config().unwrap();
        let (saved, direct) = view.saved_workspace(old_ws_a).unwrap().unwrap();
        assert!(direct.is_none());
        let roles = saved.routes.iter().map(|(&r, &h)| (r, h)).collect();
        let report = node
            .carry_workspace_sources(&view, &saved, roles, vec![], Some(destination), true)
            .unwrap();
        assert_eq!(report.workspace_after, None);
        assert_eq!(report.target, Some(destination));
        assert_eq!(
            (report.missing_after, report.outstanding_after),
            (Some(0), Some(0))
        );
        assert!(!node.config_changed(&view).unwrap());
        node.pile.flush().unwrap();
        node.close().unwrap();
        report.carried_net_new
    };

    // Start live Peer B, wire Peer A -> Peer B, and start live Peer A.
    let (mut app_b, url_b, addrs_b1) = start_live(&layout_b);
    set_peer_addrs(&layout_a, &addrs_b1);
    let (mut app_a, url_a, _) = start_live(&layout_a);

    // Select the agreed destination as a direct workspace on both live owners.
    let select_dest = |layout: &Layout, url: &str| -> String {
        let obs = mcp_json(layout, url, "config_inspect", json!({}))["observation"]
            .as_str()
            .unwrap()
            .to_owned();
        mcp_json(
            layout,
            url,
            "config_create_workspace",
            json!({
                "observation": obs,
                "label": "Shared New",
                "destination": dest_str,
            }),
        )["workspace"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let target_a = select_dest(&layout_a, &url_a);
    let target_b = select_dest(&layout_b, &url_b);
    assert_ne!(target_a, target_b);

    // Peer B is read-only on destination.
    let denied = mcp_raw(
        &layout_b,
        &url_b,
        "goals_add",
        json!({"workspace": target_b, "title": "denied"}),
    );
    assert!(
        denied.is_err()
            || denied
                .as_ref()
                .ok()
                .and_then(|v| v.get("isError"))
                .and_then(Value::as_bool)
                == Some(true),
        "read-only peer must not write to destination: {denied:?}"
    );

    // Read-only destination preflight on both live owners agrees on handle and distinguishes write standing.
    let preflight = |layout: &Layout, url: &str, source_ws: &str| -> Value {
        let obs = mcp_json(layout, url, "config_inspect", json!({}))["observation"]
            .as_str()
            .unwrap()
            .to_owned();
        mcp_json(
            layout,
            url,
            "config_preflight_workspace_destination",
            json!({
                "observation": obs,
                "source_workspace": source_ws,
                "destination": dest_str,
            }),
        )
    };
    let pf_a = preflight(&layout_a, &url_a, &old_ws_a_str);
    let pf_b = preflight(&layout_b, &url_b, &old_ws_b_str);
    assert_eq!(pf_a["applied"], false);
    assert_eq!(pf_b["applied"], false);
    assert_eq!(pf_a["destination"], dest_str);
    assert_eq!(pf_b["destination"], dest_str);
    assert_eq!(
        pf_a["audience"]["collections"][&dest_str]["local_node"]["read"]["outcome"],
        "met"
    );
    assert_eq!(
        pf_a["audience"]["collections"][&dest_str]["local_node"]["write"]["outcome"],
        "met"
    );
    assert_eq!(
        pf_b["audience"]["collections"][&dest_str]["local_node"]["read"]["outcome"],
        "met"
    );
    assert_eq!(
        pf_b["audience"]["collections"][&dest_str]["local_node"]["write"]["outcome"],
        "unmet"
    );

    let preflight_cov = |layout: &Layout, url: &str, source_ws: &str| -> Value {
        let obs = mcp_json(layout, url, "config_inspect", json!({}))["observation"]
            .as_str()
            .unwrap()
            .to_owned();
        mcp_json(
            layout,
            url,
            "config_preflight_workspace_destination",
            json!({
                "observation": obs,
                "source_workspace": source_ws,
                "destination": dest_str,
                "include_coverage": true,
            }),
        )
    };

    // Stage 1: Writer creates a goal on old workspace, carries it once, and
    // replicates over real /39 sync while Peer B stays running.
    let added = strict_text(
        &mcp_raw(
            &layout_a,
            &url_a,
            "goals_add",
            json!({"workspace": old_ws_a_str, "title": "Field notes"}),
        )
        .unwrap(),
    )
    .unwrap();
    let goal_id = added
        .trim()
        .strip_prefix("Added goal ")
        .expect("goal receipt")
        .to_owned();

    let cov_a_pre = preflight_cov(&layout_a, &url_a, &old_ws_a_str);
    assert_eq!(cov_a_pre["coverage"]["source_admitted_count"], 1);
    assert_eq!(cov_a_pre["coverage"]["destination_admitted_count"], 0);
    assert_eq!(cov_a_pre["coverage"]["missing_in_destination_count"], 1);
    assert_eq!(cov_a_pre["coverage"]["local_signer_outstanding"], 1);

    app_a.finish().unwrap();
    assert!(run_carry() > 0);
    assert_eq!(run_carry(), 0);
    let (mut app_a, url_a, _) = start_live(&layout_a);

    let b_dest_1 = wait_goal_show(&layout_b, &url_b, &target_b, &goal_id, &|t| {
        t.contains("Field notes")
    });
    assert!(b_dest_1.contains("Field notes"));
    let _ = wait_goal_show(&layout_b, &url_b, &old_ws_b_str, &goal_id, &|t| {
        t.contains("Field notes")
    });
    let cov_a_s1 = preflight_cov(&layout_a, &url_a, &old_ws_a_str);
    let cov_b_s1 = preflight_cov(&layout_b, &url_b, &old_ws_b_str);
    assert_eq!(cov_a_s1["coverage"]["missing_in_destination_count"], 0);
    assert_eq!(cov_b_s1["coverage"]["missing_in_destination_count"], 0);
    assert_eq!(cov_a_s1["coverage"]["source_admitted_count"], 1);
    assert_eq!(cov_b_s1["coverage"]["source_admitted_count"], 1);
    assert_eq!(cov_a_s1["coverage"]["destination_admitted_count"], 1);
    assert_eq!(cov_b_s1["coverage"]["destination_admitted_count"], 1);
    assert_eq!(
        cov_a_s1["coverage"]["destination_admitted_digest"],
        cov_b_s1["coverage"]["destination_admitted_digest"]
    );
    assert_eq!(cov_a_s1["coverage"]["local_signer_outstanding"], 0);
    assert_eq!(cov_b_s1["coverage"]["local_signer_outstanding"], Value::Null);
    assert_eq!(cov_b_s1["coverage"]["unresident_destination_archives"], 0);

    // Stage 2: Partition. Stop Peer B, write a destination-only note on Peer A,
    // and run a zero-carry pass on Peer A before Peer B writes its offline note.
    app_b.finish().unwrap();

    let add_note = |layout: &Layout, url: &str, ws: &str, body: &str| -> String {
        let receipt = strict_text(
            &mcp_raw(
                layout,
                url,
                "goals_note",
                json!({"workspace": ws, "id": goal_id, "note": body}),
            )
            .unwrap(),
        )
        .unwrap();
        receipt
            .strip_prefix("Added note ")
            .expect("note receipt")
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned()
    };

    let dest_note_id = add_note(&layout_a, &url_a, &target_a, "destination only");
    app_a.finish().unwrap();
    // A zero local carry on the writer proves nothing about unseen remote writes.
    assert_eq!(run_carry(), 0);

    // Bring Peer B up alone (Peer A is stopped, Peer B has no address for A).
    let (mut app_b, url_b, addrs_b2) = start_live(&layout_b);
    let b_partitioned = strict_text(
        &mcp_raw(
            &layout_b,
            &url_b,
            "goals_show",
            json!({"workspace": target_b, "id": goal_id}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(b_partitioned.contains("Field notes"));
    assert!(!b_partitioned.contains(&dest_note_id));
    assert!(!b_partitioned.contains("destination only"));

    let remote_late_id = add_note(
        &layout_b,
        &url_b,
        &old_ws_b_str,
        "peer old write while partitioned",
    );
    let cov_b_part = preflight_cov(&layout_b, &url_b, &old_ws_b_str);
    assert_eq!(cov_b_part["coverage"]["source_admitted_count"], 2);
    assert_eq!(cov_b_part["coverage"]["destination_admitted_count"], 1);
    assert_eq!(cov_b_part["coverage"]["missing_in_destination_count"], 1);
    assert_eq!(cov_b_part["coverage"]["local_signer_outstanding"], Value::Null);

    // Stage 3: Reconnect over real /39 transport and observe both delayed arrivals.
    set_peer_addrs(&layout_a, &addrs_b2);
    let (mut app_a, url_a, _) = start_live(&layout_a);

    let b_after_dest = wait_goal_show(&layout_b, &url_b, &target_b, &goal_id, &|t| {
        t.contains(&dest_note_id)
    });
    assert!(b_after_dest.contains("destination only"));
    assert!(!b_after_dest.contains(&remote_late_id));

    let a_old_synced = wait_goal_show(&layout_a, &url_a, &old_ws_a_str, &goal_id, &|t| {
        t.contains(&remote_late_id)
    });
    assert!(a_old_synced.contains("peer old write while partitioned"));
    assert!(!a_old_synced.contains(&dest_note_id));

    let a_dest_before_catchup = strict_text(
        &mcp_raw(
            &layout_a,
            &url_a,
            "goals_show",
            json!({"workspace": target_a, "id": goal_id}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(a_dest_before_catchup.contains(&dest_note_id));
    assert!(!a_dest_before_catchup.contains(&remote_late_id));
    let cov_a_reconn = preflight_cov(&layout_a, &url_a, &old_ws_a_str);
    let cov_b_reconn = preflight_cov(&layout_b, &url_b, &old_ws_b_str);
    assert_eq!(cov_a_reconn["coverage"]["source_admitted_count"], 2);
    assert_eq!(cov_b_reconn["coverage"]["source_admitted_count"], 2);
    assert_eq!(cov_a_reconn["coverage"]["destination_admitted_count"], 2);
    assert_eq!(cov_b_reconn["coverage"]["destination_admitted_count"], 2);
    assert_eq!(cov_a_reconn["coverage"]["missing_in_destination_count"], 1);
    assert_eq!(cov_b_reconn["coverage"]["missing_in_destination_count"], 1);
    assert_eq!(cov_a_reconn["coverage"]["local_signer_outstanding"], 1);
    assert_eq!(cov_b_reconn["coverage"]["local_signer_outstanding"], Value::Null);
    assert_eq!(
        cov_a_reconn["coverage"]["destination_admitted_digest"],
        cov_b_reconn["coverage"]["destination_admitted_digest"]
    );

    // Catch-up carry picks up Peer B's delayed old-root write and replicates it
    // back over /39 while Peer B stays running.
    app_a.finish().unwrap();
    assert!(run_carry() > 0);
    assert_eq!(run_carry(), 0);
    let (mut app_a, url_a, _) = start_live(&layout_a);

    let b_final = wait_goal_show(&layout_b, &url_b, &target_b, &goal_id, &|t| {
        t.contains(&remote_late_id)
    });
    let a_final = strict_text(
        &mcp_raw(
            &layout_a,
            &url_a,
            "goals_show",
            json!({"workspace": target_a, "id": goal_id}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(b_final, a_final);
    for (key, body) in [
        (&remote_late_id, "peer old write while partitioned"),
        (&dest_note_id, "destination only"),
    ] {
        assert_eq!(b_final.matches(&format!("[{key}]")).count(), 1);
        let (_, row) = b_final.split_once(&format!("[{key}]")).unwrap();
        assert_eq!(row.lines().nth(1).map(str::trim), Some(body));
    }
    let a_old_final = strict_text(
        &mcp_raw(
            &layout_a,
            &url_a,
            "goals_show",
            json!({"workspace": old_ws_a_str, "id": goal_id}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(a_old_final.contains(&remote_late_id));
    assert!(!a_old_final.contains(&dest_note_id));
    let cov_a_final = preflight_cov(&layout_a, &url_a, &old_ws_a_str);
    let cov_b_final = preflight_cov(&layout_b, &url_b, &old_ws_b_str);
    assert_eq!(cov_a_final["coverage"]["missing_in_destination_count"], 0);
    assert_eq!(cov_b_final["coverage"]["missing_in_destination_count"], 0);
    assert_eq!(cov_a_final["coverage"]["source_admitted_count"], 2);
    assert_eq!(cov_b_final["coverage"]["source_admitted_count"], 2);
    assert_eq!(cov_a_final["coverage"]["destination_admitted_count"], 3);
    assert_eq!(cov_b_final["coverage"]["destination_admitted_count"], 3);
    assert_eq!(
        cov_a_final["coverage"]["destination_admitted_digest"],
        cov_b_final["coverage"]["destination_admitted_digest"]
    );
    assert_ne!(
        cov_a_final["coverage"]["destination_admitted_digest"],
        cov_a_reconn["coverage"]["destination_admitted_digest"]
    );
    for cov in [&cov_a_final["coverage"], &cov_b_final["coverage"]] {
        assert_eq!(cov["source_unavailable"], 0);
        assert_eq!(cov["source_undecided"], 0);
        assert_eq!(cov["source_unadmitted"], 0);
        assert_eq!(cov["source_invalid"], 0);
        assert_eq!(cov["destination_unavailable"], 0);
        assert_eq!(cov["destination_undecided"], 0);
        assert_eq!(cov["destination_unadmitted"], 0);
        assert_eq!(cov["destination_invalid"], 0);
        assert_eq!(cov["unresident_destination_archives"], 0);
        assert_eq!(cov["unresident_missing_archives"], 0);
        assert_eq!(cov["legacy_keyed_sources"], 0);
        assert_eq!(cov["legacy_keyed_destination"], 0);
    }
    assert_eq!(cov_a_final["coverage"]["local_signer_outstanding"], 0);
    assert_eq!(cov_b_final["coverage"]["local_signer_outstanding"], Value::Null);

    // Cold reopen check on Peer B with Writer completely stopped.
    app_a.finish().unwrap();
    app_b.finish().unwrap();
    let (mut app_b_cold, url_b_cold, _) = start_live(&layout_b);
    let b_cold_show = strict_text(
        &mcp_raw(
            &layout_b,
            &url_b_cold,
            "goals_show",
            json!({"workspace": target_b, "id": goal_id}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(b_cold_show, b_final);
    let b_cold_list = strict_text(
        &mcp_raw(
            &layout_b,
            &url_b_cold,
            "goals_list",
            json!({"workspace": target_b}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(b_cold_list.contains("Field notes"));
    app_b_cold.finish().unwrap();
}

/// Full shared-workspace rollout across two live switched ML-DSA-44 `Runtime`s
/// speaking real `/39` loopback peer sync and live maintenance, driven strictly
/// through live HTTP MCP (`config_carry_workspace_sources`,
/// `config_preflight_workspace_destination`, `config_switch_workspace_destination`).
///
/// Exercises:
/// 1. Writer carries via live MCP while both nodes stay running (Config unchanged).
/// 2. Partitioned RO peer adds a remote-only old-root note and is blocked from
///    switching (`missing_in_destination_count == 1`).
/// 3. Reconnect over `/39`, writer runs live MCP catch-up carry, both nodes agree
///    on `destination_admitted_digest` with `missing == 0`.
/// 4. Both RW writer and RO peer switch `"Shared Old"` in place onto `destination`
///    via live MCP `config_switch_workspace_destination(apply: true)` (preserving
///    anchor, label, and `workspace_source_routes`).
/// 5. A post-switch straggler note written directly to `old_goals` is carried via
///    live MCP `config_carry_workspace_sources(source_workspace, successor_workspace,
///    destination, apply: true)`, replicates over `/39`, and survives isolated cold
///    reopen on the RO peer with zero warnings.
#[test]
fn shared_workspace_rollout_over_keyed_transport_uses_mcp_carry_coverage_and_switch() {
    use crate::transport::client::Client;
    use anyhow::Context;
    use serde_json::{Value, json};
    use std::net::SocketAddr;
    use triblespace::core::capability::capability_action;
    use triblespace::core::collection::successor::quorum_binding;
    use triblespace::core::collection::{
        ACTION_READ, ACTION_WRITE, Collection, CollectionStoreExt, descriptor,
    };
    use triblespace::core::repo::{BlobStorePut, StorageFlush};
    use triblespace::core::signing::SigningPublicKey;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let dir_a = dir.path().join("writer");
    let dir_b = dir.path().join("peer");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    let (layout_a, _, typed_a) = switched_node(&dir_a);
    let (layout_b, _, typed_b) = switched_node(&dir_b);
    let pk_a = typed_a.public_key();
    let pk_b = typed_b.public_key();
    let h_b = pk_b.get_handle();

    let read_cap = entity! { capability_action: ACTION_READ };
    let write_cap = entity! { capability_action: ACTION_WRITE };
    let old_policy = quorum_binding(read_cap.clone(), [pk_a.clone(), pk_b.clone()], 1).unwrap()
        + quorum_binding(write_cap.clone(), [pk_a.clone(), pk_b.clone()], 1).unwrap();
    let old_desc =
        descriptor::named_with_policies::<blobencodings::SimpleArchive>("rollout-old-goals", old_policy);
    let dest_policy = quorum_binding(read_cap.clone(), [pk_a.clone(), pk_b.clone()], 1).unwrap()
        + quorum_binding(write_cap.clone(), [pk_a.clone()], 1).unwrap();
    let dest_desc = descriptor::named_with_policies::<blobencodings::SimpleArchive>(
        "rollout-destination",
        dest_policy,
    );

    let seed_node = |layout: &Layout| -> (CollectionHandle, CollectionHandle, Id) {
        let mut node = NodeStore::open_node(&layout.default_pile(), &layout.default_key()).unwrap();
        let view = node.config().unwrap();
        node.put_settings(&view, &settings(true)).unwrap();
        for pk in [&pk_a, &pk_b] {
            node.pile.put::<SigningPublicKey, _>(pk.clone()).unwrap();
        }
        node.pile
            .put::<blobencodings::SimpleArchive, _>(read_cap.facts().clone())
            .unwrap();
        node.pile
            .put::<blobencodings::SimpleArchive, _>(write_cap.facts().clone())
            .unwrap();
        let old_col = node
            .pile
            .register_collection::<blobencodings::SimpleArchive>(old_desc.clone())
            .unwrap();
        let dest_col = node
            .pile
            .register_collection::<blobencodings::SimpleArchive>(dest_desc.clone())
            .unwrap();
        let keyed = node.writer.keyed().unwrap().clone();
        for root in [old_col.handle(), dest_col.handle()] {
            selection::write_keyed_sync_selection(
                &mut node.pile,
                node.config,
                keyed.signer(),
                root,
                true,
            )
            .unwrap();
        }
        let mut ws_old = crate::workspace::Workspace::new("Shared Old");
        ws_old
            .routes
            .insert(faculties::schemas::compass::DEFAULT_SCOPE_ID, old_col.handle());
        let view = node.config().unwrap();
        let old_ws_id = node.put_workspace(&view, &ws_old).unwrap();
        node.pile.flush().unwrap();
        node.close().unwrap();
        (old_col.handle(), dest_col.handle(), old_ws_id)
    };

    let (old_goals, destination, old_ws_a) = seed_node(&layout_a);
    let (old_goals_b, dest_b, old_ws_b) = seed_node(&layout_b);
    assert_eq!(old_goals, old_goals_b);
    assert_eq!(destination, dest_b);
    let dest_str = format!("blake3:{}", hex::encode(destination.raw));
    let old_ws_a_str = format!("{old_ws_a:X}");
    let old_ws_b_str = format!("{old_ws_b:X}");

    let start_live = |layout: &Layout| -> (Runtime, String, Vec<SocketAddr>) {
        let app = Runtime::start_with_guard(layout, Arc::new(|| Ok(()))).unwrap();
        let status = wait_for(&app, |s| {
            s.node.sync_running && !s.node.bound_sockets.is_empty() && s.mcp_url.is_some()
        });
        let addrs: Vec<SocketAddr> = status
            .node
            .bound_sockets
            .iter()
            .map(|s| s.parse::<SocketAddr>().unwrap())
            .collect();
        let url = status.mcp_url.clone().unwrap();
        (app, url, addrs)
    };

    let set_peer_addrs = |layout: &Layout, addrs: &[SocketAddr]| {
        let mut node = NodeStore::open_node(&layout.default_pile(), &layout.default_key()).unwrap();
        let keyed = node.writer.keyed().unwrap().clone();
        selection::write_keyed_sync_addresses(
            &mut node.pile,
            node.config,
            keyed.signer(),
            h_b,
            addrs.iter().copied(),
        )
        .unwrap();
        node.pile.flush().unwrap();
        node.close().unwrap();
    };

    let mcp_raw = |layout: &Layout, url: &str, name: &str, args: Value| -> anyhow::Result<Value> {
        rt.block_on(async {
            let mut client = Client::connect(layout, url).await?;
            let result = client.call(name, args).await;
            client.close().await;
            result
        })
    };

    let strict_text = |value: &Value| -> anyhow::Result<String> {
        if value.get("isError").and_then(Value::as_bool) == Some(true) {
            anyhow::bail!("MCP tool returned error: {value}");
        }
        let parts = value
            .get("content")
            .and_then(Value::as_array)
            .context("expected MCP content array")?;
        if parts.len() != 1 {
            anyhow::bail!("expected single warning-free content part, got {value}");
        }
        let text = parts[0]
            .get("text")
            .and_then(Value::as_str)
            .context("expected text content part")?;
        if text.starts_with("Note:") {
            anyhow::bail!("unexpected warning note part: {text}");
        }
        Ok(text.to_owned())
    };

    let mcp_json = |layout: &Layout, url: &str, name: &str, args: Value| -> Value {
        let raw = mcp_raw(layout, url, name, args).unwrap();
        let text = strict_text(&raw).unwrap();
        serde_json::from_str(&text).unwrap()
    };

    let obs = |layout: &Layout, url: &str| -> String {
        mcp_json(layout, url, "config_inspect", json!({}))["observation"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    let wait_goal_show = |layout: &Layout,
                          url: &str,
                          ws: &str,
                          goal_id: &str,
                          accept: &dyn Fn(&str) -> bool|
     -> String {
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let last = match mcp_raw(layout, url, "goals_show", json!({"workspace": ws, "id": goal_id})) {
                Ok(raw) => match strict_text(&raw) {
                    Ok(text) if accept(&text) => return text,
                    Ok(text) => format!("not yet matching: {text}"),
                    Err(err) => format!("warning/error: {err:#}"),
                },
                Err(err) => format!("rpc error: {err:#}"),
            };
            assert!(
                Instant::now() < deadline,
                "timed out waiting for goals_show on {ws}: {last}"
            );
            thread::sleep(Duration::from_millis(150));
        }
    };

    let wait_cov = |layout: &Layout,
                    url: &str,
                    source_ws: &str,
                    accept: &dyn Fn(&Value) -> bool|
     -> Value {
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let out = mcp_json(
                layout,
                url,
                "config_preflight_workspace_destination",
                json!({
                    "observation": obs(layout, url),
                    "source_workspace": source_ws,
                    "destination": dest_str,
                    "include_coverage": true,
                }),
            );
            if accept(&out["coverage"]) {
                return out;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for coverage on {source_ws}: {out}"
            );
            thread::sleep(Duration::from_millis(150));
        }
    };

    // Start live Peer B and Peer A connected over real /39 sync.
    let (mut app_b, url_b, addrs_b1) = start_live(&layout_b);
    set_peer_addrs(&layout_a, &addrs_b1);
    let (mut app_a, url_a, _) = start_live(&layout_a);

    // Stage 1: Goal created on old_ws_a, carried via live MCP while both nodes stay live.
    let added = strict_text(
        &mcp_raw(
            &layout_a,
            &url_a,
            "goals_add",
            json!({"workspace": old_ws_a_str, "title": "Rollout goal"}),
        )
        .unwrap(),
    )
    .unwrap();
    let goal_id = added
        .trim()
        .strip_prefix("Added goal ")
        .expect("goal receipt")
        .to_owned();

    let obs_a1 = obs(&layout_a, &url_a);
    let carry_1 = mcp_json(
        &layout_a,
        &url_a,
        "config_carry_workspace_sources",
        json!({
            "observation": obs_a1,
            "source_workspace": old_ws_a_str,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": true,
        }),
    );
    assert_eq!(carry_1["applied"], true);
    assert_eq!(carry_1["config_unchanged"], true);
    assert_eq!(obs(&layout_a, &url_a), obs_a1);
    assert_eq!(carry_1["carry"]["missing_after"], 0);

    // Wait for both old_goals and destination to sync to Peer B over /39.
    let _ = wait_goal_show(&layout_b, &url_b, &old_ws_b_str, &goal_id, &|t| {
        t.contains("Rollout goal")
    });
    let cov_b1 = wait_cov(&layout_b, &url_b, &old_ws_b_str, &|c| {
        c["destination_admitted_count"] == 1
            && c["missing_in_destination_count"] == 0
            && c["unresident_destination_archives"] == 0
    });
    let cov_a1 = wait_cov(&layout_a, &url_a, &old_ws_a_str, &|c| {
        c["destination_admitted_count"] == 1 && c["missing_in_destination_count"] == 0
    });
    assert_eq!(
        cov_a1["coverage"]["destination_admitted_digest"],
        cov_b1["coverage"]["destination_admitted_digest"]
    );

    // Stage 2: Partition. Stop both, restart ONLY Peer B, write offline remote_late note,
    // and verify Peer B is BLOCKED from switching while missing_in_destination_count == 1.
    app_a.finish().unwrap();
    app_b.finish().unwrap();
    let (mut app_b, url_b, addrs_b2) = start_live(&layout_b);
    let remote_late_receipt = strict_text(
        &mcp_raw(
            &layout_b,
            &url_b,
            "goals_note",
            json!({"workspace": old_ws_b_str, "id": goal_id, "note": "offline remote note"}),
        )
        .unwrap(),
    )
    .unwrap();
    let remote_late_id = remote_late_receipt
        .strip_prefix("Added note ")
        .expect("note receipt")
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();

    let blocked_switch = mcp_raw(
        &layout_b,
        &url_b,
        "config_switch_workspace_destination",
        json!({
            "observation": obs(&layout_b, &url_b),
            "source_workspace": old_ws_b_str,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": true,
        }),
    );
    assert!(
        blocked_switch.is_err()
            || blocked_switch
                .as_ref()
                .ok()
                .and_then(|v| v.get("isError"))
                .and_then(Value::as_bool)
                == Some(true),
        "peer with uncarried local note must be blocked from switching: {blocked_switch:?}"
    );

    // Stage 3: Reconnect over /39, carry via live MCP on Peer A, verify matching coverage,
    // and switch BOTH RW Peer A and RO Peer B via live MCP!
    set_peer_addrs(&layout_a, &addrs_b2);
    let (mut app_a, url_a, _) = start_live(&layout_a);
    let _ = wait_goal_show(&layout_a, &url_a, &old_ws_a_str, &goal_id, &|t| {
        t.contains(&remote_late_id)
    });

    let carry_2 = mcp_json(
        &layout_a,
        &url_a,
        "config_carry_workspace_sources",
        json!({
            "observation": obs(&layout_a, &url_a),
            "source_workspace": old_ws_a_str,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": true,
        }),
    );
    assert_eq!(carry_2["carry"]["carried_net_new"], 1);
    assert_eq!(carry_2["carry"]["missing_after"], 0);

    let cov_a2 = wait_cov(&layout_a, &url_a, &old_ws_a_str, &|c| {
        c["source_admitted_count"] == 2
            && c["destination_admitted_count"] == 2
            && c["missing_in_destination_count"] == 0
    });
    let cov_b2 = wait_cov(&layout_b, &url_b, &old_ws_b_str, &|c| {
        c["source_admitted_count"] == 2
            && c["destination_admitted_count"] == 2
            && c["missing_in_destination_count"] == 0
            && c["unresident_destination_archives"] == 0
    });
    assert_eq!(
        cov_a2["coverage"]["destination_admitted_digest"],
        cov_b2["coverage"]["destination_admitted_digest"]
    );
    assert_eq!(cov_b2["coverage"]["local_signer_outstanding"], Value::Null);

    // Switch BOTH Peer A (RW) and Peer B (RO!) in place via live MCP.
    let sw_a = mcp_json(
        &layout_a,
        &url_a,
        "config_switch_workspace_destination",
        json!({
            "observation": obs(&layout_a, &url_a),
            "source_workspace": old_ws_a_str,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": true,
        }),
    );
    let sw_b = mcp_json(
        &layout_b,
        &url_b,
        "config_switch_workspace_destination",
        json!({
            "observation": obs(&layout_b, &url_b),
            "source_workspace": old_ws_b_str,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": true,
        }),
    );
    assert_eq!(sw_a["applied"], true);
    assert_eq!(sw_b["applied"], true);
    let switched_a = sw_a["successor_workspace"].as_str().unwrap().to_owned();
    let switched_b = sw_b["successor_workspace"].as_str().unwrap().to_owned();
    assert_ne!(switched_a, old_ws_a_str);
    assert_ne!(switched_b, old_ws_b_str);

    let b_switched_show = wait_goal_show(&layout_b, &url_b, &switched_b, &goal_id, &|t| {
        t.contains("Rollout goal") && t.contains(&remote_late_id)
    });
    assert!(b_switched_show.contains("offline remote note"));

    // Stage 4: Post-switch straggler note written directly to old_goals on Peer B
    // (simulating a late writer on the old root), synced over /39 to Peer A, and
    // caught up via live MCP config_carry_workspace_sources(source, successor, destination)!
    let straggler_id = genid();
    let straggler_hex = format!("{:X}", straggler_id.id).to_lowercase();
    app_b.finish().unwrap();
    {
        let mut node_b =
            NodeStore::open_node(&layout_b.default_pile(), &layout_b.default_key()).unwrap();
        let col = Collection::<blobencodings::SimpleArchive>::open(
            &node_b.pile.snapshot().unwrap(),
            old_goals,
        )
        .unwrap();
        let goal_entity = Id::from_hex(&goal_id).unwrap();
        let now = faculties::clock::point_now().unwrap();
        let fact = entity! {
            &straggler_id @
            triblespace::core::metadata::tag: faculties::schemas::compass::KIND_NOTE_ID,
            faculties::schemas::compass::board::task: goal_entity,
            faculties::schemas::compass::board::note: "post-switch straggler note",
            triblespace::core::metadata::created_at: now,
        };
        node_b.writer.commit(&mut node_b.pile, col, fact).unwrap();
        node_b.pile.flush().unwrap();
        node_b.close().unwrap();
    }
    let (mut app_b, url_b, addrs_b3) = start_live(&layout_b);
    app_a.finish().unwrap();
    set_peer_addrs(&layout_a, &addrs_b3);
    let (mut app_a, url_a, _) = start_live(&layout_a);

    // Wait for the straggler on old_goals to reach Peer A via /39, then carry it via live MCP!
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let preview = mcp_json(
            &layout_a,
            &url_a,
            "config_carry_workspace_sources",
            json!({
                "observation": obs(&layout_a, &url_a),
                "source_workspace": old_ws_a_str,
                "successor_workspace": switched_a,
                "destination": dest_str,
                "scope": "all_workspace_roles",
            }),
        );
        if preview["carry"]["carried_net_new"] == 1 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for straggler commit to reach Peer A: {preview}"
        );
        thread::sleep(Duration::from_millis(150));
    }

    let catchup = mcp_json(
        &layout_a,
        &url_a,
        "config_carry_workspace_sources",
        json!({
            "observation": obs(&layout_a, &url_a),
            "source_workspace": old_ws_a_str,
            "successor_workspace": switched_a,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": true,
        }),
    );
    assert_eq!(catchup["applied"], true);
    assert_eq!(catchup["config_unchanged"], true);
    assert_eq!(catchup["carry"]["carried_net_new"], 1);
    assert_eq!(catchup["carry"]["missing_after"], 0);

    let b_final = wait_goal_show(&layout_b, &url_b, &switched_b, &goal_id, &|t| {
        t.contains(&straggler_hex)
    });
    let a_final = strict_text(
        &mcp_raw(
            &layout_a,
            &url_a,
            "goals_show",
            json!({"workspace": switched_a, "id": goal_id}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(b_final, a_final);
    assert!(b_final.contains("post-switch straggler note"));
    assert!(b_final.contains("offline remote note"));

    // Isolated cold reopen on RO Peer B with Writer stopped.
    app_a.finish().unwrap();
    app_b.finish().unwrap();
    let (mut app_b_cold, url_b_cold, _) = start_live(&layout_b);
    let b_cold = strict_text(
        &mcp_raw(
            &layout_b,
            &url_b_cold,
            "goals_show",
            json!({"workspace": switched_b, "id": goal_id}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(b_cold, b_final);
    app_b_cold.finish().unwrap();
}
