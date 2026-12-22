use erlkonig_core::{
    config::Bootstrap,
    credentials, init,
    node_store::{NodeSettings, NodeStore},
    paths::Layout,
    runtime::Runtime,
};
use serde_json::{Value, json};
use std::{
    fs,
    net::TcpListener,
    process::Command,
    thread,
    time::{Duration, Instant},
};

/// The finished signing-key switch layout (state 5): a /38 node syncs and
/// writes as its typed ML-DSA-44 `self.key`; the retained Ed25519 key's public
/// half is its placement name.
fn switched(key: &std::path::Path) {
    use triblespace::core::{signing::SCHEME_ML_DSA_44, signing_key_file};
    fs::rename(
        key,
        key.with_file_name(signing_key_file::switch::RETIRED_NAME),
    )
    .unwrap();
    signing_key_file::init_typed(key, SCHEME_ML_DSA_44).unwrap();
}

fn fixture() -> (tempfile::TempDir, Layout) {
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
            maintenance_enabled: false,
            relays: Some(Default::default()),
            mesh_seeds: Default::default(),
        },
    )
    .unwrap();
    node.close().unwrap();
    (dir, layout)
}

/// A node already through the signing-key switch, for tests that need the /38
/// sync owner running. Its settings are in its keyed configuration, which a
/// switched node reads; the legacy one stays for history.
fn switched_fixture() -> (tempfile::TempDir, Layout) {
    let (dir, layout) = fixture();
    switched(&layout.default_key());
    let mut node = NodeStore::open_node(&layout.default_pile(), &layout.default_key()).unwrap();
    let view = node.config().unwrap();
    node.put_settings(
        &view,
        &NodeSettings {
            mcp_port: 0,
            maintenance_enabled: false,
            relays: Some(Default::default()),
            mesh_seeds: Default::default(),
        },
    )
    .unwrap();
    node.close().unwrap();
    (dir, layout)
}

/// A switched node's typed key, read from its own key file.
fn typed_signer(layout: &Layout) -> triblespace::core::signing::Signer {
    use triblespace::core::signing_key_file::{self, LoadedKey};
    match signing_key_file::load_any(&layout.default_key()).unwrap() {
        LoadedKey::Typed(signer) => signer,
        LoadedKey::Legacy(_) => panic!("not a switched node"),
    }
}

fn initialize() -> Value {
    json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{
        "protocolVersion":"2025-06-18", "capabilities":{}, "clientInfo":{"name":"erlkonig-native-test", "version":"1"}
    }})
}

#[test]
fn storage_folder_uses_the_frozen_runtime_binding() {
    let (dir, fixture) = fixture();
    let storage = dir.path().join("alternative storage");
    fs::create_dir(&storage).unwrap();
    let pile = storage.join("archive.pile");
    fs::rename(fixture.default_pile(), &pile).unwrap();
    let layout = Layout::application(dir.path().join("app metadata")).unwrap();
    fs::create_dir(&layout.dir).unwrap();
    let key = fixture.default_key();
    let public = hex::encode(
        triblespace::core::signing_key_file::load_existing(&key)
            .unwrap()
            .verifying_key()
            .to_bytes(),
    );
    let mut locator = erlkonig_core::config::NodeLocator {
        pile,
        key,
        expected_signer: public,
    };
    fs::write(
        layout.dir.join("node.json"),
        serde_json::to_vec(&locator).unwrap(),
    )
    .unwrap();
    let mut app = Runtime::start(&layout).unwrap();
    assert_eq!(app.binding().storage_folder(), Some(storage.as_path()));
    // A later locator edit cannot redirect a menu action in this owner.
    locator.pile = dir.path().join("not-the-running-store/other.pile");
    fs::write(
        layout.dir.join("node.json"),
        serde_json::to_vec(&locator).unwrap(),
    )
    .unwrap();
    assert_eq!(app.binding().storage_folder(), Some(storage.as_path()));
    app.finish().unwrap();
}

