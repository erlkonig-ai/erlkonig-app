use super::*;
use ed25519_dalek::SigningKey;
use crate::node_metrics::{Sample, now_tai_ns};
use std::path::PathBuf;
use std::time::Duration;
use triblespace::core::collection::{CollectionRecord, CollectionStore};
use triblespace::core::repo::BlobStorePut;
use triblespace_net::{dashboard::CountMetric, telemetry::Metric};

/// The v5 `peer` annotation (an Ed25519 transport key) as existing node
/// piles hold it; /38 replaced it with a typed-handle attribute.
mod v5 {
    use triblespace::prelude::*;
    attributes! {
        "898F9988C3C1628C3289C1D37174FF9B" as peer: inlineencodings::ED25519PublicKey;
    }
}

fn scratch() -> (tempfile::TempDir, PathBuf, SigningKey, NodeStore) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("node.pile");
    std::fs::File::create(&path).unwrap();
    let signer = SigningKey::from_bytes(&[39; 32]);
    let node = NodeStore::open(&path, signer.clone()).unwrap();
    (dir, path, signer, node)
}

fn legacy_bundle(node: &mut NodeStore, roots: &[(Id, CollectionHandle)]) -> Workspace {
    let mut workspace = Workspace::new("legacy bundle");
    workspace.routes.extend(roots.iter().copied());
    let mut routes = Fragment::empty();
    for (role, root) in roots {
        routes += entity! { config::anchor: *role, config::selects: *root };
    }
    let fragment = entity! {
        metadata::tag: attrs::WORKSPACE, config::anchor: workspace.anchor,
        attrs::enrolled: true, metadata::name: workspace.label.clone(),
        attrs::workspace_route*: routes,
    };
    workspace.id = fragment.root().unwrap();
    node.pile.commit(node.config, &node.writer.compat_signer().unwrap(), fragment).unwrap();
    node.pile.flush().unwrap();
    workspace
}

#[test]
fn old_peer_annotations_are_inert_and_new_settings_do_not_emit_them() {
    let (_dir, path, signer, mut node) = scratch();
    for peer in [SigningKey::from_bytes(&[40; 32]), SigningKey::from_bytes(&[41; 32])] {
        node.pile.commit(node.config, &signer, entity! {
            config::anchor: attrs::NODE_SETTINGS, attrs::mcp_port: 41773_u16,
            attrs::maintenance_enabled: true,
            v5::peer: peer.verifying_key(),
        }).unwrap();
    }
    node.pile.flush().unwrap();
    let before = std::fs::read(&path).unwrap();
    let view = node.config().unwrap();
    assert_eq!(view.settings().unwrap(), NodeSettings::default());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let revision = node.put_settings(&view, &NodeSettings::default()).unwrap();
    let facts = node.config().unwrap().facts().unwrap();
    assert!(!exists!(pattern!(&facts, [{ revision @ v5::peer: _?peer }])));
    assert!(exists!(pattern!(&facts, [{ _?old @ v5::peer: _?peer }])));
    node.close().unwrap();
}

#[test]
fn legacy_sync_bootstrap_selects_only_current_bundles_and_restarts_without_growth() {
    use triblespace::core::collection::{grant_collection_read, selection};
    let (_dir, path, signer, mut node) = scratch();
    assert_eq!(node.config.handle(), selection::config_handle(signer.verifying_key()));
    let empty = std::fs::read(&path).unwrap();
    assert_eq!(node.initialize_workspace_sync().unwrap(), 0);
    assert_eq!(std::fs::read(&path).unwrap(), empty);
    assert!(crate::workspace::selected_sync_roots(&node.pile.snapshot().unwrap(), signer.verifying_key()).unwrap().is_empty());
    let saved = node.pile.collection("saved", faculties::collection_names::private_policy(signer.verifying_key())).unwrap();
    let ungrouped = node.pile.collection("ungrouped", faculties::collection_names::private_policy(signer.verifying_key())).unwrap();
    node.pile.commit(ungrouped, &signer, entity! { metadata::name: "resident but unconfigured" }).unwrap();
    let owner = SigningKey::from_bytes(&[42; 32]);
    let invited = node.pile.collection("grant only", faculties::collection_names::private_policy(owner.verifying_key())).unwrap();
    grant_collection_read(&mut node.pile, invited.handle(), &owner, signer.verifying_key()).unwrap();
    legacy_bundle(&mut node, &[(faculties::schemas::wiki::DEFAULT_SCOPE_ID, saved.handle())]);
    assert_eq!(node.initialize_workspace_sync().unwrap(), 1);
    let selected = crate::workspace::selected_sync_roots(&node.pile.snapshot().unwrap(), signer.verifying_key()).unwrap();
    assert_eq!(selected, [saved.handle()]);
    let facts = node.config().unwrap().facts().unwrap();
    assert_eq!(selection::sync_selection(&facts, invited.handle()), selection::Selection::Unset);
    assert_eq!(selection::sync_selection(&facts, ungrouped.handle()), selection::Selection::Unset);
    let before = std::fs::read(&path).unwrap();
    assert_eq!(node.initialize_workspace_sync().unwrap(), 0);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    node.close().unwrap();
    let mut node = NodeStore::open(&path, signer).unwrap();
    assert_eq!(node.initialize_workspace_sync().unwrap(), 0);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    node.close().unwrap();
}

