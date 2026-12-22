use erlkonig_core::{
    config::Bootstrap,
    init,
    node_keys,
    node_store::{NodeSettings, NodeStore},
    paths::Layout,
    runtime::Runtime,
    status::Status,
};
use std::{
    collections::BTreeSet,
    fs,
    net::SocketAddr,
    thread,
    time::{Duration, Instant},
};
use triblespace::core::{
    blob::{Bytes, encodings::{UnknownBlob, simplearchive::SimpleArchive, utf8string::UTF8String}},
    collection::{
        Collection, CollectionRead, CollectionRecord, CollectionSnapshotExt, CollectionStoreExt,
        grant_collection_read, private_policy,
        selection::{self, CONFIG_COLLECTION_NAME, write_sync_selection},
    },
    inline::{Inline, encodings::hash::Handle},
    metadata,
    repo::{
        BlobStoreGet, BlobStorePut, KeyedCommitRead, SnapshotSource,
        StorageFlush, pile::Pile,
    },
    signing::SCHEME_ML_DSA_44,
    signing_key_file::{self, LoadedKey},
    trible::TribleSet,
};
use triblespace::prelude::{entity, find, pattern};
use triblespace_net::{
    host::{SyncAuthority, SyncDaemon},
    peer::{Peer, PeerConfig},
    reconcile::ReplicationMode,
};

fn unswitched_fixture(maintenance_enabled: bool) -> (tempfile::TempDir, Layout) {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().join("data"));
    fs::create_dir(&layout.dir).unwrap();
    let signer = init::prepare(&Bootstrap::new(&layout.dir)).unwrap();
    let mut node = NodeStore::open(&layout.default_pile(), signer).unwrap();
    let view = node.config().unwrap();
    node.put_settings(
        &view,
        &NodeSettings {
            mcp_port: 0,
            maintenance_enabled,
            relays: Some(Default::default()),
            mesh_seeds: Default::default(),
        },
    )
    .unwrap();
    node.close().unwrap();
    (dir, layout)
}

