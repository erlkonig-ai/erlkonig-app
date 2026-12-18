//! End-to-end byte-for-byte parity and workspace-isolation tests for migrating
//! all four read-only Goals MCP tools (`goals_list`, `goals_resolve`,
//! `goals_priorities`, `goals_show`) into a multi-module Lean 4 faculty
//! (`GoalsList.lean` + `GoalsRead.lean`) loaded into one live MCP session with
//! all four built-in Rust Goals read tools excluded (`b246c8b1`).

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::sync::Arc;

use anyhow::anyhow;
use ed25519_dalek::SigningKey;
use erlkonig_core::config::NodeBinding;
use erlkonig_core::init;
use erlkonig_core::lean_faculty::{
    ACTION_FACULTY_COMPILE, LeanBuildSpec, LeanExportSpec, LeanModuleSource, LeanToolchain,
    build_input_resource, compile_authorized,
};
use erlkonig_core::loaded_faculty::{
    FACULTY_SCOPE_ID, LeanWorkspaceFacultyRuntime, LoadedFacultyRuntime, publish_tool_revision,
};
use erlkonig_core::node_store::NodeStore;
use erlkonig_core::paths::Layout;
use erlkonig_core::workspace::Workspace;
use erlkonig_core::workspace_dispatch::WorkspaceDispatch;
use faculties::goals::{AddOptions, Goals, ListOptions, NoteOptions};
use faculties::mcp::{self, Bytes};
use faculties::schemas::compass::DEFAULT_SCOPE_ID as GOALS_SCOPE;
use faculties::storage::Storage;
use serde_json::{Value, json};
use triblespace::core::capability::{CapabilityProof, capability_action};
use triblespace::core::collection::{
    Collection, CollectionHandle, CollectionStoreExt, private_policy,
};
use triblespace::core::repo::{BlobStorePut, CapabilityProofStore, StorageFlush};
use triblespace::prelude::*;

const TRIBLESPACE_SRC: &str = include_str!("../lean/TribleSpace.lean");
const GOALS_LIST_SRC: &str = include_str!("../lean/GoalsList.lean");
const GOALS_READ_SRC: &str = include_str!("../lean/GoalsRead.lean");

const GOALS_LIST_SCHEMA: &str = r#"{"type":"object","properties":{"all":{"type":"boolean","default":false},"tags":{"type":"array","items":{"type":"string"},"default":[]},"statuses":{"type":"array","items":{"type":"string"},"default":[]}},"additionalProperties":false}"#;
const GOALS_PRIORITIES_SCHEMA: &str = r#"{"type":"object","properties":{"all":{"type":"boolean","default":false},"tags":{"type":"array","items":{"type":"string"},"default":[]},"statuses":{"type":"array","items":{"type":"string"},"default":[]}},"additionalProperties":false}"#;
const GOALS_RESOLVE_SCHEMA: &str = r#"{"type":"object","properties":{"prefix":{"type":"string"}},"required":["prefix"],"additionalProperties":false}"#;
const GOALS_SHOW_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string"}},"required":["id"],"additionalProperties":false}"#;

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

    fn goals_for(&self, handle: CollectionHandle) -> Goals {
        let mut routes = BTreeMap::new();
        routes.insert(GOALS_SCOPE, handle);
        Goals::with_storage(self.storage.clone().with_collections(routes))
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

fn rpc_call(server: &mut mcp::Server<'_>, id: u64, name: &str, args: Value) -> Value {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": args }
    })
    .to_string();
    let raw = server
        .dispatch(Bytes::from(req.into_bytes()))
        .unwrap()
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

fn call_text(reply: &Value) -> String {
    assert!(
        reply.get("error").is_none(),
        "unexpected JSON-RPC error: {reply}"
    );
    assert_ne!(
        reply["result"]["isError"],
        Value::Bool(true),
        "unexpected tool error: {reply}"
    );
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("expected text content, got {reply}"))
        .to_owned()
}

