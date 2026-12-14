//! A switched node on its typed key: its configuration is the keyed
//! successor, and its own writes are keyed.
use super::*;
use triblespace::core::collection::selection::{self, Selection};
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

fn settings(sync_enabled: bool, maintenance_enabled: bool) -> NodeSettings {
    NodeSettings {
        mcp_port: 0,
        sync_enabled,
        maintenance_enabled,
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
    node.put_settings(&view, &settings(false, false)).unwrap();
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
        app.put_settings(&app.config().unwrap(), &settings(false, true))
            .unwrap();
        wait_for(&app, |s| s.config_generation > first && s.node.maintenance_running);
        thread::sleep(Duration::from_millis(600));
        app.put_settings(&app.config().unwrap(), &settings(false, false))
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
