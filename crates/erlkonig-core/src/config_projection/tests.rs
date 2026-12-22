//! The cutover's config projection on scratch layouts with throwaway keys.
use super::*;
use crate::paths::Layout;
use crate::runtime::Runtime;
use crate::workspace::Workspace;
use ed25519_dalek::SigningKey;
use std::sync::Arc;
use std::time::{Duration, Instant};
use triblespace::core::collection::successor::keyed_private_handle;
use triblespace::core::signing::Signer;
use triblespace::core::signing_key_file::{self, LoadedKey};

const FILES: Id = faculties::schemas::files::DEFAULT_SCOPE_ID;
const MEMORY: Id = faculties::schemas::memory::DEFAULT_SCOPE_ID;
const MESSAGE: Id = faculties::schemas::message::DEFAULT_SCOPE_ID;
const COMPASS: Id = faculties::schemas::compass::DEFAULT_SCOPE_ID;

/// A legacy node with everything its configuration can hold, through the
/// finished switch (state 5) with throwaway keys.
struct Fixture {
    dir: tempfile::TempDir,
    layout: Layout,
    legacy: SigningKey,
    typed: Signer,
    /// A full bundle from `create_workspace`: every route selected, then
    /// its files route explicitly unselected.
    alpha: Workspace,
    /// Two routes, never selected: both Unset.
    beta: Workspace,
    health: CollectionHandle,
    telemetry: CollectionHandle,
    direct: CollectionHandle,
    /// Selected, routed nowhere.
    selected_only: CollectionHandle,
    /// Explicitly unselected, routed nowhere, with no successor.
    dropped: CollectionHandle,
}

impl Fixture {
    fn pile(&self) -> PathBuf {
        self.layout.default_pile()
    }

    fn key(&self) -> PathBuf {
        self.layout.default_key()
    }

    fn bytes(&self) -> Vec<u8> {
        std::fs::read(self.pile()).unwrap()
    }

    /// Change the legacy configuration as the retained key, as the old
    /// build would have before C2.
    fn legacy_node(&self) -> NodeStore {
        NodeStore::open(&self.pile(), self.legacy.clone()).unwrap()
    }

    fn files(&self) -> CollectionHandle {
        self.alpha.routes[&FILES]
    }

    /// Every legacy collection the configuration names, except `dropped`.
    fn named(&self) -> Vec<CollectionHandle> {
        let mut all: Vec<_> = self.alpha.routes.values().copied().collect();
        all.extend(self.beta.routes.values().copied());
        all.extend([self.health, self.telemetry, self.direct, self.selected_only]);
        all
    }

    fn successor(&self, legacy: CollectionHandle) -> CollectionHandle {
        let snapshot = read_only_snapshot_as(
            &self.pile(),
            faculties::storage::Host::Switched {
                place: self.legacy.verifying_key(),
                handle: self.typed.public_key().get_handle(),
            },
        )
        .unwrap();
        handle_of(
            &successor_descriptor(&snapshot, legacy, &[self.typed.public_key()], 1)
                .unwrap()
                .1,
        )
    }

    /// The manifest the coordinator would freeze for this node, minus
    /// `omit`: every successor private to H, minted here.
    fn manifest(&self, omit: &[CollectionHandle]) -> Manifest {
        let collections = self
            .named()
            .into_iter()
            .filter(|legacy| !omit.contains(legacy))
            .map(|legacy| ManifestCollection {
                legacy: hex_handle(legacy),
                successor: hex_handle(self.successor(legacy)),
                mint: Some(MintSpec {
                    roots: vec!["self".into()],
                    threshold: 1,
                }),
                adopt: true,
            })
            .collect();
        let mut selected: Vec<_> = self
            .alpha
            .routes
            .values()
            .copied()
            .filter(|root| *root != self.files())
            .collect();
        selected.push(self.selected_only);
        let unit = self.dir.path().join("erlkonig-owner.service");
        std::fs::write(
            &unit,
            format!(
                "[Service]\nExecStart=/usr/bin/erlkonig serve --data-dir /scratch \
                 --zooid-workspace {:X} --zooid-provider claude --zooid-workdir /scratch\n",
                self.alpha.id
            ),
        )
        .unwrap();
        let mini = self.dir.path().join("mini.json");
        std::fs::write(
            &mini,
            serde_json::to_vec(&serde_json::json!({
                "workspace": format!("{:x}", self.alpha.id),
                "model_collection": hex::encode(self.alpha.routes[&MEMORY].raw),
                "model_pile": "/scratch/model.pile",
            }))
            .unwrap(),
        )
        .unwrap();
        Manifest {
            host: Some("scratch".into()),
            legacy_public: hex::encode(self.legacy.verifying_key().to_bytes()),
            typed_handle: hex::encode(self.typed.public_key().get_handle().raw),
            collections,
            expected_selections: selected
                .into_iter()
                .filter(|legacy| !omit.contains(legacy))
                .map(|legacy| hex_handle(self.successor(legacy)))
                .collect(),
            consumers: vec![
                Consumer {
                    name: "owner unit".into(),
                    kind: "zooid-workspace".into(),
                    revision: format!("{:X}", self.alpha.id),
                    path: Some(unit),
                },
                Consumer {
                    name: "mini provision".into(),
                    kind: "local-mind".into(),
                    revision: format!("{:X}", self.alpha.id),
                    path: Some(mini),
                },
            ],
        }
    }

    fn project(&self, manifest: &Manifest, mint: bool, apply: bool) -> Result<(String, bool)> {
        project(
            &self.pile(),
            &self.key(),
            Some(self.legacy.verifying_key().to_bytes()),
            manifest,
            mint,
            apply,
        )
    }
}

fn scratch_settings() -> NodeSettings {
    NodeSettings {
        mcp_port: 0,
        maintenance_enabled: false,
        relays: Some(Default::default()),
        mesh_seeds: Default::default(),
    }
}

