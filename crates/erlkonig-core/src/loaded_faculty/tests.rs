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
use crate::HOST_TARGET;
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
                facts.iter().count()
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
    use crate::faculty_artifact::{ACTION_FACULTY_COMPILE, ACTION_FACULTY_LOAD, FacultyExportSpec};
    use crate::lean_faculty::{
        LeanBuildSpec, LeanModuleSource, LeanToolchain, build_input_resource, compile_authorized,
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
            exports: vec![FacultyExportSpec::host_bytes(export_sym)],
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
            Some(&ArtifactPublish {
                bytes: &compiled.bytes,
                build_input_digest: &hex::encode(compiled.build_inputs.as_bytes()),
                artifact_digest: &hex::encode(compiled.artifact_resource.as_bytes()),
                target: HOST_TARGET,
                toolchain: None,
            }),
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
        Arc::new(WorkspaceFacultyRuntime::new(trust, one)),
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
    use crate::faculty_artifact::{ACTION_FACULTY_COMPILE, ACTION_FACULTY_LOAD, FacultyExportSpec};
    use crate::lean_faculty::{
        LeanBuildSpec, LeanModuleSource, LeanToolchain, build_input_resource, compile_authorized,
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
        exports: vec![FacultyExportSpec::host_bytes("erlkonig_goals_v2_list")],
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
        .with_store(|store, signer, runtime| {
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
            runtime.block_on(faculties::storage::ensure_downstream(
                store, shared_col, signer,
            ))?;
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
        Some(&ArtifactPublish {
            bytes: &compiled.bytes,
            build_input_digest: &bi_hex,
            artifact_digest: &art_hex,
            target: HOST_TARGET,
            toolchain: None,
        }),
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

    let runtime = Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
        sel_host.handle(),
        private_faculties.handle(),
    ]));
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
        .with_store(|store, signer, runtime| {
            let mut tampered = compiled.bytes.clone();
            tampered[0] ^= 0xFF;
            let frag = entity! { &rev_pub @
                schema::artifact_blob: tampered,
            };
            store
                .commit(shared_col, &k_pub, frag)
                .map_err(|e| anyhow!("commit second artifact_blob: {e:?}"))?;
            runtime.block_on(faculties::storage::ensure_downstream(
                store, shared_col, signer,
            ))?;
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
    use crate::faculty_artifact::FacultyExportSpec;
    use crate::lean_faculty::{
        LeanBuildSpec, LeanModuleSource, LeanToolchain, OwnedLeanSourceBundle, source_bundle_digest,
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
            FacultyExportSpec::host_bytes("erlkonig_cross_one"),
            FacultyExportSpec::host_bytes("erlkonig_cross_two"),
        ],
    };

    // 1. Canonical zero-JSON binary codec roundtrip + tamper refusal.
    let bundle = OwnedLeanSourceBundle::from_spec(&spec).unwrap();
    let bundle_bytes = bundle.encode();
    assert_eq!(
        OwnedLeanSourceBundle::decode(&bundle_bytes).unwrap(),
        bundle
    );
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
        Some(&ArtifactPublish {
            bytes: foreign_bytes,
            build_input_digest: &hex::encode([0xAAu8; 32]),
            artifact_digest: &hex::encode([0xBBu8; 32]),
            target: "riscv64-plan9",
            toolchain: Some("Lean (version 0.0.0-foreign)"),
        }),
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
        Some(&ArtifactPublish {
            bytes: foreign_bytes,
            build_input_digest: &hex::encode([0xAAu8; 32]),
            artifact_digest: &hex::encode([0xBBu8; 32]),
            target: "riscv64-plan9",
            toolchain: Some("Lean (version 0.0.0-foreign)"),
        }),
        &[],
    )
    .unwrap();

    // Also publish a pure source-only revision (artifact_blob = None) in a private trusted collection.
    let source_only_bundle = SourceBundlePublish {
        bundle_bytes: &bundle_bytes,
        module_sources: &[helper_src, app_src],
        source_digest: &source_digest_hex,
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
        WorkspaceFacultyRuntime::with_dynamic_host_trusted(Arc::new(move || {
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
    assert!(
        !cache_dir.exists(),
        "refused compile must write zero cache files"
    );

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
    assert!(
        !cache_dir.exists(),
        "mismatched source_digest must write zero cache files"
    );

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
    assert!(
        cache_dir.exists(),
        "on-demand compile must populate local disk cache"
    );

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
    assert!(
        out_src_only.starts_with("cross-host-ok:one:"),
        "{out_src_only}"
    );

    // 7. Cold restart: brand-new WorkspaceFacultyRuntime pointing at the same local_cache_dir
    //    loads straight from verified disk cache cleanly!
    let trusted_for_rt2 = Arc::clone(&trusted_live);
    let runtime2 = Arc::new(
        WorkspaceFacultyRuntime::with_dynamic_host_trusted(Arc::new(move || {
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
    assert!(read_back.iter().next().is_some());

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
    let fake_bundle_bytes = b"ELSB\x01not-a-valid-bundle";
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
        Some(&ArtifactPublish {
            bytes: b"FAKE-NATIVE-BYTES",
            build_input_digest: &hex::encode([0x11u8; 32]),
            artifact_digest: &hex::encode([0x22u8; 32]),
            target: HOST_TARGET,
            toolchain: Some("Lean (version 0.0.0-different)"),
        }),
        &[],
    )
    .unwrap();

    // 1. Untrusted collection with same target + artifact toolchain + source_bundle_blob:
    //    must refuse on host consent BEFORE calling `discover_toolchain()`.
    let mut routes_untrusted = BTreeMap::new();
    routes_untrusted.insert(FACULTY_SCOPE_ID, fac_col.handle());
    let ws_untrusted = f.register_workspace("Untrusted", routes_untrusted);
    let untrusted_runtime = Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([]));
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
        Some(&ArtifactPublish {
            bytes: b"FOREIGN-BYTES",
            build_input_digest: &hex::encode([0x33u8; 32]),
            artifact_digest: &hex::encode([0x44u8; 32]),
            target: "riscv64-plan9",
            toolchain: Some("Lean (version 0.0.0-foreign)"),
        }),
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
    let foreign_runtime = Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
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
    assert!(err2.to_string().contains("source_digest pin"), "{err2}");
    assert!(
        foreign_runtime.toolchain.lock().unwrap().is_none(),
        "mismatched target + bad source_digest pin must not discover Lean toolchain"
    );

    // 3. Non-vacuity positive control: trusted same-target revision carrying
    //    `artifact_toolchain` + `source_bundle_blob` DOES invoke `discover_toolchain()`
    //    once consent and target both pass (and then fails decoding our fake ELSB bytes).
    let _ = rev_same_target;
    let trusted_runtime = Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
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

// ---------------------------------------------------------------------------
// Native (Rust cdylib) faculty guest on the existing precompiled loader path.
// ---------------------------------------------------------------------------

const RUST_GUEST_EXPORT: &str = "erlkonig_rust_hello";
const RUST_HELLO_SCHEMA: &str = r#"{"type":"object","properties":{"name":{"type":"string"},"gate":{"type":"string"}},"additionalProperties":false}"#;

fn wait_for_path(path: &std::path::Path, what: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what} ({})",
            path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

const MIXED_INIT_CHILD_ENV: &str = "ERLKONIG_TEST_MIXED_INIT_CHILD";

const MIXED_INIT_LEAN: &str = r#"namespace MixedInitLean
def tag : String := "lean-after-rust"

@[export erlkonig_mixed_lean]
def run (wsInput : ByteArray) : IO ByteArray :=
  pure (tag ++ ":" ++ toString wsInput.size).toUTF8
end MixedInitLean
"#;

/// Body of the mixed-init test. Must run in a process where no Lean guest has
/// ever been loaded, so it is only executed in a dedicated child process.
fn mixed_native_then_lean_child_body() {
    use crate::faculty_artifact::{
        FacultyExportSpec, FacultyGuestRuntime, LoadedFaculty,
        lean_thread_initialized_on_current_thread,
    };
    use crate::lean_faculty::{
        LeanBuildSpec, LeanModuleSource, LeanToolchain, build_input_resource,
        compile_verified_sources,
    };
    use triblespace::core::blob::IntoBlob;

    let tmp = tempfile::tempdir().unwrap();
    let tmp_path = tmp.path().to_owned();
    let worker = std::thread::spawn(move || {
        // 1. Native guest first.
        let f = Fixture::new();
        let k_root = SigningKey::from_bytes(&[94; 32]);
        let (_, rust) = compile_rust_guest_from_pile(&f, 1, &k_root, &tmp_path.join("rust"));
        let rust_loaded = LoadedFaculty::load_verified_bytes(
            rust.build_inputs,
            rust.artifact_resource,
            &rust.bytes,
        )
        .expect("load Rust guest");
        eprintln!(
            "mixed-init: rust guest loaded; guest_runtime={:?} dlsym(lean_initialize)={}",
            rust_loaded.guest_runtime(),
            rust_loaded.resolves_lean_initialize()
        );
        assert_eq!(rust_loaded.guest_runtime(), FacultyGuestRuntime::Native);
        assert!(!rust_loaded.resolves_lean_initialize());
        let rust_out = rust_loaded
            .call_host(RUST_GUEST_EXPORT, &[0u8; 16], |op, req| match (op, req) {
                (host_abi::OP_ARG_GET, b"name") => Ok(b"\x02mixed".to_vec()),
                (host_abi::OP_ARG_GET, _) => Ok(vec![0u8]),
                (other, _) => Err(format!("unexpected op {other}")),
            })
            .expect("call Rust guest");
        assert_eq!(String::from_utf8(rust_out).unwrap(), "rust-hello v1: mixed");
        eprintln!(
            "mixed-init: rust guest called; lean thread guard filled={}",
            lean_thread_initialized_on_current_thread()
        );
        assert!(
            !lean_thread_initialized_on_current_thread(),
            "a native guest call must not fill the shared Lean thread-init guard"
        );

        // 2. Then a Lean guest on the SAME thread.
        let tc = LeanToolchain::discover().expect("Lean 4 toolchain for mixed-init test");
        let handle: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
            IntoBlob::<blobencodings::UTF8String>::to_blob(MIXED_INIT_LEAN.to_owned())
                .get_handle()
                .into();
        let spec = LeanBuildSpec {
            entry_module: "MixedInitLean",
            modules: vec![LeanModuleSource {
                module_name: "MixedInitLean",
                blob_handle: handle,
            }],
            exports: vec![FacultyExportSpec::host_bytes("erlkonig_mixed_lean")],
        };
        let bi = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();
        let compiled = compile_verified_sources(
            &tc,
            bi,
            &spec,
            &[("MixedInitLean", MIXED_INIT_LEAN.to_owned())],
            &tmp_path.join("lean"),
        )
        .expect("compile Lean guest");
        eprintln!("mixed-init: lean guest compiled, loading");
        let lean_loaded = LoadedFaculty::load_verified_bytes(
            compiled.build_inputs,
            compiled.artifact_resource,
            &compiled.bytes,
        )
        .expect("load Lean guest after Rust guest");
        eprintln!(
            "mixed-init: lean guest loaded; initialized_lean_runtime: rust={} lean={}",
            rust_loaded.initialized_lean_runtime(),
            lean_loaded.initialized_lean_runtime()
        );
        assert!(
            !rust_loaded.initialized_lean_runtime(),
            "native guest must not consume the process-global Lean runtime init"
        );
        assert!(
            lean_loaded.initialized_lean_runtime(),
            "first Lean guest in the process must run lean_initialize()"
        );
        eprintln!(
            "mixed-init: lean guest_runtime={:?} dlsym(lean_initialize)={}; rust re-probe after libleanshared loaded: {}",
            lean_loaded.guest_runtime(),
            lean_loaded.resolves_lean_initialize(),
            rust_loaded.resolves_lean_initialize()
        );
        assert_eq!(lean_loaded.guest_runtime(), FacultyGuestRuntime::Lean);
        assert!(lean_loaded.resolves_lean_initialize());
        assert!(
            !rust_loaded.resolves_lean_initialize(),
            "handle-scoped dlsym must not see libleanshared through a native guest under RTLD_LOCAL"
        );
        eprintln!("mixed-init: lean guest calling");
        let lean_out = lean_loaded
            .call_host("erlkonig_mixed_lean", &[0u8; 16], |op, _| {
                Err(format!("unexpected op {op}"))
            })
            .expect("call Lean guest after Rust guest");
        assert_eq!(String::from_utf8(lean_out).unwrap(), "lean-after-rust:16");
        eprintln!(
            "mixed-init: lean guest called; lean thread guard filled={}",
            lean_thread_initialized_on_current_thread()
        );
        assert!(lean_thread_initialized_on_current_thread());

        // The Rust guest still works after the Lean runtime came up.
        let again = rust_loaded
            .call_host(RUST_GUEST_EXPORT, &[0u8; 16], |op, req| match (op, req) {
                (host_abi::OP_ARG_GET, b"name") => Ok(b"\x02again".to_vec()),
                (host_abi::OP_ARG_GET, _) => Ok(vec![0u8]),
                (other, _) => Err(format!("unexpected op {other}")),
            })
            .expect("call Rust guest after Lean guest");
        assert_eq!(String::from_utf8(again).unwrap(), "rust-hello v1: again");
    });
    worker.join().expect("mixed-init worker thread");
}

/// A native guest loaded first in a fresh process must not consume the
/// process-global Lean runtime initialization, and its `_thread_init` must
/// not stand in for `lean_initialize_thread` on the calling thread.
///
/// Runs its body in a child process (this test binary, filtered to this test
/// alone) so that (a) no other test has initialized the Lean runtime first and
/// (b) a crash in the body is reported as a failure instead of killing the
/// whole test binary.
#[test]
fn native_guest_loaded_first_leaves_lean_runtime_init_to_lean_guest() {
    const NAME: &str = "native_guest_loaded_first_leaves_lean_runtime_init_to_lean_guest";
    if std::env::var_os(MIXED_INIT_CHILD_ENV).is_some() {
        mixed_native_then_lean_child_body();
        return;
    }
    let module = module_path!()
        .split_once("::")
        .map_or(module_path!(), |(_, m)| m);
    let filter = format!("{module}::{NAME}");
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            filter.as_str(),
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(MIXED_INIT_CHILD_ENV, "1")
        .output()
        .expect("spawn mixed-init child test process");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    eprintln!("mixed-init child status: {:?}", out.status);
    eprintln!("mixed-init child stdout:\n{stdout}");
    eprintln!("mixed-init child stderr:\n{stderr}");
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "mixed native-then-Lean child failed: status={:?}",
        out.status
    );
}

// ---------------------------------------------------------------------------
// Native Rust guest built from pile blobs by `rust_faculty::compile_authorized`.
// ---------------------------------------------------------------------------

/// Crate root of the two-file pile-built Rust guest. Only the exports and the
/// tool logic live here; all ABI plumbing is in `abi.rs`.
/// `__ERLKONIG_GUEST_VERSION__` is substituted to produce distinct revisions.
const RUST_PILE_GUEST_LIB_RS: &str = r##"//! Erlkonig native faculty guest (ABI v2), built from pile blobs.
mod abi;

use std::ffi::{c_char, c_int, c_void};

const VERSION: u32 = __ERLKONIG_GUEST_VERSION__;
const EXPORT_HELLO: &[u8] = b"erlkonig_rust_hello";

#[no_mangle]
pub extern "C" fn erlkonig_faculty_abi_version() -> u32 {
    abi::guard(0, || 2)
}

#[no_mangle]
pub unsafe extern "C" fn erlkonig_faculty_export_kind(name: *const c_char) -> c_int {
    abi::guard(0, || match abi::export_name(name) {
        Some(n) if n == EXPORT_HELLO => abi::KIND_HOST_BYTES,
        _ => 0,
    })
}

#[no_mangle]
pub extern "C" fn erlkonig_faculty_init(_init_runtime: c_int) -> c_int {
    abi::guard(1, || 0)
}

#[no_mangle]
pub extern "C" fn erlkonig_faculty_thread_init() {
    abi::guard((), || ())
}

#[no_mangle]
pub extern "C" fn erlkonig_faculty_thread_finalize() {
    abi::guard((), || ())
}

#[no_mangle]
pub unsafe extern "C" fn erlkonig_faculty_call_utf8(
    name: *const c_char,
    _in_ptr: *const u8,
    _in_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> c_int {
    abi::no_such_export(name, out_ptr, out_len)
}

#[no_mangle]
pub unsafe extern "C" fn erlkonig_faculty_call_bytes(
    name: *const c_char,
    _in_ptr: *const u8,
    _in_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> c_int {
    abi::no_such_export(name, out_ptr, out_len)
}

#[no_mangle]
pub unsafe extern "C" fn erlkonig_faculty_call_host(
    name: *const c_char,
    op_cb: Option<abi::HostOpCb>,
    host_free: Option<abi::HostFreeCb>,
    ctx: *mut c_void,
    _in_ptr: *const u8,
    _in_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> c_int {
    abi::call_host(name, op_cb, host_free, ctx, out_ptr, out_len, |export, host| {
        if export != EXPORT_HELLO {
            return None;
        }
        Some(hello(host))
    })
}

#[no_mangle]
pub unsafe extern "C" fn erlkonig_faculty_free(ptr: *mut u8) {
    abi::guard((), || abi::release(ptr))
}

fn hello(host: &abi::Host) -> Result<String, String> {
    let name = host
        .arg_str("name")?
        .ok_or_else(|| "argument name is required".to_owned())?;
    if name == "panic" {
        panic!("guest asked to panic");
    }
    if let Some(gate) = host.arg_str("gate")? {
        wait_on_gate(&gate)?;
    }
    Ok(format!("rust-hello v{VERSION}: {name}"))
}

/// Test-only rendezvous: create `<gate>.entered`, then block on this calling
/// thread until `<gate>.release` exists. Finishes before `_call_host` returns.
fn wait_on_gate(gate: &str) -> Result<(), String> {
    std::fs::write(format!("{gate}.entered"), b"")
        .map_err(|e| format!("write gate marker: {e}"))?;
    let release = format!("{gate}.release");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while !std::path::Path::new(&release).exists() {
        if std::time::Instant::now() > deadline {
            return Err("gate was never released".to_owned());
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    Ok(())
}
"##;

/// Second module of the pile-built guest: C ABI types, guest-owned buffers,
/// host callback round-trips and panic containment, with the same return
/// codes and memory rules as the generated Lean trampoline.
const RUST_PILE_GUEST_ABI_RS: &str = r##"//! Erlkonig faculty ABI v2 plumbing for a native guest.
use std::ffi::{c_char, c_int, c_void, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};

pub const KIND_HOST_BYTES: c_int = 3;
pub const OP_ARG_GET: u32 = 14;
pub const RC_BAD_ARGS: c_int = -1;
pub const RC_UNKNOWN_EXPORT: c_int = -2;
pub const RC_ALLOC: c_int = -3;
pub const RC_GUEST_ERROR: c_int = -4;
pub const RC_PANIC: c_int = -5;

pub type HostOpCb =
    unsafe extern "C" fn(*mut c_void, u32, *const u8, usize, *mut *mut u8, *mut usize) -> c_int;
pub type HostFreeCb = unsafe extern "C" fn(*mut u8);

extern "C" {
    fn malloc(size: usize) -> *mut c_void;
    fn free(ptr: *mut c_void);
}

/// Run `f`; a panic never unwinds across the C ABI and yields `on_panic`.
pub fn guard<T>(on_panic: T, f: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(on_panic)
}

pub unsafe fn export_name<'a>(name: *const c_char) -> Option<&'a [u8]> {
    if name.is_null() {
        None
    } else {
        Some(CStr::from_ptr(name).to_bytes())
    }
}

/// Release a buffer previously returned by [`emit`] (the guest's `_free`).
pub unsafe fn release(ptr: *mut u8) {
    if !ptr.is_null() {
        free(ptr as *mut c_void);
    }
}

/// Copy `bytes` into a guest-owned malloc buffer released only via `_free`.
unsafe fn emit(bytes: &[u8], out_ptr: *mut *mut u8, out_len: *mut usize) -> bool {
    let buf = malloc(bytes.len().max(1)) as *mut u8;
    if buf.is_null() {
        return false;
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len());
    *out_ptr = buf;
    *out_len = bytes.len();
    true
}

/// `_call_utf8` / `_call_bytes` for a guest with no pure exports.
pub unsafe fn no_such_export(
    name: *const c_char,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> c_int {
    guard(RC_PANIC, || {
        if name.is_null() || out_ptr.is_null() || out_len.is_null() {
            return RC_BAD_ARGS;
        }
        *out_ptr = std::ptr::null_mut();
        *out_len = 0;
        RC_UNKNOWN_EXPORT
    })
}

/// The host vtable for one `_call_host` invocation. Only valid on the calling
/// thread until `_call_host` returns; never stored.
pub struct Host {
    op_cb: HostOpCb,
    host_free: HostFreeCb,
    ctx: *mut c_void,
}

impl Host {
    /// One synchronous host op. The host-allocated response is copied and
    /// released through the host free callback before returning.
    pub fn op(&self, op: u32, req: &[u8]) -> Result<Vec<u8>, String> {
        let mut resp: *mut u8 = std::ptr::null_mut();
        let mut resp_len: usize = 0;
        let rc = unsafe {
            (self.op_cb)(self.ctx, op, req.as_ptr(), req.len(), &mut resp, &mut resp_len)
        };
        let bytes = if resp.is_null() || resp_len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(resp, resp_len) }.to_vec()
        };
        if !resp.is_null() {
            unsafe { (self.host_free)(resp) };
        }
        if rc != 0 {
            return Err(format!(
                "host op {op} failed ({rc}): {}",
                String::from_utf8_lossy(&bytes)
            ));
        }
        Ok(bytes)
    }

    /// `OP_ARG_GET` for a string argument: tag 0 = absent, tag 2 = UTF-8 string.
    pub fn arg_str(&self, key: &str) -> Result<Option<String>, String> {
        let bytes = self.op(OP_ARG_GET, key.as_bytes())?;
        match bytes.split_first() {
            Some((0, _)) => Ok(None),
            Some((2, s)) => String::from_utf8(s.to_vec())
                .map(Some)
                .map_err(|_| format!("argument {key} is not UTF-8")),
            Some((tag, _)) => Err(format!("argument {key} must be a string (tag {tag})")),
            None => Err(format!("empty OP_ARG_GET({key}) response")),
        }
    }
}

/// Whole `_call_host` driver. `dispatch` returns `None` for an unknown export,
/// `Some(Ok(text))` for success (0) and `Some(Err(msg))` for a guest error
/// (-4 with a guest-owned message); a panic yields -5 with no output.
pub unsafe fn call_host(
    name: *const c_char,
    op_cb: Option<HostOpCb>,
    host_free: Option<HostFreeCb>,
    ctx: *mut c_void,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
    dispatch: impl FnOnce(&[u8], &Host) -> Option<Result<String, String>>,
) -> c_int {
    guard(RC_PANIC, || {
        if out_ptr.is_null() || out_len.is_null() {
            return RC_BAD_ARGS;
        }
        *out_ptr = std::ptr::null_mut();
        *out_len = 0;
        let (Some(export), Some(op_cb), Some(host_free)) = (export_name(name), op_cb, host_free)
        else {
            return RC_BAD_ARGS;
        };
        let host = Host { op_cb, host_free, ctx };
        let result = catch_unwind(AssertUnwindSafe(|| dispatch(export, &host)));
        match result {
            Ok(None) => RC_UNKNOWN_EXPORT,
            Ok(Some(Ok(text))) => {
                if emit(text.as_bytes(), out_ptr, out_len) {
                    0
                } else {
                    RC_ALLOC
                }
            }
            Ok(Some(Err(message))) => {
                if !emit(message.as_bytes(), out_ptr, out_len) {
                    *out_ptr = std::ptr::null_mut();
                    *out_len = 0;
                }
                RC_GUEST_ERROR
            }
            Err(_) => {
                *out_ptr = std::ptr::null_mut();
                *out_len = 0;
                RC_PANIC
            }
        }
    })
}
"##;

/// Write the two guest files as `UTF8String` blobs into the fixture pile,
/// grant `ACTION_FACULTY_COMPILE` on the exact `rust_faculty` build inputs,
/// and build through `rust_faculty::compile_authorized` reading the pile.
fn compile_rust_guest_from_pile(
    f: &Fixture,
    version: u32,
    k_root: &SigningKey,
    scratch: &std::path::Path,
) -> (String, crate::faculty_artifact::CompiledArtifact) {
    use crate::faculty_artifact::{ACTION_FACULTY_COMPILE, FacultyExportSpec};
    use crate::rust_faculty::{
        RustBuildSpec, RustSourceFile, RustToolchain, build_input_resource, compile_authorized,
    };
    use std::num::NonZeroUsize;
    use triblespace::core::blob::IntoBlob;
    use triblespace::core::capability::{CapabilityProof, capability_action};
    use triblespace::core::repo::{BlobStorePut, CapabilityProofStore};

    let tc = RustToolchain::discover().expect("rustc for pile-built Rust guest");
    let lib_rs = RUST_PILE_GUEST_LIB_RS.replace("__ERLKONIG_GUEST_VERSION__", &version.to_string());
    let (h_lib, h_abi) = f
        .storage
        .with_store(|store, _signer, _runtime| {
            let h_lib: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                .put(lib_rs.clone())
                .map_err(|e| anyhow!("put lib.rs: {e:?}"))?;
            let h_abi: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                .put(RUST_PILE_GUEST_ABI_RS.to_owned())
                .map_err(|e| anyhow!("put abi.rs: {e:?}"))?;
            store.flush().map_err(|e| anyhow!("flush: {e:?}"))?;
            Ok((h_lib, h_abi))
        })
        .unwrap();
    let spec = RustBuildSpec {
        crate_root: "lib.rs",
        files: vec![
            RustSourceFile {
                path: "lib.rs",
                blob_handle: h_lib,
            },
            RustSourceFile {
                path: "abi.rs",
                blob_handle: h_abi,
            },
        ],
        exports: vec![FacultyExportSpec::host_bytes(RUST_GUEST_EXPORT)],
        kit: None,
    };
    let inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();
    let node_pub = f.signer.verifying_key();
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
                .insert_proof(CapabilityProof::new(inputs, k_root, cap_h, node_pub))
                .map_err(|e| anyhow!("insert compile proof: {e:?}"))?;
            store.flush().map_err(|e| anyhow!("flush: {e:?}"))?;
            Ok(())
        })
        .unwrap();
    let trust = [k_root.verifying_key()];
    let one = NonZeroUsize::new(1).unwrap();
    let compiled = f
        .storage
        .with_store(|store, _signer, _runtime| {
            let snap = store.snapshot()?;
            compile_authorized(&snap, &tc, &trust, node_pub, one, &spec, scratch)
                .map_err(|e| anyhow!("rust_faculty compile v{version}: {e}"))
        })
        .unwrap();
    assert_eq!(compiled.build_inputs, inputs);
    (lib_rs, compiled)
}

#[test]
fn pile_built_two_file_rust_guest_publishes_hotswaps_pins_inflight_and_rolls_back_through_mcp() {
    use crate::faculty_artifact::{
        FacultyExportKind, FacultyGuestRuntime, LoadedFaculty, artifact_resource,
    };

    let f = Fixture::new();
    let k_root = SigningKey::from_bytes(&[93; 32]);
    let scratch_v1 = f._dir.path().join("rust-pile-build-v1");
    let scratch_v2 = f._dir.path().join("rust-pile-build-v2");
    let (src_v1, v1) = compile_rust_guest_from_pile(&f, 1, &k_root, &scratch_v1);
    let (src_v2, v2) = compile_rust_guest_from_pile(&f, 2, &k_root, &scratch_v2);
    assert_ne!(v1.bytes, v2.bytes, "v1/v2 must be distinct artifacts");
    assert_ne!(v1.build_inputs, v2.build_inputs);
    assert_eq!(
        v1.artifact_resource,
        artifact_resource(v1.build_inputs, &v1.bytes)
    );
    // Load strictly from the pile: no on-disk build products remain.
    std::fs::remove_dir_all(&scratch_v1).unwrap();
    std::fs::remove_dir_all(&scratch_v2).unwrap();

    let faculty_col = f.private_collection("rust-pile-faculties");
    let sel_col = f.private_collection("rust-pile-selection");
    let publish = |src: &str,
                   art: &crate::faculty_artifact::CompiledArtifact,
                   version: u32,
                   supersedes: &[Id]|
     -> Id {
        publish_tool_revision(
            &f.storage,
            faculty_col,
            "rust_hello",
            &format!("Pile-built two-file Rust guest v{version}"),
            RUST_HELLO_SCHEMA,
            &[],
            RUST_GUEST_EXPORT,
            Some(src.as_bytes()),
            Some(&ArtifactPublish {
                bytes: &art.bytes,
                build_input_digest: &hex::encode(art.build_inputs.as_bytes()),
                artifact_digest: &hex::encode(art.artifact_resource.as_bytes()),
                target: HOST_TARGET,
                toolchain: None,
            }),
            supersedes,
        )
        .unwrap()
    };
    let rev_v1 = publish(&src_v1, &v1, 1, &[]);
    let rev_v2 = publish(&src_v2, &v2, 2, &[rev_v1]);

    let sel1 = select_workspace_tool(&f.storage, sel_col, "rust_hello", Some(rev_v1), &[]).unwrap();
    let ws = f.register_workspace(
        "Pile-built Rust guest WS",
        [
            (FACULTY_SCOPE_ID, faculty_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col.handle()),
        ],
    );
    let ws_hex = format!("{ws:X}");

    // The selected revision's artifact read back from the pile loads as a
    // Native guest whose declared HostBytes export resolves.
    {
        let mut routes = BTreeMap::new();
        routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
        routes.insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
        let active = active_workspace_tools(&f.storage.clone().with_collections(routes)).unwrap();
        let selected = &active["rust_hello"];
        assert_eq!(selected.revision_id, rev_v1);
        let pile_bytes: Bytes = f
            .storage
            .with_store(|store, _signer, _runtime| {
                let snap = store.snapshot()?;
                BlobStoreGet::get(
                    &snap,
                    Inline::<inlineencodings::Handle<blobencodings::RawBytes>>::new(
                        selected.artifact_blob.expect("artifact_blob"),
                    ),
                )
                .map_err(|e| anyhow!("read artifact blob: {e:?}"))
            })
            .unwrap();
        assert_eq!(pile_bytes.as_ref(), v1.bytes.as_slice());
        let loaded = LoadedFaculty::load_verified_bytes(
            v1.build_inputs,
            v1.artifact_resource,
            pile_bytes.as_ref(),
        )
        .expect("load pile-built Rust guest");
        assert_eq!(loaded.guest_runtime(), FacultyGuestRuntime::Native);
        assert!(!loaded.resolves_lean_initialize());
        assert!(!loaded.initialized_lean_runtime());
        assert_eq!(
            loaded.export_kind(RUST_GUEST_EXPORT),
            Some(FacultyExportKind::HostBytes)
        );
        assert_eq!(loaded.export_kind("erlkonig_not_exported"), None);
    }

    let runtime: Arc<dyn LoadedFacultyRuntime> =
        Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
            faculty_col.handle(),
            sel_col.handle(),
        ]));
    let dispatch = f.dispatch(Arc::clone(&runtime), &[]);
    let mut server = open_session(&dispatch);
    assert!(
        list_tool_names(&mut server, 2)
            .iter()
            .any(|n| n == "rust_hello")
    );

    // 1. v1 through the real precompiled path.
    assert_eq!(
        call_text(&rpc_call(
            &mut server,
            3,
            "rust_hello",
            json!({"workspace": ws_hex, "name": "Ada"}),
        )),
        "rust-hello v1: Ada"
    );
    let missing = rpc_call(&mut server, 4, "rust_hello", json!({"workspace": ws_hex}));
    assert_eq!(missing["result"]["isError"], Value::Bool(true), "{missing}");
    assert!(
        missing.to_string().contains("argument name is required"),
        "{missing}"
    );
    let panicked = rpc_call(
        &mut server,
        5,
        "rust_hello",
        json!({"workspace": ws_hex, "name": "panic"}),
    );
    assert_eq!(
        panicked["result"]["isError"],
        Value::Bool(true),
        "{panicked}"
    );
    assert!(panicked.to_string().contains("code -5"), "{panicked}");

    // 2. Pin an in-flight v1 call across the swap.
    let gate = f._dir.path().join("rust-pile-gate");
    let gate_str = gate.to_str().unwrap().to_owned();
    let entered = std::path::PathBuf::from(format!("{gate_str}.entered"));
    let release = std::path::PathBuf::from(format!("{gate_str}.release"));
    let bg_binding = f.binding();
    let bg_pile = f.layout.default_pile();
    let bg_signer = f.signer.clone();
    let bg_storage = f.storage.clone();
    let bg_runtime = Arc::clone(&runtime);
    let bg_args = json!({"workspace": ws_hex, "name": "pinned", "gate": gate_str});
    let inflight = std::thread::spawn(move || {
        let dispatch_bg =
            WorkspaceDispatch::with_shared_storage(bg_binding, bg_storage, move || {
                let mut node = NodeStore::open(&bg_pile, bg_signer.clone())?;
                let view = node.config()?;
                node.close()?;
                Ok(view)
            })
            .unwrap()
            .with_loaded_faculty_runtime(bg_runtime);
        let mut bg_server = open_session(&dispatch_bg);
        rpc_call(&mut bg_server, 10, "rust_hello", bg_args)
    });
    wait_for_path(&entered, "in-flight v1 guest to enter its gate");

    // 3. Hot-swap to v2 while v1 is still executing inside the guest.
    let sel2 =
        select_workspace_tool(&f.storage, sel_col, "rust_hello", Some(rev_v2), &[sel1]).unwrap();
    assert_eq!(
        call_text(&rpc_call(
            &mut server,
            11,
            "rust_hello",
            json!({"workspace": ws_hex, "name": "Grace"}),
        )),
        "rust-hello v2: Grace"
    );
    assert!(!inflight.is_finished(), "v1 call must still be in flight");
    std::fs::write(&release, b"").unwrap();
    assert_eq!(
        call_text(&inflight.join().unwrap()),
        "rust-hello v1: pinned",
        "in-flight call must finish on its pinned v1 revision"
    );

    // 4. Roll back to v1 on the same open session.
    let _sel_back =
        select_workspace_tool(&f.storage, sel_col, "rust_hello", Some(rev_v1), &[sel2]).unwrap();
    assert_eq!(
        call_text(&rpc_call(
            &mut server,
            12,
            "rust_hello",
            json!({"workspace": ws_hex, "name": "Ada"}),
        )),
        "rust-hello v1: Ada"
    );
}

/// A precompiled artifact with no source bundle is refused by its declared
/// target. The bytes are a guest built for this very host, so without the
/// check the call would simply succeed.
#[test]
fn precompiled_only_revision_for_another_target_is_refused_before_loading() {
    let f = Fixture::new();
    let k_root = SigningKey::from_bytes(&[95; 32]);
    let scratch = f._dir.path().join("rust-foreign-target");
    let (src, art) = compile_rust_guest_from_pile(&f, 1, &k_root, &scratch);

    let faculty_col = f.private_collection("foreign-target-faculties");
    let sel_col = f.private_collection("foreign-target-selection");
    let publish = |target: &str, supersedes: &[Id]| -> Id {
        publish_tool_revision(
            &f.storage,
            faculty_col,
            "rust_hello",
            "Rust guest with a declared target",
            RUST_HELLO_SCHEMA,
            &[],
            RUST_GUEST_EXPORT,
            Some(src.as_bytes()),
            Some(&ArtifactPublish {
                bytes: &art.bytes,
                build_input_digest: &hex::encode(art.build_inputs.as_bytes()),
                artifact_digest: &hex::encode(art.artifact_resource.as_bytes()),
                target,
                toolchain: None,
            }),
            supersedes,
        )
        .unwrap()
    };
    let foreign = publish("riscv64gc-unknown-linux-musl", &[]);
    let local = publish(HOST_TARGET, &[foreign]);

    let sel = select_workspace_tool(&f.storage, sel_col, "rust_hello", Some(foreign), &[]).unwrap();
    let ws = f.register_workspace(
        "Foreign target WS",
        [
            (FACULTY_SCOPE_ID, faculty_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col.handle()),
        ],
    );
    let ws_hex = format!("{ws:X}");
    let runtime: Arc<dyn LoadedFacultyRuntime> =
        Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
            faculty_col.handle(),
            sel_col.handle(),
        ]));
    let dispatch = f.dispatch(runtime, &[]);
    let mut server = open_session(&dispatch);

    let refused = rpc_call(
        &mut server,
        2,
        "rust_hello",
        json!({"workspace": ws_hex, "name": "Ada"}),
    )
    .to_string();
    assert!(
        refused.contains("was compiled for riscv64gc-unknown-linux-musl")
            && refused.contains(HOST_TARGET),
        "{refused}"
    );

    // Control: the same bytes under this host's target load and answer.
    select_workspace_tool(&f.storage, sel_col, "rust_hello", Some(local), &[sel]).unwrap();
    assert_eq!(
        call_text(&rpc_call(
            &mut server,
            3,
            "rust_hello",
            json!({"workspace": ws_hex, "name": "Ada"}),
        )),
        "rust-hello v1: Ada"
    );
}

/// The source bundle of the guest [`compile_rust_guest_from_pile`] builds.
fn rust_guest_bundle(lib_rs: &str) -> crate::rust_faculty::OwnedRustSourceBundle {
    use crate::faculty_artifact::FacultyExportSpec;
    use crate::rust_faculty::{OwnedRustSourceBundle, OwnedRustSourceFile};
    use triblespace::core::blob::IntoBlob;

    let file = |path: &str, text: &str| OwnedRustSourceFile {
        path: path.into(),
        blob_handle: IntoBlob::<blobencodings::UTF8String>::to_blob(text.to_owned()).get_handle(),
    };
    OwnedRustSourceBundle {
        crate_root: "lib.rs".into(),
        files: vec![
            file("lib.rs", lib_rs),
            file("abi.rs", RUST_PILE_GUEST_ABI_RS),
        ],
        exports: vec![FacultyExportSpec::host_bytes(RUST_GUEST_EXPORT)],
        kit: None,
    }
}

/// Publish `rust_hello` with `bundle` beside an artifact labelled `target`
/// and `toolchain`.
#[allow(clippy::too_many_arguments)]
fn publish_rust_hello_with_bundle(
    f: &Fixture,
    faculty_col: Collection<blobencodings::SimpleArchive>,
    bundle: &crate::rust_faculty::OwnedRustSourceBundle,
    sources: &[&str],
    art: &crate::faculty_artifact::CompiledArtifact,
    target: &str,
    toolchain: Option<&str>,
    supersedes: &[Id],
) -> Id {
    let bundle_bytes = bundle.encode();
    let source_digest = hex::encode(blake3::hash(&bundle_bytes).as_bytes());
    publish_tool_revision_with_bundle(
        &f.storage,
        faculty_col,
        "rust_hello",
        "Rust guest carrying its source bundle",
        RUST_HELLO_SCHEMA,
        &[],
        &[],
        &[],
        RUST_GUEST_EXPORT,
        sources.first().map(|s| s.as_bytes()),
        Some(&SourceBundlePublish {
            bundle_bytes: &bundle_bytes,
            module_sources: sources,
            source_digest: &source_digest,
        }),
        Some(&ArtifactPublish {
            bytes: &art.bytes,
            build_input_digest: &hex::encode(art.build_inputs.as_bytes()),
            artifact_digest: &hex::encode(art.artifact_resource.as_bytes()),
            target,
            toolchain,
        }),
        supersedes,
    )
    .unwrap()
}

/// A Rust revision whose artifact was built for another target carries an
/// ERSB bundle, so this host rebuilds it with its own rustc and it answers
/// exactly like the original artifact does.
#[test]
fn foreign_target_rust_revision_rebuilds_from_its_source_bundle_and_answers_like_the_original() {
    let f = Fixture::new();
    let k_root = SigningKey::from_bytes(&[96; 32]);
    let scratch = f._dir.path().join("rust-ersb-foreign");
    let (src, art) = compile_rust_guest_from_pile(&f, 1, &k_root, &scratch);

    let faculty_col = f.private_collection("ersb-foreign-faculties");
    let sel_col = f.private_collection("ersb-foreign-selection");
    let bundle = rust_guest_bundle(&src);
    let original = publish_tool_revision(
        &f.storage,
        faculty_col,
        "rust_hello",
        "Rust guest built on this host",
        RUST_HELLO_SCHEMA,
        &[],
        RUST_GUEST_EXPORT,
        Some(src.as_bytes()),
        Some(&ArtifactPublish {
            bytes: &art.bytes,
            build_input_digest: &hex::encode(art.build_inputs.as_bytes()),
            artifact_digest: &hex::encode(art.artifact_resource.as_bytes()),
            target: HOST_TARGET,
            toolchain: None,
        }),
        &[],
    )
    .unwrap();
    // The artifact bytes are this host's, but labelled for another target and
    // toolchain, so they must not be loaded; only the bundle can serve.
    let foreign = publish_rust_hello_with_bundle(
        &f,
        faculty_col,
        &bundle,
        &[&src, RUST_PILE_GUEST_ABI_RS],
        &art,
        "riscv64gc-unknown-linux-musl",
        Some("rustc 0.0.0-foreign"),
        &[original],
    );

    let sel =
        select_workspace_tool(&f.storage, sel_col, "rust_hello", Some(original), &[]).unwrap();
    let ws = f.register_workspace(
        "ERSB foreign target WS",
        [
            (FACULTY_SCOPE_ID, faculty_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col.handle()),
        ],
    );
    let ws_hex = format!("{ws:X}");
    let runtime = Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
        faculty_col.handle(),
        sel_col.handle(),
    ]));
    let dispatch = f.dispatch(Arc::clone(&runtime) as Arc<dyn LoadedFacultyRuntime>, &[]);
    let mut server = open_session(&dispatch);
    let args = json!({"workspace": ws_hex, "name": "Ada"});

    let from_original = call_text(&rpc_call(&mut server, 2, "rust_hello", args.clone()));
    assert_eq!(from_original, "rust-hello v1: Ada");
    assert!(runtime.loaded_modules.lock().unwrap().is_empty());

    select_workspace_tool(&f.storage, sel_col, "rust_hello", Some(foreign), &[sel]).unwrap();
    let rebuilt = rpc_call(&mut server, 3, "rust_hello", args);
    assert_eq!(call_text(&rebuilt), from_original, "{rebuilt}");
    assert_eq!(
        runtime.loaded_modules.lock().unwrap().len(),
        1,
        "the foreign revision must be served by a local rebuild"
    );
    assert!(
        runtime.toolchain.lock().unwrap().is_none(),
        "a Rust rebuild must not discover the Lean toolchain"
    );
}

