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
use triblespace::prelude::*;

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
        let storage = Storage::shared_with_daemon(
            layout.default_pile(),
            Some(layout.default_key()),
            Some(signer.verifying_key()),
        );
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
    let ws_c = f.register_workspace("Workspace C (no faculty)", [(GOALS_SCOPE, goals_c.handle())]);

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

    let sel1 =
        select_workspace_tool(&f.storage, sel_col, "goals_list", Some(rev_v1), &[]).unwrap();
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
        let dispatch_bg = WorkspaceDispatch::with_shared_storage(
            bg_binding,
            bg_storage,
            move || {
                let mut node = NodeStore::open(&pile_cfg, signer_cfg.clone())?;
                let view = node.config()?;
                node.close()?;
                Ok(view)
            },
        )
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
        broken_reply.to_string().contains("unsupported entry symbol"),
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