/// An unswitched legacy node, its configuration written by the old build.
fn unswitched() -> Fixture {
    use triblespace_net::telemetry::attrs::worker;
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().join("data"));
    std::fs::create_dir(&layout.dir).unwrap();
    let legacy = crate::init::prepare(&layout.bootstrap()).unwrap();
    let mut node = NodeStore::open(&layout.default_pile(), legacy.clone()).unwrap();
    let view = node.config().unwrap();
    node.put_settings(&view, &scratch_settings()).unwrap();
    let view = node.config().unwrap();
    let alpha = node.create_workspace(&view, "alpha").unwrap();
    let alpha = node.config().unwrap().workspace(alpha).unwrap().unwrap();
    selection::write_sync_selection(
        &mut node.pile,
        node.config,
        &legacy,
        alpha.routes[&FILES],
        false,
    )
    .unwrap();
    let writer = node.writer.clone();
    let mut private = |name: &str| {
        writer
            .private_collection(&mut node.pile, name)
            .unwrap()
            .handle()
    };
    let (beta_memory, beta_message) = (private("beta memory"), private("beta message"));
    let (health, telemetry, direct) = (private("health"), private("telemetry"), private("direct"));
    let (selected_only, dropped) = (private("selected only"), private("dropped"));
    let mut beta = Workspace::new("beta");
    beta.routes
        .extend([(MEMORY, beta_memory), (MESSAGE, beta_message)]);
    let mut routes = Fragment::empty();
    for (role, root) in &beta.routes {
        routes += entity! { config::anchor: *role, config::selects: *root };
    }
    let revision = entity! {
        metadata::tag: attrs::WORKSPACE, config::anchor: beta.anchor,
        attrs::enrolled: true, metadata::name: beta.label.clone(),
        attrs::workspace_route*: routes,
    };
    beta.id = revision.root().unwrap();
    let config = node.config;
    for fragment in [
        revision,
        entity! { config::anchor: attrs::SYNC_TELEMETRY, config::selects: telemetry, worker: "sky-sync" },
        entity! { config::anchor: COMPASS, config::selects: direct },
    ] {
        writer.commit(&mut node.pile, config, fragment).unwrap();
    }
    let view = node.config().unwrap();
    node.set_health_destination(&view, Some(health)).unwrap();
    selection::write_sync_selection(&mut node.pile, config, &legacy, selected_only, true).unwrap();
    selection::write_sync_selection(&mut node.pile, config, &legacy, dropped, false).unwrap();
    node.record_sync_addresses(&["127.0.0.1:4100".parse().unwrap()])
        .unwrap();
    node.pile.flush().unwrap();
    node.close().unwrap();
    Fixture {
        typed: Signer::ml_dsa_44_from_seed(&[0; 32]).unwrap(),
        dir,
        layout,
        legacy,
        alpha,
        beta,
        health,
        telemetry,
        direct,
        selected_only,
        dropped,
    }
}

/// [`unswitched`] through the finished switch.
fn fixture() -> Fixture {
    let mut fixture = unswitched();
    crate::node_keys::switched_fixture(&fixture.key());
    let LoadedKey::Typed(typed) = signing_key_file::load_any(&fixture.key()).unwrap() else {
        panic!("the switch leaves a typed self.key");
    };
    fixture.typed = typed;
    fixture
}

fn keyed_facts(fixture: &Fixture) -> (NodeStore, TribleSet) {
    let mut node = NodeStore::open_node(&fixture.pile(), &fixture.key()).unwrap();
    let facts = node
        .writer
        .config_facts(&node.pile.snapshot().unwrap())
        .unwrap();
    (node, facts)
}

fn legacy_facts(fixture: &Fixture) -> TribleSet {
    let snapshot =
        crate::node_store::read_only_snapshot(&fixture.pile(), fixture.legacy.verifying_key())
            .unwrap();
    selection::config_facts(&snapshot, fixture.legacy.verifying_key()).unwrap()
}

/// The full projection round-trips into the keyed configuration: selections
/// in all three states, two workspaces with their routes, the pinned
/// consumers, settings, both destinations and a direct route. A cold reopen
/// resolves the same workspaces through the successors, and the controller's
/// actual polls leave an enrolled Unset root Unset and an explicit
/// Unselected unselected.
#[test]
fn a_full_projection_round_trips_into_the_keyed_config() {
    let f = fixture();
    let manifest = f.manifest(&[]);
    let legacy_before = legacy_facts(&f);
    let (report, passed) = f.project(&manifest, true, true).unwrap();
    println!("{report}");
    assert!(passed, "{report}");
    assert!(
        report.contains("verified: a cold re-read plans nothing new"),
        "{report}"
    );
    let dropped = format!(
        "{} -> (no successor)  nothing (explicitly unselected, no successor: not carried)",
        hex_handle(f.dropped)
    );
    assert!(report.contains(&dropped), "{report}");
    assert_eq!(
        legacy_facts(&f),
        legacy_before,
        "the legacy configuration stays as it was"
    );

    let check = |f: &Fixture, before_runtime: bool| {
        let (mut node, facts) = keyed_facts(f);
        let view = node.config().unwrap();
        let s = |legacy| selection::sync_selection(&facts, f.successor(legacy));
        for root in f.alpha.routes.values().filter(|root| **root != f.files()) {
            assert_eq!(s(*root), Selection::Selected);
        }
        assert_eq!(
            s(f.files()),
            Selection::Unselected,
            "an explicit Unselected stays"
        );
        for root in f.beta.routes.values() {
            assert_eq!(
                s(*root),
                Selection::Unset,
                "an enrolled Unset root stays Unset"
            );
        }
        assert_eq!(s(f.selected_only), Selection::Selected);
        assert_eq!(s(f.health), Selection::Unset);
        for legacy in f.named() {
            assert_eq!(
                selection::sync_selection(&facts, legacy),
                Selection::Unset,
                "no legacy handle is selected"
            );
        }
        let history = crate::config_mcp::workspace_history(
            &view, faculties::config::handle(node.writer.place()),
        ).unwrap();
        for source in ["legacy_config", "active_config"] {
            let states = history[source].as_array().unwrap();
            let alpha = states.iter().find(|r| r["anchor"] == format!("{:X}", f.alpha.anchor)).unwrap();
            assert_eq!(alpha["head"], true);
            assert_eq!(alpha["revision"] == format!("{:X}", f.alpha.id), source == "legacy_config");
        }
        // Workspaces: same anchors and labels, successor routes, new revisions.
        let ids = view.workspace_ids().unwrap();
        assert_eq!(ids.len(), 2);
        let snapshot = node.pile.snapshot().unwrap();
        for legacy in [&f.alpha, &f.beta] {
            let projected = ids
                .iter()
                .map(|id| view.workspace(*id).unwrap().unwrap())
                .find(|w| w.anchor == legacy.anchor)
                .unwrap();
            assert_eq!(projected.label, legacy.label);
            assert_ne!(projected.id, legacy.id);
            let routes: BTreeMap<_, _> = legacy
                .routes
                .iter()
                .map(|(role, root)| (*role, f.successor(*root)))
                .collect();
            assert_eq!(projected.routes, routes);
            // A faculty resolving the exact revision sees the same routes.
            let resolved = faculties::workspace::resolve_in_config(
                &snapshot,
                node.config.handle(),
                projected.id,
            )
            .unwrap()
            .unwrap();
            assert_eq!(resolved.routes, routes);
            assert_eq!(resolved.label, legacy.label);
        }
        assert_eq!(view.settings().unwrap(), scratch_settings());
        assert_eq!(
            view.health_destination().unwrap(),
            Some(f.successor(f.health))
        );
        assert_eq!(
            view.sync_telemetry().unwrap(),
            Some(crate::sync_telemetry::Destination {
                root: f.successor(f.telemetry),
                worker: "sky-sync".into()
            })
        );
        assert_eq!(
            direct_routes(&facts).get(&COMPASS),
            Some(&BTreeSet::from([f.successor(f.direct)]))
        );
        let old = faculties::config::handle(f.legacy.verifying_key());
        assert!(exists!(
            pattern!(&facts, [{ _?e @ attrs::projected_from_config: old }])
        ));
        assert!(
            find!(e: Id, pattern!(&facts, [{ ?e @ selection::sync_endpoint: _?endpoint }]))
                .next()
                .is_none(),
            "legacy address registers are not carried"
        );
        if before_runtime {
            assert!(
                find!(e: Id, pattern!(&facts, [{ ?e @ selection::sync_address: _?address }]))
                    .next()
                    .is_none(),
                "address registers are not carried by projection"
            );
        }
        node.close().unwrap();
    };
    check(&f, true);

    // The controller's actual polls on two cold starts change none of it
    // (live sync only records its own bound keyed addresses).
    for _ in 0..2 {
        let mut app = Runtime::start_with_guard(&f.layout, Arc::new(|| Ok(()))).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while app.status().config_generation < 1 {
            assert!(Instant::now() < deadline, "the controller never polled");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(1200));
        app.finish().unwrap();
        check(&f, false);
    }
}