/// A target-matching Rust revision with a source bundle loads its published
/// artifact whatever rustc version it was labelled with: a Rust guest needs no
/// rustc to run, so neither rustc nor Lean is asked and nothing is rebuilt.
#[test]
fn target_matching_rust_revision_loads_as_published_without_asking_any_compiler() {
    let f = Fixture::new();
    let k_root = SigningKey::from_bytes(&[97; 32]);
    let scratch = f._dir.path().join("rust-ersb-same-target");
    let (src, art) = compile_rust_guest_from_pile(&f, 1, &k_root, &scratch);
    let rustc_version = crate::rust_faculty::RustToolchain::discover()
        .unwrap()
        .version;

    let faculty_col = f.private_collection("ersb-same-target-faculties");
    let sel_col = f.private_collection("ersb-same-target-selection");
    let bundle = rust_guest_bundle(&src);
    let sources = [src.as_str(), RUST_PILE_GUEST_ABI_RS];
    let same_rustc = publish_rust_hello_with_bundle(
        &f,
        faculty_col,
        &bundle,
        &sources,
        &art,
        HOST_TARGET,
        Some(&rustc_version),
        &[],
    );
    let other_rustc = publish_rust_hello_with_bundle(
        &f,
        faculty_col,
        &bundle,
        &sources,
        &art,
        HOST_TARGET,
        Some("rustc 0.0.0-other"),
        &[same_rustc],
    );

    let sel =
        select_workspace_tool(&f.storage, sel_col, "rust_hello", Some(same_rustc), &[]).unwrap();
    let ws = f.register_workspace(
        "ERSB same target WS",
        [
            (FACULTY_SCOPE_ID, faculty_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col.handle()),
        ],
    );
    let ws_hex = format!("{ws:X}");
    let runtime = Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
        faculty_col.handle(),
        sel_col.handle(),
    ]));
    let dispatch = f.dispatch(Arc::clone(&runtime) as Arc<dyn LoadedFacultyRuntime>, &[]);
    let mut server = open_session(&dispatch);
    let args = json!({"workspace": ws_hex, "name": "Ada"});

    let precompiled = rpc_call(&mut server, 2, "rust_hello", args.clone());
    assert_eq!(
        call_text(&precompiled),
        "rust-hello v1: Ada",
        "{precompiled}"
    );
    assert!(
        runtime.loaded_modules.lock().unwrap().is_empty(),
        "an artifact built by this rustc must load as published"
    );
    assert!(
        runtime.toolchain.lock().unwrap().is_none(),
        "comparing a Rust artifact's toolchain must not discover Lean"
    );

    select_workspace_tool(&f.storage, sel_col, "rust_hello", Some(other_rustc), &[sel]).unwrap();
    let other = rpc_call(&mut server, 3, "rust_hello", args);
    assert_eq!(call_text(&other), "rust-hello v1: Ada", "{other}");
    assert!(
        runtime.loaded_modules.lock().unwrap().is_empty(),
        "another rustc label is no reason to rebuild a Rust artifact"
    );
    assert!(runtime.toolchain.lock().unwrap().is_none());
    assert!(
        runtime.rust_toolchain.lock().unwrap().is_none(),
        "loading a target-matching Rust artifact must not ask rustc"
    );
}