#[test]
fn legacy_sync_bootstrap_preserves_unselected_and_conflicted_choices() {
    use triblespace::core::collection::selection::{self, Selection};
    let (_dir, path, signer, mut node) = scratch();
    let off = node.pile.collection("off", faculties::collection_names::private_policy(signer.verifying_key())).unwrap();
    let fork = node.pile.collection("fork", faculties::collection_names::private_policy(signer.verifying_key())).unwrap();
    legacy_bundle(&mut node, &[
        (faculties::schemas::wiki::DEFAULT_SCOPE_ID, off.handle()),
        (faculties::schemas::compass::DEFAULT_SCOPE_ID, fork.handle()),
    ]);
    selection::write_sync_selection(&mut node.pile, node.config, &signer, off.handle(), false).unwrap();
    for value in [true, false] {
        node.pile.commit(node.config, &signer, entity! { &genid() @
            selection::sync_collection: fork.handle(), selection::sync_selected: value,
        }).unwrap();
    }
    node.pile.flush().unwrap();
    let before = std::fs::read(&path).unwrap();
    assert_eq!(node.initialize_workspace_sync().unwrap(), 0);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let facts = node.config().unwrap().facts().unwrap();
    assert_eq!(selection::sync_selection(&facts, off.handle()), Selection::Unselected);
    assert!(matches!(selection::sync_selection(&facts, fork.handle()), Selection::Conflicted(_)));
    assert!(crate::workspace::selected_sync_roots(&node.pile.snapshot().unwrap(), signer.verifying_key()).unwrap().is_empty());
    node.close().unwrap();
}

#[test]
fn explicit_bundle_changes_select_only_new_roots_and_removal_does_not_unselect() {
    use triblespace::core::collection::selection::{self, Selection};
    let (_dir, _path, signer, mut node) = scratch();
    let first = node.pile.collection("first", faculties::collection_names::private_policy(signer.verifying_key())).unwrap();
    let second = node.pile.collection("second", faculties::collection_names::private_policy(signer.verifying_key())).unwrap();
    let manual = node.pile.collection("manual", faculties::collection_names::private_policy(signer.verifying_key())).unwrap();
    selection::write_sync_selection(&mut node.pile, node.config, &signer, manual.handle(), true).unwrap();
    let mut workspace = Workspace::new("explicit");
    workspace.routes.insert(faculties::schemas::wiki::DEFAULT_SCOPE_ID, first.handle());
    let view = node.config().unwrap();
    workspace.id = node.put_workspace(&view, &workspace).unwrap();
    selection::write_sync_selection(&mut node.pile, node.config, &signer, first.handle(), false).unwrap();
    workspace.label = "label-only edit".into();
    let view = node.config().unwrap();
    workspace.id = node.put_workspace(&view, &workspace).unwrap();
    let facts = node.config().unwrap().facts().unwrap();
    assert_eq!(selection::sync_selection(&facts, first.handle()), Selection::Unselected);
    workspace.routes.insert(faculties::schemas::compass::DEFAULT_SCOPE_ID, second.handle());
    let view = node.config().unwrap();
    workspace.id = node.put_workspace(&view, &workspace).unwrap();
    let expected = [second.handle(), manual.handle()].into_iter().collect::<std::collections::BTreeSet<_>>();
    assert_eq!(crate::workspace::selected_sync_roots(&node.pile.snapshot().unwrap(), signer.verifying_key()).unwrap().into_iter().collect::<std::collections::BTreeSet<_>>(), expected);
    let view = node.config().unwrap();
    node.remove_workspace_revision(&view, workspace.id).unwrap();
    assert_eq!(crate::workspace::selected_sync_roots(&node.pile.snapshot().unwrap(), signer.verifying_key()).unwrap().into_iter().collect::<std::collections::BTreeSet<_>>(), expected);
    node.close().unwrap();
}