#[test]
fn the_dry_run_writes_nothing() {
    let f = fixture();
    let before = f.bytes();
    let (report, passed) = f.project(&f.manifest(&[]), true, false).unwrap();
    println!("{report}");
    assert!(passed, "{report}");
    assert!(report.contains("dry run: nothing was written"), "{report}");
    assert!(!report.contains("would write: 0 "), "{report}");
    assert_eq!(f.bytes(), before, "the dry run wrote nothing");
}

#[test]
fn a_second_apply_appends_nothing() {
    let f = fixture();
    let manifest = f.manifest(&[]);
    assert!(f.project(&manifest, true, true).unwrap().1);
    let after = f.bytes();
    let (report, passed) = f.project(&manifest, true, true).unwrap();
    assert!(passed, "{report}");
    assert!(
        report.contains("would write: 0 configuration states in 0 keyed commit; 0 descriptors"),
        "{report}"
    );
    assert_eq!(f.bytes(), after, "a second apply appended nothing");
}

/// Each stop condition stops before any write: the pile's bytes are equal.
#[test]
fn each_stop_condition_stops_before_any_write() {
    type Case = (&'static str, fn(&Fixture) -> (Manifest, bool), &'static str);
    fn with(f: &Fixture, change: impl FnOnce(&mut NodeStore)) {
        let mut node = f.legacy_node();
        change(&mut node);
        node.pile.flush().unwrap();
        node.close().unwrap();
    }
    let cases: [Case; 12] = [
        (
            "a conflicted selection",
            |f| {
                with(f, |node| {
                    let config = node.config;
                    node.writer.commit(&mut node.pile, config, entity! { &genid() @
                    selection::sync_collection: f.selected_only, selection::sync_selected: false,
                }).unwrap();
                });
                (f.manifest(&[]), true)
            },
            "is Conflicted",
        ),
        (
            "a selected collection without a successor",
            |f| (f.manifest(&[f.selected_only]), true),
            "is selected and has no successor",
        ),
        (
            "a routed Unset collection without a successor",
            |f| (f.manifest(&[f.beta.routes[&MESSAGE]]), true),
            "is routed as message in workspace \"beta\"",
        ),
        (
            "an unselected routed collection without a successor",
            |f| (f.manifest(&[f.files()]), true),
            "is routed as files",
        ),
        (
            "a pinned health destination without a successor",
            |f| (f.manifest(&[f.health]), true),
            "is the health destination and has no successor",
        ),
        (
            "a pinned direct route without a successor",
            |f| (f.manifest(&[f.direct]), true),
            "is selected by the direct route compass",
        ),
        (
            "a successor neither resident nor minted",
            |f| (f.manifest(&[]), false),
            "is not resident",
        ),
        (
            "a mint spec describing another successor",
            |f| {
                let mut manifest = f.manifest(&[]);
                let other = keyed_private_handle("another", &f.typed.public_key()).unwrap();
                let row = manifest
                    .collections
                    .iter_mut()
                    .find(|row| row.legacy == hex_handle(f.selected_only))
                    .unwrap();
                row.successor = hex_handle(other);
                manifest
                    .expected_selections
                    .retain(|s| *s != hex_handle(f.successor(f.selected_only)));
                manifest.expected_selections.push(hex_handle(other));
                (manifest, true)
            },
            "describes",
        ),
        (
            "an unexpectedly empty expected list",
            |f| {
                let mut manifest = f.manifest(&[]);
                manifest.expected_selections.clear();
                (manifest, true)
            },
            "differ from the manifest's expected list",
        ),
        (
            "a consumer pinning a revision that is not current",
            |f| {
                let mut manifest = f.manifest(&[]);
                manifest.consumers[0].revision = format!("{:X}", genid().id);
                (manifest, true)
            },
            "which is not a current workspace revision",
        ),
        (
            "a consumer file pinning an undeclared revision",
            |f| {
                let mut manifest = f.manifest(&[]);
                manifest.consumers[0].revision = format!("{:X}", f.beta.id);
                (manifest, true)
            },
            "does not pin",
        ),
        (
            "conflicting health destinations",
            |f| {
                with(f, |node| {
                    let config = node.config;
                    node.writer.commit(&mut node.pile, config, entity! {
                    config::anchor: attrs::HEALTH_REPORTING, config::selects: f.telemetry,
                }).unwrap();
                });
                (f.manifest(&[]), true)
            },
            "conflicting node health destinations",
        ),
    ];
    for (name, case, expected) in cases {
        let f = fixture();
        let (manifest, mint) = case(&f);
        let before = f.bytes();
        let (report, passed) = f.project(&manifest, mint, true).unwrap();
        assert!(!passed, "{name}: {report}");
        assert!(
            report.contains(expected),
            "{name}: expected {expected:?} in\n{report}"
        );
        assert!(report.contains("nothing was written"), "{name}: {report}");
        assert_eq!(
            f.bytes(),
            before,
            "{name}: the pile is byte for byte unchanged"
        );
    }

    // A legacy configuration that is not there at all.
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().join("data"));
    std::fs::create_dir(&layout.dir).unwrap();
    let legacy = crate::init::prepare(&layout.bootstrap()).unwrap();
    crate::node_keys::switched_fixture(&layout.default_key());
    let LoadedKey::Typed(typed) = signing_key_file::load_any(&layout.default_key()).unwrap() else {
        panic!("typed");
    };
    let manifest = Manifest {
        host: None,
        legacy_public: hex::encode(legacy.verifying_key().to_bytes()),
        typed_handle: hex::encode(typed.public_key().get_handle().raw),
        collections: Vec::new(),
        expected_selections: Vec::new(),
        consumers: Vec::new(),
    };
    let before = std::fs::read(layout.default_pile()).unwrap();
    let (report, passed) = project(
        &layout.default_pile(),
        &layout.default_key(),
        None,
        &manifest,
        true,
        true,
    )
    .unwrap();
    assert!(!passed && report.contains("unexpectedly empty"), "{report}");
    assert_eq!(std::fs::read(layout.default_pile()).unwrap(), before);
}