/// A Rust bundle naming a kit this host has not registered (by digest, even
/// if a kit of the same name is registered) is refused by the kit's name, and
/// a bundle that is neither Lean nor Rust is refused with the revision id.
#[test]
fn rust_bundle_naming_an_unregistered_kit_or_an_unknown_bundle_is_refused_by_name() {
    use crate::rust_faculty::{RustDepKit, RustKitFile, RustKitIdentity, RustKitSource};

    let f = Fixture::new();
    let faculty_col = f.private_collection("ersb-kit-faculties");
    let sel_col = f.private_collection("ersb-kit-selection");
    let wanted_digest = [0xAB; 32];
    let mut bundle = rust_guest_bundle("unused");
    bundle.kit = Some(RustKitIdentity {
        name: "guest-kit".into(),
        digest: wanted_digest,
    });
    let art = crate::faculty_artifact::CompiledArtifact {
        build_inputs: CapabilityResource::new([1; 32]),
        artifact_resource: CapabilityResource::new([2; 32]),
        artifact_blake3: [3; 32],
        bytes: b"FOREIGN-BYTES".to_vec(),
    };
    let missing_kit = publish_rust_hello_with_bundle(
        &f,
        faculty_col,
        &bundle,
        &[],
        &art,
        "riscv64gc-unknown-linux-musl",
        Some("rustc 0.0.0-foreign"),
        &[],
    );

    let unknown_bytes = b"XRSB\x01not-a-bundle-this-host-knows";
    let unknown_digest = hex::encode(blake3::hash(unknown_bytes).as_bytes());
    let unknown = publish_tool_revision_with_bundle(
        &f.storage,
        faculty_col,
        "rust_hello",
        "Revision with an unknown source bundle",
        RUST_HELLO_SCHEMA,
        &[],
        &[],
        &[],
        RUST_GUEST_EXPORT,
        None,
        Some(&SourceBundlePublish {
            bundle_bytes: unknown_bytes,
            module_sources: &[],
            source_digest: &unknown_digest,
        }),
        // Same target and a toolchain label, so the precompiled check itself
        // meets the unknown magic: it must ask no compiler.
        Some(&ArtifactPublish {
            bytes: b"FOREIGN-BYTES",
            build_input_digest: &hex::encode([1u8; 32]),
            artifact_digest: &hex::encode([2u8; 32]),
            target: HOST_TARGET,
            toolchain: Some("rustc 0.0.0-unknown"),
        }),
        &[missing_kit],
    )
    .unwrap();

    let sel =
        select_workspace_tool(&f.storage, sel_col, "rust_hello", Some(missing_kit), &[]).unwrap();
    let ws = f.register_workspace(
        "ERSB kit WS",
        [
            (FACULTY_SCOPE_ID, faculty_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col.handle()),
        ],
    );
    let ws_hex = format!("{ws:X}");
    // Registered under the very name the bundle uses, but with another source digest.
    let same_name_kit = RustDepKit {
        source_digest: [0xCD; 32],
        direct: BTreeMap::from([("foo".into(), "libfoo-1.rlib".into())]),
        files: vec![RustKitFile {
            file_name: "libfoo-1.rlib".into(),
            source: RustKitSource::Disk("/nonexistent/libfoo-1.rlib".into()),
            blake3: [7; 32],
        }],
    };
    assert_ne!(same_name_kit.source_digest().unwrap(), wanted_digest);
    let kits = Arc::new(std::sync::RwLock::new(BTreeMap::from([(
        "guest-kit".to_owned(),
        same_name_kit,
    )])));
    let runtime = Arc::new(
        WorkspaceFacultyRuntime::with_host_trusted_collections([
            faculty_col.handle(),
            sel_col.handle(),
        ])
        .with_rust_dep_kits(kits),
    );
    let dispatch = f.dispatch(Arc::clone(&runtime) as Arc<dyn LoadedFacultyRuntime>, &[]);
    let mut server = open_session(&dispatch);
    let args = json!({"workspace": ws_hex, "name": "Ada"});

    let refused = rpc_call(&mut server, 2, "rust_hello", args.clone());
    assert_eq!(refused["result"]["isError"], Value::Bool(true), "{refused}");
    let refused = refused.to_string();
    assert!(
        refused.contains(&format!("{missing_kit:X}"))
            && refused.contains("Rust dependency kit \\\"guest-kit\\\"")
            && refused.contains(&hex::encode(wanted_digest)),
        "{refused}"
    );
    assert!(
        runtime.rust_toolchain.lock().unwrap().is_none()
            && runtime.toolchain.lock().unwrap().is_none(),
        "a missing kit is refused before any compiler is discovered"
    );

    select_workspace_tool(&f.storage, sel_col, "rust_hello", Some(unknown), &[sel]).unwrap();
    let refused = rpc_call(&mut server, 3, "rust_hello", args).to_string();
    assert!(
        refused.contains(&format!(
            "faculty revision {unknown:X} carries a source bundle this host cannot rebuild"
        )),
        "{refused}"
    );
    assert!(
        runtime.toolchain.lock().unwrap().is_none()
            && runtime.rust_toolchain.lock().unwrap().is_none(),
        "an unknown bundle must not discover any compiler"
    );
}

