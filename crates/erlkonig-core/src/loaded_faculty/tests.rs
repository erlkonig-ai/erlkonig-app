use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

use anyhow::Result;
use ed25519_dalek::SigningKey;
use faculties::goals::Goals;
use faculties::mcp::{self, Bytes};
use faculties::out::Out;
use faculties::schemas::compass::DEFAULT_SCOPE_ID as GOALS_SCOPE;
use faculties::secrets::DEFAULT_SCOPE_ID as SECRETS_SCOPE;
use faculties::storage::Storage;
use serde_json::{Value, json};
use triblespace::core::collection::{
    Collection, CollectionHandle, CollectionStoreExt, private_policy,
};
use triblespace::core::repo::StorageFlush;

use super::*;
use crate::config::NodeBinding;
use crate::init;
use crate::node_store::NodeStore;
use crate::paths::Layout;
use crate::workspace::Workspace;
use crate::workspace_dispatch::WorkspaceDispatch;

const GOALS_LIST_SCHEMA: &str = r#"{"type":"object","properties":{"all":{"type":"boolean","default":false},"tags":{"type":"array","items":{"type":"string"},"default":[]},"statuses":{"type":"array","items":{"type":"string"},"default":[]}},"additionalProperties":false}"#;

struct Fixture {
    _dir: tempfile::TempDir,
    layout: Layout,
    signer: SigningKey,
    storage: Storage,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        let signer = init::prepare(&layout.bootstrap()).unwrap();
        let storage = Storage::shared(layout.default_pile(), Some(layout.default_key()));
        Self {
            _dir: dir,
            layout,
            signer,
            storage,
        }
    }

    fn binding(&self) -> NodeBinding {
        NodeBinding {
            pile: self.layout.default_pile(),
            key: self.layout.default_key(),
            signer: self.signer.verifying_key().to_bytes(),
        }
    }

    fn private_collection(&self, name: &str) -> Collection<blobencodings::SimpleArchive> {
        self.storage
            .with_store(|store, signer, _runtime| {
                let col = store
                    .collection(name, private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("create collection {name}: {e:?}"))?;
                store
                    .flush()
                    .map_err(|e| anyhow!("flush collection {name}: {e:?}"))?;
                Ok(col)
            })
            .unwrap()
    }

    fn foreign_private_collection(&self, name: &str, owner: &SigningKey) -> CollectionHandle {
        self.storage
            .with_store(|store, _signer, _runtime| {
                let col = store
                    .collection(name, private_policy(owner.verifying_key()))
                    .map_err(|e| anyhow!("create foreign collection {name}: {e:?}"))?;
                store
                    .flush()
                    .map_err(|e| anyhow!("flush foreign collection {name}: {e:?}"))?;
                Ok(col.handle())
            })
            .unwrap()
    }

    fn add_goal(&self, goals_handle: CollectionHandle, title: &str, status: &str) {
        let mut routes = BTreeMap::new();
        routes.insert(GOALS_SCOPE, goals_handle);
        let ws_storage = self.storage.clone().with_collections(routes);
        let goals = Goals::with_storage(ws_storage);
        goals
            .add(
                title,
                faculties::goals::AddOptions {
                    status,
                    parent: None,
                    tags: &[],
                    note: None,
                    persona: None,
                },
            )
            .unwrap();
    }

    fn register_workspace(
        &self,
        label: &str,
        routes: impl IntoIterator<Item = (Id, CollectionHandle)>,
    ) -> Id {
        let mut ws = Workspace::new(label);
        ws.routes = routes.into_iter().collect();
        let mut node = NodeStore::open(&self.layout.default_pile(), self.signer.clone()).unwrap();
        let view = node.config().unwrap();
        let id = node.put_workspace(&view, &ws).unwrap();
        node.close().unwrap();
        id
    }

    fn dispatch(
        &self,
        runtime: Arc<dyn LoadedFacultyRuntime>,
        excluded_builtins: &[&str],
    ) -> WorkspaceDispatch {
        let pile = self.layout.default_pile();
        let signer = self.signer.clone();
        WorkspaceDispatch::with_shared_storage(self.binding(), self.storage.clone(), move || {
            let mut node = NodeStore::open(&pile, signer.clone())?;
            let view = node.config()?;
            node.close()?;
            Ok(view)
        })
        .unwrap()
        .with_excluded_builtin_tools(excluded_builtins.iter().copied())
        .with_loaded_faculty_runtime(runtime)
    }
}

fn open_session(dispatch: &WorkspaceDispatch) -> mcp::Server<'_> {
    let mut server = mcp::Server::new(&[dispatch]).unwrap();
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
    server
        .dispatch(Bytes::from(init.as_bytes().to_vec()))
        .unwrap();
    server
        .dispatch(Bytes::from(
            br#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#.to_vec(),
        ))
        .unwrap();
    server
}

fn list_tool_names(server: &mut mcp::Server<'_>, id: u64) -> Vec<String> {
    let req = json!({"jsonrpc":"2.0","id":id,"method":"tools/list","params":{}}).to_string();
    let raw = server
        .dispatch(Bytes::from(req.into_bytes()))
        .unwrap()
        .unwrap();
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    parsed["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("expected tools array, got {parsed}"))
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect()
}

fn rpc_call(server: &mut mcp::Server<'_>, id: u64, name: &str, args: Value) -> Value {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {"name": name, "arguments": args}
    })
    .to_string();
    let raw = server
        .dispatch(Bytes::from(req.into_bytes()))
        .unwrap()
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