/// An unswitched layout, both interrupted states, and a manifest naming
/// another identity are refused before anything is read or written.
#[test]
fn an_unswitched_or_interrupted_key_layout_is_refused() {
    use triblespace::core::signing::SCHEME_ML_DSA_44;
    use triblespace::core::signing_key_file::switch::{NEXT_NAME, RETIRED_NAME};
    let f = unswitched();
    let manifest = f.manifest(&[]);
    let before = f.bytes();
    let refused = format!("{:#}", f.project(&manifest, true, true).unwrap_err());
    assert!(refused.contains("unswitched legacy key"), "{refused}");
    // State 1: the new key prepared beside the old one.
    let next = f.key().with_file_name(NEXT_NAME);
    signing_key_file::init_typed(&next, SCHEME_ML_DSA_44).unwrap();
    let refused = format!("{:#}", f.project(&manifest, true, true).unwrap_err());
    assert!(refused.contains("unfinished"), "{refused}");
    // State 3: the old key moved aside, the new one not yet in place.
    std::fs::rename(f.key(), f.key().with_file_name(RETIRED_NAME)).unwrap();
    let refused = format!("{:#}", f.project(&manifest, true, true).unwrap_err());
    assert!(refused.contains("unfinished"), "{refused}");
    assert_eq!(f.bytes(), before);

    // A finished switch whose manifest names another typed key.
    let f = fixture();
    let mut manifest = f.manifest(&[]);
    manifest.typed_handle = hex::encode([7; 32]);
    let before = f.bytes();
    let refused = format!("{:#}", f.project(&manifest, true, true).unwrap_err());
    assert!(refused.contains("the manifest names H"), "{refused}");
    assert_eq!(f.bytes(), before);
}

/// The minted successor of a plain private legacy descriptor, with this
/// node's key as its only root, is exactly the keyed private descriptor.
#[test]
fn a_minted_successor_of_a_private_descriptor_is_the_keyed_private_descriptor() {
    let f = fixture();
    assert_eq!(
        f.successor(f.selected_only),
        keyed_private_handle("selected only", &f.typed.public_key()).unwrap()
    );
    // A bundle collection keeps its name, bundle tag and role.
    let snapshot =
        crate::node_store::read_only_snapshot(&f.pile(), f.legacy.verifying_key()).unwrap();
    let (name, minted) =
        successor_descriptor(&snapshot, f.files(), &[f.typed.public_key()], 1).unwrap();
    assert_eq!(name, "alpha · files");
    let facts = minted.facts();
    assert!(exists!(
        pattern!(facts, [{ _?d @ metadata::tag: f.alpha.anchor, attrs::collection_role: FILES }])
    ));
    assert_eq!(
        ml_dsa_44_quorum_roots(facts),
        BTreeSet::from([f.typed.public_key().get_handle()])
    );
}

/// The minted successors admit the adoption the report prints: the exact
/// printed `trible pile collection adopt`, dry run then `--apply`, carries
/// legacy content into its minted successor as H's keyed claims, readable
/// through the successor on the switched node.
#[test]
fn the_printed_adoption_carries_legacy_content_into_a_minted_successor() {
    use clap::Parser;
    use trible::cli::pile::collection::{Command, run};
    let f = fixture();
    let mut node = f.legacy_node();
    let collection = node
        .writer
        .private_collection(&mut node.pile, "selected only")
        .unwrap();
    assert_eq!(collection.handle(), f.selected_only);
    node.writer
        .commit(
            &mut node.pile,
            collection,
            entity! { metadata::name: "carried by adoption" },
        )
        .unwrap();
    node.pile.flush().unwrap();
    node.close().unwrap();
    let (report, passed) = f.project(&f.manifest(&[]), true, true).unwrap();
    assert!(passed, "{report}");
    let successor = f.successor(f.selected_only);
    let into = format!("--into {}", hex_handle(successor));
    let line = report
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("trible pile collection adopt") && line.contains(&into))
        .unwrap();
    let words: Vec<&str> = line.split_whitespace().collect();
    for apply in [false, true] {
        let mut argv = vec!["trible-pile-collection"];
        argv.extend(&words[3..]);
        if apply {
            argv.push("--apply");
        }
        run(Command::try_parse_from(argv).unwrap()).unwrap();
    }
    let mut node = NodeStore::open_node(&f.pile(), &f.key()).unwrap();
    let snapshot = node.pile.snapshot().unwrap();
    let carried: TribleSet = {
        use triblespace::core::collection::CollectionSnapshotExt;
        let collection =
            Collection::<blobencodings::SimpleArchive>::open(&snapshot, successor).unwrap();
        snapshot.collection(collection).unwrap().view().unwrap()
    };
    let names: Vec<String> =
        find!(name: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
        pattern!(&carried, [{ _?e @ metadata::name: ?name }]))
        .map(|name| snapshot.get::<View<str>, _>(name).unwrap().to_string())
        .collect();
    assert_eq!(names, ["carried by adoption"]);
    node.close().unwrap();
}