/// Cross-host rebuild of a kit-linked Rust guest (`goals_list`): a bundle
/// published on a foreign target carrying `kit.source_digest` matches this
/// host's own compiled `RustDepKit` (different registration name and different
/// compiled `.rlib`/`.dylib` bytes, same `source_digest`), rebuilds locally
/// with `rustc`, and matches hosted `Goals::board` byte for byte.
#[test]
fn foreign_target_kit_linked_rust_goals_revision_rebuilds_against_local_compiled_kit() {
    use std::path::PathBuf;

    use crate::faculty_artifact::FacultyExportSpec;
    use crate::rust_faculty::{
        OwnedRustSourceBundle, RustBuildSpec, RustDepKit, RustKitFile, RustKitSource, RustSourceFile,
    };

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let guests_dir = manifest_dir.join("../../guests");
    let kit_target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from);
    let local_kit = RustDepKit::from_cargo_build(
        &guests_dir,
        "erlkonig-goals-guest",
        &["anybytes", "anyhow", "erlkonig_guest", "triblespace"],
        &kit_target,
    )
    .expect("build local host RustDepKit");
    eprintln!(
        "erlkonig-goals-guest kit source_digest={} compiled_digest={} host={}",
        hex::encode(local_kit.source_digest),
        hex::encode(local_kit.digest().unwrap()),
        crate::HOST_TARGET,
    );

    // Simulate a foreign publisher's compiled kit: identical `source_digest`,
    // completely different compiled artifact filename/bytes (as macOS vs Linux).
    let foreign_kit = RustDepKit {
        source_digest: local_kit.source_digest,
        direct: BTreeMap::from([("erlkonig_guest".into(), "libforeign_guest.rlib".into())]),
        files: vec![RustKitFile {
            file_name: "libforeign_guest.rlib".into(),
            source: RustKitSource::Disk(PathBuf::from("/foreign-host/libforeign_guest.rlib")),
            blake3: [0xEE; 32],
        }],
    };
    assert_ne!(foreign_kit.digest().unwrap(), local_kit.digest().unwrap());
    assert_eq!(foreign_kit.source_digest, local_kit.source_digest);

    let raw_lib = std::fs::read_to_string(guests_dir.join("goals/src/lib.rs")).unwrap();
    let lib_src = raw_lib
        .replace(
            "#[path = \"../../../../faculties/src/schemas/compass.rs\"]\n",
            "",
        )
        .replace(
            "#[path = \"../../../../faculties/src/goals/read.rs\"]\n",
            "",
        );
    let compass_src =
        std::fs::read_to_string(manifest_dir.join("../../../faculties/src/schemas/compass.rs"))
            .unwrap();
    let read_src =
        std::fs::read_to_string(manifest_dir.join("../../../faculties/src/goals/read.rs")).unwrap();

    let h = |s: &str| {
        triblespace::core::blob::IntoBlob::<triblespace::prelude::blobencodings::UTF8String>::to_blob(
            s.to_owned(),
        )
        .get_handle()
    };
    let foreign_spec = RustBuildSpec {
        crate_root: "lib.rs",
        files: vec![
            RustSourceFile {
                path: "lib.rs",
                blob_handle: h(&lib_src),
            },
            RustSourceFile {
                path: "compass.rs",
                blob_handle: h(&compass_src),
            },
            RustSourceFile {
                path: "read.rs",
                blob_handle: h(&read_src),
            },
        ],
        exports: vec![FacultyExportSpec::host_bytes("erlkonig_goals_list")],
        kit: Some(&foreign_kit),
    };
    let bundle = OwnedRustSourceBundle::from_spec(&foreign_spec, Some("mac-guest-kit")).unwrap();
    let bundle_bytes = bundle.encode();
    let source_digest_hex = hex::encode(crate::lean_faculty::source_bundle_digest(&bundle_bytes));

    let f = Fixture::new();
    let faculty_col = f.private_collection("ersb-kit-cross-faculties");
    let sel_col = f.private_collection("ersb-kit-cross-selection");
    let compass_col = f.private_collection("ersb-kit-cross-compass");
    let ws = f.register_workspace(
        "Cross-Host Kit Goals WS",
        [
            (FACULTY_SCOPE_ID, faculty_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col.handle()),
            (
                faculties::schemas::compass::DEFAULT_SCOPE_ID,
                compass_col.handle(),
            ),
        ],
    );
    let ws_hex = format!("{ws:X}");

    // Seed one real goal via built-in `goals_add` and capture hosted `goals_list`.
    let baseline_dispatch = f.dispatch(
        Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([]))
            as Arc<dyn LoadedFacultyRuntime>,
        &[],
    );
    let mut base_server = open_session(&baseline_dispatch);
    call_text(&rpc_call(
        &mut base_server,
        2,
        "goals_add",
        json!({"workspace": ws_hex, "title": "Cross-host kit rebuild goal", "tags": ["rust"]}),
    ));
    let expected_board = call_text(&rpc_call(
        &mut base_server,
        3,
        "goals_list",
        json!({"workspace": ws_hex}),
    ));
    assert!(
        expected_board.contains("Cross-host kit rebuild goal"),
        "{expected_board}"
    );

    // Publish the foreign-target ERSB revision (no valid native artifact for this host).
    let rev = publish_tool_revision_with_bundle(
        &f.storage,
        faculty_col,
        "goals_list",
        "Foreign-target kit-linked Rust goals_list",
        GOALS_LIST_SCHEMA,
        &[faculties::schemas::compass::DEFAULT_SCOPE_ID],
        &[],
        &[],
        "erlkonig_goals_list",
        Some(lib_src.as_bytes()),
        Some(&SourceBundlePublish {
            bundle_bytes: &bundle_bytes,
            module_sources: &[&lib_src, &compass_src, &read_src],
            source_digest: &source_digest_hex,
        }),
        Some(&ArtifactPublish {
            bytes: b"FOREIGN-MACHO-OR-ELF-BYTES",
            build_input_digest: &hex::encode([0x11u8; 32]),
            artifact_digest: &hex::encode([0x22u8; 32]),
            target: "riscv64gc-unknown-linux-musl",
            toolchain: Some("rustc 0.0.0-foreign"),
        }),
        &[],
    )
    .unwrap();
    select_workspace_tool_pinned_with_source(
        &f.storage,
        sel_col,
        "goals_list",
        rev,
        None,
        None,
        Some(&source_digest_hex),
        &[],
        &[],
        &[],
    )
    .unwrap();

    // Register `local_kit` under a DIFFERENT local name ("linux-guest-kit") and
    // exclude built-in `goals_list` so only the locally rebuilt Rust guest can answer.
    let cache_dir = f.layout.dir.join("cross-host-kit-cache");
    let kits = Arc::new(std::sync::RwLock::new(BTreeMap::from([(
        "linux-guest-kit".to_owned(),
        local_kit.clone(),
    )])));
    let runtime = Arc::new(
        WorkspaceFacultyRuntime::with_host_trusted_collections([
            faculty_col.handle(),
            sel_col.handle(),
        ])
        .with_local_cache_dir(cache_dir.clone())
        .with_rust_dep_kits(Arc::clone(&kits)),
    );
    let dispatch = f.dispatch(
        Arc::clone(&runtime) as Arc<dyn LoadedFacultyRuntime>,
        &["goals_list"],
    );
    let mut server = open_session(&dispatch);
    let rebuilt_board = call_text(&rpc_call(
        &mut server,
        2,
        "goals_list",
        json!({"workspace": ws_hex}),
    ));
    assert_eq!(rebuilt_board, expected_board);
    assert_eq!(
        runtime.loaded_modules.lock().unwrap().len(),
        1,
        "local rebuild must cache one compiled module"
    );
    assert!(
        runtime.toolchain.lock().unwrap().is_none(),
        "rebuilding a Rust ERSB bundle must never discover Lean"
    );
    assert!(
        runtime.rust_toolchain.lock().unwrap().is_some(),
        "rebuilding a foreign-target Rust ERSB bundle must use rustc"
    );

    // Cold runtime pointing at the same disk cache with a DIFFERENT compiled kit
    // digest (same source_digest) must compute a distinct cache key and never
    // reuse the stale cached artifact built against the previous local kit.
    let tc = runtime.rust_toolchain.lock().unwrap().clone().unwrap();
    let bundle_raw = *blake3::hash(&bundle_bytes).as_bytes();
    let key_before = crate::rust_faculty::local_cache_key(
        bundle_raw,
        &tc.version,
        &tc.target_triple,
        Some(&local_kit.digest().unwrap()),
    );
    let key_after = crate::rust_faculty::local_cache_key(
        bundle_raw,
        &tc.version,
        &tc.target_triple,
        Some(&foreign_kit.digest().unwrap()),
    );
    assert_ne!(key_before, key_after);
    assert!(
        cache_dir
            .join(format!("{}.bin", hex::encode(key_before)))
            .is_file()
    );
    assert!(
        !cache_dir
            .join(format!("{}.bin", hex::encode(key_after)))
            .is_file()
    );
}