#[test]
fn authenticated_native_mcp_quit_and_restart() {
    let (_dir, layout) = switched_fixture();
    let mut app = Runtime::start(&layout).unwrap();
    let first = app.status();
    assert_eq!(first.active_work, 0, "idle app services do not animate");
    let url = first.mcp_url.unwrap();
    assert_eq!(first.sync_collections, 0);
    assert!(
        Runtime::start(&layout).is_err(),
        "one owner per data directory"
    );
    let token = credentials::load(&layout.dir.join("mcp.token")).unwrap();
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::ACCEPT,
        "application/json, text/event-stream".parse().unwrap(),
    );
    let client = reqwest::blocking::Client::builder()
        .default_headers(headers)
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    assert_eq!(
        client
            .post(&url)
            .json(&initialize())
            .send()
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .post(&url)
            .bearer_auth("wrong")
            .json(&initialize())
            .send()
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .post(&url)
            .bearer_auth(&token)
            .header("Origin", "https://untrusted.invalid")
            .json(&initialize())
            .send()
            .unwrap()
            .status(),
        403
    );
    let response = client
        .post(&url)
        .bearer_auth(&token)
        .json(&initialize())
        .send()
        .unwrap();
    assert!(response.status().is_success(), "HTTP {}", response.status());
    let session = response.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let initialized: Value = response.json().unwrap();
    assert!(initialized["result"]["serverInfo"].is_object());
    let notification = client
        .post(&url)
        .bearer_auth(&token)
        .header("mcp-session-id", &session)
        .header("mcp-protocol-version", "2025-06-18")
        .json(&json!({"jsonrpc":"2.0", "method":"notifications/initialized"}))
        .send()
        .unwrap();
    assert!(notification.status().is_success());
    let request = |method: &str, params: Value| {
        client
            .post(&url)
            .bearer_auth(&token)
            .header("mcp-session-id", &session)
            .header("mcp-protocol-version", "2025-06-18")
            .json(&json!({"jsonrpc":"2.0","id":2,"method":method,"params":params}))
            .send()
            .unwrap()
    };
    let tools: Value = request("tools/list", json!({})).json().unwrap();
    let catalog = tools["result"]["tools"].as_array().unwrap();
    for (current, removed) in [
        ("goals_list", "compass_list"),
        ("knowledge_show", "wiki_show"),
        ("decisions_propose", "decide_propose"),
    ] {
        assert!(catalog.iter().any(|tool| tool["name"] == current), "{current}");
        assert!(!catalog.iter().any(|tool| tool["name"] == removed), "{removed}");
    }
    let native: Value = request("tools/call", json!({"name":"goals_list","arguments":{}}))
        .json()
        .unwrap();
    assert_eq!(
        native["error"]["code"], -32602,
        "no implicit node workspace: {native}"
    );
    let listed: Value = request(
        "tools/call",
        json!({"name":"list_workspaces","arguments":{}}),
    )
    .json()
    .unwrap();
    assert!(listed.get("error").is_none(), "{listed}");
    assert_ne!(listed["result"]["isError"], true, "{listed}");
    let workspaces: Value =
        serde_json::from_str(listed["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(workspaces["workspaces"], json!([]));
    // Node administration stays reachable before any workspace exists, on
    // exactly the same authenticated local transport as ordinary tools.
    let inspect = json!({"name":"config_inspect","arguments":{}});
    assert_eq!(client.post(&url).json(&json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":inspect})).send().unwrap().status(),401);
    assert_eq!(client.post(&url).bearer_auth(&token).header("Origin","https://untrusted.invalid")
        .json(&json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":inspect})).send().unwrap().status(),403);
    // The peer publishes its bound addresses to Config on startup. Observe
    // them before taking the revision used to create the first workspace.
    let signer = typed_signer(&layout).public_key().get_handle();
    wait_for_stage(&app, "initial address publication", |_| {
        let facts = app.config().unwrap().facts().unwrap();
        !triblespace::core::collection::selection::keyed_sync_addresses(&facts, signer).is_empty()
    });
    let inspected: Value = request("tools/call",inspect).json().unwrap();
    let inspected: Value = serde_json::from_str(inspected["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(inspected["workspaces"],json!([]));
    assert_eq!(inspected["node_id"],first.node_id.clone().unwrap());
    assert!(!inspected.to_string().contains(&token));
    let created: Value = request("tools/call",json!({"name":"config_create_workspace","arguments":{
        "observation":inspected["observation"],"label":"First through MCP"}})).json().unwrap();
    assert_ne!(created["result"]["isError"], true, "{created}");
    let created: Value = serde_json::from_str(created["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let usable: Value = request("tools/call",json!({"name":"goals_list","arguments":{
        "workspace":created["workspace"]}})).json().unwrap();
    assert!(usable.get("error").is_none(),"{usable}");
    assert_ne!(usable["result"]["isError"],true,"{usable}");
    // A real hosted call distinguishes the intentional no-alias contract
    // from an omitted-workspace rejection. No retired operation is invoked.
    let retired: Value = request("tools/call", json!({"name":"compass_list","arguments":{
        "workspace":created["workspace"]}})).json().unwrap();
    assert_eq!(retired["error"]["code"], -32602, "{retired}");
    assert_eq!(retired["error"]["message"], "Unknown tool", "{retired}");
    let before = Instant::now();
    app.begin_shutdown();
    while !app.is_finished() && before.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(app.is_finished(), "idle native owners must stop promptly");
    app.finish().unwrap();
    assert_eq!(app.status().active_work, 0, "joined owners have no active work");
    assert!(
        client
            .post(&url)
            .bearer_auth(&token)
            .json(&initialize())
            .send()
            .is_err()
    );
    let addr = url.strip_prefix("http://").unwrap().trim_end_matches('/');
    drop(TcpListener::bind(addr).unwrap());
    let mut restarted = Runtime::start(&layout).unwrap();
    assert_eq!(restarted.status().node_id, first.node_id);
    restarted.finish().unwrap();
}

#[test]
fn quit_stops_accepting_and_bounds_a_stalled_http_body() {
    use std::io::Write;
    let (_dir, layout) = fixture();
    let mut app = Runtime::start(&layout).unwrap();
    let url = app.status().mcp_url.unwrap();
    let addr = url.strip_prefix("http://").unwrap().trim_end_matches('/');
    let token = credentials::load(&layout.dir.join("mcp.token")).unwrap();
    let mut connection = std::net::TcpStream::connect(addr).unwrap();
    write!(connection, "POST / HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nContent-Length: 1000\r\n\r\n{{").unwrap();
    thread::sleep(Duration::from_millis(50));
    let start = Instant::now();
    app.begin_shutdown();
    thread::sleep(Duration::from_millis(50));
    assert!(
        std::net::TcpStream::connect(addr).is_err(),
        "shutdown must stop accepting new connections"
    );
    while !app.is_finished() && start.elapsed() < Duration::from_secs(7) {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        app.is_finished(),
        "an incomplete HTTP body must not hold Quit indefinitely"
    );
    app.finish().unwrap();
    drop(connection);
    drop(TcpListener::bind(addr).unwrap());
}

fn wait_for(app: &Runtime, predicate: impl Fn(&erlkonig_core::status::Status) -> bool) {
    wait_for_stage(app, "runtime condition", predicate);
}

fn wait_for_stage(
    app: &Runtime,
    stage: &str,
    predicate: impl Fn(&erlkonig_core::status::Status) -> bool,
) {
    let began = Instant::now();
    loop {
        let status = app.status();
        if predicate(&status) {
            return;
        }
        assert!(
            began.elapsed() < Duration::from_secs(15),
            "timed out waiting for {stage}: {status:?}"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn one_store_services_ignore_workspace_edits_allow_concurrent_writers_and_close_own_only() {
    use triblespace::core::{
        collection::{
            CollectionSnapshotExt, CollectionStoreExt, KeyedCommitStoreExt,
            succinctarchive_union::{read_attached, simple_to_succinct},
        },
        metadata,
    };
    use triblespace::prelude::*;
    let (_dir, layout) = switched_fixture();
    let mut app = Runtime::start(&layout).unwrap();
    let expected = app.config().unwrap();
    app.put_settings(
        &expected,
        &NodeSettings {
            mcp_port: 0,
            relays: Some(Default::default()),
            ..NodeSettings::default()
        },
    )
    .unwrap();
    wait_for_stage(&app, "idle services to start", |s| {
        s.node.sync_running && s.node.maintenance_running
    });
    let before = app.status();
    assert_eq!(
        before.maintenance_targets, 0,
        "local control roots alone do not declare maintenance demand"
    );
    assert_eq!(before.sync_collections, 0, "local control roots do not require remote selection");
    assert!(!before.node.bound_sockets.is_empty());
    // The node writes as its typed key H: addresses are keyed by H, and an
    // external writer on this pile writes as H too.
    let signer = typed_signer(&layout);
    let public = signer.public_key();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let facts = app.config().unwrap().facts().unwrap();
        let addresses = triblespace::core::collection::selection::keyed_sync_addresses(&facts,
            public.get_handle());
        if !addresses.is_empty() {
            let ports = before.node.bound_sockets.iter().map(|value| value.parse::<std::net::SocketAddr>().unwrap().port()).collect::<std::collections::BTreeSet<_>>();
            assert!(addresses.iter().all(|address| ports.contains(&address.port()) && !address.ip().is_unspecified()));
            break;
        }
        assert!(Instant::now() < deadline, "actual daemon addresses were not published");
        thread::sleep(Duration::from_millis(20));
    }
    let view = app.config().unwrap();
    let revision = app.create_workspace(&view, "First bundle").unwrap();
    let workspace = app.config().unwrap().workspace(revision).unwrap().unwrap();
    let expected_selections = before.sync_collections + workspace.routes.len();
    wait_for_stage(
        &app,
        &format!("workspace selection = {expected_selections} with maintenance targets > 0"),
        |s| s.sync_collections == expected_selections && s.maintenance_targets > 0,
    );
    assert_eq!(
        app.status().node.sessions_started,
        1,
        "bundle is not a subscription or service owner"
    );
    let mut external =
        faculties::storage::open_pile_strict_as_keyed(&layout.default_pile(), public.get_handle())
            .unwrap();
    let root = external
        .register_collection::<triblespace::core::blob::encodings::simplearchive::SimpleArchive>(
            triblespace::core::collection::successor::keyed_private_descriptor("new arrival", &public)
                .unwrap(),
        )
        .unwrap();
    let prior = app.status().sync_collections;
    let maintenance_before = app.status().maintenance_targets;
    external
        .commit_keyed_fragment(
            root,
            &signer,
            entity! {metadata::name:"concurrent external writer"},
        )
        .unwrap();
    // Discovery lists durable ATTACH records, not descriptor-only declarations.
    // Bootstrap the first attachment, then leave the next leaf to the node.
    let index = external.attach(root, simple_to_succinct()).unwrap();
    {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime
            .block_on(external.ensure_attached_keyed(index, &signer))
            .unwrap();
    }
    let new_leaf = genid();
    external
        .commit_keyed_fragment(
            root,
            &signer,
            entity! { &new_leaf @ metadata::name: "leaf for the running node to index" },
        )
        .unwrap();
    external.flush().unwrap();
    wait_for_stage(
        &app,
        &format!("external attachment discovery: maintenance targets > {maintenance_before}"),
        |s| s.maintenance_targets > maintenance_before,
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        // snapshot() refreshes the independent reader. These stored-only reads
        // cannot build or publish the attachment whose progress we observe.
        let snapshot = external.snapshot().unwrap();
        let attached = snapshot.attached(index).unwrap();
        let read = read_attached(&attached).unwrap();
        let new_leaf_visible = exists!(pattern!(read.value(), [
            { new_leaf.id @ metadata::name: _?name }
        ]));
        if read.unread().is_empty() && new_leaf_visible {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "node did not cover the new external leaf: unread={}, visible={new_leaf_visible}, status={:?}",
            read.unread().len(),
            app.status()
        );
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(app.status().sync_collections, prior, "new admitted records do not auto-select peering");
    // An explicit native selection outside any bundle is respected.
    use triblespace::core::collection::selection;
    let config = external
        .register_collection::<triblespace::core::blob::encodings::simplearchive::SimpleArchive>(
            selection::keyed_config_descriptor(&public).unwrap(),
        )
        .unwrap();
    selection::write_keyed_sync_selection(&mut external, config, &signer, root.handle(), true).unwrap();
    external.flush().unwrap();
    wait_for_stage(
        &app,
        &format!("external native selection: sync collections > {prior}"),
        |s| s.sync_collections > prior,
    );
    // Explicit bundle consent additionally selects known C before recipient-
    // local evidence arrives; native authority still excludes it from upkeep.
    let stranger = ed25519_dalek::SigningKey::from_bytes(&[79; 32]);
    let pending = external.collection("pending enrolled root", faculties::collection_names::private_policy(stranger.verifying_key())).unwrap();
    external.flush().unwrap();
    let before_pending = app.status();
    let mut enrolled = erlkonig_core::workspace::Workspace::new("Chosen pending bundle");
    enrolled.routes.insert(erlkonig_core::workspace::roles()[0].0, pending.handle());
    let view = app.config().unwrap();
    app.put_workspace(&view, &enrolled).unwrap();
    wait_for_stage(
        &app,
        &format!(
            "pending bundle enrollment: sync collections > {}",
            before_pending.sync_collections
        ),
        |s| s.sync_collections > before_pending.sync_collections,
    );
    external.refresh().unwrap();
    let upkeep = erlkonig_core::workspace::AllAccessible::discover(
        &external.snapshot().unwrap(),
        &erlkonig_core::node_keys::NodeWriter::load(&layout.default_key()).unwrap(),
        [pending.handle()],
    ).unwrap();
    assert!(!upkeep.maintenance.contains(&pending.handle()),
        "pending enrollment is sync consent, not maintenance admission");
    // Counts can advance as other admitted roots acquire attached targets;
    // the exact pending root's exclusion is the permission invariant.
    assert_eq!(app.status().node.sessions_started, 1);
    app.finish().unwrap();
    external
        .commit_keyed_fragment(
            root,
            &signer,
            entity! {metadata::name:"external writer survives app shutdown"},
        )
        .unwrap();
    external.close().unwrap();
    for socket in before.node.bound_sockets {
        drop(std::net::UdpSocket::bind(socket).unwrap());
    }
}

#[test]
fn maintenance_changes_do_not_change_identity_or_store_and_restart_preserves_settings() {
    let (_dir, layout) = switched_fixture();
    let mut app = Runtime::start(&layout).unwrap();
    let identity = app.status().node_id;
    app.put_settings(
        &app.config().unwrap(),
        &NodeSettings {
            mcp_port: 0,
            maintenance_enabled: true,
            relays: Some(Default::default()),
            mesh_seeds: Default::default(),
        },
    )
    .unwrap();
    wait_for(&app, |s| s.node.maintenance_running);
    assert!(app.status().node.sync_running);
    app.put_settings(
        &app.config().unwrap(),
        &NodeSettings {
            mcp_port: 0,
            maintenance_enabled: false,
            relays: Some(Default::default()),
            mesh_seeds: Default::default(),
        },
    )
    .unwrap();
    wait_for(&app, |s| {
        !s.node.maintenance_running && !s.node.maintenance_enabled
    });
    app.finish().unwrap();
    let mut app = Runtime::start(&layout).unwrap();
    assert_eq!(app.status().node_id, identity);
    assert!(
        !app.config()
            .unwrap()
            .settings()
            .unwrap()
            .maintenance_enabled
    );
    app.finish().unwrap();
}

#[test]
fn two_app_directories_cannot_start_two_endpoints_for_one_identity() {
    let (dir, layout) = switched_fixture();
    let mut first = Runtime::start(&layout).unwrap();
    first
        .put_settings(
            &first.config().unwrap(),
            &NodeSettings {
                mcp_port: 0,
                maintenance_enabled: false,
                relays: Some(Default::default()),
                mesh_seeds: Default::default(),
            },
        )
        .unwrap();
    wait_for(&first, |s| s.node.sync_running);
    let other = Layout::new(dir.path().join("another-app"))
        .with_node(layout.default_pile(), layout.default_key());
    let mut second = Runtime::start(&other).unwrap();
    wait_for(&second, |s| s.node.problem.is_some());
    assert!(!second.status().node.sync_running);
    assert_eq!(second.status().node.sessions_started, 0);
    second.finish().unwrap();
    assert!(
        first.status().node.sync_running,
        "failed contender never closes the first endpoint"
    );
    first.finish().unwrap();
}

#[test]
fn unreadable_config_stops_the_owned_session() {
    use std::io::Write;
    let (_dir, layout) = switched_fixture();
    let mut app = Runtime::start(&layout).unwrap();
    app.put_settings(
        &app.config().unwrap(),
        &NodeSettings {
            mcp_port: 0,
            maintenance_enabled: true,
            relays: Some(Default::default()),
            mesh_seeds: Default::default(),
        },
    )
    .unwrap();
    wait_for(&app, |s| s.node.maintenance_running);
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(layout.default_pile())
        .unwrap();
    file.write_all(&[0xff; 256]).unwrap();
    file.sync_all().unwrap();
    wait_for(&app, |s| {
        s.config_problem.is_some() && !s.node.maintenance_running
    });
    let _ = app.finish();
}

// Opt-in isolated GUI preparation, never an application daemon mode.
#[test]
fn gui_fixture() {
    let Some(root) = std::env::var_os("ERLKONIG_GUI_FIXTURE") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    assert!(!root.exists(), "refuse to reuse a GUI fixture");
    let home = root.join("home");
    let layout = Layout::new(erlkonig_core::paths::default_data_dir_for(&home));
    fs::create_dir_all(&layout.dir).unwrap();
    let signer = init::prepare(&layout.bootstrap()).unwrap();
    let mut node = NodeStore::open(&layout.default_pile(), signer).unwrap();
    let view = node.config().unwrap();
    node.put_settings(
        &view,
        &NodeSettings {
            mcp_port: 0,
            maintenance_enabled: false,
            relays: Some(Default::default()),
            mesh_seeds: Default::default(),
        },
    )
    .unwrap();
    let view = node.config().unwrap();
    node.create_workspace(&view, "Personal").unwrap();
    let view = node.config().unwrap();
    node.create_workspace(&view, "Research").unwrap();
    node.close().unwrap();
    let signer = triblespace::core::signing_key_file::load_existing(&layout.default_key()).unwrap();
    erlkonig_core::node_cli::bind(
        &layout,
        &erlkonig_core::config::NodeLocator {
            pile: layout.default_pile(),
            key: layout.default_key(),
            expected_signer: hex::encode(signer.verifying_key().to_bytes()),
        },
    )
    .unwrap();
    fs::write(
        root.join("fixture.json"),
        serde_json::to_vec_pretty(
            &json!({"home":home,"pile":layout.default_pile(),"key":layout.default_key()}),
        )
        .unwrap(),
    )
    .unwrap();
}

// This is a test-harness process, never a shipped daemon/headless app mode.
#[test]
fn force_quit_fixture() {
    let Some(dir) = std::env::var_os("ERLKONIG_FORCE_QUIT_FIXTURE") else {
        return;
    };
    let layout = Layout::new(dir);
    if !layout.default_pile().exists() {
        let signer = init::prepare(&Bootstrap::new(&layout.dir)).unwrap();
        let mut node = NodeStore::open(&layout.default_pile(), signer).unwrap();
        let expected = node.config().unwrap();
        node.put_settings(
            &expected,
            &NodeSettings {
                mcp_port: 0,
                maintenance_enabled: false,
                relays: Some(Default::default()),
                mesh_seeds: Default::default(),
            },
        )
        .unwrap();
        node.close().unwrap();
    }
    let _app = Runtime::start(&layout).unwrap();
    fs::write(
        layout.dir.join("fixture-ready"),
        _app.status().mcp_url.unwrap(),
    )
    .unwrap();
    loop {
        thread::park();
    }
}

#[test]
fn force_quit_releases_listener_and_owner_lock() {
    let (_dir, layout) = fixture();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "force_quit_fixture", "--nocapture"])
        .env("ERLKONIG_FORCE_QUIT_FIXTURE", &layout.dir)
        .spawn()
        .unwrap();
    let before = Instant::now();
    while !layout.dir.join("fixture-ready").exists() && before.elapsed() < Duration::from_secs(10) {
        thread::sleep(Duration::from_millis(20));
    }
    if !layout.dir.join("fixture-ready").exists() {
        let _ = child.kill();
        let _ = child.wait();
        panic!("fixture did not start");
    }
    let url = fs::read_to_string(layout.dir.join("fixture-ready")).unwrap();
    // The fixture owns no helper processes; SIGKILL removes its native threads too.
    let output = Command::new("/bin/ps")
        .args(["-axo", "ppid="])
        .output()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|l| l.trim() == child.id().to_string())
    );
    child.kill().unwrap();
    child.wait().unwrap();
    drop(TcpListener::bind(url.strip_prefix("http://").unwrap().trim_end_matches('/')).unwrap());
    let mut restarted = Runtime::start(&layout).unwrap();
    restarted.finish().unwrap();
}

mod rules {
    //! The node evaluates rules routed by its workspaces, model-free, over a
    //! temporary pile. Rules and inputs use fresh opaque test ids.
    use super::*;
    use triblespace::core::collection::{
        Collection, CollectionHandle, CollectionSnapshotExt,
    };
    use triblespace::core::reactive::{collection::schema as reading, schema as rule};
    use triblespace::core::repo::pile::Pile;
    use triblespace::core::repo::{SnapshotSource, StorageFlush};
    use triblespace::core::trible::Trible;
    use triblespace::core::metadata;
    use triblespace::prelude::*;

    type Root = Collection<blobencodings::SimpleArchive>;

    fn link(facts: &mut TribleSet, e: Id, a: Id, v: Id) {
        let v: Inline<inlineencodings::GenId> = v.to_inline();
        facts.insert(&Trible::force(&e, &a, &v));
    }

    fn clause(facts: &mut TribleSet, revision: Id, relation: Id, s: Id, p: Id, o: Id) {
        let c = *genid();
        link(facts, revision, relation, c);
        link(facts, c, rule::subject.id(), s);
        link(facts, c, rule::predicate.id(), p);
        link(facts, c, rule::object.id(), o);
    }

    fn program(
        revision: Id,
        matches: (Id, Id, Id),
        core: Option<(Id, Id, Id)>,
        emits: (Id, Id, Id),
    ) -> TribleSet {
        let mut facts = TribleSet::new();
        link(&mut facts, revision, rule::operation.id(), rule::POSITIVE);
        clause(
            &mut facts,
            revision,
            rule::matches.id(),
            matches.0,
            matches.1,
            matches.2,
        );
        if let Some((s, p, o)) = core {
            clause(&mut facts, revision, rule::core.id(), s, p, o);
        }
        clause(
            &mut facts,
            revision,
            rule::emits.id(),
            emits.0,
            emits.1,
            emits.2,
        );
        facts
    }

    fn select(revisions: &[Id], supersedes: &[Id]) -> Fragment {
        entity! { _ @
            reading::reading_of: faculties::schemas::rules::ENVIRONMENT_ANCHOR,
            reading::selects*: revisions.iter().copied(),
            metadata::supersedes*: supersedes.iter().copied(),
        }
    }

    fn has(external: &mut Pile, root: Root, e: Id, a: Id, v: Id) -> bool {
        external.refresh().unwrap();
        let facts: TribleSet = external
            .snapshot()
            .unwrap()
            .collection(root)
            .unwrap()
            .view()
            .unwrap();
        let mut probe = TribleSet::new();
        link(&mut probe, e, a, v);
        probe.difference(&facts).is_empty()
    }

    fn wait_until(mut predicate: impl FnMut() -> bool) {
        let began = Instant::now();
        while !predicate() {
            assert!(began.elapsed() < Duration::from_secs(15), "timed out");
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn start(layout: &Layout, maintenance_enabled: bool) -> Runtime {
        let app = Runtime::start(layout).unwrap();
        app.put_settings(
            &app.config().unwrap(),
            &NodeSettings {
                mcp_port: 0,
                maintenance_enabled,
                relays: Some(Default::default()),
                mesh_seeds: Default::default(),
            },
        )
        .unwrap();
        app
    }

    fn rules_root(app: &Runtime) -> CollectionHandle {
        let view = app.config().unwrap();
        let revision = view.workspace_ids().unwrap()[0];
        view.workspace(revision).unwrap().unwrap().routes
            [&faculties::schemas::rules::DEFAULT_SCOPE_ID]
    }

    #[test]
    fn workspace_rules_run_in_the_node_session_catch_up_after_restart_and_stop_promptly() {
        let (_dir, layout) = switched_fixture();
        // Maintenance off: routed rules are not evaluated.
        let mut app = start(&layout, false);
        app.create_workspace(&app.config().unwrap(), "Rules").unwrap();
        let handle = rules_root(&app);
        use triblespace::core::collection::KeyedCommitStoreExt;
        let signer = typed_signer(&layout);
        let mut external = faculties::storage::open_pile_strict_as_keyed(
            &layout.default_pile(), signer.public_key().get_handle(),
        ).unwrap();
        let root: Root = Collection::open(&external.snapshot().unwrap(), handle).unwrap();
        let (input, output) = (*genid(), *genid());
        let (revision, x, y) = (*genid(), *genid(), *genid());
        external
            .commit_keyed_fragment(
                root,
                &signer,
                program(revision, (x, input, y), None, (x, output, y)).into(),
            )
            .unwrap();
        let first = select(&[revision], &[]);
        let first_id = first.root().unwrap();
        external.commit_keyed_fragment(root, &signer, first).unwrap();
        let (x1, x2, y1) = (*genid(), *genid(), *genid());
        let mut fact = TribleSet::new();
        link(&mut fact, x1, input, y1);
        external.commit_keyed_fragment(root, &signer, fact.into()).unwrap();
        external.flush().unwrap();
        thread::sleep(Duration::from_secs(3));
        assert_eq!(
            (app.status().rule_roots, app.status().rule_publications),
            (0, 0)
        );
        assert!(!has(&mut external, root, x1, output, y1));
        app.finish().unwrap();

        // Maintenance on: new input concludes, through the ordinary session.
        let mut app = start(&layout, true);
        wait_for(&app, |s| s.rule_roots == 1 && s.rule_publications >= 1);
        assert!(has(&mut external, root, x1, output, y1));
        let status = app.status();
        assert!(status.rules_problem.is_none(), "{status:?}");
        // Quiet input: several session rounds publish nothing more.
        let published = status.rule_publications;
        thread::sleep(Duration::from_secs(3));
        assert_eq!(app.status().rule_publications, published);
        app.finish().unwrap();

        // Input arriving while stopped is evaluated by the next session.
        let mut fact = TribleSet::new();
        link(&mut fact, x2, input, y1);
        external.commit_keyed_fragment(root, &signer, fact.into()).unwrap();
        external.flush().unwrap();
        let mut app = start(&layout, true);
        wait_until(|| has(&mut external, root, x2, output, y1));
        wait_for(&app, |s| s.rule_publications >= 1);

        // A self-producing rule keeps publishing in bounded rounds, and the
        // owned evaluator settles with the session: finish joins promptly and
        // releases the data directory to the next owner.
        let (next, prev, chained) = (*genid(), *genid(), *genid());
        let (a, b, c) = (*genid(), *genid(), *genid());
        external
            .commit_keyed_fragment(
                root,
                &signer,
                program(chained, (a, next, b), Some((c, prev, b)), (b, next, c)).into(),
            )
            .unwrap();
        external
            .commit_keyed_fragment(root, &signer, select(&[revision, chained], &[first_id]))
            .unwrap();
        let mut seed = TribleSet::new();
        link(&mut seed, *genid(), next, *genid());
        external.commit_keyed_fragment(root, &signer, seed.into()).unwrap();
        external.flush().unwrap();
        let before = app.status().rule_publications;
        wait_for(&app, |s| s.rule_publications >= before + 3);
        assert!(app.status().rules_problem.is_none());
        let began = Instant::now();
        app.finish().unwrap();
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "{:?}",
            began.elapsed()
        );
        Runtime::start(&layout).unwrap().finish().unwrap();
        external.close().unwrap();
    }

    #[test]
    fn workspace_rules_run_on_shared_pile_worker_when_sync_and_maintenance_are_enabled() {
        use triblespace::core::collection::KeyedCommitStoreExt;
        use triblespace::core::repo::KeyedCommitRead;
        let (_dir, layout) = switched_fixture();
        let mut app = start(&layout, true);
        app.create_workspace(&app.config().unwrap(), "Sync Rules")
            .unwrap();
        let handle = rules_root(&app);
        let signer = typed_signer(&layout);
        let mut external = faculties::storage::open_pile_strict_as_keyed(
            &layout.default_pile(),
            signer.public_key().get_handle(),
        )
        .unwrap();
        let root: Root = Collection::open(&external.snapshot().unwrap(), handle).unwrap();
        let (input, output) = (*genid(), *genid());
        let (revision, x, y) = (*genid(), *genid(), *genid());
        external
            .commit_keyed_fragment(
                root,
                &signer,
                program(revision, (x, input, y), None, (x, output, y)).into(),
            )
            .unwrap();
        external
            .commit_keyed_fragment(root, &signer, select(&[revision], &[]))
            .unwrap();
        let (x1, y1) = (*genid(), *genid());
        let mut fact = TribleSet::new();
        link(&mut fact, x1, input, y1);
        external
            .commit_keyed_fragment(root, &signer, fact.into())
            .unwrap();
        external.flush().unwrap();

        wait_for(&app, |s| s.rule_roots == 1 && s.rule_publications >= 1);
        assert!(has(&mut external, root, x1, output, y1));
        let commits = external.snapshot().unwrap().keyed_commits(handle).unwrap();
        assert_eq!(commits.len(), 4, "three inputs and one conclusion");
        assert!(
            commits
                .iter()
                .all(|c| c.public_key() == signer.public_key().get_handle())
        );
        assert!(app.status().rules_problem.is_none(), "{:?}", app.status());
        app.finish().unwrap();
        external.close().unwrap();
    }
}