/// The CLI entry on an app data directory: the dry run, the apply and a
/// second apply; refused while an owner holds the data directory.
#[test]
fn the_cli_runs_on_an_app_data_dir_and_refuses_while_an_owner_holds_it() {
    let f = fixture();
    let app = f.dir.path().join("app");
    std::fs::create_dir(&app).unwrap();
    std::fs::write(
        app.join("node.json"),
        serde_json::to_vec(&crate::config::NodeLocator {
            pile: f.pile(),
            key: f.key(),
            expected_signer: hex::encode(f.legacy.verifying_key().to_bytes()),
        })
        .unwrap(),
    )
    .unwrap();
    let manifest = f.dir.path().join("manifest.json");
    std::fs::write(
        &manifest,
        serde_json::to_vec_pretty(&f.manifest(&[])).unwrap(),
    )
    .unwrap();
    let args = |extra: &[&str]| {
        let mut args: Vec<OsString> = ["project-config", "--data-dir"]
            .into_iter()
            .map(OsString::from)
            .collect();
        args.push(app.clone().into());
        args.push("--manifest".into());
        args.push(manifest.clone().into());
        args.extend(extra.iter().map(OsString::from));
        args
    };
    let before = f.bytes();
    assert!(command(&args(&["--mint"])).unwrap());
    assert_eq!(f.bytes(), before);
    assert!(
        !app.join("node.lock").exists(),
        "the dry run creates no lock file"
    );
    let owner = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(app.join("node.lock"))
        .unwrap();
    owner.try_lock().unwrap();
    let refused = format!("{:#}", command(&args(&["--mint", "--apply"])).unwrap_err());
    assert!(refused.contains("owner holds"), "{refused}");
    assert_eq!(f.bytes(), before);
    drop(owner);
    assert!(command(&args(&["--mint", "--apply"])).unwrap());
    let after = f.bytes();
    assert_ne!(after, before);
    assert!(command(&args(&["--apply", "--mint"])).unwrap());
    assert_eq!(f.bytes(), after);
    assert!(command(&args(&["--bogus"])).is_err());
}

/// Write selections into the switched node's keyed configuration, as the
/// keyed writer would: each a separate head, so two for one root conflict.
fn keyed_selections(f: &Fixture, rows: &[(CollectionHandle, bool)]) {
    let mut node = NodeStore::open_node(&f.pile(), &f.key()).unwrap();
    let config = node.config;
    for (root, selected) in rows {
        node.writer
            .commit(
                &mut node.pile,
                config,
                entity! { &genid() @
                    selection::sync_collection: *root,
                    selection::sync_selected: *selected,
                },
            )
            .unwrap();
    }
    node.pile.flush().unwrap();
    node.close().unwrap();
}

/// A Selected root in the keyed configuration that the manifest neither maps
/// nor expects stops the projection, before the first apply and on a cold
/// rerun after a good one, and nothing is written either time.
#[test]
fn an_extra_keyed_selection_stops_before_and_after_apply() {
    let extra = |f: &Fixture| keyed_private_handle("extra", &f.typed.public_key()).unwrap();
    let f = fixture();
    let extra_root = extra(&f);
    keyed_selections(&f, &[(extra_root, true)]);
    let before = f.bytes();
    let (report, passed) = f.project(&f.manifest(&[]), true, true).unwrap();
    assert!(!passed, "{report}");
    assert!(report.contains(&hex_handle(extra_root)), "{report}");
    assert_eq!(f.bytes(), before, "a stop writes nothing");

    let f = fixture();
    let extra_root = extra(&f);
    let manifest = f.manifest(&[]);
    let (report, passed) = f.project(&manifest, true, true).unwrap();
    assert!(passed, "{report}");
    keyed_selections(&f, &[(extra_root, true)]);
    let before = f.bytes();
    let (report, passed) = f.project(&manifest, true, true).unwrap();
    assert!(!passed, "a cold rerun reports exact success: {report}");
    assert!(report.contains(&hex_handle(extra_root)), "{report}");
    assert_eq!(f.bytes(), before, "a stop writes nothing");
}

/// An enrolled Unset legacy root projects to an Unset successor: a keyed
/// successor already Unselected, or Conflicted, stops the projection.
#[test]
fn an_unset_root_whose_keyed_successor_is_already_set_or_conflicted_stops() {
    let f = fixture();
    let memory = f.successor(f.beta.routes[&MEMORY]);
    keyed_selections(&f, &[(memory, false)]);
    let before = f.bytes();
    let (report, passed) = f.project(&f.manifest(&[]), true, true).unwrap();
    assert!(!passed, "{report}");
    assert!(report.contains(&hex_handle(memory)), "{report}");
    assert_eq!(f.bytes(), before, "a stop writes nothing");

    let f = fixture();
    let message = f.successor(f.beta.routes[&MESSAGE]);
    keyed_selections(&f, &[(message, true), (message, false)]);
    let before = f.bytes();
    let (report, passed) = f.project(&f.manifest(&[]), true, true).unwrap();
    assert!(!passed, "{report}");
    assert!(report.contains(&hex_handle(message)), "{report}");
    assert_eq!(f.bytes(), before, "a stop writes nothing");
}