#[test]
fn pile_built_rust_goals_list_hotswaps_with_lean_and_rolls_back_through_mcp() {
    use crate::faculty_artifact::{
        ACTION_FACULTY_COMPILE, ACTION_FACULTY_LOAD, FacultyExportSpec, FacultyGuestRuntime,
        LoadedFaculty,
    };
    use crate::lean_faculty::{
        LeanBuildSpec, LeanModuleSource, LeanToolchain,
        build_input_resource as lean_build_input_resource,
        compile_authorized as lean_compile_authorized,
    };
    use crate::rust_faculty::{
        RustBuildSpec, RustDepKit, RustFacultyError, RustSourceFile, RustToolchain,
        build_input_resource as rust_build_input_resource,
        compile_authorized as rust_compile_authorized,
    };
    use std::num::NonZeroUsize;
    use std::path::PathBuf;
    use triblespace::core::blob::IntoBlob;
    use triblespace::core::capability::{
        CapabilityProof, CapabilityResource, QuorumOutcome, capability_action,
    };
    use triblespace::core::repo::{BlobStorePut, CapabilityProofStore};

    const ATREIDES_LEAN: &str = include_str!("../../lean/Atreides.lean");
    const BLAKE3_LEAN: &str = include_str!("../../lean/Blake3.lean");
    const TRIBLE_ID_LEAN: &str = include_str!("../../lean/TribleId.lean");
    const ATREIDES_HOST_LEAN: &str = include_str!("../../lean/AtreidesHost.lean");
    const GOALS_V2_LEAN: &str = include_str!("../../lean/GoalsV2.lean");
    const LEAN_MARKER_WRAPPER: &str = "\
import GoalsV2

@[export erlkonig_goals_list_lean_marked]
def goalsListLeanMarked (input : ByteArray) : IO ByteArray := do
  let body ← GoalsV2.goalsV2List input
  let text := (String.fromUTF8? body).getD \"\"
  pure (\"lean-goals-marked\\n\" ++ text).toUTF8
";

    let lean_tc = LeanToolchain::discover()
        .expect("Lean 4 toolchain must be installed for Lean/Rust swap test");
    let rust_tc = RustToolchain::discover()
        .expect("Rust toolchain must be installed for pile-built Rust goals_list test");

    // 1. Assemble the content-pinned Rust dependency kit once from `guests/`.
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let guests_dir = manifest_dir.join("../../guests");
    let kit_target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from);
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        "erlkonig-goals-guest",
        &["anybytes", "anyhow", "erlkonig_guest", "triblespace"],
        &kit_target,
    )
    .expect("build pinned Rust dependency kit");
    assert!(kit.direct.len() == 4 && kit.files.len() >= 4);

    let f = Fixture::new();
    let k_root = SigningKey::from_bytes(&[97; 32]);
    let trust = vec![k_root.verifying_key()];
    let one = NonZeroUsize::new(1).unwrap();
    let node_pub = f.signer.verifying_key();

    let faculty_col = f.private_collection("rust-lean-swap-faculties");
    let sel_col = f.private_collection("rust-lean-swap-selection");
    let goals_col = f.private_collection("rust-lean-swap-goals");

    // Seed a real board with multiple statuses, parent/child, tags, notes, and priority.
    let builtin_goals = {
        let mut routes = BTreeMap::new();
        routes.insert(GOALS_SCOPE, goals_col.handle());
        let g = Goals::with_storage(f.storage.clone().with_collections(routes));
        let parent = g
            .add(
                "Kit-built parent goal",
                faculties::goals::AddOptions {
                    status: "doing",
                    parent: None,
                    tags: &["urgent".to_owned(), "rust".to_owned()],
                    note: Some("First note"),
                    persona: None,
                },
            )
            .unwrap();
        let parent_hex = format!("{:x}", parent.goal);
        g.add(
            "Kit-built child goal",
            faculties::goals::AddOptions {
                status: "doing",
                parent: Some(&parent_hex),
                tags: &["rust".to_owned()],
                note: None,
                persona: None,
            },
        )
        .unwrap();
        let low = g
            .add(
                "Lower todo",
                faculties::goals::AddOptions {
                    status: "todo",
                    parent: None,
                    tags: &["backlog".to_owned()],
                    note: None,
                    persona: None,
                },
            )
            .unwrap();
        let high = g
            .add(
                "Higher todo",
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
            &format!("{:x}", high.goal),
            &format!("{:x}", low.goal),
            None,
        )
        .unwrap();
        g.add(
            "Shipped goal",
            faculties::goals::AddOptions {
                status: "done",
                parent: None,
                tags: &["shipped".to_owned()],
                note: None,
                persona: None,
            },
        )
        .unwrap();
        g
    };

    let grant_cap = |resource: CapabilityResource, action: Id| {
        f.storage
            .with_store(|store, _signer, _runtime| {
                let cap_blob = IntoBlob::<blobencodings::SimpleArchive>::to_blob(
                    entity! { capability_action: action }.facts().clone(),
                );
                let cap_h = store.put(cap_blob).map_err(|e| anyhow!("put cap: {e:?}"))?;
                store
                    .insert_proof(CapabilityProof::new(resource, &k_root, cap_h, node_pub))
                    .map_err(|e| anyhow!("insert proof: {e:?}"))?;
                store.flush().map_err(|e| anyhow!("flush: {e:?}"))?;
                Ok(())
            })
            .unwrap();
    };

    // 2. Compile Lean GoalsV2 (marked wrapper so live Lean vs Rust swaps are observable).
    let lean_compiled = {
        let (atr_h, b3_h, tid_h, host_h, g_h, wrap_h) = f
            .storage
            .with_store(|store, _signer, _runtime| {
                let atr_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                    .put(ATREIDES_LEAN.to_owned())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let b3_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                    .put(BLAKE3_LEAN.to_owned())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let tid_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                    .put(TRIBLE_ID_LEAN.to_owned())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let host_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                    .put(ATREIDES_HOST_LEAN.to_owned())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let g_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                    .put(GOALS_V2_LEAN.to_owned())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let wrap_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                    .put(LEAN_MARKER_WRAPPER.to_owned())
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("flush: {e:?}"))?;
                Ok((atr_h, b3_h, tid_h, host_h, g_h, wrap_h))
            })
            .unwrap();
        let spec = LeanBuildSpec {
            entry_module: "GoalsListLeanMarked",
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
                LeanModuleSource {
                    module_name: "GoalsListLeanMarked",
                    blob_handle: wrap_h,
                },
            ],
            exports: vec![FacultyExportSpec::host_bytes(
                "erlkonig_goals_list_lean_marked",
            )],
        };
        let inputs =
            lean_build_input_resource(&lean_tc.version, &lean_tc.target_triple, &spec).unwrap();
        grant_cap(inputs, ACTION_FACULTY_COMPILE);
        let build_dir = f._dir.path().join("lean-swap-build");
        let art = f
            .storage
            .with_store(|store, _signer, _runtime| {
                let snap = store.snapshot()?;
                lean_compile_authorized(&snap, &lean_tc, &trust, node_pub, one, &spec, &build_dir)
                    .map_err(|e| anyhow!("lean compile: {e}"))
            })
            .unwrap();
        std::fs::remove_dir_all(&build_dir).unwrap();
        grant_cap(art.artifact_resource, ACTION_FACULTY_LOAD);
        art
    };

    // 3. Store the 3 Rust `goals_list` source files in the pile and compile via `rust_faculty`
    //    with the pinned `RustDepKit` — no Cargo during guest compilation.
    let raw_lib = std::fs::read_to_string(guests_dir.join("goals/src/lib.rs")).unwrap();
    let rust_lib_src = raw_lib
        .replace(
            "#[path = \"../../../../faculties/src/schemas/compass.rs\"]\n",
            "",
        )
        .replace(
            "#[path = \"../../../../faculties/src/goals/read.rs\"]\n",
            "",
        );
    assert_ne!(rust_lib_src, raw_lib, "guest lib.rs #[path] lines moved");
    let compass_src =
        std::fs::read_to_string(manifest_dir.join("../../../faculties/src/schemas/compass.rs"))
            .unwrap();
    let read_src =
        std::fs::read_to_string(manifest_dir.join("../../../faculties/src/goals/read.rs")).unwrap();

    let (h_lib, h_compass, h_read) = f
        .storage
        .with_store(|store, _signer, _runtime| {
            let h_lib: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                .put(rust_lib_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_compass: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                .put(compass_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_read: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
                store.put(read_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_compass, h_read))
        })
        .unwrap();

    let rust_spec = RustBuildSpec {
        crate_root: "lib.rs",
        files: vec![
            RustSourceFile {
                path: "lib.rs",
                blob_handle: h_lib,
            },
            RustSourceFile {
                path: "compass.rs",
                blob_handle: h_compass,
            },
            RustSourceFile {
                path: "read.rs",
                blob_handle: h_read,
            },
        ],
        exports: vec![FacultyExportSpec::host_bytes("erlkonig_goals_list")],
        kit: Some(&kit),
    };
    let rust_inputs =
        rust_build_input_resource(&rust_tc.version, &rust_tc.target_triple, &rust_spec).unwrap();

    // Unauthorized compile is refused before rustc runs.
    let denied = f
        .storage
        .with_store(|store, _signer, _runtime| {
            let snap = store.snapshot()?;
            Ok(rust_compile_authorized(
                &snap,
                &rust_tc,
                &trust,
                node_pub,
                one,
                &rust_spec,
                &f._dir.path().join("rust-goals-denied"),
            ))
        })
        .unwrap();
    assert!(matches!(
        denied,
        Err(RustFacultyError::CompileRefused(QuorumOutcome::Unmet))
    ));

    grant_cap(rust_inputs, ACTION_FACULTY_COMPILE);
    let scratch_a = f._dir.path().join("rust-goals-pile-a");
    let scratch_b = f._dir.path().join("rust-goals-pile-b");
    let rust_compiled = f
        .storage
        .with_store(|store, _signer, _runtime| {
            let snap = store.snapshot()?;
            let a = rust_compile_authorized(
                &snap, &rust_tc, &trust, node_pub, one, &rust_spec, &scratch_a,
            )
            .map_err(|e| anyhow!("rust goals compile a: {e}"))?;
            let b = rust_compile_authorized(
                &snap, &rust_tc, &trust, node_pub, one, &rust_spec, &scratch_b,
            )
            .map_err(|e| anyhow!("rust goals compile b: {e}"))?;
            assert_eq!(
                a.bytes, b.bytes,
                "pile-built Rust goals_list must be byte-identical across scratch dirs"
            );
            Ok(a)
        })
        .unwrap();
    std::fs::remove_dir_all(&scratch_a).unwrap();
    std::fs::remove_dir_all(&scratch_b).unwrap();
    grant_cap(rust_compiled.artifact_resource, ACTION_FACULTY_LOAD);

    // Confirm distinct runtimes (Lean vs Native) on the verified artifact bytes.
    let loaded_lean = LoadedFaculty::load_verified_bytes(
        lean_compiled.build_inputs,
        lean_compiled.artifact_resource,
        &lean_compiled.bytes,
    )
    .unwrap();
    assert_eq!(loaded_lean.guest_runtime(), FacultyGuestRuntime::Lean);
    let loaded_rust = LoadedFaculty::load_verified_bytes(
        rust_compiled.build_inputs,
        rust_compiled.artifact_resource,
        &rust_compiled.bytes,
    )
    .unwrap();
    assert_eq!(loaded_rust.guest_runtime(), FacultyGuestRuntime::Native);

    // 4. Publish both revisions into the same faculty collection and hot-swap live:
    //    Lean -> Rust -> rollback to Lean on one open MCP session (built-in goals_list excluded).
    let rev_lean = publish_tool_revision(
        &f.storage,
        faculty_col,
        "goals_list",
        "Lean GoalsV2 (marked)",
        GOALS_LIST_SCHEMA,
        &[GOALS_SCOPE],
        "erlkonig_goals_list_lean_marked",
        Some(LEAN_MARKER_WRAPPER.as_bytes()),
        Some(&ArtifactPublish {
            bytes: &lean_compiled.bytes,
            build_input_digest: &hex::encode(lean_compiled.build_inputs.as_bytes()),
            artifact_digest: &hex::encode(lean_compiled.artifact_resource.as_bytes()),
            target: HOST_TARGET,
            toolchain: None,
        }),
        &[],
    )
    .unwrap();
    let rev_rust = publish_tool_revision(
        &f.storage,
        faculty_col,
        "goals_list",
        "Pile-built Rust goals_list (kit)",
        GOALS_LIST_SCHEMA,
        &[GOALS_SCOPE],
        "erlkonig_goals_list",
        Some(rust_lib_src.as_bytes()),
        Some(&ArtifactPublish {
            bytes: &rust_compiled.bytes,
            build_input_digest: &hex::encode(rust_compiled.build_inputs.as_bytes()),
            artifact_digest: &hex::encode(rust_compiled.artifact_resource.as_bytes()),
            target: HOST_TARGET,
            toolchain: None,
        }),
        &[rev_lean],
    )
    .unwrap();

    let sel_lean =
        select_workspace_tool(&f.storage, sel_col, "goals_list", Some(rev_lean), &[]).unwrap();
    let ws = f.register_workspace(
        "Lean/Rust goals_list swap WS",
        [
            (GOALS_SCOPE, goals_col.handle()),
            (FACULTY_SCOPE_ID, faculty_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col.handle()),
        ],
    );
    let ws_hex = format!("{ws:X}");

    let dispatch = f.dispatch(
        Arc::new(WorkspaceFacultyRuntime::new(trust, one)),
        &["goals_list"],
    );
    let mut server = open_session(&dispatch);

    let hosted_default = builtin_goals
        .board(faculties::goals::ListOptions {
            statuses: &[],
            tags: &[],
            all: false,
        })
        .unwrap()
        .text;
    let hosted_all = builtin_goals
        .board(faculties::goals::ListOptions {
            statuses: &[],
            tags: &[],
            all: true,
        })
        .unwrap()
        .text;
    let hosted_urgent = builtin_goals
        .board(faculties::goals::ListOptions {
            statuses: &[],
            tags: &["urgent".to_owned()],
            all: false,
        })
        .unwrap()
        .text;

    // Start on Lean.
    let lean_out = call_text(&rpc_call(
        &mut server,
        2,
        "goals_list",
        json!({"workspace": ws_hex}),
    ));
    assert_eq!(lean_out, format!("lean-goals-marked\n{hosted_default}"));

    // Hot-swap live to pile-built Rust goals_list on the same open MCP session.
    let sel_rust = select_workspace_tool(
        &f.storage,
        sel_col,
        "goals_list",
        Some(rev_rust),
        &[sel_lean],
    )
    .unwrap();
    assert_eq!(
        call_text(&rpc_call(
            &mut server,
            3,
            "goals_list",
            json!({"workspace": ws_hex}),
        )),
        hosted_default
    );
    assert_eq!(
        call_text(&rpc_call(
            &mut server,
            4,
            "goals_list",
            json!({"workspace": ws_hex, "all": true}),
        )),
        hosted_all
    );
    assert_eq!(
        call_text(&rpc_call(
            &mut server,
            5,
            "goals_list",
            json!({"workspace": ws_hex, "tags": ["urgent"]}),
        )),
        hosted_urgent
    );

    // Roll back live to Lean on the same open MCP session.
    let _sel_back = select_workspace_tool(
        &f.storage,
        sel_col,
        "goals_list",
        Some(rev_lean),
        &[sel_rust],
    )
    .unwrap();
    assert_eq!(
        call_text(&rpc_call(
            &mut server,
            6,
            "goals_list",
            json!({"workspace": ws_hex}),
        )),
        format!("lean-goals-marked\n{hosted_default}")
    );
}

#[test]
fn scoped_guest_commit_preserves_run_metadata_and_refuses_a_read_only_session() -> Result<()> {
    use triblespace::core::collection::{CollectionRead, CollectionRecord, CollectionRecordSelector};
    use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
    use triblespace::prelude::*;
    use faculties::schemas::spawn::spawn as attrs;
    let f = Fixture::new();
    let root = f.private_collection("guest-authority").handle();
    let person = *genid();
    let run = *genid();
    let other = *genid();
    let host = |run, writable| ScopedWorkspaceHost {
        workspace_id: *genid(),
        allowed_roles: [GOALS_SCOPE].into(),
        allowed_write_roles: [GOALS_SCOPE].into(),
        scoped_storage: f.storage.with_run_scope(person, run, writable)
            .with_collections([(GOALS_SCOPE, root)].into()),
    };
    let row = entity! { _ @ triblespace::core::metadata::tag: GOALS_SCOPE };
    let error = host(*genid(), false).commit_role_fragment(GOALS_SCOPE, row.clone()).unwrap_err();
    assert!(format!("{error:#}").contains("read-only"), "{error:#}");
    for id in [run,other] {
        host(id,true).commit_role_fragment(GOALS_SCOPE,row.clone())?;
    }
    f.storage.with_authored(|writer,_|{
        let snapshot = writer.store().snapshot()?;
        let mut data = BTreeSet::new();
        let mut authors = BTreeSet::new();
        for record in snapshot.select_records(&[CollectionRecordSelector::Collection(root)].into())? {
            let CollectionRecord::Commit(claim)=record else {continue};
            claim.verify_strict()?;
            data.insert(claim.data());
            let metadata:TribleSet=BlobStoreGet::get(&snapshot,claim.metadata())?;
            authors.extend(find!((r:Id,p:Id),pattern!(&metadata,[{?r @ attrs::persona: ?p}])));
        }
        assert_eq!(data.len(),1);
        assert_eq!(authors,BTreeSet::from([(run,person),(other,person)]));
        Ok(())
    })
}