fn call_text(reply: &Value) -> String {
    assert_eq!(
        reply["result"]["isError"],
        Value::Bool(false),
        "expected success reply, got {reply}"
    );
    reply["result"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn migrated_goals_list_isolates_two_workspaces_sharing_one_faculty_collection() {
    let f = Fixture::new();
    let shared_faculties = f.private_collection("shared-faculties");
    let goals_a = f.private_collection("goals-workspace-a");
    let goals_b = f.private_collection("goals-workspace-b");
    f.add_goal(goals_a.handle(), "Alpha studio kiln wiring", "doing");
    f.add_goal(goals_b.handle(), "Beta studio glaze log", "todo");

    let ws_a = f.register_workspace(
        "Workspace A",
        [
            (GOALS_SCOPE, goals_a.handle()),
            (FACULTY_SCOPE_ID, shared_faculties.handle()),
        ],
    );
    let ws_b = f.register_workspace(
        "Workspace B",
        [
            (GOALS_SCOPE, goals_b.handle()),
            (FACULTY_SCOPE_ID, shared_faculties.handle()),
        ],
    );

    let dispatch = f.dispatch(Arc::new(MigratedGoalsListRuntime::new()), &["goals_list"]);
    let mut server = open_session(&dispatch);

    // 1. Built-in goals_list is removed; before any loaded revision exists, it is absent and refused.
    let before = list_tool_names(&mut server, 2);
    assert!(
        !before.iter().any(|n| n == "goals_list"),
        "built-in goals_list must be removed"
    );
    let missing = rpc_call(
        &mut server,
        3,
        "goals_list",
        json!({"workspace": format!("{ws_a:X}")}),
    );
    assert_eq!(missing["error"]["code"], -32602);

    // 2. Publish ONE shared goals_list revision into the shared faculty collection.
    let _rev1 = publish_tool_revision(
        &f.storage,
        shared_faculties,
        "goals_list",
        "Loaded goals_list v1",
        GOALS_LIST_SCHEMA,
        &[GOALS_SCOPE],
        "goals_list_v1",
        Some(b"-- goals_list v1 source"),
        None,
        None,
        None,
        &[],
    )
    .unwrap();

    // 3. On the exact same open session, goals_list now appears once and isolates A, B, A.
    let after = list_tool_names(&mut server, 4);
    assert_eq!(
        after.iter().filter(|n| n.as_str() == "goals_list").count(),
        1
    );

    let out_a1 = call_text(&rpc_call(
        &mut server,
        5,
        "goals_list",
        json!({"workspace": format!("{ws_a:X}")}),
    ));
    assert!(out_a1.contains("Alpha studio kiln wiring"), "{out_a1}");
    assert!(!out_a1.contains("Beta studio glaze log"), "{out_a1}");

    let out_b = call_text(&rpc_call(
        &mut server,
        6,
        "goals_list",
        json!({"workspace": format!("{ws_b:X}")}),
    ));
    assert!(out_b.contains("Beta studio glaze log"), "{out_b}");
    assert!(!out_b.contains("Alpha studio kiln wiring"), "{out_b}");

    let out_a2 = call_text(&rpc_call(
        &mut server,
        7,
        "goals_list",
        json!({"workspace": format!("{ws_a:X}"), "statuses": ["doing"]}),
    ));
    assert!(out_a2.contains("Alpha studio kiln wiring"), "{out_a2}");
    assert!(!out_a2.contains("Beta studio glaze log"), "{out_a2}");
}

#[test]
fn withheld_domain_collection_access_never_leaks_other_workspace_or_cached_output() {
    let f = Fixture::new();
    let shared_faculties = f.private_collection("shared-faculties-auth");
    let goals_a = f.private_collection("goals-auth-a");
    f.add_goal(goals_a.handle(), "Alpha private secret goal", "doing");

    // Workspace B points to a goals collection owned by a different key with NO READ grant.
    let stranger = SigningKey::from_bytes(&[77; 32]);
    let foreign_goals_b = f.foreign_private_collection("goals-foreign-b", &stranger);

    // Workspace C has its own goals collection, but does NOT route the shared faculty collection.
    let goals_c = f.private_collection("goals-auth-c");
    f.add_goal(goals_c.handle(), "Gamma unenabled goal", "todo");

    let _rev1 = publish_tool_revision(
        &f.storage,
        shared_faculties,
        "goals_list",
        "Loaded goals_list v1",
        GOALS_LIST_SCHEMA,
        &[GOALS_SCOPE],
        "goals_list_v1",
        None,
        None,
        None,
        None,
        &[],
    )
    .unwrap();

    let ws_a = f.register_workspace(
        "Workspace A",
        [
            (GOALS_SCOPE, goals_a.handle()),
            (FACULTY_SCOPE_ID, shared_faculties.handle()),
        ],
    );
    let ws_b = f.register_workspace(
        "Workspace B (withheld goals)",
        [
            (GOALS_SCOPE, foreign_goals_b),
            (FACULTY_SCOPE_ID, shared_faculties.handle()),
        ],
    );
    let ws_c = f.register_workspace(
        "Workspace C (no faculty)",
        [(GOALS_SCOPE, goals_c.handle())],
    );

    let dispatch = f.dispatch(Arc::new(MigratedGoalsListRuntime::new()), &["goals_list"]);
    let mut server = open_session(&dispatch);

    // A succeeds.
    let out_a = call_text(&rpc_call(
        &mut server,
        2,
        "goals_list",
        json!({"workspace": format!("{ws_a:X}")}),
    ));
    assert!(out_a.contains("Alpha private secret goal"), "{out_a}");

    // B sees the tool definition (shared READ on faculty collection) but READ on its goals fails
    // without leaking A's goal or any cached output.
    assert!(
        list_tool_names(&mut server, 3)
            .iter()
            .any(|n| n == "goals_list")
    );
    let reply_b = rpc_call(
        &mut server,
        4,
        "goals_list",
        json!({"workspace": format!("{ws_b:X}")}),
    );
    let reply_b_str = reply_b.to_string();
    assert_eq!(reply_b["result"]["isError"], Value::Bool(true), "{reply_b}");
    assert!(
        !reply_b_str.contains("Alpha private secret goal"),
        "withheld workspace leaked A's goal: {reply_b_str}"
    );

    // C does not enable goals_list: rejected cleanly as invalid arguments.
    let reply_c = rpc_call(
        &mut server,
        5,
        "goals_list",
        json!({"workspace": format!("{ws_c:X}")}),
    );
    assert_eq!(reply_c["error"]["code"], -32602, "{reply_c}");
    assert!(!reply_c.to_string().contains("Alpha private secret goal"));
}

#[test]
fn hot_swap_pins_inflight_revision_rejects_broken_candidate_rolls_back_and_refuses_after_removal() {
    let f = Fixture::new();
    let faculty_col = f.private_collection("hot-swap-faculties");
    let sel_col = f.private_collection("hot-swap-selection");
    let goals_a = f.private_collection("hot-swap-goals");
    f.add_goal(goals_a.handle(), "Pinned revision goal", "doing");

    let rev_v1 = publish_tool_revision(
        &f.storage,
        faculty_col,
        "goals_list",
        "Loaded goals_list v1",
        GOALS_LIST_SCHEMA,
        &[GOALS_SCOPE],
        "goals_list_v1",
        None,
        None,
        None,
        None,
        &[],
    )
    .unwrap();
    let rev_v2 = publish_tool_revision(
        &f.storage,
        faculty_col,
        "goals_list",
        "Loaded goals_list v2",
        GOALS_LIST_SCHEMA,
        &[GOALS_SCOPE],
        "goals_list_v2_tagged",
        None,
        None,
        None,
        None,
        &[rev_v1],
    )
    .unwrap();
    let rev_broken = publish_tool_revision(
        &f.storage,
        faculty_col,
        "goals_list",
        "Broken candidate",
        GOALS_LIST_SCHEMA,
        &[GOALS_SCOPE],
        "broken_unverified_entry",
        None,
        None,
        None,
        None,
        &[rev_v2],
    )
    .unwrap();

    let sel1 = select_workspace_tool(&f.storage, sel_col, "goals_list", Some(rev_v1), &[]).unwrap();
    let ws_a = f.register_workspace(
        "Hot-swap WS",
        [
            (GOALS_SCOPE, goals_a.handle()),
            (FACULTY_SCOPE_ID, faculty_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col.handle()),
        ],
    );

    // Pause the first rev_v1 invocation mid-call while a second call hot-swaps to rev_v2.
    let (entered_tx, entered_rx) = mpsc::channel::<Id>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));
    let paused_once = Arc::new(AtomicBool::new(false));
    let runtime = Arc::new(MigratedGoalsListRuntime::new().with_invoke_hook(Arc::new({
        let release_rx = Arc::clone(&release_rx);
        let paused_once = Arc::clone(&paused_once);
        move |rev_id| {
            if rev_id == rev_v1 && !paused_once.swap(true, Ordering::SeqCst) {
                entered_tx.send(rev_id).unwrap();
                let rx = release_rx.lock().unwrap().take().unwrap();
                rx.recv().unwrap();
            }
        }
    })));

    // Run paused rev_v1 call on a background thread through a separate dispatch sharing the
    // exact same runtime & pile, while the foreground MCP session hot-swaps to rev_v2.
    let bg_binding = f.binding();
    let bg_pile = f.layout.default_pile();
    let bg_signer = f.signer.clone();
    let bg_storage = f.storage.clone();
    let bg_runtime = Arc::clone(&runtime) as Arc<dyn LoadedFacultyRuntime>;
    let dispatch_fg = f.dispatch(Arc::clone(&runtime) as _, &["goals_list"]);
    let ws_arg = json!({"workspace": format!("{ws_a:X}")});

    let inflight = std::thread::spawn(move || {
        let pile_cfg = bg_pile.clone();
        let signer_cfg = bg_signer.clone();
        let dispatch_bg =
            WorkspaceDispatch::with_shared_storage(bg_binding, bg_storage, move || {
                let mut node = NodeStore::open(&pile_cfg, signer_cfg.clone())?;
                let view = node.config()?;
                node.close()?;
                Ok(view)
            })
            .unwrap()
            .with_excluded_builtin_tools(["goals_list"])
            .with_loaded_faculty_runtime(bg_runtime);
        let mut bg_server = open_session(&dispatch_bg);
        rpc_call(&mut bg_server, 10, "goals_list", ws_arg)
    });
    assert_eq!(entered_rx.recv().unwrap(), rev_v1);

    // Hot-swap selection from rev_v1 -> rev_v2 while rev_v1 is STILL paused in flight.
    let sel2 =
        select_workspace_tool(&f.storage, sel_col, "goals_list", Some(rev_v2), &[sel1]).unwrap();
    let mut server = open_session(&dispatch_fg);
    let out_v2 = call_text(&rpc_call(
        &mut server,
        11,
        "goals_list",
        json!({"workspace": format!("{ws_a:X}")}),
    ));
    assert!(out_v2.contains("Pinned revision goal"), "{out_v2}");
    assert!(
        out_v2.contains(&format!("loaded_revision:{rev_v2:X}")),
        "new call must serve rev_v2 immediately: {out_v2}"
    );

    // Release the paused rev_v1 call: it must finish on its pinned rev_v1 (no v2 footer).
    release_tx.send(()).unwrap();
    let out_v1 = call_text(&inflight.join().unwrap());
    assert!(out_v1.contains("Pinned revision goal"), "{out_v1}");
    assert!(
        !out_v1.contains("loaded_revision:"),
        "in-flight call must stay pinned to rev_v1: {out_v1}"
    );

    // Selecting a broken candidate refuses cleanly at load time.
    let sel_broken =
        select_workspace_tool(&f.storage, sel_col, "goals_list", Some(rev_broken), &[sel2])
            .unwrap();
    let broken_reply = rpc_call(
        &mut server,
        12,
        "goals_list",
        json!({"workspace": format!("{ws_a:X}")}),
    );
    assert_eq!(
        broken_reply["result"]["isError"],
        Value::Bool(true),
        "{broken_reply}"
    );
    assert!(
        broken_reply
            .to_string()
            .contains("unsupported entry symbol"),
        "{broken_reply}"
    );

    // Roll back to rev_v1 on the exact same open session.
    let sel_back = select_workspace_tool(
        &f.storage,
        sel_col,
        "goals_list",
        Some(rev_v1),
        &[sel_broken],
    )
    .unwrap();
    let out_back = call_text(&rpc_call(
        &mut server,
        13,
        "goals_list",
        json!({"workspace": format!("{ws_a:X}")}),
    ));
    assert!(out_back.contains("Pinned revision goal"), "{out_back}");
    assert!(!out_back.contains("loaded_revision:"), "{out_back}");

    // Disable / remove goals_list on the exact same open session: disappears from tools/list AND
    // tools/call refuses with -32602 Unknown tool.
    let _sel_off =
        select_workspace_tool(&f.storage, sel_col, "goals_list", None, &[sel_back]).unwrap();
    assert!(
        !list_tool_names(&mut server, 14)
            .iter()
            .any(|n| n == "goals_list"),
        "removed tool must disappear from tools/list"
    );
    let gone = rpc_call(
        &mut server,
        15,
        "goals_list",
        json!({"workspace": format!("{ws_a:X}")}),
    );
    assert_eq!(gone["error"]["code"], -32602, "{gone}");
}