/// --mint checks every supplied spec against the manifest's successor, also
/// when that successor is already resident: a spec whose roots changed after
/// a good apply stops, and nothing is written.
#[test]
fn a_mint_spec_is_checked_against_a_resident_successor() {
    let f = fixture();
    let manifest = f.manifest(&[]);
    assert!(f.project(&manifest, true, true).unwrap().1);
    let other = Signer::ml_dsa_44_from_seed(&[7; 32]).unwrap().public_key();
    let mut changed = manifest.clone();
    let row = changed
        .collections
        .iter_mut()
        .find(|row| row.legacy == hex_handle(f.selected_only))
        .unwrap();
    row.mint = Some(MintSpec {
        roots: vec!["self".into(), hex::encode(&other.bytes[..])],
        threshold: 1,
    });
    let before = f.bytes();
    let (report, passed) = f.project(&changed, true, true).unwrap();
    assert!(!passed, "a changed spec was reported present: {report}");
    assert!(report.contains("describes"), "{report}");
    assert_eq!(f.bytes(), before, "a stop writes nothing");
}

/// Commit one fragment into the switched node's keyed configuration.
fn keyed_commit(f: &Fixture, fragment: Fragment) {
    let mut node = NodeStore::open_node(&f.pile(), &f.key()).unwrap();
    let config = node.config;
    node.writer
        .commit(&mut node.pile, config, fragment)
        .unwrap();
    node.pile.flush().unwrap();
    node.close().unwrap();
}

/// The projected revision of `legacy`'s workspace, after a good projection.
fn projected_revision(f: &Fixture, legacy: &Workspace) -> Id {
    let (mut node, _) = keyed_facts(f);
    let view = node.config().unwrap();
    let id = view
        .workspace_ids()
        .unwrap()
        .into_iter()
        .find(|id| view.workspace(*id).unwrap().unwrap().anchor == legacy.anchor)
        .unwrap();
    node.close().unwrap();
    id
}

/// Workspace "present" is exact resolution, not membership. After a good
/// projection, each of these on the keyed side stops a rerun before any
/// write: the projected workspace withdrawn, a concurrent head for the same
/// anchor, and another route added under the projected revision's id.
#[test]
fn a_keyed_workspace_that_does_not_resolve_to_the_projection_stops() {
    type Change = fn(&Fixture, Id);
    let changes: [(&str, Change); 3] = [
        ("withdrawn", |f, _| {
            let mut node = NodeStore::open_node(&f.pile(), &f.key()).unwrap();
            let view = node.config().unwrap();
            node.remove_workspace(&view, f.alpha.anchor).unwrap();
            node.close().unwrap();
        }),
        ("a concurrent head", |f, _| {
            keyed_commit(
                f,
                entity! {
                    metadata::tag: attrs::WORKSPACE, config::anchor: f.alpha.anchor,
                    attrs::enrolled: true, metadata::name: "alpha elsewhere",
                },
            )
        }),
        ("a changed route under the same id", |f, new| {
            let extra = keyed_private_handle("extra route", &f.typed.public_key()).unwrap();
            let route = entity! { config::anchor: COMPASS, config::selects: extra };
            let route_id = route.root().unwrap();
            keyed_commit(
                f,
                route + entity! { ExclusiveId::force_ref(&new) @ attrs::workspace_route: route_id },
            )
        }),
    ];
    for (what, change) in changes {
        let f = fixture();
        let manifest = f.manifest(&[]);
        let (report, passed) = f.project(&manifest, true, true).unwrap();
        assert!(passed, "{what}: {report}");
        let new = projected_revision(&f, &f.alpha);
        change(&f, new);
        let before = f.bytes();
        let (report, passed) = f.project(&manifest, true, false).unwrap();
        assert!(!passed, "{what}: a rerun reports success: {report}");
        assert!(report.contains("alpha"), "{what}: {report}");
        let (report, passed) = f.project(&manifest, true, true).unwrap();
        assert!(!passed, "{what}: {report}");
        assert_eq!(f.bytes(), before, "{what}: a stop writes nothing");
    }
}

/// A consumer already updated to the projected revision passes a rerun
/// whose manifest names that revision, and a comment naming the old one is
/// not a pin.
#[test]
fn a_consumer_already_on_the_projected_revision_passes_a_rerun() {
    let f = fixture();
    let mut manifest = f.manifest(&[]);
    assert!(f.project(&manifest, true, true).unwrap().1);
    let new = projected_revision(&f, &f.alpha);
    let unit = f.dir.path().join("erlkonig-owner.service");
    std::fs::write(
        &unit,
        format!(
            "[Service]\n# before the cutover: --zooid-workspace {:X}\n\
             ExecStart=/usr/bin/erlkonig serve --data-dir /scratch \
             --zooid-workspace {new:X} --zooid-provider claude --zooid-workdir /scratch\n",
            f.alpha.id
        ),
    )
    .unwrap();
    let mini = f.dir.path().join("mini.json");
    let mut provision: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&mini).unwrap()).unwrap();
    provision["workspace"] = serde_json::json!(format!("{new:x}"));
    std::fs::write(&mini, serde_json::to_vec(&provision).unwrap()).unwrap();
    for consumer in &mut manifest.consumers {
        consumer.revision = format!("{new:X}");
    }
    let before = f.bytes();
    let (report, passed) = f.project(&manifest, true, true).unwrap();
    assert!(passed, "{report}");
    assert!(
        report.contains("already pins the projected revision"),
        "{report}"
    );
    assert_eq!(f.bytes(), before, "the rerun writes nothing");
}