#[test]
fn faculty_compile_publish_reuses_matching_pile_artifact_without_recompiling_and_recompiles_on_source_change() {
    let f = Fixture::new();
    let faculty_col = f.private_collection("pile-reuse-pub-faculties");
    let sel_col = f.private_collection("pile-reuse-pub-selection");

    // Trust both collections in the fixture NodeStore so live MCP `faculty_compile_publish` works.
    {
        let mut node = NodeStore::open(&f.layout.default_pile(), f.signer.clone()).unwrap();
        let view = node.config().unwrap();
        node.set_trusted_faculty_collection(&view, faculty_col.handle(), true)
            .unwrap();
        let view = node.config().unwrap();
        node.set_trusted_faculty_collection(&view, sel_col.handle(), true)
            .unwrap();
        node.close().unwrap();
    }

    let ws = f.register_workspace(
        "Pile Reuse Publish WS",
        [
            (FACULTY_SCOPE_ID, faculty_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col.handle()),
        ],
    );
    let ws_hex = format!("{ws:X}");
    let runtime = Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
        faculty_col.handle(),
        sel_col.handle(),
    ]));
    let dispatch = f.dispatch(Arc::clone(&runtime) as Arc<dyn LoadedFacultyRuntime>, &[]);
    let mut server = open_session(&dispatch);

    let src_v1 = RUST_PILE_GUEST_LIB_RS.replace("__ERLKONIG_GUEST_VERSION__", "1");
    let src_v2 = RUST_PILE_GUEST_LIB_RS.replace("__ERLKONIG_GUEST_VERSION__", "2");

    crate::faculty_mcp::reset_compile_publish_invocations();

    // 1. First publish: compiles once and publishes into `faculty_col`.
    let resp1_msg = rpc_call(
        &mut server,
        2,
        "faculty_compile_publish",
        json!({
            "workspace": ws_hex,
            "language": "rust",
            "crate_root": "lib.rs",
            "files": [
                {"path": "lib.rs", "source": src_v1},
                {"path": "abi.rs", "source": RUST_PILE_GUEST_ABI_RS},
            ],
            "tools": [{
                "name": "rust_reuse_a",
                "description": "First tool from pile-built crate",
                "input_schema": RUST_HELLO_SCHEMA,
                "entry_symbol": RUST_GUEST_EXPORT,
            }],
        }),
    );
    let resp1: Value = serde_json::from_str(&call_text(&resp1_msg)).expect("resp1 json");
    assert_eq!(resp1["reused_artifact"], json!(false), "{resp1}");
    assert_eq!(crate::faculty_mcp::compile_publish_invocations(), 1);
    assert_eq!(
        call_text(&rpc_call(
            &mut server,
            3,
            "rust_reuse_a",
            json!({"workspace": ws_hex, "name": "Ada"}),
        )),
        "rust-hello v1: Ada"
    );

    // 2. Second publish with a DIFFERENT tool name & description, SAME crate inputs:
    //    reuses the exact verified pile artifact with ZERO second rustc invocation!
    let resp2_msg = rpc_call(
        &mut server,
        4,
        "faculty_compile_publish",
        json!({
            "workspace": ws_hex,
            "language": "rust",
            "crate_root": "lib.rs",
            "files": [
                {"path": "lib.rs", "source": src_v1},
                {"path": "abi.rs", "source": RUST_PILE_GUEST_ABI_RS},
            ],
            "tools": [{
                "name": "rust_reuse_b",
                "description": "Second tool sharing exact compiled artifact without file cache",
                "input_schema": RUST_HELLO_SCHEMA,
                "entry_symbol": RUST_GUEST_EXPORT,
            }],
        }),
    );
    let resp2: Value = serde_json::from_str(&call_text(&resp2_msg)).expect("resp2 json");
    assert_eq!(resp2["reused_artifact"], json!(true), "{resp2}");
    assert_eq!(
        crate::faculty_mcp::compile_publish_invocations(),
        1,
        "matching build_inputs must reuse pile artifact without running rustc again"
    );
    assert_eq!(resp2["build_input_digest"], resp1["build_input_digest"]);
    assert_eq!(resp2["artifact_digest"], resp1["artifact_digest"]);
    assert_eq!(
        call_text(&rpc_call(
            &mut server,
            5,
            "rust_reuse_b",
            json!({"workspace": ws_hex, "name": "Grace"}),
        )),
        "rust-hello v1: Grace"
    );

    // 3. Changing 1 byte of source changes `build_inputs` -> compiles fresh!
    let resp3_msg = rpc_call(
        &mut server,
        6,
        "faculty_compile_publish",
        json!({
            "workspace": ws_hex,
            "language": "rust",
            "crate_root": "lib.rs",
            "files": [
                {"path": "lib.rs", "source": src_v2},
                {"path": "abi.rs", "source": RUST_PILE_GUEST_ABI_RS},
            ],
            "tools": [{
                "name": "rust_reuse_b",
                "description": "Updated v2 tool",
                "input_schema": RUST_HELLO_SCHEMA,
                "entry_symbol": RUST_GUEST_EXPORT,
            }],
        }),
    );
    let resp3: Value = serde_json::from_str(&call_text(&resp3_msg)).expect("resp3 json");
    assert_eq!(resp3["reused_artifact"], json!(false), "{resp3}");
    assert_eq!(crate::faculty_mcp::compile_publish_invocations(), 2);
    assert_ne!(resp3["build_input_digest"], resp1["build_input_digest"]);
    assert_eq!(
        call_text(&rpc_call(
            &mut server,
            7,
            "rust_reuse_b",
            json!({"workspace": ws_hex, "name": "Grace"}),
        )),
        "rust-hello v2: Grace"
    );
}

#[test]
fn faculty_compile_publish_skips_tampered_pile_artifact_and_compiles_fresh() {
    use crate::faculty_artifact::FacultyExportSpec;
    use crate::rust_faculty::{RustBuildSpec, RustSourceFile, RustToolchain, build_input_resource};
    use triblespace::core::blob::IntoBlob;

    let f = Fixture::new();
    let faculty_col = f.private_collection("pile-reuse-tamper-faculties");
    let sel_col = f.private_collection("pile-reuse-tamper-selection");

    {
        let mut node = NodeStore::open(&f.layout.default_pile(), f.signer.clone()).unwrap();
        let view = node.config().unwrap();
        node.set_trusted_faculty_collection(&view, faculty_col.handle(), true)
            .unwrap();
        let view = node.config().unwrap();
        node.set_trusted_faculty_collection(&view, sel_col.handle(), true)
            .unwrap();
        node.close().unwrap();
    }

    let tc = RustToolchain::discover_for_host().expect("host rustc");
    let src_v1 = RUST_PILE_GUEST_LIB_RS.replace("__ERLKONIG_GUEST_VERSION__", "1");
    let h_lib: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        IntoBlob::<blobencodings::UTF8String>::to_blob(src_v1.clone())
            .get_handle()
            .into();
    let h_abi: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        IntoBlob::<blobencodings::UTF8String>::to_blob(RUST_PILE_GUEST_ABI_RS.to_owned())
            .get_handle()
            .into();
    let spec = RustBuildSpec {
        crate_root: "lib.rs",
        files: vec![
            RustSourceFile {
                path: "lib.rs",
                blob_handle: h_lib,
            },
            RustSourceFile {
                path: "abi.rs",
                blob_handle: h_abi,
            },
        ],
        exports: vec![FacultyExportSpec::host_bytes(RUST_GUEST_EXPORT)],
        kit: None,
    };
    let build_inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();
    let bi_hex = hex::encode(build_inputs.as_bytes());
    let wrong_art_hex = hex::encode([0xAAu8; 32]);

    // Plant a tampered candidate whose `artifact_digest` does NOT match `artifact_resource(build_inputs, bytes)`.
    publish_tool_revision(
        &f.storage,
        faculty_col,
        "tampered_candidate",
        "Tampered artifact digest must be skipped",
        RUST_HELLO_SCHEMA,
        &[],
        RUST_GUEST_EXPORT,
        None,
        Some(&ArtifactPublish {
            bytes: b"not-a-valid-shared-library",
            build_input_digest: &bi_hex,
            artifact_digest: &wrong_art_hex,
            target: &tc.target_triple,
            toolchain: Some(&tc.version),
        }),
        &[],
    )
    .unwrap();

    let ws = f.register_workspace(
        "Pile Reuse Tamper WS",
        [
            (FACULTY_SCOPE_ID, faculty_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col.handle()),
        ],
    );
    let ws_hex = format!("{ws:X}");
    let runtime = Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
        faculty_col.handle(),
        sel_col.handle(),
    ]));
    let dispatch = f.dispatch(Arc::clone(&runtime) as Arc<dyn LoadedFacultyRuntime>, &[]);
    let mut server = open_session(&dispatch);

    crate::faculty_mcp::reset_compile_publish_invocations();
    let resp_msg = rpc_call(
        &mut server,
        2,
        "faculty_compile_publish",
        json!({
            "workspace": ws_hex,
            "language": "rust",
            "crate_root": "lib.rs",
            "files": [
                {"path": "lib.rs", "source": src_v1},
                {"path": "abi.rs", "source": RUST_PILE_GUEST_ABI_RS},
            ],
            "tools": [{
                "name": "rust_clean",
                "description": "Compiled cleanly after skipping tampered candidate",
                "input_schema": RUST_HELLO_SCHEMA,
                "entry_symbol": RUST_GUEST_EXPORT,
            }],
        }),
    );
    let resp: Value = serde_json::from_str(&call_text(&resp_msg)).expect("resp json");
    assert_eq!(resp["reused_artifact"], json!(false), "{resp}");
    assert_eq!(crate::faculty_mcp::compile_publish_invocations(), 1);
    assert_eq!(
        call_text(&rpc_call(
            &mut server,
            3,
            "rust_clean",
            json!({"workspace": ws_hex, "name": "Ada"}),
        )),
        "rust-hello v1: Ada"
    );
}

#[test]
fn foreign_target_rust_revision_reuses_matching_pile_artifact_without_disk_cache_or_recompiling() {
    let f = Fixture::new();
    let k_root = SigningKey::from_bytes(&[97; 32]);
    let scratch = f._dir.path().join("rust-ersb-pile-reuse");
    let (src, art) = compile_rust_guest_from_pile(&f, 1, &k_root, &scratch);
    let tc = crate::rust_faculty::RustToolchain::discover_for_host().expect("host rustc");

    let faculty_col = f.private_collection("ersb-pile-reuse-faculties");
    let sel_col = f.private_collection("ersb-pile-reuse-selection");
    let bundle = rust_guest_bundle(&src);

    // Existing host-target artifact in the trusted `faculty` collection (e.g.
    // published by another tool or synced from a sibling host on the same toolchain).
    let _host_built = publish_tool_revision(
        &f.storage,
        faculty_col,
        "rust_other_tool",
        "Sibling revision already built for this host",
        RUST_HELLO_SCHEMA,
        &[],
        RUST_GUEST_EXPORT,
        Some(src.as_bytes()),
        Some(&ArtifactPublish {
            bytes: &art.bytes,
            build_input_digest: &hex::encode(art.build_inputs.as_bytes()),
            artifact_digest: &hex::encode(art.artifact_resource.as_bytes()),
            target: &tc.target_triple,
            toolchain: Some(&tc.version),
        }),
        &[],
    )
    .unwrap();

    // Foreign-target revision for `rust_hello` carrying the exact same source bundle.
    let foreign = publish_rust_hello_with_bundle(
        &f,
        faculty_col,
        &bundle,
        &[&src, RUST_PILE_GUEST_ABI_RS],
        &art,
        "riscv64gc-unknown-linux-musl",
        Some("rustc 0.0.0-foreign"),
        &[],
    );
    select_workspace_tool(&f.storage, sel_col, "rust_hello", Some(foreign), &[]).unwrap();

    let ws = f.register_workspace(
        "ERSB Pile Reuse WS",
        [
            (FACULTY_SCOPE_ID, faculty_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col.handle()),
        ],
    );
    let ws_hex = format!("{ws:X}");
    // Explicitly NO `local_cache_dir` (zero host disk cache!).
    let runtime = Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
        faculty_col.handle(),
        sel_col.handle(),
    ]));
    assert!(runtime.local_cache_dir.is_none());
    let dispatch = f.dispatch(Arc::clone(&runtime) as Arc<dyn LoadedFacultyRuntime>, &[]);
    let mut server = open_session(&dispatch);

    let reply = rpc_call(
        &mut server,
        2,
        "rust_hello",
        json!({"workspace": ws_hex, "name": "Ada"}),
    );
    assert_eq!(call_text(&reply), "rust-hello v1: Ada", "{reply}");
    assert_eq!(
        runtime.on_demand_compile_count.load(Ordering::SeqCst),
        0,
        "must reuse matching verified pile artifact with zero on-demand compilation and zero disk cache"
    );
    assert_eq!(runtime.loaded_modules.lock().unwrap().len(), 1);
}