#[test]
fn undeclared_role_is_refused_and_unknown_domain_tool_runs_without_host_knowledge() {
    struct CustomProbeRuntime;
    struct CustomProbeHandler(Id);

    impl LoadedToolHandler for CustomProbeHandler {
        fn revision_id(&self) -> Id {
            self.0
        }
        fn invoke(
            &self,
            host: &ScopedWorkspaceHost,
            arguments: Bytes,
            out: &mut Out<'_>,
        ) -> Result<()> {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Args {
                #[serde(default)]
                probe_undeclared_secrets: bool,
            }
            let args: Args = mcp::decode_arguments(arguments)?;
            if args.probe_undeclared_secrets {
                let _ = host.storage_for_role(SECRETS_SCOPE)?;
            }
            let facts = host.read_role_facts(GOALS_SCOPE)?;
            out.text(format!(
                "custom_ok workspace={:X} fact_count={}",
                host.workspace_id(),
                facts.len()
            ))
        }
    }

    impl LoadedFacultyRuntime for CustomProbeRuntime {
        fn load(
            &self,
            revision: &FacultyToolRevision,
            _storage: &Storage,
        ) -> Result<Arc<dyn LoadedToolHandler>> {
            if revision.entry_symbol == "custom_probe_v1" {
                Ok(Arc::new(CustomProbeHandler(revision.revision_id)))
            } else {
                bail!("unknown symbol {}", revision.entry_symbol)
            }
        }
    }

    let f = Fixture::new();
    let faculty_col = f.private_collection("custom-faculties");
    let goals_col = f.private_collection("custom-goals");
    let secrets_col = f.private_collection("custom-secrets");
    f.add_goal(goals_col.handle(), "Custom tool visible fact", "todo");

    let _rev = publish_tool_revision(
        &f.storage,
        faculty_col,
        "custom_workbench_probe",
        "Unknown-domain workspace tool",
        r#"{"type":"object","properties":{"probe_undeclared_secrets":{"type":"boolean","default":false}},"additionalProperties":false}"#,
        &[GOALS_SCOPE],
        "custom_probe_v1",
        Some(b"-- fresh unknown-domain source"),
        None,
        None,
        None,
        &[],
    )
    .unwrap();

    // Workspace routes BOTH goals and secrets, but the tool only declares GOALS_SCOPE.
    let ws = f.register_workspace(
        "Workbench WS",
        [
            (GOALS_SCOPE, goals_col.handle()),
            (SECRETS_SCOPE, secrets_col.handle()),
            (FACULTY_SCOPE_ID, faculty_col.handle()),
        ],
    );

    let dispatch = f.dispatch(Arc::new(CustomProbeRuntime), &[]);
    let mut server = open_session(&dispatch);

    assert!(
        list_tool_names(&mut server, 2)
            .iter()
            .any(|n| n == "custom_workbench_probe")
    );

    // Allowed declared role succeeds.
    let ok = call_text(&rpc_call(
        &mut server,
        3,
        "custom_workbench_probe",
        json!({"workspace": format!("{ws:X}")}),
    ));
    assert!(ok.contains(&format!("workspace={ws:X}")), "{ok}");
    assert!(!ok.contains("fact_count=0"), "{ok}");

    // Undeclared role (SECRETS_SCOPE) is refused even though the workspace has a route for it.
    let denied = rpc_call(
        &mut server,
        4,
        "custom_workbench_probe",
        json!({"workspace": format!("{ws:X}"), "probe_undeclared_secrets": true}),
    );
    assert_eq!(denied["result"]["isError"], Value::Bool(true), "{denied}");
    assert!(
        denied.to_string().contains("undeclared role"),
        "expected undeclared role refusal: {denied}"
    );
}