/// Consumer pins are real arguments and assignments: an exact
/// `--zooid-workspace ID` pair in a unit's ExecStart (or a script's command
/// line), an exact `FACULTIES_WORKSPACE=ID` assignment, the whole token a
/// 32-hex revision. Descriptions, `#` and `;` comments, other variable names,
/// `--zooid-workspace=ID` (the CLI takes no such form), invalid values and
/// quoting are not pins or are refused. A unit is read as systemd reads it:
/// `[Service]` sections only, across drop-ins, with `ExecStart=` and
/// `Environment=` resets, and exactly one effective command. Scripts are not
/// a supported consumer. Cases from Astra's reviews (04e59ab3, d8811c76).
#[test]
fn consumer_pins_are_exact_arguments_and_assignments() {
    let id = "123456789012345678901234567890AB";
    let revision = Id::from_hex(id).unwrap();
    let known = BTreeSet::from([revision]);
    let dir = tempfile::tempdir().unwrap();
    let check = |kind: &str, text: &str| {
        let path = dir.path().join("consumer");
        std::fs::write(&path, text.replace("ID", id)).unwrap();
        consumer_file(
            &path,
            kind,
            revision,
            &known,
            &BTreeMap::new(),
            &BTreeSet::new(),
        )
    };
    let unit = |line: &str| format!("[Service]\n{line}\n");
    let zw = "zooid-workspace";
    let fw = "faculties-workspace";
    let old = "ABCDEF0123456789ABCDEF0123456789";
    // As `systemctl cat` prints a unit and its drop-ins: an override that
    // resets ExecStart and starts the remapped command.
    let cat = format!(
        "# /etc/systemd/user/erlkonig.service\n[Unit]\nDescription=Erlkonig\n\n\
         [Service]\nExecStart=/bin/erlkonig serve --zooid-workspace {old}\n\n\
         # /etc/systemd/user/erlkonig.service.d/90-release.conf\n[Service]\nExecStart=\n\
         ExecStart=/bin/erlkonig serve --zooid-workspace ID --zooid-provider claude\n"
    );
    for (kind, text) in [
        (
            zw,
            unit("ExecStart=/bin/erlkonig serve --zooid-workspace ID --zooid-provider claude"),
        ),
        (zw, cat.clone()),
        (fw, unit("Environment=FACULTIES_WORKSPACE=ID")),
        (
            fw,
            unit(&format!(
                "Environment=FACULTIES_WORKSPACE={old}\nEnvironment=\nEnvironment=FACULTIES_WORKSPACE=ID"
            )),
        ),
        (
            fw,
            unit(&format!(
                "Environment=FACULTIES_WORKSPACE={old}\nEnvironment=FACULTIES_WORKSPACE=ID"
            )),
        ),
        (
            fw,
            "# the cutover's workspace\nFACULTIES_WORKSPACE=ID\n".into(),
        ),
    ] {
        assert!(
            check(kind, &text).is_ok(),
            "{kind}: {text:?}: {:?}",
            check(kind, &text)
        );
    }
    for (kind, text) in [
        (zw, unit("ExecStart=/bin/erlkonig serve --zooid-workspace=ID")),
        (zw, unit("ExecStart=/bin/erlkonig serve --zooid-workspace ID-invalid")),
        (zw, "[Unit]\nDescription=was --zooid-workspace ID\n[Service]\nExecStart=/bin/erlkonig serve\n".into()),
        (zw, unit("; --zooid-workspace ID\nExecStart=/bin/erlkonig serve")),
        (zw, unit("# --zooid-workspace ID\nExecStart=/bin/erlkonig serve")),
        (zw, unit("ExecStart=/bin/sh -c \"/bin/erlkonig serve --zooid-workspace ID\"")),
        // Astra's d8811c76: resets, sections, duplicates and scripts.
        (zw, unit("ExecStart=/bin/erlkonig serve --zooid-workspace ID\nExecStart=\nExecStart=/bin/erlkonig serve")),
        (zw, "[Unit]\nExecStart=/bin/erlkonig serve --zooid-workspace ID\n".into()),
        (zw, unit("ExecStart=/bin/erlkonig serve --zooid-workspace ID\nExecStart=/bin/erlkonig serve --zooid-workspace ID")),
        (zw, "#!/bin/sh\nexec /bin/erlkonig serve --zooid-workspace ID\n".into()),
        // Astra's 63bf3650: the CLI rejects a repeated option, even with the same value.
        (
            zw,
            unit("ExecStart=/bin/erlkonig serve --zooid-workspace ID --zooid-workspace ID"),
        ),
        (zw, "#!/bin/sh\nexec /bin/erlkonig serve # --zooid-workspace ID\n".into()),
        (fw, unit("Environment=FACULTIES_WORKSPACE=ID\nEnvironment=")),
        (fw, "[Install]\nEnvironment=FACULTIES_WORKSPACE=ID\n".into()),
        (fw, "echo FACULTIES_WORKSPACE=ID\n".into()),
        (fw, "export FACULTIES_WORKSPACE=ID\n".into()),
        (fw, "FACULTIES_WORKSPACE=ID exec /bin/faculties\n".into()),
        (fw, unit("Environment=OLD_FACULTIES_WORKSPACE=ID")),
        (fw, unit("Environment=FACULTIES_WORKSPACE=ID-invalid")),
        (fw, unit("Environment=\"FACULTIES_WORKSPACE=ID\"")),
        (fw, "# FACULTIES_WORKSPACE=ID\n".into()),
    ] {
        assert!(check(kind, &text).is_err(), "{kind}: {text:?} was taken as a pin");
    }
}

/// A direct role register on the keyed side with a second head selecting
/// another root diverges, even though one head selects the successor: the
/// dry run and the apply both stop and write nothing (Astra, aad0b214).
#[test]
fn a_keyed_direct_register_with_another_head_stops() {
    let f = fixture();
    let manifest = f.manifest(&[]);
    assert!(f.project(&manifest, true, true).unwrap().1);
    keyed_commit(
        &f,
        entity! { config::anchor: COMPASS, config::selects: f.successor(f.health) },
    );
    let before = f.bytes();
    for apply in [false, true] {
        let (report, passed) = f.project(&manifest, true, apply).unwrap();
        assert!(!passed, "apply {apply}: {report}");
        assert!(
            report.contains("direct route compass"),
            "apply {apply}: {report}"
        );
        assert_eq!(f.bytes(), before, "apply {apply}: a stop writes nothing");
    }
}