#[test]
fn untrusted_faculty_with_source_pinned_selection_ignores_poisoned_pile_artifact_and_compiles_honestly() {
    let f = Fixture::new();
    let k_root = SigningKey::from_bytes(&[98; 32]);
    let scratch = f._dir.path().join("rust-ersb-untrusted-poison");
    let (src, art) = compile_rust_guest_from_pile(&f, 1, &k_root, &scratch);
    let tc = crate::rust_faculty::RustToolchain::discover_for_host().expect("host rustc");

    // `faculty_col` is UNTRUSTED; only `sel_col` is host-trusted (pinning `source_digest`).
    let faculty_col = f.private_collection("ersb-untrusted-faculties");
    let sel_col = f.private_collection("ersb-trusted-selection");
    let bundle = rust_guest_bundle(&src);
    let bundle_bytes = bundle.encode();
    let source_digest_hex = hex::encode(crate::lean_faculty::source_bundle_digest(&bundle_bytes));

    // Attacker with WRITE on untrusted `faculty_col` plants a self-consistent
    // poisoned binary claiming the exact `local_build_inputs` of this host!
    let poison_bytes = b"POISONED-BINARY-MUST-NOT-BE-REUSED-FROM-UNTRUSTED-FACULTY";
    let poison_art = crate::faculty_artifact::artifact_resource(art.build_inputs, poison_bytes);
    publish_tool_revision(
        &f.storage,
        faculty_col,
        "poison_decoy",
        "Self-consistent poisoned artifact in untrusted collection",
        RUST_HELLO_SCHEMA,
        &[],
        RUST_GUEST_EXPORT,
        None,
        Some(&ArtifactPublish {
            bytes: poison_bytes,
            build_input_digest: &hex::encode(art.build_inputs.as_bytes()),
            artifact_digest: &hex::encode(poison_art.as_bytes()),
            target: &tc.target_triple,
            toolchain: Some(&tc.version),
        }),
        &[],
    )
    .unwrap();

    // Honest foreign-target revision whose `source_digest` is pinned in trusted `sel_col`.
    let foreign = publish_rust_hello_with_bundle(
        &f,
        faculty_col,
        &bundle,
        &[&src, RUST_PILE_GUEST_ABI_RS],
        &art,
        "riscv64gc-unknown-linux-musl",
        Some("rustc 0.0.0-foreign"),
        &[],
    );
    select_workspace_tool_pinned_with_source(
        &f.storage,
        sel_col,
        "rust_hello",
        foreign,
        None,
        None,
        Some(&source_digest_hex),
        &[],
        &[],
        &[],
    )
    .unwrap();

    let ws = f.register_workspace(
        "ERSB Untrusted Poison WS",
        [
            (FACULTY_SCOPE_ID, faculty_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col.handle()),
        ],
    );
    let ws_hex = format!("{ws:X}");
    // Only `sel_col` is trusted — `faculty_col` is NOT trusted!
    let runtime = Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
        sel_col.handle(),
    ]));
    let dispatch = f.dispatch(Arc::clone(&runtime) as Arc<dyn LoadedFacultyRuntime>, &[]);
    let mut server = open_session(&dispatch);

    let reply = rpc_call(
        &mut server,
        2,
        "rust_hello",
        json!({"workspace": ws_hex, "name": "Ada"}),
    );
    assert_eq!(call_text(&reply), "rust-hello v1: Ada", "{reply}");
    assert_eq!(
        runtime.on_demand_compile_count.load(Ordering::SeqCst),
        1,
        "must NOT reuse artifact from untrusted faculty collection; must compile honestly from pinned source"
    );
}

#[test]
fn capability_quorum_pile_reuse_requires_load_grant_and_reuses_once_granted() {
    use crate::faculty_artifact::ACTION_FACULTY_LOAD;
    use std::num::NonZeroUsize;
    use triblespace::core::blob::IntoBlob;
    use triblespace::core::capability::{CapabilityProof, capability_action};
    use triblespace::core::repo::{BlobStorePut, CapabilityProofStore};

    let f = Fixture::new();
    let k_root = SigningKey::from_bytes(&[99; 32]);
    let scratch = f._dir.path().join("rust-ersb-quorum-reuse");
    // `compile_rust_guest_from_pile` grants `ACTION_FACULTY_COMPILE` on `art.build_inputs`
    // (NOT `ACTION_FACULTY_LOAD` on `art.artifact_resource`).
    let (src, art) = compile_rust_guest_from_pile(&f, 1, &k_root, &scratch);
    let tc = crate::rust_faculty::RustToolchain::discover_for_host().expect("host rustc");

    let faculty_col = f.private_collection("ersb-quorum-reuse-faculties");
    let sel_col = f.private_collection("ersb-quorum-reuse-selection");
    let bundle = rust_guest_bundle(&src);

    // Matching host-target artifact already stored in `faculty_col`.
    publish_tool_revision(
        &f.storage,
        faculty_col,
        "rust_quorum_sibling",
        "Sibling revision already built for this host",
        RUST_HELLO_SCHEMA,
        &[],
        RUST_GUEST_EXPORT,
        Some(src.as_bytes()),
        Some(&ArtifactPublish {
            bytes: &art.bytes,
            build_input_digest: &hex::encode(art.build_inputs.as_bytes()),
            artifact_digest: &hex::encode(art.artifact_resource.as_bytes()),
            target: &tc.target_triple,
            toolchain: Some(&tc.version),
        }),
        &[],
    )
    .unwrap();

    // Foreign-target revision with the exact same source bundle.
    let foreign = publish_rust_hello_with_bundle(
        &f,
        faculty_col,
        &bundle,
        &[&src, RUST_PILE_GUEST_ABI_RS],
        &art,
        "riscv64gc-unknown-linux-musl",
        Some("rustc 0.0.0-foreign"),
        &[],
    );
    select_workspace_tool(&f.storage, sel_col, "rust_hello", Some(foreign), &[]).unwrap();

    let ws = f.register_workspace(
        "ERSB Quorum Reuse WS",
        [
            (FACULTY_SCOPE_ID, faculty_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col.handle()),
        ],
    );
    let ws_hex = format!("{ws:X}");
    let trust = vec![k_root.verifying_key()];
    let one = NonZeroUsize::new(1).unwrap();

    // Phase A (negative control): without `ACTION_FACULTY_LOAD` on `art.artifact_resource`,
    // the ungranted pile artifact must NOT be reused -> compiles locally (`on_demand_compile_count == 1`).
    let runtime_a = Arc::new(WorkspaceFacultyRuntime::new(trust.clone(), one));
    let dispatch_a = f.dispatch(Arc::clone(&runtime_a) as Arc<dyn LoadedFacultyRuntime>, &[]);
    let mut server_a = open_session(&dispatch_a);
    let reply_a = rpc_call(
        &mut server_a,
        2,
        "rust_hello",
        json!({"workspace": ws_hex, "name": "Ada"}),
    );
    assert_eq!(call_text(&reply_a), "rust-hello v1: Ada", "{reply_a}");
    assert_eq!(
        runtime_a.on_demand_compile_count.load(Ordering::SeqCst),
        1,
        "CapabilityQuorum must not reuse pile artifact without ACTION_FACULTY_LOAD grant"
    );

    // Phase B (positive control): grant `ACTION_FACULTY_LOAD` on `art.artifact_resource`,
    // then open a fresh runtime with NO disk cache (`local_cache_dir: None`) -> reuses pile
    // artifact with ZERO compilation (`on_demand_compile_count == 0`).
    let node_pub = f.signer.verifying_key();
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
                .insert_proof(CapabilityProof::new(
                    art.artifact_resource,
                    &k_root,
                    cap_h,
                    node_pub,
                ))
                .map_err(|e| anyhow!("insert load proof: {e:?}"))?;
            store.flush().map_err(|e| anyhow!("flush: {e:?}"))?;
            Ok(())
        })
        .unwrap();

    let runtime_b = Arc::new(WorkspaceFacultyRuntime::new(trust, one));
    assert!(runtime_b.local_cache_dir.is_none());
    let dispatch_b = f.dispatch(Arc::clone(&runtime_b) as Arc<dyn LoadedFacultyRuntime>, &[]);
    let mut server_b = open_session(&dispatch_b);
    let reply_b = rpc_call(
        &mut server_b,
        2,
        "rust_hello",
        json!({"workspace": ws_hex, "name": "Grace"}),
    );
    assert_eq!(call_text(&reply_b), "rust-hello v1: Grace", "{reply_b}");
    assert_eq!(
        runtime_b.on_demand_compile_count.load(Ordering::SeqCst),
        0,
        "CapabilityQuorum must reuse pile artifact once ACTION_FACULTY_LOAD is granted"
    );
}

fn build_tiny_math_dep_kit(dir: &std::path::Path) -> (crate::rust_faculty::RustDepKit, std::path::PathBuf) {
    use crate::rust_faculty::{RustDepKit, RustKitFile, RustToolchain};
    use std::process::Command;

    let tc = RustToolchain::discover_for_host().expect("host rustc");
    std::fs::create_dir_all(dir).unwrap();
    let dep_src = dir.join("kit_math.rs");
    std::fs::write(&dep_src, "pub fn triple(x: u32) -> u32 { x * 3 }\n").unwrap();
    let out = Command::new(&tc.rustc_bin)
        .args([
            "--edition",
            "2021",
            "--crate-type",
            "rlib",
            "--crate-name",
            "kit_math",
            "-C",
            "opt-level=2",
            "--out-dir",
        ])
        .arg(dir)
        .arg(&dep_src)
        .output()
        .expect("run rustc for kit_math");
    assert!(
        out.status.success(),
        "rustc kit_math failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rlib_path = dir.join("libkit_math.rlib");
    let rlib_bytes = std::fs::read(&rlib_path).unwrap();
    let rlib_hash = *blake3::hash(&rlib_bytes).as_bytes();
    let kit = RustDepKit {
        source_digest: *blake3::hash(b"tiny-math-kit-source-v1").as_bytes(),
        direct: BTreeMap::from([("kit_math".to_owned(), "libkit_math.rlib".to_owned())]),
        files: vec![RustKitFile::from_disk(
            "libkit_math.rlib",
            rlib_path.clone(),
            rlib_hash,
        )],
    };
    (kit, rlib_path)
}

fn tiny_math_guest_lib_rs(ver: &str) -> String {
    RUST_PILE_GUEST_LIB_RS
        .replace("__ERLKONIG_GUEST_VERSION__", ver)
        .replace(
            r#"Ok(format!("rust-hello v{VERSION}: {name}"))"#,
            r#"Ok(format!("triple-v{VERSION}={}", kit_math::triple(7)))"#,
        )
}

#[test]
fn pile_stored_rust_dep_kit_compiles_via_mcp_and_rebuilds_foreign_revision_with_zero_disk_kits() {
    use crate::rust_faculty::{
        OwnedRustSourceBundle, RustBuildSpec, RustSourceFile, RustToolchain,
    };
    use triblespace::core::blob::IntoBlob;

    let f = Fixture::new();
    let tc = RustToolchain::discover_for_host().expect("host rustc");
    let faculty_col = f.private_collection("pile-kit-faculties");
    let sel_col = f.private_collection("pile-kit-selection");

    {
        let mut node = NodeStore::open(&f.layout.default_pile(), f.signer.clone()).unwrap();
        let view = node.config().unwrap();
        node.set_trusted_faculty_collection(&view, faculty_col.handle(), true)
            .unwrap();
        let view = node.config().unwrap();
        node.set_trusted_faculty_collection(&view, sel_col.handle(), true)
            .unwrap();
        node.close().unwrap();
    }

    // 1. Build a real `.rlib` dependency kit, publish it into `faculty_col`,
    //    and DELETE the entire on-disk kit directory before any guest compiles!
    let kit_dir = f._dir.path().join("ephemeral-tiny-math-kit");
    let (disk_kit, _rlib_path) = build_tiny_math_dep_kit(&kit_dir);
    let expected_kit_digest = hex::encode(disk_kit.digest().unwrap());
    let expected_kit_source_digest = hex::encode(disk_kit.source_digest().unwrap());
    let kit_entity = publish_rust_dep_kit(
        &f.storage,
        faculty_col,
        "tiny-math",
        &tc.target_triple,
        &tc.version,
        &disk_kit,
    )
    .unwrap();
    std::fs::remove_dir_all(&kit_dir).unwrap();
    assert!(!kit_dir.exists(), "on-disk kit dir must be deleted before build");

    let ws = f.register_workspace(
        "Pile Kit WS",
        [
            (FACULTY_SCOPE_ID, faculty_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col.handle()),
        ],
    );
    let ws_hex = format!("{ws:X}");

    // Fresh runtime and dispatch with ZERO host-registered disk kits and NO disk cache!
    let runtime = Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
        faculty_col.handle(),
        sel_col.handle(),
    ]));
    assert!(runtime.rust_dep_kits.read().unwrap().is_empty());
    assert!(runtime.local_cache_dir.is_none());
    let dispatch = f.dispatch(Arc::clone(&runtime) as Arc<dyn LoadedFacultyRuntime>, &[]);
    let mut server = open_session(&dispatch);

    // 2. `faculty_list` surfaces the pile-stored kit without invoking rustc.
    let list_msg = rpc_call(&mut server, 2, "faculty_list", json!({"workspace": ws_hex}));
    let list_json: Value = serde_json::from_str(&call_text(&list_msg)).expect("list json");
    assert_eq!(list_json["rust_kits"].as_array().unwrap().len(), 0);
    let pile_kits = list_json["pile_rust_kits"].as_array().unwrap();
    assert_eq!(pile_kits.len(), 1, "{list_json}");
    assert_eq!(pile_kits[0]["entity"], json!(format!("{kit_entity:X}")));
    assert_eq!(pile_kits[0]["name"], json!("tiny-math"));
    assert_eq!(pile_kits[0]["digest"], json!(expected_kit_digest));
    assert_eq!(pile_kits[0]["source_digest"], json!(expected_kit_source_digest));

    // 3. `faculty_compile_publish` compiles a kit-linked Rust guest using ONLY
    //    the pile-stored `"tiny-math"` kit (zero disk kits on host!).
    let src_v1 = tiny_math_guest_lib_rs("1");
    crate::faculty_mcp::reset_compile_publish_invocations();
    let pub1_msg = rpc_call(
        &mut server,
        3,
        "faculty_compile_publish",
        json!({
            "workspace": ws_hex,
            "language": "rust",
            "crate_root": "lib.rs",
            "kit": "tiny-math",
            "files": [
                {"path": "lib.rs", "source": src_v1},
                {"path": "abi.rs", "source": RUST_PILE_GUEST_ABI_RS},
            ],
            "tools": [{
                "name": "tiny_math_a",
                "description": "Linked against pile-stored tiny-math kit",
                "input_schema": RUST_HELLO_SCHEMA,
                "entry_symbol": RUST_GUEST_EXPORT,
            }],
        }),
    );
    let pub1: Value = serde_json::from_str(&call_text(&pub1_msg)).expect("pub1 json");
    assert_eq!(pub1["kit_source"], json!("pile"), "{pub1}");
    assert_eq!(pub1["kit_digest"], json!(expected_kit_digest), "{pub1}");
    assert_eq!(pub1["reused_artifact"], json!(false), "{pub1}");
    assert_eq!(crate::faculty_mcp::compile_publish_invocations(), 1);
    assert_eq!(
        call_text(&rpc_call(
            &mut server,
            4,
            "tiny_math_a",
            json!({"workspace": ws_hex, "name": "Ada"}),
        )),
        "triple-v1=21"
    );

    // 4. Second publish sharing same crate + pile kit reuses the compiled `.so`
    //    with zero second rustc invocation!
    let pub2_msg = rpc_call(
        &mut server,
        5,
        "faculty_compile_publish",
        json!({
            "workspace": ws_hex,
            "language": "rust",
            "crate_root": "lib.rs",
            "kit": "tiny-math",
            "files": [
                {"path": "lib.rs", "source": src_v1},
                {"path": "abi.rs", "source": RUST_PILE_GUEST_ABI_RS},
            ],
            "tools": [{
                "name": "tiny_math_b",
                "description": "Second tool reusing compiled artifact over pile kit",
                "input_schema": RUST_HELLO_SCHEMA,
                "entry_symbol": RUST_GUEST_EXPORT,
            }],
        }),
    );
    let pub2: Value = serde_json::from_str(&call_text(&pub2_msg)).expect("pub2 json");
    assert_eq!(pub2["kit_source"], json!("pile"), "{pub2}");
    assert_eq!(pub2["reused_artifact"], json!(true), "{pub2}");
    assert_eq!(crate::faculty_mcp::compile_publish_invocations(), 1);
    assert_eq!(
        call_text(&rpc_call(
            &mut server,
            6,
            "tiny_math_b",
            json!({"workspace": ws_hex, "name": "Grace"}),
        )),
        "triple-v1=21"
    );

    // 5. Cross-host foreign-target revision (v2 source, never built on this host)
    //    rebuilds on demand using ONLY the pile-stored `RustDepKit` with zero disk kits!
    let src_v2 = tiny_math_guest_lib_rs("2");
    let h_lib: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        IntoBlob::<blobencodings::UTF8String>::to_blob(src_v2.clone())
            .get_handle()
            .into();
    let h_abi: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        IntoBlob::<blobencodings::UTF8String>::to_blob(RUST_PILE_GUEST_ABI_RS.to_owned())
            .get_handle()
            .into();
    let spec_v2 = RustBuildSpec {
        crate_root: "lib.rs",
        files: vec![
            RustSourceFile {
                path: "lib.rs",
                blob_handle: h_lib,
            },
            RustSourceFile {
                path: "abi.rs",
                blob_handle: h_abi,
            },
        ],
        exports: vec![crate::faculty_artifact::FacultyExportSpec::host_bytes(
            RUST_GUEST_EXPORT,
        )],
        kit: Some(&disk_kit),
    };
    let bundle_v2 = OwnedRustSourceBundle::from_spec(&spec_v2, Some("tiny-math")).unwrap();
    let bundle_bytes = bundle_v2.encode();
    let bundle_digest_hex = hex::encode(crate::lean_faculty::source_bundle_digest(&bundle_bytes));
    let foreign_rev = publish_tool_revision_with_bundle(
        &f.storage,
        faculty_col,
        "tiny_math_foreign",
        "Foreign-target revision rebuilt against pile-stored tiny-math kit",
        RUST_HELLO_SCHEMA,
        &[],
        &[],
        &[],
        RUST_GUEST_EXPORT,
        Some(src_v2.as_bytes()),
        Some(&SourceBundlePublish {
            bundle_bytes: &bundle_bytes,
            module_sources: &[&src_v2, RUST_PILE_GUEST_ABI_RS],
            source_digest: &bundle_digest_hex,
        }),
        Some(&ArtifactPublish {
            bytes: b"foreign-target-placeholder-bytes",
            build_input_digest: &hex::encode([0x11u8; 32]),
            artifact_digest: &hex::encode([0x22u8; 32]),
            target: "riscv64gc-unknown-linux-musl",
            toolchain: Some("rustc 0.0.0-foreign"),
        }),
        &[],
    )
    .unwrap();
    select_workspace_tool(
        &f.storage,
        sel_col,
        "tiny_math_foreign",
        Some(foreign_rev),
        &[],
    )
    .unwrap();

    // Brand-new runtime (no in-memory modules, no disk cache, no host disk kits).
    let runtime2 = Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
        faculty_col.handle(),
        sel_col.handle(),
    ]));
    let dispatch2 = f.dispatch(Arc::clone(&runtime2) as Arc<dyn LoadedFacultyRuntime>, &[]);
    let mut server2 = open_session(&dispatch2);
    let reply = rpc_call(
        &mut server2,
        2,
        "tiny_math_foreign",
        json!({"workspace": ws_hex, "name": "Ada"}),
    );
    assert_eq!(call_text(&reply), "triple-v2=21", "{reply}");
    assert_eq!(runtime2.on_demand_compile_count.load(Ordering::SeqCst), 1);
}