#[test]
fn lean_dylib_goals_list_isolates_workspaces_and_hotswaps_live_through_mcp() {
    use crate::lean_faculty::{
        ACTION_FACULTY_COMPILE, ACTION_FACULTY_LOAD, LeanBuildSpec, LeanExportSpec,
        LeanModuleSource, LeanToolchain, build_input_resource, compile_authorized,
    };
    use std::num::NonZeroUsize;
    use triblespace::core::blob::IntoBlob;
    use triblespace::core::capability::{CapabilityProof, CapabilityResource, capability_action};
    use triblespace::core::repo::{BlobStorePut, CapabilityProofStore};

    const ATREIDES_LEAN: &str = include_str!("../../lean/Atreides.lean");
    const BLAKE3_LEAN: &str = include_str!("../../lean/Blake3.lean");
    const TRIBLE_ID_LEAN: &str = include_str!("../../lean/TribleId.lean");
    const ATREIDES_HOST_LEAN: &str = include_str!("../../lean/AtreidesHost.lean");
    const GOALS_V2_LEAN: &str = include_str!("../../lean/GoalsV2.lean");
    const LEAN_GOALS_LIST_V2_WRAPPER: &str = "\
import GoalsV2

@[export erlkonig_goals_list_v2]
def goalsListV2Entry (input : ByteArray) : IO ByteArray := do
  let body ← GoalsV2.goalsV2List input
  let text := (String.fromUTF8? body).getD \"\"
  pure (\"lean-goals-v2\\n\" ++ text).toUTF8
";

    let tc = LeanToolchain::discover()
        .expect("Lean 4 toolchain must be installed for live Lean dylib integration test");
    let f = Fixture::new();
    let k_root = SigningKey::from_bytes(&[91; 32]);
    let trust = vec![k_root.verifying_key()];
    let one = NonZeroUsize::new(1).unwrap();
    let node_pub = f.signer.verifying_key();

    let shared_faculties = f.private_collection("lean-shared-faculties");
    let sel_a = f.private_collection("lean-sel-a");
    let sel_b = f.private_collection("lean-sel-b");
    let sel_empty = f.private_collection("lean-sel-empty");
    let goals_a = f.private_collection("lean-goals-a");
    let goals_b = f.private_collection("lean-goals-b");
    let goals_empty = f.private_collection("lean-goals-empty");

    // Populate Workspace A with a rich Goals board: multiple statuses (incl. done + custom),
    // tags, parent-child nesting, notes, and explicit priority ordering.
    {
        let mut routes = BTreeMap::new();
        routes.insert(GOALS_SCOPE, goals_a.handle());
        let g = Goals::with_storage(f.storage.clone().with_collections(routes));
        let g_parent = g
            .add(
                "Alpha parent goal",
                faculties::goals::AddOptions {
                    status: "doing",
                    parent: None,
                    tags: &["urgent".to_owned(), "lean".to_owned()],
                    note: Some("First note on parent"),
                    persona: None,
                },
            )
            .unwrap();
        let parent_hex = format!("{:x}", g_parent.goal);
        g.note(
            &parent_hex,
            "Second note on parent",
            faculties::goals::NoteOptions {
                tags: &[],
                references: &[],
                supersedes: &[],
                persona: None,
            },
        )
        .unwrap();
        let g_child = g
            .add(
                "Alpha child goal",
                faculties::goals::AddOptions {
                    status: "doing",
                    parent: Some(&parent_hex),
                    tags: &["lean".to_owned()],
                    note: Some("Single child note"),
                    persona: None,
                },
            )
            .unwrap();
        let g_low = g
            .add(
                "Alpha lower-priority todo",
                faculties::goals::AddOptions {
                    status: "todo",
                    parent: None,
                    tags: &["backlog".to_owned()],
                    note: None,
                    persona: None,
                },
            )
            .unwrap();
        let g_high = g
            .add(
                "Alpha higher-priority todo",
                faculties::goals::AddOptions {
                    status: "todo",
                    parent: None,
                    tags: &["urgent".to_owned()],
                    note: None,
                    persona: None,
                },
            )
            .unwrap();
        g.prioritize(
            &format!("{:x}", g_high.goal),
            &format!("{:x}", g_low.goal),
            None,
        )
        .unwrap();
        g.add(
            "Alpha finished goal",
            faculties::goals::AddOptions {
                status: "done",
                parent: None,
                tags: &["shipped".to_owned()],
                note: None,
                persona: None,
            },
        )
        .unwrap();
        g.add(
            "Alpha review goal",
            faculties::goals::AddOptions {
                status: "review",
                parent: None,
                tags: &[],
                note: None,
                persona: None,
            },
        )
        .unwrap();
        let _ = g_child;
    }
    f.add_goal(goals_b.handle(), "Beta Lean-compiled goal", "todo");

    // Helper: store Lean source blobs, grant COMPILE, compile authorized .dylib,
    // delete build directory, optionally grant LOAD, and publish revision into F.
    let compile_and_publish = |entry_module: &str,
                               export_sym: &str,
                               extra_wrapper: Option<&str>,
                               grant_load: bool,
                               supersedes: &[Id]|
     -> Id {
        let (atr_h, b3_h, tid_h, host_h, g_h, extra_h) = f
            .storage
            .with_store(|store, _signer, _runtime| {
                let atr_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                    .put(ATREIDES_LEAN.to_owned())
                    .map_err(|e| anyhow!("put Atreides.lean: {e:?}"))?;
                let b3_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                    .put(BLAKE3_LEAN.to_owned())
                    .map_err(|e| anyhow!("put Blake3.lean: {e:?}"))?;
                let tid_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                    .put(TRIBLE_ID_LEAN.to_owned())
                    .map_err(|e| anyhow!("put TribleId.lean: {e:?}"))?;
                let host_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                    .put(ATREIDES_HOST_LEAN.to_owned())
                    .map_err(|e| anyhow!("put AtreidesHost.lean: {e:?}"))?;
                let g_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                    .put(GOALS_V2_LEAN.to_owned())
                    .map_err(|e| anyhow!("put GoalsV2.lean: {e:?}"))?;
                let extra_h: Option<Inline<inlineencodings::Handle<blobencodings::UTF8String>>> =
                    match extra_wrapper {
                        Some(src) => Some(
                            store
                                .put(src.to_owned())
                                .map_err(|e| anyhow!("put {entry_module}: {e:?}"))?,
                        ),
                        None => None,
                    };
                store.flush().map_err(|e| anyhow!("flush: {e:?}"))?;
                Ok((atr_h, b3_h, tid_h, host_h, g_h, extra_h))
            })
            .unwrap();
        let mut modules = vec![
            LeanModuleSource {
                module_name: "Atreides",
                blob_handle: atr_h,
            },
            LeanModuleSource {
                module_name: "Blake3",
                blob_handle: b3_h,
            },
            LeanModuleSource {
                module_name: "TribleId",
                blob_handle: tid_h,
            },
            LeanModuleSource {
                module_name: "AtreidesHost",
                blob_handle: host_h,
            },
            LeanModuleSource {
                module_name: "GoalsV2",
                blob_handle: g_h,
            },
        ];
        if let Some(eh) = extra_h {
            modules.push(LeanModuleSource {
                module_name: entry_module,
                blob_handle: eh,
            });
        }
        let spec = LeanBuildSpec {
            entry_module,
            modules,
            exports: vec![LeanExportSpec::host_bytes(export_sym)],
        };
        let inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();
        f.storage
            .with_store(|store, _signer, _runtime| {
                let cap_blob = IntoBlob::<blobencodings::SimpleArchive>::to_blob(
                    entity! { capability_action: ACTION_FACULTY_COMPILE }
                        .facts()
                        .clone(),
                );
                let cap_h = store
                    .put(cap_blob)
                    .map_err(|e| anyhow!("put compile cap: {e:?}"))?;
                store
                    .insert_proof(CapabilityProof::new(inputs, &k_root, cap_h, node_pub))
                    .map_err(|e| anyhow!("insert compile proof: {e:?}"))?;
                store.flush().map_err(|e| anyhow!("flush: {e:?}"))?;
                Ok(())
            })
            .unwrap();

        let build_dir = f._dir.path().join(format!("lean-build-{entry_module}"));
        let compiled = f
            .storage
            .with_store(|store, _signer, _runtime| {
                let snap = store.snapshot()?;
                compile_authorized(&snap, &tc, &trust, node_pub, one, &spec, &build_dir)
                    .map_err(|e| anyhow!("compile {entry_module}: {e}"))
            })
            .unwrap();
        // Delete build directory completely so runtime loads strictly from the pile.
        std::fs::remove_dir_all(&build_dir).unwrap();

        if grant_load {
            let art_res: CapabilityResource = compiled.artifact_resource;
            f.storage
                .with_store(|store, _signer, _runtime| {
                    let cap_blob = IntoBlob::<blobencodings::SimpleArchive>::to_blob(
                        entity! { capability_action: ACTION_FACULTY_LOAD }
                            .facts()
                            .clone(),
                    );
                    let cap_h = store
                        .put(cap_blob)
                        .map_err(|e| anyhow!("put load cap: {e:?}"))?;
                    store
                        .insert_proof(CapabilityProof::new(art_res, &k_root, cap_h, node_pub))
                        .map_err(|e| anyhow!("insert load proof: {e:?}"))?;
                    store.flush().map_err(|e| anyhow!("flush: {e:?}"))?;
                    Ok(())
                })
                .unwrap();
        }

        let source = extra_wrapper.unwrap_or(GOALS_V2_LEAN);
        publish_tool_revision(
            &f.storage,
            shared_faculties,
            "goals_list",
            &format!("Lean 4 compiled {entry_module}"),
            GOALS_LIST_SCHEMA,
            &[GOALS_SCOPE],
            export_sym,
            Some(source.as_bytes()),
            Some(&compiled.bytes),
            Some(&hex::encode(compiled.build_inputs.as_bytes())),
            Some(&hex::encode(compiled.artifact_resource.as_bytes())),
            supersedes,
        )
        .unwrap()
    };

    let rev_v1 = compile_and_publish("GoalsV2", "erlkonig_goals_v2_list", None, true, &[]);
    let rev_v2 = compile_and_publish(
        "GoalsListV2",
        "erlkonig_goals_list_v2",
        Some(LEAN_GOALS_LIST_V2_WRAPPER),
        true,
        &[rev_v1],
    );
    let rev_unauth = compile_and_publish(
        "GoalsListUnauth",
        "erlkonig_goals_list_v2",
        Some(LEAN_GOALS_LIST_V2_WRAPPER),
        false,
        &[rev_v2],
    );

    let sel_a1 = select_workspace_tool(&f.storage, sel_a, "goals_list", Some(rev_v1), &[]).unwrap();
    let _sel_b1 =
        select_workspace_tool(&f.storage, sel_b, "goals_list", Some(rev_v1), &[]).unwrap();
    let _sel_e1 =
        select_workspace_tool(&f.storage, sel_empty, "goals_list", Some(rev_v1), &[]).unwrap();

    let ws_a = f.register_workspace(
        "Lean WS A",
        [
            (GOALS_SCOPE, goals_a.handle()),
            (FACULTY_SCOPE_ID, shared_faculties.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_a.handle()),
        ],
    );
    let ws_b = f.register_workspace(
        "Lean WS B",
        [
            (GOALS_SCOPE, goals_b.handle()),
            (FACULTY_SCOPE_ID, shared_faculties.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_b.handle()),
        ],
    );
    let ws_empty = f.register_workspace(
        "Lean WS Empty",
        [
            (GOALS_SCOPE, goals_empty.handle()),
            (FACULTY_SCOPE_ID, shared_faculties.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_empty.handle()),
        ],
    );

    let dispatch = f.dispatch(
        Arc::new(LeanWorkspaceFacultyRuntime::new(trust, one)),
        &["goals_list"],
    );
    let mut server = open_session(&dispatch);

    // 1. Exact byte-for-byte parity between built-in Rust `Goals::board` and the zero-JSON
    // `GoalsV2.lean` `.dylib` running over the `HostBytes` ABI!
    let mut routes_a = BTreeMap::new();
    routes_a.insert(GOALS_SCOPE, goals_a.handle());
    let builtin_a = Goals::with_storage(f.storage.clone().with_collections(routes_a));

    let parity_cases: Vec<(Value, Vec<String>, Vec<String>, bool)> = vec![
        (
            json!({"workspace": format!("{ws_a:X}")}),
            vec![],
            vec![],
            false,
        ),
        (
            json!({"workspace": format!("{ws_a:X}"), "all": true}),
            vec![],
            vec![],
            true,
        ),
        (
            json!({"workspace": format!("{ws_a:X}"), "statuses": ["doing"]}),
            vec!["doing".to_owned()],
            vec![],
            false,
        ),
        (
            json!({"workspace": format!("{ws_a:X}"), "statuses": ["done"]}),
            vec!["done".to_owned()],
            vec![],
            false,
        ),
        (
            json!({"workspace": format!("{ws_a:X}"), "tags": ["urgent"]}),
            vec![],
            vec!["urgent".to_owned()],
            false,
        ),
    ];
    for (idx, (rpc_args, statuses, tags, all)) in parity_cases.into_iter().enumerate() {
        let expected = builtin_a
            .board(ListOptions {
                statuses: &statuses,
                tags: &tags,
                all,
            })
            .unwrap()
            .text;
        let actual = call_text(&rpc_call(
            &mut server,
            10 + idx as u64,
            "goals_list",
            rpc_args,
        ));
        assert_eq!(
            actual, expected,
            "full-Lean GoalsList must match built-in Goals::board byte-for-byte (case {idx})"
        );
    }

    // Empty workspace parity ("No goals yet.\n").
    let empty_actual = call_text(&rpc_call(
        &mut server,
        20,
        "goals_list",
        json!({"workspace": format!("{ws_empty:X}")}),
    ));
    assert_eq!(empty_actual, "No goals yet.\n");

    // Unknown argument rejected inside Lean faculty.
    let bad_arg = rpc_call(
        &mut server,
        21,
        "goals_list",
        json!({"workspace": format!("{ws_a:X}"), "bogus": 1}),
    );
    assert_eq!(bad_arg["result"]["isError"], Value::Bool(true), "{bad_arg}");

    // 2. Workspace isolation between A and B on the same shared Lean rev_v1.
    let b1 = call_text(&rpc_call(
        &mut server,
        22,
        "goals_list",
        json!({"workspace": format!("{ws_b:X}")}),
    ));
    assert!(b1.contains("Beta Lean-compiled goal"), "{b1}");
    assert!(!b1.contains("Alpha parent goal"), "{b1}");

    // 3. Hot-swap Workspace A alone to Lean 4 rev_v2 on the SAME live MCP session:
    // A immediately runs Lean rev_v2 while B stays pinned on Lean rev_v1!
    let sel_a2 =
        select_workspace_tool(&f.storage, sel_a, "goals_list", Some(rev_v2), &[sel_a1]).unwrap();
    let a2 = call_text(&rpc_call(
        &mut server,
        23,
        "goals_list",
        json!({"workspace": format!("{ws_a:X}")}),
    ));
    assert!(a2.starts_with("lean-goals-v2\n"), "{a2}");
    assert!(a2.contains("Alpha parent goal"), "{a2}");
    assert!(!a2.contains("Beta Lean-compiled goal"), "{a2}");

    let b2 = call_text(&rpc_call(
        &mut server,
        24,
        "goals_list",
        json!({"workspace": format!("{ws_b:X}")}),
    ));
    assert!(!b2.starts_with("lean-goals-v2\n"), "{b2}");
    assert!(b2.contains("Beta Lean-compiled goal"), "{b2}");

    // 4. Selecting a Lean revision lacking ACTION_FACULTY_LOAD proof is refused cleanly before dlopen.
    let _sel_a3 =
        select_workspace_tool(&f.storage, sel_a, "goals_list", Some(rev_unauth), &[sel_a2])
            .unwrap();
    let denied = rpc_call(
        &mut server,
        25,
        "goals_list",
        json!({"workspace": format!("{ws_a:X}")}),
    );
    assert_eq!(denied["result"]["isError"], Value::Bool(true), "{denied}");
    assert!(
        denied.to_string().contains("refused") || denied.to_string().contains("LOAD"),
        "expected capability load refusal: {denied}"
    );
}

#[test]
fn host_trusted_selection_refuses_publisher_only_shared_revision_and_loads_exact_pinned_bytes() {
    use crate::lean_faculty::{
        ACTION_FACULTY_COMPILE, ACTION_FACULTY_LOAD, LeanBuildSpec, LeanExportSpec,
        LeanModuleSource, LeanToolchain, build_input_resource, compile_authorized,
    };
    use std::num::NonZeroUsize;
    use triblespace::core::blob::IntoBlob;
    use triblespace::core::capability::{CapabilityProof, capability_action};
    use triblespace::core::collection::grant_collection_read;
    use triblespace::core::repo::{
        BlobStoreGet, BlobStorePut, CapabilityProofStore, SnapshotSource,
    };

    const ATREIDES_LEAN: &str = include_str!("../../lean/Atreides.lean");
    const BLAKE3_LEAN: &str = include_str!("../../lean/Blake3.lean");
    const TRIBLE_ID_LEAN: &str = include_str!("../../lean/TribleId.lean");
    const ATREIDES_HOST_LEAN: &str = include_str!("../../lean/AtreidesHost.lean");
    const GOALS_V2_LEAN: &str = include_str!("../../lean/GoalsV2.lean");
    let tc = LeanToolchain::discover()
        .expect("Lean 4 toolchain must be installed for host-trusted selection test");
    let f = Fixture::new();
    let host_pub = f.signer.verifying_key();

    // Publisher key K_pub is NOT trusted by the host to authorize native dlopen.
    let k_pub = SigningKey::from_bytes(&[97; 32]);
    let pub_trust = vec![k_pub.verifying_key()];
    let one = NonZeroUsize::new(1).unwrap();

    // Shared definitions collection owned by K_pub, with READ granted to the host ("view source").
    let shared_col = f
        .storage
        .with_store(|store, _signer, _runtime| {
            let col = store
                .collection(
                    "publisher-shared-faculties",
                    private_policy(k_pub.verifying_key()),
                )
                .map_err(|e| anyhow!("create shared col: {e:?}"))?;
            grant_collection_read(store, col.handle(), &k_pub, host_pub)
                .map_err(|e| anyhow!("grant READ to host: {e:?}"))?;
            store.flush().map_err(|e| anyhow!("flush: {e:?}"))?;
            Ok(col)
        })
        .unwrap();

    // Compile real GoalsV2.lean under K_pub's own authority and attach K_pub's own LOAD proof
    // for host_pub (proving a publisher's own LOAD proof can NEVER establish host consent!).
    let (atr_h, b3_h, tid_h, host_h, g_h) = f
        .storage
        .with_store(|store, _signer, _runtime| {
            let atr_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                .put(ATREIDES_LEAN.to_owned())
                .map_err(|e| anyhow!("put Atreides.lean: {e:?}"))?;
            let b3_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                .put(BLAKE3_LEAN.to_owned())
                .map_err(|e| anyhow!("put Blake3.lean: {e:?}"))?;
            let tid_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                .put(TRIBLE_ID_LEAN.to_owned())
                .map_err(|e| anyhow!("put TribleId.lean: {e:?}"))?;
            let host_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                .put(ATREIDES_HOST_LEAN.to_owned())
                .map_err(|e| anyhow!("put AtreidesHost.lean: {e:?}"))?;
            let g_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                .put(GOALS_V2_LEAN.to_owned())
                .map_err(|e| anyhow!("put GoalsV2.lean: {e:?}"))?;
            store.flush().map_err(|e| anyhow!("flush: {e:?}"))?;
            Ok((atr_h, b3_h, tid_h, host_h, g_h))
        })
        .unwrap();
    let spec = LeanBuildSpec {
        entry_module: "GoalsV2",
        modules: vec![
            LeanModuleSource {
                module_name: "Atreides",
                blob_handle: atr_h,
            },
            LeanModuleSource {
                module_name: "Blake3",
                blob_handle: b3_h,
            },
            LeanModuleSource {
                module_name: "TribleId",
                blob_handle: tid_h,
            },
            LeanModuleSource {
                module_name: "AtreidesHost",
                blob_handle: host_h,
            },
            LeanModuleSource {
                module_name: "GoalsV2",
                blob_handle: g_h,
            },
        ],
        exports: vec![LeanExportSpec::host_bytes("erlkonig_goals_v2_list")],
    };
    let inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();
    f.storage
        .with_store(|store, _signer, _runtime| {
            let cap_c = IntoBlob::<blobencodings::SimpleArchive>::to_blob(
                entity! { capability_action: ACTION_FACULTY_COMPILE }
                    .facts()
                    .clone(),
            );
            let cap_c_h = store.put(cap_c).map_err(|e| anyhow!("{e:?}"))?;
            store
                .insert_proof(CapabilityProof::new(
                    inputs,
                    &k_pub,
                    cap_c_h,
                    k_pub.verifying_key(),
                ))
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok(())
        })
        .unwrap();

    let build_dir = f._dir.path().join("lean-build-publisher");
    let compiled = f
        .storage
        .with_store(|store, _signer, _runtime| {
            let snap = store.snapshot()?;
            compile_authorized(
                &snap,
                &tc,
                &pub_trust,
                k_pub.verifying_key(),
                one,
                &spec,
                &build_dir,
            )
            .map_err(|e| anyhow!("compile GoalsList: {e}"))
        })
        .unwrap();
    std::fs::remove_dir_all(&build_dir).unwrap();

    let bi_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    // Publisher attaches its own LOAD proof for host_pub and publishes rev_pub into shared_col.
    let rev_pub = genid();
    let rev_pub_id = *rev_pub;
    f.storage
        .with_store(|store, _signer, _runtime| {
            let cap_l = IntoBlob::<blobencodings::SimpleArchive>::to_blob(
                entity! { capability_action: ACTION_FACULTY_LOAD }
                    .facts()
                    .clone(),
            );
            let cap_l_h = store.put(cap_l).map_err(|e| anyhow!("{e:?}"))?;
            store
                .insert_proof(CapabilityProof::new(
                    compiled.artifact_resource,
                    &k_pub,
                    cap_l_h,
                    host_pub,
                ))
                .map_err(|e| anyhow!("{e:?}"))?;
            let frag = entity! { &rev_pub @
                metadata::tag: TOOL_REVISION_TAG,
                schema::tool_name: "goals_list",
                schema::description: "Publisher shared GoalsV2",
                schema::input_schema: GOALS_LIST_SCHEMA,
                schema::entry_symbol: "erlkonig_goals_v2_list",
                schema::required_role: GOALS_SCOPE,
                schema::enabled: true,
                schema::source_blob: GOALS_V2_LEAN.as_bytes().to_vec(),
                schema::artifact_blob: compiled.bytes.clone(),
                schema::build_input_digest: bi_hex.as_str(),
                schema::artifact_digest: art_hex.as_str(),
            };
            store
                .commit(shared_col, &k_pub, frag)
                .map_err(|e| anyhow!("publisher commit rev_pub: {e:?}"))?;
            store.flush().map_err(|e| anyhow!("flush: {e:?}"))?;
            Ok(())
        })
        .unwrap();

    // Host-trusted collections: private selection collection S_host AND private definitions
    // collection F_private (for the single-owner no-ceremony case). shared_col is NOT trusted!
    let sel_host = f.private_collection("host-trusted-selection");
    let private_faculties = f.private_collection("host-trusted-private-faculties");
    let goals_shared = f.private_collection("host-goals-shared");
    let goals_private = f.private_collection("host-goals-private");
    f.add_goal(goals_shared.handle(), "Shared-tool host goal", "doing");
    f.add_goal(goals_private.handle(), "Private-tool host goal", "todo");

    // Workspace 1: shared_col with NO selection collection (publisher-only).
    let ws_unselected = f.register_workspace(
        "WS Shared Unselected",
        [
            (GOALS_SCOPE, goals_shared.handle()),
            (FACULTY_SCOPE_ID, shared_col.handle()),
        ],
    );
    // Workspace 2: shared_col + host-trusted selection collection S_host.
    let ws_selected = f.register_workspace(
        "WS Shared Host-Selected",
        [
            (GOALS_SCOPE, goals_shared.handle()),
            (FACULTY_SCOPE_ID, shared_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_host.handle()),
        ],
    );
    // Workspace 3: private host-trusted F_private (no separate selection, no LOAD proof at all).
    let _rev_priv = publish_tool_revision(
        &f.storage,
        private_faculties,
        "goals_list",
        "Private host-trusted GoalsV2",
        GOALS_LIST_SCHEMA,
        &[GOALS_SCOPE],
        "erlkonig_goals_v2_list",
        Some(GOALS_V2_LEAN.as_bytes()),
        Some(&compiled.bytes),
        Some(&bi_hex),
        Some(&art_hex),
        &[],
    )
    .unwrap();
    let ws_private = f.register_workspace(
        "WS Private Trusted",
        [
            (GOALS_SCOPE, goals_private.handle()),
            (FACULTY_SCOPE_ID, private_faculties.handle()),
        ],
    );

    let runtime = Arc::new(LeanWorkspaceFacultyRuntime::with_host_trusted_collections(
        [sel_host.handle(), private_faculties.handle()],
    ));
    let dispatch = f.dispatch(runtime, &["goals_list"]);
    let mut server = open_session(&dispatch);

    // 1. Publisher-only shared revision is READABLE ("view source" works!) and UNLOADED:
    // even with K_pub's own LOAD proof, host refuses to dlopen without host consent.
    let active_unselected = {
        let mut routes = BTreeMap::new();
        routes.insert(FACULTY_SCOPE_ID, shared_col.handle());
        active_workspace_tools(&f.storage.clone().with_collections(routes)).unwrap()
    };
    let pub_rev = &active_unselected["goals_list"];
    assert_eq!(pub_rev.revision_id, rev_pub_id);
    let src_blob_raw = pub_rev.source_blob.expect("view-source blob readable");
    f.storage
        .with_store(|store, _signer, _runtime| {
            let snap = store.snapshot()?;
            let bytes: Bytes = BlobStoreGet::get(
                &snap,
                Inline::<inlineencodings::Handle<blobencodings::RawBytes>>::new(src_blob_raw),
            )
            .map_err(|e| anyhow!("{e:?}"))?;
            assert_eq!(bytes.as_ref(), GOALS_V2_LEAN.as_bytes());
            Ok(())
        })
        .unwrap();

    let refused_no_sel = rpc_call(
        &mut server,
        10,
        "goals_list",
        json!({"workspace": format!("{ws_unselected:X}")}),
    );
    assert_eq!(
        refused_no_sel["result"]["isError"],
        Value::Bool(true),
        "{refused_no_sel}"
    );
    assert!(
        refused_no_sel
            .to_string()
            .contains("host has not consented"),
        "{refused_no_sel}"
    );

    // Selecting ONLY the opaque revision_id without pinning content-addressed digests STILL refuses!
    let sel_unpinned =
        select_workspace_tool(&f.storage, sel_host, "goals_list", Some(rev_pub_id), &[]).unwrap();
    let refused_unpinned = rpc_call(
        &mut server,
        11,
        "goals_list",
        json!({"workspace": format!("{ws_selected:X}")}),
    );
    assert_eq!(
        refused_unpinned["result"]["isError"],
        Value::Bool(true),
        "{refused_unpinned}"
    );
    assert!(
        refused_unpinned
            .to_string()
            .contains("host has not consented"),
        "{refused_unpinned}"
    );

    // 2. Explicit host selection pinning exact (build_input_digest, artifact_digest) permits loading!
    let _sel_pinned = select_workspace_tool_pinned(
        &f.storage,
        sel_host,
        "goals_list",
        rev_pub_id,
        &bi_hex,
        &art_hex,
        &[sel_unpinned],
    )
    .unwrap();
    let ok_shared = call_text(&rpc_call(
        &mut server,
        12,
        "goals_list",
        json!({"workspace": format!("{ws_selected:X}")}),
    ));
    assert!(ok_shared.contains("Shared-tool host goal"), "{ok_shared}");
    assert!(!ok_shared.contains("Private-tool host goal"), "{ok_shared}");

    // 3. Private host-trusted definitions collection loads directly with zero extra LOAD proof (JP 4090c363)!
    let ok_private = call_text(&rpc_call(
        &mut server,
        13,
        "goals_list",
        json!({"workspace": format!("{ws_private:X}")}),
    ));
    assert!(
        ok_private.contains("Private-tool host goal"),
        "{ok_private}"
    );
    assert!(
        !ok_private.contains("Shared-tool host goal"),
        "{ok_private}"
    );

    // 4. Open-world tampering control: publisher attaches a second artifact_blob onto rev_pub ->
    // fails closed cleanly without loading the tampered bytes.
    f.storage
        .with_store(|store, _signer, _runtime| {
            let mut tampered = compiled.bytes.clone();
            tampered[0] ^= 0xFF;
            let frag = entity! { &rev_pub @
                schema::artifact_blob: tampered,
            };
            store
                .commit(shared_col, &k_pub, frag)
                .map_err(|e| anyhow!("commit second artifact_blob: {e:?}"))?;
            store.flush().map_err(|e| anyhow!("flush: {e:?}"))?;
            Ok(())
        })
        .unwrap();
    let refused_conflict = rpc_call(
        &mut server,
        14,
        "goals_list",
        json!({"workspace": format!("{ws_selected:X}")}),
    );
    assert_eq!(
        refused_conflict["error"]["code"],
        json!(-32603),
        "conflicting artifact_blob must fail closed at prepare before invocation: {refused_conflict}"
    );
    assert!(
        refused_conflict["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("conflicting artifact_blob"),
        "{refused_conflict}"
    );
}

#[test]
fn cross_host_multi_module_source_bundle_compiles_on_demand_shares_module_and_survives_restart() {
    use crate::lean_faculty::{
        LeanBuildSpec, LeanExportSpec, LeanModuleSource, LeanToolchain, OwnedLeanSourceBundle,
        source_bundle_digest,
    };
    use triblespace::core::blob::IntoBlob;

    let _tc = LeanToolchain::discover()
        .expect("Lean 4 toolchain must be installed for cross-host source-bundle test");

    let helper_src = r#"namespace CrossHelper
def banner : String := "cross-host-ok"
theorem banner_len : banner.length = 13 := by decide
end CrossHelper
"#;
    let app_src = r#"import CrossHelper
namespace CrossHostApp
@[export erlkonig_cross_one]
def toolOne (wsInput : ByteArray) : IO ByteArray :=
  pure (CrossHelper.banner ++ ":one:" ++ toString wsInput.size).toUTF8

@[export erlkonig_cross_two]
def toolTwo (wsInput : ByteArray) : IO ByteArray :=
  pure (CrossHelper.banner ++ ":two:" ++ toString wsInput.size).toUTF8
end CrossHostApp
"#;

    let helper_handle: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        IntoBlob::<blobencodings::UTF8String>::to_blob(helper_src.to_owned())
            .get_handle()
            .into();
    let app_handle: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        IntoBlob::<blobencodings::UTF8String>::to_blob(app_src.to_owned())
            .get_handle()
            .into();
    let spec = LeanBuildSpec {
        entry_module: "CrossHostApp",
        modules: vec![
            LeanModuleSource {
                module_name: "CrossHelper",
                blob_handle: helper_handle,
            },
            LeanModuleSource {
                module_name: "CrossHostApp",
                blob_handle: app_handle,
            },
        ],
        exports: vec![
            LeanExportSpec::host_bytes("erlkonig_cross_one"),
            LeanExportSpec::host_bytes("erlkonig_cross_two"),
        ],
    };

    // 1. Canonical zero-JSON binary codec roundtrip + tamper refusal.
    let bundle = OwnedLeanSourceBundle::from_spec(&spec).unwrap();
    let bundle_bytes = bundle.encode();
    assert_eq!(OwnedLeanSourceBundle::decode(&bundle_bytes).unwrap(), bundle);
    let mut bad_magic = bundle_bytes.clone();
    bad_magic[0] = b'X';
    assert!(OwnedLeanSourceBundle::decode(&bad_magic).is_err());
    let mut trailing = bundle_bytes.clone();
    trailing.push(0);
    assert!(OwnedLeanSourceBundle::decode(&trailing).is_err());
    assert!(OwnedLeanSourceBundle::decode(&bundle_bytes[..bundle_bytes.len() - 1]).is_err());

    let source_digest_hex = hex::encode(source_bundle_digest(&bundle_bytes));
    let schema = r#"{"type":"object","properties":{},"additionalProperties":false}"#;

    let f = Fixture::new();
    let shared_col = f.private_collection("shared-foreign-faculties");
    let sel_host = f.private_collection("host-selection");
    let private_source_only = f.private_collection("private-source-only");

    // 2. Simulate a revision published on a DIFFERENT OS/arch (`riscv64-plan9`) with
    //    unusable foreign binary bytes + canonical multi-module source bundle.
    let foreign_bytes = b"FOREIGN-OS-BINARY-NOT-LOADABLE-HERE";
    let foreign_bundle = SourceBundlePublish {
        bundle_bytes: &bundle_bytes,
        module_sources: &[helper_src, app_src],
        source_digest: &source_digest_hex,
        artifact_target: Some("riscv64-plan9"),
        artifact_toolchain: Some("Lean (version 0.0.0-foreign)"),
    };
    let rev_one = publish_tool_revision_with_bundle(
        &f.storage,
        shared_col,
        "cross_tool_one",
        "Cross-host tool one",
        schema,
        &[],
        &[],
        &[],
        "erlkonig_cross_one",
        Some(app_src.as_bytes()),
        Some(&foreign_bundle),
        Some(foreign_bytes),
        Some(&hex::encode([0xAAu8; 32])),
        Some(&hex::encode([0xBBu8; 32])),
        &[],
    )
    .unwrap();
    let rev_two = publish_tool_revision_with_bundle(
        &f.storage,
        shared_col,
        "cross_tool_two",
        "Cross-host tool two",
        schema,
        &[],
        &[],
        &[],
        "erlkonig_cross_two",
        Some(app_src.as_bytes()),
        Some(&foreign_bundle),
        Some(foreign_bytes),
        Some(&hex::encode([0xAAu8; 32])),
        Some(&hex::encode([0xBBu8; 32])),
        &[],
    )
    .unwrap();

    // Also publish a pure source-only revision (artifact_blob = None) in a private trusted collection.
    let source_only_bundle = SourceBundlePublish {
        bundle_bytes: &bundle_bytes,
        module_sources: &[helper_src, app_src],
        source_digest: &source_digest_hex,
        artifact_target: None,
        artifact_toolchain: None,
    };
    let _rev_src_only = publish_tool_revision_with_bundle(
        &f.storage,
        private_source_only,
        "cross_tool_one",
        "Source-only trusted tool one",
        schema,
        &[],
        &[],
        &[],
        "erlkonig_cross_one",
        Some(app_src.as_bytes()),
        Some(&source_only_bundle),
        None,
        None,
        None,
        &[],
    )
    .unwrap();

    let ws_unselected = f.register_workspace(
        "WS Shared Unselected",
        [(FACULTY_SCOPE_ID, shared_col.handle())],
    );
    let ws_selected = f.register_workspace(
        "WS Shared Source-Pinned",
        [
            (FACULTY_SCOPE_ID, shared_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_host.handle()),
        ],
    );
    let ws_private_src = f.register_workspace(
        "WS Private Source-Only",
        [(FACULTY_SCOPE_ID, private_source_only.handle())],
    );

    let cache_dir = f.layout.dir.join("lean-local-cache");
    let trusted_live = Arc::new(Mutex::new(BTreeSet::from([
        sel_host.handle(),
        private_source_only.handle(),
    ])));
    let trusted_for_rt = Arc::clone(&trusted_live);
    let runtime1 = Arc::new(
        LeanWorkspaceFacultyRuntime::with_dynamic_host_trusted(Arc::new(move || {
            Ok(trusted_for_rt.lock().unwrap().clone())
        }))
        .with_local_cache_dir(cache_dir.clone()),
    );
    let dispatch1 = f.dispatch(Arc::clone(&runtime1) as Arc<dyn LoadedFacultyRuntime>, &[]);
    let mut server1 = open_session(&dispatch1);

    // 3. Control 1: untrusted shared collection without host pin MUST refuse BEFORE compiling!
    let refused_untrusted = rpc_call(
        &mut server1,
        10,
        "cross_tool_one",
        json!({"workspace": format!("{ws_unselected:X}")}),
    );
    assert_eq!(refused_untrusted["result"]["isError"], Value::Bool(true));
    assert!(
        refused_untrusted
            .to_string()
            .contains("host has not consented"),
        "{refused_untrusted}"
    );
    assert!(!cache_dir.exists(), "refused compile must write zero cache files");

    // 4. Control 2: wrong source_digest pin in host-trusted selection MUST refuse BEFORE compiling!
    let bad_source_digest = hex::encode([0xCCu8; 32]);
    let sel_bad = select_workspace_tool_pinned_with_source(
        &f.storage,
        sel_host,
        "cross_tool_one",
        rev_one,
        None,
        None,
        Some(&bad_source_digest),
        &[],
        &[],
        &[],
    )
    .unwrap();
    let refused_bad_pin = rpc_call(
        &mut server1,
        11,
        "cross_tool_one",
        json!({"workspace": format!("{ws_selected:X}")}),
    );
    assert_eq!(refused_bad_pin["result"]["isError"], Value::Bool(true));
    assert!(
        refused_bad_pin
            .to_string()
            .contains("does not match host selection source_digest pin"),
        "{refused_bad_pin}"
    );
    assert!(!cache_dir.exists(), "mismatched source_digest must write zero cache files");

    // 5. Pin both tools by exact platform-independent `source_digest` (no binary pin!) ->
    //    ignores foreign-OS binary, compiles multi-module bundle locally on demand ONCE,
    //    and shares the loaded native library across both tools!
    let _sel_one = select_workspace_tool_pinned_with_source(
        &f.storage,
        sel_host,
        "cross_tool_one",
        rev_one,
        None,
        None,
        Some(&source_digest_hex),
        &[],
        &[],
        &[sel_bad],
    )
    .unwrap();
    let _sel_two = select_workspace_tool_pinned_with_source(
        &f.storage,
        sel_host,
        "cross_tool_two",
        rev_two,
        None,
        None,
        Some(&source_digest_hex),
        &[],
        &[],
        &[],
    )
    .unwrap();

    let out_one = call_text(&rpc_call(
        &mut server1,
        12,
        "cross_tool_one",
        json!({"workspace": format!("{ws_selected:X}")}),
    ));
    assert!(out_one.starts_with("cross-host-ok:one:"), "{out_one}");
    assert_eq!(runtime1.loaded_modules.lock().unwrap().len(), 1);
    assert!(cache_dir.exists(), "on-demand compile must populate local disk cache");

    let out_two = call_text(&rpc_call(
        &mut server1,
        13,
        "cross_tool_two",
        json!({"workspace": format!("{ws_selected:X}")}),
    ));
    assert!(out_two.starts_with("cross-host-ok:two:"), "{out_two}");
    assert_eq!(
        runtime1.loaded_modules.lock().unwrap().len(),
        1,
        "second tool in same bundle must reuse the already-loaded native module"
    );

    // 6. Source-only revision (artifact_blob = None) in private trusted workspace also works!
    let out_src_only = call_text(&rpc_call(
        &mut server1,
        14,
        "cross_tool_one",
        json!({"workspace": format!("{ws_private_src:X}")}),
    ));
    assert!(out_src_only.starts_with("cross-host-ok:one:"), "{out_src_only}");

    // 7. Cold restart: brand-new LeanWorkspaceFacultyRuntime pointing at the same local_cache_dir
    //    loads straight from verified disk cache cleanly!
    let trusted_for_rt2 = Arc::clone(&trusted_live);
    let runtime2 = Arc::new(
        LeanWorkspaceFacultyRuntime::with_dynamic_host_trusted(Arc::new(move || {
            Ok(trusted_for_rt2.lock().unwrap().clone())
        }))
        .with_local_cache_dir(cache_dir),
    );
    let dispatch2 = f.dispatch(Arc::clone(&runtime2) as Arc<dyn LoadedFacultyRuntime>, &[]);
    let mut server2 = open_session(&dispatch2);
    let out_cached = call_text(&rpc_call(
        &mut server2,
        20,
        "cross_tool_one",
        json!({"workspace": format!("{ws_selected:X}")}),
    ));
    assert!(out_cached.starts_with("cross-host-ok:one:"), "{out_cached}");

    // 8. Live trust revocation refuses IMMEDIATELY even with hot in-memory & disk caches!
    trusted_live.lock().unwrap().remove(&sel_host.handle());
    let refused_after_revoke = rpc_call(
        &mut server2,
        21,
        "cross_tool_one",
        json!({"workspace": format!("{ws_selected:X}")}),
    );
    assert_eq!(refused_after_revoke["result"]["isError"], Value::Bool(true));
    assert!(
        refused_after_revoke
            .to_string()
            .contains("host has not consented"),
        "{refused_after_revoke}"
    );
}

#[test]
fn switched_keyed_node_publishes_selects_and_commits_loaded_faculty_with_zero_ed25519_commits() {
    use triblespace::core::collection::{
        CollectionRead, CollectionRecord, CollectionRecordSelector,
    };
    use triblespace::core::repo::KeyedCommitRead;
    use triblespace::core::signing::SCHEME_ML_DSA_44;
    use triblespace::core::signing_key_file;

    let dir = tempfile::tempdir().unwrap();
    let pile = dir.path().join("switched-faculty.pile");
    std::fs::File::create(&pile).unwrap();
    triblespace::core::repo::pile::Pile::open(&pile)
        .unwrap()
        .close()
        .unwrap();
    let key_path = dir.path().join("self.key");
    let _legacy = signing_key_file::init(&key_path).unwrap();
    let retired = key_path.with_file_name(signing_key_file::switch::RETIRED_NAME);
    std::fs::rename(&key_path, &retired).unwrap();
    let ml = signing_key_file::init_typed(&key_path, SCHEME_ML_DSA_44).unwrap();
    let ml_pk = ml.public_key();
    let ml_h = ml_pk.get_handle();

    let base_storage = Storage::shared(pile, Some(key_path));
    let (fac_col, sel_col, goals_col) = base_storage
        .with_authored(|writer, _| {
            use triblespace::core::collection::successor::keyed_private_descriptor;
            let store = writer.store();
            let fac = store.register_collection::<blobencodings::SimpleArchive>(
                keyed_private_descriptor("faculty", &ml_pk)?,
            )?;
            let sel = store.register_collection::<blobencodings::SimpleArchive>(
                keyed_private_descriptor("faculty-selection", &ml_pk)?,
            )?;
            let goals = store.register_collection::<blobencodings::SimpleArchive>(
                keyed_private_descriptor("goals", &ml_pk)?,
            )?;
            store.flush()?;
            Ok((fac, sel, goals))
        })
        .unwrap();

    let mut routes = BTreeMap::new();
    routes.insert(FACULTY_SCOPE_ID, fac_col.handle());
    routes.insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    routes.insert(GOALS_SCOPE, goals_col.handle());
    let ws_storage = base_storage.clone().with_collections(routes);

    let rev_id = publish_tool_revision_with_writes(
        &ws_storage,
        fac_col,
        "keyed_demo_tool",
        "Keyed loaded faculty demo",
        r#"{"type":"object","properties":{},"additionalProperties":false}"#,
        &[GOALS_SCOPE],
        &[GOALS_SCOPE],
        "keyed_entry",
        Some(b"-- demo source"),
        None,
        None,
        None,
        &[],
    )
    .unwrap();
    let _sel_id = select_workspace_tool_with_pin(
        &ws_storage,
        sel_col,
        "keyed_demo_tool",
        Some(rev_id),
        None,
        None,
        None,
        &[],
        &[GOALS_SCOPE],
        &[],
    )
    .unwrap();

    let active = active_workspace_tools(&ws_storage).unwrap();
    let rev = active
        .get("keyed_demo_tool")
        .expect("keyed_demo_tool active on switched node");
    assert_eq!(rev.revision_id, rev_id);

    let ws_id = genid().id;
    let host = prepare_scoped_host(ws_id, &ws_storage, rev).unwrap();
    let item_id = genid();
    host.commit_role_fragment(
        GOALS_SCOPE,
        entity! { &item_id @ metadata::description: "keyed-loaded-faculty-write" },
    )
    .unwrap();
    let read_back = host.read_role_facts(GOALS_SCOPE).unwrap();
    assert!(!read_back.is_empty());

    // Zero legacy Ed25519 commits across all three collections; every commit is ML-DSA-44.
    base_storage
        .with_authored(|writer, _| {
            let snap = writer.store().snapshot()?;
            for (name, handle) in [
                ("faculty", fac_col.handle()),
                ("faculty-selection", sel_col.handle()),
                ("goals", goals_col.handle()),
            ] {
                let sel = [CollectionRecordSelector::Collection(handle)]
                    .into_iter()
                    .collect();
                let legacy_commits = CollectionRead::select_records(&snap, &sel)?
                    .into_iter()
                    .filter(|record| matches!(record, CollectionRecord::Commit(_)))
                    .count();
                assert_eq!(legacy_commits, 0, "{name} must have zero legacy commits");
                let keyed = snap.keyed_commits(handle)?;
                assert!(
                    !keyed.is_empty(),
                    "{name} must have at least one ML-DSA-44 commit"
                );
                assert!(
                    keyed.iter().all(|c| c.public_key() == ml_h),
                    "{name} commits must all be signed by ML-DSA-44"
                );
            }
            Ok(())
        })
        .unwrap();
    base_storage.close().unwrap();
}

#[test]
fn toolchain_discovery_never_runs_before_host_consent_or_target_check() {
    use crate::lean_faculty::LeanToolchain;

    let _tc = LeanToolchain::discover()
        .expect("Lean 4 toolchain must be installed for toolchain-discovery consent test");

    let f = Fixture::new();
    let fac_col = f.private_collection("consent-order-faculties");
    let sel_col = f.private_collection("consent-order-selection");
    let schema = r#"{"type":"object","properties":{},"additionalProperties":false}"#;
    let host_target = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
    let fake_bundle_bytes = b"NOT-A-VALID-ELSB-BUNDLE";
    let actual_bundle_digest = hex::encode(
        triblespace::core::blob::IntoBlob::<blobencodings::RawBytes>::to_blob(
            fake_bundle_bytes.to_vec(),
        )
        .get_handle()
        .raw,
    );

    let same_target_bundle = SourceBundlePublish {
        bundle_bytes: fake_bundle_bytes,
        module_sources: &[],
        source_digest: &actual_bundle_digest,
        artifact_target: Some(&host_target),
        artifact_toolchain: Some("Lean (version 0.0.0-different)"),
    };
    let rev_same_target = publish_tool_revision_with_bundle(
        &f.storage,
        fac_col,
        "consent_order_tool",
        "Consent-before-toolchain test tool",
        schema,
        &[],
        &[],
        &[],
        "erlkonig_consent_order_dummy",
        None,
        Some(&same_target_bundle),
        Some(b"FAKE-NATIVE-BYTES"),
        Some(&hex::encode([0x11u8; 32])),
        Some(&hex::encode([0x22u8; 32])),
        &[],
    )
    .unwrap();

    // 1. Untrusted collection with same target + artifact_toolchain + source_bundle_blob:
    //    must refuse on host consent BEFORE calling `discover_toolchain()`.
    let mut routes_untrusted = BTreeMap::new();
    routes_untrusted.insert(FACULTY_SCOPE_ID, fac_col.handle());
    let ws_untrusted = f.register_workspace("Untrusted", routes_untrusted);
    let untrusted_runtime = Arc::new(LeanWorkspaceFacultyRuntime::with_host_trusted_collections([]));
    let dispatch_untrusted = f.dispatch(
        Arc::clone(&untrusted_runtime) as Arc<dyn LoadedFacultyRuntime>,
        &[],
    );
    let mut server_untrusted = open_session(&dispatch_untrusted);
    let err1 = rpc_call(
        &mut server_untrusted,
        1,
        "consent_order_tool",
        json!({"workspace": format!("{ws_untrusted:X}")}),
    );
    assert_eq!(err1["result"]["isError"], Value::Bool(true), "{err1}");
    assert!(
        err1.to_string().contains("host has not consented"),
        "{err1}"
    );
    assert!(
        untrusted_runtime.toolchain.lock().unwrap().is_none(),
        "untrusted revision must not discover Lean toolchain before consent refusal"
    );

    // 2. Trusted selection pinning a WRONG source_digest on a cross-target revision:
    //    must short-circuit target_matches and fail on pin mismatch BEFORE discovering Lean.
    let foreign_bundle = SourceBundlePublish {
        bundle_bytes: fake_bundle_bytes,
        module_sources: &[],
        source_digest: &actual_bundle_digest,
        artifact_target: Some("riscv64-plan9"),
        artifact_toolchain: Some("Lean (version 0.0.0-foreign)"),
    };
    let rev_foreign = publish_tool_revision_with_bundle(
        &f.storage,
        fac_col,
        "foreign_pin_tool",
        "Foreign target bad pin tool",
        schema,
        &[],
        &[],
        &[],
        "erlkonig_foreign_pin_dummy",
        None,
        Some(&foreign_bundle),
        Some(b"FOREIGN-BYTES"),
        Some(&hex::encode([0x33u8; 32])),
        Some(&hex::encode([0x44u8; 32])),
        &[],
    )
    .unwrap();
    select_workspace_tool_pinned_with_source(
        &f.storage,
        sel_col,
        "foreign_pin_tool",
        rev_foreign,
        None,
        None,
        Some(&hex::encode([0xFFu8; 32])),
        &[],
        &[],
        &[],
    )
    .unwrap();
    let mut routes_foreign = BTreeMap::new();
    routes_foreign.insert(FACULTY_SCOPE_ID, fac_col.handle());
    routes_foreign.insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    let ws_foreign = f.register_workspace("Foreign Pin", routes_foreign);
    let foreign_runtime = Arc::new(LeanWorkspaceFacultyRuntime::with_host_trusted_collections([
        sel_col.handle(),
    ]));
    let dispatch_foreign = f.dispatch(
        Arc::clone(&foreign_runtime) as Arc<dyn LoadedFacultyRuntime>,
        &[],
    );
    let mut server_foreign = open_session(&dispatch_foreign);
    let err2 = rpc_call(
        &mut server_foreign,
        2,
        "foreign_pin_tool",
        json!({"workspace": format!("{ws_foreign:X}")}),
    );
    assert_eq!(err2["result"]["isError"], Value::Bool(true), "{err2}");
    assert!(
        err2.to_string().contains("source_digest pin"),
        "{err2}"
    );
    assert!(
        foreign_runtime.toolchain.lock().unwrap().is_none(),
        "mismatched target + bad source_digest pin must not discover Lean toolchain"
    );

    // 3. Non-vacuity positive control: trusted same-target revision carrying
    //    `artifact_toolchain` + `source_bundle_blob` DOES invoke `discover_toolchain()`
    //    once consent and target both pass (and then fails decoding our fake ELSB bytes).
    let _ = rev_same_target;
    let trusted_runtime = Arc::new(LeanWorkspaceFacultyRuntime::with_host_trusted_collections([
        fac_col.handle(),
    ]));
    let dispatch_trusted = f.dispatch(
        Arc::clone(&trusted_runtime) as Arc<dyn LoadedFacultyRuntime>,
        &[],
    );
    let mut server_trusted = open_session(&dispatch_trusted);
    let err3 = rpc_call(
        &mut server_trusted,
        3,
        "consent_order_tool",
        json!({"workspace": format!("{ws_untrusted:X}")}),
    );
    assert_eq!(err3["result"]["isError"], Value::Bool(true), "{err3}");
    assert!(
        trusted_runtime.toolchain.lock().unwrap().is_some(),
        "non-vacuity: trusted same-target revision must invoke discover_toolchain() after consent"
    );
}