#[test]
fn verify_cutover_maintenance_off_requires_explicit_false_read_only() {
    let f = fixture();
    let writer = NodeWriter::load(&f.key()).unwrap();

    let before = f.bytes();
    let err = verify_cutover_maintenance_off(&f.pile(), &writer).unwrap_err();
    assert!(format!("{err:#}").contains("not resident"), "{err:#}");
    assert_eq!(f.bytes(), before);

    {
        let node = NodeStore::open_node(&f.pile(), &f.key()).unwrap();
        node.close().unwrap();
    }
    let before = f.bytes();
    let err = verify_cutover_maintenance_off(&f.pile(), &writer).unwrap_err();
    assert!(
        format!("{err:#}").contains("no explicit node settings"),
        "{err:#}"
    );
    assert_eq!(f.bytes(), before);

    {
        let mut node = NodeStore::open_node(&f.pile(), &f.key()).unwrap();
        let view = node.config().unwrap();
        node.put_settings(
            &view,
            &NodeSettings {
                mcp_port: 0,
                maintenance_enabled: true,
                relays: Some(Default::default()),
                mesh_seeds: Default::default(),
            },
        )
        .unwrap();
        node.close().unwrap();
    }
    let before = f.bytes();
    let err = verify_cutover_maintenance_off(&f.pile(), &writer).unwrap_err();
    assert!(
        format!("{err:#}").contains("maintenance_enabled=false"),
        "{err:#}"
    );
    assert_eq!(f.bytes(), before);

    {
        let mut node = NodeStore::open_node(&f.pile(), &f.key()).unwrap();
        let view = node.config().unwrap();
        node.put_settings(&view, &scratch_settings()).unwrap();
        node.close().unwrap();
    }
    verify_cutover_maintenance_off(&f.pile(), &writer).unwrap();
}

#[test]
fn adopting_config_first_keeps_the_workspace_dag_and_both_sync_selections() {
    use clap::Parser;
    use trible::cli::pile::collection::{Command, run};

    use triblespace::core::collection::CollectionSnapshotExt;
    let f = fixture();
    let original = f.alpha.routes[&MESSAGE];
    let mut legacy = f.legacy_node();
    let snapshot = legacy.pile.snapshot().unwrap();
    let old_messages = Collection::open(&snapshot, original).unwrap();
    legacy.writer.commit(&mut legacy.pile, old_messages, entity! { metadata::name: "before" }).unwrap();
    legacy.close().unwrap();
    drop(snapshot);
    let (node, _) = keyed_facts(&f);
    let old = faculties::config::handle(node.writer.place());
    let target = node.config.handle();
    node.close().unwrap();
    let adopt = |old, target| {
        run(Command::try_parse_from([
            "trible-pile-collection", "adopt", f.pile().to_str().unwrap(),
            "--from", &hex_handle(old), "--into", &hex_handle(target),
            "--key", f.key().to_str().unwrap(), "--apply",
        ]).unwrap()).unwrap();
    };
    adopt(old, target);
    let adopted = f.bytes();
    adopt(old, target);
    assert_eq!(f.bytes(), adopted);

    let (mut node, _) = keyed_facts(&f);
    let view = node.config().unwrap();
    let mut alpha = view.workspace(f.alpha.id).unwrap().unwrap();
    assert_eq!(alpha.routes, f.alpha.routes);
    assert_eq!(view.settings().unwrap(), scratch_settings());
    assert_eq!(view.health_destination().unwrap(), Some(f.health));
    let picker = crate::workspace::Discovery::from_snapshot(
        view.observed.snapshot().clone(), node.writer.id(),
    );
    let old_choice = picker.select(MESSAGE, original).unwrap();
    assert!(old_choice.read && !old_choice.write);
    let replacement = node.writer.private_collection(&mut node.pile, &old_choice.name).unwrap();
    let snapshot = node.pile.snapshot().unwrap();
    assert!(!node.writer.writes(&snapshot, Collection::open(&snapshot, original).unwrap()).unwrap());
    assert!(node.writer.writes(&snapshot, replacement).unwrap());
    let replacement = replacement.handle();
    alpha.routes.insert(MESSAGE, replacement);
    let picker = crate::workspace::Discovery::from_snapshot(snapshot.clone(), node.writer.id());
    for (&role, &root) in &alpha.routes {
        picker.select(role, root).unwrap();
    }
    let revision = node.put_workspace(&view, &alpha).unwrap();
    let messages = Collection::open(&snapshot, replacement).unwrap();
    node.writer.commit(&mut node.pile, messages, entity! { metadata::name: "after" }).unwrap();
    node.close().unwrap();

    adopt(original, replacement);
    // Simulate an old peer's late edit becoming visible after the first pass.
    let mut legacy = f.legacy_node();
    legacy.writer.commit(&mut legacy.pile, old_messages, entity! { metadata::name: "late" }).unwrap();
    legacy.close().unwrap();
    adopt(original, replacement);
    let caught_up = f.bytes();
    adopt(original, replacement);
    assert_eq!(f.bytes(), caught_up);

    let (mut node, facts) = keyed_facts(&f);
    let reopened = node.pile.snapshot().unwrap();
    let data: TribleSet = reopened.collection(messages).unwrap().view().unwrap();
    let names = find!(name: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
        pattern!(&data, [{ _?entry @ metadata::name: ?name }]))
        .map(|name| reopened.get::<View<str>, _>(name).unwrap().to_string())
        .collect::<BTreeSet<_>>();
    assert_eq!(names, BTreeSet::from(["before", "after", "late"].map(str::to_owned)));
    let view = node.config().unwrap();
    assert_eq!(selection::sync_selection(&facts, original), Selection::Selected);
    assert_eq!(selection::sync_selection(&facts, replacement), Selection::Selected);
    assert!(view.workspace(f.alpha.id).unwrap().is_none());
    assert_eq!(view.workspace(revision).unwrap().unwrap().routes, alpha.routes);
    let history = crate::config_mcp::workspace_history(&view, old).unwrap();
    let states = history["active_config"].as_array().unwrap();
    let prior = states.iter().find(|r| r["revision"] == format!("{:X}", f.alpha.id)).unwrap();
    let next = states.iter().find(|r| r["revision"] == format!("{revision:X}")).unwrap();
    assert_eq!(prior["head"], false);
    assert_eq!(next["head"], true);
    assert_eq!(next["supersedes"], serde_json::json!([prior["revision"]]));
    for (state, root) in [(prior, original), (next, replacement)] {
        let role = state["roles"].as_array().unwrap().iter()
            .find(|r| r["role_id"] == format!("{MESSAGE:X}")).unwrap();
        assert_eq!(role["root"], format!("blake3:{}", hex::encode(root.raw)));
    }
    node.close().unwrap();
}