#[test]
fn pile_stored_rust_dep_kit_skips_tampered_kit_and_untrusted_faculty_refuses_pile_kit() {
    use crate::rust_faculty::{
        OwnedRustDepKitManifest, OwnedRustSourceBundle, RustBuildSpec, RustSourceFile,
        RustToolchain,
    };
    use triblespace::core::blob::IntoBlob;

    let f = Fixture::new();
    let tc = RustToolchain::discover_for_host().expect("host rustc");
    let faculty_col = f.private_collection("untrusted-pile-kit-faculties");
    let sel_col = f.private_collection("trusted-pile-kit-selection");

    let kit_dir = f._dir.path().join("ephemeral-untrusted-math-kit");
    let (disk_kit, _) = build_tiny_math_dep_kit(&kit_dir);
    let manifest_bytes = OwnedRustDepKitManifest::from_dep_kit(&disk_kit)
        .unwrap()
        .encode();
    let bad_src_hex = hex::encode(disk_kit.source_digest().unwrap());
    let wrong_kit_digest_hex = hex::encode([0xCCu8; 32]);

    // 1. Negative integrity control: commit a tampered kit entity with wrong `kit_digest`.
    f.storage
        .with_authored(|writer, _runtime| {
            let mut frag = Fragment::default();
            let manifest_h =
                frag.put::<blobencodings::RawBytes, _>(Bytes::from(manifest_bytes.clone()));
            frag += entity! { _ @
                metadata::tag: RUST_DEP_KIT_TAG,
                schema::kit_name: "tiny-math",
                schema::kit_manifest_blob: manifest_h,
                schema::source_digest: bad_src_hex.as_str(),
                schema::kit_digest: wrong_kit_digest_hex.as_str(),
                schema::artifact_target: tc.target_triple.as_str(),
                schema::artifact_toolchain: tc.version.as_str(),
            };
            writer.commit(faculty_col, frag).unwrap();
            writer.store().flush().unwrap();
            Ok(())
        })
        .unwrap();

    // Lookup must skip the tampered kit cleanly and return None.
    let found = find_pile_rust_dep_kit(
        &f.storage,
        faculty_col,
        &tc.target_triple,
        &tc.version,
        Some("tiny-math"),
        None,
    )
    .unwrap();
    assert!(found.is_none(), "tampered pile kit must be skipped");

    // 2. Publish a valid pile kit into `faculty_col`, delete disk dir, then test
    //    that an UNTRUSTED `faculty_col` (with only `sel_col` trusted + source_digest pinned)
    //    REFUSES to link the pile-stored kit!
    publish_rust_dep_kit(
        &f.storage,
        faculty_col,
        "tiny-math",
        &tc.target_triple,
        &tc.version,
        &disk_kit,
    )
    .unwrap();
    std::fs::remove_dir_all(&kit_dir).unwrap();

    // Sanity: valid kit IS found when queried directly (tampered one skipped cleanly).
    let found_valid = find_pile_rust_dep_kit(
        &f.storage,
        faculty_col,
        &tc.target_triple,
        &tc.version,
        Some("tiny-math"),
        None,
    )
    .unwrap();
    assert!(found_valid.is_some(), "valid kit must be found after skipping tampered entry");

    let src_v1 = tiny_math_guest_lib_rs("1");
    let h_lib: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        IntoBlob::<blobencodings::UTF8String>::to_blob(src_v1.clone())
            .get_handle()
            .into();
    let h_abi: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        IntoBlob::<blobencodings::UTF8String>::to_blob(RUST_PILE_GUEST_ABI_RS.to_owned())
            .get_handle()
            .into();
    let spec = RustBuildSpec {
        crate_root: "lib.rs",
        files: vec![
            RustSourceFile {
                path: "lib.rs",
                blob_handle: h_lib,
            },
            RustSourceFile {
                path: "abi.rs",
                blob_handle: h_abi,
            },
        ],
        exports: vec![crate::faculty_artifact::FacultyExportSpec::host_bytes(
            RUST_GUEST_EXPORT,
        )],
        kit: Some(&disk_kit),
    };
    let bundle = OwnedRustSourceBundle::from_spec(&spec, Some("tiny-math")).unwrap();
    let bundle_bytes = bundle.encode();
    let bundle_digest_hex = hex::encode(crate::lean_faculty::source_bundle_digest(&bundle_bytes));
    let foreign_rev = publish_tool_revision_with_bundle(
        &f.storage,
        faculty_col,
        "tiny_math_untrusted",
        "Must refuse untrusted pile kit",
        RUST_HELLO_SCHEMA,
        &[],
        &[],
        &[],
        RUST_GUEST_EXPORT,
        Some(src_v1.as_bytes()),
        Some(&SourceBundlePublish {
            bundle_bytes: &bundle_bytes,
            module_sources: &[&src_v1, RUST_PILE_GUEST_ABI_RS],
            source_digest: &bundle_digest_hex,
        }),
        Some(&ArtifactPublish {
            bytes: b"foreign-target-placeholder-bytes",
            build_input_digest: &hex::encode([0x33u8; 32]),
            artifact_digest: &hex::encode([0x44u8; 32]),
            target: "riscv64gc-unknown-linux-musl",
            toolchain: Some("rustc 0.0.0-foreign"),
        }),
        &[],
    )
    .unwrap();
    select_workspace_tool_pinned_with_source(
        &f.storage,
        sel_col,
        "tiny_math_untrusted",
        foreign_rev,
        None,
        None,
        Some(&bundle_digest_hex),
        &[],
        &[],
        &[],
    )
    .unwrap();

    let ws = f.register_workspace(
        "Untrusted Pile Kit WS",
        [
            (FACULTY_SCOPE_ID, faculty_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col.handle()),
        ],
    );
    let ws_hex = format!("{ws:X}");
    // ONLY `sel_col` is host-trusted; `faculty_col` is UNTRUSTED, and host has NO disk kits!
    let runtime = Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
        sel_col.handle(),
    ]));
    let dispatch = f.dispatch(Arc::clone(&runtime) as Arc<dyn LoadedFacultyRuntime>, &[]);
    let mut server = open_session(&dispatch);
    let resp = rpc_call(
        &mut server,
        2,
        "tiny_math_untrusted",
        json!({"workspace": ws_hex, "name": "Ada"}),
    );
    assert_eq!(
        resp["result"]["isError"],
        json!(true),
        "untrusted faculty pile kit must be refused: {resp}"
    );
    let err_text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("error text");
    assert!(
        err_text.contains("tiny-math") && err_text.contains("registered no kit"),
        "expected clear missing-kit refusal, got: {err_text}"
    );
    assert_eq!(runtime.on_demand_compile_count.load(Ordering::SeqCst), 0);
}

#[test]
fn faculty_publish_rust_kit_mcp_publishes_idempotently_enforces_trust_and_serves_second_zero_kit_host() {
    let f = Fixture::new();
    let faculty_col = f.private_collection("mcp-publish-kit-faculties");
    let sel_col = f.private_collection("mcp-publish-kit-selection");

    let kit_dir = f._dir.path().join("host-registered-tiny-math");
    let (disk_kit, _) = build_tiny_math_dep_kit(&kit_dir);
    let expected_digest = hex::encode(disk_kit.digest().unwrap());
    let expected_source_digest = hex::encode(disk_kit.source_digest().unwrap());

    let ws = f.register_workspace(
        "MCP Publish Kit WS",
        [
            (FACULTY_SCOPE_ID, faculty_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col.handle()),
        ],
    );
    let ws_hex = format!("{ws:X}");

    // Host A has `"tiny-math"` registered on disk, but `faculty_col` is NOT trusted yet.
    let host_a_kits = Arc::new(RwLock::new(BTreeMap::from([(
        "tiny-math".to_owned(),
        disk_kit,
    )])));
    let runtime_a = Arc::new(
        WorkspaceFacultyRuntime::with_host_trusted_collections([
            faculty_col.handle(),
            sel_col.handle(),
        ])
        .with_rust_dep_kits(Arc::clone(&host_a_kits)),
    );
    let dispatch_a = f
        .dispatch(Arc::clone(&runtime_a) as Arc<dyn LoadedFacultyRuntime>, &[])
        .with_rust_dep_kits(host_a_kits);
    let mut server_a = open_session(&dispatch_a);

    // 1. Negative security control: untrusted `faculty_col` is refused before publishing.
    let denied = rpc_call(
        &mut server_a,
        2,
        "faculty_publish_rust_kit",
        json!({"workspace": ws_hex, "kit": "tiny-math"}),
    );
    assert_eq!(denied["result"]["isError"], json!(true), "{denied}");
    assert!(
        denied["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("untrusted collection"),
        "{denied}"
    );

    // Trust `faculty_col` and `sel_col` in NodeStore.
    {
        let mut node = NodeStore::open(&f.layout.default_pile(), f.signer.clone()).unwrap();
        let view = node.config().unwrap();
        node.set_trusted_faculty_collection(&view, faculty_col.handle(), true)
            .unwrap();
        let view = node.config().unwrap();
        node.set_trusted_faculty_collection(&view, sel_col.handle(), true)
            .unwrap();
        node.close().unwrap();
    }

    // 2. Negative control: unknown host kit is refused cleanly.
    let missing = rpc_call(
        &mut server_a,
        3,
        "faculty_publish_rust_kit",
        json!({"workspace": ws_hex, "kit": "does-not-exist"}),
    );
    assert_eq!(missing["result"]["isError"], json!(true), "{missing}");

    // 3. First publish succeeds with `already_present: false`.
    let pub1_msg = rpc_call(
        &mut server_a,
        4,
        "faculty_publish_rust_kit",
        json!({"workspace": ws_hex, "kit": "tiny-math"}),
    );
    let pub1: Value = serde_json::from_str(&call_text(&pub1_msg)).expect("pub1 json");
    assert_eq!(pub1["kit"], json!("tiny-math"), "{pub1}");
    assert_eq!(pub1["digest"], json!(expected_digest), "{pub1}");
    assert_eq!(pub1["source_digest"], json!(expected_source_digest), "{pub1}");
    assert_eq!(pub1["file_count"], json!(1), "{pub1}");
    assert_eq!(pub1["already_present"], json!(false), "{pub1}");

    // 4. Repeat publish is idempotent (`already_present: true`, same entity).
    let pub2_msg = rpc_call(
        &mut server_a,
        5,
        "faculty_publish_rust_kit",
        json!({"workspace": ws_hex, "kit": "tiny-math"}),
    );
    let pub2: Value = serde_json::from_str(&call_text(&pub2_msg)).expect("pub2 json");
    assert_eq!(pub2["already_present"], json!(true), "{pub2}");
    assert_eq!(pub2["entity"], pub1["entity"], "{pub2}");
    assert_eq!(pub2["digest"], pub1["digest"], "{pub2}");

    // 5. Delete Host A's disk kit dir, open Host B with ZERO host-registered disk kits,
    //    and compile + execute a guest against the pile-published kit straight over MCP!
    std::fs::remove_dir_all(&kit_dir).unwrap();
    assert!(!kit_dir.exists());

    let runtime_b = Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
        faculty_col.handle(),
        sel_col.handle(),
    ]));
    let dispatch_b = f.dispatch(Arc::clone(&runtime_b) as Arc<dyn LoadedFacultyRuntime>, &[]);
    let mut server_b = open_session(&dispatch_b);

    let comp_msg = rpc_call(
        &mut server_b,
        2,
        "faculty_compile_publish",
        json!({
            "workspace": ws_hex,
            "language": "rust",
            "crate_root": "lib.rs",
            "kit": "tiny-math",
            "files": [
                {"path": "lib.rs", "source": tiny_math_guest_lib_rs("3")},
                {"path": "abi.rs", "source": RUST_PILE_GUEST_ABI_RS},
            ],
            "tools": [{
                "name": "tiny_math_from_mcp_kit",
                "description": "Compiled on Host B with zero disk kits",
                "input_schema": RUST_HELLO_SCHEMA,
                "entry_symbol": RUST_GUEST_EXPORT,
            }],
        }),
    );
    let comp: Value = serde_json::from_str(&call_text(&comp_msg)).expect("comp json");
    assert_eq!(comp["kit_source"], json!("pile"), "{comp}");
    assert_eq!(comp["kit_digest"], json!(expected_digest), "{comp}");
    assert_eq!(
        call_text(&rpc_call(
            &mut server_b,
            3,
            "tiny_math_from_mcp_kit",
            json!({"workspace": ws_hex, "name": "Ada"}),
        )),
        "triple-v3=21"
    );
}