fn wait_for(app: &Runtime, label: &str, predicate: impl Fn(&Status) -> bool) -> Status {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = app.status();
        if predicate(&status) {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {label}; last status: {status:?}"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn names_in(pile: &mut Pile, collection: Collection<SimpleArchive>) -> Vec<String> {
    let snapshot = pile.snapshot().unwrap();
    let Ok(observed) = snapshot.collection(collection) else {
        return Vec::new();
    };
    let Ok(rows) = observed.view::<TribleSet>() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for name in find!(
        name: Inline<Handle<UTF8String>>,
        pattern!(&rows, [{ _?id @ metadata::name: ?name }])
    ) {
        if let Ok(value) = snapshot.get::<triblespace::core::blob::Blob<UTF8String>, _>(name) {
            out.push(String::from_utf8(value.bytes.as_ref().to_vec()).unwrap());
        }
    }
    out.sort();
    out
}

#[test]
fn unswitched_node_starts_wire39_publishes_single_legacy_addresses_and_releases_sockets() {
    let (_dir, layout) = unswitched_fixture(true);
    let legacy = signing_key_file::load_existing(&layout.default_key()).unwrap();
    let verifying = legacy.verifying_key();

    let mut app = Runtime::start(&layout).unwrap();
    let running = wait_for(&app, "unswitched /39 sync + maintenance", |s| {
        s.node.sync_running && s.node.maintenance_running && !s.node.bound_sockets.is_empty()
    });
    assert_eq!(running.node_id.as_deref(), Some(hex::encode(verifying.as_bytes()).as_str()));
    assert_eq!(running.node.node_id, running.node_id);
    assert!(running.node.problem.is_none(), "{:?}", running.node.problem);

    // The single /39 endpoint publishes its local addresses under the existing
    // legacy `sync_endpoint: VerifyingKey` register, with zero keyed commits.
    let deadline = Instant::now() + Duration::from_secs(20);
    let published = loop {
        let facts = app.config().unwrap().facts().unwrap();
        let addresses = selection::sync_addresses(&facts, verifying);
        if !addresses.is_empty() {
            break addresses;
        }
        assert!(
            Instant::now() < deadline,
            "unswitched /39 owner did not publish sync_addresses"
        );
        thread::sleep(Duration::from_millis(25));
    };
    let bound_ports: BTreeSet<u16> = running
        .node
        .bound_sockets
        .iter()
        .map(|s| s.parse::<SocketAddr>().unwrap().port())
        .collect();
    assert!(
        published
            .iter()
            .all(|addr| !addr.ip().is_unspecified() && bound_ports.contains(&addr.port())),
        "published={published:?} bound={:?}",
        running.node.bound_sockets
    );

    let config_handle = selection::config_handle(verifying);
    let mut pile = Pile::open(&layout.default_pile()).unwrap();
    let snapshot = pile.snapshot().unwrap();
    assert!(
        snapshot.keyed_commits(config_handle).unwrap().is_empty(),
        "unswitched owner must not write keyed commits into legacy config"
    );
    drop(snapshot);
    pile.close().unwrap();

    let sockets_before_stop = running.node.bound_sockets.clone();
    app.finish().unwrap();
    assert!(app.status().node.bound_sockets.is_empty());
    for socket in sockets_before_stop {
        drop(std::net::UdpSocket::bind(&socket).unwrap_or_else(|error| {
            panic!("bound socket {socket} was not released after shutdown: {error}")
        }));
    }
}

#[test]
fn interrupted_switch_refuses_wire39_sync_while_keeping_resident_config_usable() {
    // State 1: legacy self.key still present beside self.key.next.
    {
        let (_dir, layout) = unswitched_fixture(false);
        let next = layout
            .default_key()
            .with_file_name(signing_key_file::switch::NEXT_NAME);
        signing_key_file::init_typed(&next, SCHEME_ML_DSA_44).unwrap();
        let legacy = signing_key_file::load_existing(&layout.default_key()).unwrap();

        let mut app = Runtime::start(&layout).unwrap();
        let refused = wait_for(&app, "interrupted state 1 refusal", |s| {
            s.node.problem.is_some()
        });
        assert!(!refused.node.sync_running);
        assert!(refused.node.bound_sockets.is_empty());
        let problem = refused.node.problem.as_deref().unwrap();
        assert!(
            problem.contains("unfinished") && problem.contains("signing-key switch"),
            "unexpected problem diagnostic: {problem}"
        );
        // Resident config stays readable and zero sync_addresses were published.
        let facts = app.config().unwrap().facts().unwrap();
        assert!(selection::sync_addresses(&facts, legacy.verifying_key()).is_empty());
        app.finish().unwrap();
    }

    // State 3: self.key absent, self.ed25519.key + self.key.next present.
    {
        let (_dir, layout) = unswitched_fixture(false);
        let key = layout.default_key();
        let retained = key.with_file_name(signing_key_file::switch::RETIRED_NAME);
        let next = key.with_file_name(signing_key_file::switch::NEXT_NAME);
        fs::rename(&key, &retained).unwrap();
        signing_key_file::init_typed(&next, SCHEME_ML_DSA_44).unwrap();
        let legacy = signing_key_file::load_existing(&retained).unwrap();

        let mut app = Runtime::start(&layout).unwrap();
        let refused = wait_for(&app, "interrupted state 3 refusal", |s| {
            s.node.problem.is_some()
        });
        assert!(!refused.node.sync_running);
        assert!(refused.node.bound_sockets.is_empty());
        let problem = refused.node.problem.as_deref().unwrap();
        assert!(
            problem.contains("unfinished") && problem.contains("signing-key switch"),
            "unexpected problem diagnostic: {problem}"
        );
        let facts = app.config().unwrap().facts().unwrap();
        assert!(selection::sync_addresses(&facts, legacy.verifying_key()).is_empty());
        app.finish().unwrap();
    }
}

#[test]
fn unswitched_wire39_owner_syncs_legacy_collection_and_grants_with_typed_ed25519_peer() {
    let (dir, layout) = unswitched_fixture(false);
    let owner_key = signing_key_file::load_existing(&layout.default_key()).unwrap();
    let owner_vk = owner_key.verifying_key();
    let (owner_identity, owner_authority) = node_keys::sync_identity(&layout.default_key()).unwrap();
    assert_eq!(owner_authority, SyncAuthority::Legacy(owner_vk));
    let owner_endpoint = owner_identity.endpoint_id();

    let reader_key_path = dir.path().join("reader.key");
    let reader_key = signing_key_file::init(&reader_key_path).unwrap();
    let reader_vk = reader_key.verifying_key();

    // Seed one shared legacy collection (explicit READ grant to reader) and one
    // restricted private legacy collection (negative control) before startup.
    let (permitted, restricted) = {
        let mut pile = Pile::open(&layout.default_pile()).unwrap();
        let permitted = pile
            .collection("permitted-wire39", private_policy(owner_vk))
            .unwrap();
        let restricted = pile
            .collection("restricted-wire39", private_policy(owner_vk))
            .unwrap();
        let cfg = pile
            .collection(CONFIG_COLLECTION_NAME, private_policy(owner_vk))
            .unwrap();
        write_sync_selection(&mut pile, cfg, &owner_key, permitted.handle(), true).unwrap();
        write_sync_selection(&mut pile, cfg, &owner_key, restricted.handle(), true).unwrap();
        grant_collection_read(&mut pile, permitted.handle(), &owner_key, reader_vk).unwrap();
        pile.flush().unwrap();
        pile.close().unwrap();
        (permitted, restricted)
    };

    let mut app = Runtime::start(&layout).unwrap();
    wait_for(&app, "owner sync and selection", |s| {
        s.node.sync_running && s.sync_collections >= 2 && !s.node.bound_sockets.is_empty()
    });
    // Wait until the owner publishes its live /39 bound sockets to legacy config.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let facts = app.config().unwrap().facts().unwrap();
        if !selection::sync_addresses(&facts, owner_vk).is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "owner did not publish sync_addresses");
        thread::sleep(Duration::from_millis(25));
    }

    // Copy the owner's pile (holding its published legacy `sync_addresses`
    // register) to the reader's pile BEFORE committing the test payloads, and
    // give the reader `SyncDaemon::with_authority(owner_endpoint, Legacy)`.
    // Note: `Peer::new` keeps mDNS enabled, so this verifies live `/39`
    // legacy-key reachability, original Ed25519 commit preservation, grant
    // isolation, and standalone blob acquisition alongside the published
    // address register (not address-register-only discovery in isolation).
    let reader_pile_path = dir.path().join("reader.pile");
    fs::copy(layout.default_pile(), &reader_pile_path).unwrap();

    // Now commit one permitted record, one restricted record, and one standalone
    // payload on the owner only.
    let standalone_bytes = Bytes::from_source(b"wire39-single-address-standalone-blob".to_vec());
    let (permitted_commit, standalone_handle) = {
        let mut pile = Pile::open(&layout.default_pile()).unwrap();
        let sent = pile
            .commit(
                permitted,
                &owner_key,
                entity! { metadata::name: "wire39-permitted" },
            )
            .unwrap();
        pile.commit(
            restricted,
            &owner_key,
            entity! { metadata::name: "wire39-restricted" },
        )
        .unwrap();
        let handle = pile
            .put::<UnknownBlob, _>(standalone_bytes.clone())
            .unwrap();
        pile.flush().unwrap();
        pile.close().unwrap();
        (sent, handle)
    };

    // Configure reader's pile to select both collections under reader's key.
    {
        let mut pile = Pile::open(&reader_pile_path).unwrap();
        let cfg = pile
            .collection(CONFIG_COLLECTION_NAME, private_policy(reader_vk))
            .unwrap();
        write_sync_selection(&mut pile, cfg, &reader_key, permitted.handle(), true).unwrap();
        write_sync_selection(&mut pile, cfg, &reader_key, restricted.handle(), true).unwrap();
        pile.flush().unwrap();
        pile.close().unwrap();
    }

    let reader_identity = triblespace_net::identity::sync_identity_of_loaded(
        &reader_key_path,
        LoadedKey::Legacy(reader_key.clone()),
    )
    .unwrap();
    let mut reader = Peer::new(
        Pile::open(&reader_pile_path).unwrap(),
        reader_identity,
        SyncAuthority::Legacy(reader_vk),
        PeerConfig {
            daemon: Some(SyncDaemon::with_authority(
                owner_endpoint,
                SyncAuthority::Legacy(owner_vk),
            )),
            provider_publication_budget: Some(0),
            bind: Some("127.0.0.1:0".parse().unwrap()),
            relays: Vec::new(),
            mesh: None,
        },
    )
    .unwrap();
    reader.set_replication(
        ReplicationMode::Full,
        [permitted.handle(), restricted.handle()],
    );
    reader.activate_collections([permitted.handle(), restricted.handle()]);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut settled = None;
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                reader.try_refresh().unwrap();
                {
                    let mut store = reader.store();
                    let snap = store.snapshot().unwrap();
                    assert!(
                        !snap
                            .records()
                            .unwrap()
                            .any(|rec| rec.unwrap().collection() == restricted.handle()),
                        "reader received restricted collection without grant"
                    );
                }
                let got_names = names_in(&mut *reader.store(), permitted);
                if got_names == ["wire39-permitted"]
                    && settled
                        .get_or_insert_with(Instant::now)
                        .elapsed()
                        >= Duration::from_secs(2)
                {
                    break;
                }
                reader.reconcile().await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("reader did not sync permitted legacy collection over /39 via published sync_addresses");

        // Verify exact original legacy Ed25519 commit survived intact (no keyed commits).
        {
            let mut store = reader.store();
            let snap = store.snapshot().unwrap();
            assert!(snap.records().unwrap().any(|rec| matches!(
                rec.unwrap(),
                CollectionRecord::Commit(c) if c == permitted_commit && c.verify_strict().is_ok()
            )));
            assert!(snap.keyed_commits(permitted.handle()).unwrap().is_empty());
        }

        // Exact standalone blob acquisition over the same single-address /39 path.
        let fetched = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(bytes) = reader.acquire(standalone_handle).await.unwrap() {
                    break bytes;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("reader did not acquire standalone blob from unswitched /39 owner");
        assert_eq!(fetched.as_ref(), standalone_bytes.as_ref());
    });

    reader.shutdown_and_join().unwrap();
    reader.into_store().close().unwrap();
    app.finish().unwrap();
}