#[test]
fn multi_module_lean_goals_read_suite_matches_builtin_byte_for_byte() {
    let tc = LeanToolchain::discover()
        .expect("Lean 4 toolchain must be installed for multi-module Lean parity test");
    let f = Fixture::new();
    let k_root = SigningKey::from_bytes(&[97; 32]);
    let trust = vec![k_root.verifying_key()];
    let one = NonZeroUsize::new(1).unwrap();
    let node_pub = f.signer.verifying_key();

    let private_faculties = f.private_collection("lean-goals-read-faculties");
    let goals_a = f.private_collection("lean-goals-read-a");
    let goals_b = f.private_collection("lean-goals-read-b");

    // 1. Compile multi-module Lean graph (TribleSpace + GoalsList + GoalsRead)
    // exporting all 4 read-only Goals tools into ONE shared library, then delete build dir.
    let (h_ts, h_list, h_read) = f
        .storage
        .with_store(|store, _signer, _runtime| {
            let ht: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                .put(TRIBLESPACE_SRC.to_owned())
                .map_err(|e| anyhow!("put TribleSpace.lean: {e:?}"))?;
            let hl: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                .put(GOALS_LIST_SRC.to_owned())
                .map_err(|e| anyhow!("put GoalsList.lean: {e:?}"))?;
            let hr: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                .put(GOALS_READ_SRC.to_owned())
                .map_err(|e| anyhow!("put GoalsRead.lean: {e:?}"))?;
            store.flush().map_err(|e| anyhow!("flush sources: {e:?}"))?;
            Ok((ht, hl, hr))
        })
        .unwrap();

    let spec = LeanBuildSpec {
        entry_module: "GoalsRead",
        modules: vec![
            LeanModuleSource {
                module_name: "TribleSpace",
                blob_handle: h_ts,
            },
            LeanModuleSource {
                module_name: "GoalsList",
                blob_handle: h_list,
            },
            LeanModuleSource {
                module_name: "GoalsRead",
                blob_handle: h_read,
            },
        ],
        exports: vec![
            LeanExportSpec::utf8("erlkonig_goals_list"),
            LeanExportSpec::utf8("erlkonig_goals_resolve"),
            LeanExportSpec::utf8("erlkonig_goals_priorities"),
            LeanExportSpec::utf8("erlkonig_goals_show"),
        ],
    };
    let build_inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();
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
                .insert_proof(CapabilityProof::new(build_inputs, &k_root, cap_h, node_pub))
                .map_err(|e| anyhow!("insert compile proof: {e:?}"))?;
            store.flush().map_err(|e| anyhow!("flush proof: {e:?}"))?;
            Ok(())
        })
        .unwrap();

    let build_dir = f._dir.path().join("lean-build-goals-read");
    let compiled = f
        .storage
        .with_store(|store, _signer, _runtime| {
            let snap = store.snapshot()?;
            compile_authorized(&snap, &tc, &trust, node_pub, one, &spec, &build_dir)
                .map_err(|e| anyhow!("compile GoalsRead: {e}"))
        })
        .unwrap();
    std::fs::remove_dir_all(&build_dir).unwrap();

    let inputs_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    for (tool_name, desc, schema, sym) in [
        (
            "goals_list",
            "Lean 4 goals_list",
            GOALS_LIST_SCHEMA,
            "erlkonig_goals_list",
        ),
        (
            "goals_resolve",
            "Lean 4 goals_resolve",
            GOALS_RESOLVE_SCHEMA,
            "erlkonig_goals_resolve",
        ),
        (
            "goals_priorities",
            "Lean 4 goals_priorities",
            GOALS_PRIORITIES_SCHEMA,
            "erlkonig_goals_priorities",
        ),
        (
            "goals_show",
            "Lean 4 goals_show",
            GOALS_SHOW_SCHEMA,
            "erlkonig_goals_show",
        ),
    ] {
        publish_tool_revision(
            &f.storage,
            private_faculties,
            tool_name,
            desc,
            schema,
            &[GOALS_SCOPE],
            sym,
            Some(GOALS_READ_SRC.as_bytes()),
            Some(&compiled.bytes),
            Some(&inputs_hex),
            Some(&art_hex),
            &[],
        )
        .unwrap();
    }

    // 2. Populate Workspace A with a realistic board exercising every feature of all 4 tools.
    let builtin_a = f.goals_for(goals_a.handle());
    let g_parent = builtin_a
        .add(
            "Parent substrate goal",
            AddOptions {
                status: "todo",
                parent: None,
                tags: &["b246c8b1".to_owned(), "urgent".to_owned()],
                note: Some(
                    "Initial note linking [design](wiki:1234abcd) and line two.\nSecond line.",
                ),
                persona: None,
            },
        )
        .unwrap();
    let parent_hex = format!("{:x}", g_parent.goal);
    let first_note_hex = format!("{:x}", g_parent.note.expect("initial note"));
    builtin_a.move_goal(&parent_hex, "doing", None).unwrap();
    builtin_a
        .note(
            &parent_hex,
            "Follow-up note superseding first with [memory](memory:deadbeef)",
            NoteOptions {
                tags: &["verified".to_owned(), "lean".to_owned()],
                references: &["479a6222c6973d19828862c83348e764fced60dd".to_owned()],
                supersedes: &[first_note_hex],
                persona: None,
            },
        )
        .unwrap();

    let g_child = builtin_a
        .add(
            "Child Lean migration",
            AddOptions {
                status: "doing",
                parent: Some(&parent_hex),
                tags: &["lean".to_owned()],
                note: Some("Child note"),
                persona: None,
            },
        )
        .unwrap();
    let child_hex = format!("{:x}", g_child.goal);

    let g_low = builtin_a
        .add(
            "Lower priority backlog goal",
            AddOptions {
                status: "todo",
                parent: None,
                tags: &["backlog".to_owned()],
                note: None,
                persona: None,
            },
        )
        .unwrap();
    let g_high = builtin_a
        .add(
            "Higher priority urgent goal",
            AddOptions {
                status: "todo",
                parent: None,
                tags: &["urgent".to_owned()],
                note: None,
                persona: None,
            },
        )
        .unwrap();
    builtin_a
        .prioritize(
            &format!("{:x}", g_high.goal),
            &format!("{:x}", g_low.goal),
            None,
        )
        .unwrap();
    let g_done = builtin_a
        .add(
            "Shipped milestone",
            AddOptions {
                status: "done",
                parent: None,
                tags: &["shipped".to_owned()],
                note: None,
                persona: None,
            },
        )
        .unwrap();
    builtin_a
        .add(
            "Custom review lane goal",
            AddOptions {
                status: "review",
                parent: None,
                tags: &[],
                note: None,
                persona: None,
            },
        )
        .unwrap();

    // Workspace B: separate private goals collection sharing the same Lean faculty collection.
    let builtin_b = f.goals_for(goals_b.handle());
    let g_beta = builtin_b
        .add(
            "Beta studio goal",
            AddOptions {
                status: "todo",
                parent: None,
                tags: &["beta".to_owned()],
                note: Some("Beta private note"),
                persona: None,
            },
        )
        .unwrap();
    let beta_hex = format!("{:x}", g_beta.goal);

    let ws_a = f.register_workspace(
        "Lean Read WS A",
        [
            (GOALS_SCOPE, goals_a.handle()),
            (FACULTY_SCOPE_ID, private_faculties.handle()),
        ],
    );
    let ws_b = f.register_workspace(
        "Lean Read WS B",
        [
            (GOALS_SCOPE, goals_b.handle()),
            (FACULTY_SCOPE_ID, private_faculties.handle()),
        ],
    );

    let trusted = BTreeSet::from([private_faculties.handle()]);
    let runtime = Arc::new(LeanWorkspaceFacultyRuntime::with_host_trusted_collections(
        trusted,
    ));
    let dispatch = f.dispatch(
        runtime,
        &[
            "goals_list",
            "goals_resolve",
            "goals_priorities",
            "goals_show",
        ],
    );
    let mut server = open_session(&dispatch);

    // 3. Exact byte-for-byte parity for `goals_list`.
    for (idx, (statuses, tags, all)) in [
        (vec![], vec![], false),
        (vec![], vec![], true),
        (vec!["doing".to_owned()], vec![], false),
        (vec![], vec!["urgent".to_owned()], false),
    ]
    .into_iter()
    .enumerate()
    {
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
            json!({
                "workspace": format!("{ws_a:X}"),
                "statuses": statuses,
                "tags": tags,
                "all": all,
            }),
        ));
        assert_eq!(actual, expected, "goals_list parity failed (case {idx})");
    }

    // 4. Exact byte-for-byte parity for `goals_resolve` (prefix, full id, errors, workspace isolation).
    let pfx = &parent_hex[..8];
    let expected_resolved = format!("{:x}\n", builtin_a.resolve(pfx).unwrap());
    let actual_resolved = call_text(&rpc_call(
        &mut server,
        20,
        "goals_resolve",
        json!({"workspace": format!("{ws_a:X}"), "prefix": pfx}),
    ));
    assert_eq!(actual_resolved, expected_resolved);

    let actual_full = call_text(&rpc_call(
        &mut server,
        21,
        "goals_resolve",
        json!({"workspace": format!("{ws_a:X}"), "prefix": parent_hex}),
    ));
    assert_eq!(actual_full, format!("{parent_hex}\n"));

    let empty_err = rpc_call(
        &mut server,
        22,
        "goals_resolve",
        json!({"workspace": format!("{ws_a:X}"), "prefix": "   "}),
    );
    assert_eq!(empty_err["result"]["isError"], Value::Bool(true));

    // Workspace B must NOT resolve Workspace A's prefix.
    let cross_ws_err = rpc_call(
        &mut server,
        23,
        "goals_resolve",
        json!({"workspace": format!("{ws_b:X}"), "prefix": pfx}),
    );
    assert_eq!(cross_ws_err["result"]["isError"], Value::Bool(true));

    let beta_resolved = call_text(&rpc_call(
        &mut server,
        24,
        "goals_resolve",
        json!({"workspace": format!("{ws_b:X}"), "prefix": &beta_hex[..8]}),
    ));
    assert_eq!(beta_resolved, format!("{beta_hex}\n"));

    // 5. Exact byte-for-byte parity for `goals_priorities` (default, all, filtered with `*` endpoints, tags).
    for (idx, (statuses, tags, all)) in [
        (vec![], vec![], false),
        (vec![], vec![], true),
        (vec!["todo".to_owned()], vec![], false),
        (vec!["doing".to_owned()], vec![], false),
        (vec![], vec!["urgent".to_owned()], false),
        (vec!["blocked".to_owned()], vec![], false),
    ]
    .into_iter()
    .enumerate()
    {
        let expected = builtin_a
            .priorities(ListOptions {
                statuses: &statuses,
                tags: &tags,
                all,
            })
            .unwrap()
            .text;
        let actual = call_text(&rpc_call(
            &mut server,
            30 + idx as u64,
            "goals_priorities",
            json!({
                "workspace": format!("{ws_a:X}"),
                "statuses": statuses,
                "tags": tags,
                "all": all,
            }),
        ));
        assert_eq!(
            actual, expected,
            "goals_priorities parity failed (case {idx})"
        );
    }

    // 6. Exact byte-for-byte parity for `goals_show` (parent with multi-status history + superseding note +
    // inline wiki/memory references + tags; child with Parent line; done goal; Workspace B isolation).
    for (idx, goal_query) in [
        parent_hex[..8].to_owned(),
        child_hex.clone(),
        format!("{:x}", g_done.goal),
    ]
    .into_iter()
    .enumerate()
    {
        let expected = builtin_a.show(&goal_query).unwrap().text;
        let actual = call_text(&rpc_call(
            &mut server,
            40 + idx as u64,
            "goals_show",
            json!({"workspace": format!("{ws_a:X}"), "id": goal_query}),
        ));
        assert_eq!(actual, expected, "goals_show parity failed (case {idx})");
    }

    let expected_beta_show = builtin_b.show(&beta_hex[..8]).unwrap().text;
    let actual_beta_show = call_text(&rpc_call(
        &mut server,
        45,
        "goals_show",
        json!({"workspace": format!("{ws_b:X}"), "id": &beta_hex[..8]}),
    ));
    assert_eq!(actual_beta_show, expected_beta_show);
    assert!(!actual_beta_show.contains("Parent substrate goal"));
}