#[test]
fn daemon_address_hints_follow_actual_bindings_without_duplicate_appends() {
    use triblespace::core::collection::selection;
    let (_dir, path, signer, mut node) = scratch();
    assert!(node.record_sync_addresses(&["0.0.0.0:7111".parse().unwrap(), "[::]:7112".parse().unwrap()]).unwrap());
    let facts = node.config().unwrap().facts().unwrap();
    assert_eq!(selection::sync_addresses(&facts, signer.verifying_key()), ["127.0.0.1:7111".parse().unwrap(), "[::1]:7112".parse().unwrap()].into_iter().collect());
    let before = std::fs::read(&path).unwrap();
    assert!(!node.record_sync_addresses(&["0.0.0.0:7111".parse().unwrap(), "[::]:7112".parse().unwrap()]).unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(node.record_sync_addresses(&["127.0.0.1:7222".parse().unwrap()]).unwrap());
    let facts = node.config().unwrap().facts().unwrap();
    assert_eq!(selection::sync_addresses(&facts, signer.verifying_key()), ["127.0.0.1:7222".parse().unwrap()].into_iter().collect());
    node.close().unwrap();
}
#[test]
fn incomplete_workspace_without_anchor_can_be_withdrawn_without_projection() {
    let (_dir, _path, _signer, mut node) = scratch();
    let revision = genid();
    node.pile
        .commit(
            node.config,
            &node.writer.compat_signer().unwrap(),
            entity! { &revision @
                metadata::tag: attrs::WORKSPACE, attrs::enrolled: true,
            },
        )
        .unwrap();
    let view = node.config().unwrap();
    assert_eq!(view.workspace_ids().unwrap(), [revision.id]);
    assert!(view.workspace_revision(revision.id).is_err());
    node.remove_workspace_revision(&view, revision.id).unwrap();
    let current = node.config().unwrap();
    assert!(current.workspace_ids().unwrap().is_empty());
    assert!(
        node.remove_workspace_revision(&current, revision.id)
            .is_err()
    );
    node.close().unwrap();
}

#[test]
fn withdrawing_one_unavailable_revision_does_not_choose_a_concurrent_winner() {
    let (_dir, _path, _signer, mut node) = scratch();
    let anchor = genid().id;
    let first = genid();
    let second = genid();
    for revision in [first.id, second.id] {
        node.pile
            .commit(
                node.config,
                &node.writer.compat_signer().unwrap(),
                entity! { ExclusiveId::force_ref(&revision) @
                    metadata::tag: attrs::WORKSPACE, attrs::enrolled: true,
                    config::anchor: anchor,
                },
            )
            .unwrap();
    }
    let view = node.config().unwrap();
    node.remove_workspace_revision(&view, first.id).unwrap();
    let view = node.config().unwrap();
    assert_eq!(view.workspace_ids().unwrap(), [second.id]);
    assert!(view.workspace_revision(second.id).is_err());
    node.remove_workspace_revision(&view, second.id).unwrap();
    assert!(node.config().unwrap().workspace_ids().unwrap().is_empty());
    node.close().unwrap();
}

#[test]
fn unknown_known_commit_bytes_are_not_a_known_empty_configuration() {
    let (_dir, _path, _signer, mut node) = scratch();
    assert!(node.poll_config().unwrap().is_some());
    let mut source = MemoryRepo::default();
    let remote = source
        .commit(
            node.config,
            &node.writer.compat_signer().unwrap(),
            entity! {
                config::anchor: attrs::NODE_SETTINGS, attrs::mcp_port: 0_u16,
                attrs::maintenance_enabled: false,
            },
        )
        .unwrap();
    // The admitted record arrived, its payload did not. A resident-only
    // collection read can be partial; configuration intentionally cannot.
    node.pile.insert(CollectionRecord::Commit(remote)).unwrap();
    assert!(node.config().is_err());
    assert!(node.poll_config().is_err());
    assert!(
        node.last_config.is_none(),
        "a failed poll must re-emit configuration after recovery"
    );
    let payload: Blob<blobencodings::SimpleArchive> = source
        .snapshot()
        .unwrap()
        .get(Inline::new(remote.data().raw))
        .unwrap();
    node.pile
        .put::<blobencodings::SimpleArchive, _>(payload)
        .unwrap();
    assert_eq!(
        node.poll_config()
            .unwrap()
            .unwrap()
            .settings()
            .unwrap()
            .mcp_port,
        0
    );
    node.close().unwrap();
}

#[test]
fn managed_measurements_cannot_impersonate_the_collector_identity() {
    let (_dir, _path, _signer, mut node) = scratch();
    let sample = Sample::now(
        Some(genid().id),
        "native",
        "sync",
        genid().id,
        Duration::ZERO,
    )
    .unwrap();
    assert!(
        node.append_metrics(&[sample])
            .unwrap_err()
            .to_string()
            .contains("worker signing identity")
    );
    assert!(
        node.metrics(now_tai_ns().unwrap(), Duration::from_secs(60))
            .unwrap()
            .is_empty()
    );
    node.close().unwrap();
}

#[test]
fn defaults_are_one_node_on_with_no_implicit_workspace() {
    fn send<T: Send>() {}
    send::<NodeStore>();
    let (_dir, _path, _signer, mut node) = scratch();
    let view = node.config().unwrap();
    assert_eq!(view.settings().unwrap(), NodeSettings::default());
    assert!(view.settings().unwrap().maintenance_enabled);
    assert!(view.workspace_ids().unwrap().is_empty());
    node.close().unwrap();
}

#[test]
fn workspace_revisions_are_path_free_and_old_requests_never_retarget() {
    let (_dir, path, signer, mut node) = scratch();
    let view = node.config().unwrap();
    let id = node.create_workspace(&view, "Research").unwrap();
    let view = node.config().unwrap();
    let mut workspace = view.workspace(id).unwrap().unwrap();
    assert_eq!(workspace.routes.len(), faculties::collection_names::table().len());
    let facts = view.facts().unwrap();
    assert!(!exists!(
        pattern!(&facts, [{id @ attrs::pile_path: _?path}])
    ));
    assert!(!exists!(pattern!(&facts, [{id @ attrs::key_path: _?key}])));
    assert!(!exists!(
        pattern!(&facts, [{id @ attrs::managed_pile: _?managed}])
    ));
    let roots = workspace.routes.clone();
    workspace.label = "Renamed".into();
    let next = node.put_workspace(&view, &workspace).unwrap();
    node.close().unwrap();
    let mut node = NodeStore::open(&path, signer).unwrap();
    let view = node.config().unwrap();
    assert!(view.workspace(id).unwrap().is_none());
    assert_eq!(view.workspace(next).unwrap().unwrap().routes, roots);
    node.remove_workspace(&view, workspace.anchor).unwrap();
    assert!(node.config().unwrap().workspace_ids().unwrap().is_empty());
    node.close().unwrap();
}

#[test]
fn equal_names_get_distinct_private_bundles_with_friendly_names() {
    let (_dir, _path, _signer, mut node) = scratch();
    let view = node.config().unwrap();
    let first = node.create_workspace(&view, "Research").unwrap();
    let view = node.config().unwrap();
    let second = node.create_workspace(&view, "Research").unwrap();
    let view = node.config().unwrap();
    let a = view.workspace(first).unwrap().unwrap();
    let b = view.workspace(second).unwrap().unwrap();
    for (role, _) in faculties::collection_names::table() {
        assert_ne!(a.routes[&role], b.routes[&role]);
        let descriptor: TribleSet = node.pile.snapshot().unwrap().get(a.routes[&role]).unwrap();
        let name = triblespace::core::collection::descriptor::name(&descriptor)
            .unwrap()
            .unwrap();
        let name: View<str> = node.pile.snapshot().unwrap().get(name).unwrap();
        assert!(name.starts_with("Research · "));
        assert!(!name.contains(&format!("{:X}", a.anchor)));
    }
    node.close().unwrap();
}

#[test]
fn cancel_stale_and_invalid_creation_leave_source_unchanged() {
    let (_dir, path, _signer, mut node) = scratch();
    let cancelled = node.config().unwrap();
    let before = std::fs::read(&path).unwrap();
    assert!(node.create_workspace(&cancelled, "  ").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    node.put_settings(
        &cancelled,
        &NodeSettings {
            mcp_port: 0,
            ..NodeSettings::default()
        },
    )
    .unwrap();
    let before = std::fs::read(&path).unwrap();
    assert!(node.create_workspace(&cancelled, "stale").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    node.close().unwrap();
}

#[test]
fn opaque_concurrent_settings_preserve_equal_values_and_conflicting_heads() {
    let (_dir, _path, _signer, mut node) = scratch();
    for _ in 0..2 {
        let revision = genid();
        node.pile
            .commit(
                node.config,
                &node.writer.compat_signer().unwrap(),
                entity! { &revision @
                    config::anchor: attrs::NODE_SETTINGS, attrs::mcp_port: 123_u16,
                    attrs::maintenance_enabled: false,
                    metadata::description: "unmodeled annotation",
                },
            )
            .unwrap();
    }
    assert_eq!(node.config().unwrap().settings().unwrap().mcp_port, 123);
    node.pile
        .commit(
            node.config,
            &node.writer.compat_signer().unwrap(),
            entity! {
                config::anchor: attrs::NODE_SETTINGS, attrs::mcp_port: 124_u16,
                attrs::maintenance_enabled: false,
            },
        )
        .unwrap();
    assert!(node.config().unwrap().settings().is_err());
    let view = node.config().unwrap();
    node.put_settings(&view, &NodeSettings::default()).unwrap();
    assert_eq!(
        node.config().unwrap().settings().unwrap(),
        NodeSettings::default()
    );
    node.close().unwrap();
}

#[test]
fn keyed_config_distinguishes_unrelated_blobs_from_stale_edits_and_late_text() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("node.pile");
    std::fs::File::create(&path)?;
    let key = dir.path().join("self.key");
    triblespace::core::signing_key_file::init(&key)?;
    crate::node_keys::switched_fixture(&key);
    let mut node = NodeStore::open_node(&path, &key)?;
    let initial = node.config()?;
    node.put_settings(&initial, &NodeSettings::default())?;
    let edit = node.config()?;
    node.pile.put::<blobencodings::UTF8String, _>("unrelated telemetry")?;
    assert!(!node.config_changed(&edit)?);
    node.put_settings(&edit, &NodeSettings { maintenance_enabled: false, ..Default::default() })?;
    assert!(node.config_changed(&edit)?);
    assert!(node.put_settings(&edit, &NodeSettings::default()).is_err());

    let text = "workspace label arriving later";
    let name = MemoryRepo::default().put::<blobencodings::UTF8String, _>(text)?;
    let waiting = node.config()?;
    assert!(waiting.text(name).is_err());
    node.pile.put::<blobencodings::UTF8String, _>(text)?;
    assert!(node.config_changed(&waiting)?);
    node.close()
}

#[test]
fn missing_text_remains_pending_and_arrival_invalidates_observation() {
    let (_dir, _path, _signer, mut node) = scratch();
    let item = genid();
    let mut source = MemoryRepo::default();
    let name = source
        .put::<blobencodings::UTF8String, _>("arrived later")
        .unwrap();
    node.pile
        .commit(
            node.config,
            &node.writer.compat_signer().unwrap(),
            entity! { &item @
                metadata::tag: attrs::WORKSPACE, config::anchor: item.id,
                attrs::enrolled:true, metadata::name:name,
            },
        )
        .unwrap();
    let before = node.poll_config().unwrap().unwrap();
    assert!(before.workspace(item.id).is_err());
    assert!(node.poll_config().unwrap().is_none());
    node.pile
        .put::<blobencodings::UTF8String, _>("arrived later")
        .unwrap();
    assert!(node.config_changed(&before).unwrap());
    assert_eq!(
        node.config()
            .unwrap()
            .workspace(item.id)
            .unwrap()
            .unwrap()
            .label,
        "arrived later"
    );
    node.close().unwrap();
}

#[test]
fn recovery_endpoint_uses_only_an_agreed_port_not_a_settings_fork() {
    let (_dir, _path, _signer, mut node) = scratch();
    assert_eq!(node.config().unwrap().mcp_port().unwrap(),41773);
    for maintain in [true,false] {
        node.pile.commit(node.config,&node.writer.compat_signer().unwrap(),entity! {
            config::anchor:attrs::NODE_SETTINGS,attrs::mcp_port:0_u16,
            attrs::maintenance_enabled:maintain,
        }).unwrap();
    }
    let view = node.config().unwrap();
    assert!(view.settings().is_err());
    assert_eq!(view.mcp_port().unwrap(),0);
    node.pile.commit(node.config,&node.writer.compat_signer().unwrap(),entity! {
        config::anchor:attrs::NODE_SETTINGS,attrs::mcp_port:12123_u16,
    }).unwrap();
    let view = node.config().unwrap();
    assert!(view.settings().is_err());
    assert_eq!(view.mcp_port().unwrap(),41773);
    node.put_settings(&view,&NodeSettings {mcp_port:12123,..NodeSettings::default()}).unwrap();
    assert_eq!(node.config().unwrap().mcp_port().unwrap(),12123);
    node.close().unwrap();
}

#[test]
fn metrics_use_node_identity_without_invalidating_config() {
    let (_dir, path, signer, mut node) = scratch();
    let before = node.config().unwrap();
    let mut sample =
        Sample::now(None, "native", "sync", genid().id, Duration::from_secs(10)).unwrap();
    sample.received_bytes = Some(123);
    node.append_metrics(&[sample]).unwrap();
    assert!(!node.config_changed(&before).unwrap());
    node.close().unwrap();
    let mut node = NodeStore::open(&path, signer.clone()).unwrap();
    let reports = node
        .metrics(now_tai_ns().unwrap(), Duration::from_secs(60))
        .unwrap();
    assert_eq!(reports.len(), 1);
    assert!(reports[0].managed.is_empty());
    assert_eq!(reports[0].report.node, faculties::schemas::HealthEndpoint::from(signer.verifying_key()));
    assert!(
        reports[0]
            .report
            .metrics
            .iter()
            .any(|m| m.metric == Metric::ReceivedBytes && m.value == CountMetric::Value(123))
    );
    node.close().unwrap();
}

#[test]
fn workspace_selector_follows_rename_but_never_retargets_or_revives_an_exact_pin() -> Result<()> {
    let (_dir, path, signer, mut node) = scratch();
    let mut a = legacy_bundle(&mut node, &[]);
    let old_name = a.label.clone();
    let first = node.config()?.select_workspace(&old_name)?;
    a.label = "Personal".into();
    let view = node.config()?;
    let staging = node.add_private_role(&mut a, "rules")?;
    a.id = node.publish_workspace(&view, &a, staging)?;
    node.close()?;
    let mut node = NodeStore::open(&path, signer)?;
    let view = node.config()?;
    assert_eq!(view.select_workspace(&old_name)?, a);
    assert_eq!(view.select_workspace("Personal")?, a);
    assert_eq!(view.select_workspace(&format!("{:X}", a.id))?, a);
    assert!(view.select_workspace(&format!("{:X}", first.id)).is_err());
    assert!(first.routes.is_empty());
    assert_eq!(a.routes.len(), 1);
    let b = legacy_bundle(&mut node, &[]);
    let view = node.config()?;
    assert_ne!(a.anchor, b.anchor);
    assert!(view.select_workspace(&old_name).is_err());
    assert_eq!(view.select_workspace("Personal")?, a);
    node.remove_workspace(&view, b.anchor)?;
    let view = node.config()?;
    assert!(view.select_workspace(&old_name).is_err());
    node.remove_workspace(&view, a.anchor)?;
    assert!(node.config()?.select_workspace("Personal").is_err());
    node.close()
}

#[test]
fn workspace_selector_refuses_split_heads_and_id_label_collisions() -> Result<()> {
    let (_dir, _path, _signer, mut node) = scratch();
    let a = legacy_bundle(&mut node, &[]);
    let view = node.config()?;
    let collision = Workspace::new(&format!("{:X}", a.id));
    node.put_workspace(&view, &collision)?;
    assert!(node.config()?.select_workspace(&collision.label).is_err());
    node.writer.commit(
        &mut node.pile,
        node.config,
        entity! {
            metadata::tag: attrs::WORKSPACE, attrs::enrolled: true,
            config::anchor: a.anchor, metadata::name: "other branch".to_owned(),
        },
    )?;
    let view = node.config()?;
    assert!(view.select_workspace(&a.label).is_err());
    assert!(view.select_workspace("other branch").is_err());
    node.close()
}

fn relays(urls: &[&str]) -> Option<BTreeSet<RelayUrl>> {
    Some(urls.iter().map(|url| parse_relay(url).unwrap()).collect())
}

#[test]
fn unset_relays_use_the_app_default_and_explicit_empty_turns_them_off() {
    let (_dir, _path, _signer, mut node) = scratch();
    let default = vec![parse_relay("https://bootstrap.erlkonig.ai").unwrap()];
    // No settings at all, then a revision that leaves relays unset.
    let view = node.config().unwrap();
    assert_eq!(view.settings().unwrap().relays, None);
    assert_eq!(view.settings().unwrap().effective_relays(), default);
    node.put_settings(
        &view,
        &NodeSettings {
            mcp_port: 0,
            ..NodeSettings::default()
        },
    )
    .unwrap();
    let view = node.config().unwrap();
    let facts = view.facts().unwrap();
    assert!(!exists!(
        pattern!(&facts, [{ _?state @ attrs::relays_explicit: _?value }])
    ));
    assert_eq!(view.settings().unwrap().relays, None);
    assert_eq!(view.settings().unwrap().effective_relays(), default);
    // Explicitly empty is stored as the marker with no relay facts.
    let off = NodeSettings {
        mcp_port: 0,
        relays: Some(BTreeSet::new()),
        ..NodeSettings::default()
    };
    let revision = node.put_settings(&view, &off).unwrap();
    let view = node.config().unwrap();
    let facts = view.facts().unwrap();
    assert!(exists!(
        pattern!(&facts, [{ revision @ attrs::relays_explicit: true }])
    ));
    assert!(!exists!(
        pattern!(&facts, [{ revision @ attrs::relay: _?url }])
    ));
    assert_eq!(view.settings().unwrap(), off);
    assert!(view.settings().unwrap().effective_relays().is_empty());
    node.close().unwrap();
}

#[test]
fn relay_lists_round_trip_as_one_fact_per_url_and_reads_are_open_world() {
    let (_dir, _path, _signer, mut node) = scratch();
    let view = node.config().unwrap();
    let set = NodeSettings {
        mcp_port: 0,
        relays: relays(&["https://relay-b.example", "https://relay-a.example/"]),
        ..NodeSettings::default()
    };
    let revision = node.put_settings(&view, &set).unwrap();
    let view = node.config().unwrap();
    let facts = view.facts().unwrap();
    assert_eq!(
        find!(url: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
            pattern!(&facts, [{ revision @ attrs::relay: ?url }]))
        .count(),
        2
    );
    assert_eq!(view.settings().unwrap(), set);
    assert_eq!(
        view.settings().unwrap().effective_relays(),
        vec![
            parse_relay("https://relay-a.example/").unwrap(),
            parse_relay("https://relay-b.example/").unwrap()
        ]
    );
    // Relay facts without the marker still state the list (open world).
    node.pile
        .commit(
            node.config,
            &node.writer.compat_signer().unwrap(),
            entity! {
                config::anchor: attrs::NODE_SETTINGS, attrs::mcp_port: 0_u16,
                attrs::maintenance_enabled: true,
                attrs::relay: "https://relay-c.example/",
                metadata::supersedes: revision,
            },
        )
        .unwrap();
    node.pile.flush().unwrap();
    assert_eq!(
        node.config().unwrap().settings().unwrap().relays,
        relays(&["https://relay-c.example/"])
    );
    // A stored value that is no relay URL makes the revision uninterpretable.
    let head = node.config().unwrap();
    let previous = reporting_revisions(&head.facts().unwrap(), attrs::NODE_SETTINGS);
    node.pile
        .commit(
            node.config,
            &node.writer.compat_signer().unwrap(),
            entity! {
                config::anchor: attrs::NODE_SETTINGS, attrs::mcp_port: 0_u16,
                attrs::maintenance_enabled: true, attrs::relay: "not a relay",
                metadata::supersedes*: previous,
            },
        )
        .unwrap();
    node.pile.flush().unwrap();
    let error = node.config().unwrap().settings().unwrap_err();
    assert!(format!("{error:#}").contains("not a relay"), "{error:#}");
    node.close().unwrap();
}

#[test]
fn invalid_relay_urls_are_refused() {
    for bad in [
        "",
        "not a url",
        "relay.example",
        "ftp://relay.example/",
        "https://",
        "mailto:a@b.example",
    ] {
        assert!(parse_relay(bad).is_err(), "{bad:?} must be refused");
    }
    assert_eq!(
        parse_relay(" https://bootstrap.erlkonig.ai ")
            .unwrap()
            .as_str(),
        "https://bootstrap.erlkonig.ai/"
    );
    assert!(parse_relay("http://127.0.0.1:3340").is_ok());
}

#[test]
fn a_relay_change_needs_a_new_session_and_a_port_change_does_not() {
    let base = NodeSettings {
        mcp_port: 0,
        maintenance_enabled: false,
        relays: Some(BTreeSet::new()),
        mesh_seeds: Default::default(),
    };
    assert!(base.same_session(&base.clone()));
    assert!(base.same_session(&NodeSettings {
        mcp_port: 1,
        ..base.clone()
    }));
    assert!(!base.same_session(&NodeSettings {
        maintenance_enabled: true,
        ..base.clone()
    }));
    assert!(!base.same_session(&NodeSettings {
        relays: None,
        ..base.clone()
    }));
    assert!(!base.same_session(&NodeSettings {
        relays: relays(&["https://relay-a.example/"]),
        ..base.clone()
    }));
    // Unset and the explicitly stated default select the same relays.
    let unset = NodeSettings {
        relays: None,
        ..base.clone()
    };
    assert!(unset.same_session(&NodeSettings {
        relays: relays(DEFAULT_RELAYS),
        ..base
    }));
}

#[test]
fn mesh_seeds_round_trip_canonicalize_and_trigger_session_recycle() {
    let dir = tempfile::tempdir().unwrap();
    let pile = dir.path().join("self.pile");
    let key = dir.path().join("self.key");
    crate::init::prepare(&crate::config::Bootstrap {
        pile: pile.clone(),
        key: key.clone(),
    })
    .unwrap();
    let mut node = NodeStore::open_node(&pile, &key).unwrap();
    let view = node.config().unwrap();
    let default_settings = view.settings().unwrap();
    assert!(default_settings.mesh_seeds.is_empty());
    assert!(default_settings.effective_mesh().is_none());

    let raw_upper = format!("{}@127.0.0.1:4433", "A5".repeat(32));
    let canonical = format!("{}@127.0.0.1:4433", "a5".repeat(32));
    let parsed = super::parse_mesh_seed(&raw_upper).unwrap();
    assert_eq!(parsed.to_string(), canonical);
    assert!(super::parse_mesh_seed("not-an-invite").is_err());

    let mut with_seed = NodeSettings {
        mcp_port: 0,
        maintenance_enabled: false,
        relays: Some(BTreeSet::new()),
        mesh_seeds: [parsed.to_string()].into(),
    };
    node.put_settings(&view, &with_seed).unwrap();
    let loaded = node.config().unwrap().settings().unwrap();
    assert_eq!(loaded.mesh_seeds, [canonical.clone()].into());
    let mesh_cfg = loaded.effective_mesh().expect("non-empty mesh_seeds enables mesh");
    assert_eq!(mesh_cfg.seeds.len(), 1);
    assert_eq!(mesh_cfg.seeds[0].to_string(), canonical);

    let off = NodeSettings {
        mesh_seeds: BTreeSet::new(),
        ..with_seed.clone()
    };
    assert!(!with_seed.same_session(&off));
    assert!(with_seed.same_session(&NodeSettings {
        mcp_port: 1234,
        ..with_seed.clone()
    }));
    with_seed.mesh_seeds.clear();
    assert!(with_seed.same_session(&off));
    node.close().unwrap();
}
