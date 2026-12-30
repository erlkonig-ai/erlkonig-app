use super::*;

#[cfg(feature = "wake-compare")]
#[path = "wake_compare_tests.rs"]
mod wake_compare_tests;
use crate::{
    config::Bootstrap, init, node_store::NodeStore, workspace_dispatch::WorkspaceDispatch,
};
use faculties::out::Part;
use ed25519_dalek::VerifyingKey;
use std::sync::{Arc, Mutex};
use triblespace::core::collection::{CollectionRecord, CollectionStore, CollectionStoreExt};
use triblespace::core::repo::{BlobStoreList, BlobStorePut, CapabilityProofRead, SnapshotSource, StorageFlush};

struct Fixture {
    config: ConfigMcp,
    dispatch: WorkspaceDispatch,
    _dir: tempfile::TempDir,
}

// Two independent owners see the same destination. Only the first can write it.
fn shared_destination(a: &Fixture, b: &Fixture) -> CollectionHandle {
    use faculties::storage::NodeId;
    use triblespace::core::capability::capability_action;
    use triblespace::core::collection::{AdmissionPolicy, ACTION_READ, ACTION_WRITE,
        descriptor, read_capability, write_capability, successor::quorum_binding};
    use triblespace::core::signing::SigningPublicKey;
    let ids: Vec<_> = [a, b].into_iter().map(|f|
        f.config.node.lock().unwrap().as_ref().unwrap().writer.id()).collect();
    let read = entity! { capability_action: ACTION_READ };
    let write = entity! { capability_action: ACTION_WRITE };
    let policies = match (&ids[0], &ids[1]) {
        (NodeId::Legacy(ka), NodeId::Legacy(kb)) =>
            AdmissionPolicy::quorum([*ka, *kb], 1, None).unwrap().binding(read_capability())
            + AdmissionPolicy::direct(*ka).binding(write_capability()),
        (NodeId::Keyed {public: ka,..}, NodeId::Keyed {public: kb,..}) =>
            quorum_binding(read.clone(), [ka.clone(), kb.clone()], 1).unwrap()
            + quorum_binding(write.clone(), [ka.clone()], 1).unwrap(),
        _ => unreachable!(),
    };
    let desc = descriptor::named_with_policies::<blobencodings::SimpleArchive>("Agreed target", policies);
    let mut roots = Vec::new();
    for f in [a, b] {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        for id in &ids {
            if let NodeId::Keyed {public,..} = id {
                node.pile.put::<SigningPublicKey,_>(public.clone()).unwrap();
            }
        }
        node.pile.put::<blobencodings::SimpleArchive,_>(read.facts().clone()).unwrap();
        node.pile.put::<blobencodings::SimpleArchive,_>(write.facts().clone()).unwrap();
        roots.push(node.pile.register_collection::<blobencodings::SimpleArchive>(desc.clone()).unwrap().handle());
        node.pile.flush().unwrap();
    }
    assert_eq!(roots[0], roots[1]);
    roots[0]
}

#[test]
fn destination_preflight_pairs_nodes_without_conflating_names_or_authority() {
    for keyed in [false, true] {
        let a = Fixture::with_keyed(keyed);
        let b = Fixture::with_keyed(keyed);
        let sa = a.create("Research");
        let sb = b.create("Research");
        assert_ne!(sa, sb);
        let root = shared_destination(&a, &b);
        let target = format!("blake3:{}",hex::encode(root.raw));
        let run = |f: &Fixture, source: &Value, target: &str| {
            let before = f.inspect();
            let bytes = std::fs::metadata(&f.config.binding.pile).unwrap().len();
            let out = f.call("config_preflight_workspace_destination", json!({
                "observation":before["observation"],"source_workspace":source,"destination":target
            })).unwrap();
            assert_eq!(f.inspect()["observation"],before["observation"]);
            assert_eq!(std::fs::metadata(&f.config.binding.pile).unwrap().len(),bytes);
            assert_eq!(out["applied"],false);
            assert_eq!(out["audience"]["exhaustive"],false);
            let expected: BTreeSet<_> = f.workspace(source).routes.values()
                .map(|r|format!("blake3:{}",hex::encode(r.raw))).collect();
            let actual: BTreeSet<_> = out["source_roots"].as_array().unwrap().iter()
                .map(|v|v.as_str().unwrap().to_owned()).collect();
            assert_eq!(actual,expected);
            assert_eq!(out["source_routes"].as_array().unwrap().len(),f.workspace(source).routes.len());
            out
        };
        let ra=run(&a,&sa,&target);
        let rb=run(&b,&sb,&target);
        assert_eq!(ra["destination"],rb["destination"]);
        assert_ne!(ra["source_workspace"],rb["source_workspace"]);
        assert_ne!(ra["source_roots"],rb["source_roots"]);
        assert_ne!(ra["audience"]["observing_node_id"],rb["audience"]["observing_node_id"]);
        for r in [&ra,&rb] {
            assert_eq!(r["audience"]["collections"][&target]["local_node"]["read"]["outcome"],"met");
        }
        assert_eq!(ra["audience"]["collections"][&target]["local_node"]["write"]["outcome"],"met");
        assert_eq!(rb["audience"]["collections"][&target]["local_node"]["write"]["outcome"],"unmet");
        let private = |f: &Fixture| {
            let id=f.call("config_create_workspace",json!({"observation":f.inspect()["observation"],
                "label":"Same label", "destination":"new"})).unwrap()["workspace"].clone();
            let mut guard=f.config.node.lock().unwrap();
            let root=guard.as_mut().unwrap().config().unwrap()
                .saved_workspace(revision(id.as_str().unwrap()).unwrap()).unwrap().unwrap().1.unwrap();
            drop(guard);
            let root=format!("blake3:{}",hex::encode(root.raw));
            let before=f.inspect();
            let bytes=std::fs::metadata(&f.config.binding.pile).unwrap().len();
            let direct=f.call("config_preflight_workspace_destination",json!({
                "observation":before["observation"],"source_workspace":id,"destination":root
            })).unwrap();
            assert_eq!(direct["source_routes"],json!([]));
            assert_eq!(direct["source_destination"],root);
            assert_eq!(direct["source_roots"],json!([root]));
            assert_eq!(f.inspect()["observation"],before["observation"]);
            assert_eq!(std::fs::metadata(&f.config.binding.pile).unwrap().len(),bytes);
            root
        };
        let pa=private(&a); let pb=private(&b);
        let ra=run(&a,&sa,&pa); let rb=run(&b,&sb,&pb);
        assert_ne!(ra["destination"],rb["destination"]);
        for (r,t) in [(&ra,&pa),(&rb,&pb)] {
            for action in ["read","write"] {
                assert_eq!(r["audience"]["collections"][t]["local_node"][action]["outcome"],"met");
            }
        }
        // Missing target on B is not an observed denial or a private-policy disclosure.
        let missing=run(&b,&sb,&pa);
        let entry=&missing["audience"]["collections"][&pa];
        assert_eq!(entry["status"],"descriptor_unavailable");
        assert_eq!(entry["local_node"]["write"]["outcome"],"not_evaluated");
        assert!(entry.get("policy").is_none());
        // Once the descriptor arrives, no READ still hides its policy.
        let aroot=parse_handle(&pa).unwrap();
        let mut source=Workspace::new("transfer fixture");
        source.routes.insert(faculties::schemas::compass::DEFAULT_SCOPE_ID,aroot);
        a.publish_descriptors_to(&b,&source);
        let denied=run(&b,&sb,&pa);
        let entry=&denied["audience"]["collections"][&pa];
        assert_eq!(entry["status"],"read_denied");
        assert!(entry.get("policy").is_none());
        assert_eq!(entry["local_node"]["read"]["outcome"],"unmet");
        let mut args=json!({"observation":a.inspect()["observation"],"source_workspace":sa,"destination":pa});
        args["apply"]=json!(true);
        assert!(a.call("config_preflight_workspace_destination",args).is_err());
        let stale=a.inspect()["observation"].clone();
        let renamed=a.call("config_edit_workspace",json!({"observation":stale,
            "workspace":sa,"label":"Renamed"})).unwrap();
        assert!(a.call("config_preflight_workspace_destination",json!({
            "observation":stale,"source_workspace":sa,"destination":target})).is_err());
        assert!(a.call("config_preflight_workspace_destination",json!({
            "observation":a.inspect()["observation"],"source_workspace":sa,"destination":target})).is_err());
        assert!(!renamed.is_null());
        println!("paired preflight keyed={keyed}: distinct source sets, same target read/write vs read-only; same-label private targets differ; no writes");
    }
}

#[test]
fn direct_migration_publishes_all_local_roles_and_catches_late_writes_after_empty_pass() {
    for keyed in [false, true] {
        let f = Fixture::with_keyed(keyed);
        let source = f.create("Private home");
        let other = f.create("Second audience");
        call(&f.dispatch, "goals_add", json!({"workspace":source,"title":"before migration"})).unwrap();
        let memory = call(&f.dispatch, "memory_create", json!({"workspace":source,"summary":"private scratch memory"})).unwrap();
        let memory_id = memory.lines().find_map(|line| line.strip_prefix("id: ")).unwrap();
        let original = {
            let mut guard = f.config.node.lock().unwrap();
            guard.as_mut().unwrap().config().unwrap().workspace(revision(source.as_str().unwrap()).unwrap()).unwrap().unwrap()
        };
        {
            use triblespace::core::collection::selection;
            let mut guard = f.config.node.lock().unwrap();
            let node = guard.as_mut().unwrap();
            let facts = node.config().unwrap().facts().unwrap();
            let root = original.routes[&faculties::schemas::compass::DEFAULT_SCOPE_ID];
            let previous: Vec<Id> = find!(state: Id,
                pattern!(&facts, [{ ?state @ selection::sync_collection: root }])).collect();
            node.writer.commit(&mut node.pile,node.config,entity! {
                selection::sync_collection:root, selection::sync_selected:false,
                metadata::supersedes*:previous
            }).unwrap();
        }
        let migrate = |successor: Option<&Value>, apply: bool| {
            let mut args = json!({"observation":f.inspect()["observation"],
                "source_workspace":source,"scope":"all_workspace_roles","apply":apply});
            if let Some(id) = successor { args["successor_workspace"] = id.clone(); }
            f.call("config_migrate_workspace", args)
        };
        let before = std::fs::metadata(&f.config.binding.pile).unwrap().len();
        assert!(f.call("config_migrate_workspace", json!({
            "observation":f.inspect()["observation"],"source_workspace":source,"apply":true
        })).is_err());
        let preview = migrate(None, false).unwrap();
        assert_eq!(preview["ready_to_apply"], true, "{preview}");
        assert_eq!(preview["audience_scope"], "local_snapshot_only");
        assert_eq!(preview["exhaustive"], false);
        assert!(preview["destination"].is_null());
        assert_eq!(preview["source_routes"].as_array().unwrap().len(), original.routes.len());
        assert!(!preview["protected_roles_included"].as_array().unwrap().is_empty());
        assert_eq!(std::fs::metadata(&f.config.binding.pile).unwrap().len(), before);
        let stale = f.inspect()["observation"].clone();
        let applied = migrate(None, true).unwrap();
        let successor = applied["successor_workspace"].clone();
        assert_eq!(applied["carry"]["missing_after"], 0);
        assert_eq!(applied["carry"]["outstanding_after"], 0);
        assert!(f.call("config_migrate_workspace", json!({"observation":stale,
            "source_workspace":source,"scope":"all_workspace_roles","apply":true})).is_err());
        assert!(call(&f.dispatch, "goals_list", json!({"workspace":source})).is_err());
        let board = call(&f.dispatch, "goals_list", json!({"workspace":successor})).unwrap();
        assert!(board.contains("before migration"));
        assert!(!call(&f.dispatch, "goals_list", json!({"workspace":other})).unwrap().contains("before migration"));
        assert_eq!(migrate(Some(&successor), true).unwrap()["carry"]["carried_net_new"], 0);
        // A still-old writer uses its explicit saved sources after an empty pass.
        let old_storage = faculties::storage::Storage::new(f.config.binding.pile.clone(),
            Some(f.config.binding.storage_key().unwrap())).with_collections(original.routes.clone());
        let old_goals = faculties::goals::mcp::Goals::with_storage(old_storage.clone());
        call(&old_goals, "goals_add", json!({"title":"late old write"})).unwrap();
        old_storage.close().unwrap();
        assert!(!call(&f.dispatch, "goals_list", json!({"workspace":successor})).unwrap().contains("late old write"));
        assert!(migrate(Some(&successor), true).unwrap()["carry"]["carried_net_new"].as_u64().unwrap() > 0);
        assert_eq!(migrate(Some(&successor), true).unwrap()["carry"]["carried_net_new"], 0);
        f.dispatch.close().unwrap();
        {
            let mut guard = f.config.node.lock().unwrap();
            guard.take().unwrap().close().unwrap();
            *guard = Some(NodeStore::open_node(&f.config.binding.pile, &f.config.binding.key).unwrap());
            let view = guard.as_mut().unwrap().config().unwrap();
            let (saved, destination) = view.saved_workspace(revision(successor.as_str().unwrap()).unwrap()).unwrap().unwrap();
            assert_eq!(saved.anchor, original.anchor);
            assert_eq!(saved.label, original.label);
            assert!(saved.routes.is_empty());
            assert_eq!(format!("blake3:{}",hex::encode(destination.unwrap().raw)),applied["destination"]);
            use triblespace::core::collection::selection::{self, Selection};
            let facts = view.facts().unwrap();
            assert_eq!(selection::sync_selection(&facts, original.routes[&faculties::schemas::compass::DEFAULT_SCOPE_ID]),Selection::Unselected);
            assert_eq!(selection::sync_selection(&facts,destination.unwrap()),Selection::Selected);
        }
        assert!(call(&f.dispatch, "goals_list", json!({"workspace":successor})).unwrap().contains("late old write"));
        assert!(call(&f.dispatch, "memory_raw", json!({"workspace":successor,"id":memory_id})).unwrap().contains("private scratch memory"));
        assert!(call(&f.dispatch, "memory_raw", json!({"workspace":other,"id":memory_id})).is_err());
    }
}

#[test]
fn direct_migration_refuses_extra_policy_bindings_and_unmapped_roles() {
    use triblespace::core::collection::{descriptor, AdmissionPolicy, read_capability};
    for kind in ["open-read", "unknown-binding", "malformed-link", "custom-role"] {
        let f = Fixture::new();
        let source = f.create("Source");
        let source = {
            let mut guard = f.config.node.lock().unwrap();
            let node = guard.as_mut().unwrap();
            let view = node.config().unwrap();
            let mut ws = view.workspace(revision(source.as_str().unwrap()).unwrap()).unwrap().unwrap();
            if kind == "custom-role" {
                ws.routes.insert(genid().id, *ws.routes.values().next().unwrap());
            } else {
                let extra = if kind == "open-read" {
                    AdmissionPolicy::Open.binding(read_capability())
                } else if kind == "unknown-binding" {
                    entity! { metadata::tag: genid().id }
                } else {
                    Fragment::empty()
                };
                let policies = node.writer.private_bindings().unwrap() + extra;
                let mut descriptor = descriptor::named_with_policies::<blobencodings::SimpleArchive>("not owner-only", policies);
                if kind == "malformed-link" {
                    let mut raw = [0u8; 64];
                    raw[..16].copy_from_slice(&descriptor.root().unwrap().raw());
                    raw[16..32].copy_from_slice(&triblespace::core::capability::policy::resource_policy.id().raw());
                    descriptor.facts_mut().insert(&Trible::force_raw(raw).unwrap());
                }
                let collection: Collection<blobencodings::SimpleArchive> = node.pile.register_collection(
                    descriptor
                ).unwrap();
                ws.routes.insert(faculties::schemas::compass::DEFAULT_SCOPE_ID, collection.handle());
            }
            node.put_workspace(&view,&ws).unwrap()
        };
        let args = json!({"observation":f.inspect()["observation"],"source_workspace":format!("{source:X}"),
            "scope":"all_workspace_roles"});
        let before = std::fs::metadata(&f.config.binding.pile).unwrap().len();
        let preview = f.call("config_migrate_workspace",args.clone()).unwrap();
        assert_eq!(preview["ready_to_apply"],false,"{kind}: {preview}");
        let reason = preview["blockers"].to_string();
        assert!(reason.contains(match kind { "custom-role" => "not exposed", "malformed-link" => "undecodable policy binding", _ => "complete policy" }),"{reason}");
        let mut apply = args; apply["apply"] = json!(true);
        assert!(f.call("config_migrate_workspace",apply).is_err());
        assert_eq!(std::fs::metadata(&f.config.binding.pile).unwrap().len(),before);
    }
}

#[test]
fn direct_migration_blocks_node_destinations_and_unrelated_aliases_without_writes() {
    for overlap in ["config", "health", "telemetry", "alias"] {
        let f = Fixture::new();
        let mut source = f.create("Local home");
        {
            let mut guard = f.config.node.lock().unwrap();
            let node = guard.as_mut().unwrap();
            let view = node.config().unwrap();
            let mut ws = view.workspace(revision(source.as_str().unwrap()).unwrap()).unwrap().unwrap();
            let root = ws.routes[&faculties::schemas::compass::DEFAULT_SCOPE_ID];
            match overlap {
                "config" => {
                    ws.routes.insert(faculties::schemas::config::DEFAULT_SCOPE_ID, node.config.handle());
                    source = json!(format!("{:X}", node.put_workspace(&view,&ws).unwrap()));
                }
                "health" => { node.set_health_destination(&view,Some(root)).unwrap(); }
                "telemetry" => { node.set_sync_telemetry(&view,Some(&crate::sync_telemetry::Destination {
                    root, worker:"scratch".into()
                })).unwrap(); }
                _ => { node.create_direct_workspace(&view,"Alias",Some(root)).unwrap(); }
            }
        }
        let observation = f.inspect()["observation"].clone();
        let bytes = std::fs::metadata(&f.config.binding.pile).unwrap().len();
        let args = json!({"observation":observation,"source_workspace":source,
            "scope":"all_workspace_roles"});
        let preview = f.call("config_migrate_workspace",args.clone()).unwrap();
        assert_eq!(preview["ready_to_apply"],false,"{overlap}: {preview}");
        assert!(preview["carry"].is_null());
        assert!(!preview["blockers"].as_array().unwrap().is_empty());
        let mut apply = args; apply["apply"] = json!(true);
        assert!(f.call("config_migrate_workspace",apply).is_err());
        assert_eq!(std::fs::metadata(&f.config.binding.pile).unwrap().len(),bytes);
    }
}

#[test]
fn direct_migration_refuses_changed_sources_or_new_grants_before_copying_late_data() {
    for change in ["source-route", "source-grant", "target-grant"] {
        let f = Fixture::new();
        let recipient = Fixture::new();
        let source = f.create("Private source");
        let original = {
            let mut guard = f.config.node.lock().unwrap();
            guard.as_mut().unwrap().config().unwrap().workspace(revision(source.as_str().unwrap()).unwrap()).unwrap().unwrap()
        };
        let migrate = |successor: Option<&Value>, apply: bool| {
            let mut args = json!({"observation":f.inspect()["observation"],"source_workspace":source,
                "scope":"all_workspace_roles","apply":apply});
            if let Some(id) = successor { args["successor_workspace"] = id.clone(); }
            f.call("config_migrate_workspace", args)
        };
        let applied = migrate(None, true).unwrap();
        let successor = applied["successor_workspace"].clone();
        assert_eq!(migrate(Some(&successor), true).unwrap()["carry"]["carried_net_new"], 0);
        let old_storage = faculties::storage::Storage::new(f.config.binding.pile.clone(),Some(f.config.binding.storage_key().unwrap()))
            .with_collections(original.routes.clone());
        let old = faculties::goals::mcp::Goals::with_storage(old_storage.clone());
        call(&old, "goals_add", json!({"title":"must remain outside"})).unwrap();
        old_storage.close().unwrap();
        match change {
            "source-route" => {
                let mut guard = f.config.node.lock().unwrap();
                let node = guard.as_mut().unwrap();
                let facts = node.config().unwrap().facts().unwrap();
                let route = find!(route: Id, pattern!(&facts, [{ original.id @ attrs::workspace_route: ?route }])).next().unwrap();
                node.writer.commit(&mut node.pile,node.config,
                    entity! { ExclusiveId::force_ref(&route) @ config::anchor: genid().id }).unwrap();
            }
            "source-grant" => {
                // Sharing the old root through an explicitly created temporary
                // binding is observed evidence, even after that alias is removed.
                let alias = f.call("config_create_workspace", json!({"observation":f.inspect()["observation"],
                    "label":"Old source grant", "routes":[{"role":"compass","root":format!("blake3:{}",hex::encode(original.routes[&faculties::schemas::compass::DEFAULT_SCOPE_ID].raw))}]})).unwrap()["workspace"].clone();
                f.share(&alias,&recipient,"read_only",Some(false)).unwrap();
                f.call("config_remove_workspace",json!({"observation":f.inspect()["observation"],"workspace":alias})).unwrap();
            }
            _ => { f.share(&successor,&recipient,"read_only",Some(false)).unwrap(); }
        }
        let before = std::fs::metadata(&f.config.binding.pile).unwrap().len();
        let error = migrate(Some(&successor), true).unwrap_err().to_string();
        assert!(error.contains(if change == "source-route" {"source routes changed"} else {"external delegation"}), "{change}: {error}");
        assert_eq!(std::fs::metadata(&f.config.binding.pile).unwrap().len(), before);
        assert!(!call(&f.dispatch,"goals_list",json!({"workspace":successor})).unwrap().contains("must remain outside"));
    }
}

#[test]
fn restricted_consolidation_coexists_with_direct_workspace_and_refuses_its_aliases() {
    let f = Fixture::new();
    let direct = f.call("config_create_workspace", json!({
        "observation":f.inspect()["observation"], "label":"Direct", "destination":"new"
    })).unwrap()["workspace"].clone();
    let root = {
        let mut guard = f.config.node.lock().unwrap();
        guard.as_mut().unwrap().config().unwrap()
            .saved_workspace(revision(direct.as_str().unwrap()).unwrap()).unwrap().unwrap().1.unwrap()
    };
    let root = format!("blake3:{}", hex::encode(root.raw));
    let restricted = f.call("config_create_workspace", json!({
        "observation":f.inspect()["observation"], "label":"Restricted", "collection":"new"
    })).unwrap()["workspace"].clone();
    let dry = f.call("config_consolidate_workspace", json!({
        "observation":f.inspect()["observation"], "workspace":restricted
    })).unwrap();
    assert_eq!(dry["ready_to_apply"], true);
    let refusal = f.call("config_consolidate_workspace", json!({
        "observation":f.inspect()["observation"], "workspace":restricted, "target":root,
        "apply":true
    })).unwrap_err().to_string();
    assert!(refusal.contains("protected collection"), "{refusal}");
    let applied = f.call("config_consolidate_workspace", json!({
        "observation":f.inspect()["observation"], "workspace":restricted, "apply":true
    })).unwrap();
    assert_eq!(applied["applied"], true);
    let alias = f.call("config_create_workspace", json!({
        "observation":f.inspect()["observation"], "label":"Explicit alias",
        "routes":[{"role":"compass","root":root}]
    })).unwrap()["workspace"].clone();
    let refusal = f.call("config_consolidate_workspace", json!({
        "observation":f.inspect()["observation"], "workspace":alias, "apply":true
    })).unwrap_err().to_string();
    assert!(refusal.contains("aliases protected collection"), "{refusal}");
}

#[test]
fn runtime_inspection_redacts_errors_and_retry_does_not_edit_config() {
    use crate::status::{CleanupFailure, ServiceState, Status};
    let mut f = Fixture::new();
    let status = Arc::new(Mutex::new(Status::default()));
    {
        let mut state = status.lock().unwrap();
        state.node.services = ServiceState::Stopped;
        state.node.stop_reason = Some("service settings changed".into());
        state.node.problem = Some("private path /fixture/self.pile and blake3:CAPABILITY".into());
        state.node.cleanup_failures = vec![CleanupFailure::EndpointShutdownTimeout];
    }
    let (stop, _) = tokio::sync::watch::channel(false);
    let (control, requests) = ServiceControl::new(status.clone(), stop.clone());
    f.config.services = control;
    let before = f.inspect();
    assert_eq!(before["runtime"]["services"], "stopped");
    assert_eq!(before["runtime"]["cleanup_failures"], json!(["endpoint_shutdown_timeout"]));
    assert_eq!(before["runtime"]["session_failed"], true);
    assert!(!before.to_string().contains("CAPABILITY"));
    assert!(!before.to_string().contains("/fixture"));
    assert_eq!(f.call("config_retry_services", json!({})).unwrap()["queued"], true);
    assert_eq!(f.call("config_retry_services", json!({})).unwrap()["queued"], true);
    assert!(requests.try_recv().is_ok());
    assert!(requests.try_recv().is_err(), "repeated retry coalesces");
    assert_eq!(f.inspect()["observation"], before["observation"]);
    {
        let mut state = status.lock().unwrap();
        state.node.services = ServiceState::Running;
        state.node.retry_pending = false;
    }
    assert_eq!(f.call("config_retry_services", json!({})).unwrap()["queued"], false);
    assert!(requests.try_recv().is_err());
    stop.send_replace(true);
    assert!(f.call("config_retry_services", json!({})).is_err());
}

impl Fixture {
    fn new() -> Self {
        Self::with_keyed(false)
    }

    fn with_keyed(keyed: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bootstrap = Bootstrap::new(dir.path());
        let signer = init::prepare(&bootstrap).unwrap();
        if keyed { crate::node_keys::switched_fixture(&bootstrap.key); }
        let binding = NodeBinding {
            pile: bootstrap.pile.clone(),
            key: bootstrap.key,
            signer: signer.verifying_key().to_bytes(),
        };
        let node = Arc::new(Mutex::new(Some(
            if keyed { NodeStore::open_node(&bootstrap.pile, &binding.key).unwrap() }
            else { NodeStore::open(&bootstrap.pile, signer).unwrap() },
        )));
        let reader = node.clone();
        let dispatch = WorkspaceDispatch::new(binding.clone(), move || {
            reader.lock().unwrap().as_mut().unwrap().config()
        })
        .unwrap();
        let (stop, _) = tokio::sync::watch::channel(false);
        let (services, _) = ServiceControl::new(Default::default(), stop);
        Self {
            config: ConfigMcp::new(binding, node, "http://127.0.0.1:41773/".into(), 41773, services),
            dispatch,
            _dir: dir,
        }
    }

    fn call(&self, name: &str, args: Value) -> Result<Value> {
        serde_json::from_str(&call(&self.config, name, args)?).map_err(Into::into)
    }

    fn inspect(&self) -> Value {
        self.call("config_inspect", json!({})).unwrap()
    }

    fn create(&self, label: &str) -> Value {
        self.call(
            "config_create_workspace",
            json!({"observation":self.inspect()["observation"],"label":label}),
        )
        .unwrap()["workspace"]
            .clone()
    }

    fn annotate(&self, fragment: Fragment) {
        let mut guard = self.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        node.pile
            .commit(node.config, &node.writer.compat_signer().unwrap(), fragment)
            .unwrap();
        node.pile.flush().unwrap();
    }

    fn proofs(&self) -> usize {
        self.config
            .node
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .pile
            .snapshot()
            .unwrap()
            .proofs()
            .unwrap()
            .count()
    }

    fn share(&self, workspace: &Value, recipient: &Fixture, access: &str, delegate: Option<bool>) -> Result<Value> {
        let mut args = json!({"observation":self.inspect()["observation"],
            "workspace":workspace,"recipient":hex::encode(recipient.config.binding.signer),"access":access});
        if let Some(delegate) = delegate {
            args["delegate"] = json!(delegate);
        }
        self.call("config_share_workspace", args)
    }

    /// Deterministic native evidence acquisition, followed by the same local
    /// pending-share operation exposed to clients; no file or network claim.
    fn enroll_native(&self, owner: &Fixture, workspace: &Workspace) -> Result<Value> {
        owner.repair_authority_to(self, workspace);
        owner.publish_descriptors_to(self, workspace);
        self.enroll_pending(&workspace.anchor, &self.shown_roots(&workspace.anchor),
            Some("Local shared workspace"))
    }

    fn list_pending(&self) -> Value {
        self.call("config_list_pending_shares", json!({})).unwrap()
    }

    fn enroll_pending(&self, anchor: &Id, roots: &[String], label: Option<&str>) -> Result<Value> {
        let mut args = json!({"observation":self.inspect()["observation"],
            "anchor":format!("{anchor:X}"),"roots":roots});
        if let Some(label) = label {
            args["label"] = json!(label);
        }
        self.call("config_enroll_pending_share", args)
    }

    /// The roots config_list_pending_shares prints for one anchor right now.
    fn shown_roots(&self, anchor: &Id) -> Vec<String> {
        let pending = self.list_pending();
        pending["shares"].as_array().unwrap().iter()
            .find(|share| share["anchor"] == format!("{anchor:X}"))
            .map(|share| share["collections"].as_array().unwrap().iter()
                .map(|row| row["root"].as_str().unwrap().to_owned()).collect())
            .unwrap_or_default()
    }

    /// Owner side: register one more descriptor for `workspace`, tagged with
    /// its anchor and declaring `role`, and publish the grown revision.
    fn grow_workspace(&self, workspace: &mut Workspace, role: &str) -> Id {
        use triblespace::core::capability::policy;
        use triblespace::core::collection::{Collection, records};
        use triblespace::core::metadata::MetaDescribe;
        let role_id = workspace::roles().into_iter().find(|(_, name)| *name == role).unwrap().0;
        let mut guard = self.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let signer = node.writer.place();
        let name = format!("{} · {role}", workspace.label);
        let collection: Collection<blobencodings::SimpleArchive> = node.pile.register_collection(entity! {
            metadata::tag*: [records::KIND_COLLECTION_DESCRIPTOR, workspace.anchor],
            records::collection_name: name.as_str(),
            attrs::collection_role: role_id,
            records::collection_representation*: <blobencodings::SimpleArchive as MetaDescribe>::describe(),
            policy::resource_policy*: faculties::collection_names::private_policy(signer).fragment(),
        }).unwrap();
        workspace.routes.insert(role_id, collection.handle());
        let view = node.config().unwrap();
        node.put_workspace(&view, workspace).unwrap()
    }

    /// A local workspace over explicit routes, as config_create_workspace
    /// with explicit routes would publish it.
    fn put_local_workspace(&self, label: &str, routes: BTreeMap<Id, CollectionHandle>) -> Id {
        let mut guard = self.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let mut workspace = Workspace::new(label);
        workspace.routes = routes;
        let view = node.config().unwrap();
        node.put_workspace(&view, &workspace).unwrap()
    }

    /// Owner side: share `revision` natively and let the recipient acquire
    /// its proofs, definitions and descriptors.
    fn deliver(&self, revision: Id, workspace: &Workspace, recipient: &Fixture) {
        self.share(&json!(format!("{revision:X}")), recipient, "read_only", None).unwrap();
        self.repair_authority_to(recipient, workspace);
        self.publish_descriptors_to(recipient, workspace);
    }

    /// Deterministic stand-in for native descriptor acquisition: copy exactly
    /// the root descriptors and their names, as sync would, nothing else.
    fn publish_descriptors_to(&self, recipient: &Fixture, workspace: &Workspace) {
        self.publish_descriptor_blobs_to(recipient, workspace, true);
    }

    /// The descriptors alone: sync may land a descriptor before the name
    /// blob it references.
    fn publish_bare_descriptors_to(&self, recipient: &Fixture, workspace: &Workspace) {
        self.publish_descriptor_blobs_to(recipient, workspace, false);
    }

    fn publish_descriptor_blobs_to(&self, recipient: &Fixture, workspace: &Workspace, with_names: bool) {
        use triblespace::core::repo::transfer;
        let mut source = self.config.node.lock().unwrap();
        let source = source.as_mut().unwrap();
        let snapshot = source.pile.snapshot().unwrap();
        let mut target = recipient.config.node.lock().unwrap();
        let target = target.as_mut().unwrap();
        let mut handles: Vec<Inline<inlineencodings::Handle<triblespace::core::blob::encodings::UnknownBlob>>> = Vec::new();
        for root in workspace.routes.values() {
            let facts: TribleSet = snapshot.get(*root).unwrap();
            handles.push(root.transmute());
            if !with_names {
                continue;
            }
            if let Some(name) = triblespace::core::collection::descriptor::name(&facts).unwrap() {
                handles.push(name.transmute());
            }
        }
        for copied in transfer(&snapshot, &mut target.pile, handles) {
            copied.unwrap();
        }
        target.pile.flush().unwrap();
    }

    fn workspace(&self, id: &Value) -> Workspace {
        self.config.node.lock().unwrap().as_mut().unwrap().config().unwrap()
            .workspace(revision(id.as_str().unwrap()).unwrap()).unwrap().unwrap()
    }

    fn admission(&self, workspace: &Workspace) -> Vec<(bool, bool)> {
        let mut guard = self.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let snapshot = node.pile.snapshot().unwrap();
        workspace.routes.values().map(|root| {
            let collection = triblespace::core::collection::Collection::<blobencodings::SimpleArchive>::open(&snapshot, *root).unwrap();
            (collection.reader_is_admitted(&snapshot, node.writer.place()).unwrap(),
                collection.writer_is_admitted(&snapshot, node.writer.place()).unwrap())
        }).collect()
    }

    fn selection(&self) -> crate::workspace::AllAccessible {
        let mut guard = self.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let roots = node.workspace_roots().unwrap();
        let snapshot = node.pile.snapshot().unwrap();
        let mut selected = crate::workspace::AllAccessible::discover(&snapshot, node.writer.place(), roots).unwrap();
        selected.sync = crate::workspace::selected_sync_roots(&snapshot, node.writer.place()).unwrap();
        selected
    }

    /// Deterministic native AUTH + exact-definition acquisition fixture, not
    /// a network-completion assertion. The server's pinned native audience
    /// admits the recipient BEFORE its resident proofs/definitions exist.
    fn repair_authority_to(&self, recipient: &Fixture, workspace: &Workspace) {
        use triblespace::core::collection::CollectionReadAudience;
        use triblespace::core::repo::{CapabilityProofStore, transfer};
        let mut source = self.config.node.lock().unwrap();
        let source = source.as_mut().unwrap();
        let snapshot = source.pile.snapshot().unwrap();
        let mut target = recipient.config.node.lock().unwrap();
        let target = target.as_mut().unwrap();
        for root in workspace.routes.values().copied().collect::<std::collections::BTreeSet<_>>() {
            let overlay = triblespace_net::collection_activation::collection_repair_overlay(&snapshot, root).unwrap();
            let evidence = overlay.authorization_evidence();
            match evidence.authorized_readers(&snapshot) {
                CollectionReadAudience::Open => {}
                CollectionReadAudience::Restricted(subjects) => assert!(subjects.contains(&target.writer.place()), "server resident authority admits this endpoint"),
            }
            let proofs = evidence.proofs().cloned().collect::<Vec<_>>();
            // AUTH repairs proof bytes, not definitions. Their native blob
            // references are acquired separately through ordinary exact-H.
            for proof in &proofs {
                target.pile.insert_proof(proof.clone()).unwrap();
            }
            for copied in transfer(&snapshot, &mut target.pile, proofs.iter().flat_map(|proof| proof.blob_references())) {
                copied.unwrap();
            }
        }
        target.pile.flush().unwrap();
    }

    /// A deterministic native replication fixture, not a network-completion
    /// assertion: copy foundations and their blob closure for these exact roots.
    fn replicate_to(&self, recipient: &Fixture, workspace: &Workspace) {
        use triblespace::core::collection::{CollectionRead, CollectionRecordSelector};
        use triblespace::core::repo::{reachable, transfer};
        let mut source = self.config.node.lock().unwrap();
        let source = source.as_mut().unwrap();
        source.pile.refresh().unwrap();
        let snapshot = source.pile.snapshot().unwrap();
        let selectors = workspace.routes.values().map(|root| CollectionRecordSelector::Foundations(*root)).collect();
        let records = snapshot.select_records(&selectors).unwrap();
        let mut target = recipient.config.node.lock().unwrap();
        let target = target.as_mut().unwrap();
        let refs = records.iter().flat_map(|record| record.blob_references());
        for copied in transfer(&snapshot, &mut target.pile, reachable(&snapshot, refs)) {
            copied.unwrap();
        }
        for record in records {
            target.pile.insert(record).unwrap();
        }
        target.pile.flush().unwrap();
    }

    /// Execute the real maintenance selection/registration/driver without
    /// starting network services. Disabled maintenance is deliberately inert.
    fn run_node_maintenance(&self) -> bool {
        use crate::runtime::{maintenance_driver, register_workspace_targets};
        use crate::workspace::AllAccessible;
        use trible::maintenance::Target;
        let mut guard = self.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        if !node.config().unwrap().settings().unwrap().maintenance_enabled {
            return false;
        }
        node.pile.refresh().unwrap();
        let signer = node.writer.compat_signer().unwrap();
        let roots = node.workspace_roots().unwrap();
        let mut selected = AllAccessible::discover(
            &node.pile.snapshot().unwrap(), signer.verifying_key(), roots,
        ).unwrap();
        let routes = node.maintenance_routes().unwrap();
        register_workspace_targets(&mut node.pile, node.writer.place(), &mut selected, routes).unwrap();
        let mut driver = maintenance_driver(selected.maintenance.into_iter().map(Target::Handle)).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            for _ in 0..8 {
                match driver.tick(&mut node.pile, &signer, &mut |_| {}).await.unwrap() {
                    Some(pass) => assert_eq!(pass.failures, 0),
                    None => return,
                }
            }
            panic!("fixture maintenance did not settle");
        });
        node.pile.flush().unwrap();
        true
    }

    fn reopen_node(&self) {
        let mut guard = self.config.node.lock().unwrap();
        let old = guard.take().unwrap();
        let signer = old.writer.compat_signer().unwrap();
        old.close().unwrap();
        *guard = Some(NodeStore::open(&self.config.binding.pile, signer).unwrap());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // A test may lend ConfigMcp the owner's shared Storage; it borrows
        // the node's pile, so it is closed first, also while unwinding.
        if let Some(storage) = self.config.storage.take() {
            let _ = storage.close();
        }
        self.dispatch.close().unwrap();
        self.config
            .node
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .close()
            .unwrap();
    }
}

fn root_handles(workspace: &Workspace) -> Vec<String> {
    workspace.routes.values().map(|root| format!("blake3:{}", hex::encode(root.raw))).collect()
}

fn call(faculty: &impl Faculty, name: &str, args: Value) -> Result<String> {
    let mut text = String::new();
    faculty.call(
        name,
        Bytes::from(serde_json::to_vec(&args)?),
        &mut Out::new(&mut |part| {
            if let Part::Text { text: value } = part {
                text.push_str(&value);
            }
            Ok(())
        }),
    )?;
    Ok(text)
}

#[test]
fn sharing_read_only_enrolls_same_roots_and_reads_without_write_or_delegation() {
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let third = Fixture::new();
    let id = owner.create("Shared research");
    let before = owner.workspace(&id);
    let role = faculties_erp::bookkeeping::DEFAULT_SCOPE_ID;
    assert_eq!(before.routes.len(), faculties::collection_names::table().len());
    assert!(!before.routes.contains_key(&role));
    let observation = owner.inspect()["observation"].clone();
    let args = json!({"workspace": id, "observation": observation});
    let proofs_before = owner.proofs();
    let id = owner.call("config_enable_workspace_erp", args.clone()).unwrap()["workspace"].clone();
    let original = owner.workspace(&id);
    assert_eq!(original.anchor, before.anchor);
    assert_eq!(original.label, before.label);
    let mut existing = original.routes.clone();
    assert!(existing.remove(&role).is_some());
    assert_eq!(existing, before.routes);
    assert_eq!(proofs_before, owner.proofs());
    assert!(owner.call("config_enable_workspace_erp", args).is_err());
    assert!(owner.call("config_enable_workspace_erp", json!({
        "workspace": id, "observation": owner.inspect()["observation"],
    })).is_err());
    assert!(call(&owner.dispatch, "erp_review", json!({"workspace":id, "month":"2026-09"})).is_ok());
    call(&owner.dispatch, "goals_add", json!({"workspace":id,"title":"Shared evidence"})).unwrap();
    let before = owner.inspect();
    let shared = owner.share(&id, &recipient, "read_only", None).unwrap();
    let key = triblespace::core::signing_key_file::load_existing(&owner.config.binding.key).unwrap();
    let encoded = shared.to_string();
    assert!(!encoded.contains(&hex::encode(key.to_bytes())));
    assert!(!encoded.contains(owner.config.binding.key.to_str().unwrap()));
    assert!(!encoded.contains(owner.config.binding.pile.to_str().unwrap()));
    assert_eq!(shared["delegate"], false);
    assert_eq!(shared["sync_complete"], false);
    assert_eq!(before["observation"], owner.inspect()["observation"], "sharing does not edit Config");
    let owner_proofs = owner.proofs();
    let repeated = owner.share(&id, &recipient, "read_only", None).unwrap();
    assert_eq!(repeated, shared);
    assert_eq!(owner.proofs(), owner_proofs, "repeat issue is a native set no-op");
    {
        let mut guard = owner.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let snapshot = node.pile.snapshot().unwrap();
        let key = VerifyingKey::from_bytes(&recipient.config.binding.signer).unwrap();
        for root in original.routes.values() {
            let collection = triblespace::core::collection::Collection::<blobencodings::SimpleArchive>::open(&snapshot, *root).unwrap();
            assert!(collection.reader_is_admitted(&snapshot, key).unwrap(), "grant is valid before recipient enrollment");
        }
    }
    assert_eq!(recipient.inspect()["workspaces"], json!([]));
    assert!(original.routes.values().all(|root| !recipient.selection().sync.contains(root)),
        "a sender grant does not select recipient roots");
    let accepted = recipient.enroll_native(&owner, &original).unwrap();
    assert_eq!(accepted["access"], "read_only");
    assert_eq!(accepted["delegate"], false);
    assert_eq!(accepted["sync_complete"], false);
    let local_id = &accepted["workspace"]["workspace"];
    let local = recipient.workspace(local_id);
    assert_eq!(local.label, "Local shared workspace", "recipient chooses a local alias");
    assert_eq!(local.routes, original.routes);
    {
        use triblespace::core::collection::selection::{sync_selection, Selection};
        let facts = recipient.config.node.lock().unwrap().as_mut().unwrap().config().unwrap().facts().unwrap();
        assert!(local.routes.values().all(|root| sync_selection(&facts, *root) == Selection::Selected), "enrollment bridges to the native selection register");
    }
    let selected = recipient.selection();
    assert!(local.routes.values().all(|root| selected.sync.contains(root)));
    assert!(recipient.admission(&local).iter().all(|value| *value == (true, false)));
    // Native evidence acquisition and local enrollment did not copy member data.
    assert!(!call(&recipient.dispatch, "goals_list", json!({"workspace":local_id})).unwrap().contains("Shared evidence"));
    owner.replicate_to(&recipient, &original);
    {
        let mut guard = recipient.config.node.lock().unwrap();
        let snapshot = guard.as_mut().unwrap().pile.snapshot().unwrap();
        let goals = local.routes[&faculties::schemas::compass::DEFAULT_SCOPE_ID];
        assert!(triblespace::core::collection::attached_to(&snapshot, goals).unwrap().is_empty());
    }
    assert!(!call(&recipient.dispatch, "goals_list", json!({"workspace":local_id})).unwrap().contains("Shared evidence"),
        "ordinary routed reads do not derive raw received foundations");
    recipient.reopen_node();
    assert!(recipient.run_node_maintenance(), "saved roles reconstruct first targets after reopen");
    assert!(call(&recipient.dispatch, "goals_list", json!({"workspace":local_id})).unwrap().contains("Shared evidence"));
    assert!(call(&recipient.dispatch, "goals_add", json!({"workspace":local_id,"title":"Denied write"})).is_err());
    assert!(call(&recipient.dispatch, "erp_review", json!({"workspace":local_id,"month":"2026-09"})).is_ok());
    assert!(call(&recipient.dispatch, "erp_account_add", json!({
        "workspace":local_id, "label":"Denied ERP write", "actor":format!("{:X}",genid().id),
    })).is_err());
    let proof_count = recipient.proofs();
    assert!(recipient.share(local_id, &third, "read_only", None).is_err());
    assert_eq!(recipient.proofs(), proof_count, "failed delegation publishes no proof");
    let repeated = recipient.enroll_pending(&original.anchor, &root_handles(&original), Some("Local shared workspace")).unwrap();
    assert_eq!(repeated["already_enrolled"], true);
    assert_eq!(repeated["workspace"]["workspace"], *local_id);
    assert_eq!(recipient.proofs(), proof_count);
    assert!(recipient.enroll_pending(&original.anchor, &root_handles(&original),
        Some("Different alias")).is_err(), "repeat cannot silently change a chosen alias");
}

#[test]
fn sharing_read_write_admits_authored_commit_and_opt_in_delegation_is_bounded() {
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let third = Fixture::new();
    let fourth = Fixture::new();
    let fifth = Fixture::new();
    let unrelated = owner.create("Private unrelated");
    let invoke_only = owner.create("Invoke-only read/write");
    let recipient_private = recipient.create("Recipient private");
    let recipient_private_routes = recipient.workspace(&recipient_private).routes;
    let settings = recipient.call("config_set_settings", json!({"observation":recipient.inspect()["observation"],
        "mcp_port":0,"maintenance_enabled":false})).unwrap()["settings"].clone();
    let runtime = recipient.inspect()["runtime"].clone();
    let key_bytes = std::fs::read(&recipient.config.binding.key).unwrap();
    let id = owner.create("Collaboration");
    let original = owner.workspace(&id);
    owner.share(&invoke_only, &recipient, "read_write", None).unwrap();
    let invoke_accept = recipient.enroll_native(&owner, &owner.workspace(&invoke_only)).unwrap();
    let invoke_id = &invoke_accept["workspace"]["workspace"];
    owner.repair_authority_to(&recipient, &owner.workspace(&invoke_only));
    assert!(recipient.admission(&recipient.workspace(invoke_id)).iter().all(|value| *value == (true, true)));
    assert!(recipient.share(invoke_id, &third, "read_only", None).is_err(), "WRITE invocation is not delegation");
    owner.share(&id, &recipient, "read_write", Some(true)).unwrap();
    let accepted = recipient.enroll_native(&owner, &original).unwrap();
    let local_id = &accepted["workspace"]["workspace"];
    let local = recipient.workspace(local_id);
    owner.repair_authority_to(&recipient, &original);
    assert_eq!(local.routes, original.routes);
    assert_eq!(recipient.workspace(&recipient_private).routes, recipient_private_routes);
    assert_eq!(recipient.inspect()["settings"], settings);
    assert_eq!(recipient.inspect()["runtime"], runtime);
    assert_eq!(recipient.inspect()["node_id"], hex::encode(recipient.config.binding.signer));
    assert_eq!(std::fs::read(&recipient.config.binding.key).unwrap(), key_bytes);
    assert!(recipient.admission(&local).iter().all(|value| *value == (true, true)));
    call(&recipient.dispatch, "goals_add", json!({"workspace":local_id,"title":"Recipient authored"})).unwrap();
    assert!(call(&recipient.dispatch, "goals_list", json!({"workspace":local_id})).unwrap().contains("Recipient authored"));
    // The grantor already persisted recipient evidence; an imported recipient
    // foundation is admitted without re-signing or copying a key.
    recipient.replicate_to(&owner, &local);
    assert!(!recipient.run_node_maintenance(), "maintenance stays disabled");
    assert!(!call(&owner.dispatch, "goals_list", json!({"workspace":id})).unwrap().contains("Recipient authored"));
    assert!(owner.run_node_maintenance());
    assert!(call(&owner.dispatch, "goals_list", json!({"workspace":id})).unwrap().contains("Recipient authored"));
    recipient.share(local_id, &third, "read_only", Some(true)).unwrap();
    let accepted_third = third.enroll_native(&recipient, &local).unwrap();
    let third_id = &accepted_third["workspace"]["workspace"];
    recipient.repair_authority_to(&third, &local);
    assert!(third.admission(&third.workspace(third_id)).iter().all(|value| *value == (true, false)));
    let before = third.proofs();
    assert!(third.share(third_id, &fourth, "read_write", Some(true)).is_err(), "cannot broaden actions");
    assert_eq!(third.proofs(), before, "denied WRITE leaves staged READ unpublished");
    third.share(third_id, &fourth, "read_only", None).unwrap();
    let final_accept = fourth.enroll_native(&third, &third.workspace(third_id)).unwrap();
    third.repair_authority_to(&fourth, &third.workspace(third_id));
    assert!(fourth.share(&final_accept["workspace"]["workspace"], &fifth, "read_only", None).is_err(), "invoke-only attenuation denies a new participant, not a directly authorized existing owner");
    let private_roots = owner.workspace(&unrelated).routes;
    let mut guard = recipient.config.node.lock().unwrap();
    let node = guard.as_mut().unwrap();
    let snapshot = node.pile.snapshot().unwrap();
    assert!(private_roots.values().all(|root| !snapshot.contains_blob(*root).unwrap()), "unrelated workspace not disclosed");
    let mut permitted_roots = original.routes.values().copied().collect::<Vec<_>>();
    permitted_roots.extend(owner.workspace(&invoke_only).routes.values().copied());
    assert!(snapshot.proofs().unwrap().all(|proof| {
        let resource = proof.unwrap().resource().into_bytes();
        permitted_roots.iter().any(|root| root.raw == resource)
    }));
}

#[test]
fn sharing_native_evidence_does_not_admit_a_different_recipient() {
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let wrong = Fixture::new();
    let id = owner.create("Recipient bound grants");
    let original = owner.workspace(&id);
    owner.share(&id, &recipient, "read_only", None).unwrap();
    owner.repair_authority_to(&recipient, &original);
    owner.publish_descriptors_to(&wrong, &original);
    // Even resident valid proofs and definitions for another endpoint cannot
    // grant this node native admission or make its pending enrollment valid.
    {
        use triblespace::core::repo::{CapabilityProofStore, transfer};
        let mut source = recipient.config.node.lock().unwrap();
        let snapshot = source.as_mut().unwrap().pile.snapshot().unwrap();
        let proofs = snapshot.proofs().unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        let mut target = wrong.config.node.lock().unwrap();
        let target = target.as_mut().unwrap();
        for proof in &proofs { target.pile.insert_proof(proof.clone()).unwrap(); }
        for copied in transfer(&snapshot, &mut target.pile,
            proofs.iter().flat_map(|proof| proof.blob_references())) { copied.unwrap(); }
        target.pile.flush().unwrap();
    }
    assert!(wrong.admission(&original).iter().all(|value| *value == (false, false)));
    assert_eq!(wrong.list_pending()["shares"], json!([]));
    let before = wrong.inspect();
    let proofs = wrong.proofs();
    assert!(wrong.enroll_pending(&original.anchor, &root_handles(&original), Some("Wrong recipient")).is_err());
    assert_eq!(wrong.inspect(), before);
    assert_eq!(wrong.proofs(), proofs);
    let mut invalid_subject = json!({"observation":owner.inspect()["observation"],"workspace":id,
        "recipient":"00".repeat(32),"access":"read_only"});
    assert!(owner.call("config_share_workspace", invalid_subject.clone()).is_err());
    invalid_subject["recipient"] = json!("/arbitrary/key/path");
    assert!(owner.call("config_share_workspace", invalid_subject).is_err());
}

#[test]
fn sharing_freezes_current_bundle_and_never_resurrects_or_overwrites_enrollment() {
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let id = owner.create("First revision");
    let extra = owner.create("Future roots");
    let original = owner.workspace(&id);
    owner.share(&id, &recipient, "read_only", None).unwrap();
    let mut replacement = owner.workspace(&extra);
    replacement.anchor = original.anchor;
    let mut guard = owner.config.node.lock().unwrap();
    let node = guard.as_mut().unwrap();
    let view = node.config().unwrap();
    node.put_workspace(&view, &replacement).unwrap();
    drop(guard);
    assert!(owner.share(&id, &recipient, "read_only", None).is_err(), "old revision cannot issue fresh grants");
    let accepted = recipient.enroll_native(&owner, &original).unwrap();
    let local_id = &accepted["workspace"]["workspace"];
    assert_eq!(recipient.workspace(local_id).routes, original.routes, "issued grants cover the original roots, never future roots");
    let before = recipient.inspect();
    let key_before = std::fs::read(&recipient.config.binding.key).unwrap();
    recipient.call("config_remove_workspace", json!({"observation":before["observation"],"workspace":local_id})).unwrap();
    let after = recipient.inspect();
    assert!(recipient.enroll_pending(&original.anchor, &root_handles(&original), Some("Local shared workspace")).is_err(), "repeat cannot resurrect withdrawn workspace");
    assert_eq!(after, recipient.inspect());
    assert_eq!(after["node_id"], before["node_id"]);
    assert_eq!(after["settings"], before["settings"]);
    assert_eq!(after["runtime"], before["runtime"]);
    assert_eq!(key_before, std::fs::read(&recipient.config.binding.key).unwrap());
    assert_eq!(after["workspaces"], json!([]));
    assert!(call(&recipient.dispatch, "goals_list", json!({})).is_err(), "no global default after accepting");
}

#[test]
fn sharing_uses_independent_quorum_paths_and_ignores_unavailable_future_policy() {
    use ed25519_dalek::SigningKey;
    use triblespace::core::capability::{capability_action, capability_delegate_action, policy};
    use triblespace::core::collection::{AdmissionPolicy, Collection, CollectionPolicy, ACTION_READ, records};
    use triblespace::core::metadata::MetaDescribe;
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let second_root = SigningKey::from_bytes(&[91; 32]);
    let mut external = MemoryRepo::default();
    let future = external.put::<blobencodings::SimpleArchive, _>(
        entity! { capability_action: genid().id }.facts().clone(),
    ).unwrap();
    let mut guard = owner.config.node.lock().unwrap();
    let node = guard.as_mut().unwrap();
    let signer = node.writer.place();
    let read = AdmissionPolicy::quorum([signer, second_root.verifying_key()], 2, None).unwrap();
    let ordinary = CollectionPolicy::new(read, AdmissionPolicy::direct(signer));
    let collection: Collection<blobencodings::SimpleArchive> = node.pile.register_collection(entity! {
        metadata::tag: records::KIND_COLLECTION_DESCRIPTOR,
        records::collection_name: "Two independent roots",
        records::collection_representation*: <blobencodings::SimpleArchive as MetaDescribe>::describe(),
        policy::resource_policy*: ordinary.fragment() + AdmissionPolicy::direct(signer).binding(future),
    }).unwrap();
    assert!(!node.pile.snapshot().unwrap().contains_blob(future).unwrap());
    let grant = node.pile.put::<blobencodings::SimpleArchive, _>(entity! {
        capability_action: ACTION_READ, capability_delegate_action: ACTION_READ,
    }.facts().clone()).unwrap();
    triblespace::core::collection::grant_collection_capability(
        &mut node.pile, collection.handle(), grant, &second_root, signer,
    ).unwrap();
    let role = workspace::roles().into_iter().find(|(_, name)| *name == "compass").unwrap().0;
    let mut value = Workspace::new("Quorum workspace");
    value.routes.insert(role, collection.handle());
    let view = node.config().unwrap();
    let id = node.put_workspace(&view, &value).unwrap();
    drop(guard);
    let id = json!(format!("{id:X}"));
    owner.share(&id, &recipient, "read_only", None).unwrap();
    owner.repair_authority_to(&recipient, &value);
    owner.publish_descriptors_to(&recipient, &value);
    let accepted = recipient.call("config_create_workspace", json!({
        "observation":recipient.inspect()["observation"], "label":"Local quorum",
        "routes":[{"role":"compass","root":format!("blake3:{}", hex::encode(collection.handle().raw))}]})).unwrap();
    let local = recipient.workspace(&accepted["workspace"]);
    assert_eq!(local.routes, value.routes);
    assert_eq!(recipient.admission(&local), [(true, false)]);
    let mut guard = recipient.config.node.lock().unwrap();
    let node = guard.as_mut().unwrap();
    let snapshot = node.pile.snapshot().unwrap();
    assert_eq!(snapshot.proofs().unwrap().filter(|proof| proof.as_ref().unwrap().leaf_key() == node.writer.place()).count(),
        2, "two recipient-bound rooted paths; native AUTH also retains the issuer's parent proof");
}

#[test]
fn sharing_counts_distinct_resident_roots_for_each_policy_until_invocation_is_admitted() {
    use triblespace::core::capability::{capability_action, capability_delegate_action, policy};
    use triblespace::core::collection::{ACTION_READ, AdmissionPolicy, Collection, CollectionPolicy, records};
    use triblespace::core::repo::{CapabilityProofStore, transfer};

    let first = Fixture::new();
    let second = Fixture::new();
    let other = Fixture::new();
    let recipient = Fixture::new();
    let key = |fixture: &Fixture| VerifyingKey::from_bytes(&fixture.config.binding.signer).unwrap();
    let (a, b, c) = (key(&first), key(&second), key(&other));
    let spare = ed25519_dalek::SigningKey::from_bytes(&[49; 32]).verifying_key();
    let write_only_root = ed25519_dalek::SigningKey::from_bytes(&[89; 32]);
    let role = workspace::roles().into_iter().find(|(_, name)| *name == "compass").unwrap().0;
    let anchor = genid().id;
    let policy = CollectionPolicy::new(
        AdmissionPolicy::quorum([a, b, spare], 2, None).unwrap(),
        AdmissionPolicy::quorum([a, b, c, write_only_root.verifying_key()], 1, None).unwrap(),
    ).with_capability(
        entity! { capability_action: ACTION_READ },
        AdmissionPolicy::quorum([c, spare], 2, None).unwrap(),
    );

    // Register the same public descriptor on each fixture, as if acquired
    // natively. All three signers can bind it through their own WRITE access.
    let bind = |fixture: &Fixture| {
        let root = {
            let mut guard = fixture.config.node.lock().unwrap();
            let node = guard.as_mut().unwrap();
            let collection: Collection<blobencodings::SimpleArchive> = node.pile.register_collection(entity! {
                metadata::tag*: [records::KIND_COLLECTION_DESCRIPTOR, anchor],
                records::collection_name: "Council",
                records::collection_representation*: <blobencodings::SimpleArchive as triblespace::core::metadata::MetaDescribe>::describe(),
                attrs::collection_role: role,
                policy::resource_policy*: policy.fragment(),
            }).unwrap();
            collection.handle()
        };
        let label = format!("Council {}", hex::encode(fixture.config.binding.signer));
        let workspace = fixture.call("config_create_workspace", json!({
            "observation":fixture.inspect()["observation"], "label":label,
            "routes":[{"role":"compass", "root":format!("blake3:{}", hex::encode(root.raw))}],
        })).unwrap();
        (workspace["workspace"].clone(), root)
    };
    let (first_id, root) = bind(&first);
    let (second_id, second_root) = bind(&second);
    let (other_id, other_root) = bind(&other);
    assert_eq!((second_root, other_root), (root, root));
    first.publish_descriptors_to(&recipient, &first.workspace(&first_id));

    // Native resource participants can acquire proofs before they have
    // collection READ. Transfer only this resource's exact evidence.
    let acquire = |source: &Fixture, target: &Fixture| {
        let mut guard = source.config.node.lock().unwrap();
        let snapshot = guard.as_mut().unwrap().pile.snapshot().unwrap();
        let mut guard = target.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        for proof in snapshot.proofs().unwrap() {
            let proof = proof.unwrap();
            if proof.resource().into_bytes() != root.raw {
                continue;
            }
            for copied in transfer(&snapshot, &mut node.pile, proof.blob_references()) { copied.unwrap(); }
            node.pile.insert_proof(proof).unwrap();
        }
        node.pile.flush().unwrap();
    };
    let counts = |action: &Value| {
        let mut counts = BTreeMap::new();
        for alternative in action["alternatives"].as_array().unwrap() {
            let roots = alternative["roots"].as_array().unwrap();
            assert_eq!(alternative["threshold"], 2);
            assert_eq!(alternative["contributing_roots"].as_array().unwrap().len() as u64,
                alternative["have"].as_u64().unwrap());
            counts.insert(roots.len(), alternative["have"].as_u64().unwrap());
        }
        counts
    };
    let pending = first.share(&first_id, &recipient, "read_write", Some(true)).unwrap();
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending["collections"][0]["write"]["admitted"], true);
    assert_eq!(counts(&pending["collections"][0]["read"]), BTreeMap::from([(2, 0), (3, 1)]));
    let before = first.proofs();
    assert_eq!(first.share(&first_id, &recipient, "read_write", Some(true)).unwrap(), pending);
    assert_eq!(first.proofs(), before);

    // A configured subject supplies its own quorum share. Repeating an
    // invite to itself must not grow a chain of identical self-delegations.
    let own = first.share(&first_id, &first, "read_only", Some(true)).unwrap();
    assert_eq!(counts(&own["collections"][0]["read"]), BTreeMap::from([(2, 0), (3, 1)]));
    let own_proofs = first.proofs();
    assert_eq!(first.share(&first_id, &first, "read_only", Some(true)).unwrap(), own);
    assert_eq!(first.proofs(), own_proofs);

    // A different signed path from the same trust root is still one share.
    first.share(&first_id, &recipient, "read_only", None).unwrap();
    acquire(&first, &recipient);
    let observed = recipient.list_pending();
    let row = &observed["shares"][0]["collections"][0];
    assert_eq!(counts(&row["admission"]["read"]), BTreeMap::from([(2, 0), (3, 1)]));
    assert_eq!(row["admitted"], json!({"read":false,"write":true}));
    assert_eq!(recipient.admission(&first.workspace(&first_id)), [(false, true)]);

    acquire(&first, &other);
    let other_share = other.share(&other_id, &recipient, "read_only", None).unwrap();
    assert_eq!(other_share["status"], "pending", "alternatives cannot pool votes");
    assert_eq!(counts(&other_share["collections"][0]["read"]), BTreeMap::from([(2, 1), (3, 1)]));
    acquire(&other, &second);
    let complete = second.share(&second_id, &recipient, "read_only", None).unwrap();
    assert_eq!(complete["status"], "admitted");
    let read = &complete["collections"][0]["read"];
    assert_eq!(counts(read), BTreeMap::from([(2, 1), (3, 2)]));
    for alternative in read["alternatives"].as_array().unwrap() {
        let expected: BTreeSet<_> = if alternative["roots"].as_array().unwrap().len() == 3 {
            [a, b].into_iter().map(|key| hex::encode(key.as_bytes())).collect()
        } else {
            BTreeSet::from([hex::encode(c.as_bytes())])
        };
        let actual: BTreeSet<String> = serde_json::from_value(alternative["contributing_roots"].clone()).unwrap();
        assert_eq!(actual, expected);
    }
    acquire(&second, &recipient);
    let row = &recipient.list_pending()["shares"][0]["collections"][0];
    assert_eq!(row["admitted"], json!({"read":true,"write":true}));
    assert_eq!(recipient.admission(&first.workspace(&first_id)), [(true, true)]);

    // Only a has given this recipient a delegable share. Onward sharing
    // contributes a's READ vote only, despite this node's full invocation.
    let onward = Fixture::new();
    let recipient_binding = recipient.call("config_create_workspace", json!({
        "observation":recipient.inspect()["observation"], "label":"Council member",
        "routes":[{"role":"compass", "root":format!("blake3:{}", hex::encode(root.raw))}],
    })).unwrap();
    let partial = recipient.share(&recipient_binding["workspace"], &onward, "read_only", None).unwrap();
    assert_eq!(partial["status"], "pending");
    assert_eq!(counts(&partial["collections"][0]["read"]), BTreeMap::from([(2, 0), (3, 1)]));

    // A valid signed/delegable READ definition rooted outside both READ
    // policies cannot contribute. Resident votes already admitting the
    // invitee cannot authorize an unrelated signer to issue a share.
    let stranger = Fixture::new();
    first.publish_descriptors_to(&stranger, &first.workspace(&first_id));
    acquire(&second, &stranger);
    let stranger_id = stranger.put_local_workspace("Known council", first.workspace(&first_id).routes);
    {
        let mut guard = stranger.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let handle = node.pile.put::<blobencodings::SimpleArchive, _>(entity! {
            capability_action: ACTION_READ, capability_delegate_action: ACTION_READ,
        }.facts().clone()).unwrap();
        node.pile.insert_proof(triblespace::core::capability::CapabilityProof::new(
            root.into(), &write_only_root, handle, key(&stranger),
        )).unwrap();
    }
    let before = stranger.proofs();
    assert!(stranger.share(&json!(format!("{stranger_id:X}")), &recipient, "read_only", None).is_err());
    assert_eq!(stranger.proofs(), before);
}

#[test]
fn zero_workspaces_bootstrap_without_paths_keys_tokens_or_grants() {
    let f = Fixture::new();
    let before = f.inspect();
    assert_eq!(before["workspaces"], json!([]));
    assert_eq!(before["node_id"], hex::encode(f.config.binding.signer));
    let encoded = before.to_string();
    assert!(!encoded.contains(f.config.binding.key.to_str().unwrap()));
    assert!(!encoded.contains(f.config.binding.pile.to_str().unwrap()));
    let key = triblespace::core::signing_key_file::load_existing(&f.config.binding.key).unwrap();
    assert!(!encoded.contains(&hex::encode(key.to_bytes())));
    assert!(!encoded.contains("token"));
    let view = f
        .config
        .node
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .config()
        .unwrap();
    for member in view.observed.support().unwrap().members() {
        assert!(
            !encoded.contains(&hex::encode(member.raw)),
            "no Config blob bearer handles"
        );
    }
    let proofs = f.proofs();
    let id = f.create("First");
    assert_eq!(
        f.proofs(),
        proofs,
        "workspace creation issues no sharing grant"
    );
    assert!(call(&f.dispatch, "goals_list", json!({})).is_err());
    call(
        &f.dispatch,
        "goals_add",
        json!({"workspace":id,"title":"first task"}),
    )
    .unwrap();
    assert!(
        call(&f.dispatch, "goals_list", json!({"workspace":id}))
            .unwrap()
            .contains("first task")
    );
    assert_eq!(f.inspect()["workspaces"][0]["workspace"], id);
    for tool in f.config.tools() {
        let schema: Value = serde_json::from_str(tool.input_schema).unwrap();
        assert_eq!(schema["additionalProperties"], false);
        for forbidden in ["key", "token", "path", "pile", "secret"] {
            assert!(schema["properties"].get(forbidden).is_none());
        }
    }
}

#[test]
fn missing_label_is_redacted_and_arrival_invalidates_stateless_observation() {
    let f = Fixture::new();
    let mut source = MemoryRepo::default();
    let label = source
        .put::<blobencodings::UTF8String, _>("Arrived later")
        .unwrap();
    let item = genid();
    f.annotate(
        entity! { &item @ metadata::tag:attrs::WORKSPACE, config::anchor:item.id,
        attrs::enrolled:true, metadata::name:label },
    );
    let before = f.inspect();
    assert_eq!(before["unavailable"].as_array().unwrap().len(), 1);
    assert!(!before.to_string().contains(&hex::encode(label.raw)));
    assert!(
        !call(&f.dispatch, "list_workspaces", json!({}))
            .unwrap()
            .contains(&hex::encode(label.raw))
    );
    let error = call(
        &f.dispatch,
        "goals_list",
        json!({"workspace":format!("{:X}",item.id)}),
    )
    .unwrap_err();
    assert!(!format!("{error:#}").contains(&hex::encode(label.raw)));
    {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        node.pile
            .put::<blobencodings::UTF8String, _>("Arrived later")
            .unwrap();
        node.pile.flush().unwrap();
    }
    let bytes = std::fs::read(&f.config.binding.pile).unwrap();
    let error = f
        .call(
            "config_remove_workspace",
            json!({"observation":before["observation"],"workspace":format!("{:X}",item.id)}),
        )
        .unwrap_err();
    assert!(error.to_string().contains("changed since inspection"));
    assert_eq!(std::fs::read(&f.config.binding.pile).unwrap(), bytes);
    assert_ne!(f.inspect()["observation"], before["observation"]);
}

#[test]
fn missing_config_payload_error_never_exposes_a_bearer_handle() {
    let f = Fixture::new();
    let handle = {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let mut source = MemoryRepo::default();
        let commit = source
            .commit(
                node.config,
                &node.writer.compat_signer().unwrap(),
                entity! {
                    config::anchor:attrs::NODE_SETTINGS,attrs::mcp_port:0_u16,
                    attrs::maintenance_enabled:false,
                },
            )
            .unwrap();
        node.pile.insert(CollectionRecord::Commit(commit)).unwrap();
        commit.data()
    };
    let error = f.call("config_inspect", json!({})).unwrap_err();
    assert!(error.to_string().contains("configuration is unavailable"));
    assert!(!format!("{error:#}").contains(&hex::encode(handle.raw)));
    let error = call(&f.dispatch, "list_workspaces", json!({})).unwrap_err();
    assert!(!format!("{error:#}").contains(&hex::encode(handle.raw)));
}

#[test]
fn stale_invalid_edits_append_nothing_and_old_revisions_never_retarget() {
    let f = Fixture::new();
    let old = f.inspect()["observation"].clone();
    let id = f.create("Before");
    let before = std::fs::read(&f.config.binding.pile).unwrap();
    assert!(
        f.call(
            "config_edit_workspace",
            json!({"observation":old,"workspace":id,"label":"stale"})
        )
        .is_err()
    );
    let observation = f.inspect()["observation"].clone();
    for args in [
        json!({"observation":observation,"workspace":id,"label":" "}),
        json!({"observation":observation,"workspace":"Before","label":"invalid"}),
        json!({"observation":observation,"workspace":id,"routes":[]}),
        json!({"observation":observation,"workspace":id,"key":"untrusted"}),
    ] {
        assert!(f.call("config_edit_workspace", args).is_err());
    }
    assert_eq!(std::fs::read(&f.config.binding.pile).unwrap(), before);
    let next = f
        .call(
            "config_edit_workspace",
            json!({"observation":observation,"workspace":id,"label":"After"}),
        )
        .unwrap()["workspace"]
        .clone();
    assert_ne!(next, id);
    assert!(call(&f.dispatch, "goals_list", json!({"workspace":id})).is_err());
    call(&f.dispatch, "goals_list", json!({"workspace":next})).unwrap();
    let proofs = f.proofs();
    f.call(
        "config_remove_workspace",
        json!({"observation":f.inspect()["observation"],"workspace":next}),
    )
    .unwrap();
    assert!(call(&f.dispatch, "goals_list", json!({"workspace":next})).is_err());
    assert_eq!(f.inspect()["workspaces"], json!([]));
    assert_eq!(f.proofs(), proofs);
}

#[test]
fn existing_roots_use_explicit_roles_admission_and_never_grant_access() {
    let f = Fixture::new();
    let first = f.create("Origin");
    let inspected = f.inspect();
    let roles = inspected["workspaces"][0]["roles"].as_array().unwrap();
    let root = roles.iter().find(|role| role["role"] == "compass").unwrap()["root"].clone();
    let listed = f.call("config_list_collections", json!({})).unwrap();
    assert!(
        listed["collections"]
            .as_array()
            .unwrap()
            .iter()
            .any(|choice| choice["root"] == root
                && choice["read"] == true
                && choice["write"] == true)
    );
    let proofs = f.proofs();
    let shared = f.call("config_create_workspace",json!({"observation":inspected["observation"],"label":"Same goals","routes":[{"role":"compass","root":root}]})).unwrap()["workspace"].clone();
    call(
        &f.dispatch,
        "goals_add",
        json!({"workspace":shared,"title":"same exact root"}),
    )
    .unwrap();
    assert!(
        call(&f.dispatch, "goals_list", json!({"workspace":first}))
            .unwrap()
            .contains("same exact root")
    );
    assert!(call(&f.dispatch, "knowledge_list", json!({"workspace":shared})).is_err());
    assert_eq!(f.proofs(), proofs);
    let denied = {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let stranger = ed25519_dalek::SigningKey::from_bytes(&[72; 32]).verifying_key();
        let collection = node
            .pile
            .collection(
                "not yours",
                faculties::collection_names::private_policy(stranger),
            )
            .unwrap();
        node.pile.flush().unwrap();
        format!("blake3:{}", hex::encode(collection.handle().raw))
    };
    let before = std::fs::read(&f.config.binding.pile).unwrap();
    assert!(f.call("config_create_workspace",json!({"observation":f.inspect()["observation"],"label":"Denied","routes":[{"role":"compass","root":denied}]})).is_err());
    assert_eq!(std::fs::read(&f.config.binding.pile).unwrap(), before);
}

#[test]
fn settings_conflicts_are_inspected_and_explicitly_reconciled() {
    let f = Fixture::new();
    for port in [12123_u16, 12124] {
        f.annotate(
            entity! { config::anchor:attrs::NODE_SETTINGS, attrs::mcp_port:port,
            attrs::maintenance_enabled:false },
        );
    }
    let inspected = f.inspect();
    assert!(inspected["settings"].is_null());
    assert!(
        inspected["settings_problem"]
            .as_str()
            .unwrap()
            .contains("conflicting")
    );
    assert_eq!(inspected["settings_revisions"].as_array().unwrap().len(), 2);
    let before = std::fs::read(&f.config.binding.pile).unwrap();
    let mut args = json!({"observation":inspected["observation"],"mcp_port":0,"maintenance_enabled":true,"peers":["invalid"]});
    assert!(f.call("config_set_settings", args.clone()).is_err());
    assert_eq!(std::fs::read(&f.config.binding.pile).unwrap(), before);
    args["peers"] = json!([]);
    assert!(f.call("config_set_settings", args.clone()).is_err(), "removed peer fields are unsupported, not accepted as no-ops");
    assert_eq!(std::fs::read(&f.config.binding.pile).unwrap(), before);
    args.as_object_mut().unwrap().remove("peers");
    args["sync_enabled"] = json!(false);
    assert!(f.call("config_set_settings", args.clone()).is_err());
    args.as_object_mut().unwrap().remove("sync_enabled");
    let saved = f.call("config_set_settings", args.clone()).unwrap();
    assert_eq!(saved["mcp_url"], "http://127.0.0.1:41773/");
    assert_eq!(saved["port_restart_required"], true);
    let now = f.inspect();
    assert!(now["settings_problem"].is_null());
    assert!(now["settings"].get("sync_enabled").is_none());
    assert_eq!(now["settings"]["maintenance_enabled"], true);
    assert!(now["settings"].get("peers").is_none());
    assert!(
        f.call("config_set_settings", args).is_err(),
        "stale complete settings rejected"
    );
}

#[test]
fn set_settings_states_keeps_clears_and_refuses_relays() {
    let f = Fixture::new();
    let default = json!(["https://bootstrap.erlkonig.ai/"]);
    let inspected = f.inspect();
    assert!(
        inspected["settings"]["relays"].is_null(),
        "unset by default"
    );
    assert_eq!(inspected["settings"]["effective_relays"], default);
    // A list round-trips through the store, normalized and as a set.
    let listed = json!(["https://relay-a.example/", "https://relay-b.example/"]);
    let saved = f
        .call(
            "config_set_settings",
            json!({"observation":inspected["observation"],
            "mcp_port":0, "maintenance_enabled":false,
            "relays":["https://relay-b.example", " https://relay-a.example/ "]}),
        )
        .unwrap();
    assert_eq!(saved["settings"]["relays"], listed);
    let now = f.inspect();
    assert_eq!(now["settings"]["relays"], listed);
    assert_eq!(now["settings"]["effective_relays"], listed);
    let revision = &now["settings_revisions"][0];
    assert_eq!(revision["relays_explicit"], true);
    assert_eq!(revision["relays"].as_array().unwrap().len(), 2);
    // Leaving relays out keeps the observed setting.
    f.call(
        "config_set_settings",
        json!({"observation":now["observation"],
        "mcp_port":0, "maintenance_enabled":true}),
    )
    .unwrap();
    let now = f.inspect();
    assert_eq!(now["settings"]["maintenance_enabled"], true);
    assert_eq!(now["settings"]["relays"], listed);
    // An invalid URL refuses the whole edit and appends nothing.
    let before = std::fs::read(&f.config.binding.pile).unwrap();
    for bad in [
        json!(["https://relay-a.example/", "not a url"]),
        json!(["ftp://relay.example/"]),
        json!("https://relay-a.example/"),
        json!([7]),
    ] {
        let refused = f.call(
            "config_set_settings",
            json!({"observation":now["observation"],
            "mcp_port":0, "maintenance_enabled":false, "relays":bad}),
        );
        assert!(refused.is_err(), "{bad} must be refused");
        assert_eq!(std::fs::read(&f.config.binding.pile).unwrap(), before);
    }
    let message = f
        .call(
            "config_set_settings",
            json!({"observation":now["observation"],
            "mcp_port":0, "maintenance_enabled":false, "relays":["not a url"]}),
        )
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("relay") && message.contains("not a url"),
        "{message}"
    );
    // An empty list turns relays off explicitly.
    f.call(
        "config_set_settings",
        json!({"observation":now["observation"],
        "mcp_port":0, "maintenance_enabled":false, "relays":[]}),
    )
    .unwrap();
    let now = f.inspect();
    assert_eq!(now["settings"]["relays"], json!([]));
    assert_eq!(now["settings"]["effective_relays"], json!([]));
    assert_eq!(now["settings_revisions"][0]["relays_explicit"], true);
    // null clears the choice back to the app default.
    f.call(
        "config_set_settings",
        json!({"observation":now["observation"],
        "mcp_port":0, "maintenance_enabled":false, "relays":null}),
    )
    .unwrap();
    let now = f.inspect();
    assert!(now["settings"]["relays"].is_null());
    assert_eq!(now["settings"]["effective_relays"], default);
    assert_eq!(now["settings_revisions"][0]["relays_explicit"], false);
}

#[test]
fn omitted_relays_reconcile_port_forks_only_when_their_relays_agree() {
    let f = Fixture::new();
    for port in [12123_u16, 12124] {
        f.annotate(
            entity! { config::anchor:attrs::NODE_SETTINGS, attrs::mcp_port:port,
            attrs::maintenance_enabled:false, attrs::relays_explicit:true },
        );
    }
    let inspected = f.inspect();
    assert!(inspected["settings"].is_null());
    f.call(
        "config_set_settings",
        json!({"observation":inspected["observation"],
        "mcp_port":0, "maintenance_enabled":false}),
    )
    .unwrap();
    assert_eq!(
        f.inspect()["settings"]["relays"],
        json!([]),
        "agreed explicit-empty kept"
    );

    let f = Fixture::new();
    f.annotate(
        entity! { config::anchor:attrs::NODE_SETTINGS, attrs::mcp_port:12123_u16,
        attrs::maintenance_enabled:false },
    );
    f.annotate(
        entity! { config::anchor:attrs::NODE_SETTINGS, attrs::mcp_port:12124_u16,
        attrs::maintenance_enabled:false, attrs::relays_explicit:true },
    );
    let inspected = f.inspect();
    let args =
        json!({"observation":inspected["observation"], "mcp_port":0, "maintenance_enabled":false});
    let error = f
        .call("config_set_settings", args.clone())
        .unwrap_err()
        .to_string();
    assert!(error.contains("disagree on relays"), "{error}");
    let mut args = args;
    args["relays"] = Value::Null;
    f.call("config_set_settings", args).unwrap();
    assert!(f.inspect()["settings"]["relays"].is_null());
}

#[test]
fn conflicting_workspace_is_not_edited_and_exact_withdrawal_stays_available() {
    let f = Fixture::new();
    let workspace = f.create("Before");
    let id = revision(workspace.as_str().unwrap()).unwrap();
    let anchor = f
        .config
        .node
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .config()
        .unwrap()
        .workspace(id)
        .unwrap()
        .unwrap()
        .anchor;
    f.annotate(
        entity! { metadata::tag:attrs::WORKSPACE, config::anchor:anchor,
        attrs::enrolled:true, metadata::name:"Concurrent" },
    );
    let inspected = f.inspect();
    let history = f.call("config_workspace_history", json!({})).unwrap();
    let states = history["active_config"].as_array().unwrap();
    assert_eq!(states.len(), 2);
    assert!(states.iter().all(|row| row["head"] == true && row["anchor"] == format!("{anchor:X}")));
    assert_eq!(inspected["unavailable"].as_array().unwrap().len(), 2);
    assert!(
        f.call(
            "config_edit_workspace",
            json!({"observation":inspected["observation"],"workspace":workspace,"label":"guess"})
        )
        .is_err()
    );
    f.call(
        "config_remove_workspace",
        json!({"observation":inspected["observation"],"workspace":workspace}),
    )
    .unwrap();
    let now = f.inspect();
    assert_eq!(
        now["unavailable"].as_array().unwrap().len(),
        1,
        "withdrawal does not elect another fork"
    );
}

#[test]
fn independent_concurrent_clients_never_share_a_workspace_selection() {
    let f = Fixture::new();
    let a = f.create("A");
    let b = f.create("B");
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let workers = [(a.clone(), "only alpha"), (b.clone(), "only beta")]
        .into_iter()
        .map(|(workspace, title)| {
            let node = f.config.node.clone();
            let binding = f.config.binding.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let dispatch = WorkspaceDispatch::new(binding, move || {
                    node.lock().unwrap().as_mut().unwrap().config()
                })
                .unwrap();
                barrier.wait();
                call(
                    &dispatch,
                    "goals_add",
                    json!({"workspace":workspace,"title":title}),
                )
                .unwrap();
                dispatch.close().unwrap();
            })
        })
        .collect::<Vec<_>>();
    for worker in workers {
        worker.join().unwrap();
    }
    let a = call(&f.dispatch, "goals_list", json!({"workspace":a})).unwrap();
    let b = call(&f.dispatch, "goals_list", json!({"workspace":b})).unwrap();
    assert!(a.contains("only alpha") && !a.contains("only beta"));
    assert!(b.contains("only beta") && !b.contains("only alpha"));
}

#[test]
fn native_grants_list_by_workspace_anchor_and_enroll_without_bootstrap() {
    use triblespace::core::collection::selection::{Selection, sync_selection};
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let owner_id = hex::encode(owner.config.binding.signer);
    let a = owner.create("Shared research");
    let b = owner.create("Collaboration");
    let original_a = owner.workspace(&a);
    let original_b = owner.workspace(&b);
    let empty = recipient.list_pending();
    assert_eq!(empty["shares"], json!([]));
    assert_eq!(empty["ungrouped"], json!([]));
    assert_eq!(empty["sync_memory_pending"], json!([]));
    owner.share(&a, &recipient, "read_only", None).unwrap();
    owner.share(&b, &recipient, "read_write", Some(true)).unwrap();
    // Native grant exchange lands proofs and fetches their definitions; the
    // descriptors arrive separately through sync or repair.
    owner.repair_authority_to(&recipient, &original_a);
    owner.repair_authority_to(&recipient, &original_b);
    let before = recipient.inspect();
    let pile_before = std::fs::read(&recipient.config.binding.pile).unwrap();
    let pending = recipient.list_pending();
    assert_eq!(pending["shares"], json!([]), "no descriptor, no anchor, no group");
    let ungrouped = pending["ungrouped"].as_array().unwrap();
    assert_eq!(ungrouped.len(), original_a.routes.len() + original_b.routes.len());
    for row in ungrouped {
        assert_eq!(row["descriptor"], "pending");
        assert!(row["name"].is_null() && row["role"].is_null() && row["admitted"].is_null(), "nothing invented: {row}");
        assert_eq!(row["issuers"], json!([&owner_id]));
        assert_eq!(row["claimed"]["read"], true);
        assert_eq!(row["claimed"]["definitions_pending"], 0);
    }
    let roots = |workspace: &Workspace| workspace.routes.values()
        .map(|root| json!(format!("blake3:{}", hex::encode(root.raw)))).collect::<Vec<_>>();
    assert!(ungrouped.iter().filter(|row| roots(&original_a).contains(&row["root"]))
        .all(|row| row["claimed"]["write"] == false && row["claimed"]["delegate"] == false));
    assert!(ungrouped.iter().filter(|row| roots(&original_b).contains(&row["root"]))
        .all(|row| row["claimed"]["write"] == true && row["claimed"]["delegate"] == true));
    assert_eq!(before, recipient.inspect(), "listing has no Config mutation");
    assert_eq!(pile_before, std::fs::read(&recipient.config.binding.pile).unwrap(), "listing imports nothing");
    assert!(recipient.enroll_pending(&original_a.anchor, &root_handles(&original_a), Some("Too early")).is_err(), "descriptor-pending roots carry no anchor to enroll");
    assert_eq!(before, recipient.inspect());
    owner.publish_descriptors_to(&recipient, &original_a);
    owner.publish_descriptors_to(&recipient, &original_b);
    let pending = recipient.list_pending();
    assert_eq!(pending["ungrouped"], json!([]));
    let shares = pending["shares"].as_array().unwrap();
    assert_eq!(shares.len(), 2);
    let share_of = |workspace: &Workspace| shares.iter()
        .find(|share| share["anchor"] == format!("{:X}", workspace.anchor)).unwrap().clone();
    let share_a = share_of(&original_a);
    assert!(share_a["collections"].as_array().unwrap().iter().any(|row|
        row["role"] == "compass" && row["role_source"] == "declared"));
    assert_eq!(share_a["label"], "Shared research");
    assert_eq!(share_a["claimed_access"], "read_only");
    assert_eq!(share_a["claimed_delegate"], false);
    assert_eq!(share_a["admitted_access"], "read_only");
    assert_eq!(share_a["admitted_any"], true);
    assert_eq!(share_a["enrollable"], true);
    assert_eq!(share_a["local_workspace"], "none");
    assert_eq!(share_a["issuers"], json!([&owner_id]));
    let listed: std::collections::BTreeSet<(String, String)> = share_a["collections"].as_array().unwrap().iter().map(|row| {
        assert_eq!(row["descriptor"], "resident");
        assert_eq!(row["role_source"], "declared");
        assert_eq!(row["admitted"], json!({"read":true,"write":false}));
        assert_eq!(row["name"], format!("Shared research · {}", row["role"].as_str().unwrap()));
        (row["role_id"].as_str().unwrap().to_owned(), row["root"].as_str().unwrap().to_owned())
    }).collect();
    let expected: std::collections::BTreeSet<(String, String)> = original_a.routes.iter()
        .map(|(role, root)| (format!("{role:X}"), format!("blake3:{}", hex::encode(root.raw)))).collect();
    assert_eq!(listed, expected, "grouped roots are exactly the shared bundle");
    let share_b = share_of(&original_b);
    assert_eq!(share_b["label"], "Collaboration");
    assert_eq!(share_b["claimed_access"], "read_write");
    assert_eq!(share_b["claimed_delegate"], true);
    assert_eq!(share_b["admitted_access"], "read_write");
    let accepted = recipient.enroll_pending(&original_a.anchor, &recipient.shown_roots(&original_a.anchor), Some("Local research")).unwrap();
    assert_eq!(accepted["already_enrolled"], false);
    assert_eq!(accepted["access"], "read_only");
    assert_eq!(accepted["sync_complete"], false);
    let local_id = &accepted["workspace"]["workspace"];
    let local = recipient.workspace(local_id);
    assert_eq!(local.label, "Local research", "recipient chooses a local alias");
    assert_eq!(local.routes, original_a.routes);
    assert_eq!(local.anchor, original_a.anchor);
    {
        let facts = recipient.config.node.lock().unwrap().as_mut().unwrap().config().unwrap().facts().unwrap();
        assert!(local.routes.values().all(|root| sync_selection(&facts, *root) == Selection::Selected), "enrollment selects the roots for native sync");
    }
    assert!(recipient.admission(&local).iter().all(|value| *value == (true, false)));
    assert_eq!(recipient.inspect()["workspaces"].as_array().unwrap().len(), 1);
    let pending = recipient.list_pending();
    assert_eq!(pending["shares"].as_array().unwrap().len(), 1, "enrolled roots leave the prompt");
    assert_eq!(pending["shares"][0]["anchor"], format!("{:X}", original_b.anchor));
    let proofs = recipient.proofs();
    let repeated = recipient.enroll_pending(&original_a.anchor, &root_handles(&original_a), Some("Local research")).unwrap();
    assert_eq!(repeated["already_enrolled"], true);
    assert_eq!(repeated["workspace"]["workspace"], *local_id);
    assert_eq!(recipient.proofs(), proofs);
    assert!(recipient.enroll_pending(&original_a.anchor, &root_handles(&original_a), Some("Different alias")).is_err(), "repeat cannot silently change a chosen alias");
    assert!(recipient.enroll_pending(&genid().id, &root_handles(&original_a), Some("Unknown")).is_err(), "unknown anchor is refused");
    assert!(recipient.call("config_enroll_pending_share", json!({"observation":recipient.inspect()["observation"],
        "anchor":"not-hex","roots":root_handles(&original_b),"label":"x"})).is_err());
    assert!(recipient.call("config_enroll_pending_share", json!({"observation":"stale",
        "anchor":format!("{:X}", original_b.anchor),"roots":root_handles(&original_b),"label":"x"})).is_err(), "stale observation is refused");
    assert!(recipient.call("config_enroll_pending_share", json!({"observation":recipient.inspect()["observation"],
        "anchor":format!("{:X}", original_b.anchor),"label":"x"})).is_err(), "roots are the consent unit and are required");
    assert_eq!(recipient.inspect()["workspaces"].as_array().unwrap().len(), 1);
    let accepted_b = recipient.enroll_pending(&original_b.anchor, &recipient.shown_roots(&original_b.anchor), Some("Local collaboration")).unwrap();
    assert_eq!(accepted_b["access"], "read_write");
    assert_eq!(accepted_b["delegate"], true);
    let local_b = recipient.workspace(&accepted_b["workspace"]["workspace"]);
    assert_eq!(local_b.routes, original_b.routes);
    assert!(recipient.admission(&local_b).iter().all(|value| *value == (true, true)));
    call(&recipient.dispatch, "goals_add", json!({"workspace":accepted_b["workspace"]["workspace"],"title":"Recipient authored"})).unwrap();
    assert_eq!(recipient.list_pending()["shares"], json!([]));
    assert_eq!(recipient.list_pending()["ungrouped"], json!([]));
}

#[test]
fn native_grants_refuse_withdrawn_anchors_and_require_explicit_routes_without_declarations() {
    use triblespace::core::capability::policy;
    use triblespace::core::collection::{Collection, records};
    use triblespace::core::metadata::MetaDescribe;
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let id = owner.create("Withdrawn later");
    let original = owner.workspace(&id);
    owner.share(&id, &recipient, "read_only", None).unwrap();
    owner.repair_authority_to(&recipient, &original);
    owner.publish_descriptors_to(&recipient, &original);
    let accepted = recipient.enroll_pending(&original.anchor, &recipient.shown_roots(&original.anchor), Some("Local")).unwrap();
    let before = recipient.inspect();
    recipient.call("config_remove_workspace", json!({"observation":before["observation"],
        "workspace":accepted["workspace"]["workspace"]})).unwrap();
    let after = recipient.inspect();
    let pending = recipient.list_pending();
    assert_eq!(pending["shares"].as_array().unwrap().len(), 1, "a withdrawn share stays visible");
    assert_eq!(pending["shares"][0]["local_workspace"], "changed_or_withdrawn");
    assert_eq!(pending["shares"][0]["enrollable"], false);
    assert!(recipient.enroll_pending(&original.anchor, &root_handles(&original), Some("Local")).is_err(), "repeat cannot resurrect a withdrawn workspace");
    assert_eq!(after, recipient.inspect());
    // Descriptors created before roles were declared, and descriptors that
    // name no role at all, are shared the same way. A recognizable suffix
    // is display text, so both need explicit routes.
    let legacy_anchor = genid().id;
    let bare_anchor = genid().id;
    let compass = workspace::roles().into_iter().find(|(_, name)| *name == "compass").unwrap().0;
    let mut guard = owner.config.node.lock().unwrap();
    let node = guard.as_mut().unwrap();
    let signer = node.writer.place();
    let mut register = |anchor: Id, name: &str| -> triblespace::core::collection::CollectionHandle {
        let collection: Collection<blobencodings::SimpleArchive> = node.pile.register_collection(entity! {
            metadata::tag*: [records::KIND_COLLECTION_DESCRIPTOR, anchor],
            records::collection_name: name,
            records::collection_representation*: <blobencodings::SimpleArchive as MetaDescribe>::describe(),
            policy::resource_policy*: faculties::collection_names::private_policy(signer).fragment(),
        }).unwrap();
        collection.handle()
    };
    let legacy_root = register(legacy_anchor, "X · archive");
    let bare_root = register(bare_anchor, "Two independent roots");
    let mut legacy = Workspace::new("Legacy");
    legacy.anchor = legacy_anchor;
    legacy.id = legacy_anchor;
    legacy.routes.insert(compass, legacy_root);
    let mut bare = Workspace::new("Bare");
    bare.anchor = bare_anchor;
    bare.id = bare_anchor;
    bare.routes.insert(compass, bare_root);
    let view = node.config().unwrap();
    let legacy_id = node.put_workspace(&view, &legacy).unwrap();
    let view = node.config().unwrap();
    let bare_id = node.put_workspace(&view, &bare).unwrap();
    drop(guard);
    for (revision, workspace) in [(legacy_id, &legacy), (bare_id, &bare)] {
        owner.share(&json!(format!("{revision:X}")), &recipient, "read_only", None).unwrap();
        owner.repair_authority_to(&recipient, workspace);
        owner.publish_descriptors_to(&recipient, workspace);
    }
    let pending = recipient.list_pending();
    let shares = pending["shares"].as_array().unwrap();
    assert_eq!(shares.len(), 3);
    let share_of = |anchor: Id| shares.iter().find(|share| share["anchor"] == format!("{anchor:X}")).unwrap().clone();
    let legacy_share = share_of(legacy_anchor);
    assert_eq!(legacy_share["label"], "X · archive", "no declared role to shorten the label");
    assert_eq!(legacy_share["enrollable"], false);
    assert!(legacy_share["collections"][0]["role"].is_null());
    assert!(legacy_share["collections"][0]["role_source"].is_null());
    let bare_share = share_of(bare_anchor);
    assert_eq!(bare_share["label"], "Two independent roots");
    assert_eq!(bare_share["enrollable"], false);
    assert!(bare_share["collections"][0]["role"].is_null());
    assert!(bare_share["collections"][0]["role_source"].is_null());
    assert!(recipient.enroll_pending(&bare_anchor, &recipient.shown_roots(&bare_anchor), Some("Bare")).is_err(), "a root without an understood role needs explicit routes");
    let before = recipient.inspect();
    let proofs = recipient.proofs();
    assert!(recipient.enroll_pending(&legacy_anchor, &recipient.shown_roots(&legacy_anchor), Some("Legacy local")).is_err(), "a current display-name suffix establishes no role");
    assert_eq!(recipient.inspect(), before);
    let local_id = recipient.call("config_create_workspace", json!({
        "observation":before["observation"], "label":"Chosen locally",
        "routes":[{"role":"compass", "root":format!("blake3:{}", hex::encode(legacy_root.raw))}],
    })).unwrap()["workspace"].clone();
    let local = recipient.workspace(&local_id);
    assert_eq!(local.routes, legacy.routes, "explicit routes may disagree with a display name");
    assert_eq!(recipient.admission(&local), [(true, false)]);
    let edited = recipient.call("config_edit_workspace", json!({
        "observation":recipient.inspect()["observation"], "workspace":local_id,
        "routes":[
            {"role":"compass", "root":format!("blake3:{}", hex::encode(legacy_root.raw))},
            {"role":"wiki", "root":format!("blake3:{}", hex::encode(bare_root.raw))},
        ],
    })).unwrap()["workspace"].clone();
    let wiki = workspace::roles().into_iter().find(|(_, name)| *name == "wiki").unwrap().0;
    let local = recipient.workspace(&edited);
    assert_eq!(local.routes, BTreeMap::from([(compass, legacy_root), (wiki, bare_root)]));
    assert_eq!(recipient.admission(&local), [(true, false), (true, false)]);
    assert_eq!(recipient.proofs(), proofs, "routing never grants permissions");
}

#[test]
fn native_grants_use_only_understood_declared_roles_independently_of_names() {
    use triblespace::core::capability::policy;
    use triblespace::core::collection::{Collection, records};
    use triblespace::core::metadata::MetaDescribe;
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let compass = workspace::roles().into_iter().find(|(_, name)| *name == "compass").unwrap().0;
    let wiki = workspace::roles().into_iter().find(|(_, name)| *name == "wiki").unwrap().0;
    let unknown = genid().id;
    for (name, declared, expected) in [
        ("An arbitrary title", vec![compass], Some("compass")),
        ("X · archive", vec![compass, unknown], Some("compass")),
        ("X · compass", vec![compass, wiki], None),
        ("X · archive", vec![unknown], None),
    ] {
        let anchor = genid().id;
        let mut guard = owner.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let signer = node.writer.place();
        let collection: Collection<blobencodings::SimpleArchive> = node.pile.register_collection(entity! {
            metadata::tag*: [records::KIND_COLLECTION_DESCRIPTOR, anchor],
            metadata::name: "unrelated metadata",
            records::collection_name: name,
            records::collection_representation*: <blobencodings::SimpleArchive as MetaDescribe>::describe(),
            policy::resource_policy*: faculties::collection_names::private_policy(signer).fragment(),
            attrs::collection_role*: declared,
        }).unwrap();
        let mut original = Workspace::new(name);
        original.anchor = anchor;
        original.id = anchor;
        original.routes.insert(compass, collection.handle());
        let view = node.config().unwrap();
        let revision = node.put_workspace(&view, &original).unwrap();
        drop(guard);
        owner.share(&json!(format!("{revision:X}")), &recipient, "read_only", None).unwrap();
        owner.repair_authority_to(&recipient, &original);
        owner.publish_descriptors_to(&recipient, &original);
        let before = recipient.inspect();
        let pending = recipient.list_pending();
        let share = pending["shares"].as_array().unwrap().iter()
            .find(|share| share["anchor"] == format!("{anchor:X}")).unwrap();
        let row = &share["collections"][0];
        assert_eq!(row["name"], name);
        assert_eq!(row["role"], json!(expected), "{row}");
        assert_eq!(row["role_source"], json!(expected.map(|_| "declared")));
        assert_eq!(row["admitted"], json!({"read":true,"write":false}));
        assert_eq!(share["enrollable"], expected.is_some());
        assert_eq!(share["label"], name, "a suffix alone cannot change the role or label");
        assert_eq!(recipient.inspect(), before, "listing changes no binding");
        let accepted = recipient.enroll_pending(&anchor, &recipient.shown_roots(&anchor), Some("Local"));
        if expected.is_some() {
            let local = recipient.workspace(&accepted.unwrap()["workspace"]["workspace"]);
            assert_eq!(local.routes, original.routes);
            assert_eq!(recipient.admission(&local), [(true, false)]);
        } else {
            assert!(accepted.is_err(), "unknown or conflicting roles require explicit routes");
            assert_eq!(recipient.inspect(), before);
        }
    }
}

#[test]
fn native_grants_list_a_descriptor_whose_name_blob_has_not_arrived() {
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let id = owner.create("Named later");
    let original = owner.workspace(&id);
    owner.share(&id, &recipient, "read_only", None).unwrap();
    owner.repair_authority_to(&recipient, &original);
    // Sync can land a descriptor before the name blob it references. The
    // descriptor carries the anchor and the declared role, so the share is
    // grouped and nothing about the name is invented.
    owner.publish_bare_descriptors_to(&recipient, &original);
    let pending = recipient.list_pending();
    assert_eq!(pending["ungrouped"], json!([]));
    assert_eq!(pending["skipped"], 0);
    let shares = pending["shares"].as_array().unwrap();
    assert_eq!(shares.len(), 1, "a missing name degrades the entry, never the listing");
    let share = &shares[0];
    assert_eq!(share["anchor"], format!("{:X}", original.anchor));
    assert!(share["label"].is_null(), "no name, no invented label: {share}");
    assert_eq!(share["enrollable"], true, "roles are declared on the descriptor");
    assert_eq!(share["collections"].as_array().unwrap().len(), original.routes.len());
    for row in share["collections"].as_array().unwrap() {
        assert_eq!(row["descriptor"], "resident");
        assert!(row["name"].is_null(), "{row}");
        assert_eq!(row["reason"], "name pending");
        assert_eq!(row["role_source"], "declared");
        assert_eq!(row["admitted"], json!({"read":true,"write":false}));
    }
    owner.publish_descriptors_to(&recipient, &original);
    let pending = recipient.list_pending();
    let share = &pending["shares"][0];
    assert_eq!(share["label"], "Named later");
    for row in share["collections"].as_array().unwrap() {
        assert_eq!(row["name"], format!("Named later · {}", row["role"].as_str().unwrap()));
        assert!(row["reason"].is_null(), "{row}");
    }
    let accepted = recipient.enroll_pending(&original.anchor, &recipient.shown_roots(&original.anchor), Some("Local")).unwrap();
    assert_eq!(recipient.workspace(&accepted["workspace"]["workspace"]).routes, original.routes);
}

#[test]
fn native_grants_skip_opaque_resources_and_keep_listing_collection_shares() {
    use triblespace::core::capability::{CapabilityProof, CapabilityResource};
    use triblespace::core::collection::read_capability;
    use triblespace::core::repo::CapabilityProofStore;
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let id = owner.create("Beside opaque grants");
    let original = owner.workspace(&id);
    owner.share(&id, &recipient, "read_only", None).unwrap();
    owner.repair_authority_to(&recipient, &original);
    owner.publish_descriptors_to(&recipient, &original);
    // The capability model also grants opaque resources that are no
    // collection: a resident blob that is not a descriptor, a resident blob
    // that does not decode as facts at all, and a resource this node holds no
    // blob for. None of them is a share; none of them may hide the share.
    let owner_signer = owner.config.node.lock().unwrap().as_mut().unwrap().writer.compat_signer().unwrap();
    let absent = [0x5A; 32];
    let (opaque, undecodable) = {
        let mut guard = recipient.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let me = node.writer.place();
        let opaque = node.pile.put::<blobencodings::SimpleArchive, _>(entity! {
            metadata::tag: genid().id, metadata::name: "Delivery resource",
        }.facts().clone()).unwrap();
        let undecodable = node.pile.put::<blobencodings::UTF8String, _>("not a descriptor").unwrap();
        for resource in [opaque.raw, undecodable.raw, absent] {
            node.pile.insert_proof(CapabilityProof::new(
                CapabilityResource::new(resource), &owner_signer, read_capability(), me,
            )).unwrap();
        }
        node.pile.flush().unwrap();
        (opaque, undecodable)
    };
    let pending = recipient.list_pending();
    let shares = pending["shares"].as_array().unwrap();
    assert_eq!(shares.len(), 1, "the collection share is listed beside opaque grants");
    assert_eq!(shares[0]["anchor"], format!("{:X}", original.anchor));
    assert_eq!(shares[0]["label"], "Beside opaque grants");
    assert_eq!(shares[0]["collections"].as_array().unwrap().len(), original.routes.len());
    let ungrouped = pending["ungrouped"].as_array().unwrap();
    assert_eq!(ungrouped.len(), 1, "a non-resident resource is still only a pending handle: {ungrouped:?}");
    assert_eq!(ungrouped[0]["root"], format!("blake3:{}", hex::encode(absent)));
    assert_eq!(ungrouped[0]["descriptor"], "pending");
    assert!(ungrouped[0]["name"].is_null() && ungrouped[0]["role"].is_null());
    assert_eq!(pending["skipped"], 2, "resident non-descriptors are skipped per entry");
    let listed = serde_json::to_string(&pending).unwrap();
    assert!(!listed.contains(&hex::encode(opaque.raw)) && !listed.contains(&hex::encode(undecodable.raw)),
        "skipped resources are not presented as collections");
    let accepted = recipient.enroll_pending(&original.anchor, &recipient.shown_roots(&original.anchor), Some("Local")).unwrap();
    assert_eq!(recipient.workspace(&accepted["workspace"]["workspace"]).routes, original.routes);
}

#[test]
fn native_grants_list_descriptors_with_ambiguous_or_missing_anchor_tags_ungrouped() {
    use triblespace::core::capability::policy;
    use triblespace::core::collection::{Collection, records};
    use triblespace::core::metadata::MetaDescribe;
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let id = owner.create("Grouped");
    let grouped = owner.workspace(&id);
    owner.share(&id, &recipient, "read_only", None).unwrap();
    owner.repair_authority_to(&recipient, &grouped);
    owner.publish_descriptors_to(&recipient, &grouped);
    // Tags are open world. A descriptor carrying an extra tag the reader
    // does not model offers two anchor candidates; one carrying only its
    // kind offers none. Both are listed, ungrouped, with the reason; neither
    // is rejected, and grouping continues for the rest.
    let ambiguous_anchor = genid().id;
    let extra_tag = genid().id;
    let unanchored_anchor = genid().id;
    let compass = workspace::roles().into_iter().find(|(_, name)| *name == "compass").unwrap().0;
    let mut guard = owner.config.node.lock().unwrap();
    let node = guard.as_mut().unwrap();
    let signer = node.writer.place();
    let mut register = |tags: Vec<Id>, name: &str| -> triblespace::core::collection::CollectionHandle {
        let collection: Collection<blobencodings::SimpleArchive> = node.pile.register_collection(entity! {
            metadata::tag*: tags,
            attrs::collection_role: compass,
            records::collection_name: name,
            records::collection_representation*: <blobencodings::SimpleArchive as MetaDescribe>::describe(),
            policy::resource_policy*: faculties::collection_names::private_policy(signer).fragment(),
        }).unwrap();
        collection.handle()
    };
    let ambiguous_root = register(vec![records::KIND_COLLECTION_DESCRIPTOR, ambiguous_anchor, extra_tag], "Ambiguous · compass");
    let unanchored_root = register(vec![records::KIND_COLLECTION_DESCRIPTOR], "Unanchored · compass");
    let mut ambiguous = Workspace::new("Ambiguous");
    ambiguous.anchor = ambiguous_anchor;
    ambiguous.id = ambiguous_anchor;
    ambiguous.routes.insert(compass, ambiguous_root);
    let mut unanchored = Workspace::new("Unanchored");
    unanchored.anchor = unanchored_anchor;
    unanchored.id = unanchored_anchor;
    unanchored.routes.insert(compass, unanchored_root);
    let view = node.config().unwrap();
    let ambiguous_id = node.put_workspace(&view, &ambiguous).unwrap();
    let view = node.config().unwrap();
    let unanchored_id = node.put_workspace(&view, &unanchored).unwrap();
    drop(guard);
    for (revision, workspace) in [(ambiguous_id, &ambiguous), (unanchored_id, &unanchored)] {
        owner.share(&json!(format!("{revision:X}")), &recipient, "read_only", None).unwrap();
        owner.repair_authority_to(&recipient, workspace);
        owner.publish_descriptors_to(&recipient, workspace);
    }
    let pending = recipient.list_pending();
    let shares = pending["shares"].as_array().unwrap();
    assert_eq!(shares.len(), 1, "grouping continues for descriptors with one anchor");
    assert_eq!(shares[0]["anchor"], format!("{:X}", grouped.anchor));
    assert_eq!(pending["skipped"], 0, "an unmodelled tag is not a reason to skip");
    let ungrouped = pending["ungrouped"].as_array().unwrap();
    assert_eq!(ungrouped.len(), 2, "{ungrouped:?}");
    let row_of = |root: triblespace::core::collection::CollectionHandle| ungrouped.iter()
        .find(|row| row["root"] == format!("blake3:{}", hex::encode(root.raw))).unwrap().clone();
    let ambiguous_row = row_of(ambiguous_root);
    assert_eq!(ambiguous_row["descriptor"], "resident");
    assert_eq!(ambiguous_row["name"], "Ambiguous · compass");
    assert_eq!(ambiguous_row["role"], "compass");
    assert_eq!(ambiguous_row["role_source"], "declared");
    assert_eq!(ambiguous_row["reason"], "descriptor carries 2 candidate anchors");
    let unanchored_row = row_of(unanchored_root);
    assert_eq!(unanchored_row["descriptor"], "resident");
    assert_eq!(unanchored_row["name"], "Unanchored · compass");
    assert_eq!(unanchored_row["role"], "compass");
    assert_eq!(unanchored_row["role_source"], "declared");
    assert_eq!(unanchored_row["reason"], "descriptor carries no candidate anchor");
    assert!(recipient.enroll_pending(&ambiguous_anchor, &[format!("blake3:{}", hex::encode(ambiguous_root.raw))], Some("Ambiguous")).is_err(), "an ungrouped root needs explicit routes");
    let accepted = recipient.enroll_pending(&grouped.anchor, &recipient.shown_roots(&grouped.anchor), Some("Local")).unwrap();
    assert_eq!(recipient.workspace(&accepted["workspace"]["workspace"]).routes, grouped.routes);
}

#[test]
fn native_grants_enroll_exactly_the_listed_roots_or_refuse_naming_the_difference() {
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let mut grown = Workspace::new("Grows");
    grown.anchor = genid().id;
    grown.id = grown.anchor;
    let first = owner.grow_workspace(&mut grown, "compass");
    owner.deliver(first, &grown, &recipient);
    let shown = recipient.shown_roots(&grown.anchor);
    assert_eq!(shown, root_handles(&grown));
    // A root arrives under the same anchor between the listing and the
    // enrollment. The consent covered what was shown, not what is there now.
    let second = owner.grow_workspace(&mut grown, "wiki");
    owner.deliver(second, &grown, &recipient);
    let wiki = workspace::roles().into_iter().find(|(_, name)| *name == "wiki").unwrap().0;
    let wiki_root = hex::encode(grown.routes[&wiki].raw);
    let refused = recipient.enroll_pending(&grown.anchor, &shown, Some("Local")).unwrap_err();
    let refused = format!("{refused:#}");
    assert!(refused.contains(&wiki_root), "names the root that arrived: {refused}");
    assert!(refused.contains("config_list_pending_shares"), "{refused}");
    assert_eq!(recipient.inspect()["workspaces"], json!([]), "nothing was widened silently");
    // A root the listing never showed.
    let stray = format!("blake3:{}", hex::encode([0x11; 32]));
    let mut widened = recipient.shown_roots(&grown.anchor);
    widened.push(stray.clone());
    let refused = format!("{:#}", recipient.enroll_pending(&grown.anchor, &widened, Some("Local")).unwrap_err());
    assert!(refused.contains(&stray[7..]), "names the root that is not granted: {refused}");
    assert_eq!(recipient.inspect()["workspaces"], json!([]), "nothing was narrowed silently");
    // Exactly what the listing shows now.
    let accepted = recipient.enroll_pending(&grown.anchor, &recipient.shown_roots(&grown.anchor), Some("Local")).unwrap();
    assert_eq!(accepted["already_enrolled"], false);
    assert_eq!(accepted["extended"], false);
    let local = recipient.workspace(&accepted["workspace"]["workspace"]);
    assert_eq!(local.routes, grown.routes);
    assert_eq!(local.routes.len(), 2);
    assert_eq!(recipient.shown_roots(&grown.anchor), Vec::<String>::new());
}

#[test]
fn native_grants_extend_an_enrolled_workspace_with_roots_that_arrive_later() {
    use triblespace::core::collection::selection::{Selection, sync_selection};
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let mut grown = Workspace::new("Grows");
    grown.anchor = genid().id;
    grown.id = grown.anchor;
    let first = owner.grow_workspace(&mut grown, "compass");
    owner.deliver(first, &grown, &recipient);
    let accepted = recipient.enroll_pending(&grown.anchor, &recipient.shown_roots(&grown.anchor), Some("Local")).unwrap();
    let first_local = accepted["workspace"]["workspace"].clone();
    let compass_routes = grown.routes.clone();
    // A new root under the enrolled anchor is listed as an extension, not as
    // a changed workspace; enrolling exactly it adds a revision.
    let second = owner.grow_workspace(&mut grown, "wiki");
    owner.deliver(second, &grown, &recipient);
    let pending = recipient.list_pending();
    let share = pending["shares"].as_array().unwrap().iter()
        .find(|share| share["anchor"] == format!("{:X}", grown.anchor)).unwrap().clone();
    assert_eq!(share["local_workspace"], "enrolled");
    assert_eq!(share["enrollable"], true);
    let shown = recipient.shown_roots(&grown.anchor);
    assert_eq!(shown.len(), 1, "only the unrouted root is shown: {shown:?}");
    let wiki = workspace::roles().into_iter().find(|(_, name)| *name == "wiki").unwrap().0;
    assert_eq!(shown[0], format!("blake3:{}", hex::encode(grown.routes[&wiki].raw)));
    let extended = recipient.enroll_pending(&grown.anchor, &shown, None).unwrap();
    assert_eq!(extended["extended"], true);
    assert_eq!(extended["already_enrolled"], false);
    let second_local = extended["workspace"]["workspace"].clone();
    assert_ne!(second_local, first_local, "a new revision");
    let local = recipient.workspace(&second_local);
    assert_eq!(local.label, "Local", "label preserved when none is given");
    assert_eq!(local.anchor, grown.anchor);
    assert_eq!(local.routes, grown.routes, "union of routes");
    assert!(compass_routes.iter().all(|(role, root)| local.routes.get(role) == Some(root)));
    assert_eq!(recipient.inspect()["workspaces"].as_array().unwrap().len(), 1, "one workspace, two revisions");
    {
        let facts = recipient.config.node.lock().unwrap().as_mut().unwrap().config().unwrap().facts().unwrap();
        assert_eq!(sync_selection(&facts, grown.routes[&wiki]), Selection::Selected, "the new root is selected");
    }
    assert_eq!(recipient.shown_roots(&grown.anchor), Vec::<String>::new());
    // The identical full set stays idempotent; a different alias is refused.
    let repeated = recipient.enroll_pending(&grown.anchor, &root_handles(&grown), Some("Local")).unwrap();
    assert_eq!(repeated["already_enrolled"], true);
    assert_eq!(repeated["extended"], false);
    assert_eq!(repeated["workspace"]["workspace"], second_local);
    let repeated = recipient.enroll_pending(&grown.anchor, &root_handles(&grown), None).unwrap();
    assert_eq!(repeated["already_enrolled"], true);
    assert!(recipient.enroll_pending(&grown.anchor, &root_handles(&grown), Some("Other")).is_err());
    // A later extension may rename, when a label is given.
    let third = owner.grow_workspace(&mut grown, "files");
    owner.deliver(third, &grown, &recipient);
    let renamed = recipient.enroll_pending(&grown.anchor, &recipient.shown_roots(&grown.anchor), Some("Renamed")).unwrap();
    assert_eq!(renamed["extended"], true);
    let local = recipient.workspace(&renamed["workspace"]["workspace"]);
    assert_eq!(local.label, "Renamed");
    assert_eq!(local.routes, grown.routes);
    assert_eq!(local.routes.len(), 3);
}

#[test]
fn native_grants_report_claimed_access_apart_from_admission() {
    use ed25519_dalek::SigningKey;
    use triblespace::core::capability::{CapabilityProof, CapabilityResource, capability_action, capability_delegate_action};
    use triblespace::core::collection::{ACTION_READ, ACTION_WRITE};
    use triblespace::core::repo::CapabilityProofStore;
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let id = owner.create("Claimed");
    let original = owner.workspace(&id);
    owner.share(&id, &recipient, "read_only", None).unwrap();
    owner.repair_authority_to(&recipient, &original);
    owner.publish_descriptors_to(&recipient, &original);
    // A descriptor the recipient is not admitted to at all: delivered, never
    // shared by its owner.
    let mut unadmitted = Workspace::new("Unadmitted");
    unadmitted.anchor = genid().id;
    unadmitted.id = unadmitted.anchor;
    owner.grow_workspace(&mut unadmitted, "compass");
    owner.publish_descriptors_to(&recipient, &unadmitted);
    // A stranger's proofs claim READ, WRITE and delegation over every root.
    // The edges say read_write; no descriptor policy admits that chain.
    let stranger = SigningKey::from_bytes(&[0x77; 32]);
    {
        let mut guard = recipient.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let me = node.writer.place();
        let definition = node.pile.put::<blobencodings::SimpleArchive, _>(entity! {
            capability_action*: [ACTION_READ, ACTION_WRITE], capability_delegate_action: ACTION_WRITE,
        }.facts().clone()).unwrap();
        for root in original.routes.values().chain(unadmitted.routes.values()) {
            node.pile.insert_proof(CapabilityProof::new(
                CapabilityResource::new(root.raw), &stranger, definition, me,
            )).unwrap();
        }
        node.pile.flush().unwrap();
    }
    let pending = recipient.list_pending();
    let shares = pending["shares"].as_array().unwrap();
    let share_of = |anchor: Id| shares.iter().find(|share| share["anchor"] == format!("{anchor:X}")).unwrap().clone();
    let claimed = share_of(original.anchor);
    assert_eq!(claimed["claimed_access"], "read_write", "what the edges say");
    assert_eq!(claimed["claimed_delegate"], true);
    assert_eq!(claimed["admitted_access"], "read_only", "what admission grants");
    assert_eq!(claimed["admitted_any"], true);
    assert!(claimed["issuers"].as_array().unwrap().contains(&json!(hex::encode(stranger.verifying_key().to_bytes()))));
    for row in claimed["collections"].as_array().unwrap() {
        assert_eq!(row["claimed"]["write"], true);
        assert_eq!(row["claimed"]["delegate"], true);
        assert_eq!(row["admitted"], json!({"read":true,"write":false}), "{row}");
    }
    let none = share_of(unadmitted.anchor);
    assert_eq!(none["claimed_access"], "read_write");
    assert_eq!(none["admitted_access"], "none");
    assert_eq!(none["admitted_any"], false);
    for row in none["collections"].as_array().unwrap() {
        assert_ne!(row["admitted"]["read"], true, "{row}");
        assert_ne!(row["admitted"]["write"], true, "{row}");
    }
}

#[test]
fn native_grants_route_only_the_consented_roots_and_disclose_roots_routed_elsewhere() {
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let mut shared = Workspace::new("Shared");
    shared.anchor = genid().id;
    shared.id = shared.anchor;
    owner.grow_workspace(&mut shared, "compass");
    let revision = owner.grow_workspace(&mut shared, "wiki");
    owner.deliver(revision, &shared, &recipient);
    let role = |name: &str| workspace::roles().into_iter().find(|(_, role)| *role == name).unwrap().0;
    let (compass, wiki) = (role("compass"), role("wiki"));
    let (c1, c2) = (shared.routes[&compass], shared.routes[&wiki]);
    let hex_of = |root: CollectionHandle| format!("blake3:{}", hex::encode(root.raw));
    // The recipient's own workspace B already routes C1.
    let b = recipient.put_local_workspace("B", BTreeMap::from([(compass, c1)]));
    let pending = recipient.list_pending();
    let share = pending["shares"].as_array().unwrap().iter()
        .find(|share| share["anchor"] == format!("{:X}", shared.anchor)).unwrap().clone();
    assert_eq!(share["local_workspace"], "none");
    let rows = share["collections"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "a root routed elsewhere is disclosed, not dropped: {rows:?}");
    let row_of = |root: CollectionHandle| rows.iter().find(|row| row["root"] == hex_of(root)).unwrap().clone();
    assert_eq!(row_of(c1)["routed_in"], json!([format!("{b:X}")]));
    assert!(row_of(c1)["reason"].as_str().unwrap().contains("routed in local workspace"), "{}", row_of(c1));
    assert_eq!(row_of(c2)["routed_in"], json!([]));
    assert!(row_of(c2)["reason"].is_null());
    // Consent to C2 alone publishes exactly C2.
    let accepted = recipient.enroll_pending(&shared.anchor, &[hex_of(c2)], Some("Local")).unwrap();
    assert_eq!(accepted["extended"], false);
    let local = recipient.workspace(&accepted["workspace"]["workspace"]);
    assert_eq!(local.routes, BTreeMap::from([(wiki, c2)]), "no route the user never saw");
    assert_eq!(recipient.inspect()["workspaces"].as_array().unwrap().len(), 2);
    // C1 stays disclosed beside the enrolled workspace; repeating the
    // consented root is idempotent.
    assert_eq!(recipient.shown_roots(&shared.anchor), vec![hex_of(c1)]);
    let pending = recipient.list_pending();
    let share = pending["shares"].as_array().unwrap().iter()
        .find(|share| share["anchor"] == format!("{:X}", shared.anchor)).unwrap().clone();
    assert_eq!(share["local_workspace"], "enrolled");
    let repeated = recipient.enroll_pending(&shared.anchor, &[hex_of(c2)], None).unwrap();
    assert_eq!(repeated["already_enrolled"], true);
    assert_eq!(repeated["workspace"]["workspace"], accepted["workspace"]["workspace"]);
    // C1 given explicitly extends to the union; B is untouched.
    let extended = recipient.enroll_pending(&shared.anchor, &[hex_of(c1)], None).unwrap();
    assert_eq!(extended["extended"], true);
    let local = recipient.workspace(&extended["workspace"]["workspace"]);
    assert_eq!(local.routes, shared.routes);
    assert_eq!(local.label, "Local");
    assert_eq!(recipient.workspace(&json!(format!("{b:X}"))).routes, BTreeMap::from([(compass, c1)]));
    assert_eq!(recipient.shown_roots(&shared.anchor), Vec::<String>::new());
}

#[test]
fn native_grants_treat_an_undecodable_definition_as_unavailable_for_that_edge() {
    use ed25519_dalek::SigningKey;
    use triblespace::core::capability::{CapabilityProof, CapabilityResource};
    use triblespace::core::repo::CapabilityProofStore;
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let id = owner.create("Defined");
    let original = owner.workspace(&id);
    owner.share(&id, &recipient, "read_only", None).unwrap();
    owner.repair_authority_to(&recipient, &original);
    owner.publish_descriptors_to(&recipient, &original);
    // A valid proof whose resident definition blob is no SimpleArchive at
    // all, naming this node for a shared root and for a resource this node
    // holds no blob for.
    let stranger = SigningKey::from_bytes(&[0x66; 32]);
    let absent = [0x33; 32];
    {
        let mut guard = recipient.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let me = node.writer.place();
        let odd = node.pile.put::<blobencodings::UTF8String, _>("not a definition").unwrap();
        for resource in original.routes.values().map(|root| root.raw).chain([absent]) {
            node.pile.insert_proof(CapabilityProof::new(
                CapabilityResource::new(resource), &stranger, odd.transmute(), me,
            )).unwrap();
        }
        node.pile.flush().unwrap();
    }
    let pending = recipient.list_pending();
    let shares = pending["shares"].as_array().unwrap();
    assert_eq!(shares.len(), 1, "the share lists beside the odd proof");
    assert_eq!(shares[0]["anchor"], format!("{:X}", original.anchor));
    assert_eq!(shares[0]["claimed_access"], "read_only");
    assert_eq!(shares[0]["admitted_access"], "read_only");
    for row in shares[0]["collections"].as_array().unwrap() {
        assert_eq!(row["claimed"]["read"], true);
        assert_eq!(row["claimed"]["write"], false);
        assert_eq!(row["claimed"]["definitions_pending"], 1, "{row}");
        assert!(row["reason"].as_str().unwrap().contains("definition"), "{row}");
        assert_eq!(row["admitted"], json!({"read":true,"write":false}));
    }
    let ungrouped = pending["ungrouped"].as_array().unwrap();
    assert_eq!(ungrouped.len(), 1);
    assert_eq!(ungrouped[0]["root"], format!("blake3:{}", hex::encode(absent)));
    assert_eq!(ungrouped[0]["claimed"]["definitions_pending"], 1);
    assert_eq!(pending["skipped"], 0);
    let accepted = recipient.enroll_pending(&original.anchor, &recipient.shown_roots(&original.anchor), Some("Local")).unwrap();
    assert_eq!(recipient.workspace(&accepted["workspace"]["workspace"]).routes, original.routes);
}

#[test]
fn native_grants_refuse_an_empty_roots_list_instead_of_publishing_an_empty_workspace() {
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let mut shared = Workspace::new("Shared");
    shared.anchor = genid().id;
    shared.id = shared.anchor;
    let revision = owner.grow_workspace(&mut shared, "compass");
    owner.deliver(revision, &shared, &recipient);
    let compass = workspace::roles().into_iter().find(|(_, role)| *role == "compass").unwrap().0;
    let c1 = shared.routes[&compass];
    let hex_of = |root: CollectionHandle| format!("blake3:{}", hex::encode(root.raw));
    // The recipient's own workspace B routes every root of the group, so the
    // listing shows C1 only as routed elsewhere and nothing is required.
    let b = recipient.put_local_workspace("B", BTreeMap::from([(compass, c1)]));
    let pending = recipient.list_pending();
    let share = pending["shares"].as_array().unwrap().iter()
        .find(|share| share["anchor"] == format!("{:X}", shared.anchor)).unwrap().clone();
    let rows = share["collections"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["routed_in"], json!([format!("{b:X}")]));
    let proofs = recipient.proofs();
    // An empty consent is no consent: refused, naming the listing, before
    // anything is published.
    let outcome = recipient.enroll_pending(&shared.anchor, &[], Some("Local"));
    assert!(outcome.is_err(), "an empty roots list published a workspace: {outcome:?}");
    let refused = format!("{:#}", outcome.unwrap_err());
    assert!(refused.contains("nothing to enroll"), "{refused}");
    assert!(refused.contains("config_list_pending_shares"), "{refused}");
    let workspaces = recipient.inspect()["workspaces"].as_array().unwrap().clone();
    assert_eq!(workspaces.len(), 1, "no empty-route workspace was published: {workspaces:?}");
    assert_eq!(workspaces[0]["workspace"], format!("{b:X}"));
    assert_eq!(recipient.proofs(), proofs);
    // Giving the routed root explicitly still enrolls it, as before.
    let accepted = recipient.enroll_pending(&shared.anchor, &[hex_of(c1)], Some("Local")).unwrap();
    assert_eq!(accepted["already_enrolled"], false);
    let local = recipient.workspace(&accepted["workspace"]["workspace"]);
    assert_eq!(local.routes, BTreeMap::from([(compass, c1)]));
    assert_eq!(recipient.inspect()["workspaces"].as_array().unwrap().len(), 2);
    // An empty list is refused for an enrolled workspace too: it is not the
    // idempotent repeat, which names the routed set.
    let refused = format!("{:#}", recipient.enroll_pending(&shared.anchor, &[], None).unwrap_err());
    assert!(refused.contains("nothing to enroll"), "{refused}");
    assert_eq!(recipient.inspect()["workspaces"].as_array().unwrap().len(), 2);
    let repeated = recipient.enroll_pending(&shared.anchor, &[hex_of(c1)], None).unwrap();
    assert_eq!(repeated["already_enrolled"], true);
    assert_eq!(repeated["workspace"]["workspace"], accepted["workspace"]["workspace"]);
}


#[test]
fn sharing_catalog_and_result_use_only_native_grants() {
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let workspace = owner.create("Native sharing");
    let names = owner.config.tools().iter().map(|tool| tool.name).collect::<Vec<_>>();
    assert!(names.contains(&"config_share_workspace"));
    assert!(names.contains(&"config_list_pending_shares"));
    assert!(names.contains(&"config_enroll_pending_share"));
    assert!(!names.contains(&"config_probe_workspace_share"));
    assert!(!names.contains(&"config_enroll_workspace_share"));
    let tool = owner.config.tools().iter().find(|tool| tool.name == "config_share_workspace").unwrap();
    let schema: Value = serde_json::from_str(tool.input_schema).unwrap();
    let properties = schema["properties"].as_object().unwrap().keys().map(String::as_str).collect::<BTreeSet<_>>();
    assert_eq!(properties, BTreeSet::from(["observation", "workspace", "recipient", "access", "delegate"]));
    let result = owner.share(&workspace, &recipient, "read_only", None).unwrap();
    let fields = result.as_object().unwrap().keys().map(String::as_str).collect::<BTreeSet<_>>();
    assert_eq!(fields, BTreeSet::from(["workspace", "recipient", "delegate", "issuer_routing_hint", "publication", "sync_complete", "status", "collections"]));
    assert_eq!(result["publication"], "local_native_grants");
    assert_eq!(result["sync_complete"], false);
    assert_eq!(recipient.inspect()["workspaces"], json!([]), "grant publishing never enrolls another node");
}

#[test]
fn native_health_reporting_uses_only_the_explicit_host_destination() {
    use crate::swarm_health::Reporter;
    use triblespace::core::clock::mono_now;
    use triblespace::core::collection::{CollectionSnapshotExt, grant_collection_read, grant_collection_write};
    use triblespace_net::{health::{HealthSnapshot, StoreHealth}, health_record as health};

    let f = Fixture::new();
    let node_guard = || f.config.node.lock().unwrap();
    let foreign = ed25519_dalek::SigningKey::from_bytes(&[72; 32]);
    let (shared, workspace, signer) = {
        let mut guard = node_guard();
        let node = guard.as_mut().unwrap();
        let signer = node.writer.place();
        let shared = node.pile.collection("shared fixture", faculties::collection_names::private_policy(foreign.verifying_key())).unwrap();
        let workspace = node.pile.collection("workspace fixture", faculties::collection_names::private_policy(signer)).unwrap();
        grant_collection_read(&mut node.pile, shared.handle(), &foreign, signer).unwrap();
        (shared, workspace, signer)
    };
    f.put_local_workspace("workspace with health", [(health::DEFAULT_SCOPE_ID, workspace.handle())].into());
    let selected = || {
        let mut guard = node_guard();
        let snapshot = guard.as_mut().unwrap().pile.snapshot().unwrap();
        crate::workspace::selected_sync_roots(&snapshot, signer).unwrap()
    };
    let initially_selected = selected();
    let mut reporter = Reporter::default();
    let mut publish = |sample: Option<&HealthSnapshot>| {
        reporter.publish(node_guard().as_mut().unwrap(), sample)
    };
    let read = |collection| {
        node_guard().as_mut().unwrap().pile.snapshot().unwrap()
            .collection_acquiring(collection).unwrap().view::<TribleSet>().unwrap()
    };
    let configure = |root: Value| f.call("config_set_health_reporting",
        json!({"observation":f.inspect()["observation"],"root":root}));
    let root = json!(format!("blake3:{}", hex::encode(shared.handle().raw)));

    let record_count = || node_guard().as_mut().unwrap().pile.snapshot().unwrap().records().unwrap().count();
    assert!(f.inspect()["health_reporting"]["root"].is_null());
    let before = record_count();
    publish(None).unwrap();
    assert_eq!(record_count(), before);
    assert!(read(workspace).is_empty());
    assert!(configure(root.clone()).unwrap_err().to_string().contains("WRITE"));
    assert!(configure(json!(format!("blake3:{}", "ff".repeat(32)))).is_err());
    assert!(f.call("config_set_health_reporting", json!({"observation":f.inspect()["observation"]})).is_err());
    assert!(read(shared).is_empty());

    // Bypass the setter to exercise publication's own admission check.
    f.annotate(entity! { config::anchor: attrs::HEALTH_REPORTING, config::selects: shared.handle() });
    let before = record_count();
    assert!(publish(None).unwrap_err().to_string().contains("WRITE"));
    assert_eq!(record_count(), before, "an unauthorized append would be invisible in the admitted view");
    {
        let mut guard = node_guard();
        grant_collection_write(&mut guard.as_mut().unwrap().pile, shared.handle(), &foreign, signer).unwrap();
    }
    configure(Value::Null).unwrap();
    let stale = f.inspect()["observation"].clone();
    assert_eq!(configure(root.clone()).unwrap()["root"], root);
    let configured = f.inspect()["observation"].clone();
    configure(root.clone()).unwrap();
    assert_eq!(f.inspect()["observation"], configured);
    assert!(f.call("config_set_health_reporting", json!({"observation":stale,"root":null})).is_err());
    assert_eq!(f.inspect()["health_reporting"]["root"], root);

    publish(None).unwrap();
    let startup = read(shared);
    assert!(exists!(pattern!(&startup, [
        { _?report @ metadata::tag: &health::KIND_REPORT, health::attrs::condition: _?condition,
            health::attrs::node: _?node },
        { _?node @ health::attrs::endpoint: signer },
        { _?condition @ metadata::tag: &health::HOST, health::attrs::state: &health::UNKNOWN },
    ])));
    let now = mono_now();
    let observed = HealthSnapshot {
        node: iroh_base::EndpointId::from_bytes(signer.as_bytes()).unwrap(),
        started_at: Some(now), observed_at: Some(now),
        store: StoreHealth { resident_blobs: 31, serving_snapshot: true, last_snapshot_observed_at: Some(now), ..Default::default() },
        publication: Default::default(), blob_serving: Default::default(),
        collections: vec![], peerings: vec![], grants: vec![], named_unselected: vec![],
    };
    publish(Some(&observed)).unwrap();
    let facts = read(shared);
    assert!(exists!(pattern!(&facts, [
        { _?startup @ health::attrs::session: _?session, health::attrs::condition: _?unknown },
        { _?unknown @ metadata::tag: &health::HOST, health::attrs::state: &health::UNKNOWN },
        { _?report @ health::attrs::session: _?session, health::attrs::condition: _?store },
        { _?store @ metadata::tag: &health::STORE, health::attrs::resident_blobs: 31u64 },
    ])));
    assert!(read(workspace).is_empty());
    assert_eq!(selected(), initially_selected);

    // A concurrent disable cannot be hidden by another head selecting a root.
    f.annotate(entity! { config::anchor: attrs::HEALTH_REPORTING });
    assert!(f.inspect()["health_reporting"]["problem"].is_string());
    assert!(publish(Some(&observed)).is_err());
    assert!(configure(Value::Null).unwrap()["root"].is_null());
    publish(Some(&observed)).unwrap();
    assert_eq!(read(shared), facts);
    assert!(read(workspace).is_empty());
}

#[test]
fn native_health_reporting_rejects_a_writable_derived_collection() {
    use triblespace::core::capability::policy::resource_policy;
    use triblespace::core::collection::{
        Collection, KIND_COLLECTION_DESCRIPTOR, KIND_COLLECTION_MAPPING, collection_mapping,
        collection_representation, collection_source, mapping_algorithm,
    };
    use triblespace::core::metadata::MetaDescribe;

    let f = Fixture::new();
    let derived: Collection<blobencodings::SimpleArchive> = {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let algorithm = genid();
        node.pile.register_collection(entity! {
            metadata::tag: KIND_COLLECTION_DESCRIPTOR,
            collection_source: node.metrics.handle(),
            resource_policy*: faculties::collection_names::private_policy(node.writer.place()).fragment(),
            collection_representation*: blobencodings::SimpleArchive::describe(),
            collection_mapping*: entity! { metadata::tag: KIND_COLLECTION_MAPPING, mapping_algorithm: &algorithm },
        }).unwrap()
    };
    let inspected = f.inspect();
    let error = f.call("config_set_health_reporting", json!({
        "observation":inspected["observation"],"root":format!("blake3:{}",hex::encode(derived.handle().raw))
    })).unwrap_err();
    assert!(error.to_string().contains("source collection"));
    assert_eq!(inspected["observation"], f.inspect()["observation"]);
    let error = f.call("config_set_sync_telemetry", json!({
        "observation":inspected["observation"],
        "destination":{"root":format!("blake3:{}",hex::encode(derived.handle().raw)),"worker":"fixture"}
    })).unwrap_err();
    assert!(error.to_string().contains("source collection"));
    assert_eq!(inspected["observation"], f.inspect()["observation"]);
}

#[test]
fn native_sync_telemetry_uses_the_configured_pair_and_preserves_its_session() {
    use crate::sync_telemetry::Reporter;
    use std::time::Duration;
    use triblespace::core::{clock::epoch_now, collection::CollectionSnapshotExt};
    use triblespace_net::{dashboard::CountMetric, health::HealthSnapshot, reconcile::ReconcileStats, telemetry};

    let f = Fixture::new();
    let guard = || f.config.node.lock().unwrap();
    let (destination, other, signer) = {
        let mut guard = guard();
        let node = guard.as_mut().unwrap();
        let signer = node.writer.place();
        let policy = || faculties::collection_names::private_policy(signer);
        (node.pile.collection("destination", policy()).unwrap(),
         node.pile.collection("other", policy()).unwrap(), signer)
    };
    let health = HealthSnapshot {
        node: iroh_base::EndpointId::from_bytes(signer.as_bytes()).unwrap(),
        started_at: None, observed_at: None, store: Default::default(),
        collections: vec![], publication: Default::default(), blob_serving: Default::default(),
        peerings: vec![], grants: vec![], named_unselected: vec![],
    };
    let read = |collection| {
        let snapshot = guard().as_mut().unwrap().pile.snapshot().unwrap();
        let facts = snapshot.collection(collection).unwrap().view::<TribleSet>().unwrap();
        let now = epoch_now().to_tai_duration().total_nanoseconds();
        telemetry::observe(&facts, &snapshot, now, Duration::from_secs(180))
    };
    let configure = |target: Value| f.call("config_set_sync_telemetry", json!({
        "observation":f.inspect()["observation"], "destination":target,
    }));
    let choice = |root: CollectionHandle, worker: &str| json!({
        "root":format!("blake3:{}",hex::encode(root.raw)), "worker":worker,
    });
    let mut reporter = Reporter::default();
    let publish = |r: &mut Reporter| r.publish(guard().as_mut().unwrap(), &health);
    let count = || guard().as_mut().unwrap().pile.snapshot().unwrap().records().unwrap().count();

    assert_eq!(f.inspect()["sync_telemetry"], json!({"destination":null}));
    let before = count();
    publish(&mut reporter).unwrap();
    assert!(reporter.publisher().is_none());
    assert_eq!(before, count());
    let target = choice(destination.handle(), "app-sync");
    let stale = f.inspect()["observation"].clone();
    assert_eq!(configure(target.clone()).unwrap()["destination"], target);
    let observed = f.inspect()["observation"].clone();
    configure(target.clone()).unwrap();
    assert_eq!(observed, f.inspect()["observation"]);
    assert!(f.call("config_set_sync_telemetry", json!({"observation":stale,"destination":null})).is_err());
    assert!(configure(choice(destination.handle(), "bad\nlabel")).is_err());
    assert!(configure(json!({"root":target["root"]})).is_err());

    publish(&mut reporter).unwrap();
    reporter.publisher().unwrap().reconciled(
        &ReconcileStats { landed: 7, received_bytes: 321, pending_blobs: Some(2), ..Default::default() },
        Duration::from_millis(3),
    );
    publish(&mut reporter).unwrap();
    let reports = read(destination);
    let roles: BTreeSet<_> = reports.iter().map(|r| r.role.as_str()).collect();
    assert_eq!(roles, BTreeSet::from(["hydration","serve","repair","publication","process"]));
    assert_eq!(reports.len(), 5);
    assert!(reports.iter().all(|r| r.node == faculties::schemas::HealthEndpoint::from(signer) && r.worker == "app-sync" && r.session == reports[0].session));
    let hydration = reports.iter().find(|r| r.role == "hydration").unwrap();
    for (metric, value) in [(telemetry::Metric::Completed, 7), (telemetry::Metric::ReceivedBytes, 321),
                            (telemetry::Metric::Queued, 2), (telemetry::Metric::WorkNs, 3_000_000)] {
        assert_eq!(hydration.metrics.iter().find(|m| m.metric == metric).unwrap().value, CountMetric::Value(value));
    }
    assert!(read(other).is_empty());

    configure(choice(destination.handle(), "renamed-worker")).unwrap();
    publish(&mut reporter).unwrap();
    let after_rename = read(destination);
    let renamed = after_rename.iter().find(|r| r.worker == "renamed-worker" && r.role == "hydration").unwrap();
    assert_ne!(renamed.session, hydration.session);
    assert_eq!(renamed.metrics.iter().find(|m| m.metric == telemetry::Metric::Completed).unwrap().value, CountMetric::Value(0));
    assert_eq!(after_rename.len(), 10);

    // Competing complete proposals never select a root from one and a worker from the other.
    f.annotate(entity! {config::anchor:attrs::SYNC_TELEMETRY,
        config::selects:other.handle(), telemetry::attrs::worker:"other-worker"});
    assert!(f.inspect()["sync_telemetry"]["problem"].is_string());
    let before = count();
    assert!(publish(&mut reporter).is_err());
    assert!(reporter.publisher().is_none());
    assert_eq!(count(), before);
    configure(choice(other.handle(), "other-worker")).unwrap();
    publish(&mut reporter).unwrap();
    let next = read(other);
    assert_eq!(next.len(), 5);
    assert!(next.iter().all(|r| r.worker == "other-worker" && r.session != hydration.session));
    let next_hydration = next.iter().find(|r| r.role == "hydration").unwrap();
    assert_eq!(next_hydration.metrics.iter().find(|m| m.metric == telemetry::Metric::Completed).unwrap().value, CountMetric::Value(0));
    assert_eq!(read(destination).iter().map(|r| r.report).collect::<BTreeSet<_>>(),
               after_rename.iter().map(|r| r.report).collect::<BTreeSet<_>>());

    configure(Value::Null).unwrap();
    let before = count();
    publish(&mut reporter).unwrap();
    assert!(reporter.publisher().is_none());
    assert_eq!(count(), before);
}

#[test]
fn native_sync_telemetry_requires_effective_write_before_any_append() {
    use crate::sync_telemetry::Reporter;
    use triblespace::core::collection::{grant_collection_read, grant_collection_write};
    use triblespace_net::{health::HealthSnapshot, telemetry};

    let f = Fixture::new();
    let foreign = ed25519_dalek::SigningKey::from_bytes(&[72; 32]);
    let (root, signer) = {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let signer = node.writer.place();
        let root = node.pile.collection("readable", faculties::collection_names::private_policy(foreign.verifying_key())).unwrap().handle();
        grant_collection_read(&mut node.pile, root, &foreign, signer).unwrap();
        (root, signer)
    };
    let config = f.inspect();
    let result = f.call("config_set_sync_telemetry", json!({"observation":config["observation"],
        "destination":{"root":format!("blake3:{}", hex::encode(root.raw)), "worker":"controlled"}}));
    assert!(result.unwrap_err().to_string().contains("not admitted"));
    assert_eq!(config["observation"], f.inspect()["observation"]);
    f.annotate(entity! {config::anchor:attrs::SYNC_TELEMETRY,
        config::selects:root, telemetry::attrs::worker:"controlled"});
    let mut guard = f.config.node.lock().unwrap();
    let node = guard.as_mut().unwrap();
    let before = node.pile.snapshot().unwrap().records().unwrap().count();
    let health = HealthSnapshot {
        node: iroh_base::EndpointId::from_bytes(signer.as_bytes()).unwrap(),
        started_at: None, observed_at: None, store: Default::default(),
        collections: vec![], publication: Default::default(), blob_serving: Default::default(),
        peerings: vec![], grants: vec![], named_unselected: vec![],
    };
    let mut reporter = Reporter::default();
    assert!(reporter.publish(node, &health).is_err());
    assert_eq!(before, node.pile.snapshot().unwrap().records().unwrap().count());
    grant_collection_write(&mut node.pile, root, &foreign, signer).unwrap();
    reporter.publish(node, &health).unwrap();
    assert!(reporter.publisher().is_some());
}
#[test]
fn erp_reenable_uses_new_authority_even_when_a_previous_root_was_shared() {
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let role = faculties_erp::bookkeeping::DEFAULT_SCOPE_ID;
    let enable = |id: &Value| {
        owner.call("config_enable_workspace_erp", json!({
            "observation":owner.inspect()["observation"], "workspace":id,
        })).unwrap()["workspace"].clone()
    };
    let first_id = enable(&owner.create("Synthetic workspace"));
    let first = owner.workspace(&first_id);
    owner.share(&first_id, &recipient, "read_only", None).unwrap();
    let public_routes: Vec<_> = first.routes.iter().filter(|(id, _)| **id != role)
        .map(|(id, root)| json!({"role":workspace::role_name(*id).unwrap(),
            "root":format!("blake3:{}", hex::encode(root.raw))})).collect();
    let without = owner.call("config_edit_workspace", json!({
        "observation": owner.inspect()["observation"], "workspace": first_id, "routes": public_routes,
    })).unwrap()["workspace"].clone();
    let second = owner.workspace(&enable(&without));
    let mut guard = owner.config.node.lock().unwrap();
    let snap = guard.as_mut().unwrap().pile.snapshot().unwrap();
    let key = VerifyingKey::from_bytes(&recipient.config.binding.signer).unwrap();
    let original = triblespace::core::collection::Collection::<blobencodings::SimpleArchive>::open(&snap, first.routes[&role]).unwrap();
    let fresh = triblespace::core::collection::Collection::<blobencodings::SimpleArchive>::open(&snap, second.routes[&role]).unwrap();
    assert_ne!(original.handle(), fresh.handle());
    assert!(original.reader_is_admitted(&snap, key).unwrap());
    assert!(!fresh.reader_is_admitted(&snap, key).unwrap());
}

#[test]
fn newly_enrolled_workspace_cold_indexes_survive_remote_writes_and_reopen() {
    use triblespace::core::collection::{Collection, CollectionSnapshotExt};
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let id = owner.create("DESIGN WORKS / Geschäftsführung");
    let workspace = owner.workspace(&id);
    // These roles were missing from the former four-role declaration. Exercise
    // real enrollment and native evidence transfer, not manually supplied routes.
    let roles = [
        faculties::schemas::wiki::DEFAULT_SCOPE_ID,
        faculties::schemas::mail::DEFAULT_SCOPE_ID,
        faculties::schemas::memory::DEFAULT_SCOPE_ID,
        faculties::schemas::memory::DEFAULT_COMB_SCOPE_ID,
        faculties::schemas::planner::DEFAULT_SCOPE_ID,
        faculties::schemas::alarm::DEFAULT_SCOPE_ID,
        faculties::schemas::spawn::DEFAULT_SCOPE_ID,
    ];
    owner.share(&id, &recipient, "read_only", None).unwrap();
    let accepted = recipient.enroll_native(&owner, &workspace).unwrap();
    let enrolled = recipient.workspace(&accepted["workspace"]["workspace"]);
    assert_eq!(enrolled.routes, workspace.routes);
    for round in 0..2 {
        {
            let mut guard = owner.config.node.lock().unwrap();
            let node = guard.as_mut().unwrap();
            let snapshot = node.pile.snapshot().unwrap();
            for role in roles {
                let root = Collection::<blobencodings::SimpleArchive>::open(&snapshot, workspace.routes[&role]).unwrap();
                // Raw native remote write: no foreground faculty derives images.
                node.pile.commit(root, &node.writer.compat_signer().unwrap(), entity! { metadata::name: format!("remote round {round}") }).unwrap();
            }
            node.pile.flush().unwrap();
        }
        owner.replicate_to(&recipient, &workspace);
        recipient.reopen_node();
        assert!(recipient.run_node_maintenance());
        let mut guard = recipient.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let snapshot = node.pile.snapshot().unwrap();
        for role in roles {
            let root = Collection::<blobencodings::SimpleArchive>::open(&snapshot, enrolled.routes[&role]).unwrap();
            let (_, target) = faculties::storage::attach_fact_indexes(&mut node.pile, root).unwrap();
            let after = node.pile.snapshot().unwrap();
            let attached = after.attached(target).unwrap();
            assert!(attached.residual().is_empty(), "{role:X} at round {round}");
            let facts: faculties::storage::FactArchive = attached.view().unwrap();
            assert!(exists!(pattern!(&facts, [{metadata::name: format!("remote round {round}")}])));
        }
    }
}

#[cfg(any(feature = "embedded-mini", feature = "embedded-nano"))]
#[test]
fn local_turns_follow_the_workspace_run_and_only_its_linked_samples() -> Result<()> {
    check_local_turns(&Fixture::new())
}

#[cfg(any(feature = "embedded-mini", feature = "embedded-nano"))]
#[test]
fn local_turns_follow_the_active_node_after_a_switch() -> Result<()> {
    let f = Fixture::new();
    let binding = &f.config.binding;
    {
        let mut guard = f.config.node.lock().unwrap();
        guard.take().unwrap().close()?;
        crate::node_keys::switched_fixture(&binding.key);
        *guard = Some(NodeStore::open_node(&binding.pile, &binding.key)?);
    }
    check_local_turns(&f)
}

#[cfg(any(feature = "embedded-mini", feature = "embedded-nano"))]
fn check_local_turns(f: &Fixture) -> Result<()> {
    use drive::schema::{runtime, session, turn};
    use drive::telemetry::{TURN_COLLECTION_NAME, inkling::ink};
    use faculties::schemas::spawn;
    use triblespace::prelude::inlineencodings::NsTAIInterval;
    use triblespace::prelude::{Inline, TryToInline};
    let session_id = genid().id;
    let run = entity! { metadata::tag: spawn::KIND_RUN, session::in_session: session_id };
    let id = run.root().unwrap();
    let base_epoch = hifitime::Epoch::from_gregorian_utc(2026, 12, 17, 1, 0, 0, 0);
    let root = {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let runs = node.writer.private_collection(&mut node.pile, "spawn")?;
        node.writer.commit(&mut node.pile, runs, run)?;
        let telemetry = node
            .writer
            .private_collection(&mut node.pile, TURN_COLLECTION_NAME)?;
        let mut turns = Fragment::empty();
        for coord in 0..53u64 {
            let session = if coord == 52 { genid().id } else { session_id };
            let end_epoch = base_epoch + hifitime::Duration::from_seconds((coord + 1) as f64 * 2.0);
            let at: Inline<NsTAIInterval> = (end_epoch, end_epoch).try_to_inline().unwrap();
            let sample = if coord == 51 {
                entity! {
                    metadata::tag: ink::kind_turn_end, ink::generated_tokens: 4u64,
                    ink::first_token_seconds: 0.5f64, ink::turn_seconds: 1.25f64,
                    ink::speculative_steps: 2u64, ink::draft_proposed_tokens: 6u64,
                    ink::draft_accepted_tokens: 3u64,
                    ink::stop_reason: "do not return this text",
                }
            } else {
                entity! {
                    metadata::tag: ink::kind_turn_end, ink::generated_tokens: 4u64,
                    ink::first_token_seconds: 0.5f64, ink::turn_seconds: 1.25f64,
                    ink::stop_reason: "do not return this text",
                }
            };
            turns += entity! {
                metadata::tag: turn::kind_turn, metadata::created_at: at,
                session::in_session: session,
                turn::turn_coord: coord, turn::duration_ns: 1500000000u64, runtime::mind_sample*: sample,
            };
        }
        turns += entity! { metadata::tag: turn::kind_turn, session::in_session: session_id };
        node.writer.commit(&mut node.pile, telemetry, turns)?;
        node.pile.flush()?;
        runs.handle()
    };
    let workspace = f.put_local_workspace(
        "observed",
        BTreeMap::from([(spawn::DEFAULT_SCOPE_ID, root)]),
    );
    let read = |ws| {
        f.call(
            "config_local_turns",
            json!({"workspace":ws, "run":format!("{id:X}")}),
        )
    };
    let result = read(json!(format!("{workspace:X}")))?;
    let direct = |destination: &str| -> Result<Value> {
        let created = f.call("config_create_workspace", json!({
            "observation": f.inspect()["observation"],
            "label": "diagnostics",
            "destination": destination,
        }))?;
        Ok(created["workspace"].clone())
    };
    let same = direct(&format!("blake3:{}", hex::encode(root.raw)))?;
    let other = direct("new")?;
    assert_eq!(read(same)?, result);
    assert_eq!(
        read(other).unwrap_err().to_string(),
        "no Drive session linked to that run in this workspace"
    );
    let row = &result["sessions"][0];
    assert_eq!(row["session"], format!("{session_id:X}"));
    assert_eq!(row["drive_turn_count"], 53);
    assert_eq!(row["model_sample_count"], 52);
    assert_eq!(row["returned_sample_count"], 50);
    assert_eq!(row["truncated"], true);
    assert_eq!(row["samples"].as_array().unwrap().len(), 50);
    assert_eq!(row["samples"][0]["coord"], 51);
    assert_eq!(row["samples"][0]["drive_turn_ns"], 1500000000u64);
    let expected_end_51 = (base_epoch + hifitime::Duration::from_seconds(52.0 * 2.0))
        .to_tai_duration()
        .total_nanoseconds() as i64;
    let expected_start_2 = (base_epoch + hifitime::Duration::from_seconds(3.0 * 2.0))
        .to_tai_duration()
        .total_nanoseconds() as i64
        - 1_500_000_000;
    assert_eq!(row["samples"][0]["drive_turn_ended_at_tai_ns"], expected_end_51);
    assert_eq!(
        row["samples"][0]["drive_turn_started_at_tai_ns"],
        expected_end_51 - 1_500_000_000
    );
    assert_eq!(row["wall_coverage"]["known"], true);
    assert_eq!(row["wall_coverage"]["clock_monotone"], true);
    assert_eq!(row["wall_coverage"]["tail_open"], true);
    assert_eq!(row["wall_coverage"]["stamped_sample_count"], 50);
    assert_eq!(row["wall_coverage"]["unstamped_sample_count"], 0);
    assert_eq!(row["wall_coverage"]["first_started_at_tai_ns"], expected_start_2);
    assert_eq!(row["wall_coverage"]["last_ended_at_tai_ns"], expected_end_51);
    assert_eq!(row["samples"][0]["continuation_tokens_per_second"], 4.0);
    assert_eq!(row["samples"][0]["speculative_steps"], 2);
    assert_eq!(row["samples"][0]["draft_proposed_tokens"], 6);
    assert_eq!(row["samples"][0]["draft_accepted_tokens"], 3);
    assert_eq!(row["samples"][0]["draft_acceptance_rate"], 0.5);
    assert!(row["samples"][1]["speculative_steps"].is_null());
    assert!(row["samples"][1]["draft_acceptance_rate"].is_null());
    assert!(row["samples"][0]["input_tokens"].is_null());
    assert!(row["samples"][0]["prefill_tokens_per_second"].is_null());
    assert!(!result.to_string().contains("do not return"));
    let wrong = read(f.create("another workspace")).unwrap_err();
    assert_eq!(
        wrong.to_string(),
        "no Drive session linked to that run in this workspace"
    );
    Ok(())
}

#[cfg(any(feature = "embedded-mini", feature = "embedded-nano"))]
#[test]
fn local_turns_marks_unknown_wall_coverage_on_sentinel_or_backwards_clock() -> Result<()> {
    use drive::schema::{runtime, session, turn};
    use drive::telemetry::{TURN_COLLECTION_NAME, inkling::ink};
    use faculties::schemas::spawn;
    use triblespace::prelude::inlineencodings::NsTAIInterval;
    use triblespace::prelude::{Inline, TryToInline};

    let f = Fixture::new();
    let s_sentinel = genid().id;
    let s_backwards = genid().id;
    let s_mixed = genid().id;
    let run_sentinel = entity! { metadata::tag: spawn::KIND_RUN, session::in_session: s_sentinel };
    let id_sentinel = run_sentinel.root().unwrap();
    let run_backwards = entity! { metadata::tag: spawn::KIND_RUN, session::in_session: s_backwards };
    let id_backwards = run_backwards.root().unwrap();
    let run_mixed = entity! { metadata::tag: spawn::KIND_RUN, session::in_session: s_mixed };
    let id_mixed = run_mixed.root().unwrap();
    let t_sentinel = hifitime::Epoch::from_gregorian_utc(1970, 1, 1, 0, 0, 0, 0);
    let t_later = hifitime::Epoch::from_gregorian_utc(2026, 12, 17, 1, 10, 20, 0);
    let t_earlier = hifitime::Epoch::from_gregorian_utc(2026, 12, 17, 1, 10, 10, 0);
    let root = {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let runs = node.writer.private_collection(&mut node.pile, "spawn")?;
        node.writer.commit(&mut node.pile, runs, run_sentinel)?;
        node.writer.commit(&mut node.pile, runs, run_backwards)?;
        node.writer.commit(&mut node.pile, runs, run_mixed)?;
        let telemetry = node
            .writer
            .private_collection(&mut node.pile, TURN_COLLECTION_NAME)?;
        let sample = || {
            entity! {
                metadata::tag: ink::kind_turn_end, ink::generated_tokens: 4u64,
                ink::first_token_seconds: 0.5f64, ink::turn_seconds: 1.25f64,
            }
        };
        let at_sent: Inline<NsTAIInterval> = (t_sentinel, t_sentinel).try_to_inline().unwrap();
        let at_hi: Inline<NsTAIInterval> = (t_later, t_later).try_to_inline().unwrap();
        let at_lo: Inline<NsTAIInterval> = (t_earlier, t_earlier).try_to_inline().unwrap();
        let mut turns = Fragment::empty();
        turns += entity! {
            metadata::tag: turn::kind_turn, metadata::created_at: at_sent,
            session::in_session: s_sentinel, turn::turn_coord: 0u64,
            turn::duration_ns: 1_000_000_000u64, runtime::mind_sample*: sample(),
        };
        turns += entity! {
            metadata::tag: turn::kind_turn, metadata::created_at: at_hi,
            session::in_session: s_backwards, turn::turn_coord: 0u64,
            turn::duration_ns: 1_000_000_000u64, runtime::mind_sample*: sample(),
        };
        turns += entity! {
            metadata::tag: turn::kind_turn, metadata::created_at: at_lo,
            session::in_session: s_backwards, turn::turn_coord: 1u64,
            turn::duration_ns: 1_000_000_000u64, runtime::mind_sample*: sample(),
        };
        // Mixed pair (Astra 8be953ee): valid row at coord 0 followed by 1970 sentinel at coord 1.
        turns += entity! {
            metadata::tag: turn::kind_turn, metadata::created_at: at_lo,
            session::in_session: s_mixed, turn::turn_coord: 0u64,
            turn::duration_ns: 1_000_000_000u64, runtime::mind_sample*: sample(),
        };
        turns += entity! {
            metadata::tag: turn::kind_turn, metadata::created_at: at_sent,
            session::in_session: s_mixed, turn::turn_coord: 1u64,
            turn::duration_ns: 1_000_000_000u64, runtime::mind_sample*: sample(),
        };
        node.writer.commit(&mut node.pile, telemetry, turns)?;
        node.pile.flush()?;
        runs.handle()
    };
    let workspace = f.put_local_workspace(
        "observed",
        BTreeMap::from([(spawn::DEFAULT_SCOPE_ID, root)]),
    );
    let res_s = f.call(
        "config_local_turns",
        json!({"workspace": format!("{workspace:X}"), "run": format!("{id_sentinel:X}")}),
    )?;
    let row_s = &res_s["sessions"][0];
    assert_eq!(row_s["truncated"], false);
    assert!(row_s["samples"][0]["drive_turn_ended_at_tai_ns"].is_null());
    assert!(row_s["samples"][0]["drive_turn_started_at_tai_ns"].is_null());
    assert_eq!(row_s["wall_coverage"]["known"], false);
    assert_eq!(row_s["wall_coverage"]["unstamped_sample_count"], 1);
    assert!(row_s["wall_coverage"]["first_started_at_tai_ns"].is_null());
    assert!(row_s["wall_coverage"]["last_ended_at_tai_ns"].is_null());

    let res_b = f.call(
        "config_local_turns",
        json!({"workspace": format!("{workspace:X}"), "run": format!("{id_backwards:X}")}),
    )?;
    let row_b = &res_b["sessions"][0];
    assert_eq!(row_b["wall_coverage"]["known"], false);
    assert_eq!(row_b["wall_coverage"]["clock_monotone"], false);
    assert_eq!(row_b["wall_coverage"]["tail_open"], true);
    assert!(row_b["wall_coverage"]["first_started_at_tai_ns"].is_null());
    assert!(row_b["wall_coverage"]["last_ended_at_tai_ns"].is_null());

    // Mixed pair: newest-first ordering (coord 1 sentinel first, coord 0 valid second),
    // wall_coverage bounds cover only the valid stamped subset (stamped=1, unstamped=1).
    let res_m = f.call(
        "config_local_turns",
        json!({"workspace": format!("{workspace:X}"), "run": format!("{id_mixed:X}")}),
    )?;
    let row_m = &res_m["sessions"][0];
    let lo_end = t_earlier.to_tai_duration().total_nanoseconds() as i64;
    assert_eq!(row_m["samples"][0]["coord"], 1);
    assert!(row_m["samples"][0]["drive_turn_ended_at_tai_ns"].is_null());
    assert_eq!(row_m["samples"][1]["coord"], 0);
    assert_eq!(row_m["samples"][1]["drive_turn_ended_at_tai_ns"], lo_end);
    assert_eq!(row_m["wall_coverage"]["known"], true);
    assert_eq!(row_m["wall_coverage"]["clock_monotone"], true);
    assert_eq!(row_m["wall_coverage"]["stamped_sample_count"], 1);
    assert_eq!(row_m["wall_coverage"]["unstamped_sample_count"], 1);
    assert_eq!(
        row_m["wall_coverage"]["first_started_at_tai_ns"],
        lo_end - 1_000_000_000
    );
    assert_eq!(row_m["wall_coverage"]["last_ended_at_tai_ns"], lo_end);
    Ok(())
}

#[test]
fn edit_adds_one_fresh_private_rules_route_without_replacing_existing_routes() {
    let owner = Fixture::new();
    let source = owner.workspace(&owner.create("Colony"));
    let role = faculties::schemas::rules::DEFAULT_SCOPE_ID;
    let mut partial = source.clone();
    let original = partial.routes.remove(&role).unwrap();
    let id = {
        let mut guard = owner.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let view = node.config().unwrap();
        node.put_workspace(&view, &partial).unwrap()
    };
    let before = owner.inspect()["observation"].clone();
    let proofs = owner.proofs();
    let edit = |role: &str| json!({"workspace":format!("{id:X}"),"observation":before,"add_private_role":role});
    assert!(owner.call("config_edit_workspace", edit("no-such-role")).is_err());
    assert!(owner.call("config_edit_workspace", edit("compass")).is_err());
    assert_eq!(owner.inspect()["observation"], before);
    let response = owner.call("config_edit_workspace", edit("rules")).unwrap();
    let mut changed = owner.workspace(&response["workspace"]);
    assert_eq!(changed.anchor, source.anchor);
    assert_eq!(changed.label, source.label);
    let added = changed.routes.remove(&role).unwrap();
    assert_ne!(added, original);
    assert_eq!(changed.routes, partial.routes);
    assert_eq!(proofs, owner.proofs());
    assert!(owner.call("config_edit_workspace", edit("rules")).is_err());
    let mut guard = owner.config.node.lock().unwrap();
    let view = guard.as_mut().unwrap().config().unwrap();
    assert!(view.workspace(id).unwrap().is_none());
    assert!(crate::rule_evaluation::routed_roots(&view).unwrap().contains(&added));
}

#[test]
fn workspace_selector_follows_unmarked_additions_and_explicit_edits_only_on_new_calls() {
    let owner = Fixture::new();
    // Mirror the legacy upgrade in scratch: a second anchor inherits 31
    // routes and then gains receipts and Code through ordinary route edits.
    let mut roots = owner.workspace(&owner.create("Liora")).routes;
    roots.remove(&faculties::schemas::rules::DEFAULT_SCOPE_ID);
    roots.remove(&faculties::schemas::orient::RECEIPTS_SCOPE_ID);
    roots.remove(&faculties::schemas::code::DEFAULT_SCOPE_ID);
    let role = faculties::schemas::memory::DEFAULT_SCOPE_ID;
    let retained = roots[&role];
    let wiki = faculties::schemas::wiki::DEFAULT_SCOPE_ID;
    for key in roots.keys().copied().filter(|k| *k != role && *k != wiki).skip(29).collect::<Vec<_>>() {
        roots.remove(&key);
    }
    assert_eq!(roots.len(), 31);
    let id = owner.put_local_workspace("Sky CC", roots);
    let mut personal = owner.workspace(&json!(format!("{id:X}")));
    let mut other = Workspace::new("Work");
    owner.grow_workspace(&mut other, "memory-journal");
    let save = |value: &mut Workspace| {
        let mut guard = owner.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let view = node.config().unwrap();
        value.id = node.put_workspace(&view, value).unwrap();
    };
    let resolve = |name: &str| owner.config.node.lock().unwrap().as_mut().unwrap()
        .config().unwrap().select_workspace(name);
    personal.id = owner.grow_workspace(&mut personal, faculties::schemas::orient::RECEIPT_COLLECTION_NAME);
    assert_eq!(resolve("Sky CC").unwrap(), personal);
    personal.id = owner.grow_workspace(&mut personal, "code");
    assert_eq!(personal.routes.len(), 33);
    let pinned = resolve("Sky CC").unwrap();
    assert_eq!(pinned, personal);
    other.routes.insert(wiki, personal.routes[&wiki]);
    save(&mut other);
    let work = resolve("Work").unwrap();
    assert_eq!(pinned.routes[&wiki], work.routes[&wiki]);
    assert_ne!(pinned.routes[&role], work.routes[&role]);

    personal.routes.insert(role, work.routes[&role]);
    save(&mut personal);
    assert_eq!(resolve("Sky CC").unwrap(), personal);
    assert_eq!(pinned.routes[&role], retained);
    assert!(resolve(&format!("{:X}", pinned.id)).is_err());
    personal.label = "Personal".into();
    save(&mut personal);
    assert_eq!(resolve("Sky CC").unwrap(), personal);
    assert_eq!(resolve("Personal").unwrap(), personal);
}

#[test]
fn config_list_collections_exposes_keyed_derive_only_inventory_and_hides_unauthorized_derived() {
    use triblespace::core::blob::Blob;
    use triblespace::core::capability::capability_action;
    use triblespace::core::collection::{
        ACTION_READ, ACTION_WRITE, DeriveMapping, KeyedDerive, KeyedFoundation, SourceLocator,
        descriptor, successor::quorum_binding,
    };
    use triblespace::core::repo::KeyedCommitStore;
    use triblespace::core::signing::{Signer, SigningPublicKey, SigningSignature};

    struct SimpleDerive;
    impl DeriveMapping for SimpleDerive {
        type Source = blobencodings::SimpleArchive;
        type Target = blobencodings::SimpleArchive;
        fn fragment(&self) -> Fragment {
            entity! {
                metadata::tag: triblespace::core::collection::records::KIND_COLLECTION_MAPPING,
                triblespace::core::collection::records::mapping_algorithm: Id::new([0xB1; 16]).unwrap(),
            }
        }
        fn bind(
            _: &Fragment,
            _: &Fragment,
        ) -> Result<Self, triblespace::core::collection::CollectionOperationError> {
            Ok(Self)
        }
        fn map<R: triblespace::core::repo::StoreRead>(
            &self,
            source: &Blob<blobencodings::SimpleArchive>,
            _reader: &R,
        ) -> Result<Blob<blobencodings::SimpleArchive>, triblespace::core::collection::CollectionOperationError> {
            Ok(source.clone())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let bootstrap = Bootstrap::new(dir.path());
    let legacy = init::prepare(&bootstrap).unwrap();
    crate::node_keys::switched_fixture(&bootstrap.key);
    let binding = NodeBinding {
        pile: bootstrap.pile.clone(),
        key: bootstrap.key.clone(),
        signer: legacy.verifying_key().to_bytes(),
    };
    let mut node_store = NodeStore::open_node(&bootstrap.pile, &bootstrap.key).unwrap();
    let typed = match &node_store.writer {
        crate::node_keys::NodeWriter::Keyed(keyed) => keyed.signer().clone(),
        _ => panic!("expected switched keyed writer"),
    };
    let stranger = Signer::ml_dsa_44_from_seed(&[0xD4; 32]).unwrap();

    let own_rw = quorum_binding(
        entity! { capability_action: ACTION_READ },
        [typed.public_key()],
        1,
    )
    .unwrap()
        + quorum_binding(
            entity! { capability_action: ACTION_WRITE },
            [typed.public_key()],
            1,
        )
        .unwrap();
    let stranger_rw = quorum_binding(
        entity! { capability_action: ACTION_READ },
        [stranger.public_key()],
        1,
    )
    .unwrap()
        + quorum_binding(
            entity! { capability_action: ACTION_WRITE },
            [stranger.public_key()],
            1,
        )
        .unwrap();

    let src = node_store
        .pile
        .register_collection::<blobencodings::SimpleArchive>(
            descriptor::named_with_policies::<blobencodings::SimpleArchive>(
                "mcp-derive-source",
                own_rw.clone(),
            ),
        )
        .unwrap();
    let derived = node_store
        .pile
        .derive_with(src, SimpleDerive, own_rw)
        .unwrap();
    let priv_src = node_store
        .pile
        .register_collection::<blobencodings::SimpleArchive>(
            descriptor::named_with_policies::<blobencodings::SimpleArchive>(
                "mcp-stranger-source",
                stranger_rw.clone(),
            ),
        )
        .unwrap();
    let priv_derived = node_store
        .pile
        .derive_with(priv_src, SimpleDerive, stranger_rw)
        .unwrap();

    let out_blob = node_store
        .pile
        .put::<blobencodings::SimpleArchive, _>(entity! { metadata::name: "v" }.facts().clone())
        .unwrap();
    let (claim, pk, sig) = KeyedDerive::sign(
        &typed,
        derived.handle(),
        SourceLocator::of([0x11; 32]),
        out_blob.into(),
    )
    .unwrap();
    node_store.pile.put::<SigningPublicKey, _>(pk).unwrap();
    node_store.pile.put::<SigningSignature, _>(sig).unwrap();
    node_store
        .pile
        .insert_keyed_foundation(&KeyedFoundation::Derive(claim))
        .unwrap();

    let (pclaim, ppk, psig) = KeyedDerive::sign(
        &stranger,
        priv_derived.handle(),
        SourceLocator::of([0x22; 32]),
        out_blob.into(),
    )
    .unwrap();
    node_store.pile.put::<SigningPublicKey, _>(ppk).unwrap();
    node_store.pile.put::<SigningSignature, _>(psig).unwrap();
    node_store
        .pile
        .insert_keyed_foundation(&KeyedFoundation::Derive(pclaim))
        .unwrap();
    node_store.pile.flush().unwrap();

    let node = Arc::new(Mutex::new(Some(node_store)));
    let (stop, _) = tokio::sync::watch::channel(false);
    let (services, _) = ServiceControl::new(Default::default(), stop);
    let cfg = ConfigMcp::new(binding, node, "http://127.0.0.1:41773/".into(), 41773, services);

    let listed: Value = serde_json::from_str(&call(&cfg, "config_list_collections", json!({})).unwrap()).unwrap();
    let derived_rows = listed["derived"].as_array().unwrap();
    assert_eq!(derived_rows.len(), 1, "only READ-admitted derived row appears: {listed}");
    assert_eq!(
        derived_rows[0]["handle"],
        format!("blake3:{}", hex::encode(derived.handle().raw))
    );
    assert_eq!(
        derived_rows[0]["source"],
        format!("blake3:{}", hex::encode(src.handle().raw))
    );
    assert_eq!(derived_rows[0]["backing"], "record-backed");
    assert_eq!(derived_rows[0]["record_claims"]["keyed_derives"], 1);
    assert_eq!(derived_rows[0]["record_claims"]["total"], 1);
    assert_eq!(derived_rows[0]["read"], true);
    assert_eq!(derived_rows[0]["write"], true);
    assert!(derived_rows[0].get("model").is_none());

    // Private derived handle and its source must not appear anywhere in the MCP JSON.
    let serialized = listed.to_string();
    assert!(!serialized.contains(&hex::encode(priv_derived.handle().raw)));
    assert!(!serialized.contains(&hex::encode(priv_src.handle().raw)));

    let breakdown = &listed["unavailable_breakdown"];
    let sum = breakdown["derived_admitted"].as_u64().unwrap()
        + breakdown["attached"].as_u64().unwrap()
        + breakdown["missing_descriptor"].as_u64().unwrap()
        + breakdown["other"].as_u64().unwrap();
    assert_eq!(sum, listed["unavailable_count"].as_u64().unwrap());
    assert_eq!(breakdown["derived_admitted"], 1);
    assert!(breakdown["other"].as_u64().unwrap() >= 1);
}

#[test]
fn config_mcp_manages_trusted_faculty_collections_and_open_world_custom_roles() {
    let f = Fixture::new();

    // 1. config_list_collections advertises substrate "faculty" and "faculty-selection" roles.
    let listed = f.call("config_list_collections", json!({})).unwrap();
    let role_names: BTreeSet<&str> = listed["roles"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["role"].as_str())
        .collect();
    assert!(role_names.contains("faculty"), "{role_names:?}");
    assert!(role_names.contains("faculty-selection"), "{role_names:?}");

    // 2. Create a workspace and add both "faculty" and an open-world 32-hex custom domain role ID.
    let ws1 = f.create("Open-World Studio");
    let obs = f.inspect()["observation"].clone();
    let ws2 = f
        .call(
            "config_edit_workspace",
            json!({
                "observation": obs,
                "workspace": ws1,
                "add_private_role": "faculty",
            }),
        )
        .unwrap()["workspace"]
        .as_str()
        .unwrap()
        .to_owned();

    let custom_role = format!("{:X}", genid().id);
    let obs = f.inspect()["observation"].clone();
    let ws3 = f
        .call(
            "config_edit_workspace",
            json!({
                "observation": obs,
                "workspace": ws2,
                "add_private_role": custom_role,
            }),
        )
        .unwrap()["workspace"]
        .as_str()
        .unwrap()
        .to_owned();

    // Inspect confirms both routes exist; custom role carries exact 32-hex role_id and role=null.
    let inspected = f.inspect();
    assert_eq!(inspected["trusted_faculty_collections"], json!([]));
    assert_eq!(inspected["trusted_faculty_collection_conflicts"], json!([]));
    let ws_obj = inspected["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"].as_str() == Some(ws3.as_str()))
        .unwrap();
    let faculty_root = ws_obj["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"].as_str() == Some("faculty"))
        .unwrap()["root"]
        .as_str()
        .unwrap()
        .to_owned();
    let custom_root = ws_obj["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role_id"].as_str() == Some(custom_role.as_str()))
        .unwrap();
    assert!(custom_root["role"].is_null());
    let custom_root_handle = custom_root["root"].as_str().unwrap().to_owned();

    // Also route a second workspace explicitly using "faculty" + the 32-hex custom role ID.
    let obs = f.inspect()["observation"].clone();
    let ws_explicit = f
        .call(
            "config_create_workspace",
            json!({
                "observation": obs,
                "label": "Explicit Custom Role WS",
                "routes": [
                    {"role": "faculty", "root": faculty_root},
                    {"role": custom_role, "root": custom_root_handle},
                ]
            }),
        )
        .unwrap()["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!ws_explicit.is_empty());

    // 3. Trust refusals: unknown handle and foreign denied collection (READ=false).
    let foreign = ed25519_dalek::SigningKey::from_bytes(&[91; 32]);
    let denied_root = {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let col = node
            .pile
            .collection(
                "foreign denied faculty",
                faculties::collection_names::private_policy(foreign.verifying_key()),
            )
            .unwrap();
        format!("blake3:{}", hex::encode(col.handle().raw))
    };
    let obs = f.inspect()["observation"].clone();
    assert!(
        f.call(
            "config_set_trusted_faculty_collection",
            json!({"observation": obs, "root": format!("blake3:{}", "ee".repeat(32)), "trusted": true}),
        )
        .is_err()
    );
    assert!(
        f.call(
            "config_set_trusted_faculty_collection",
            json!({"observation": obs, "root": denied_root, "trusted": true}),
        )
        .unwrap_err()
        .to_string()
        .contains("READ")
    );

    // 4. Trust faculty_root cleanly; stale observation is refused.
    let stale_obs = f.inspect()["observation"].clone();
    let trusted_reply = f
        .call(
            "config_set_trusted_faculty_collection",
            json!({"observation": stale_obs, "root": faculty_root, "trusted": true}),
        )
        .unwrap();
    assert_eq!(trusted_reply["trusted"], json!(true));
    assert_eq!(
        trusted_reply["trusted_faculty_collections"],
        json!([faculty_root])
    );
    assert_eq!(trusted_reply["trusted_faculty_collection_conflicts"], json!([]));
    assert!(
        f.call(
            "config_set_trusted_faculty_collection",
            json!({"observation": stale_obs, "root": faculty_root, "trusted": false}),
        )
        .is_err()
    );

    // 5. Open-world conflicting maximal head (enrolled=false without superseding) fails closed AND is reported.
    let faculty_handle = parse_handle(&faculty_root).unwrap();
    f.annotate(entity! {
        metadata::tag: attrs::TRUSTED_FACULTY_COLLECTION,
        attrs::trusted_faculty_collection: faculty_handle,
        attrs::enrolled: false,
    });
    let conflicted = f.inspect();
    assert_eq!(conflicted["trusted_faculty_collections"], json!([]));
    assert_eq!(
        conflicted["trusted_faculty_collection_conflicts"],
        json!([faculty_root])
    );

    // 6. Explicit revoke supersedes all maximal heads and clears the conflict.
    let revoked = f
        .call(
            "config_set_trusted_faculty_collection",
            json!({
                "observation": conflicted["observation"],
                "root": faculty_root,
                "trusted": false,
            }),
        )
        .unwrap();
    assert_eq!(revoked["trusted"], json!(false));
    assert_eq!(revoked["trusted_faculty_collections"], json!([]));
    assert_eq!(revoked["trusted_faculty_collection_conflicts"], json!([]));

    // 7. Revoking an unresident handle is still permitted.
    let obs = f.inspect()["observation"].clone();
    let unresident = format!("blake3:{}", "dd".repeat(32));
    assert_eq!(
        f.call(
            "config_set_trusted_faculty_collection",
            json!({"observation": obs, "root": unresident, "trusted": false}),
        )
        .unwrap()["trusted"],
        json!(false)
    );
}

#[test]
fn workspace_history_survives_withdrawal_without_reactivating_old_ids() {
    let f = Fixture::new();
    let id = f.create("Before");
    let next = f.call("config_edit_workspace", json!({
        "observation": f.inspect()["observation"], "workspace": id, "label": "After"
    })).unwrap()["workspace"].clone();
    f.call("config_remove_workspace", json!({
        "observation": f.inspect()["observation"], "workspace": next
    })).unwrap();
    let before = std::fs::read(&f.config.binding.pile).unwrap();
    let history = f.call("config_workspace_history", json!({})).unwrap();
    assert_eq!(std::fs::read(&f.config.binding.pile).unwrap(), before);
    assert!(history.get("legacy_config").is_none());
    let states = history["active_config"].as_array().unwrap();
    assert_eq!(states.len(), 3);
    let first = states.iter().find(|r| r["revision"] == id).unwrap();
    let second = states.iter().find(|r| r["revision"] == next).unwrap();
    let last = states.iter().find(|r| r["head"] == true).unwrap();
    assert_eq!(first["labels"], json!(["Before"]));
    assert_eq!(second["labels"], json!(["After"]));
    assert_eq!(second["supersedes"], json!([id]));
    assert_eq!(last["supersedes"], json!([next]));
    assert_eq!(last["withdrawn"], true);
    assert_eq!(last["roles"], json!([]));
    assert_eq!(first["roles"], second["roles"]);
    assert_eq!(f.inspect()["workspaces"], json!([]));
    for old in [id, next] {
        assert!(call(&f.dispatch, "goals_list", json!({"workspace":old})).is_err());
    }
}

#[test]
fn single_collection_workspace_resolves_mentions_without_crossing_projects() {
    use faculties::schemas::{compass, relations};
    use triblespace::core::collection::{Collection, CollectionSnapshotExt};

    let f = Fixture::new();
    let create = || {
        f.call(
            "config_create_workspace",
            json!({"observation": f.inspect()["observation"], "label":"Research", "collection":"new"}),
        ).unwrap()["workspace"].clone()
    };
    let a = create();
    let b = create();
    let one = f.workspace(&a);
    let two = f.workspace(&b);
    let root = one.routes[&compass::DEFAULT_SCOPE_ID];
    assert_eq!(one.routes[&relations::DEFAULT_SCOPE_ID], root);
    assert!(one.routes.values().all(|other| *other == root));
    assert!(two.routes.values().all(|other| *other != root));
    let error = call(&f.dispatch, "memory_create", json!({
        "workspace":a, "summary":"must not land in Research"
    })).unwrap_err();
    assert!(format!("{error:#}").contains("memory-journal"), "{error:#}");
    let person = call(&f.dispatch, "relations_add", json!({"workspace":a,"label":"Juniper"})).unwrap();
    let added = call(&f.dispatch, "goals_add", json!({"workspace":a,"title":"Read with @Juniper"})).unwrap();
    let person = Id::from_hex(person.lines().find_map(|s| s.strip_prefix("person: ")).unwrap()).unwrap();
    let goal = Id::from_hex(added.lines().find_map(|s| s.strip_prefix("Added goal ")).unwrap()).unwrap();
    f.dispatch.close().unwrap();
    assert!(call(&f.dispatch, "goals_list", json!({"workspace":a})).unwrap().contains("Read with @Juniper"));
    assert!(call(&f.dispatch, "relations_list", json!({"workspace":a})).unwrap().contains("Juniper"));
    for tool in ["goals_list", "relations_list"] {
        assert!(!call(&f.dispatch, tool, json!({"workspace":b})).unwrap().contains("Juniper"));
    }
    let mut guard = f.config.node.lock().unwrap();
    let snapshot = guard.as_mut().unwrap().pile.snapshot().unwrap();
    let source = Collection::<blobencodings::SimpleArchive>::open(&snapshot, root).unwrap();
    let facts: TribleSet = snapshot.collection(source).unwrap().view().unwrap();
    assert!(exists!(pattern!(&facts, [{ goal @ compass::board::mention: person }])));
}

#[test]
fn single_collection_workspace_activates_only_an_admitted_root() {
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let create = |source: &str| json!({
        "observation": recipient.inspect()["observation"], "label": "Local", "collection": source
    });
    let id = owner.call("config_create_workspace", json!({
        "observation":owner.inspect()["observation"], "label":"Research", "collection":"new"
    })).unwrap()["workspace"].clone();
    let original = owner.workspace(&id);
    let handle = &root_handles(&original)[0];
    owner.publish_descriptors_to(&recipient, &original);
    assert!(recipient.call("config_create_workspace", create(handle)).is_err());
    let mut ambiguous = create("new");
    ambiguous["routes"] = json!([{"role":"compass","root":handle}]);
    assert!(recipient.call("config_create_workspace", ambiguous).is_err());
    assert_eq!(recipient.inspect()["workspaces"], json!([]));
    owner.deliver(original.id, &original, &recipient);
    let accepted = recipient.call("config_create_workspace", create(handle)).unwrap();
    let local = recipient.workspace(&accepted["workspace"]);
    assert_eq!(local.routes, original.routes);
    assert_eq!(local.label, "Local");
    assert!(recipient.admission(&local).iter().all(|pair| *pair == (true, false)));
    assert!(call(&recipient.dispatch, "goals_add", json!({
        "workspace":accepted["workspace"], "title":"read_denied"
    })).is_err());
}

#[test]
fn consolidate_workspace_carries_keyed_multi_collection_project_preserving_erp_custom_and_protected_roles() {
    use crate::workspace::Workspace;
    use faculties::schemas::{compass, files, memory, orient, relations, wiki};
    use triblespace::core::collection::{
        Collection, CollectionSnapshotExt, CollectionStoreExt, KeyedCommitStoreExt,
    };
    use triblespace::core::metadata::MetaDescribe;

    let dir = tempfile::tempdir().unwrap();
    let bootstrap = Bootstrap::new(dir.path());
    let legacy = init::prepare(&bootstrap).unwrap();
    crate::node_keys::switched_fixture(&bootstrap.key);
    let binding = NodeBinding {
        pile: bootstrap.pile.clone(),
        key: bootstrap.key.clone(),
        signer: legacy.verifying_key().to_bytes(),
    };
    let mut store = NodeStore::open_node(&bootstrap.pile, &bootstrap.key).unwrap();
    let typed = match &store.writer {
        crate::node_keys::NodeWriter::Keyed(keyed) => keyed.signer().clone(),
        _ => panic!("expected switched keyed writer"),
    };

    let mk_keyed = |store: &mut NodeStore, name: &str| {
        let bindings = store.writer.private_bindings().unwrap();
        let col: Collection<blobencodings::SimpleArchive> = store
            .pile
            .register_collection(entity! {
                metadata::tag: triblespace::core::collection::records::KIND_COLLECTION_DESCRIPTOR,
                triblespace::core::collection::records::collection_name: name,
                triblespace::core::capability::policy::resource_policy*: bindings,
                triblespace::core::collection::records::collection_representation*:
                    <blobencodings::SimpleArchive as MetaDescribe>::describe(),
            })
            .unwrap();
        col
    };

    let c_goals = mk_keyed(&mut store, "work-goals");
    let c_relations = mk_keyed(&mut store, "work-relations");
    let c_knowledge = mk_keyed(&mut store, "work-knowledge");
    let c_files = mk_keyed(&mut store, "work-files");
    let c_erp = mk_keyed(&mut store, "work-erp");
    let c_partial = mk_keyed(&mut store, "partial-target");
    let c_custom = mk_keyed(&mut store, "work-custom");
    let c_memory = mk_keyed(&mut store, "private-memory");
    let c_receipts = mk_keyed(&mut store, "local-receipts");
    let custom_role = *genid();
    let erp_role = faculties_erp::bookkeeping::DEFAULT_SCOPE_ID;

    let mut ws = Workspace::new("work/management");
    ws.routes.insert(compass::DEFAULT_SCOPE_ID, c_goals.handle());
    ws.routes.insert(relations::DEFAULT_SCOPE_ID, c_relations.handle());
    ws.routes.insert(wiki::DEFAULT_SCOPE_ID, c_knowledge.handle());
    ws.routes.insert(files::DEFAULT_SCOPE_ID, c_files.handle());
    ws.routes.insert(erp_role, c_erp.handle());
    ws.routes.insert(custom_role, c_custom.handle());
    ws.routes.insert(memory::DEFAULT_SCOPE_ID, c_memory.handle());
    ws.routes.insert(orient::RECEIPTS_SCOPE_ID, c_receipts.handle());

    let view = store.config().unwrap();
    let ws_rev = store.put_workspace(&view, &ws).unwrap();

    // Write keyed commits directly into erp, custom, and memory collections.
    let custom_tag = *genid();
    let erp_tag = *genid();
    let mem_tag = *genid();
    let erp = entity! { metadata::tag: erp_tag };
    store.pile.commit_keyed_fragment(c_partial, &typed, erp.clone()).unwrap();
    let unrelated = *genid();
    store.pile.commit_keyed_fragment(c_partial, &typed, entity! { metadata::tag: unrelated }).unwrap();
    store
        .pile
        .commit_keyed_fragment(c_erp, &typed, erp)
        .unwrap();
    store
        .pile
        .commit_keyed_fragment(c_custom, &typed, entity! { metadata::tag: custom_tag })
        .unwrap();
    store
        .pile
        .commit_keyed_fragment(c_memory, &typed, entity! { metadata::tag: mem_tag })
        .unwrap();
    store.pile.flush().unwrap();

    let node = Arc::new(Mutex::new(Some(store)));
    let (stop_tx, _stop_rx) = tokio::sync::watch::channel(false);
    let (services, _rx) = ServiceControl::new(Default::default(), stop_tx);
    let config = ConfigMcp::new(binding.clone(), node.clone(), "http://127.0.0.1:0/".into(), 0, services);
    let reader = node.clone();
    let dispatch = WorkspaceDispatch::new(binding.clone(), move || {
        reader.lock().unwrap().as_mut().unwrap().config()
    })
    .unwrap();
    let parse_call = |cfg: &ConfigMcp, name: &str, args: Value| -> Result<Value> {
        serde_json::from_str(&call(cfg, name, args)?).map_err(Into::into)
    };

    let ws_hex = format!("{ws_rev:X}");
    // Write real faculty data via keyed WorkspaceDispatch (Relations + Goals mention + Knowledge).
    let person_out = call(&dispatch, "relations_add", json!({"workspace": ws_hex, "label": "Rowan"})).unwrap();
    assert!(person_out.contains("person:"), "{person_out}");
    let goal_out = call(&dispatch, "goals_add", json!({"workspace": ws_hex, "title": "Ship with @Rowan"})).unwrap();
    assert!(goal_out.contains("Added goal"), "{goal_out}");
    let wiki_out = call(
        &dispatch,
        "knowledge_create",
        json!({"workspace": ws_hex, "title": "Consolidation note", "content": "One shared collection."}),
    )
    .unwrap();
    assert!(wiki_out.contains("revision "), "{wiki_out}");

    // 1. Dry-run writes ZERO bytes to the pile and reports exact roles and counts.
    let inspect = parse_call(&config, "config_inspect", json!({})).unwrap();
    let obs = inspect["observation"].as_str().unwrap().to_owned();
    let pile_len_before = std::fs::metadata(&binding.pile).unwrap().len();
    let dry = parse_call(
        &config,
        "config_consolidate_workspace",
        json!({"observation": obs, "workspace": ws_hex, "apply": false}),
    )
    .unwrap();
    assert_eq!(std::fs::metadata(&binding.pile).unwrap().len(), pile_len_before);
    assert_eq!(dry["applied"], json!(false));
    assert_eq!(dry["ready_to_apply"], json!(true));
    assert_eq!(dry["blockers"], json!([]));
    assert!(dry["workspace_after"].is_null());
    assert!(dry["target"].is_null());
    assert_eq!(dry["eligible_roles"].as_array().unwrap().len(), 6);
    assert_eq!(dry["kept_separate_roles"].as_array().unwrap().len(), 2);
    assert_eq!(dry["distinct_sources"].as_array().unwrap().len(), 6);
    assert!(dry["admitted_pairs"].as_u64().unwrap() >= 5, "{dry}");
    assert_eq!(dry["carried_net_new"], dry["admitted_pairs"]);
    assert_eq!(dry["already_in_target"], json!(0));

    // Only the ERP entry overlaps. The target also holds an unrelated entry.
    let partial = parse_call(
        &config,
        "config_consolidate_workspace",
        json!({"observation": obs, "workspace": ws_hex, "apply": false,
            "target": format!("blake3:{}", hex::encode(c_partial.handle().raw))}),
    )
    .unwrap();
    assert_eq!(partial["admitted_pairs"], dry["admitted_pairs"]);
    assert_eq!(partial["already_in_target"], json!(1), "{partial}");
    assert_eq!(std::fs::metadata(&binding.pile).unwrap().len(), pile_len_before);

    // 2. Apply consolidates all 6 eligible roles into ONE single collection,
    //    preserves erp + opaque custom role + separate Memory/OrientReceipts,
    //    and proves missing_after == 0 & outstanding_after == 0.
    let applied = parse_call(
        &config,
        "config_consolidate_workspace",
        json!({"observation": obs, "workspace": ws_hex, "apply": true}),
    )
    .unwrap();
    assert_eq!(applied["applied"], json!(true));
    assert_eq!(applied["already_in_target"], json!(0));
    assert_eq!(applied["missing_after"], json!(0));
    assert_eq!(applied["outstanding_after"], json!(0));
    let new_rev = applied["workspace_after"].as_str().unwrap().to_owned();
    let target_hex = applied["target"].as_str().unwrap();
    let target_handle = parse_handle(target_hex).unwrap();

    // Verify exact role-ID set preserved and protected roles stayed separate.
    let after_ws = {
        let mut guard = node.lock().unwrap();
        let store = guard.as_mut().unwrap();
        let view = store.config().unwrap();
        view.workspace(Id::from_hex(&new_rev).unwrap()).unwrap().unwrap()
    };
    assert_eq!(after_ws.routes.len(), 8);
    for role in [
        compass::DEFAULT_SCOPE_ID,
        relations::DEFAULT_SCOPE_ID,
        wiki::DEFAULT_SCOPE_ID,
        files::DEFAULT_SCOPE_ID,
        erp_role,
        custom_role,
    ] {
        assert_eq!(after_ws.routes[&role], target_handle);
    }
    assert_eq!(after_ws.routes[&memory::DEFAULT_SCOPE_ID], c_memory.handle());
    assert_eq!(after_ws.routes[&orient::RECEIPTS_SCOPE_ID], c_receipts.handle());

    // Verify via real Faculty reads + direct admitted Collection view that all facts landed
    // in the single collection and Memory stayed strictly isolated.
    dispatch.close().unwrap();
    let goals_out = call(&dispatch, "goals_list", json!({"workspace": new_rev})).unwrap();
    assert!(goals_out.contains("Ship with @Rowan"), "goals_list: {goals_out:?}");
    assert!(!goals_out.contains("could not be loaded"), "goals_list unread lag: {goals_out:?}");
    let rel_out = call(&dispatch, "relations_list", json!({"workspace": new_rev})).unwrap();
    assert!(rel_out.contains("Rowan"), "relations_list: {rel_out:?}");
    assert!(!rel_out.contains("could not be loaded"), "relations_list unread lag: {rel_out:?}");
    let wiki_list = call(&dispatch, "knowledge_list", json!({"workspace": new_rev})).unwrap();
    assert!(wiki_list.contains("Consolidation note"), "knowledge_list: {wiki_list:?}");
    assert!(!wiki_list.contains("could not be loaded"), "knowledge_list unread lag: {wiki_list:?}");
    let files_list = call(&dispatch, "files_list", json!({"workspace": new_rev})).unwrap();
    assert!(!files_list.contains("could not be loaded"), "files_list unread lag: {files_list:?}");
    {
        let mut guard = node.lock().unwrap();
        let snap = guard.as_mut().unwrap().pile.snapshot().unwrap();
        let target_col =
            Collection::<blobencodings::SimpleArchive>::open(&snap, target_handle).unwrap();
        let facts: TribleSet = snap
            .collection_acquiring(target_col)
            .unwrap()
            .view()
            .unwrap();
        assert!(exists!(pattern!(&facts, [{ _?e @ metadata::tag: erp_tag }])));
        assert!(exists!(pattern!(&facts, [{ _?e @ metadata::tag: custom_tag }])));
        assert!(!exists!(pattern!(&facts, [{ _?e @ metadata::tag: mem_tag }])));
    }
    dispatch.close().unwrap();
    node.lock().unwrap().take().unwrap().close().unwrap();
}

#[test]
fn consolidate_workspace_refuses_protected_alias_incomplete_source_unadmitted_target_and_stale_observation() {
    use crate::workspace::Workspace;
    use faculties::schemas::{compass, memory};
    use triblespace::core::capability::capability_action;
    use triblespace::core::collection::records::KeyedCommit;
    use triblespace::core::collection::successor::quorum_binding;
    use triblespace::core::collection::{
        ACTION_READ, ACTION_WRITE, Collection, CollectionStoreExt, KeyedCommitStoreExt,
    };
    use triblespace::core::metadata::MetaDescribe;
    use triblespace::core::repo::{BlobStorePut, KeyedCommitStore};
    use triblespace::core::signing::Signer;

    let dir = tempfile::tempdir().unwrap();
    let bootstrap = Bootstrap::new(dir.path());
    let legacy = init::prepare(&bootstrap).unwrap();
    crate::node_keys::switched_fixture(&bootstrap.key);
    let binding = NodeBinding {
        pile: bootstrap.pile.clone(),
        key: bootstrap.key.clone(),
        signer: legacy.verifying_key().to_bytes(),
    };
    let mut store = NodeStore::open_node(&bootstrap.pile, &bootstrap.key).unwrap();
    let typed = match &store.writer {
        crate::node_keys::NodeWriter::Keyed(keyed) => keyed.signer().clone(),
        _ => panic!("expected switched keyed writer"),
    };
    let stranger = Signer::ml_dsa_44_from_seed(&[0xE5; 32]).unwrap();
    let mk_keyed = |store: &mut NodeStore, name: &str| {
        let bindings = store.writer.private_bindings().unwrap();
        let col: Collection<blobencodings::SimpleArchive> = store
            .pile
            .register_collection(entity! {
                metadata::tag: triblespace::core::collection::records::KIND_COLLECTION_DESCRIPTOR,
                triblespace::core::collection::records::collection_name: name,
                triblespace::core::capability::policy::resource_policy*: bindings,
                triblespace::core::collection::records::collection_representation*:
                    <blobencodings::SimpleArchive as MetaDescribe>::describe(),
            })
            .unwrap();
        col
    };

    let c_goals = mk_keyed(&mut store, "proj-goals");
    let c_priv_mem = mk_keyed(&mut store, "priv-mem");
    // Unadmitted target owned by stranger only.
    let stranger_policy = quorum_binding(
        entity! { capability_action: ACTION_READ },
        [stranger.public_key()],
        1,
    )
    .unwrap()
        + quorum_binding(
            entity! { capability_action: ACTION_WRITE },
            [stranger.public_key()],
            1,
        )
        .unwrap();
    let c_stranger: Collection<blobencodings::SimpleArchive> = store
        .pile
        .register_collection(entity! {
            metadata::tag: triblespace::core::collection::records::KIND_COLLECTION_DESCRIPTOR,
            triblespace::core::collection::records::collection_name: "stranger-target",
            triblespace::core::capability::policy::resource_policy*: stranger_policy,
            triblespace::core::collection::records::collection_representation*:
                <blobencodings::SimpleArchive as MetaDescribe>::describe(),
        })
        .unwrap();
    // Write-only explicit target: this node can WRITE, only stranger can READ -> refused BEFORE carry.
    let write_only_policy = quorum_binding(
        entity! { capability_action: ACTION_READ },
        [stranger.public_key()],
        1,
    )
    .unwrap()
        + quorum_binding(
            entity! { capability_action: ACTION_WRITE },
            [typed.public_key()],
            1,
        )
        .unwrap();
    let c_write_only: Collection<blobencodings::SimpleArchive> = store
        .pile
        .register_collection(entity! {
            metadata::tag: triblespace::core::collection::records::KIND_COLLECTION_DESCRIPTOR,
            triblespace::core::collection::records::collection_name: "write-only-target",
            triblespace::core::capability::policy::resource_policy*: write_only_policy,
            triblespace::core::collection::records::collection_representation*:
                <blobencodings::SimpleArchive as MetaDescribe>::describe(),
        })
        .unwrap();

    // Workspace B holds protected c_priv_mem on Memory.
    let mut ws_b = Workspace::new("Private");
    ws_b.routes.insert(memory::DEFAULT_SCOPE_ID, c_priv_mem.handle());
    let view = store.config().unwrap();
    let _rev_b = store.put_workspace(&view, &ws_b).unwrap();

    // 1. Cross-workspace protected handle alias: Workspace A puts c_priv_mem on Goals -> REFUSED!
    let mut ws_alias = Workspace::new("Aliased");
    ws_alias.routes.insert(compass::DEFAULT_SCOPE_ID, c_priv_mem.handle());
    let view = store.config().unwrap();
    let rev_alias = store.put_workspace(&view, &ws_alias).unwrap();

    // Workspace C is clean on c_goals, plus one keyed commit whose detached signature is missing.
    let mut ws_c = Workspace::new("Incomplete");
    ws_c.routes.insert(compass::DEFAULT_SCOPE_ID, c_goals.handle());
    let view = store.config().unwrap();
    let rev_c = store.put_workspace(&view, &ws_c).unwrap();

    store
        .pile
        .commit_keyed_fragment(c_goals, &typed, entity! { metadata::tag: *genid() })
        .unwrap();
    let data_h = store
        .pile
        .put::<blobencodings::SimpleArchive, _>(
            entity! { metadata::tag: *genid() }.facts().clone(),
        )
        .unwrap();
    let meta_h = store
        .pile
        .put::<blobencodings::SimpleArchive, _>(TribleSet::new())
        .unwrap();
    let (missing_sig_commit, _pk, _withheld_sig) = KeyedCommit::sign(
        &typed,
        c_goals.handle(),
        triblespace::core::inline::encodings::hash::Handle::<blobencodings::SimpleArchive>::to_hash(
            data_h,
        ),
        meta_h,
    )
    .unwrap();
    store.pile.insert_keyed_commit(&missing_sig_commit).unwrap();
    store.pile.flush().unwrap();

    let node = Arc::new(Mutex::new(Some(store)));
    let (stop_tx, _stop_rx) = tokio::sync::watch::channel(false);
    let (services, _rx) = ServiceControl::new(Default::default(), stop_tx);
    let config = ConfigMcp::new(binding.clone(), node, "http://127.0.0.1:0/".into(), 0, services);
    let parse_call = |cfg: &ConfigMcp, name: &str, args: Value| -> Result<Value> {
        serde_json::from_str(&call(cfg, name, args)?).map_err(Into::into)
    };
    let obs = parse_call(&config, "config_inspect", json!({}))
        .unwrap()["observation"]
        .as_str()
        .unwrap()
        .to_owned();

    // Control 1: cross-workspace protected alias refused on dry-run AND apply.
    let err = parse_call(
        &config,
        "config_consolidate_workspace",
        json!({"observation": obs, "workspace": format!("{rev_alias:X}"), "apply": false}),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("aliases protected collection"), "{err:#}");

    // Control 2: unadmitted explicit target refused.
    let err = parse_call(
        &config,
        "config_consolidate_workspace",
        json!({
            "observation": obs,
            "workspace": format!("{rev_c:X}"),
            "target": format!("blake3:{}", hex::encode(c_stranger.handle().raw)),
            "apply": false
        }),
    )
    .unwrap_err();
    assert!(format!("{err:#}").to_lowercase().contains("admit") || format!("{err:#}").contains("not found") || format!("{err:#}").contains("READ"), "{err:#}");

    // Control 2b: write-only explicit target (admitted to WRITE, not READ) refused BEFORE carry with 0 bytes written.
    let pile_len_wo = std::fs::metadata(&binding.pile).unwrap().len();
    let err = parse_call(
        &config,
        "config_consolidate_workspace",
        json!({
            "observation": obs,
            "workspace": format!("{rev_c:X}"),
            "target": format!("blake3:{}", hex::encode(c_write_only.handle().raw)),
            "apply": true
        }),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("not admitted to READ"), "{err:#}");
    assert_eq!(std::fs::metadata(&binding.pile).unwrap().len(), pile_len_wo);

    // Control 3: incomplete keyed source reported as blocker on dry-run and refused on apply.
    let dry = parse_call(
        &config,
        "config_consolidate_workspace",
        json!({"observation": obs, "workspace": format!("{rev_c:X}"), "apply": false}),
    )
    .unwrap();
    assert_eq!(dry["source_unavailable"], json!(1));
    assert_eq!(dry["ready_to_apply"], json!(false));
    let pile_len_before = std::fs::metadata(&binding.pile).unwrap().len();
    let err = parse_call(
        &config,
        "config_consolidate_workspace",
        json!({"observation": obs, "workspace": format!("{rev_c:X}"), "apply": true}),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("detached key/signature"), "{err:#}");
    assert_eq!(std::fs::metadata(&binding.pile).unwrap().len(), pile_len_before);

    // Control 4: stale observation refused.
    let err = parse_call(
        &config,
        "config_consolidate_workspace",
        json!({"observation": "stale-observation", "workspace": format!("{rev_c:X}"), "apply": false}),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("changed since inspection"), "{err:#}");
    config.node.lock().unwrap().take().unwrap().close().unwrap();
}

#[test]
fn consolidate_workspace_keeps_swarm_health_and_models_separate_and_refuses_shared_root_aliases() {
    use crate::workspace::Workspace;
    use faculties::schemas::{compass, files, models, swarm_health};
    use triblespace::core::collection::{Collection, CollectionStoreExt, KeyedCommitStoreExt};
    use triblespace::core::metadata::MetaDescribe;

    let dir = tempfile::tempdir().unwrap();
    let bootstrap = Bootstrap::new(dir.path());
    let legacy = init::prepare(&bootstrap).unwrap();
    crate::node_keys::switched_fixture(&bootstrap.key);
    let binding = NodeBinding {
        pile: bootstrap.pile.clone(),
        key: bootstrap.key.clone(),
        signer: legacy.verifying_key().to_bytes(),
    };
    let mut store = NodeStore::open_node(&bootstrap.pile, &bootstrap.key).unwrap();
    let typed = match &store.writer {
        crate::node_keys::NodeWriter::Keyed(keyed) => keyed.signer().clone(),
        _ => panic!("expected switched keyed writer"),
    };
    let mk_keyed = |store: &mut NodeStore, name: &str| {
        let bindings = store.writer.private_bindings().unwrap();
        let col: Collection<blobencodings::SimpleArchive> = store
            .pile
            .register_collection(entity! {
                metadata::tag: triblespace::core::collection::records::KIND_COLLECTION_DESCRIPTOR,
                triblespace::core::collection::records::collection_name: name,
                triblespace::core::capability::policy::resource_policy*: bindings,
                triblespace::core::collection::records::collection_representation*:
                    <blobencodings::SimpleArchive as MetaDescribe>::describe(),
            })
            .unwrap();
        col
    };

    let c_goals = mk_keyed(&mut store, "proj-goals");
    let c_files = mk_keyed(&mut store, "proj-files");
    let c_models = mk_keyed(&mut store, "shared-models");
    let c_health = mk_keyed(&mut store, "shared-swarm-health");
    let c_direct_health = mk_keyed(&mut store, "node-direct-health");
    let c_sync_tel = mk_keyed(&mut store, "node-sync-telemetry");
    let c_shared_prot = mk_keyed(&mut store, "shared-protected-pair");
    let c_goals_pair = mk_keyed(&mut store, "pair-goals");

    let goals_tag = *genid();
    let files_tag = *genid();
    let models_tag = *genid();
    let health_tag = *genid();
    store
        .pile
        .commit_keyed_fragment(c_goals, &typed, entity! { metadata::tag: goals_tag })
        .unwrap();
    store
        .pile
        .commit_keyed_fragment(c_files, &typed, entity! { metadata::tag: files_tag })
        .unwrap();
    store
        .pile
        .commit_keyed_fragment(c_models, &typed, entity! { metadata::tag: models_tag })
        .unwrap();
    store
        .pile
        .commit_keyed_fragment(c_health, &typed, entity! { metadata::tag: health_tag })
        .unwrap();
    store
        .pile
        .commit_keyed_fragment(c_goals_pair, &typed, entity! { metadata::tag: *genid() })
        .unwrap();

    // Configure node-level health_reporting (NOT routed in any workspace) and sync_telemetry.
    let v = store.config().unwrap();
    store
        .set_health_destination(&v, Some(c_direct_health.handle()))
        .unwrap();
    let v = store.config().unwrap();
    store
        .set_sync_telemetry(
            &v,
            Some(&crate::sync_telemetry::Destination {
                root: c_sync_tel.handle(),
                worker: "test-sync".into(),
            }),
        )
        .unwrap();

    // Workspace A: normal consolidation with protected models + swarm-health.
    let mut ws_main = Workspace::new("Main Project");
    ws_main.routes.insert(compass::DEFAULT_SCOPE_ID, c_goals.handle());
    ws_main.routes.insert(files::DEFAULT_SCOPE_ID, c_files.handle());
    ws_main.routes.insert(models::COLLECTION_SCOPE_ID, c_models.handle());
    ws_main.routes.insert(swarm_health::DEFAULT_SCOPE_ID, c_health.handle());
    let v = store.config().unwrap();
    let rev_main = store.publish_workspace(&v, &ws_main, Default::default()).unwrap();

    // Workspace B: same-workspace eligible role sharing models root.
    let mut ws_same_models = Workspace::new("Same Models Alias");
    ws_same_models.routes.insert(models::COLLECTION_SCOPE_ID, c_models.handle());
    ws_same_models.routes.insert(files::DEFAULT_SCOPE_ID, c_models.handle());
    let v = store.config().unwrap();
    let rev_same_models = store.publish_workspace(&v, &ws_same_models, Default::default()).unwrap();

    // Workspace C: same-workspace eligible role sharing swarm-health root.
    let mut ws_same_health = Workspace::new("Same Health Alias");
    ws_same_health.routes.insert(swarm_health::DEFAULT_SCOPE_ID, c_health.handle());
    ws_same_health.routes.insert(compass::DEFAULT_SCOPE_ID, c_health.handle());
    let v = store.config().unwrap();
    let rev_same_health = store.publish_workspace(&v, &ws_same_health, Default::default()).unwrap();

    // Workspace D: cross-workspace eligible role aliasing Workspace A's models root (no models role here).
    let mut ws_cross_models = Workspace::new("Cross Models Alias");
    ws_cross_models.routes.insert(files::DEFAULT_SCOPE_ID, c_models.handle());
    let v = store.config().unwrap();
    let rev_cross_models = store.publish_workspace(&v, &ws_cross_models, Default::default()).unwrap();

    // Workspace E: cross-workspace eligible role aliasing Workspace A's swarm-health root.
    let mut ws_cross_health = Workspace::new("Cross Health Alias");
    ws_cross_health.routes.insert(compass::DEFAULT_SCOPE_ID, c_health.handle());
    let v = store.config().unwrap();
    let rev_cross_health = store.publish_workspace(&v, &ws_cross_health, Default::default()).unwrap();

    // Workspace F: eligible role aliasing node health_reporting destination (no workspace routes swarm-health there).
    let mut ws_direct_health = Workspace::new("Direct Health Alias");
    ws_direct_health.routes.insert(files::DEFAULT_SCOPE_ID, c_direct_health.handle());
    let v = store.config().unwrap();
    let rev_direct_health = store.publish_workspace(&v, &ws_direct_health, Default::default()).unwrap();

    // Workspace G: eligible role aliasing node sync_telemetry destination.
    let mut ws_sync_tel = Workspace::new("Sync Telemetry Alias");
    ws_sync_tel.routes.insert(files::DEFAULT_SCOPE_ID, c_sync_tel.handle());
    let v = store.config().unwrap();
    let rev_sync_tel = store.publish_workspace(&v, &ws_sync_tel, Default::default()).unwrap();

    // Workspace H: two protected roles sharing one root + one clean eligible role -> succeeds, both protected stay separate.
    let mut ws_prot_pair = Workspace::new("Protected Pair");
    ws_prot_pair.routes.insert(compass::DEFAULT_SCOPE_ID, c_goals_pair.handle());
    ws_prot_pair.routes.insert(models::COLLECTION_SCOPE_ID, c_shared_prot.handle());
    ws_prot_pair.routes.insert(swarm_health::DEFAULT_SCOPE_ID, c_shared_prot.handle());
    let v = store.config().unwrap();
    let rev_prot_pair = store.publish_workspace(&v, &ws_prot_pair, Default::default()).unwrap();
    store.pile.flush().unwrap();

    let node = Arc::new(Mutex::new(Some(store)));
    let (stop_tx, _stop_rx) = tokio::sync::watch::channel(false);
    let (services, _rx) = ServiceControl::new(Default::default(), stop_tx);
    let config = ConfigMcp::new(binding.clone(), node.clone(), "http://127.0.0.1:0/".into(), 0, services);
    let parse_call = |cfg: &ConfigMcp, name: &str, args: Value| -> Result<Value> {
        serde_json::from_str(&call(cfg, name, args)?).map_err(Into::into)
    };
    let obs = || -> String {
        parse_call(&config, "config_inspect", json!({}))
            .unwrap()["observation"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    // 1. All 6 alias cases refused on both dry-run and apply, with zero bytes written.
    let pile_len_0 = std::fs::metadata(&binding.pile).unwrap().len();
    for (label, rev) in [
        ("same-models", rev_same_models),
        ("same-health", rev_same_health),
        ("cross-models", rev_cross_models),
        ("cross-health", rev_cross_health),
        ("direct-health", rev_direct_health),
        ("sync-telemetry", rev_sync_tel),
    ] {
        for apply in [false, true] {
            let err = parse_call(
                &config,
                "config_consolidate_workspace",
                json!({"observation": obs(), "workspace": format!("{rev:X}"), "apply": apply}),
            )
            .unwrap_err();
            assert!(
                format!("{err:#}").contains("aliases protected collection"),
                "{label} apply={apply}: {err:#}"
            );
        }
    }

    // 2. Explicit target aliasing models, swarm-health, direct health_reporting, or sync_telemetry refused (0 bytes written).
    for (label, h) in [
        ("target-models", c_models.handle()),
        ("target-health", c_health.handle()),
        ("target-direct-health", c_direct_health.handle()),
        ("target-sync-tel", c_sync_tel.handle()),
    ] {
        for apply in [false, true] {
            let err = parse_call(
                &config,
                "config_consolidate_workspace",
                json!({
                    "observation": obs(),
                    "workspace": format!("{rev_main:X}"),
                    "target": format!("blake3:{}", hex::encode(h.raw)),
                    "apply": apply
                }),
            )
            .unwrap_err();
            assert!(
                format!("{err:#}").contains("into protected collection"),
                "{label} apply={apply}: {err:#}"
            );
        }
    }
    assert_eq!(std::fs::metadata(&binding.pile).unwrap().len(), pile_len_0);

    // 3. Dry-run and apply on Main Project: models & swarm-health stay untouched; their facts never enter target.
    let dry = parse_call(
        &config,
        "config_consolidate_workspace",
        json!({"observation": obs(), "workspace": format!("{rev_main:X}"), "apply": false}),
    )
    .unwrap();
    assert_eq!(dry["ready_to_apply"], json!(true), "{dry}");
    assert_eq!(dry["eligible_roles"].as_array().unwrap().len(), 2, "{dry}");
    assert_eq!(dry["kept_separate_roles"].as_array().unwrap().len(), 2, "{dry}");
    assert_eq!(dry["distinct_sources"].as_array().unwrap().len(), 2, "{dry}");
    assert_eq!(dry["admitted_pairs"], json!(2), "{dry}");
    assert_eq!(std::fs::metadata(&binding.pile).unwrap().len(), pile_len_0);

    let applied = parse_call(
        &config,
        "config_consolidate_workspace",
        json!({"observation": obs(), "workspace": format!("{rev_main:X}"), "apply": true}),
    )
    .unwrap();
    assert_eq!(applied["applied"], json!(true), "{applied}");
    let new_rev = applied["workspace_after"].as_str().unwrap().to_owned();
    let target_handle = parse_handle(applied["target"].as_str().unwrap()).unwrap();

    {
        let mut guard = node.lock().unwrap();
        let store = guard.as_mut().unwrap();
        let view = store.config().unwrap();
        let after_ws = view.workspace(Id::from_hex(&new_rev).unwrap()).unwrap().unwrap();
        assert_eq!(after_ws.routes[&compass::DEFAULT_SCOPE_ID], target_handle);
        assert_eq!(after_ws.routes[&files::DEFAULT_SCOPE_ID], target_handle);
        assert_eq!(after_ws.routes[&models::COLLECTION_SCOPE_ID], c_models.handle());
        assert_eq!(after_ws.routes[&swarm_health::DEFAULT_SCOPE_ID], c_health.handle());

        let snap = store.pile.snapshot().unwrap();
        let target_col = Collection::<blobencodings::SimpleArchive>::open(&snap, target_handle).unwrap();
        let facts: TribleSet = snap.collection_acquiring(target_col).unwrap().view().unwrap();
        assert!(exists!(pattern!(&facts, [{ _?e @ metadata::tag: goals_tag }])));
        assert!(exists!(pattern!(&facts, [{ _?e @ metadata::tag: files_tag }])));
        assert!(!exists!(pattern!(&facts, [{ _?e @ metadata::tag: models_tag }])));
        assert!(!exists!(pattern!(&facts, [{ _?e @ metadata::tag: health_tag }])));
    }

    // 4. Two protected roles sharing one root stay separate cleanly while eligible role consolidates.
    let pair_applied = parse_call(
        &config,
        "config_consolidate_workspace",
        json!({"observation": obs(), "workspace": format!("{rev_prot_pair:X}"), "apply": true}),
    )
    .unwrap();
    assert_eq!(pair_applied["applied"], json!(true), "{pair_applied}");
    assert_eq!(pair_applied["kept_separate_roles"].as_array().unwrap().len(), 2);
    let pair_rev = pair_applied["workspace_after"].as_str().unwrap().to_owned();
    let pair_target = parse_handle(pair_applied["target"].as_str().unwrap()).unwrap();
    {
        let mut guard = node.lock().unwrap();
        let store = guard.as_mut().unwrap();
        let view = store.config().unwrap();
        let after_pair = view.workspace(Id::from_hex(&pair_rev).unwrap()).unwrap().unwrap();
        assert_eq!(after_pair.routes[&compass::DEFAULT_SCOPE_ID], pair_target);
        assert_eq!(after_pair.routes[&models::COLLECTION_SCOPE_ID], c_shared_prot.handle());
        assert_eq!(after_pair.routes[&swarm_health::DEFAULT_SCOPE_ID], c_shared_prot.handle());
    }

    config.node.lock().unwrap().take().unwrap().close().unwrap();
}


#[test]
fn config_set_settings_sets_preserves_and_clears_mesh_seeds() {
    let f = Fixture::new();
    let seed = format!("{}@203.0.113.10:4433", "b4".repeat(32));
    let upper = format!("{}@203.0.113.10:4433", "B4".repeat(32));

    let first = f.inspect();
    assert_eq!(first["settings"]["mesh_seeds"], json!([]));

    // Invalid invite refuses without writing.
    let err = f
        .call(
            "config_set_settings",
            json!({
                "observation": first["observation"],
                "mcp_port": 41773,
                "maintenance_enabled": true,
                "mesh_seeds": ["bogus-invite"]
            }),
        )
        .unwrap_err();
    assert!(err.to_string().contains("not a valid invite"), "{err}");

    // Valid invite writes canonical lowercase form.
    let set = f
        .call(
            "config_set_settings",
            json!({
                "observation": first["observation"],
                "mcp_port": 41773,
                "maintenance_enabled": true,
                "mesh_seeds": [upper]
            }),
        )
        .unwrap();
    assert_eq!(set["settings"]["mesh_seeds"], json!([seed]));

    // Omitting mesh_seeds preserves observed seed while changing another field.
    let second = f.inspect();
    assert_eq!(second["settings"]["mesh_seeds"], json!([seed]));
    assert_eq!(second["settings_revisions"][0]["mesh_seeds"], json!([seed]));
    let kept = f
        .call(
            "config_set_settings",
            json!({
                "observation": second["observation"],
                "mcp_port": 41773,
                "maintenance_enabled": false
            }),
        )
        .unwrap();
    assert_eq!(kept["settings"]["mesh_seeds"], json!([seed]));

    // Passing [] turns mesh off.
    let third = f.inspect();
    let cleared = f
        .call(
            "config_set_settings",
            json!({
                "observation": third["observation"],
                "mcp_port": 41773,
                "maintenance_enabled": false,
                "mesh_seeds": []
            }),
        )
        .unwrap();
    assert_eq!(cleared["settings"]["mesh_seeds"], json!([]));
}

#[test]
fn runtime_inspection_exposes_redacted_discord_media_states_without_error_details() {
    use faculties::discord::live::MediaWorkerState;
    let f = Fixture::new();
    {
        let mut status = f.config.services.status.lock().unwrap();
        status.discord_live_running = true;
        status.discord_live_problem = None;
        status.discord_media.speech = MediaWorkerState::Ready {
            detail: Some("loaded".to_owned()),
        };
        status.discord_media.hearing = MediaWorkerState::Failed {
            error: "/private/secret/path CUDA_ERROR_OUT_OF_MEMORY".to_owned(),
        };
    }
    let inspected = f.inspect();
    assert_eq!(inspected["runtime"]["discord_live_running"], json!(true));
    assert_eq!(inspected["runtime"]["discord_live_failed"], json!(false));
    assert_eq!(inspected["runtime"]["discord_speech_state"], json!("ready"));
    assert_eq!(inspected["runtime"]["discord_hearing_state"], json!("failed"));
    let rendered = inspected.to_string();
    assert!(
        !rendered.contains("/private/secret/path") && !rendered.contains("CUDA_ERROR_OUT_OF_MEMORY"),
        "raw media error details must stay redacted from config_inspect: {rendered}"
    );
}

#[test]
fn collection_audience_keyed_separates_invocation_delegation_open_unresolved_and_privacy() {
    use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
    use triblespace::core::capability::keyed::KeyedCapabilityProof;
    use triblespace::core::capability::policy::{
        KIND_ADMISSION_POLICY_OPEN, admission_invoke_threshold, capability_handle,
    };
    use triblespace::core::capability::{capability_action, capability_delegate_action};
    use triblespace::core::collection::successor::{
        KIND_ML_DSA_44_QUORUM, admission_key_root, keyed_private_descriptor, quorum_binding,
    };
    use triblespace::core::collection::{ACTION_READ, ACTION_WRITE, descriptor, read_capability, write_capability};
    use triblespace::core::metadata;
    use triblespace::core::repo::{KeyedProofStore, BlobStorePut};
    use triblespace::core::signing::{Signer, SigningPublicKey, SigningSignature};

    let dir = tempfile::tempdir().unwrap();
    let bootstrap = Bootstrap::new(dir.path());
    let _legacy = init::prepare(&bootstrap).unwrap();
    crate::node_keys::switched_fixture(&bootstrap.key);
    let writer = crate::node_keys::NodeWriter::load(&bootstrap.key).unwrap();
    let self_pq = match &writer {
        crate::node_keys::NodeWriter::Keyed(keyed) => keyed.signer().clone(),
        _ => panic!("expected switched keyed writer"),
    };
    let binding = NodeBinding {
        pile: bootstrap.pile.clone(),
        key: bootstrap.key.clone(),
        signer: writer.place().to_bytes(),
    };
    let node = Arc::new(Mutex::new(Some(
        NodeStore::open(&bootstrap.pile, writer).unwrap(),
    )));
    let (stop, _) = tokio::sync::watch::channel(false);
    let (services, _) = ServiceControl::new(Default::default(), stop);
    let config = ConfigMcp::new(
        binding,
        node.clone(),
        "http://127.0.0.1:41773/".into(),
        41773,
        services,
    );

    let pq = |seed: u8| Signer::ml_dsa_44_from_seed(&[seed; 32]).unwrap();
    let (r1, r2, r3, r4, r5, r6) = (pq(61), pq(62), pq(63), pq(64), pq(65), pq(66));
    let (split_del, mid, leaf, undef_del, stranger) = (pq(67), pq(68), pq(69), pq(70), pq(71));

    let read_def = entity! { capability_action: ACTION_READ };
    let write_def = entity! { capability_action: ACTION_WRITE };
    let unstored_def_frag = entity! {
        capability_action: ACTION_READ,
        metadata::name: "missing-definition-blob",
    };
    let unstored_def_handle =
        triblespace::core::blob::IntoBlob::<SimpleArchive>::to_blob(unstored_def_frag.facts().clone())
            .get_handle();
    let missing_proof_def_frag = entity! {
        capability_action: ACTION_READ,
        capability_delegate_action: ACTION_READ,
        metadata::name: "missing-proof-definition-blob",
    };
    let missing_proof_def_handle = triblespace::core::blob::IntoBlob::<SimpleArchive>::to_blob(
        missing_proof_def_frag.facts().clone(),
    )
    .get_handle();

    let (col_a, col_missing_def, col_denied, col_undecided, missing_proof_def_hex) = {
        let mut guard = node.lock().unwrap();
        let store = guard.as_mut().unwrap();
        for s in [&self_pq, &r1, &r2, &r3, &r4, &r5, &r6, &split_del, &mid, &leaf, &undef_del, &stranger] {
            store.pile.put::<SigningPublicKey, _>(s.public_key()).unwrap();
        }
        store
            .pile
            .put::<SimpleArchive, _>(read_def.facts().clone())
            .unwrap();
        store
            .pile
            .put::<SimpleArchive, _>(write_def.facts().clone())
            .unwrap();

        // Collection A: self 1-of-1 READ + self 1-of-1 keyed WRITE + two disjoint
        // 2-of-3 READ alternatives + OPEN WRITE + invalid threshold binding.
        let self_read = quorum_binding(read_def.clone(), [self_pq.public_key()], 1).unwrap();
        let self_write = quorum_binding(write_def.clone(), [self_pq.public_key()], 1).unwrap();
        let alt_a = quorum_binding(
            read_def.clone(),
            [r1.public_key(), r2.public_key(), r3.public_key()],
            2,
        )
        .unwrap();
        let alt_b = quorum_binding(
            read_def.clone(),
            [r4.public_key(), r5.public_key(), r6.public_key()],
            2,
        )
        .unwrap();
        let open_write = entity! {
            capability_handle: write_capability(),
            metadata::tag: KIND_ADMISSION_POLICY_OPEN,
        };
        let invalid_thresh = entity! {
            capability_handle: read_capability(),
            metadata::tag: KIND_ML_DSA_44_QUORUM,
            admission_key_root: r1.public_key().get_handle(),
            admission_invoke_threshold: 3u32,
        };
        let desc_a = descriptor::named_with_policies::<SimpleArchive>(
            "keyed-census-a",
            self_read.clone() + self_write + alt_a + alt_b + open_write + invalid_thresh,
        );
        let col_a = store
            .pile
            .register_collection::<SimpleArchive>(desc_a)
            .unwrap()
            .handle();

        // Collection E: observer has 1-of-1 READ plus a second binding whose
        // definition blob is unavailable -> unresolved_bindings lists it and
        // non-met actions for its root stay Undefined rather than Unmet.
        let missing_def_binding = entity! {
            capability_handle: unstored_def_handle,
            metadata::tag: KIND_ML_DSA_44_QUORUM,
            admission_key_root: r1.public_key().get_handle(),
            admission_invoke_threshold: 1u32,
        };
        let desc_missing_def = descriptor::named_with_policies::<SimpleArchive>(
            "keyed-census-missing-def",
            self_read + missing_def_binding,
        );
        let col_missing_def = store
            .pile
            .register_collection::<SimpleArchive>(desc_missing_def)
            .unwrap()
            .handle();

        // Definitions for proofs.
        let del_only_def = store
            .pile
            .put::<SimpleArchive, _>(entity! { capability_delegate_action: ACTION_READ }.facts().clone())
            .unwrap();
        let inv_del_def = store
            .pile
            .put::<SimpleArchive, _>(
                entity! {
                    capability_action: ACTION_READ,
                    capability_delegate_action: ACTION_READ,
                }
                .facts()
                .clone(),
            )
            .unwrap();

        // Disjoint 2-of-3 control: 1 delegable READ share in alt_a (r1) and 1 in alt_b (r4).
        let (p_r1_split, sig1) =
            KeyedCapabilityProof::new(col_a.into(), &r1, del_only_def, split_del.public_key().get_handle())
                .unwrap();
        let (p_r4_split, sig4) =
            KeyedCapabilityProof::new(col_a.into(), &r4, del_only_def, split_del.public_key().get_handle())
                .unwrap();
        store.pile.put::<SigningSignature, _>(sig1).unwrap();
        store.pile.put::<SigningSignature, _>(sig4).unwrap();
        store.pile.insert_keyed_proof(&p_r1_split).unwrap();
        store.pile.insert_keyed_proof(&p_r4_split).unwrap();

        // 2-hop chain self_pq -> mid (invoke+delegate READ) -> leaf (invoke-only READ).
        let (p_self_mid, sig_mid) =
            KeyedCapabilityProof::new(col_a.into(), &self_pq, inv_del_def, mid.public_key().get_handle())
                .unwrap();
        store.pile.put::<SigningSignature, _>(sig_mid).unwrap();
        let snap = store.pile.snapshot().unwrap();
        let (p_mid_leaf, sig_leaf) = p_self_mid
            .delegate(&snap, &mid, read_capability(), leaf.public_key().get_handle())
            .unwrap();
        drop(snap);
        store.pile.put::<SigningSignature, _>(sig_leaf).unwrap();
        // Store only the full 2-hop proof so `mid` is strictly an intermediate delegate!
        store.pile.insert_keyed_proof(&p_mid_leaf).unwrap();

        // Undefined proof: r1 valid + r2 missing capability definition blob -> undef_del has
        // Undefined READ & delegation naming `missing_proof_def_handle`.
        let (p_r1_u, sig_u1) =
            KeyedCapabilityProof::new(col_a.into(), &r1, inv_del_def, undef_del.public_key().get_handle())
                .unwrap();
        let (p_r2_u, sig_u2) = KeyedCapabilityProof::new(
            col_a.into(),
            &r2,
            missing_proof_def_handle,
            undef_del.public_key().get_handle(),
        )
        .unwrap();
        store.pile.put::<SigningSignature, _>(sig_u1).unwrap();
        store.pile.put::<SigningSignature, _>(sig_u2).unwrap();
        store.pile.insert_keyed_proof(&p_r1_u).unwrap();
        store.pile.insert_keyed_proof(&p_r2_u).unwrap();

        // Collection B: stranger-only keyed collection (observer lacks READ).
        let desc_b = keyed_private_descriptor("stranger-private", &stranger.public_key()).unwrap();
        let col_denied = store
            .pile
            .register_collection::<SimpleArchive>(desc_b)
            .unwrap()
            .handle();

        // Collection D: observer is root, but sole binding definition blob is missing -> read_undecided.
        let desc_d = descriptor::named_with_policies::<SimpleArchive>(
            "undecided-private",
            entity! {
                capability_handle: unstored_def_handle,
                metadata::tag: KIND_ML_DSA_44_QUORUM,
                admission_key_root: self_pq.public_key().get_handle(),
                admission_invoke_threshold: 1u32,
            },
        );
        let col_undecided = store
            .pile
            .register_collection::<SimpleArchive>(desc_d)
            .unwrap()
            .handle();

        store.pile.flush().unwrap();
        (
            col_a,
            col_missing_def,
            col_denied,
            col_undecided,
            format!("blake3:{}", hex::encode(missing_proof_def_handle.raw)),
        )
    };

    let missing_handle = CollectionHandle::new([0xAB; 32]);
    let fmt = |h: CollectionHandle| format!("blake3:{}", hex::encode(h.raw));
    let before: Value = serde_json::from_str(&call(&config, "config_inspect", json!({})).unwrap()).unwrap();

    let out: Value = serde_json::from_str(
        &call(
            &config,
            "config_collection_audience",
            json!({
                "roots": [
                    fmt(col_a),
                    fmt(col_missing_def),
                    fmt(col_denied),
                    fmt(col_undecided),
                    fmt(missing_handle),
                ]
            }),
        )
        .unwrap(),
    )
    .unwrap();

    assert_eq!(out["observing_node_id"], before["node_id"]);
    assert_eq!(out["scope"], json!("local_snapshot_only"));
    assert_eq!(out["exhaustive"], json!(false));

    // Read-only: observation did not change.
    let after: Value = serde_json::from_str(&call(&config, "config_inspect", json!({})).unwrap()).unwrap();
    assert_eq!(after["observation"], before["observation"]);

    // Privacy + availability boundaries.
    let denied = &out["collections"][&fmt(col_denied)];
    assert_eq!(denied["status"], json!("read_denied"));
    assert_eq!(denied["descriptor_resident"], json!(true));
    assert!(denied.get("policy").is_none());
    assert!(denied.get("observed_subjects").is_none());

    let undecided = &out["collections"][&fmt(col_undecided)];
    assert_eq!(undecided["status"], json!("read_undecided"));
    assert_eq!(undecided["descriptor_resident"], json!(true));
    assert_eq!(undecided["local_node"]["read"]["outcome"], "undefined");
    assert!(!undecided["local_node"]["read"]["missing"].as_array().unwrap().is_empty());
    assert!(undecided.get("policy").is_none());

    let unavail = &out["collections"][&fmt(missing_handle)];
    assert_eq!(unavail["status"], json!("descriptor_unavailable"));
    assert_eq!(unavail["descriptor_resident"], json!(false));

    // Collection A full check.
    let a = &out["collections"][&fmt(col_a)];
    assert_eq!(a["status"], json!("ok"));
    assert_eq!(a["kind"], json!("keyed"));
    assert_eq!(a["name"], json!("keyed-census-a"));
    assert_eq!(a["proof_count"], json!(5));
    assert_eq!(
        a["policy"]["open"],
        json!({"read": false, "transport_write": true, "keyed_write": false})
    );
    let unresolved = a["policy"]["unresolved_bindings"].as_array().unwrap();
    assert!(
        unresolved.iter().any(|u| u["reason"] == "invalid_threshold" && u["roots"].is_null()),
        "expected invalid_threshold in unresolved_bindings: {unresolved:?}"
    );

    // Collection E: unavailable binding definition stays explicit and keeps
    // non-met admission on its root `undefined` rather than falsely `unmet`.
    let e = &out["collections"][&fmt(col_missing_def)];
    assert_eq!(e["status"], json!("ok"));
    assert_eq!(e["kind"], json!("keyed"));
    let e_unresolved = e["policy"]["unresolved_bindings"].as_array().unwrap();
    let unstored_def_hex = format!("blake3:{}", hex::encode(unstored_def_handle.raw));
    assert!(
        e_unresolved.iter().any(|u| {
            u["reason"] == "unavailable_definition" && u["definition"] == unstored_def_hex
        }),
        "expected unavailable_definition in unresolved_bindings: {e_unresolved:?}"
    );
    let r1_e = &e["observed_subjects"][&hex::encode(r1.public_key().get_handle().raw)];
    assert_eq!(r1_e["invocation"]["keyed_write"]["outcome"], json!("undefined"));
    assert!(
        r1_e["invocation"]["keyed_write"]["missing"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["kind"] == "definition" && m["handle"] == unstored_def_hex)
    );

    let subjects = a["observed_subjects"].as_object().unwrap();

    // Intermediate delegate `mid`: READ met, delegation READ met, transport_write met (OPEN),
    // keyed_write UNMET (OPEN never licenses keyed COMMITs!).
    let mid_id = hex::encode(mid.public_key().get_handle().raw);
    let mid_row = &subjects[&mid_id];
    assert_eq!(mid_row["observed_as"]["proof_delegate"], json!(true));
    assert_eq!(mid_row["observed_as"]["policy_root"], json!(false));
    assert_eq!(mid_row["invocation"]["read"]["outcome"], json!("met"));
    assert_eq!(mid_row["invocation"]["transport_write"]["outcome"], json!("met"));
    assert_eq!(mid_row["invocation"]["keyed_write"]["outcome"], json!("unmet"));
    assert_eq!(mid_row["delegation"]["read"]["outcome"], json!("met"));

    // Leaf delegate `leaf`: invoke-only READ -> invocation met, delegation strictly unmet.
    let leaf_id = hex::encode(leaf.public_key().get_handle().raw);
    let leaf_row = &subjects[&leaf_id];
    assert_eq!(leaf_row["invocation"]["read"]["outcome"], json!("met"));
    assert_eq!(leaf_row["delegation"]["read"]["outcome"], json!("unmet"));
    assert!(
        leaf_row["delegation"]["read"]["alternatives"]
            .as_array()
            .unwrap()
            .iter()
            .all(|alt| alt["contributing_roots"].as_array().unwrap().is_empty()),
        "invoke-only leaf must have zero delegation contributing_roots: {leaf_row}"
    );

    // Disjoint 2-of-3 control: `split_del` has 1 share in alt_a (r1) and 1 in alt_b (r4);
    // both contributions visible per binding, neither 2-of-3 quorum met!
    let split_id = hex::encode(split_del.public_key().get_handle().raw);
    let split_row = &subjects[&split_id];
    let r1_hex = hex::encode(r1.public_key().get_handle().raw);
    let r4_hex = hex::encode(r4.public_key().get_handle().raw);
    let split_alts = split_row["delegation"]["read"]["alternatives"].as_array().unwrap();
    let alt_with_r1 = split_alts
        .iter()
        .find(|alt| alt["threshold"] == 2 && alt["contributing_roots"] == json!([r1_hex]))
        .expect("alt_a contributing r1");
    let alt_with_r4 = split_alts
        .iter()
        .find(|alt| alt["threshold"] == 2 && alt["contributing_roots"] == json!([r4_hex]))
        .expect("alt_b contributing r4");
    assert_eq!(alt_with_r1["outcome"], json!("unmet"));
    assert_eq!(alt_with_r4["outcome"], json!("unmet"));

    // Missing proof definition blob: `undef_del` reports missing definition handle explicitly.
    let undef_id = hex::encode(undef_del.public_key().get_handle().raw);
    let undef_row = &subjects[&undef_id];
    assert_eq!(undef_row["invocation"]["read"]["outcome"], json!("undefined"));
    assert_eq!(undef_row["delegation"]["read"]["outcome"], json!("undefined"));
    assert!(
        undef_row["invocation"]["read"]["missing"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["kind"] == "definition" && m["handle"] == missing_proof_def_hex),
        "expected missing proof definition in missing: {undef_row}"
    );
    assert!(
        undef_row["delegation"]["read"]["missing"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["kind"] == "definition" && m["handle"] == missing_proof_def_hex),
        "expected missing proof definition in delegation missing: {undef_row}"
    );
}

#[test]
fn collection_audience_legacy_separates_open_quorum_delegation_and_undefined() {
    use ed25519_dalek::SigningKey;
    use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
    use triblespace::core::capability::policy::{
        KIND_ADMISSION_POLICY_OPEN, KIND_ADMISSION_POLICY_QUORUM, admission_invoke_threshold,
        admission_policy_root, capability_handle,
    };
    use triblespace::core::capability::{
        CapabilityProof, capability_action, capability_delegate_action,
    };
    use triblespace::core::collection::{
        ACTION_READ, ACTION_WRITE, AdmissionPolicy, CollectionPolicy, descriptor, read_capability,
        write_capability,
    };
    use triblespace::core::metadata;
    use triblespace::core::repo::CapabilityProofStore;

    let f = Fixture::new();
    let sk = |seed: u8| SigningKey::from_bytes(&[seed; 32]);
    let (k1, k2, k3, k4, k5, k6) = (sk(11), sk(12), sk(13), sk(14), sk(15), sk(16));
    let (split_del, mid, leaf, undef_del, stranger) = (sk(17), sk(18), sk(19), sk(20), sk(21));

    let missing_cap_frag = entity! {
        capability_action: ACTION_READ,
        capability_delegate_action: ACTION_READ,
        metadata::name: "missing-legacy-proof-cap",
    };
    let missing_cap_handle =
        triblespace::core::blob::IntoBlob::<SimpleArchive>::to_blob(missing_cap_frag.facts().clone())
            .get_handle();

    let (col_legacy, col_denied) = {
        let mut guard = f.config.node.lock().unwrap();
        let store = guard.as_mut().unwrap();
        let self_sk = store.writer.compat_signer().unwrap();
        let self_vk = self_sk.verifying_key();

        let read_def = entity! { capability_action: ACTION_READ };
        let write_def = entity! { capability_action: ACTION_WRITE };
        store
            .pile
            .put::<SimpleArchive, _>(read_def.facts().clone())
            .unwrap();
        store
            .pile
            .put::<SimpleArchive, _>(write_def.facts().clone())
            .unwrap();

        let alt_a = AdmissionPolicy::quorum(
            [k1.verifying_key(), k2.verifying_key(), k3.verifying_key()],
            2,
            None,
        )
        .unwrap()
        .binding(read_capability());
        let alt_b = AdmissionPolicy::quorum(
            [k4.verifying_key(), k5.verifying_key(), k6.verifying_key()],
            2,
            None,
        )
        .unwrap()
        .binding(read_capability());
        let self_read = AdmissionPolicy::direct(self_vk).binding(read_capability());
        let open_write = entity! {
            capability_handle: write_capability(),
            metadata::tag: KIND_ADMISSION_POLICY_OPEN,
        };
        let invalid_thresh = entity! {
            capability_handle: read_capability(),
            metadata::tag: KIND_ADMISSION_POLICY_QUORUM,
            admission_policy_root: k1.verifying_key(),
            admission_invoke_threshold: 4u32,
        };
        let desc = descriptor::named_with_policies::<SimpleArchive>(
            "legacy-census",
            self_read + alt_a + alt_b + open_write + invalid_thresh,
        );
        let col_legacy = store
            .pile
            .register_collection::<SimpleArchive>(desc)
            .unwrap()
            .handle();

        let del_only_def = store
            .pile
            .put::<SimpleArchive, _>(entity! { capability_delegate_action: ACTION_READ }.facts().clone())
            .unwrap();
        let inv_del_def = store
            .pile
            .put::<SimpleArchive, _>(
                entity! {
                    capability_action: ACTION_READ,
                    capability_delegate_action: ACTION_READ,
                }
                .facts()
                .clone(),
            )
            .unwrap();

        // Disjoint 2-of-3 control: 1 delegable READ share from k1 (alt_a) and 1 from k4 (alt_b).
        store
            .pile
            .insert_proof(CapabilityProof::new(
                col_legacy.into(),
                &k1,
                del_only_def,
                split_del.verifying_key(),
            ))
            .unwrap();
        store
            .pile
            .insert_proof(CapabilityProof::new(
                col_legacy.into(),
                &k4,
                del_only_def,
                split_del.verifying_key(),
            ))
            .unwrap();

        // 2-hop chain self -> mid (invoke+delegate READ) -> leaf (invoke-only READ).
        let p_mid = CapabilityProof::new(col_legacy.into(), &self_sk, inv_del_def, mid.verifying_key());
        let p_leaf = p_mid
            .delegate(&mid, read_capability(), leaf.verifying_key())
            .unwrap();
        store.pile.insert_proof(p_leaf).unwrap();

        // Undefined proof for undef_del: k1 valid + k2 missing definition blob.
        store
            .pile
            .insert_proof(CapabilityProof::new(
                col_legacy.into(),
                &k1,
                inv_del_def,
                undef_del.verifying_key(),
            ))
            .unwrap();
        store
            .pile
            .insert_proof(CapabilityProof::new(
                col_legacy.into(),
                &k2,
                missing_cap_handle,
                undef_del.verifying_key(),
            ))
            .unwrap();

        // Stranger-only legacy collection (denied to observer).
        let desc_denied = descriptor::named_with_policies::<SimpleArchive>(
            "stranger-legacy",
            CollectionPolicy::new(
                AdmissionPolicy::direct(stranger.verifying_key()),
                AdmissionPolicy::direct(stranger.verifying_key()),
            )
            .fragment(),
        );
        let col_denied = store
            .pile
            .register_collection::<SimpleArchive>(desc_denied)
            .unwrap()
            .handle();

        store.pile.flush().unwrap();
        (col_legacy, col_denied)
    };

    // Empty roots list is refused as invalid arguments.
    assert!(
        f.call("config_collection_audience", json!({"roots": []}))
            .is_err()
    );

    let fmt = |h: CollectionHandle| format!("blake3:{}", hex::encode(h.raw));
    let out = f
        .call(
            "config_collection_audience",
            json!({"roots": [fmt(col_legacy), fmt(col_denied)]}),
        )
        .unwrap();

    assert_eq!(out["observing_node_id"], f.inspect()["node_id"]);
    assert_eq!(out["collections"][&fmt(col_denied)]["status"], json!("read_denied"));
    assert!(out["collections"][&fmt(col_denied)].get("policy").is_none());

    let c = &out["collections"][&fmt(col_legacy)];
    assert_eq!(c["status"], json!("ok"));
    assert_eq!(c["kind"], json!("legacy"));
    assert_eq!(c["policy"]["open"], json!({"read": false, "write": true}));
    assert!(
        c["policy"]["unresolved_bindings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["reason"] == "invalid_threshold" && u["roots"].is_null())
    );

    let subjects = c["observed_subjects"].as_object().unwrap();

    // Disjoint 2-of-3 control: both contributions visible per binding, neither met.
    let split_row = &subjects[&hex::encode(split_del.verifying_key().to_bytes())];
    assert_eq!(split_row["delegation"]["read"]["outcome"], json!("unmet"));
    let k1_hex = hex::encode(k1.verifying_key().to_bytes());
    let k4_hex = hex::encode(k4.verifying_key().to_bytes());
    let alts = split_row["delegation"]["read"]["alternatives"].as_array().unwrap();
    assert!(alts.iter().any(|a| a["threshold"] == 2 && a["contributing_roots"] == json!([k1_hex]) && a["outcome"] == "unmet"));
    assert!(alts.iter().any(|a| a["threshold"] == 2 && a["contributing_roots"] == json!([k4_hex]) && a["outcome"] == "unmet"));

    // Intermediate `mid` vs invoke-only `leaf`.
    let mid_row = &subjects[&hex::encode(mid.verifying_key().to_bytes())];
    assert_eq!(mid_row["invocation"]["read"]["outcome"], json!("met"));
    assert_eq!(mid_row["invocation"]["write"]["outcome"], json!("met"));
    assert_eq!(mid_row["delegation"]["read"]["outcome"], json!("met"));

    let leaf_row = &subjects[&hex::encode(leaf.verifying_key().to_bytes())];
    assert_eq!(leaf_row["invocation"]["read"]["outcome"], json!("met"));
    assert_eq!(leaf_row["delegation"]["read"]["outcome"], json!("unmet"));

    // Missing definition blob keeps Undefined explicit.
    let undef_row = &subjects[&hex::encode(undef_del.verifying_key().to_bytes())];
    assert_eq!(undef_row["invocation"]["read"]["outcome"], json!("undefined"));
    assert_eq!(undef_row["delegation"]["read"]["outcome"], json!("undefined"));
    let missing_hex = format!("blake3:{}", hex::encode(missing_cap_handle.raw));
    assert!(
        undef_row["delegation"]["read"]["missing"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["kind"] == "definition" && m["handle"] == missing_hex)
    );
}

#[test]
fn workspace_history_keeps_direct_destinations_separate_from_current_selection() {
    use faculties::schemas::workspace::PROJECT_DESTINATION;
    use faculties::workspace::project_destination;

    let f = Fixture::new();
    let anchor = genid().id;
    let first = genid();
    let second = genid();
    let a = CollectionHandle::new([41; 32]);
    let b = CollectionHandle::new([42; 32]);
    let route = |root: CollectionHandle| entity! {
        metadata::tag: PROJECT_DESTINATION, config::selects: root,
    };
    f.annotate(entity! { &first @ metadata::tag: attrs::WORKSPACE,
        config::anchor: anchor, attrs::enrolled: true, metadata::name: "Workshop",
        attrs::workspace_route*: route(a),
    });
    let config = || f.config.node.lock().unwrap().as_mut().unwrap().config().unwrap();
    let before = config();
    f.annotate(entity! { &second @ metadata::tag: attrs::WORKSPACE,
        config::anchor: anchor, attrs::enrolled: true, metadata::name: "Workshop",
        metadata::supersedes: first.id, attrs::workspace_route*: route(b),
    });
    let after = config();
    assert_eq!(project_destination(&before.facts().unwrap(), first.id).unwrap(), Some(a));
    assert_eq!(project_destination(&after.facts().unwrap(), first.id).unwrap(), None);
    assert_eq!(project_destination(&after.facts().unwrap(), second.id).unwrap(), Some(b));

    // An ambiguous revision remains inspectable without choosing a winner.
    f.annotate(entity! { &second @ attrs::workspace_route*: route(a) });
    assert!(project_destination(&config().facts().unwrap(), second.id).is_err());
    let history = f.call("config_workspace_history", json!({})).unwrap();
    let states = history["active_config"].as_array().unwrap();
    let entry = |id: Id| states.iter().find(|r| r["revision"] == format!("{id:X}")).unwrap();
    let ha = format!("blake3:{}", hex::encode(a.raw));
    let hb = format!("blake3:{}", hex::encode(b.raw));
    assert_eq!(entry(first.id)["destinations"], json!([ha]));
    assert_eq!(entry(second.id)["destinations"], json!([ha, hb]));
    assert_eq!(entry(first.id)["roles"], json!([]));
    assert_eq!(entry(second.id)["supersedes"], json!([format!("{:X}", first.id)]));
}

#[test]
fn direct_workspace_selection_keeps_a_mention_in_one_of_two_same_label_collections() {
    use faculties::schemas::compass;
    use triblespace::core::collection::{Collection, CollectionSnapshotExt};

    let f = Fixture::new();
    let make = || {
        let created = f.call("config_create_workspace", json!({
            "observation":f.inspect()["observation"],"label":"Workshop","destination":"new"
        })).unwrap();
        let id = revision(created["workspace"].as_str().unwrap()).unwrap();
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let view = node.config().unwrap();
        let root = faculties::workspace::project_destination(&view.facts().unwrap(), id).unwrap().unwrap();
        let collection = Collection::<blobencodings::SimpleArchive>::open(&node.pile.snapshot().unwrap(), root).unwrap();
        (id, collection)
    };
    let (a, first) = make();
    let (b, second) = make();
    assert_ne!(first.handle(), second.handle());
    let a = format!("{a:X}");
    let b = format!("{b:X}");
    assert!(call(&f.dispatch, "list_workspaces", json!({"selector":"Workshop"})).is_err());
    let added = call(&f.dispatch, "relations_add", json!({"workspace":a,"label":"Juniper"})).unwrap();
    let person = Id::from_hex(added.lines().find_map(|s| s.strip_prefix("person: ")).unwrap()).unwrap();
    let added = call(&f.dispatch, "goals_add", json!({"workspace":a,"title":"Read with @Juniper"})).unwrap();
    let goal = Id::from_hex(added.lines().find_map(|s| s.strip_prefix("Added goal ")).unwrap()).unwrap();
    for (id, expected) in [(a, true), (b, false)] {
        let people = call(&f.dispatch, "relations_list", json!({"workspace":id})).unwrap();
        let goals = call(&f.dispatch, "goals_list", json!({"workspace":id})).unwrap();
        assert_eq!(people.contains("Juniper"), expected);
        assert_eq!(goals.contains("Read with @Juniper"), expected);
    }
    let mut guard = f.config.node.lock().unwrap();
    let snapshot = guard.as_mut().unwrap().pile.snapshot().unwrap();
    for (collection, expected) in [(first, true), (second, false)] {
        let data: TribleSet = snapshot.collection(collection).unwrap().view().unwrap();
        assert_eq!(exists!(pattern!(&data, [{ goal @ compass::board::mention: person }])), expected);
    }
}

#[test]
fn direct_workspace_adopts_its_own_history_then_catches_a_late_old_write() -> Result<()> {
    use faculties::schemas::{blockdag, orient, swarm_health, workspace::PROJECT_DESTINATION};
    use faculties::orient::{Orient, PresentationClaim, ReceiptRouteWithdrawn, presented_events};
    use faculties::secrets::Secrets;
    use faculties::storage::Storage;
    use triblespace::core::collection::{Collection, CollectionSnapshotExt};

    let dir = tempfile::tempdir()?;
    let bootstrap = Bootstrap::new(dir.path());
    let legacy = init::prepare(&bootstrap).unwrap();
    crate::node_keys::switched_fixture(&bootstrap.key);
    let binding = NodeBinding {
        pile: bootstrap.pile.clone(),
        key: bootstrap.key.clone(),
        signer: legacy.verifying_key().to_bytes(),
    };
    let mut store = NodeStore::open_node(&binding.pile, &binding.key)?;
    let mut original = Vec::new();
    for label in ["private", "work", "work/management"] {
        let view = store.config()?;
        let id = store.create_workspace(&view, label)?;
        original.push(store.config()?.workspace(id)?.unwrap());
    }
    let telemetry = crate::sync_telemetry::Destination {
        root: store.metrics.handle(),
        worker: "scratch".into(),
    };
    let view = store.config()?;
    store.set_sync_telemetry(&view, Some(&telemetry))?;
    let old_health = original[0].routes[&swarm_health::DEFAULT_SCOPE_ID];
    let view = store.config()?;
    store.set_health_destination(&view, Some(old_health))?;
    let mut reporter = crate::swarm_health::Reporter::default();
    reporter.publish(&mut store, None)?;
    let node = Arc::new(Mutex::new(Some(store)));
    let open = || {
        let reader = node.clone();
        WorkspaceDispatch::new(binding.clone(), move || reader.lock().unwrap().as_mut().unwrap().config())
    };
    let dispatch = open()?;
    let storage = |ws: &Workspace| -> Result<Storage> {
        Ok(Storage::new(binding.pile.clone(), Some(binding.storage_key()?))
            .with_collections(ws.routes.clone()))
    };
    let read = |store: &mut NodeStore, root: CollectionHandle| -> Result<TribleSet> {
        let snap = store.pile.snapshot()?;
        let col = Collection::<blobencodings::SimpleArchive>::open(&snap, root)?;
        Ok(snap.collection_acquiring(col)?.view()?)
    };
    let mut evidence = Vec::new();
    for ws in &original {
        let id = format!("{:X}", ws.id);
        let note = format!("note for {}", ws.label);
        let memory = call(&dispatch, "memory_create", json!({"workspace":id,"summary":note}))?;
        let memory = memory.lines().find_map(|s| s.strip_prefix("id: ")).unwrap().to_string();
        let secret = Secrets::with_storage(storage(ws)?);
        secret.bind_encryption_key()?;
        let key = secret.add(&format!("fixture {}", ws.label), ws.label.as_bytes())?;
        let content = json!({"type":"user","sessionId":ws.label,"uuid":"first",
            "timestamp":"2026-03-01T15:34:01Z","message":{"role":"user","content":note}});
        call(&dispatch, "archive_import", json!({"workspace":id,"source":"claude-code",
            "source_name":"scratch.jsonl","content":content.to_string()}))?;
        let mut guard = node.lock().unwrap();
        let store = guard.as_mut().unwrap();
        let facts = read(store, ws.routes[&blockdag::DEFAULT_SCOPE_ID])?;
        let projection = find!(p: Id, pattern!(&facts, [{ ?p @ metadata::tag: blockdag::source_projection::KIND }]))
            .next().context("missing archive projection")?;
        drop(guard);
        let receipt = PresentationClaim {
            collection: ws.routes[&orient::RECEIPTS_SCOPE_ID],
            observer: genid().id,
            events: vec![genid().id],
            messages_only: true,
            habits: Vec::new(),
        };
        Orient::with_storage(storage(ws)?).present(&receipt)?;
        evidence.push((memory, key, projection, receipt));
    }
    let carry = |store: &mut NodeStore, ws: &Workspace, target| {
        let view = store.config()?;
        store.carry_workspace_sources(&view, ws, ws.routes.iter().map(|(&r,&h)| (r,h)).collect(),
            vec![], target, true)
    };
    let mut destinations = Vec::new();
    for ws in &original {
        let mut guard = node.lock().unwrap();
        let store = guard.as_mut().unwrap();
        let report = carry(store, ws, None)?;
        assert_eq!(report.distinct_sources.len(), ws.routes.len());
        assert_eq!((report.missing_after, report.outstanding_after), (Some(0), Some(0)));
        let target = report.target.unwrap();
        assert_ne!(target, telemetry.root);
        assert!(!report.distinct_sources.contains(&telemetry.root));
        let route = entity! { metadata::tag: PROJECT_DESTINATION, config::selects: target };
        let mut edit = entity! { metadata::tag: attrs::WORKSPACE, config::anchor: ws.anchor,
            metadata::name: ws.label.as_str(), attrs::enrolled: true,
            metadata::supersedes: ws.id, attrs::workspace_route*: route };
        let next = edit.root().unwrap();
        let view = store.config()?;
        if view.health_destination()? == Some(ws.routes[&swarm_health::DEFAULT_SCOPE_ID]) {
            let previous = crate::node_store::reporting_revisions(&view.facts()?, attrs::HEALTH_REPORTING);
            edit += entity! { config::anchor: attrs::HEALTH_REPORTING, config::selects: target,
                metadata::supersedes*: previous };
        }
        store.writer.commit(&mut store.pile, store.config, edit)?;
        store.pile.flush()?;
        destinations.push((next, target));
    }
    assert_eq!(destinations.iter().map(|(_,root)| root).collect::<BTreeSet<_>>().len(), 3);
    for ws in &original {
        assert!(call(&dispatch, "goals_list", json!({"workspace":format!("{:X}",ws.id)})).is_err());
    }
    {
        let mut guard = node.lock().unwrap();
        let store = guard.as_mut().unwrap();
        assert_eq!(store.config()?.health_destination()?, Some(destinations[0].1));
        let before = read(store, old_health)?;
        let current = read(store, destinations[0].1)?;
        reporter.publish(store, None)?;
        assert_eq!(read(store, old_health)?, before);
        assert!(read(store, destinations[0].1)?.len() > current.len());
        assert_eq!(carry(store, &original[1], Some(destinations[1].1))?.carried_net_new, 0);
    }
    // A disconnected writer still has the old selection. The first empty
    // local pass could not have proved this writer was finished.
    let old = faculties::goals::mcp::Goals::with_storage(storage(&original[1])?);
    call(&old, "goals_add", json!({"title":"late delivery"}))?;
    let mut late = evidence[1].3.clone();
    late.events = vec![genid().id];
    let direct = node.lock().unwrap().as_mut().unwrap().config()?
        .runtime_workspace(destinations[1].0)?.unwrap();
    let rejected = Orient::with_storage(storage(&direct)?).present(&late).unwrap_err();
    assert!(rejected.is::<ReceiptRouteWithdrawn>(), "{rejected:#}");
    Orient::with_storage(storage(&original[1])?).present(&late)?;
    let selected = format!("{:X}", destinations[1].0);
    assert!(!call(&dispatch, "goals_list", json!({"workspace":selected}))?.contains("late delivery"));
    {
        let mut guard = node.lock().unwrap();
        let store = guard.as_mut().unwrap();
        let before = read(store, destinations[1].1)?;
        assert!(!presented_events(&before, late.observer).contains(&late.events[0]));
        assert!(carry(store, &original[1], Some(destinations[1].1))?.carried_net_new > 0);
        assert_eq!(carry(store, &original[1], Some(destinations[1].1))?.carried_net_new, 0);
    }
    dispatch.close()?;
    node.lock().unwrap().take().unwrap().close()?;
    *node.lock().unwrap() = Some(NodeStore::open_node(&binding.pile, &binding.key)?);
    let dispatch = open()?;
    {
        let view = node.lock().unwrap().as_mut().unwrap().config()?;
        assert_eq!(view.sync_telemetry()?, Some(telemetry));
        assert_eq!(view.health_destination()?, Some(destinations[0].1));
    }
    for (i, &(id, root)) in destinations.iter().enumerate() {
        let hex_id = format!("{id:X}");
        let board = call(&dispatch, "goals_list", json!({"workspace":hex_id}))?;
        assert_eq!(board.contains("late delivery"), i == 1);
        let credentials = call(&dispatch, "secrets_list", json!({"workspace":hex_id}))?;
        let facts = read(node.lock().unwrap().as_mut().unwrap(), root)?;
        let secrets = Secrets::with_storage(Storage::new(binding.pile.clone(), Some(binding.storage_key()?))
            .with_collections(BTreeMap::from([(faculties::secrets::DEFAULT_SCOPE_ID,root)])));
        for (j, (memory,key,projection,receipt)) in evidence.iter().enumerate() {
            let expected = i == j;
            let events = presented_events(&facts, receipt.observer);
            assert_eq!(events.contains(&receipt.events[0]), expected);
            assert_eq!(events.contains(&late.events[0]), expected && i == 1);
            let note = format!("note for {}", original[j].label);
            let recalled = call(&dispatch, "memory_raw", json!({"workspace":hex_id,"id":memory}));
            let archived = call(&dispatch, "archive_show", json!({"workspace":hex_id,"id":format!("{projection:X}")}));
            if expected {
                assert_eq!(recalled?.trim_end(), note);
                assert!(archived?.contains(&note));
                assert!(credentials.contains(&format!("fixture {}", original[j].label)));
                assert_eq!(&*secrets.get(*key)?, original[j].label.as_bytes());
            } else {
                assert!(recalled.is_err() || !recalled?.contains(&note));
                assert!(archived.is_err() || !archived?.contains(&note));
                assert!(secrets.get(*key).is_err());
            }
        }
    }
    dispatch.close()?;
    node.lock().unwrap().take().unwrap().close()?;
    Ok(())
}

#[test]
fn config_direct_workspace_rename_preserves_destination_and_manual_unselection() -> Result<()> {
    use triblespace::core::collection::selection;
    let f = Fixture::new();
    let start = f.inspect()["observation"].clone();
    let create = json!({"observation":start,"label":"First","destination":"new"});
    let mut invalid = create.clone();
    invalid["collection"] = json!("new");
    assert!(f.call("config_create_workspace", invalid).is_err());
    let mut invalid = create.clone();
    invalid["routes"] = json!([]);
    assert!(f.call("config_create_workspace", invalid).is_err());
    let first = f.call("config_create_workspace", create.clone())?["workspace"].clone();
    assert!(f.call("config_create_workspace", create).is_err());
    f.reopen_node();
    let inspect = f.inspect();
    assert_eq!(inspect["unavailable"], json!([]));
    let entry = &inspect["workspaces"][0];
    assert_eq!(entry["workspace"], first);
    assert_eq!(entry["roles"], json!([]));
    let root = parse_handle(entry["destination"].as_str().unwrap())?;
    assert_eq!(f.selection().sync, [root]);
    let edit = json!({"workspace":first,"observation":inspect["observation"],"label":"Second"});
    let mut invalid = edit.clone();
    invalid["add_private_role"] = json!("files");
    assert!(f.call("config_edit_workspace", invalid).is_err());
    {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let signer = node.writer.compat_signer().unwrap();
        selection::write_sync_selection(&mut node.pile, node.config, &signer, root, false)?;
        node.pile.flush()?;
    }
    assert!(f.call("config_edit_workspace", edit.clone()).is_err());
    let mut current = edit;
    current["observation"] = f.inspect()["observation"].clone();
    let second = f.call("config_edit_workspace", current)?["workspace"].clone();
    assert_ne!(first, second);
    f.reopen_node();
    assert!(f.selection().sync.is_empty());
    let inspect = f.inspect();
    let row = &inspect["workspaces"][0];
    assert_eq!(row["workspace"], second);
    assert_eq!(row["label"], "Second");
    assert_eq!(row["destination"], entry["destination"]);
    assert_eq!(row["roles"], json!([]));
    assert!(call(&f.dispatch, "goals_list", json!({"workspace":first})).is_err());
    call(&f.dispatch, "goals_list", json!({"workspace":second}))?;
    assert!(f.call("config_edit_workspace", json!({
        "observation":inspect["observation"],"workspace":first,"label":"stale"
    })).is_err());
    Ok(())
}

#[test]
fn config_direct_workspace_admission_preserves_read_only_access() -> Result<()> {
    let owner = Fixture::new();
    let recipient = Fixture::new();
    let id = owner.call("config_create_workspace", json!({
        "observation":owner.inspect()["observation"],"label":"Shared","destination":"new"
    }))?["workspace"].clone();
    let original = owner.config.node.lock().unwrap().as_mut().unwrap().config()?
        .runtime_workspace(revision(id.as_str().unwrap())?)?.unwrap();
    let handle = root_handles(&original)[0].clone();
    let create = || json!({"observation":recipient.inspect()["observation"],
        "label":"Read only","destination":handle});
    owner.publish_descriptors_to(&recipient, &original);
    assert!(recipient.call("config_create_workspace", create()).is_err());
    assert_eq!(recipient.inspect()["workspaces"], json!([]));
    owner.deliver(original.id, &original, &recipient);
    let proofs = recipient.proofs();
    let local = recipient.call("config_create_workspace", create())?["workspace"].clone();
    recipient.reopen_node();
    assert_eq!(recipient.inspect()["workspaces"][0]["destination"], handle);
    call(&recipient.dispatch, "goals_list", json!({"workspace":local}))?;
    assert!(call(&recipient.dispatch, "goals_add", json!({
        "workspace":local,"title":"read_denied"
    })).is_err());
    assert_eq!(recipient.proofs(), proofs);
    Ok(())
}

#[test]
fn config_direct_workspace_keyed_creation_survives_cold_reopen() -> Result<()> {
    use triblespace::core::collection::selection::{Selection, sync_selection};
    let f = Fixture::new();
    let reopen = |switch| -> Result<()> {
        let mut guard = f.config.node.lock().unwrap();
        guard.take().unwrap().close()?;
        let binding = &f.config.binding;
        if switch {
            crate::node_keys::switched_fixture(&binding.key);
        }
        *guard = Some(NodeStore::open_node(&binding.pile, &binding.key)?);
        Ok(())
    };
    reopen(true)?;
    let first = f.call("config_create_workspace", json!({
        "observation":f.inspect()["observation"],"label":"Workshop","destination":"new"
    }))?["workspace"].clone();
    reopen(false)?;
    let seen = f.inspect();
    let root = parse_handle(seen["workspaces"][0]["destination"].as_str().unwrap())?;
    let second = f.call("config_edit_workspace", json!({
        "workspace":first,"observation":seen["observation"],"label":"Studio"
    }))?["workspace"].clone();
    reopen(false)?;
    let view = f.config.node.lock().unwrap().as_mut().unwrap().config()?;
    let facts = view.facts()?;
    assert_eq!(sync_selection(&facts, root), Selection::Selected);
    assert_eq!(view.workspace_pin("Studio")?, revision(second.as_str().unwrap())?);
    assert_eq!(faculties::workspace::project_destination(&facts, view.workspace_pin("Studio")?)?, Some(root));
    assert!(view.runtime_workspace(revision(first.as_str().unwrap())?)?.is_none());
    call(&f.dispatch, "goals_add", json!({"workspace":second,"title":"Blue pencil"}))?;
    assert!(call(&f.dispatch, "goals_list", json!({"workspace":second}))?.contains("Blue pencil"));
    Ok(())
}

// Transfer committed records and the blobs they reference, never the writer’s
// indexes. This tests the receiver independently of network scheduling.
fn receive_keyed_goals(owner: &Fixture, peer: &Fixture, root: CollectionHandle) -> Result<()> {
    use triblespace::core::collection::Collection;
    use triblespace::core::repo::{KeyedCommitRead, KeyedCommitStore, reachable, transfer};

    let snapshot = {
        let mut guard = owner.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        node.pile.refresh()?;
        node.pile.snapshot()?
    };
    let commits = snapshot.keyed_commits(root)?;
    assert!(!commits.is_empty());
    peer.dispatch.close()?;
    let mut guard = peer.config.node.lock().unwrap();
    let node = guard.as_mut().unwrap();
    let blobs = commits.iter().flat_map(|commit| commit.blob_references());
    for result in transfer(&snapshot, &mut node.pile, reachable(&snapshot, blobs)) {
        result?;
    }
    for commit in commits {
        node.pile.insert_keyed_commit(&commit)?;
    }
    let source = Collection::<blobencodings::SimpleArchive>::open(&node.pile.snapshot()?, root)?;
    let targets = faculties::maintenance::workspace::register(
        &mut node.pile, faculties::schemas::compass::DEFAULT_SCOPE_ID, source,
    )?;
    let mut driver = crate::runtime::maintenance_driver(
        targets.into_iter().map(trible::maintenance::Target::Handle),
    )?;
    let signer = node.writer.keyed().unwrap().signer().clone();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(async {
        while let Some(pass) = driver.tick_keyed(&mut node.pile, &signer, &mut |_| {}).await? {
            assert_eq!(pass.failures, 0);
        }
        Ok::<_, anyhow::Error>(())
    })?;
    node.pile.flush()?;
    guard.take().unwrap().close()?;
    *guard = Some(NodeStore::open_node(&peer.config.binding.pile, &peer.config.binding.key)?);
    Ok(())
}

#[test]
fn incremental_copy_keeps_old_routes_and_preserves_destination_writes() -> Result<()> {
    let f = Fixture::with_keyed(true);
    let source = f.create("Original");
    let original = f.workspace(&source);
    let peer = Fixture::with_keyed(true);
    let destination = shared_destination(&f, &peer);
    let select = |node: &Fixture| -> Result<Value> {
        Ok(node.call("config_create_workspace", json!({
            "observation": node.inspect()["observation"], "label": "Staging",
            "destination": format!("blake3:{}", hex::encode(destination.raw)),
        }))?["workspace"].clone())
    };
    let target = select(&f)?;
    let reader = select(&peer)?;
    assert_ne!(target, reader);
    let copy = || -> Result<usize> {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let view = node.config()?;
        assert_eq!(
            view.saved_workspace(original.id)?,
            Some((original.clone(), None))
        );
        let roles = original
            .routes
            .iter()
            .map(|(&role, &root)| (role, root))
            .collect();
        let report =
            node.carry_workspace_sources(&view, &original, roles, vec![], Some(destination), true)?;
        assert_eq!(report.workspace_after, None);
        assert_eq!(report.target, Some(destination));
        assert_eq!(
            (report.missing_after, report.outstanding_after),
            (Some(0), Some(0))
        );
        assert!(!node.config_changed(&view)?);
        Ok(report.carried_net_new)
    };
    let added = call(
        &f.dispatch,
        "goals_add",
        json!({"workspace": source, "title": "Field notes"}),
    )?;
    let id = added
        .trim()
        .strip_prefix("Added goal ")
        .context("goal receipt")?;
    let note = |ws: &Value, text: &str| -> Result<String> {
        let receipt = call(
            &f.dispatch,
            "goals_note",
            json!({"workspace": ws, "id": id, "note": text}),
        )?;
        Ok(receipt
            .strip_prefix("Added note ")
            .context("note receipt")?
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned())
    };
    let show = |node: &Fixture, ws: &Value| -> Result<String> {
        let mut text = String::new();
        node.dispatch.call(
            "goals_show",
            Bytes::from(serde_json::to_vec(&json!({"workspace": ws, "id": id}))?),
            &mut Out::new(&mut |part| {
                match part {
                    Part::Text { text: value } => text.push_str(&value),
                    Part::Note { text } => panic!("incomplete goal read: {text}"),
                    _ => panic!("unexpected goal output"),
                }
                Ok(())
            }),
        )?;
        Ok(text)
    };

    assert!(copy()? > 0);
    assert!(show(&f, &target)?.contains("Field notes"));
    assert_eq!(copy()?, 0);
    receive_keyed_goals(&f, &peer, destination)?;
    assert!(show(&peer, &reader)?.contains("Field notes"));
    let late = note(&source, "old side after empty pass")?;
    let new = note(&target, "destination only")?;
    assert!(!show(&f, &target)?.contains(&late));
    assert!(!show(&f, &source)?.contains(&new));

    assert!(copy()? > 0);
    assert_eq!(copy()?, 0);
    // A successful repeat on the writer says nothing about the other store.
    let before = show(&peer, &reader)?;
    assert!(before.contains("Field notes"));
    assert!(!before.contains(&late));
    assert!(!before.contains(&new));
    receive_keyed_goals(&f, &peer, destination)?;
    let text = show(&peer, &reader)?;
    assert_eq!(text, show(&f, &target)?);
    for (key, body) in [
        (late, "old side after empty pass"),
        (new, "destination only"),
    ] {
        assert_eq!(text.matches(&format!("[{key}]")).count(), 1);
        let (_, row) = text.split_once(&format!("[{key}]")).unwrap();
        assert_eq!(row.lines().nth(1).map(str::trim), Some(body));
    }
    let old = show(&f, &source)?;
    assert!(old.contains("old side after empty pass"));
    assert!(!old.contains("destination only"));
    Ok(())
}

#[test]
fn destination_preflight_coverage_checks_admitted_pairs_and_disclosure() -> Result<()> {
    use faculties::storage::NodeId;
    use triblespace::core::capability::capability_action;
    use triblespace::core::collection::records::CollectionCommit;
    use triblespace::core::collection::successor::quorum_binding;
    use triblespace::core::collection::{
        ACTION_READ, ACTION_WRITE, CollectionData, KeyedCommit, descriptor, read_capability,
        write_capability,
    };
    use triblespace::core::repo::KeyedCommitStore;
    use triblespace::core::signing::{SigningPublicKey, SigningSignature};

    for keyed in [false, true] {
        let a = Fixture::with_keyed(keyed);
        let b = Fixture::with_keyed(keyed);
        let outsider = Fixture::with_keyed(keyed);
        let root = shared_destination(&a, &b);
        let dest_str = format!("blake3:{}", hex::encode(root.raw));

        let sa = a.create("Source A");
        let added_a = call(&a.dispatch, "goals_add", json!({"workspace": sa, "title": "Alpha"}))?;
        assert!(added_a.contains("Added goal "));

        // Default call omits coverage; bytes stay unchanged.
        let bytes_a = std::fs::metadata(&a.config.binding.pile)?.len();
        let plain = a.call("config_preflight_workspace_destination", json!({
            "observation": a.inspect()["observation"],
            "source_workspace": sa,
            "destination": dest_str,
        }))?;
        assert!(plain.get("coverage").is_none());
        assert_eq!(std::fs::metadata(&a.config.binding.pile)?.len(), bytes_a);

        // With include_coverage=true before carry: A sees missing==1, outstanding==1.
        let cov_a0 = a.call("config_preflight_workspace_destination", json!({
            "observation": a.inspect()["observation"],
            "source_workspace": sa,
            "destination": dest_str,
            "include_coverage": true,
        }))?;
        assert_eq!(std::fs::metadata(&a.config.binding.pile)?.len(), bytes_a);
        assert_eq!(cov_a0["applied"], false);
        assert_eq!(cov_a0["coverage"]["complete_for_local_sources"], true);
        assert_eq!(cov_a0["coverage"]["destination_readable"], true);
        assert_eq!(cov_a0["coverage"]["unreadable_source_roots"], json!([]));
        let src_count = cov_a0["coverage"]["source_admitted_count"].as_u64().unwrap();
        assert!(src_count >= 1);
        assert_eq!(cov_a0["coverage"]["destination_admitted_count"], 0);
        assert_eq!(cov_a0["coverage"]["missing_in_destination_count"], src_count);
        assert_eq!(cov_a0["coverage"]["missing_in_destination_sample"].as_array().unwrap().len() as u64, src_count);
        assert_eq!(cov_a0["coverage"]["local_signer_outstanding"], src_count);
        assert_eq!(cov_a0["coverage"]["source_unavailable"], 0);
        assert_eq!(cov_a0["coverage"]["source_undecided"], 0);
        assert_eq!(cov_a0["coverage"]["destination_unavailable"], 0);
        assert_eq!(cov_a0["coverage"]["destination_undecided"], 0);

        // Read-only peer b owes no signature: local_signer_outstanding is null.
        let sb = b.create("Source B");
        let cov_b0 = b.call("config_preflight_workspace_destination", json!({
            "observation": b.inspect()["observation"],
            "source_workspace": sb,
            "destination": dest_str,
            "include_coverage": true,
        }))?;
        assert_eq!(cov_b0["coverage"]["complete_for_local_sources"], true);
        assert_eq!(cov_b0["coverage"]["local_signer_outstanding"], Value::Null);
        assert_eq!(cov_b0["coverage"]["local_signer_target_undecided"], Value::Null);

        // Unauthorized validly-signed commit in destination by read-only peer b must NOT
        // count as admitted or reduce missing_in_destination_count.
        let sample_pair = &cov_a0["coverage"]["missing_in_destination_sample"][0];
        let data_h = parse_handle(sample_pair["data"].as_str().unwrap())?;
        let meta_h = parse_handle(sample_pair["metadata"].as_str().unwrap())?;
        {
            let mut guard_b = b.config.node.lock().unwrap();
            let node_b = guard_b.as_mut().unwrap();
            let mut guard_a = a.config.node.lock().unwrap();
            let node_a = guard_a.as_mut().unwrap();
            let data_hash: CollectionData = Inline::new(data_h.raw);
            let meta_handle: Inline<inlineencodings::Handle<blobencodings::SimpleArchive>> =
                Inline::new(meta_h.raw);
            match &node_b.writer {
                crate::node_keys::NodeWriter::Keyed(keyed_b) => {
                    let (commit, pk_blob, sig_blob) =
                        KeyedCommit::sign(keyed_b.signer(), root, data_hash, meta_handle)?;
                    node_a.pile.put::<SigningPublicKey, _>(pk_blob)?;
                    node_a.pile.put::<SigningSignature, _>(sig_blob)?;
                    node_a.pile.insert_keyed_commit(&commit)?;
                    node_a.pile.flush()?;
                }
                crate::node_keys::NodeWriter::Legacy(key_b) => {
                    let commit = CollectionCommit::sign(key_b, root, data_hash, meta_handle);
                    node_a.pile.insert(CollectionRecord::Commit(commit))?;
                    node_a.pile.flush()?;
                }
            }
        }
        let cov_unadmitted = a.call("config_preflight_workspace_destination", json!({
            "observation": a.inspect()["observation"],
            "source_workspace": sa,
            "destination": dest_str,
            "include_coverage": true,
        }))?;
        assert_eq!(cov_unadmitted["coverage"]["destination_admitted_count"], 0);
        assert_eq!(cov_unadmitted["coverage"]["destination_unadmitted"], 1);
        assert_eq!(cov_unadmitted["coverage"]["missing_in_destination_count"], src_count);

        // Disjoint-set protection: two isolated writers on the same agreed destination
        // carry different goals -> both report missing==0 and identical counts, yet their
        // destination_admitted_digest values differ.
        let c = Fixture::with_keyed(keyed);
        let shared_both_writers = {
            let ids: Vec<_> = [&a, &c]
                .into_iter()
                .map(|f| f.config.node.lock().unwrap().as_ref().unwrap().writer.id())
                .collect();
            let read = entity! { capability_action: ACTION_READ };
            let write = entity! { capability_action: ACTION_WRITE };
            let policies = match (&ids[0], &ids[1]) {
                (NodeId::Legacy(ka), NodeId::Legacy(kc)) => {
                    triblespace::core::collection::AdmissionPolicy::quorum([*ka, *kc], 1, None)
                        .unwrap()
                        .binding(read_capability())
                        + triblespace::core::collection::AdmissionPolicy::quorum([*ka, *kc], 1, None)
                            .unwrap()
                            .binding(write_capability())
                }
                (NodeId::Keyed { public: ka, .. }, NodeId::Keyed { public: kc, .. }) => {
                    quorum_binding(read.clone(), [ka.clone(), kc.clone()], 1).unwrap()
                        + quorum_binding(write.clone(), [ka.clone(), kc.clone()], 1).unwrap()
                }
                _ => unreachable!(),
            };
            let desc = descriptor::named_with_policies::<blobencodings::SimpleArchive>(
                "Agreed RW target",
                policies,
            );
            let mut roots = Vec::new();
            for f in [&a, &c] {
                let mut guard = f.config.node.lock().unwrap();
                let node = guard.as_mut().unwrap();
                for id in &ids {
                    if let NodeId::Keyed { public, .. } = id {
                        node.pile.put::<SigningPublicKey, _>(public.clone()).unwrap();
                    }
                }
                node.pile.put::<blobencodings::SimpleArchive, _>(read.facts().clone()).unwrap();
                node.pile.put::<blobencodings::SimpleArchive, _>(write.facts().clone()).unwrap();
                roots.push(
                    node.pile
                        .register_collection::<blobencodings::SimpleArchive>(desc.clone())
                        .unwrap()
                        .handle(),
                );
                node.pile.flush().unwrap();
            }
            assert_eq!(roots[0], roots[1]);
            roots[0]
        };
        let shared_rw_str = format!("blake3:{}", hex::encode(shared_both_writers.raw));
        let sc = c.create("Source C");
        call(&c.dispatch, "goals_add", json!({"workspace": sc, "title": "Gamma"}))?;
        for (node_f, ws_val) in [(&a, &sa), (&c, &sc)] {
            let ws = node_f.workspace(ws_val);
            let roles = ws.routes.iter().map(|(&r, &h)| (r, h)).collect();
            let mut guard = node_f.config.node.lock().unwrap();
            let node = guard.as_mut().unwrap();
            let view = node.config()?;
            let report = node.carry_workspace_sources(
                &view,
                &ws,
                roles,
                vec![],
                Some(shared_both_writers),
                true,
            )?;
            assert!(report.carried_net_new >= 1);
        }
        let cov_a_rw = a.call("config_preflight_workspace_destination", json!({
            "observation": a.inspect()["observation"],
            "source_workspace": sa,
            "destination": shared_rw_str,
            "include_coverage": true,
        }))?;
        let cov_c_rw = c.call("config_preflight_workspace_destination", json!({
            "observation": c.inspect()["observation"],
            "source_workspace": sc,
            "destination": shared_rw_str,
            "include_coverage": true,
        }))?;
        assert_eq!(cov_a_rw["coverage"]["missing_in_destination_count"], 0);
        assert_eq!(cov_c_rw["coverage"]["missing_in_destination_count"], 0);
        assert_eq!(
            cov_a_rw["coverage"]["destination_admitted_count"],
            cov_c_rw["coverage"]["destination_admitted_count"]
        );
        assert_ne!(
            cov_a_rw["coverage"]["destination_admitted_digest"],
            cov_c_rw["coverage"]["destination_admitted_digest"]
        );
        assert_eq!(cov_a_rw["coverage"]["local_signer_outstanding"], 0);
        assert_eq!(cov_c_rw["coverage"]["local_signer_outstanding"], 0);
        assert_eq!(cov_a_rw["coverage"]["unresident_destination_archives"], 0);

        // Direct workspace preflighted against its own destination still counts admitted pairs
        // (regression against `source == target` filtering in migration::survey).
        let direct_ws = a.call("config_create_workspace", json!({
            "observation": a.inspect()["observation"],
            "label": "Direct Self",
            "destination": shared_rw_str,
        }))?["workspace"].clone();
        let cov_self = a.call("config_preflight_workspace_destination", json!({
            "observation": a.inspect()["observation"],
            "source_workspace": direct_ws,
            "destination": shared_rw_str,
            "include_coverage": true,
        }))?;
        assert_eq!(cov_self["coverage"]["complete_for_local_sources"], true);
        assert_eq!(
            cov_self["coverage"]["source_admitted_count"],
            cov_a_rw["coverage"]["destination_admitted_count"]
        );
        assert_eq!(
            cov_self["coverage"]["destination_admitted_count"],
            cov_a_rw["coverage"]["destination_admitted_count"]
        );
        assert_eq!(
            cov_self["coverage"]["source_admitted_digest"],
            cov_self["coverage"]["destination_admitted_digest"]
        );
        assert_eq!(cov_self["coverage"]["missing_in_destination_count"], 0);
        assert_eq!(cov_self["coverage"]["local_signer_outstanding"], 0);

        // Disclosure boundary: outsider lacking READ on destination gets null destination fields.
        let s_out = outsider.create("Outsider");
        let cov_out = outsider.call("config_preflight_workspace_destination", json!({
            "observation": outsider.inspect()["observation"],
            "source_workspace": s_out,
            "destination": dest_str,
            "include_coverage": true,
        }))?;
        assert_eq!(cov_out["coverage"]["destination_readable"], false);
        assert_eq!(cov_out["coverage"]["complete_for_local_sources"], false);
        assert_eq!(cov_out["coverage"]["destination_admitted_count"], Value::Null);
        assert_eq!(cov_out["coverage"]["destination_admitted_digest"], Value::Null);
        assert_eq!(cov_out["coverage"]["missing_in_destination_count"], Value::Null);
        assert_eq!(cov_out["coverage"]["local_signer_outstanding"], Value::Null);
    }
    Ok(())
}

#[test]
fn shared_destination_carry_and_switch_respect_coverage_and_readonly_peers() -> Result<()> {
    for keyed in [false, true] {
        let a = Fixture::with_keyed(keyed);
        let b = Fixture::with_keyed(keyed);
        let root = shared_destination(&a, &b);
        let dest_str = format!("blake3:{}", hex::encode(root.raw));

        let sa = a.create("Shared Work");
        let original_a = a.workspace(&sa);
        let added = call(&a.dispatch, "goals_add", json!({"workspace": sa, "title": "Milestone"}))?;
        let goal_id = added.trim().strip_prefix("Added goal ").context("goal receipt")?.to_owned();

        // Owner-private config_migrate_workspace still refuses a workspace whose target is shared;
        // existing private-only contract is untouched.
        let sb = b.create("Shared Work");

        // Switch preview writes zero bytes and blocks while missing_in_destination_count > 0.
        let bytes_a = std::fs::metadata(&a.config.binding.pile)?.len();
        let obs_a = a.inspect()["observation"].clone();
        let sw_preview = a.call("config_switch_workspace_destination", json!({
            "observation": obs_a,
            "source_workspace": sa,
            "destination": dest_str,
            "scope": "all_workspace_roles",
        }))?;
        assert_eq!(std::fs::metadata(&a.config.binding.pile)?.len(), bytes_a);
        assert_eq!(sw_preview["applied"], false);
        assert_eq!(sw_preview["ready_to_apply"], false);
        assert!(!sw_preview["blockers"].as_array().unwrap().is_empty());
        assert!(a.call("config_switch_workspace_destination", json!({
            "observation": obs_a,
            "source_workspace": sa,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": true,
        })).is_err());

        // Read-only peer b is blocked from carrying (preview and apply).
        let bytes_b = std::fs::metadata(&b.config.binding.pile)?.len();
        let carry_b_prev = b.call("config_carry_workspace_sources", json!({
            "observation": b.inspect()["observation"],
            "source_workspace": sb,
            "destination": dest_str,
            "scope": "all_workspace_roles",
        }))?;
        assert_eq!(std::fs::metadata(&b.config.binding.pile)?.len(), bytes_b);
        assert_eq!(carry_b_prev["ready_to_apply"], false);
        assert!(b.call("config_carry_workspace_sources", json!({
            "observation": b.inspect()["observation"],
            "source_workspace": sb,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": true,
        })).is_err());

        // Unrelated workspace aliasing destination blocks carry and switch.
        let alias = a.call("config_create_workspace", json!({
            "observation": a.inspect()["observation"],
            "label": "Alias",
            "destination": dest_str,
        }))?["workspace"].clone();
        let aliased = a.call("config_carry_workspace_sources", json!({
            "observation": a.inspect()["observation"],
            "source_workspace": sa,
            "destination": dest_str,
            "scope": "all_workspace_roles",
        }))?;
        assert_eq!(aliased["ready_to_apply"], false);
        assert!(aliased["blockers"].as_array().unwrap().iter().any(|v| v.as_str().unwrap_or("").contains("aliases")));
        a.call("config_remove_workspace", json!({
            "observation": a.inspect()["observation"],
            "workspace": alias,
        }))?;

        // Writer a previews carry (zero bytes) then applies carry without changing Config.
        let bytes_a2 = std::fs::metadata(&a.config.binding.pile)?.len();
        let obs_before_carry = a.inspect()["observation"].clone();
        let carry_prev = a.call("config_carry_workspace_sources", json!({
            "observation": obs_before_carry,
            "source_workspace": sa,
            "destination": dest_str,
            "scope": "all_workspace_roles",
        }))?;
        assert_eq!(std::fs::metadata(&a.config.binding.pile)?.len(), bytes_a2);
        assert_eq!(carry_prev["applied"], false);
        assert_eq!(carry_prev["ready_to_apply"], true);
        assert!(carry_prev["carry"]["carried_net_new"].as_u64().unwrap() >= 1);

        let carry_1 = a.call("config_carry_workspace_sources", json!({
            "observation": obs_before_carry,
            "source_workspace": sa,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": true,
        }))?;
        assert_eq!(carry_1["applied"], true);
        assert_eq!(carry_1["config_unchanged"], true);
        assert_eq!(a.inspect()["observation"], obs_before_carry);
        assert_eq!(carry_1["carry"]["missing_after"], 0);
        assert_eq!(carry_1["carry"]["outstanding_after"], 0);

        let carry_2 = a.call("config_carry_workspace_sources", json!({
            "observation": obs_before_carry,
            "source_workspace": sa,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": true,
        }))?;
        assert_eq!(carry_2["carry"]["carried_net_new"], 0);

        // Now writer a switches workspace onto destination in place (preserving anchor & label).
        let switched = a.call("config_switch_workspace_destination", json!({
            "observation": obs_before_carry,
            "source_workspace": sa,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": true,
        }))?;
        assert_eq!(switched["applied"], true);
        assert_eq!(switched["ready_to_apply"], true);
        assert_eq!(switched["destination"], dest_str);
        let succ = switched["successor_workspace"].clone();
        assert_ne!(succ, sa);
        let (succ_ws, succ_direct) = a.config.node.lock().unwrap().as_mut().unwrap().config()?
            .saved_workspace(revision(succ.as_str().unwrap())?)?.unwrap();
        assert_eq!(succ_direct, Some(root));
        assert!(succ_ws.routes.is_empty());
        assert_eq!(succ_ws.anchor, original_a.anchor);
        assert_eq!(succ_ws.label, original_a.label);
        assert!(call(&a.dispatch, "goals_show", json!({"workspace": succ, "id": goal_id}))?.contains("Milestone"));

        // Post-switch late write directly to original Goals root is caught up via
        // config_carry_workspace_sources(source_workspace, successor_workspace, destination).
        let old_goals_root = original_a.routes[&faculties::schemas::compass::DEFAULT_SCOPE_ID];
        {
            let mut guard = a.config.node.lock().unwrap();
            let node = guard.as_mut().unwrap();
            let col = triblespace::core::collection::Collection::<blobencodings::SimpleArchive>::open(
                &node.pile.snapshot()?,
                old_goals_root,
            )?;
            let note_id = genid();
            let goal_entity = Id::from_hex(&goal_id).unwrap();
            let now = faculties::clock::point_now().unwrap();
            let body = "late straggler after switch";
            let fact = entity! {
                &note_id @
                triblespace::core::metadata::tag: faculties::schemas::compass::KIND_NOTE_ID,
                faculties::schemas::compass::board::task: goal_entity,
                faculties::schemas::compass::board::note: body,
                triblespace::core::metadata::created_at: now,
            };
            node.writer.commit(&mut node.pile, col, fact)?;
            node.pile.flush()?;
        }
        let catchup = a.call("config_carry_workspace_sources", json!({
            "observation": a.inspect()["observation"],
            "source_workspace": sa,
            "successor_workspace": succ,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": true,
        }))?;
        assert_eq!(catchup["applied"], true);
        assert_eq!(catchup["config_unchanged"], true);
        assert_eq!(catchup["carry"]["carried_net_new"], 1);
        assert_eq!(catchup["carry"]["missing_after"], 0);
        assert_eq!(catchup["carry"]["outstanding_after"], 0);
        let after = call(&a.dispatch, "goals_show", json!({"workspace": succ, "id": goal_id}))?;
        assert!(after.contains("late straggler after switch"));
    }
    Ok(())
}

#[test]
fn keyed_share_workspace_supports_direct_bundle_quorum_delegation_pending_and_enroll() -> Result<()> {
    use triblespace::core::blob::Blob;
    use triblespace::core::capability::CapabilityResource;
    use triblespace::core::collection::{ACTION_READ, ACTION_WRITE, descriptor, successor};
    use triblespace::core::repo::{
        BlobStoreGet, BlobStorePut, KeyedProofRead, KeyedProofStore, SnapshotSource, StorageFlush,
        transfer,
    };
    use triblespace::core::signing::SigningPublicKey;

    let a = Fixture::with_keyed(true);
    let b = Fixture::with_keyed(true);
    let c = Fixture::with_keyed(true);

    let pk_a: Blob<SigningPublicKey> = {
        let g = a.config.node.lock().unwrap();
        g.as_ref().unwrap().writer.keyed().unwrap().public_key().clone()
    };
    let pk_b: Blob<SigningPublicKey> = {
        let g = b.config.node.lock().unwrap();
        g.as_ref().unwrap().writer.keyed().unwrap().public_key().clone()
    };
    let pk_c: Blob<SigningPublicKey> = {
        let g = c.config.node.lock().unwrap();
        g.as_ref().unwrap().writer.keyed().unwrap().public_key().clone()
    };
    let id_b = hex::encode(pk_b.get_handle().raw);
    let id_c = hex::encode(pk_c.get_handle().raw);

    // 1. Create both a direct (role-less) workspace and a multi-role bundle workspace on switched node A.
    let direct_ws = a.call("config_create_workspace", json!({
        "observation": a.inspect()["observation"],
        "label": "Keyed Direct",
        "destination": "new",
    }))?["workspace"].as_str().unwrap().to_owned();
    let direct_dest_str = a.inspect()["workspaces"].as_array().unwrap().iter()
        .find(|w| w["workspace"] == direct_ws).unwrap()["destination"].as_str().unwrap().to_owned();
    let direct_dest = parse_handle(&direct_dest_str)?;

    let bundle_ws = a.call("config_create_workspace", json!({
        "observation": a.inspect()["observation"],
        "label": "Keyed Bundle",
    }))?["workspace"].as_str().unwrap().to_owned();
    let bundle_anchor: Id = {
        let mut g = a.config.node.lock().unwrap();
        let n = g.as_mut().unwrap();
        let v = n.config()?;
        v.saved_workspace(Id::from_hex(&bundle_ws).unwrap())?.unwrap().0.anchor
    };
    let bundle_roots: Vec<CollectionHandle> = {
        let mut g = a.config.node.lock().unwrap();
        let n = g.as_mut().unwrap();
        let v = n.config()?;
        v.saved_workspace(Id::from_hex(&bundle_ws).unwrap())?.unwrap().0.routes.values().copied().collect()
    };

    // Refuses when recipient's ML-DSA-44 key blob is not yet resident, writing zero proofs.
    let err_missing = a.call("config_share_workspace", json!({
        "observation": a.inspect()["observation"],
        "workspace": direct_ws,
        "recipient": id_b,
        "access": "read_only",
    })).unwrap_err().to_string();
    assert!(err_missing.contains("not resident"), "{err_missing}");
    {
        let mut g = a.config.node.lock().unwrap();
        let snap = g.as_mut().unwrap().pile.snapshot()?;
        assert!(snap.keyed_proofs(CapabilityResource::from(direct_dest))?.is_empty());
    }

    // Deliver B and C public key blobs to A, and A/B/C keys across peers as peer sync would.
    for (node, pks) in [(&a, &[&pk_b, &pk_c][..]), (&b, &[&pk_a, &pk_c][..]), (&c, &[&pk_a, &pk_b][..])] {
        let mut g = node.config.node.lock().unwrap();
        let n = g.as_mut().unwrap();
        for pk in pks {
            n.pile.put::<SigningPublicKey, _>((*pk).clone())?;
        }
        n.pile.flush()?;
    }

    // 2. Direct workspace share (read_write, delegate=false) + idempotent repeat mints zero extra proofs.
    let shared_direct = a.call("config_share_workspace", json!({
        "observation": a.inspect()["observation"],
        "workspace": direct_ws,
        "recipient": id_b,
        "access": "read_write",
        "delegate": false,
    }))?;
    assert_eq!(shared_direct["status"], "admitted");
    assert_eq!(shared_direct["collections"].as_array().unwrap().len(), 1);
    assert_eq!(shared_direct["collections"][0]["read"]["admitted"], true);
    assert_eq!(shared_direct["collections"][0]["write"]["admitted"], true);
    let direct_proofs_first = {
        let mut g = a.config.node.lock().unwrap();
        g.as_mut().unwrap().pile.snapshot()?.keyed_proofs(CapabilityResource::from(direct_dest))?.len()
    };
    assert_eq!(direct_proofs_first, 2);

    let shared_direct_repeat = a.call("config_share_workspace", json!({
        "observation": a.inspect()["observation"],
        "workspace": direct_ws,
        "recipient": id_b,
        "access": "read_write",
        "delegate": false,
    }))?;
    assert_eq!(shared_direct_repeat["status"], "admitted");
    let direct_proofs_repeat = {
        let mut g = a.config.node.lock().unwrap();
        g.as_mut().unwrap().pile.snapshot()?.keyed_proofs(CapabilityResource::from(direct_dest))?.len()
    };
    assert_eq!(direct_proofs_repeat, direct_proofs_first, "idempotent repeat must not mint duplicate hedged proofs");

    // 3. Bundle workspace share (read_write, delegate=true) so B can both enroll and delegate onward to C.
    let shared_bundle = a.call("config_share_workspace", json!({
        "observation": a.inspect()["observation"],
        "workspace": bundle_ws,
        "recipient": id_b,
        "access": "read_write",
        "delegate": true,
    }))?;
    assert_eq!(shared_bundle["status"], "admitted");

    // Helper: copy all keyed proofs + referenced blobs + descriptors for given roots from src to dst.
    let sync_roots = |src: &Fixture, dst: &Fixture, roots: &[CollectionHandle]| -> Result<()> {
        let mut gs = src.config.node.lock().unwrap();
        let snap = gs.as_mut().unwrap().pile.snapshot()?;
        let mut gd = dst.config.node.lock().unwrap();
        let dn = gd.as_mut().unwrap();
        let mut blobs = BTreeSet::new();
        let mut proofs = Vec::new();
        for &r in roots {
            blobs.insert(r.transmute());
            if let Ok(facts) = snap.get::<TribleSet, blobencodings::SimpleArchive>(r) {
                if let Ok(Some(name)) = descriptor::name(&facts) {
                    blobs.insert(name.transmute());
                }
                for kb in successor::ml_dsa_44_bindings(&facts) {
                    blobs.insert(kb.definition.transmute());
                    if let Some(ks) = kb.roots {
                        for k in ks {
                            blobs.insert(k.transmute());
                        }
                    }
                }
            }
            for p in snap.keyed_proofs(CapabilityResource::from(r))? {
                for dep in p.blob_references() {
                    blobs.insert(dep);
                }
                proofs.push(p);
            }
        }
        for copied in transfer(&snap, &mut dn.pile, blobs) {
            copied?;
        }
        for p in &proofs {
            dn.pile.insert_keyed_proof(p)?;
        }
        dn.pile.flush()?;
        Ok(())
    };

    let mut all_roots = bundle_roots.clone();
    all_roots.push(direct_dest);
    sync_roots(&a, &b, &all_roots)?;

    // 4. B sees both the anchored role-less direct root (shares, role=null, enrollable=false)
    // AND the role-carrying bundle (shares, enrollable=true).
    let pending_b = b.call("config_list_pending_shares", json!({}))?;
    let direct_share = pending_b["shares"].as_array().unwrap().iter()
        .find(|s| s["collections"].as_array().unwrap().iter().any(|r| r["root"] == direct_dest_str))
        .expect("direct share listed under its anchor");
    assert_eq!(direct_share["admitted_access"], "read_write");
    assert_eq!(direct_share["enrollable"], false);
    let direct_row = direct_share["collections"].as_array().unwrap().iter()
        .find(|r| r["root"] == direct_dest_str).unwrap();
    assert!(direct_row["role"].is_null());
    assert_eq!(direct_row["admitted"]["read"], true);
    assert_eq!(direct_row["admitted"]["write"], true);

    let anchor_hex = format!("{bundle_anchor:X}");
    let share_b = pending_b["shares"].as_array().unwrap().iter()
        .find(|s| s["anchor"] == anchor_hex).expect("bundle share listed");
    assert_eq!(share_b["admitted_access"], "read_write");
    assert_eq!(share_b["claimed_delegate"], true);
    assert_eq!(share_b["enrollable"], true);
    let enroll_roots: Vec<Value> = share_b["collections"].as_array().unwrap().iter()
        .map(|c| c["root"].clone()).collect();

    // B enrolls the keyed bundle share cleanly.
    let enrolled = b.call("config_enroll_pending_share", json!({
        "observation": b.inspect()["observation"],
        "anchor": anchor_hex,
        "roots": enroll_roots,
        "label": "Enrolled Keyed Bundle",
    }))?;
    let b_bundle_ws = enrolled["workspace"]["workspace"].as_str().unwrap().to_owned();
    assert_eq!(enrolled["access"], "read_write");
    assert_eq!(enrolled["delegate"], true);

    // Activate direct destination on B so we can verify delegate=false blocks B -> C sharing!
    let b_direct_ws = b.call("config_create_workspace", json!({
        "observation": b.inspect()["observation"],
        "label": "B Direct",
        "destination": direct_dest_str,
    }))?["workspace"].as_str().unwrap().to_owned();
    let err_no_delegate = b.call("config_share_workspace", json!({
        "observation": b.inspect()["observation"],
        "workspace": b_direct_ws,
        "recipient": id_c,
        "access": "read_only",
    })).unwrap_err().to_string();
    assert!(err_no_delegate.contains("cannot contribute"), "{err_no_delegate}");

    // 5. B delegates the bundle workspace (which had delegate=true) onward to C, idempotently!
    let delegated = b.call("config_share_workspace", json!({
        "observation": b.inspect()["observation"],
        "workspace": b_bundle_ws,
        "recipient": id_c,
        "access": "read_write",
        "delegate": false,
    }))?;
    assert_eq!(delegated["status"], "admitted");
    let first_bundle_root = bundle_roots[0];
    let proofs_after_del1 = {
        let mut g = b.config.node.lock().unwrap();
        g.as_mut().unwrap().pile.snapshot()?.keyed_proofs(CapabilityResource::from(first_bundle_root))?.len()
    };
    let delegated_repeat = b.call("config_share_workspace", json!({
        "observation": b.inspect()["observation"],
        "workspace": b_bundle_ws,
        "recipient": id_c,
        "access": "read_write",
        "delegate": false,
    }))?;
    assert_eq!(delegated_repeat["status"], "admitted");
    let proofs_after_del2 = {
        let mut g = b.config.node.lock().unwrap();
        g.as_mut().unwrap().pile.snapshot()?.keyed_proofs(CapabilityResource::from(first_bundle_root))?.len()
    };
    assert_eq!(proofs_after_del2, proofs_after_del1, "delegated repeat must be idempotent");

    sync_roots(&b, &c, &bundle_roots)?;
    let pending_c = c.call("config_list_pending_shares", json!({}))?;
    let share_c = pending_c["shares"].as_array().unwrap().iter()
        .find(|s| s["anchor"] == anchor_hex).expect("delegated bundle share listed on C");
    assert_eq!(share_c["admitted_access"], "read_write");
    assert_eq!(share_c["claimed_delegate"], false);
    assert_eq!(share_c["enrollable"], true);

    // 6. 1-of-2 READ + 2-of-2 WRITE ML-DSA-44 quorum collection:
    // A alone -> read admitted (1/1), write pending (1/2) => status "pending";
    // A + B -> write admitted (2/2) => status "admitted"!
    let read_cap = entity! { triblespace::core::capability::capability_action: ACTION_READ };
    let write_cap = entity! { triblespace::core::capability::capability_action: ACTION_WRITE };
    let quorum_policy = successor::quorum_binding(read_cap, [pk_a.clone(), pk_b.clone()], 1)?
        + successor::quorum_binding(write_cap, [pk_a.clone(), pk_b.clone()], 2)?;
    let quorum_desc = descriptor::named_with_policies::<blobencodings::SimpleArchive>(
        "Two Of Two Keyed",
        quorum_policy,
    );
    let quorum_root = {
        use triblespace::core::collection::CollectionStoreExt;
        let mut ga = a.config.node.lock().unwrap();
        let col = ga.as_mut().unwrap().pile.register_collection::<blobencodings::SimpleArchive>(quorum_desc.clone())?;
        ga.as_mut().unwrap().pile.flush()?;
        let mut gb = b.config.node.lock().unwrap();
        gb.as_mut().unwrap().pile.register_collection::<blobencodings::SimpleArchive>(quorum_desc)?;
        gb.as_mut().unwrap().pile.flush()?;
        col.handle()
    };
    let quorum_root_str = format!("blake3:{}", hex::encode(quorum_root.raw));
    let ws_qa = a.call("config_create_workspace", json!({
        "observation": a.inspect()["observation"],
        "label": "Quorum A",
        "destination": quorum_root_str,
    }))?["workspace"].as_str().unwrap().to_owned();
    let ws_qb = b.call("config_create_workspace", json!({
        "observation": b.inspect()["observation"],
        "label": "Quorum B",
        "destination": quorum_root_str,
    }))?["workspace"].as_str().unwrap().to_owned();

    let share_q1 = a.call("config_share_workspace", json!({
        "observation": a.inspect()["observation"],
        "workspace": ws_qa,
        "recipient": id_c,
        "access": "read_write",
    }))?;
    assert_eq!(share_q1["status"], "pending");
    assert_eq!(share_q1["collections"][0]["read"]["admitted"], true);
    assert_eq!(share_q1["collections"][0]["write"]["admitted"], false);
    assert_eq!(share_q1["collections"][0]["write"]["alternatives"][0]["have"], 1);
    assert_eq!(share_q1["collections"][0]["write"]["alternatives"][0]["threshold"], 2);

    // Before B contributes, C sees read=true, write=false in ungrouped pending shares!
    sync_roots(&a, &c, &[quorum_root])?;
    let pending_c_q1 = c.call("config_list_pending_shares", json!({}))?;
    let q_row1 = pending_c_q1["ungrouped"].as_array().unwrap().iter()
        .find(|r| r["root"] == quorum_root_str)
        .expect("unanchored quorum share listed in ungrouped after A");
    assert_eq!(q_row1["admitted"]["read"], true);
    assert_eq!(q_row1["admitted"]["write"], false);

    sync_roots(&a, &b, &[quorum_root])?;
    let share_q2 = b.call("config_share_workspace", json!({
        "observation": b.inspect()["observation"],
        "workspace": ws_qb,
        "recipient": id_c,
        "access": "read_write",
    }))?;
    assert_eq!(share_q2["status"], "admitted");
    assert_eq!(share_q2["collections"][0]["read"]["admitted"], true);
    assert_eq!(share_q2["collections"][0]["write"]["admitted"], true);
    assert_eq!(share_q2["collections"][0]["write"]["alternatives"][0]["have"], 2);
    assert_eq!(share_q2["collections"][0]["write"]["alternatives"][0]["threshold"], 2);

    // After B contributes, C sees admitted read=true, write=true in ungrouped!
    sync_roots(&b, &c, &[quorum_root])?;
    let pending_c_q2 = c.call("config_list_pending_shares", json!({}))?;
    let q_row2 = pending_c_q2["ungrouped"].as_array().unwrap().iter()
        .find(|r| r["root"] == quorum_root_str)
        .expect("unanchored quorum share listed in ungrouped after B");
    assert_eq!(q_row2["admitted"]["read"], true);
    assert_eq!(q_row2["admitted"]["write"], true);

    Ok(())
}


#[test]
fn config_create_workspace_supports_multi_root_quorum_keyed_and_legacy() -> Result<()> {
    use triblespace::core::blob::Blob;
    use triblespace::core::collection::{descriptor, successor};
    use triblespace::core::repo::{BlobStoreGet, BlobStorePut, SnapshotSource, StorageFlush, transfer};
    use triblespace::core::signing::SigningPublicKey;

    let a = Fixture::with_keyed(true);
    let b = Fixture::with_keyed(true);
    let c = Fixture::with_keyed(true);

    let pk_a: Blob<SigningPublicKey> = {
        let g = a.config.node.lock().unwrap();
        g.as_ref().unwrap().writer.keyed().unwrap().public_key().clone()
    };
    let pk_b: Blob<SigningPublicKey> = {
        let g = b.config.node.lock().unwrap();
        g.as_ref().unwrap().writer.keyed().unwrap().public_key().clone()
    };
    let pk_c: Blob<SigningPublicKey> = {
        let g = c.config.node.lock().unwrap();
        g.as_ref().unwrap().writer.keyed().unwrap().public_key().clone()
    };
    let id_a = hex::encode(pk_a.get_handle().raw);
    let id_b = hex::encode(pk_b.get_handle().raw);
    let id_c = hex::encode(pk_c.get_handle().raw);

    let obs_before = a.inspect()["observation"].clone();
    // Missing resident key blob for B must refuse without changing Config.
    let err_missing = a
        .call(
            "config_create_workspace",
            json!({
                "observation": obs_before,
                "label": "Quorum Missing Key",
                "destination": "new",
                "quorum": {"roots": [id_a, id_b, id_c], "threshold": 1},
            }),
        )
        .unwrap_err()
        .to_string();
    assert!(err_missing.contains("not resident"), "{err_missing}");
    assert_eq!(a.inspect()["observation"], obs_before);

    // Deliver B and C public key blobs to A, and A/C to B.
    for (node, pks) in [(&a, &[&pk_b, &pk_c][..]), (&b, &[&pk_a, &pk_c][..])] {
        let mut g = node.config.node.lock().unwrap();
        let n = g.as_mut().unwrap();
        for pk in pks {
            n.pile.put::<SigningPublicKey, _>((*pk).clone())?;
        }
        n.pile.flush()?;
    }

    // Negative controls: bare bundle, duplicate root, omitting self, invalid threshold.
    for bad in [
        json!({"observation": obs_before, "label": "Bare", "quorum": {"roots": [id_a, id_b], "threshold": 1}}),
        json!({"observation": obs_before, "label": "Dup", "destination": "new", "quorum": {"roots": [id_a, id_a], "threshold": 1}}),
        json!({"observation": obs_before, "label": "NoSelf", "destination": "new", "quorum": {"roots": [id_b, id_c], "threshold": 1}}),
        json!({"observation": obs_before, "label": "ZeroThresh", "destination": "new", "quorum": {"roots": [id_a, id_b], "threshold": 0}}),
        json!({"observation": obs_before, "label": "HighThresh", "destination": "new", "quorum": {"roots": [id_a, id_b], "threshold": 3}}),
    ] {
        assert!(a.call("config_create_workspace", bad).is_err());
    }
    assert_eq!(a.inspect()["observation"], obs_before);

    // 1. Keyed 1-of-3 quorum direct destination (D_private shape).
    let ws_id = a.call(
        "config_create_workspace",
        json!({
            "observation": a.inspect()["observation"],
            "label": "Colony Private Quorum",
            "destination": "new",
            "quorum": {"roots": [id_a, id_b, id_c], "threshold": 1},
        }),
    )?["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let dest_str = a.inspect()["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"] == ws_id)
        .unwrap()["destination"]
        .as_str()
        .unwrap()
        .to_owned();
    let dest = parse_handle(&dest_str)?;

    // Passing quorum against an existing handle must be refused.
    assert!(
        a.call(
            "config_create_workspace",
            json!({
                "observation": a.inspect()["observation"],
                "label": "Existing With Quorum",
                "destination": dest_str,
                "quorum": {"roots": [id_a, id_b], "threshold": 1},
            }),
        )
        .is_err()
    );

    let aud = a.call("config_collection_audience", json!({"roots": [dest_str]}))?;
    let col = &aud["collections"][&dest_str];
    assert_eq!(col["status"], "ok");
    assert_eq!(col["kind"], "keyed");
    assert_eq!(col["proof_count"], 0);
    assert_eq!(col["observed_subject_count"], 3);
    for peer in [&id_a, &id_b, &id_c] {
        let subj = &col["observed_subjects"][peer];
        assert_eq!(subj["observed_as"]["policy_root"], true, "peer {peer}");
        assert_eq!(subj["invocation"]["read"]["outcome"], "met", "peer {peer}");
        assert_eq!(subj["invocation"]["keyed_write"]["outcome"], "met", "peer {peer}");
        assert_eq!(subj["delegation"]["read"]["outcome"], "met", "peer {peer}");
        assert_eq!(subj["delegation"]["write"]["outcome"], "met", "peer {peer}");
    }

    // Replicate only the descriptor + its referenced blobs to B (ZERO proofs) and verify B self-admits!
    {
        let mut ga = a.config.node.lock().unwrap();
        let snap = ga.as_mut().unwrap().pile.snapshot()?;
        let mut blobs = BTreeSet::from([dest.transmute()]);
        let facts: TribleSet = snap.get(dest)?;
        if let Ok(Some(name)) = descriptor::name(&facts) {
            blobs.insert(name.transmute());
        }
        for kb in successor::ml_dsa_44_bindings(&facts) {
            blobs.insert(kb.definition.transmute());
            if let Some(ks) = kb.roots {
                for k in ks {
                    blobs.insert(k.transmute());
                }
            }
        }
        let mut gb = b.config.node.lock().unwrap();
        let bn = gb.as_mut().unwrap();
        for copied in transfer(&snap, &mut bn.pile, blobs) {
            copied?;
        }
        bn.pile.flush()?;
    }
    let ws_b = b.call(
        "config_create_workspace",
        json!({
            "observation": b.inspect()["observation"],
            "label": "Colony Private on B",
            "destination": dest_str,
        }),
    )?["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!ws_b.is_empty());

    // 2. Keyed 2-of-2 quorum restricted project (collection: "new").
    let proj_ws = a.call(
        "config_create_workspace",
        json!({
            "observation": a.inspect()["observation"],
            "label": "Quorum Project 2of2",
            "collection": "new",
            "quorum": {"roots": [id_a, id_b], "threshold": 2},
        }),
    )?["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let proj_root = a.inspect()["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"] == proj_ws)
        .unwrap()["roles"][0]["root"]
        .as_str()
        .unwrap()
        .to_owned();
    // Under a 2-of-2 quorum, A alone is not yet READ-admitted (1 < 2), so
    // config_collection_audience rightly gates private descriptor fields, while
    // the descriptor itself carries threshold=2 over {A, B} for READ and WRITE.
    let proj_aud = a.call("config_collection_audience", json!({"roots": [proj_root]}))?;
    assert_eq!(proj_aud["collections"][&proj_root]["status"], "read_denied");
    {
        let proj_handle = parse_handle(&proj_root)?;
        let mut g = a.config.node.lock().unwrap();
        let snap = g.as_mut().unwrap().pile.snapshot()?;
        let facts: TribleSet = snap.get(proj_handle)?;
        let bindings = successor::ml_dsa_44_bindings(&facts);
        assert_eq!(bindings.len(), 2);
        for kb in bindings {
            assert_eq!(kb.threshold, 2);
            let roots: BTreeSet<[u8; 32]> = kb.roots.unwrap().into_iter().map(|h| h.raw).collect();
            assert_eq!(roots, BTreeSet::from([pk_a.get_handle().raw, pk_b.get_handle().raw]));
        }
    }

    // 3. Legacy Ed25519 1-of-3 quorum direct destination.
    let leg = Fixture::new();
    let leg_a = leg.inspect()["node_id"].as_str().unwrap().to_owned();
    let leg_b = hex::encode(ed25519_dalek::SigningKey::from_bytes(&[71; 32]).verifying_key().to_bytes());
    let leg_c = hex::encode(ed25519_dalek::SigningKey::from_bytes(&[72; 32]).verifying_key().to_bytes());
    let leg_ws = leg.call(
        "config_create_workspace",
        json!({
            "observation": leg.inspect()["observation"],
            "label": "Legacy 1of3",
            "destination": "new",
            "quorum": {"roots": [leg_a, leg_b, leg_c], "threshold": 1},
        }),
    )?["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let leg_dest = leg.inspect()["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"] == leg_ws)
        .unwrap()["destination"]
        .as_str()
        .unwrap()
        .to_owned();
    let leg_aud = leg.call("config_collection_audience", json!({"roots": [leg_dest]}))?;
    let leg_col = &leg_aud["collections"][&leg_dest];
    assert_eq!(leg_col["status"], "ok");
    assert_eq!(leg_col["kind"], "legacy");
    assert_eq!(leg_col["observed_subject_count"], 3);
    for peer in [&leg_a, &leg_b, &leg_c] {
        let subj = &leg_col["observed_subjects"][peer];
        assert_eq!(subj["observed_as"]["policy_root"], true, "legacy peer {peer}");
        assert_eq!(subj["invocation"]["read"]["outcome"], "met", "legacy peer {peer}");
        assert_eq!(subj["invocation"]["write"]["outcome"], "met", "legacy peer {peer}");
    }
    Ok(())
}

#[test]
fn direct_migration_allows_health_reporting_at_destination_while_blocking_source_overlap() -> Result<()> {
    let a = Fixture::with_keyed(true);
    let b = Fixture::with_keyed(true);
    let pk_a = {
        let g = a.config.node.lock().unwrap();
        g.as_ref().unwrap().writer.keyed().unwrap().public_key().clone()
    };
    let pk_b = {
        let g = b.config.node.lock().unwrap();
        g.as_ref().unwrap().writer.keyed().unwrap().public_key().clone()
    };
    {
        let mut g = a.config.node.lock().unwrap();
        let n = g.as_mut().unwrap();
        n.pile.put::<triblespace::core::signing::SigningPublicKey, _>(pk_b.clone())?;
        n.pile.flush()?;
    }
    let id_a = hex::encode(pk_a.get_handle().raw);
    let id_b = hex::encode(pk_b.get_handle().raw);

    // Create a multi-role workspace (private shape) and seed a Goal.
    let old_ws = a.call(
        "config_create_workspace",
        json!({
            "observation": a.inspect()["observation"],
            "label": "private",
        }),
    )?["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let old_health_str = a.inspect()["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"] == old_ws)
        .unwrap()["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "swarm-health")
        .unwrap()["root"]
        .as_str()
        .unwrap()
        .to_owned();
    let old_compass_str = a.inspect()["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"] == old_ws)
        .unwrap()["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "compass")
        .unwrap()["root"]
        .as_str()
        .unwrap()
        .to_owned();
    let old_compass = parse_handle(&old_compass_str)?;
    call(
        &a.dispatch,
        "goals_add",
        json!({"workspace": old_ws, "title": "before switch"}),
    )?;

    // Mint a 1-of-2 quorum destination and withdraw the staging alias.
    let stage_ws = a.call(
        "config_create_workspace",
        json!({
            "observation": a.inspect()["observation"],
            "label": "private-dest-stage",
            "destination": "new",
            "quorum": {"roots": [id_a, id_b], "threshold": 1},
        }),
    )?["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let dest_str = a.inspect()["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"] == stage_ws)
        .unwrap()["destination"]
        .as_str()
        .unwrap()
        .to_owned();
    a.call(
        "config_remove_workspace",
        json!({"observation": a.inspect()["observation"], "workspace": stage_ws}),
    )?;

    // Point health_reporting at old_swarm_health -> carry & switch MUST block!
    a.call(
        "config_set_health_reporting",
        json!({"observation": a.inspect()["observation"], "root": old_health_str}),
    )?;
    let blocked_carry = a.call(
        "config_carry_workspace_sources",
        json!({
            "observation": a.inspect()["observation"],
            "source_workspace": old_ws,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": false,
        }),
    )?;
    assert_eq!(blocked_carry["ready_to_apply"], false);
    assert!(
        blocked_carry["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b.as_str().unwrap_or("").contains("reporting overlap")),
        "{blocked_carry}"
    );

    // Move health_reporting straight onto dest and publish a live health report there!
    a.call(
        "config_set_health_reporting",
        json!({"observation": a.inspect()["observation"], "root": dest_str}),
    )?;
    {
        let mut reporter = crate::swarm_health::Reporter::default();
        let mut g = a.config.node.lock().unwrap();
        reporter.publish(g.as_mut().unwrap(), None)?;
    }

    // Carry + switch MUST succeed while health_reporting stays live on dest!
    let carried = a.call(
        "config_carry_workspace_sources",
        json!({
            "observation": a.inspect()["observation"],
            "source_workspace": old_ws,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": true,
        }),
    )?;
    assert_eq!(carried["applied"], true);
    assert_eq!(carried["blockers"], json!([]));

    let switched = a.call(
        "config_switch_workspace_destination",
        json!({
            "observation": a.inspect()["observation"],
            "source_workspace": old_ws,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": true,
        }),
    )?;
    assert_eq!(switched["applied"], true);
    assert_eq!(switched["blockers"], json!([]));
    let new_ws = switched["successor_workspace"].as_str().unwrap().to_owned();
    assert_eq!(a.inspect()["health_reporting"]["root"], dest_str);

    // Late write to old compass root -> post-switch catch-up MUST succeed while health_reporting == dest!
    {
        let mut g = a.config.node.lock().unwrap();
        let n = g.as_mut().unwrap();
        let col = Collection::<blobencodings::SimpleArchive>::open(&n.pile.snapshot()?, old_compass)?;
        let late = entity! {
            metadata::name: "late post-switch record",
        };
        n.writer.commit(&mut n.pile, col, late)?;
    }
    let catchup = a.call(
        "config_carry_workspace_sources",
        json!({
            "observation": a.inspect()["observation"],
            "source_workspace": old_ws,
            "successor_workspace": new_ws,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": true,
        }),
    )?;
    assert_eq!(catchup["applied"], true);
    assert_eq!(catchup["blockers"], json!([]));
    assert!(catchup["carry"]["carried_net_new"].as_u64().unwrap() >= 1);

    // Negative control: sync_telemetry set to dest MUST still block!
    a.call(
        "config_set_sync_telemetry",
        json!({
            "observation": a.inspect()["observation"],
            "destination": {"root": dest_str, "worker": "test-sync"},
        }),
    )?;
    let blocked_tel = a.call(
        "config_carry_workspace_sources",
        json!({
            "observation": a.inspect()["observation"],
            "source_workspace": old_ws,
            "successor_workspace": new_ws,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": false,
        }),
    )?;
    assert_eq!(blocked_tel["ready_to_apply"], false);
    assert!(
        blocked_tel["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b.as_str().unwrap_or("").contains("reporting overlap")),
        "{blocked_tel}"
    );

    // Negative control: restricted project consolidation targeting dest MUST still refuse!
    a.call(
        "config_set_sync_telemetry",
        json!({"observation": a.inspect()["observation"], "destination": null}),
    )?;
    let other_ws = a.call(
        "config_create_workspace",
        json!({"observation": a.inspect()["observation"], "label": "other-project"}),
    )?["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        a.call(
            "config_consolidate_workspace",
            json!({
                "observation": a.inspect()["observation"],
                "workspace": other_ws,
                "target": dest_str,
                "apply": false,
            }),
        )
        .is_err()
    );
    Ok(())
}


#[test]
fn host_models_collection_overrides_runtime_without_polluting_saved_or_carried_workspaces() -> Result<()> {
    let f = Fixture::with_keyed(true);

    // Mint a standalone host models collection (a741de5e shape) and seed one record into it.
    let models_stage = f.call(
        "config_create_workspace",
        json!({
            "observation": f.inspect()["observation"],
            "label": "models-stage",
            "destination": "new",
        }),
    )?["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let models_root_str = f.inspect()["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"] == models_stage)
        .unwrap()["destination"]
        .as_str()
        .unwrap()
        .to_owned();
    let models_root = parse_handle(&models_root_str)?;
    f.call(
        "config_remove_workspace",
        json!({"observation": f.inspect()["observation"], "workspace": models_stage}),
    )?;
    {
        let mut g = f.config.node.lock().unwrap();
        let n = g.as_mut().unwrap();
        let col = Collection::<blobencodings::SimpleArchive>::open(&n.pile.snapshot()?, models_root)?;
        n.writer.commit(&mut n.pile, col, entity! { metadata::name: "spark-only-weight-blob" })?;
    }

    // Create a multi-role workspace (private shape) and unroute its `models` role.
    let priv_ws = f.call(
        "config_create_workspace",
        json!({"observation": f.inspect()["observation"], "label": "private"}),
    )?["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let kept_routes: Vec<Value> = f.inspect()["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"] == priv_ws)
        .unwrap()["roles"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["role"] != "models")
        .map(|r| json!({"role": r["role"], "root": r["root"]}))
        .collect();
    let priv_unrouted = f.call(
        "config_edit_workspace",
        json!({
            "observation": f.inspect()["observation"],
            "workspace": priv_ws,
            "routes": kept_routes,
        }),
    )?["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    call(
        &f.dispatch,
        "goals_add",
        json!({"workspace": priv_unrouted, "title": "private goal without models"}),
    )?;

    // Also mint a direct single-collection destination (D_private shape).
    let dpriv_stage = f.call(
        "config_create_workspace",
        json!({
            "observation": f.inspect()["observation"],
            "label": "d-private-stage",
            "destination": "new",
        }),
    )?["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let dpriv_str = f.inspect()["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"] == dpriv_stage)
        .unwrap()["destination"]
        .as_str()
        .unwrap()
        .to_owned();
    let dpriv = parse_handle(&dpriv_str)?;
    f.call(
        "config_remove_workspace",
        json!({"observation": f.inspect()["observation"], "workspace": dpriv_stage}),
    )?;

    // Enable the host-local --models-collection override in memory.
    {
        let mut g = f.config.node.lock().unwrap();
        g.as_mut().unwrap().set_host_models_collection(Some(models_root));
    }

    // 1. Neither saved_workspace nor runtime_workspace mutates Workspace.routes;
    // instead Storage::with_host_models_collection resolves models while keeping
    // Storage::validate_workspace_in + Goals + discord::live::prepare green!
    let make_host_storage = |node: &crate::node_store::NodeStore| -> Result<faculties::storage::Storage> {
        let base = faculties::storage::Storage::shared_local_from_pile(
            f.config.binding.pile.clone(),
            Some(f.config.binding.storage_key()?),
            node.pile.clone(),
            node.writer.host(),
        );
        Ok(match node.host_models_collection() {
            Some(m) => base.with_host_models_collection(m),
            None => base,
        })
    };
    {
        let mut g = f.config.node.lock().unwrap();
        let n = g.as_mut().unwrap();
        let view = n.config()?;
        let priv_id = Id::from_hex(&priv_unrouted).unwrap();
        let (saved, dest) = view.saved_workspace(priv_id)?.unwrap();
        assert!(dest.is_none());
        assert!(!saved.routes.contains_key(&faculties::schemas::models::COLLECTION_SCOPE_ID));
        let runtime = view.runtime_workspace(priv_id)?.unwrap();
        assert!(
            !runtime.routes.contains_key(&faculties::schemas::models::COLLECTION_SCOPE_ID),
            "runtime_workspace must NOT inject host models_collection into Workspace.routes"
        );
        let selected = view.select_workspace("private")?;
        assert!(!selected.routes.contains_key(&faculties::schemas::models::COLLECTION_SCOPE_ID));

        let pinned = make_host_storage(n)?.with_workspace(selected, n.writer.id());
        let snap = n.pile.snapshot()?;
        pinned.validate_workspace_in(&snap)?;
        assert_eq!(pinned.models_collection(), Some(models_root));
        assert_eq!(
            pinned.collection_handle(faculties::schemas::models::COLLECTION_SCOPE_ID)?,
            Some(models_root)
        );
        let _goals = faculties::goals::Goals::with_storage(pinned.clone()).list(Default::default())?;
        let live_state = f._dir.path().join("discord-live-33");
        let live = faculties::discord::live::prepare(
            Some(pinned.clone()),
            Some("synthetic-token".to_owned()),
            faculties::discord::live::LiveOptions {
                state_dir: Some(live_state),
                intake_channels: vec![std::num::NonZeroU64::new(100000000000000001).unwrap()],
                ..Default::default()
            },
        )?;
        assert!(live.intake.is_some());
        pinned.close()?;
    }
    let inspect_roles = f.inspect()["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"] == priv_unrouted)
        .unwrap()["roles"]
        .as_array()
        .unwrap()
        .clone();
    assert!(!inspect_roles.iter().any(|r| r["role"] == "models"));

    // 2. Carry & switch onto D_private MUST carry ZERO commits from models_root!
    let carried = f.call(
        "config_carry_workspace_sources",
        json!({
            "observation": f.inspect()["observation"],
            "source_workspace": priv_unrouted,
            "destination": dpriv_str,
            "scope": "all_workspace_roles",
            "apply": true,
        }),
    )?;
    assert_eq!(carried["applied"], true);
    assert_eq!(carried["blockers"], json!([]));

    let switched = f.call(
        "config_switch_workspace_destination",
        json!({
            "observation": f.inspect()["observation"],
            "source_workspace": priv_unrouted,
            "destination": dpriv_str,
            "scope": "all_workspace_roles",
            "apply": true,
        }),
    )?;
    assert_eq!(switched["applied"], true);
    let new_priv = switched["successor_workspace"].as_str().unwrap().to_owned();

    // Verify D_private contains ZERO facts from models_root, while runtime_workspace
    // on the direct D_private workspace STILL resolves models -> models_root and
    // every other role (e.g. compass) -> dpriv!
    {
        let mut g = f.config.node.lock().unwrap();
        let n = g.as_mut().unwrap();
        let snap = n.pile.snapshot()?;
        let dpriv_col = Collection::<blobencodings::SimpleArchive>::open(&snap, dpriv)?;
        let facts: TribleSet = snap.collection_acquiring(dpriv_col)?.view()?;
        let leaked = find!(v: Inline<inlineencodings::Handle<blobencodings::UTF8String>>, pattern!(&facts, [{ _?e @ metadata::name: ?v }]))
            .filter_map(|h| snap.get::<View<str>, blobencodings::UTF8String>(h).ok())
            .any(|s| s.as_ref() == "spark-only-weight-blob");
        assert!(!leaked, "host models_collection must NEVER be carried into D_private!");

        let view = n.config()?;
        let new_id = Id::from_hex(&new_priv).unwrap();
        let (saved, dest) = view.saved_workspace(new_id)?.unwrap();
        assert_eq!(dest, Some(dpriv));
        assert!(saved.routes.is_empty());
        let runtime = view.runtime_workspace(new_id)?.unwrap();
        assert_eq!(
            runtime.routes.get(&faculties::schemas::models::COLLECTION_SCOPE_ID),
            Some(&dpriv),
            "direct D_private Workspace.routes stays uniform so matches_revision succeeds"
        );
        assert_eq!(
            runtime.routes.get(&faculties::schemas::compass::DEFAULT_SCOPE_ID),
            Some(&dpriv)
        );

        let pinned = make_host_storage(n)?.with_workspace(runtime, n.writer.id());
        pinned.validate_workspace_in(&snap)?;
        assert_eq!(pinned.models_collection(), Some(models_root));
        assert_eq!(
            pinned.collection_handle(faculties::schemas::models::COLLECTION_SCOPE_ID)?,
            Some(models_root)
        );
        assert_eq!(
            pinned.collection_handle(faculties::schemas::compass::DEFAULT_SCOPE_ID)?,
            Some(dpriv)
        );
        let _goals = faculties::goals::Goals::with_storage(pinned.clone()).list(Default::default())?;
        let live_state = f._dir.path().join("discord-live-direct");
        let live = faculties::discord::live::prepare(
            Some(pinned.clone()),
            Some("synthetic-token".to_owned()),
            faculties::discord::live::LiveOptions {
                state_dir: Some(live_state),
                intake_channels: vec![std::num::NonZeroU64::new(100000000000000001).unwrap()],
                ..Default::default()
            },
        )?;
        assert!(live.intake.is_some());
        pinned.close()?;
    }
    Ok(())
}

#[test]
fn carry_workspace_sources_blocks_before_appending_when_existing_target_archive_is_unresident() -> Result<()> {
    use triblespace::core::collection::records::KeyedCommit;
    use triblespace::core::repo::{BlobStorePut, KeyedCommitRead, KeyedCommitStore};
    use triblespace::core::signing::{SigningPublicKey, SigningSignature};

    let f = Fixture::with_keyed(true);
    let priv_ws = f.call(
        "config_create_workspace",
        json!({"observation": f.inspect()["observation"], "label": "private"}),
    )?["workspace"]
        .as_str()
        .unwrap()
        .to_owned();

    // Seed one valid source commit in private goals collection.
    {
        let mut g = f.config.node.lock().unwrap();
        let n = g.as_mut().unwrap();
        let view = n.config()?;
        let ws = view.runtime_workspace(Id::from_hex(&priv_ws).unwrap())?.unwrap();
        let goals_root = ws.routes[&faculties::schemas::compass::DEFAULT_SCOPE_ID];
        let snap = n.pile.snapshot()?;
        let goals_col = Collection::<blobencodings::SimpleArchive>::open(&snap, goals_root)?;
        let facts = entity! { _ @ metadata::name: "source-goal-record" };
        n.writer.commit(&mut n.pile, goals_col, facts)?;
    }

    // Mint destination D_private, then inject one admitted keyed commit into
    // D_private whose data archive blob is NOT resident locally (simulating a
    // commit-before-blob sync frame arriving just before offline carry).
    let dpriv_stage = f.call(
        "config_create_workspace",
        json!({"observation": f.inspect()["observation"], "label": "dpriv-stage", "destination": "new"}),
    )?["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let dpriv_str = f.inspect()["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"] == dpriv_stage)
        .unwrap()["destination"]
        .as_str()
        .unwrap()
        .to_owned();
    let dpriv = parse_handle(&dpriv_str)?;
    f.call(
        "config_remove_workspace",
        json!({"observation": f.inspect()["observation"], "workspace": dpriv_stage}),
    )?;

    let commits_before = {
        let mut g = f.config.node.lock().unwrap();
        let n = g.as_mut().unwrap();
        let crate::node_keys::NodeWriter::Keyed(keyed) = &n.writer else {
            unreachable!()
        };
        let signer = keyed.signer().clone();
        n.pile.put::<SigningPublicKey, _>(signer.public_key())?;
        let missing_data = Inline::new([0x5a; 32]);
        let missing_meta = Inline::new([0x6b; 32]);
        let (commit, _, sig) = KeyedCommit::sign(&signer, dpriv, missing_data, missing_meta)?;
        n.pile.put::<SigningSignature, _>(sig)?;
        n.pile.insert_keyed_commit(&commit)?;
        n.pile.flush()?;
        n.pile.snapshot()?.keyed_commits(dpriv)?.len()
    };
    assert_eq!(commits_before, 1);

    // Dry-run reports the existing-target residency blocker cleanly.
    let preview = f.call(
        "config_carry_workspace_sources",
        json!({
            "observation": f.inspect()["observation"],
            "source_workspace": priv_ws,
            "destination": dpriv_str,
            "scope": "all_workspace_roles",
            "apply": false,
        }),
    )?;
    assert_eq!(preview["applied"], false);
    assert_eq!(preview["carry"]["target_unresident_archives"], 1);
    let blockers: Vec<String> = preview["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    assert!(
        blockers.iter().any(|b| b.contains("existing target commit archive blob")),
        "expected existing-target residency blocker, got {blockers:?}"
    );

    // Apply MUST refuse BEFORE appending a single source commit!
    let err = f
        .call(
            "config_carry_workspace_sources",
            json!({
                "observation": f.inspect()["observation"],
                "source_workspace": priv_ws,
                "destination": dpriv_str,
                "scope": "all_workspace_roles",
                "apply": true,
            }),
        )
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("existing target commit archive blob"),
        "unexpected error: {err:#}"
    );

    let commits_after = {
        let mut g = f.config.node.lock().unwrap();
        let n = g.as_mut().unwrap();
        n.pile.snapshot()?.keyed_commits(dpriv)?.len()
    };
    assert_eq!(
        commits_after, commits_before,
        "apply must not append any commits when existing target has unresident archive blobs"
    );
    Ok(())
}

#[test]
fn carry_reports_attached_views_settled_and_existing_target_allows_partial_upkeep() -> Result<()> {
    assert_eq!(crate::runtime::DEFAULT_ATTACHMENT_LIMIT_BYTES, 128 * 1024 * 1024);

    let f = Fixture::new();
    let src_ws = f.call(
        "config_create_workspace",
        json!({"observation": f.inspect()["observation"], "label": "partial-src"}),
    )?["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    call(
        &f.dispatch,
        "goals_add",
        json!({"workspace": src_ws, "title": "carry upkeep settlement check"}),
    )?;
    let dest_stage = f.call(
        "config_create_workspace",
        json!({"observation": f.inspect()["observation"], "label": "partial-dest-stage", "destination": "new"}),
    )?["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let dest_str = f.inspect()["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"] == dest_stage)
        .unwrap()["destination"]
        .as_str()
        .unwrap()
        .to_owned();
    let dest_handle = parse_handle(&dest_str)?;
    f.call(
        "config_remove_workspace",
        json!({"observation": f.inspect()["observation"], "workspace": dest_stage}),
    )?;

    // Preview carry leaves attached_views_settled null.
    let prev = f.call(
        "config_carry_workspace_sources",
        json!({
            "observation": f.inspect()["observation"],
            "source_workspace": src_ws,
            "destination": dest_str,
            "scope": "all_workspace_roles",
        }),
    )?;
    assert!(prev["carry"]["attached_views_settled"].is_null());

    // Applied carry on a small existing target settles within the 4-tick warm-up.
    let applied = f.call(
        "config_carry_workspace_sources",
        json!({
            "observation": f.inspect()["observation"],
            "source_workspace": src_ws,
            "destination": dest_str,
            "scope": "all_workspace_roles",
            "apply": true,
        }),
    )?;
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["carry"]["attached_views_settled"], true);

    // Directly exercise the partial-upkeep boundary: require_settled=false returns
    // Ok(false) when the tick budget is exhausted with zero failures, whereas
    // require_settled=true (new single-collection consolidation) bails loudly.
    let mut g = f.config.node.lock().unwrap();
    let n = g.as_mut().unwrap();
    let driver_partial = crate::runtime::maintenance_driver([trible::maintenance::Target::Handle(
        dest_handle,
    )])?;
    let settled = crate::node_store::run_attached_view_upkeep(
        &mut n.pile,
        &n.writer,
        driver_partial,
        0,
        false,
        &hex::encode(dest_handle.raw),
        "test partial",
    )?;
    assert!(!settled);

    let driver_strict = crate::runtime::maintenance_driver([trible::maintenance::Target::Handle(
        dest_handle,
    )])?;
    let err = crate::node_store::run_attached_view_upkeep(
        &mut n.pile,
        &n.writer,
        driver_strict,
        0,
        true,
        &hex::encode(dest_handle.raw),
        "test strict",
    )
    .expect_err("require_settled=true must fail when tick budget is exhausted");
    assert!(format!("{err:#}").contains("did not settle"), "{err:#}");
    Ok(())
}

#[test]
fn external_collection_import_carries_exact_blob_closure_and_closure_inspect_detects_partial_sync() -> Result<()> {
    use ed25519_dalek::SigningKey;
    use triblespace::core::blob::{Blob, Bytes};
    use triblespace::core::blob::encodings::UnknownBlob;
    use triblespace::core::collection::{
        AdmissionPolicy, Collection, CollectionPolicy, CollectionStoreExt,
    };
    use triblespace::core::repo::pile::Pile;
    use triblespace::core::repo::{
        BlobStoreGet, BlobStorePut, KeyedCommitStore, StorageFlush,
    };

    // 1. Build a standalone read-only (0444) external model pile with:
    //    - an admitted commit referencing a nested SimpleArchive AND an opaque weight blob,
    //    - an unadmitted commit from a stranger (must be skipped & counted),
    //    - an unreferenced orphan blob (must NOT be copied).
    let ext_dir = tempfile::tempdir()?;
    let ext_pile_path = ext_dir.path().join("model.pile");
    std::fs::File::create(&ext_pile_path)?;
    let ext_signer = SigningKey::from_bytes(&[0x51; 32]);
    let stranger_signer = SigningKey::from_bytes(&[0x52; 32]);
    let (src_col_handle, weight_handle, nested_handle, orphan_handle, model_root_id) = {
        let mut pile = Pile::open(&ext_pile_path)?;
        let col = pile.collection(
            "ext-nano-model",
            CollectionPolicy::new(
                AdmissionPolicy::Open,
                AdmissionPolicy::direct(ext_signer.verifying_key()),
            ),
        )?;

        let weight_bytes = b"simulated-nano-tensor-weight-payload-0123456789abcdef".to_vec();
        let weight_handle = pile.put::<UnknownBlob, _>(Blob::<UnknownBlob>::new(
            Bytes::from_source(weight_bytes),
        ))?;
        let orphan_handle = pile.put::<UnknownBlob, _>(Blob::<UnknownBlob>::new(
            Bytes::from_source(b"orphan-blob-never-referenced-in-source".to_vec()),
        ))?;

        // Nested SimpleArchive blob referencing `weight_handle` (tests 2-hop transitive closure).
        let nested_id = genid();
        let weight_as_archive: Inline<inlineencodings::Handle<blobencodings::SimpleArchive>> =
            *weight_handle.as_transmute();
        let nested_facts = entity! {
            &nested_id @
            metadata::name: "nested-tensor-manifest",
            attrs::workspace_source_routes: weight_as_archive,
        };
        let nested_handle = pile.put::<blobencodings::SimpleArchive, _>(nested_facts)?;

        // Top-level admitted commit referencing `nested_handle`.
        let model_root = genid();
        let commit_facts = entity! {
            &model_root @
            metadata::name: "nano-model-root-fixture",
            attrs::workspace_source_routes: nested_handle,
        };
        pile.commit(col, &ext_signer, commit_facts)?;

        // Unadmitted commit by stranger (must be skipped).
        let rogue_id = genid();
        let rogue_facts = entity! { &rogue_id @ metadata::name: "unadmitted-stranger-fact" };
        pile.commit(col, &stranger_signer, rogue_facts)?;

        pile.flush()?;
        pile.close()?;
        (col.handle(), weight_handle, nested_handle, orphan_handle, model_root.id)
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ext_pile_path, std::fs::Permissions::from_mode(0o444))?;
    }

    // 2. Set up a switched ML-DSA-44 owner with a single-collection destination (`D_private` shape)
    //    holding pre-existing unrelated facts.
    let f = Fixture::with_keyed(true);
    let created = f.call(
        "config_create_workspace",
        json!({
            "observation": f.inspect()["observation"],
            "label": "d-private-ext-import",
            "destination": "new",
        }),
    )?;
    let ws_id = created["workspace"].as_str().unwrap();
    let dest_str = f.inspect()["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"].as_str() == Some(ws_id))
        .unwrap()["destination"]
        .as_str()
        .unwrap()
        .to_owned();
    let dest_handle = parse_handle(&dest_str)?;
    {
        let mut g = f.config.node.lock().unwrap();
        let n = g.as_mut().unwrap();
        let col = Collection::<blobencodings::SimpleArchive>::open(&n.pile.snapshot()?, dest_handle)?;
        let existing_id = genid();
        let existing = entity! { &existing_id @ metadata::name: "preexisting-workspace-fact" };
        n.writer.commit(&mut n.pile, col, existing)?;
        n.pile.flush()?;
    }
    let src_str = format!("blake3:{}", hex::encode(src_col_handle.raw));
    let ext_path_str = ext_pile_path.to_str().unwrap().to_owned();

    // 3. Refusal controls before any write:
    //    (a) relative source_pile path refused
    assert!(
        f.call(
            "config_import_external_collection",
            json!({
                "observation": f.inspect()["observation"],
                "source_pile": "relative/model.pile",
                "source_collection": src_str,
                "destination": dest_str,
            }),
        )
        .is_err()
    );
    //    (b) owner's own pile refused
    assert!(
        f.call(
            "config_import_external_collection",
            json!({
                "observation": f.inspect()["observation"],
                "source_pile": f.config.binding.pile.to_str().unwrap(),
                "source_collection": src_str,
                "destination": dest_str,
            }),
        )
        .is_err()
    );
    //    (c) unreadable destination refused
    let bogus_dest = format!("blake3:{}", hex::encode([0x99u8; 32]));
    assert!(
        f.call(
            "config_import_external_collection",
            json!({
                "observation": f.inspect()["observation"],
                "source_pile": ext_path_str,
                "source_collection": src_str,
                "destination": bogus_dest,
            }),
        )
        .is_err()
    );

    // 4. Dry-run (apply=false) writes ZERO blobs and ZERO commits.
    let dry = f.call(
        "config_import_external_collection",
        json!({
            "observation": f.inspect()["observation"],
            "source_pile": ext_path_str,
            "source_collection": src_str,
            "destination": dest_str,
        }),
    )?;
    assert_eq!(dry["applied"], false);
    assert_eq!(dry["ready_to_apply"], true);
    assert_eq!(dry["admitted_pairs"], 1);
    assert_eq!(dry["carried_net_new"], 1);
    assert_eq!(dry["already_in_target"], 0);
    assert_eq!(dry["unadmitted_skipped"], 1);
    // Closure includes commit data + metadata + nested archive + weight blob +
    // referenced UTF8String/schema blobs (strictly >= 4, and MUST exclude orphan_handle).
    // Standard schema metadata blobs already resident in the owner pile are deduplicated.
    let expected_blobs = dry["closure_blob_count"].as_u64().unwrap();
    let expected_already = dry["already_resident_blobs"].as_u64().unwrap();
    let expected_missing = dry["missing_in_destination_blobs"].as_u64().unwrap();
    assert!(expected_blobs >= 4, "closure={dry}");
    assert!(expected_missing >= 4, "closure={dry}");
    assert_eq!(expected_already + expected_missing, expected_blobs);
    assert_eq!(dry["copied_blob_count"], 0);
    {
        let mut g = f.config.node.lock().unwrap();
        let snap = g.as_mut().unwrap().pile.snapshot()?;
        assert!(!snap.contains_blob(weight_handle)?);
        assert!(!snap.contains_blob(orphan_handle)?);
    }

    // 5. Apply (apply=true): copies exact missing closure blobs, appends 1 keyed commit, settles Rank9.
    let applied = f.call(
        "config_import_external_collection",
        json!({
            "observation": f.inspect()["observation"],
            "source_pile": ext_path_str,
            "source_collection": src_str,
            "destination": dest_str,
            "apply": true,
        }),
    )?;
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["admitted_pairs"], 1);
    assert_eq!(applied["carried_net_new"], 1);
    assert_eq!(applied["copied_blob_count"], expected_missing);
    assert_eq!(applied["missing_after"], 0);
    assert_eq!(applied["outstanding_after"], 0);
    assert_eq!(applied["missing_blobs_after"], 0);
    assert_eq!(applied["attached_views_settled"], true);
    assert_eq!(applied["commit_pairs_digest"], dry["commit_pairs_digest"]);
    assert_eq!(applied["closure_blobs_digest"], dry["closure_blobs_digest"]);
    let commit_pairs = applied["commit_pairs"].clone();
    assert_eq!(commit_pairs.as_array().unwrap().len(), 1);

    // Verify exact residency + indexed Rank9 visibility + orphan exclusion + preexisting fact preservation.
    {
        let mut g = f.config.node.lock().unwrap();
        let snap = g.as_mut().unwrap().pile.snapshot()?;
        assert!(snap.contains_blob(weight_handle)?);
        assert!(snap.contains_blob(nested_handle)?);
        assert!(!snap.contains_blob(orphan_handle)?);
        let col = Collection::<blobencodings::SimpleArchive>::open(&snap, dest_handle)?;
        let (facts, unread) = faculties::storage::stored_facts_read(&snap, col)?;
        assert!(unread.is_empty(), "Rank9 must cover imported commit");
        assert!(exists!(pattern!(&facts, [{ model_root_id @ metadata::name: "nano-model-root-fixture" }])));
        assert!(exists!(pattern!(&facts, [{ _?e @ metadata::name: "preexisting-workspace-fact" }])));
        assert!(!exists!(pattern!(&facts, [{ _?e @ metadata::name: "unadmitted-stranger-fact" }])));
    }

    // 6. Repeat apply is 100% idempotent (0 net-new commits, 0 copied blobs).
    let repeat = f.call(
        "config_import_external_collection",
        json!({
            "observation": f.inspect()["observation"],
            "source_pile": ext_path_str,
            "source_collection": src_str,
            "destination": dest_str,
            "apply": true,
        }),
    )?;
    assert_eq!(repeat["carried_net_new"], 0);
    assert_eq!(repeat["already_in_target"], 1);
    assert_eq!(repeat["copied_blob_count"], 0);
    assert_eq!(repeat["already_resident_blobs"], expected_blobs);

    // 7. Read-only post-sync inspection on this owner matches exact digests & Rank9 coverage.
    let inspected = f.call(
        "config_inspect_collection_closure",
        json!({
            "collection": dest_str,
            "commit_pairs": commit_pairs,
        }),
    )?;
    assert_eq!(inspected["requested_pairs"], 1);
    assert_eq!(inspected["admitted_pairs"], 1);
    assert_eq!(inspected["missing_commit_pairs"].as_array().unwrap().len(), 0);
    assert_eq!(inspected["unresident_archives"], 0);
    assert_eq!(inspected["invalid_archives"], 0);
    assert_eq!(inspected["unreadable_blobs"], 0);
    assert_eq!(inspected["closure_blob_count"], expected_blobs);
    assert_eq!(inspected["closure_blob_bytes"], applied["closure_blob_bytes"]);
    assert_eq!(inspected["commit_pairs_digest"], applied["commit_pairs_digest"]);
    assert_eq!(inspected["closure_blobs_digest"], applied["closure_blobs_digest"]);
    assert_eq!(inspected["rank9_available"], true);
    assert_eq!(inspected["indexed_requested_commits"], 1);
    assert_eq!(inspected["uncovered_requested_commits"], 0);

    // 8. Simulate a partial-sync peer (e.g. Mac mid-sync): copy every closure blob
    //    EXCEPT `weight_handle` and omit Rank9 upkeep.
    let peer = Fixture::with_keyed(true);
    let peer_created = peer.call(
        "config_create_workspace",
        json!({
            "observation": peer.inspect()["observation"],
            "label": "peer-partial-sync",
            "destination": "new",
        }),
    )?;
    let peer_ws_id = peer_created["workspace"].as_str().unwrap();
    let peer_col_str = peer.inspect()["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"].as_str() == Some(peer_ws_id))
        .unwrap()["destination"]
        .as_str()
        .unwrap()
        .to_owned();
    let peer_col_handle = parse_handle(&peer_col_str)?;
    {
        let mut g = peer.config.node.lock().unwrap();
        let n = g.as_mut().unwrap();
        let col = Collection::<blobencodings::SimpleArchive>::open(&n.pile.snapshot()?, peer_col_handle)?;
        let data_h = parse_handle(commit_pairs[0]["data"].as_str().unwrap())?;
        let meta_h = parse_handle(commit_pairs[0]["metadata"].as_str().unwrap())?;
        let src_snap = f.config.node.lock().unwrap().as_mut().unwrap().pile.snapshot()?;
        let full_closure = crate::node_store::external_import::collect_blob_closure(
            &src_snap,
            &BTreeSet::from([(data_h.into(), meta_h)]),
        )?;
        for &raw in &full_closure.handles {
            if raw == weight_handle.raw {
                continue;
            }
            let h = Inline::<inlineencodings::Handle<UnknownBlob>>::new(raw);
            let body: Bytes = src_snap.get::<Bytes, UnknownBlob>(h)?;
            n.pile.put::<UnknownBlob, _>(Blob::<UnknownBlob>::new(body))?;
        }
        if let crate::node_keys::NodeWriter::Keyed(ref keyed) = n.writer {
            n.pile.put::<triblespace::core::signing::SigningPublicKey, _>(
                keyed.signer().public_key(),
            )?;
            let (commit, _, sig) = triblespace::core::collection::records::KeyedCommit::sign(
                keyed.signer(),
                col.handle(),
                data_h.into(),
                meta_h,
            )?;
            n.pile.put::<triblespace::core::signing::SigningSignature, _>(sig)?;
            n.pile.insert_keyed_commit(&commit)?;
        }
        n.pile.flush()?;
    }
    let partial = peer.call(
        "config_inspect_collection_closure",
        json!({
            "collection": peer_col_str,
            "commit_pairs": commit_pairs,
        }),
    )?;
    assert_eq!(partial["admitted_pairs"], 1);
    assert_eq!(partial["closure_blob_count"], expected_blobs - 1);
    assert_ne!(partial["closure_blobs_digest"], applied["closure_blobs_digest"]);
    assert_eq!(partial["rank9_available"], false);
    assert_eq!(partial["uncovered_requested_commits"], 1);

    // Once the missing `weight_handle` arrives on the peer, digests match Sky byte-for-byte!
    {
        let src_snap = f.config.node.lock().unwrap().as_mut().unwrap().pile.snapshot()?;
        let body: Bytes = src_snap.get::<Bytes, UnknownBlob>(weight_handle)?;
        let mut g = peer.config.node.lock().unwrap();
        let n = g.as_mut().unwrap();
        n.pile.put::<UnknownBlob, _>(Blob::<UnknownBlob>::new(body))?;
        n.pile.flush()?;
    }
    let synced = peer.call(
        "config_inspect_collection_closure",
        json!({
            "collection": peer_col_str,
            "commit_pairs": commit_pairs,
        }),
    )?;
    assert_eq!(synced["closure_blob_count"], expected_blobs);
    assert_eq!(synced["closure_blob_bytes"], applied["closure_blob_bytes"]);
    assert_eq!(synced["closure_blobs_digest"], applied["closure_blobs_digest"]);

    // Unreadable collection on closure inspect fails closed.
    assert!(
        peer.call(
            "config_inspect_collection_closure",
            json!({
                "collection": bogus_dest,
                "commit_pairs": commit_pairs,
            }),
        )
        .is_err()
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&ext_pile_path, std::fs::Permissions::from_mode(0o644));
    }
    Ok(())
}

/// The legacy status migration runs through the owner's config tool on a
/// direct single-collection workspace (the D_private shape), with the owner's
/// shared Storage. A preview never writes, not even when it has to refuse an
/// index that does not cover the collection yet; apply links the old line
/// once; a retry finds every link already held and writes nothing.
#[test]
fn config_link_legacy_goal_status_previews_without_writes_then_links_once() -> Result<()> {
    use faculties::schemas::compass::{board, DEFAULT_SCOPE_ID as GOALS, KIND_GOAL_ID};
    for keyed in [false, true] {
        let mut f = Fixture::with_keyed(keyed);
        let direct = f.call(
            "config_create_workspace",
            json!({"observation": f.inspect()["observation"], "label": "direct", "destination": "new"}),
        )?["workspace"]
            .clone();
        let id = revision(direct.as_str().unwrap())?;
        let storage = {
            let mut guard = f.config.node.lock().unwrap();
            let node = guard.as_mut().unwrap();
            let runtime = node.config()?.runtime_workspace(id)?.unwrap();
            faculties::storage::Storage::shared_local_from_pile(
                f.config.binding.pile.clone(),
                Some(f.config.binding.storage_key()?),
                node.pile.clone(),
                node.writer.host(),
            )
            .with_workspace(runtime, node.writer.id())
        };
        // The owner's shared Storage, as runtime.rs hands it to ConfigMcp.
        f.config.storage = Some(storage.clone());
        let f = f;
        let tool = |apply: bool| -> Result<Value> {
            f.call(
                "config_link_legacy_goal_status",
                json!({"observation": f.inspect()["observation"], "workspace": direct, "apply": apply}),
            )
        };
        let size = || std::fs::metadata(&f.config.binding.pile).unwrap().len();

        // One goal with two status events written before the DAG.
        let goal = genid().id;
        let mut facts = Fragment::empty();
        facts += entity! { ExclusiveId::force_ref(&goal) @
            metadata::tag: &KIND_GOAL_ID, board::title: "Old promise",
            metadata::created_at: faculties::clock::point_now()?,
        };
        let first = faculties::clock::point_now()?;
        facts += faculties::goals::legacy_status_fragment(goal, "todo", None, first)?;
        std::thread::sleep(std::time::Duration::from_millis(2));
        let second = faculties::clock::point_now()?;
        facts += faculties::goals::legacy_status_fragment(goal, "doing", None, second)?;
        storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let target = storage.open_collection_write_as(writer.store(), GOALS, &node, runtime)?;
            writer.commit(target, facts)?;
            Ok(())
        })?;

        // The stored index does not cover the raw commit: refused, no growth.
        let cold = size();
        let refused = tool(false).unwrap_err();
        // ConfigMcp passes only the top-level text across MCP (no store
        // causes), so the refusal is checked by IncompleteAttachedRead's text.
        assert!(
            refused.to_string().starts_with("cannot read 1 selected foundation(s) of collection "),
            "keyed={keyed}: {refused:#}"
        );
        assert_eq!(size(), cold, "keyed={keyed}: a refused preview wrote");

        // An ordinary Goals write attaches the frontier; the preview then reads.
        let goals = faculties::goals::Goals::with_storage(storage.clone());
        goals.note(&format!("{goal:x}"), "before the migration", Default::default())?;
        assert_eq!(goals.reading(&format!("{goal:x}"))?.heads.len(), 2);
        let warm = size();
        let preview = tool(false)?;
        assert_eq!(size(), warm, "keyed={keyed}: a preview wrote");
        assert_eq!(preview["applied"], false);
        assert_eq!((preview["goals"].clone(), preview["links"].clone(), preview["verified"].clone()),
            (json!(1), json!(1), json!(1)), "keyed={keyed}: {preview}");
        assert_eq!(preview["unorderable"], json!([]));

        let applied = tool(true)?;
        assert_eq!(applied["applied"], true);
        assert_eq!(applied["links"], json!(1), "keyed={keyed}: {applied}");
        let heads = goals.reading(&format!("{goal:x}"))?.heads;
        assert_eq!(heads.len(), 1, "keyed={keyed}: {heads:?}");
        assert_eq!(heads[0].1, "doing");

        let after = size();
        let retry = tool(false)?;
        assert_eq!((retry["links"].clone(), retry["held"].clone()), (json!(0), json!(1)), "keyed={keyed}: {retry}");
        assert_eq!(size(), after);
        let reapplied = tool(true)?;
        assert_eq!(reapplied["links"], json!(0));
        // Close on success so a shutdown error fails the test; the
        // fixture's close on drop is then a no-op, and only a fallback.
        storage.close()?;
        println!("legacy status link keyed={keyed}: refused cold preview and warm preview wrote nothing; apply linked 1; retry held 1, wrote 0");
    }
    Ok(())
}

#[test]
fn external_import_and_closure_inspect_offload_do_not_block_config_inspect_or_hosted_calls()
-> Result<()> {
    use crate::{
        active_work::ActiveWork,
        runtime::hosted_mcp::{HostedDispatch, HostedMcpAuthority},
        status::Status,
        workspace_dispatch::WorkspaceDispatch,
    };
    use faculties::{mcp::http, storage::Storage};
    use std::{
        net::{Ipv4Addr, SocketAddr},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };
    use ed25519_dalek::SigningKey;
    use triblespace::core::blob::encodings::UnknownBlob;
    use triblespace::core::blob::{Blob, Bytes};
    use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};
    use triblespace::core::id::genid;
    use triblespace::core::metadata;
    use triblespace::core::repo::{BlobStorePut, StorageFlush};

    // 1. Build standalone read-only external pile with 2-hop transitive closure.
    let ext_dir = tempfile::tempdir()?;
    let ext_pile_path = ext_dir.path().join("model.pile");
    std::fs::File::create(&ext_pile_path)?;
    let ext_signer = SigningKey::from_bytes(&[0x61; 32]);
    let src_col_handle = {
        let mut pile = Pile::open(&ext_pile_path)?;
        let col = pile.collection(
            "ext-offload-model",
            CollectionPolicy::new(
                AdmissionPolicy::Open,
                AdmissionPolicy::direct(ext_signer.verifying_key()),
            ),
        )?;
        let weight = pile.put::<UnknownBlob, _>(Blob::<UnknownBlob>::new(Bytes::from_source(
            b"offload-test-weight-payload-0123456789abcdef".to_vec(),
        )))?;
        let nested_id = genid();
        let weight_as_archive: Inline<inlineencodings::Handle<blobencodings::SimpleArchive>> =
            *weight.as_transmute();
        let nested = pile.put::<blobencodings::SimpleArchive, _>(entity! {
            &nested_id @
            metadata::name: "offload-nested-manifest",
            attrs::workspace_source_routes: weight_as_archive,
        })?;
        let root_id = genid();
        pile.commit(
            col,
            &ext_signer,
            entity! {
                &root_id @
                metadata::name: "offload-model-root",
                attrs::workspace_source_routes: nested,
            },
        )?;
        pile.flush()?;
        pile.close()?;
        col.handle()
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ext_pile_path, std::fs::Permissions::from_mode(0o444))?;
    }
    let src_str = format!("blake3:{}", hex::encode(src_col_handle.raw));
    let ext_path_str = ext_pile_path.to_str().unwrap().to_owned();

    // 2. Start real HTTP MCP server with ConfigMcp + WorkspaceDispatch + HostedDispatch + ActiveWork.
    let dir = tempfile::tempdir()?;
    let bootstrap = Bootstrap::new(dir.path());
    let _legacy = init::prepare(&bootstrap).map_err(|e| anyhow::anyhow!(e))?;
    crate::node_keys::switched_fixture(&bootstrap.key);
    let writer = crate::node_keys::NodeWriter::load(&bootstrap.key)?;
    let writer_host = writer.host();
    let binding = NodeBinding {
        pile: bootstrap.pile.clone(),
        key: bootstrap.key.clone(),
        signer: writer.place().to_bytes(),
    };
    let mut store = NodeStore::open(&bootstrap.pile, writer)?;
    let view = store.config()?;
    let ws_id = store.create_direct_workspace_with_quorum(&view, "offload-dest", None, None)?;
    let view = store.config()?;
    let ws = view.runtime_workspace(ws_id)?.expect("workspace exists");
    let dest_handle = view
        .saved_workspace(ws_id)?
        .and_then(|(_, dest)| dest)
        .expect("direct destination");
    let dest_str = format!("blake3:{}", hex::encode(dest_handle.raw));
    let shared_pile = store.pile.clone();
    let node = Arc::new(Mutex::new(Some(store)));
    let storage = Storage::shared_from_pile(
        binding.pile.clone(),
        Some(binding.storage_key()?),
        shared_pile,
        writer_host,
    );
    let authority = Arc::new(HostedMcpAuthority::new(dir.path().join("hosted-mcp")));
    let cred_path = authority.provision("cc-hosted-probe", *genid(), *genid(), ws)?;
    let hosted_token = std::fs::read_to_string(&cred_path)?;
    let node_token =
        "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210".to_owned();

    let (parked_tx, parked_rx) = mpsc::channel::<()>();
    let release_slot: Arc<Mutex<Option<mpsc::Receiver<()>>>> = Arc::new(Mutex::new(None));
    let release_for_hook = Arc::clone(&release_slot);
    let hook: OffloadScanHook = Arc::new(move |cancelled: &AtomicBool| {
        let maybe_rx = release_for_hook.lock().unwrap().take();
        if let Some(rx) = maybe_rx {
            let _ = parked_tx.send(());
            while !cancelled.load(Ordering::Acquire) {
                match rx.recv_timeout(Duration::from_millis(10)) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
        }
    });
    let (post_parked_tx, post_parked_rx) = mpsc::channel::<()>();
    let post_release_queue: Arc<Mutex<std::collections::VecDeque<mpsc::Receiver<()>>>> =
        Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let post_release_for_hook = Arc::clone(&post_release_queue);
    let post_scan_hook: OffloadScanHook = Arc::new(move |cancelled: &AtomicBool| {
        let maybe_rx = post_release_for_hook.lock().unwrap().pop_front();
        if let Some(rx) = maybe_rx {
            let _ = post_parked_tx.send(());
            while !cancelled.load(Ordering::Acquire) {
                match rx.recv_timeout(Duration::from_millis(10)) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
        }
    });

    let mut http_cfg = http::Config::new(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        http::BearerToken::new(&node_token)?,
    )
    .with_scoped_auth(authority.clone());
    http_cfg.session_idle_timeout = Duration::from_millis(500);
    let endpoint = http::Endpoint::bind(http_cfg)?;
    let url = format!("http://{}/", endpoint.local_addr()?);
    let (stop, mut stopping) = tokio::sync::watch::channel(false);
    let (services, _) = ServiceControl::new(Arc::new(Mutex::new(Status::default())), stop.clone());
    let activity = ActiveWork::default();

    let node_cfg = node.clone();
    let node_disp = node.clone();
    let node_host = node.clone();
    let binding_w = binding.clone();
    let storage_w = storage.clone();
    let auth_w = authority.clone();
    let url_w = url.clone();
    let activity_w = activity.clone();
    let worker = thread::spawn(move || -> Result<()> {
        let config_mcp = ConfigMcp::new(binding_w.clone(), node_cfg, url_w, 0, services)
            .with_offload_scan_hook(hook)
            .with_offload_post_scan_hook(post_scan_hook);
        let dispatch = WorkspaceDispatch::with_shared_storage(
            binding_w.clone(),
            storage_w.clone(),
            move || node_disp.lock().unwrap().as_mut().unwrap().config(),
        )?;
        let hosted = HostedDispatch::new(binding_w, storage_w, auth_w, move || {
            node_host.lock().unwrap().as_mut().unwrap().config()
        });
        let dispatch_f = activity_w.faculty(&dispatch);
        let config_f = activity_w.faculty(&config_mcp);
        let hosted_f = activity_w.scoped_faculty(&hosted);
        dispatch.finish(endpoint.serve_until_scoped(
            &[&dispatch_f, &config_f],
            &hosted_f,
            async move {
                let _ = stopping.changed().await;
            },
        ))
    });

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let init_session = |token: &str| -> String {
        let resp = client
            .post(&url)
            .bearer_auth(token)
            .header("Accept", "application/json, text/event-stream")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "offload-test", "version": "1" }
                }
            }))
            .send()
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let sid = resp.headers()["mcp-session-id"].to_str().unwrap().to_owned();
        let ack = client
            .post(&url)
            .bearer_auth(token)
            .header("Accept", "application/json, text/event-stream")
            .header("mcp-session-id", &sid)
            .header("mcp-protocol-version", "2025-06-18")
            .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .send()
            .unwrap();
        assert_eq!(ack.status().as_u16(), 202);
        sid
    };
    let call_tool = |token: &str, sid: &str, id: u64, name: &str, args: Value| -> Value {
        let resp = client
            .post(&url)
            .bearer_auth(token)
            .header("Accept", "application/json, text/event-stream")
            .header("mcp-session-id", sid)
            .header("mcp-protocol-version", "2025-06-18")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": name, "arguments": args }
            }))
            .send()
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let body: Value = resp.json().unwrap();
        assert!(
            body.get("error").is_none(),
            "{name} returned JSON-RPC error: {body}"
        );
        assert_ne!(
            body["result"]["isError"],
            json!(true),
            "{name} returned tool error: {body}"
        );
        body
    };
    let parse_text_json = |body: &Value| -> Value {
        let text = body["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    };

    let probe_sess = init_session(&node_token);
    let hosted_sess = init_session(&hosted_token);

    let obs = parse_text_json(&call_tool(
        &node_token,
        &probe_sess,
        2,
        "config_inspect",
        json!({}),
    ))["observation"]
        .as_str()
        .unwrap()
        .to_owned();

    // Prebuild background HTTP clients before opening `scan_sess` so parallel debug
    // load cannot expire `scan_sess` during client setup before Phase A enters
    // `prepare_pending`, while still reusing `scan_sess` across Phases A -> B -> C.
    let bg_client_a = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let bg_client_b = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let bg_client_c = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let scan_sess = init_session(&node_token);

    // Helper: assert BOTH node config_inspect AND hosted scoped tool return while scan is parked.
    let assert_concurrent_calls_unblocked = |base_id: u64| {
        assert_eq!(activity.count(), 1, "parked scan must register active work");
        let fresh_probe = init_session(&node_token);
        let inspected = parse_text_json(&call_tool(
            &node_token,
            &fresh_probe,
            base_id,
            "config_inspect",
            json!({}),
        ));
        assert!(inspected["observation"].is_string());
        let hosted_res = call_tool(&hosted_token, &hosted_sess, base_id + 1, "goals_list", json!({}));
        assert!(hosted_res["result"]["content"].is_array());
    };

    // Phase A: parked apply=false dry-run (also sleeps past 500ms session_idle_timeout).
    let (rel_tx, rel_rx) = mpsc::channel();
    *release_slot.lock().unwrap() = Some(rel_rx);
    let url_a = url.clone();
    let token_a = node_token.clone();
    let sess_a = scan_sess.clone();
    let args_a = json!({
        "observation": obs,
        "source_pile": ext_path_str,
        "source_collection": src_str,
        "destination": dest_str,
        "apply": false,
    });
    let bg_a = thread::spawn(move || -> Value {
        let resp = bg_client_a
            .post(&url_a)
            .bearer_auth(&token_a)
            .header("Accept", "application/json, text/event-stream")
            .header("mcp-session-id", &sess_a)
            .header("mcp-protocol-version", "2025-06-18")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": { "name": "config_import_external_collection", "arguments": args_a }
            }))
            .send()
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        resp.json().unwrap()
    });
    parked_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("apply=false scan parked");
    thread::sleep(Duration::from_millis(650));
    assert_concurrent_calls_unblocked(20);
    rel_tx.send(()).unwrap();
    let dry = parse_text_json(&bg_a.join().unwrap());
    assert_eq!(dry["applied"], false);
    assert_eq!(dry["admitted_pairs"], 1);
    assert_eq!(dry["copied_blob_count"], 0);
    assert!(dry["closure_blob_count"].as_u64().unwrap() >= 4);
    assert_eq!(activity.count(), 0);
    // Same-session reuse immediately after parked Phase A proves post-finish touch refreshed `scan_sess`.
    let post_a_inspect = parse_text_json(&call_tool(
        &node_token,
        &scan_sess,
        25,
        "config_inspect",
        json!({}),
    ));
    assert!(post_a_inspect["observation"].is_string());

    // Phase B: parked apply=true external import across ALL THREE off-worker boundaries:
    //   1. external scan,
    //   2. post-scan pre-commit destination survey (after blobs staged, before commit),
    //   3. post-commit verification survey + closure residency + Succinct/Rank9 warm-up.
    let (rel_tx, rel_rx) = mpsc::channel();
    *release_slot.lock().unwrap() = Some(rel_rx);
    let (post_rel_tx1, post_rel_rx1) = mpsc::channel();
    let (post_rel_tx2, post_rel_rx2) = mpsc::channel();
    {
        let mut q = post_release_queue.lock().unwrap();
        q.push_back(post_rel_rx1);
        q.push_back(post_rel_rx2);
    }
    let url_b = url.clone();
    let token_b = node_token.clone();
    let sess_b = scan_sess.clone();
    let args_b = json!({
        "observation": obs,
        "source_pile": ext_path_str,
        "source_collection": src_str,
        "destination": dest_str,
        "apply": true,
    });
    let bg_b = thread::spawn(move || -> Value {
        let resp = bg_client_b
            .post(&url_b)
            .bearer_auth(&token_b)
            .header("Accept", "application/json, text/event-stream")
            .header("mcp-session-id", &sess_b)
            .header("mcp-protocol-version", "2025-06-18")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 30,
                "method": "tools/call",
                "params": { "name": "config_import_external_collection", "arguments": args_b }
            }))
            .send()
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        resp.json().unwrap()
    });
    parked_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("apply=true scan parked");
    assert_concurrent_calls_unblocked(40);
    rel_tx.send(()).unwrap();

    // Park #2: post-scan pre-commit destination survey (blobs staged, node mutex free, worker free).
    post_parked_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("apply=true pre-commit destination survey parked");
    assert_concurrent_calls_unblocked(42);
    post_rel_tx1.send(()).unwrap();

    // Park #3: post-commit verification survey + closure residency + index warm-up (node mutex free, worker free).
    post_parked_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("apply=true post-commit finalization survey parked");
    assert_concurrent_calls_unblocked(44);
    post_rel_tx2.send(()).unwrap();

    let applied = parse_text_json(&bg_b.join().unwrap());
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["admitted_pairs"], 1);
    assert_eq!(applied["missing_after"], 0);
    assert_eq!(applied["missing_blobs_after"], 0);
    assert_eq!(applied["attached_views_settled"], true);
    assert_eq!(applied["closure_blobs_digest"], dry["closure_blobs_digest"]);
    assert_eq!(activity.count(), 0);
    // Same-session reuse immediately after apply=true finalization proves `scan_sess` survived Phase B.
    let post_b_inspect = parse_text_json(&call_tool(
        &node_token,
        &scan_sess,
        45,
        "config_inspect",
        json!({}),
    ));
    assert!(post_b_inspect["observation"].is_string());

    // Phase C: parked config_inspect_collection_closure (reusing `scan_sess`).
    let (rel_tx, rel_rx) = mpsc::channel();
    *release_slot.lock().unwrap() = Some(rel_rx);
    let url_c = url.clone();
    let token_c = node_token.clone();
    let sess_c = scan_sess.clone();
    let args_c = json!({
        "collection": dest_str,
        "commit_pairs": applied["commit_pairs"],
    });
    let bg_c = thread::spawn(move || -> Value {
        let resp = bg_client_c
            .post(&url_c)
            .bearer_auth(&token_c)
            .header("Accept", "application/json, text/event-stream")
            .header("mcp-session-id", &sess_c)
            .header("mcp-protocol-version", "2025-06-18")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 50,
                "method": "tools/call",
                "params": { "name": "config_inspect_collection_closure", "arguments": args_c }
            }))
            .send()
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        resp.json().unwrap()
    });
    parked_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("closure inspection parked");
    assert_concurrent_calls_unblocked(60);
    rel_tx.send(()).unwrap();
    let inspected = parse_text_json(&bg_c.join().unwrap());
    assert_eq!(inspected["requested_pairs"], 1);
    assert_eq!(inspected["admitted_pairs"], 1);
    assert_eq!(inspected["closure_blobs_digest"], applied["closure_blobs_digest"]);
    assert_eq!(inspected["indexed_requested_commits"], 1);
    assert_eq!(activity.count(), 0);

    // Clean shutdown and exclusive pile close.
    authority.revoke_all();
    let _ = stop.send(true);
    worker.join().unwrap()?;
    storage.close()?;
    if let Some(node) = node.lock().unwrap().take() {
        node.close()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&ext_pile_path, std::fs::Permissions::from_mode(0o644));
    }
    Ok(())
}

#[test]
fn external_import_offload_shutdown_drains_shared_pile_and_writes_zero_commits() -> Result<()> {
    use crate::{
        active_work::ActiveWork,
        status::Status,
    };
    use faculties::mcp::http;
    use std::{
        net::{Ipv4Addr, SocketAddr},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };
    use ed25519_dalek::SigningKey;
    use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};
    use triblespace::core::id::genid;
    use triblespace::core::metadata;
    use triblespace::core::repo::StorageFlush;

    let ext_dir = tempfile::tempdir()?;
    let ext_pile_path = ext_dir.path().join("model.pile");
    std::fs::File::create(&ext_pile_path)?;
    let ext_signer = SigningKey::from_bytes(&[0x71; 32]);
    let src_col_handle = {
        let mut pile = Pile::open(&ext_pile_path)?;
        let col = pile.collection(
            "ext-cancel-model",
            CollectionPolicy::new(
                AdmissionPolicy::Open,
                AdmissionPolicy::direct(ext_signer.verifying_key()),
            ),
        )?;
        let root_id = genid();
        pile.commit(
            col,
            &ext_signer,
            entity! { &root_id @ metadata::name: "cancel-model-root" },
        )?;
        pile.flush()?;
        pile.close()?;
        col.handle()
    };

    let dir = tempfile::tempdir()?;
    let bootstrap = Bootstrap::new(dir.path());
    let _legacy = init::prepare(&bootstrap).map_err(|e| anyhow::anyhow!(e))?;
    crate::node_keys::switched_fixture(&bootstrap.key);
    let writer = crate::node_keys::NodeWriter::load(&bootstrap.key)?;
    let binding = NodeBinding {
        pile: bootstrap.pile.clone(),
        key: bootstrap.key.clone(),
        signer: writer.place().to_bytes(),
    };
    let mut store = NodeStore::open(&bootstrap.pile, writer)?;
    let view = store.config()?;
    let ws_id = store.create_direct_workspace_with_quorum(&view, "cancel-dest", None, None)?;
    let view = store.config()?;
    let dest_handle = view
        .saved_workspace(ws_id)?
        .and_then(|(_, dest)| dest)
        .expect("direct destination");
    let dest_str = format!("blake3:{}", hex::encode(dest_handle.raw));
    let src_str = format!("blake3:{}", hex::encode(src_col_handle.raw));
    let ext_path_str = ext_pile_path.to_str().unwrap().to_owned();
    let node = Arc::new(Mutex::new(Some(store)));

    let (parked_tx, parked_rx) = mpsc::sync_channel(1);
    let cancelled_seen = Arc::new(AtomicBool::new(false));
    let cancelled_for_hook = Arc::clone(&cancelled_seen);
    let hook: OffloadScanHook = Arc::new(move |cancelled: &AtomicBool| {
        let _ = parked_tx.send(());
        while !cancelled.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(10));
        }
        // Hold SharedPile briefly after cancellation so ConfigMcp::drop must wait.
        thread::sleep(Duration::from_millis(50));
        cancelled_for_hook.store(true, Ordering::Release);
    });

    let token = "1122334455667788112233445566778811223344556677881122334455667788";
    let endpoint = http::Endpoint::bind(http::Config::new(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        http::BearerToken::new(token)?,
    ))?;
    let url = format!("http://{}/", endpoint.local_addr()?);
    let (stop, mut stopping) = tokio::sync::watch::channel(false);
    let (services, _) = ServiceControl::new(Arc::new(Mutex::new(Status::default())), stop.clone());
    let activity = ActiveWork::default();

    let node_cfg = node.clone();
    let binding_w = binding.clone();
    let url_w = url.clone();
    let activity_w = activity.clone();
    let worker = thread::spawn(move || -> Result<()> {
        let config_mcp = ConfigMcp::new(binding_w, node_cfg, url_w, 0, services)
            .with_offload_post_scan_hook(hook);
        let config_f = activity_w.faculty(&config_mcp);
        endpoint.serve_until(&[&config_f], async move {
            let _ = stopping.changed().await;
        })
    });

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let init_resp = client
        .post(&url)
        .bearer_auth(token)
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "cancel-test", "version": "1" }
            }
        }))
        .send()?;
    let sid = init_resp.headers()["mcp-session-id"].to_str().unwrap().to_owned();
    client
        .post(&url)
        .bearer_auth(token)
        .header("Accept", "application/json, text/event-stream")
        .header("mcp-session-id", &sid)
        .header("mcp-protocol-version", "2025-06-18")
        .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .send()?;

    let inspect_resp: Value = client
        .post(&url)
        .bearer_auth(token)
        .header("Accept", "application/json, text/event-stream")
        .header("mcp-session-id", &sid)
        .header("mcp-protocol-version", "2025-06-18")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": { "name": "config_inspect", "arguments": {} }
        }))
        .send()?
        .json()?;
    let obs = serde_json::from_str::<Value>(
        inspect_resp["result"]["content"][0]["text"].as_str().unwrap(),
    )?["observation"]
        .as_str()
        .unwrap()
        .to_owned();

    let url_bg = url.clone();
    let sid_bg = sid.clone();
    let bg = thread::spawn(move || {
        let c = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        c.post(&url_bg)
            .bearer_auth(token)
            .header("Accept", "application/json, text/event-stream")
            .header("mcp-session-id", &sid_bg)
            .header("mcp-protocol-version", "2025-06-18")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "config_import_external_collection",
                    "arguments": {
                        "observation": obs,
                        "source_pile": ext_path_str,
                        "source_collection": src_str,
                        "destination": dest_str,
                        "apply": true,
                    }
                }
            }))
            .send()
    });

    parked_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("import parked");
    assert_eq!(activity.count(), 1);
    stop.send_replace(true);
    // Worker must wait for ConfigMcp::drop to drain the offload thread before exiting.
    worker.join().unwrap()?;
    assert!(cancelled_seen.load(Ordering::Acquire));
    assert_eq!(activity.count(), 0);
    let _ = bg.join().unwrap();

    // Closing NodeStore exercises SharedPile::close_for_process_exit: must succeed with no StillShared.
    let node_store = node.lock().unwrap().take().expect("node store present");
    node_store.close()?;

    // Reopen pile read-only and verify zero commits landed in destination.
    let writer2 = crate::node_keys::NodeWriter::load(&bootstrap.key)?;
    let mut reopened = NodeStore::open(&bootstrap.pile, writer2)?;
    let snap = reopened.pile.snapshot()?;
    assert!(snap.keyed_commits(dest_handle)?.is_empty());
    reopened.close()?;
    Ok(())
}
