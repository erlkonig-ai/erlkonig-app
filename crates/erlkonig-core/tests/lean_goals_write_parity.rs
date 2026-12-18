//! End-to-end verification of migrating the ENTIRE Goals faculty (all 10/10 MCP
//! tools: `goals_list`, `goals_resolve`, `goals_priorities`, `goals_show`,
//! `goals_add`, `goals_move`, `goals_tag`, `goals_note`, `goals_prioritize`,
//! `goals_deprioritize`) into one multi-module proved Lean 4 faculty
//! (`GoalsList.lean` + `GoalsRead.lean` + `GoalsWrite.lean`) with:
//!
//! 1. All 10 built-in Rust Goals tools excluded from `WorkspaceDispatch` (zero
//!    Goals business logic left in the Rust host).
//! 2. Exact intrinsic entity ID parity against `faculties::goals::{goal_fragment,
//!    note_fragment}` AND exact read parity between Lean reads and built-in Rust
//!    `Goals::{board, priorities, show}` over the same pile.
//! 3. Strict write capability enforcement (`cfc92a7b`):
//!    - A read-only revision (`write_roles = []`) attempting to emit a commit
//!      is refused BEFORE committing any bytes.
//!    - Under a host-trusted selection collection (`FACULTY_SELECTION_SCOPE_ID`),
//!      a read-only pin (`select_workspace_tool_pinned`) refuses writes even when
//!      the shared revision declares `write_roles = [GOALS]`; upgrading the pin
//!      via `select_workspace_tool_pinned_with_writes` authorizes writes live.
//! 4. Cross-workspace isolation and cold-restart reload with zero source files
//!    on disk.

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
    FACULTY_SCOPE_ID, FACULTY_SELECTION_SCOPE_ID, LeanWorkspaceFacultyRuntime,
    LoadedFacultyRuntime, publish_tool_revision, publish_tool_revision_with_roles,
    publish_tool_revision_with_writes, select_workspace_tool_pinned,
    select_workspace_tool_pinned_with_roles, select_workspace_tool_pinned_with_writes,
};
use erlkonig_core::node_store::NodeStore;
use erlkonig_core::paths::Layout;
use erlkonig_core::workspace::Workspace;
use erlkonig_core::workspace_dispatch::WorkspaceDispatch;
use faculties::goals::{self, Goals, ListOptions};
use faculties::mcp::{self, Bytes};
use faculties::relations::{ProfileInput, Relations};
use faculties::schemas::compass::{self, DEFAULT_SCOPE_ID as GOALS_SCOPE};
use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS_SCOPE;
use faculties::storage::{Storage, read_fact_collection};
use serde_json::{Value, json};
use triblespace::core::capability::{CapabilityProof, capability_action};
use triblespace::core::collection::{
    Collection, CollectionHandle, CollectionStoreExt, private_policy,
};
use triblespace::core::metadata;
use triblespace::core::repo::{BlobStorePut, CapabilityProofStore, StorageFlush};
use triblespace::prelude::*;

const TRIBLESPACE_SRC: &str = include_str!("../lean/TribleSpace.lean");
const GOALS_LIST_SRC: &str = include_str!("../lean/GoalsList.lean");
const GOALS_READ_SRC: &str = include_str!("../lean/GoalsRead.lean");
const GOALS_WRITE_SRC: &str = include_str!("../lean/GoalsWrite.lean");

const GOALS_LIST_SCHEMA: &str = r#"{"type":"object","properties":{"all":{"type":"boolean","default":false},"tags":{"type":"array","items":{"type":"string"},"default":[]},"statuses":{"type":"array","items":{"type":"string"},"default":[]}},"additionalProperties":false}"#;
const GOALS_PRIORITIES_SCHEMA: &str = r#"{"type":"object","properties":{"all":{"type":"boolean","default":false},"tags":{"type":"array","items":{"type":"string"},"default":[]},"statuses":{"type":"array","items":{"type":"string"},"default":[]}},"additionalProperties":false}"#;
const GOALS_RESOLVE_SCHEMA: &str = r#"{"type":"object","properties":{"prefix":{"type":"string"}},"required":["prefix"],"additionalProperties":false}"#;
const GOALS_SHOW_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string"}},"required":["id"],"additionalProperties":false}"#;
const GOALS_ADD_SCHEMA: &str = r#"{"type":"object","properties":{"title":{"type":"string"},"status":{"type":"string","default":"todo"},"parent":{"type":"string"},"tags":{"type":"array","items":{"type":"string"},"default":[]},"note":{"type":"string"},"persona":{"type":"string"}},"required":["title"],"additionalProperties":false}"#;
const GOALS_MOVE_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string"},"status":{"type":"string"},"persona":{"type":"string"}},"required":["id","status"],"additionalProperties":false}"#;
const GOALS_TAG_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string"},"tags":{"type":"array","items":{"type":"string"},"minItems":1}},"required":["id","tags"],"additionalProperties":false}"#;
const GOALS_NOTE_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string"},"note":{"type":"string"},"tags":{"type":"array","items":{"type":"string"},"default":[]},"references":{"type":"array","items":{"type":"string"},"default":[]},"supersedes":{"type":"array","items":{"type":"string"},"default":[]},"persona":{"type":"string"}},"required":["id","note"],"additionalProperties":false}"#;
const GOALS_PRIORITY_SCHEMA: &str = r#"{"type":"object","properties":{"higher":{"type":"string"},"over":{"type":"string"},"persona":{"type":"string"}},"required":["higher","over"],"additionalProperties":false}"#;

const ALL_TEN_GOALS_TOOLS: &[&str] = &[
    "goals_add",
    "goals_list",
    "goals_priorities",
    "goals_move",
    "goals_tag",
    "goals_note",
    "goals_show",
    "goals_prioritize",
    "goals_deprioritize",
    "goals_resolve",
];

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
        let mut store = NodeStore::open(&self.layout.default_pile(), self.signer.clone()).unwrap();
        let view = store.config().unwrap();
        let id = store.put_workspace(&view, &ws).unwrap();
        store.close().unwrap();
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

    fn storage_for_goals(&self, goals_handle: CollectionHandle) -> Storage {
        let mut routes = BTreeMap::new();
        routes.insert(GOALS_SCOPE, goals_handle);
        self.storage.clone().with_collections(routes)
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

fn call_mcp_raw(server: &mut mcp::Server<'_>, name: &str, args: Value) -> Result<Value, String> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": args,
        }
    });
    let resp_str = server
        .dispatch(Bytes::from(req.to_string().into_bytes()))
        .unwrap()
        .unwrap();
    let resp: Value = serde_json::from_str(&resp_str).unwrap();
    if let Some(err) = resp.get("error") {
        return Err(err.to_string());
    }
    let result = resp["result"].clone();
    if result["isError"].as_bool() == Some(true) {
        let msg = result["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        return Err(msg);
    }
    Ok(result)
}

fn call_mcp_text(server: &mut mcp::Server<'_>, name: &str, args: Value) -> (String, Vec<String>) {
    let result = call_mcp_raw(server, name, args)
        .unwrap_or_else(|err| panic!("tool {name} unexpectedly failed: {err}"));
    let parts: Vec<&str> = result["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["text"].as_str())
        .collect();
    let main_text = parts.first().copied().unwrap_or("").to_owned();
    let notes = parts.iter().skip(1).map(|s| (*s).to_owned()).collect();
    (main_text, notes)
}

#[test]
fn full_lean_goals_faculty_write_and_read_parity_and_capability_enforcement() {
    let tc = LeanToolchain::discover().expect("Lean 4 toolchain required on test host");
    let f = Fixture::new();
    let k_root = SigningKey::from_bytes(&[99; 32]);
    let trust = vec![k_root.verifying_key()];
    let one = NonZeroUsize::new(1).unwrap();
    let node_pub = f.signer.verifying_key();

    // Compile all 4 Lean modules (TribleSpace + GoalsList + GoalsRead + GoalsWrite) into ONE
    // single shared library exporting all 10 Goals MCP tools, then delete build dir.
    let (h_ts, h_list, h_read, h_write) = f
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
            let hw: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                .put(GOALS_WRITE_SRC.to_owned())
                .map_err(|e| anyhow!("put GoalsWrite.lean: {e:?}"))?;
            store.flush().map_err(|e| anyhow!("flush sources: {e:?}"))?;
            Ok((ht, hl, hr, hw))
        })
        .unwrap();

    let spec = LeanBuildSpec {
        entry_module: "GoalsWrite",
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
            LeanModuleSource {
                module_name: "GoalsWrite",
                blob_handle: h_write,
            },
        ],
        exports: vec![
            LeanExportSpec::utf8("erlkonig_goals_list"),
            LeanExportSpec::utf8("erlkonig_goals_resolve"),
            LeanExportSpec::utf8("erlkonig_goals_priorities"),
            LeanExportSpec::utf8("erlkonig_goals_show"),
            LeanExportSpec::utf8("erlkonig_goals_add"),
            LeanExportSpec::utf8("erlkonig_goals_move"),
            LeanExportSpec::utf8("erlkonig_goals_tag"),
            LeanExportSpec::utf8("erlkonig_goals_note"),
            LeanExportSpec::utf8("erlkonig_goals_prioritize"),
            LeanExportSpec::utf8("erlkonig_goals_deprioritize"),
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

    let build_dir = f._dir.path().join("lean-build-goals-write");
    let compiled = f
        .storage
        .with_store(|store, _signer, _runtime| {
            let snap = store.snapshot()?;
            compile_authorized(&snap, &tc, &trust, node_pub, one, &spec, &build_dir)
                .map_err(|e| anyhow!("compile full 10-tool Lean Goals faculty: {e}"))
        })
        .unwrap();
    std::fs::remove_dir_all(&build_dir).unwrap();

    let build_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    let goals_a = f.private_collection("goals-a");
    let goals_b = f.private_collection("goals-b");
    let fac_col = f.private_collection("fac-defs-full-goals");
    let sel_col_a = f.private_collection("fac-sel-a");
    let sel_col_b = f.private_collection("fac-sel-b");

    // Seed Goals' LWW status register on goals_a (one empty kind-catalog commit
    // + `seed_attached`, zero goals) just like any existing Goals collection, so
    // every subsequent Lean `goals_add`/`goals_move` automatically updates it
    // through domain-agnostic `ensure_downstream`.
    f.storage
        .with_store(|store, signer, runtime| {
            store.commit(goals_a, signer, goals::kind_catalog_fragment())?;
            let status = store.attach(
                goals_a,
                triblespace::core::collection::lww_register::register_coordinates(
                    compass::board::status_of.id(),
                    metadata::created_at.id(),
                ),
            )?;
            runtime.block_on(faculties::storage::seed_attached(store, status, signer))?;
            store.flush()?;
            Ok(())
        })
        .unwrap();

    let read_tools = [
        ("goals_list", GOALS_LIST_SCHEMA, "erlkonig_goals_list"),
        (
            "goals_resolve",
            GOALS_RESOLVE_SCHEMA,
            "erlkonig_goals_resolve",
        ),
        (
            "goals_priorities",
            GOALS_PRIORITIES_SCHEMA,
            "erlkonig_goals_priorities",
        ),
        ("goals_show", GOALS_SHOW_SCHEMA, "erlkonig_goals_show"),
    ];
    let write_tools = [
        ("goals_add", GOALS_ADD_SCHEMA, "erlkonig_goals_add"),
        ("goals_move", GOALS_MOVE_SCHEMA, "erlkonig_goals_move"),
        ("goals_tag", GOALS_TAG_SCHEMA, "erlkonig_goals_tag"),
        ("goals_note", GOALS_NOTE_SCHEMA, "erlkonig_goals_note"),
        (
            "goals_prioritize",
            GOALS_PRIORITY_SCHEMA,
            "erlkonig_goals_prioritize",
        ),
        (
            "goals_deprioritize",
            GOALS_PRIORITY_SCHEMA,
            "erlkonig_goals_deprioritize",
        ),
    ];

    let mut rev_ids = BTreeMap::new();
    for (name, schema, sym) in read_tools {
        let rev = publish_tool_revision(
            &f.storage,
            fac_col,
            name,
            &format!("Lean 4 proved {name}"),
            schema,
            &[GOALS_SCOPE],
            sym,
            Some(GOALS_WRITE_SRC.as_bytes()),
            Some(&compiled.bytes),
            Some(&build_hex),
            Some(&art_hex),
            &[],
        )
        .unwrap();
        rev_ids.insert(name, rev);
        select_workspace_tool_pinned(&f.storage, sel_col_a, name, rev, &build_hex, &art_hex, &[])
            .unwrap();
        select_workspace_tool_pinned(&f.storage, sel_col_b, name, rev, &build_hex, &art_hex, &[])
            .unwrap();
    }

    let mut add_sel_a_readonly = None;
    for (name, schema, sym) in write_tools {
        let rev = publish_tool_revision_with_writes(
            &f.storage,
            fac_col,
            name,
            &format!("Lean 4 proved {name}"),
            schema,
            &[GOALS_SCOPE],
            &[GOALS_SCOPE],
            sym,
            Some(GOALS_WRITE_SRC.as_bytes()),
            Some(&compiled.bytes),
            Some(&build_hex),
            Some(&art_hex),
            &[],
        )
        .unwrap();
        rev_ids.insert(name, rev);
        if name == "goals_add" {
            // First pin `goals_add` WITHOUT write authorization on Workspace A to
            // verify host-trusted selection refuses write escalation!
            let sel = select_workspace_tool_pinned(
                &f.storage,
                sel_col_a,
                name,
                rev,
                &build_hex,
                &art_hex,
                &[],
            )
            .unwrap();
            add_sel_a_readonly = Some(sel);
        } else {
            select_workspace_tool_pinned_with_writes(
                &f.storage,
                sel_col_a,
                name,
                rev,
                &build_hex,
                &art_hex,
                &[GOALS_SCOPE],
                &[],
            )
            .unwrap();
        }
    }

    // Rogue revision: declares `write_roles = []`, points at `erlkonig_goals_add`
    // (which emits a commit) — must be refused even if selection allows writes!
    let rogue_add_rev = publish_tool_revision(
        &f.storage,
        fac_col,
        "rogue_readonly_add",
        "Read-only tool attempting a commit",
        GOALS_ADD_SCHEMA,
        &[GOALS_SCOPE],
        "erlkonig_goals_add",
        Some(GOALS_WRITE_SRC.as_bytes()),
        Some(&compiled.bytes),
        Some(&build_hex),
        Some(&art_hex),
        &[],
    )
    .unwrap();
    select_workspace_tool_pinned_with_writes(
        &f.storage,
        sel_col_a,
        "rogue_readonly_add",
        rogue_add_rev,
        &build_hex,
        &art_hex,
        &[GOALS_SCOPE],
        &[],
    )
    .unwrap();

    let ws_a = f.register_workspace(
        "Workspace A (All-Lean Goals)",
        [
            (GOALS_SCOPE, goals_a.handle()),
            (FACULTY_SCOPE_ID, fac_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col_a.handle()),
        ],
    );
    let ws_b = f.register_workspace(
        "Workspace B (Isolated Empty)",
        [
            (GOALS_SCOPE, goals_b.handle()),
            (FACULTY_SCOPE_ID, fac_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_col_b.handle()),
        ],
    );
    let ws_a_hex = format!("{ws_a:X}");
    let ws_b_hex = format!("{ws_b:X}");

    let trusted = BTreeSet::from([sel_col_a.handle(), sel_col_b.handle()]);
    let runtime = Arc::new(LeanWorkspaceFacultyRuntime::with_host_trusted_collections(
        trusted.clone(),
    ));
    let dispatch = f.dispatch(runtime, ALL_TEN_GOALS_TOOLS);
    let mut server = open_session(&dispatch);

    // -----------------------------------------------------------------------
    // 1. Security / Capability Refusal Checks (cfc92a7b)
    // -----------------------------------------------------------------------
    let rogue_err = call_mcp_raw(
        &mut server,
        "rogue_readonly_add",
        json!({ "workspace": ws_a_hex, "title": "Should never commit" }),
    )
    .expect_err("read-only revision must be refused before committing");
    assert!(
        rogue_err.contains("undeclared write_role"),
        "expected undeclared write_role error, got: {rogue_err}"
    );

    let unpinned_write_err = call_mcp_raw(
        &mut server,
        "goals_add",
        json!({ "workspace": ws_a_hex, "title": "Should be blocked by read-only pin" }),
    )
    .expect_err("read-only selection pin must block write escalation");
    assert!(
        unpinned_write_err.contains("undeclared write_role"),
        "expected undeclared write_role error under read-only pin, got: {unpinned_write_err}"
    );

    // Confirm ZERO goals were committed to Workspace A!
    let (empty_board, _) =
        call_mcp_text(&mut server, "goals_list", json!({ "workspace": ws_a_hex }));
    assert_eq!(empty_board, "No goals yet.\n");

    // Live authorization upgrade in host-trusted selection collection -> now `goals_add` succeeds!
    select_workspace_tool_pinned_with_writes(
        &f.storage,
        sel_col_a,
        "goals_add",
        rev_ids["goals_add"],
        &build_hex,
        &art_hex,
        &[GOALS_SCOPE],
        &[add_sel_a_readonly.unwrap()],
    )
    .unwrap();

    // -----------------------------------------------------------------------
    // 2. Full 10-Tool Lean Goals Lifecycle + Byte-for-Byte Parity
    // -----------------------------------------------------------------------
    let actor_a = "11111111111111111111111111111111";
    let actor_b = "22222222222222222222222222222222";

    let (add_parent_out, _) = call_mcp_text(
        &mut server,
        "goals_add",
        json!({
            "workspace": ws_a_hex,
            "title": "Ship $snapshots and $snap",
            "status": "DOING",
            "tags": ["lean", "  architecture ", "lean"],
            "note": "Initial plan see [spec](wiki:deadbeef) and [code](git:cafe1234)",
            "persona": actor_a,
        }),
    );
    let parent_lines: Vec<&str> = add_parent_out.lines().collect();
    assert_eq!(
        parent_lines.len(),
        2,
        "expected goal + note lines: {add_parent_out}"
    );
    let parent_id_hex = parent_lines[0]
        .strip_prefix("Added goal ")
        .unwrap()
        .to_owned();
    let parent_id = Id::from_hex(&parent_id_hex).expect("valid 32-hex goal id");
    let first_note_hex = parent_lines[1]
        .strip_prefix("Added note ")
        .unwrap()
        .strip_suffix(&format!(" to goal {parent_id_hex}"))
        .unwrap()
        .to_owned();
    let first_note_id = Id::from_hex(&first_note_hex).expect("valid 32-hex note id");

    // Verify EXACT intrinsic entity ID parity against `faculties::goals::goal_fragment`
    // and `faculties::goals::note_fragment` using the exact `created_at` stored in the pile!
    let (stored_created_at, stored_note_created_at) = f
        .storage_for_goals(goals_a.handle())
        .with_store(|store, signer, runtime| {
            let col = f.storage_for_goals(goals_a.handle()).open_collection_read(
                store,
                GOALS_SCOPE,
                signer.verifying_key(),
                runtime,
            )?;
            let snap = store.snapshot()?;
            let (facts, _support) = read_fact_collection(col, &snap)?;
            let g_at = find!(
                at: compass::IntervalValue,
                pattern!(&facts, [{ parent_id @ metadata::created_at: ?at }])
            )
            .next()
            .unwrap();
            let n_at = find!(
                at: compass::IntervalValue,
                pattern!(&facts, [{ first_note_id @ metadata::created_at: ?at }])
            )
            .next()
            .unwrap();
            Ok((g_at, n_at))
        })
        .unwrap();

    let (_, expected_parent_id) = goals::goal_fragment(
        "Ship $snapshots and $snap",
        vec![
            "lean".to_owned(),
            "  architecture ".to_owned(),
            "lean".to_owned(),
        ],
        None,
        stored_created_at,
    )
    .unwrap();
    assert_eq!(
        parent_id, expected_parent_id,
        "Lean-authored goal MUST derive the EXACT same TribleSpace intrinsic ID as faculties::goals::goal_fragment"
    );

    let (_, expected_note_id) = goals::note_fragment(
        parent_id,
        "Initial plan see [spec](wiki:deadbeef) and [code](git:cafe1234)",
        vec![],
        vec!["git:cafe1234".to_owned(), "wiki:deadbeef".to_owned()],
        vec![],
        Some(Id::from_hex(actor_a).unwrap()),
        stored_note_created_at,
    )
    .unwrap();
    assert_eq!(
        first_note_id, expected_note_id,
        "Lean-authored note MUST derive the EXACT same TribleSpace intrinsic ID as faculties::goals::note_fragment"
    );

    // Add Child Goal using a short hex prefix for `parent`!
    let parent_prefix = &parent_id_hex[..8];
    let (add_child_out, _) = call_mcp_text(
        &mut server,
        "goals_add",
        json!({
            "workspace": ws_a_hex,
            "title": "Write parity tests",
            "status": "todo",
            "parent": parent_prefix,
            "tags": ["lean"],
        }),
    );
    let child_id_hex = add_child_out
        .trim()
        .strip_prefix("Added goal ")
        .unwrap()
        .to_owned();

    // Add Independent Goal C (done) and Goal D (blocked)
    let (add_c_out, _) = call_mcp_text(
        &mut server,
        "goals_add",
        json!({
            "workspace": ws_a_hex,
            "title": "Design write envelope",
            "status": "todo",
            "tags": ["architecture"],
        }),
    );
    let goal_c_hex = add_c_out
        .trim()
        .strip_prefix("Added goal ")
        .unwrap()
        .to_owned();

    let (add_d_out, _) = call_mcp_text(
        &mut server,
        "goals_add",
        json!({
            "workspace": ws_a_hex,
            "title": "Document hot-swap",
            "status": "blocked",
            "tags": ["docs"],
        }),
    );
    let goal_d_hex = add_d_out
        .trim()
        .strip_prefix("Added goal ")
        .unwrap()
        .to_owned();

    // `goals_move`: move Goal C to `done` with persona B
    let (move_out, _) = call_mcp_text(
        &mut server,
        "goals_move",
        json!({
            "workspace": ws_a_hex,
            "id": &goal_c_hex[..8],
            "status": "DONE",
            "persona": actor_b,
        }),
    );
    assert_eq!(move_out, format!("Moved goal {goal_c_hex} to done\n"));

    // `goals_tag`: add one new tag + one already-held tag, then re-tag purely held tags
    let (tag_out_1, _) = call_mcp_text(
        &mut server,
        "goals_tag",
        json!({
            "workspace": ws_a_hex,
            "id": parent_prefix,
            "tags": ["lean", "verified"],
        }),
    );
    assert_eq!(
        tag_out_1,
        format!("Tagged goal {parent_id_hex}: verified\nGoal {parent_id_hex} already has: lean\n")
    );
    let (tag_out_2, _) = call_mcp_text(
        &mut server,
        "goals_tag",
        json!({
            "workspace": ws_a_hex,
            "id": parent_prefix,
            "tags": ["verified", "lean"],
        }),
    );
    assert_eq!(
        tag_out_2,
        format!("Goal {parent_id_hex} already has: lean, verified\n")
    );

    // `goals_note`: append a note superseding `first_note_id`, with tags + explicit & inline refs
    let (note_out, _) = call_mcp_text(
        &mut server,
        "goals_note",
        json!({
            "workspace": ws_a_hex,
            "id": parent_prefix,
            "note": "Updated plan linking [mem](memory:1234abcd)",
            "tags": ["update"],
            "references": ["files:9999aaaa"],
            "supersedes": [first_note_hex],
            "persona": actor_b,
        }),
    );
    assert!(
        note_out.starts_with("Added note ")
            && note_out.ends_with(&format!(" to goal {parent_id_hex}\n")),
        "unexpected goals_note output: {note_out}"
    );

    // `goals_prioritize`:
    let self_err = call_mcp_raw(
        &mut server,
        "goals_prioritize",
        json!({ "workspace": ws_a_hex, "higher": &goal_d_hex[..8], "over": &goal_d_hex[..8] }),
    )
    .expect_err("self-priority must fail");
    assert!(
        self_err.contains("cannot prioritize a goal over itself"),
        "{self_err}"
    );

    let parent_over_child_err = call_mcp_raw(
        &mut server,
        "goals_prioritize",
        json!({ "workspace": ws_a_hex, "higher": parent_prefix, "over": &child_id_hex[..8] }),
    )
    .expect_err("parent over child must fail");
    assert!(
        parent_over_child_err.contains("children are implicitly prioritized over their parents"),
        "{parent_over_child_err}"
    );

    // Rank parent > D, flip to D > parent, rank parent > C, verify C > D closes a cycle!
    let (prio_1, _) = call_mcp_text(
        &mut server,
        "goals_prioritize",
        json!({ "workspace": ws_a_hex, "higher": parent_prefix, "over": &goal_d_hex[..8], "persona": actor_a }),
    );
    assert_eq!(prio_1, "Ship $snapshots and $snap > Document hot-swap\n");

    let (prio_flip, _) = call_mcp_text(
        &mut server,
        "goals_prioritize",
        json!({ "workspace": ws_a_hex, "higher": &goal_d_hex[..8], "over": parent_prefix, "persona": actor_b }),
    );
    assert_eq!(prio_flip, "Document hot-swap > Ship $snapshots and $snap\n");

    let (prio_pc, _) = call_mcp_text(
        &mut server,
        "goals_prioritize",
        json!({ "workspace": ws_a_hex, "higher": parent_prefix, "over": &goal_c_hex[..8] }),
    );
    assert_eq!(
        prio_pc,
        "Ship $snapshots and $snap > Design write envelope\n"
    );

    let cycle_err = call_mcp_raw(
        &mut server,
        "goals_prioritize",
        json!({ "workspace": ws_a_hex, "higher": &goal_c_hex[..8], "over": &goal_d_hex[..8] }),
    )
    .expect_err("3-goal priority cycle C > D > parent > C must be rejected");
    assert!(
        cycle_err.contains("would create a priority cycle"),
        "{cycle_err}"
    );

    // `goals_deprioritize`: remove D > parent, verify second removal fails
    let (deprio_out, _) = call_mcp_text(
        &mut server,
        "goals_deprioritize",
        json!({ "workspace": ws_a_hex, "higher": &goal_d_hex[..8], "over": parent_prefix }),
    );
    assert_eq!(
        deprio_out,
        "Removed: Document hot-swap > Ship $snapshots and $snap\n"
    );

    let deprio_err = call_mcp_raw(
        &mut server,
        "goals_deprioritize",
        json!({ "workspace": ws_a_hex, "higher": &goal_d_hex[..8], "over": parent_prefix }),
    )
    .expect_err("deprioritizing inactive edge must fail");
    assert!(
        deprio_err.contains("no active priority relationship between these goals"),
        "{deprio_err}"
    );

    // -----------------------------------------------------------------------
    // 3. Byte-for-byte comparison: Lean reads vs Built-in Rust `Goals` reads
    //    over the EXACT pile authored exclusively by Lean!
    // -----------------------------------------------------------------------
    let rust_goals_a = Goals::with_storage(f.storage_for_goals(goals_a.handle()));

    let (lean_list_all, lean_list_notes) = call_mcp_text(
        &mut server,
        "goals_list",
        json!({ "workspace": ws_a_hex, "all": true }),
    );
    let rust_list_all = rust_goals_a
        .board(ListOptions {
            all: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        lean_list_all, rust_list_all.text,
        "goals_list(all=true) parity"
    );
    assert_eq!(lean_list_notes, rust_list_all.notes);

    let (lean_prio_all, lean_prio_notes) = call_mcp_text(
        &mut server,
        "goals_priorities",
        json!({ "workspace": ws_a_hex, "all": true }),
    );
    let rust_prio_all = rust_goals_a
        .priorities(ListOptions {
            all: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        lean_prio_all, rust_prio_all.text,
        "goals_priorities(all=true) parity"
    );
    assert_eq!(lean_prio_notes, rust_prio_all.notes);

    for gid_hex in [&parent_id_hex, &child_id_hex, &goal_c_hex, &goal_d_hex] {
        let (lean_show, lean_show_notes) = call_mcp_text(
            &mut server,
            "goals_show",
            json!({ "workspace": ws_a_hex, "id": &gid_hex[..8] }),
        );
        let rust_show = rust_goals_a.show(&gid_hex[..8]).unwrap();
        assert_eq!(lean_show, rust_show.text, "goals_show parity for {gid_hex}");
        assert_eq!(lean_show_notes, rust_show.notes);

        let (lean_res, _) = call_mcp_text(
            &mut server,
            "goals_resolve",
            json!({ "workspace": ws_a_hex, "prefix": &gid_hex[..8] }),
        );
        assert_eq!(lean_res, format!("{gid_hex}\n"));
    }

    // -----------------------------------------------------------------------
    // 4. Cross-workspace isolation + Cold restart reload
    // -----------------------------------------------------------------------
    let (ws_b_board, _) = call_mcp_text(
        &mut server,
        "goals_list",
        json!({ "workspace": ws_b_hex, "all": true }),
    );
    assert_eq!(ws_b_board, "No goals yet.\n");

    drop(server);
    drop(dispatch);

    let cold_runtime = Arc::new(LeanWorkspaceFacultyRuntime::with_host_trusted_collections(
        trusted,
    ));
    let cold_dispatch = f.dispatch(cold_runtime, ALL_TEN_GOALS_TOOLS);
    let mut cold_server = open_session(&cold_dispatch);

    let (cold_list, _) = call_mcp_text(
        &mut cold_server,
        "goals_list",
        json!({ "workspace": ws_a_hex, "all": true }),
    );
    assert_eq!(
        cold_list, rust_list_all.text,
        "cold-restart goals_list parity"
    );

    let (cold_add, _) = call_mcp_text(
        &mut cold_server,
        "goals_add",
        json!({
            "workspace": ws_a_hex,
            "title": "Cold-restarted Lean goal",
            "status": "todo",
        }),
    );
    assert!(cold_add.starts_with("Added goal "), "{cold_add}");

    let rust_after_cold = rust_goals_a
        .board(ListOptions {
            all: true,
            ..Default::default()
        })
        .unwrap();
    assert!(
        rust_after_cold.text.contains("Cold-restarted Lean goal"),
        "built-in Rust Goals must see cold-restarted Lean commit: {}",
        rust_after_cold.text
    );

    // Confirm all 10 tool names are present in `tools/list` exclusively from the Lean faculty.
    let list_req = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
    let list_resp: Value = serde_json::from_str(
        &cold_server
            .dispatch(Bytes::from(list_req.to_string().into_bytes()))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let advertised: BTreeSet<String> = list_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_owned))
        .collect();
    for tool_name in ALL_TEN_GOALS_TOOLS {
        assert!(
            advertised.contains(*tool_name),
            "expected Lean-loaded tool {tool_name} in tools/list"
        );
    }
}

#[test]
fn lean_goals_write_optional_relations_persona_and_mentions() {
    let mention_attr_hex = format!("{:x}", compass::board::mention.id());
    assert!(
        GOALS_WRITE_SRC.contains(&mention_attr_hex),
        "GoalsWrite.lean ATTR_MENTION must match derived board::mention.id() = {mention_attr_hex}"
    );

    let tc = LeanToolchain::discover().expect("Lean 4 toolchain required on test host");
    let f = Fixture::new();
    let k_root = SigningKey::from_bytes(&[101; 32]);
    let trust = vec![k_root.verifying_key()];
    let one = NonZeroUsize::new(1).unwrap();
    let node_pub = f.signer.verifying_key();

    // Compile the Lean Goals faculty once.
    let (h_ts, h_list, h_read, h_write) = f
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
            let hw: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                .put(GOALS_WRITE_SRC.to_owned())
                .map_err(|e| anyhow!("put GoalsWrite.lean: {e:?}"))?;
            store.flush().map_err(|e| anyhow!("flush sources: {e:?}"))?;
            Ok((ht, hl, hr, hw))
        })
        .unwrap();

    let spec = LeanBuildSpec {
        entry_module: "GoalsWrite",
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
            LeanModuleSource {
                module_name: "GoalsWrite",
                blob_handle: h_write,
            },
        ],
        exports: vec![
            LeanExportSpec::utf8("erlkonig_goals_list"),
            LeanExportSpec::utf8("erlkonig_goals_show"),
            LeanExportSpec::utf8("erlkonig_goals_add"),
            LeanExportSpec::utf8("erlkonig_goals_move"),
            LeanExportSpec::utf8("erlkonig_goals_note"),
            LeanExportSpec::utf8("erlkonig_goals_prioritize"),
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

    let build_dir = f._dir.path().join("lean-build-goals-relations");
    let compiled = f
        .storage
        .with_store(|store, _signer, _runtime| {
            let snap = store.snapshot()?;
            compile_authorized(&snap, &tc, &trust, node_pub, one, &spec, &build_dir)
                .map_err(|e| anyhow!("compile Lean Goals+Relations faculty: {e}"))
        })
        .unwrap();
    std::fs::remove_dir_all(&build_dir).unwrap();
    let build_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    let goals_rel = f.private_collection("goals-with-relations");
    let goals_only = f.private_collection("goals-only");
    let rel_col = f.private_collection("relations-private");
    let fac_col = f.private_collection("fac-defs-relations");
    let sel_rel_unauth = f.private_collection("sel-rel-unauth");
    let sel_rel_auth = f.private_collection("sel-rel-auth");
    let sel_goals_only = f.private_collection("sel-goals-only");

    // Seed Goals' LWW status register on `goals_rel` so built-in `Goals::show`/`board` stay live.
    f.storage
        .with_store(|store, signer, runtime| {
            store.commit(goals_rel, signer, goals::kind_catalog_fragment())?;
            let status = store.attach(
                goals_rel,
                triblespace::core::collection::lww_register::register_coordinates(
                    compass::board::status_of.id(),
                    metadata::created_at.id(),
                ),
            )?;
            runtime.block_on(faculties::storage::seed_attached(store, status, signer))?;
            store.flush()?;
            Ok(())
        })
        .unwrap();

    // Populate real Relations collection: active ada (alias lovelace), active sol (alias liora-gpt),
    // retired ghost, and active group colony.
    let mut rel_routes = BTreeMap::new();
    rel_routes.insert(RELATIONS_SCOPE, rel_col.handle());
    let rel_ops = Relations::with_storage(f.storage.clone().with_collections(rel_routes));
    let ada_id = rel_ops
        .add(
            ProfileInput {
                label: "ada".to_owned(),
                aliases: vec!["lovelace".to_owned()],
                ..Default::default()
            },
            None,
            &[],
        )
        .unwrap()
        .value
        .person;
    let sol_id = rel_ops
        .add(
            ProfileInput {
                label: "sol".to_owned(),
                aliases: vec!["liora-gpt".to_owned()],
                ..Default::default()
            },
            None,
            &[],
        )
        .unwrap()
        .value
        .person;
    let ghost_id = rel_ops
        .add(
            ProfileInput {
                label: "ghost".to_owned(),
                ..Default::default()
            },
            None,
            &[],
        )
        .unwrap()
        .value
        .person;
    rel_ops.retire(&format!("{ghost_id:x}")).unwrap();
    let colony_id = rel_ops.group_create("colony").unwrap().group;

    // Publish read + write tools with `optional_roles = [RELATIONS_SCOPE]` on write tools.
    let mut rev_ids = BTreeMap::new();
    for (name, schema, sym) in [
        ("goals_list", GOALS_LIST_SCHEMA, "erlkonig_goals_list"),
        ("goals_show", GOALS_SHOW_SCHEMA, "erlkonig_goals_show"),
    ] {
        let rev = publish_tool_revision(
            &f.storage,
            fac_col,
            name,
            &format!("Lean {name}"),
            schema,
            &[GOALS_SCOPE],
            sym,
            Some(GOALS_WRITE_SRC.as_bytes()),
            Some(&compiled.bytes),
            Some(&build_hex),
            Some(&art_hex),
            &[],
        )
        .unwrap();
        rev_ids.insert(name, rev);
        for sel in [sel_rel_unauth, sel_rel_auth, sel_goals_only] {
            select_workspace_tool_pinned(&f.storage, sel, name, rev, &build_hex, &art_hex, &[])
                .unwrap();
        }
    }
    for (name, schema, sym) in [
        ("goals_add", GOALS_ADD_SCHEMA, "erlkonig_goals_add"),
        ("goals_move", GOALS_MOVE_SCHEMA, "erlkonig_goals_move"),
        ("goals_note", GOALS_NOTE_SCHEMA, "erlkonig_goals_note"),
        (
            "goals_prioritize",
            GOALS_PRIORITY_SCHEMA,
            "erlkonig_goals_prioritize",
        ),
    ] {
        let rev = publish_tool_revision_with_roles(
            &f.storage,
            fac_col,
            name,
            &format!("Lean {name}"),
            schema,
            &[GOALS_SCOPE],
            &[RELATIONS_SCOPE],
            &[GOALS_SCOPE],
            sym,
            Some(GOALS_WRITE_SRC.as_bytes()),
            Some(&compiled.bytes),
            Some(&build_hex),
            Some(&art_hex),
            &[],
        )
        .unwrap();
        rev_ids.insert(name, rev);
        // `sel_rel_unauth` authorizes write on GOALS but NOT optional read on RELATIONS!
        select_workspace_tool_pinned_with_writes(
            &f.storage,
            sel_rel_unauth,
            name,
            rev,
            &build_hex,
            &art_hex,
            &[GOALS_SCOPE],
            &[],
        )
        .unwrap();
        // `sel_rel_auth` and `sel_goals_only` authorize BOTH optional read on RELATIONS and write on GOALS.
        for sel in [sel_rel_auth, sel_goals_only] {
            select_workspace_tool_pinned_with_roles(
                &f.storage,
                sel,
                name,
                rev,
                &build_hex,
                &art_hex,
                &[RELATIONS_SCOPE],
                &[GOALS_SCOPE],
                &[],
            )
            .unwrap();
        }
    }

    // Workspace 1: Goals-only (no RELATIONS route) — optional_roles must NOT block execution.
    let ws_goals_only = f.register_workspace(
        "Goals Only WS",
        [
            (GOALS_SCOPE, goals_only.handle()),
            (FACULTY_SCOPE_ID, fac_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_goals_only.handle()),
        ],
    );
    // Workspace 2: Routes RELATIONS, but selection pin did NOT authorize RELATIONS optional_role.
    let ws_rel_unauth = f.register_workspace(
        "Relations Unauth Pin WS",
        [
            (GOALS_SCOPE, goals_rel.handle()),
            (RELATIONS_SCOPE, rel_col.handle()),
            (FACULTY_SCOPE_ID, fac_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_rel_unauth.handle()),
        ],
    );
    // Workspace 3: Routes RELATIONS AND selection pin authorizes RELATIONS optional_role.
    let ws_rel_auth = f.register_workspace(
        "Relations Authorized WS",
        [
            (GOALS_SCOPE, goals_rel.handle()),
            (RELATIONS_SCOPE, rel_col.handle()),
            (FACULTY_SCOPE_ID, fac_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_rel_auth.handle()),
        ],
    );

    let trusted = BTreeSet::from([
        sel_rel_unauth.handle(),
        sel_rel_auth.handle(),
        sel_goals_only.handle(),
    ]);
    let runtime = Arc::new(LeanWorkspaceFacultyRuntime::with_host_trusted_collections(
        trusted,
    ));
    let dispatch = f.dispatch(runtime, ALL_TEN_GOALS_TOOLS);
    let mut server = open_session(&dispatch);

    // 1. Goals-only workspace works seamlessly without Relations mounted.
    let (only_out, _) = call_mcp_text(
        &mut server,
        "goals_add",
        json!({ "workspace": format!("{ws_goals_only:X}"), "title": "Works without Relations" }),
    );
    assert!(only_out.starts_with("Added goal "), "{only_out}");
    let only_err = call_mcp_raw(
        &mut server,
        "goals_add",
        json!({
            "workspace": format!("{ws_goals_only:X}"),
            "title": "Label without Relations",
            "persona": "ada",
        }),
    )
    .expect_err("label persona without Relations must fail cleanly");
    assert!(
        only_err.contains("when Relations is not mounted"),
        "{only_err}"
    );

    // 2. Host-trusted selection pin gating: Relations is routed, revision asked for it,
    //    but selection did NOT authorize `optional_role = RELATIONS` -> zero leak!
    let unauth_err = call_mcp_raw(
        &mut server,
        "goals_add",
        json!({
            "workspace": format!("{ws_rel_unauth:X}"),
            "title": "Should not read Relations",
            "persona": "ada",
        }),
    )
    .expect_err("unapproved optional_role must not expose Relations");
    assert!(
        unauth_err.contains("when Relations is not mounted"),
        "{unauth_err}"
    );

    // 3. Authorized Relations workspace: alias persona + @mentions for persons/groups + retired filtering!
    let ws_auth_hex = format!("{ws_rel_auth:X}");
    let title = "Coordinate with @sol and @colony (not ada@example.org)";
    let init_note = "Ping @Ada. and @ghost and @nobody";
    let (add_out, _) = call_mcp_text(
        &mut server,
        "goals_add",
        json!({
            "workspace": ws_auth_hex,
            "title": title,
            "status": "doing",
            "note": init_note,
            "persona": "lovelace", // alias of `ada`!
        }),
    );
    let lines: Vec<&str> = add_out.lines().collect();
    assert_eq!(lines.len(), 2, "{add_out}");
    let goal_hex = lines[0].strip_prefix("Added goal ").unwrap().to_owned();
    let goal_id = Id::from_hex(&goal_hex).unwrap();
    let note_hex = lines[1]
        .strip_prefix("Added note ")
        .unwrap()
        .strip_suffix(&format!(" to goal {goal_hex}"))
        .unwrap()
        .to_owned();
    let note_id = Id::from_hex(&note_hex).unwrap();

    // Add a second goal & exercise `goals_move`, `goals_note`, `goals_prioritize` with persona labels.
    let (add2_out, _) = call_mcp_text(
        &mut server,
        "goals_add",
        json!({
            "workspace": ws_auth_hex,
            "title": "Second goal",
            "persona": "liora-gpt", // alias of `sol`!
        }),
    );
    let goal2_hex = add2_out
        .trim()
        .strip_prefix("Added goal ")
        .unwrap()
        .to_owned();

    let (move_out, _) = call_mcp_text(
        &mut server,
        "goals_move",
        json!({
            "workspace": ws_auth_hex,
            "id": &goal_hex[..8],
            "status": "blocked",
            "persona": "sol",
        }),
    );
    assert_eq!(move_out, format!("Moved goal {goal_hex} to blocked\n"));

    let (note2_out, _) = call_mcp_text(
        &mut server,
        "goals_note",
        json!({
            "workspace": ws_auth_hex,
            "id": &goal_hex[..8],
            "note": "Review with @colony and @lovelace",
            "persona": "ada",
        }),
    );
    let note2_hex = note2_out
        .trim()
        .strip_prefix("Added note ")
        .unwrap()
        .strip_suffix(&format!(" to goal {goal_hex}"))
        .unwrap()
        .to_owned();
    let note2_id = Id::from_hex(&note2_hex).unwrap();

    // Retired persona MUST be rejected!
    let retired_err = call_mcp_raw(
        &mut server,
        "goals_prioritize",
        json!({
            "workspace": ws_auth_hex,
            "higher": &goal_hex[..8],
            "over": &goal2_hex[..8],
            "persona": "ghost",
        }),
    )
    .expect_err("retired persona must fail");
    assert!(retired_err.contains("is retired"), "{retired_err}");

    // Active persona label succeeds!
    let (prio_out, _) = call_mcp_text(
        &mut server,
        "goals_prioritize",
        json!({
            "workspace": ws_auth_hex,
            "higher": &goal_hex[..8],
            "over": &goal2_hex[..8],
            "persona": "sol",
        }),
    );
    assert_eq!(prio_out, format!("{title} > Second goal\n"));

    // Inspect exact stored tribles: verify `board::mention` targets, `board::by` attribution,
    // AND exact intrinsic goal/note ID parity (proving mentions never entered the entity core)!
    let (goal_mentions, note_mentions, note2_mentions, goal_at, note_at) = f
        .storage_for_goals(goals_rel.handle())
        .with_store(|store, signer, runtime| {
            let col = f
                .storage_for_goals(goals_rel.handle())
                .open_collection_read(store, GOALS_SCOPE, signer.verifying_key(), runtime)?;
            let snap = store.snapshot()?;
            let (facts, _) = read_fact_collection(col, &snap)?;
            let gm: BTreeSet<Id> = find!(
                m: Id,
                pattern!(&facts, [{ goal_id @ compass::board::mention: ?m }])
            )
            .collect();
            let nm: BTreeSet<Id> = find!(
                m: Id,
                pattern!(&facts, [{ note_id @ compass::board::mention: ?m }])
            )
            .collect();
            let n2m: BTreeSet<Id> = find!(
                m: Id,
                pattern!(&facts, [{ note2_id @ compass::board::mention: ?m }])
            )
            .collect();
            let g_at = find!(
                at: compass::IntervalValue,
                pattern!(&facts, [{ goal_id @ metadata::created_at: ?at }])
            )
            .next()
            .unwrap();
            let n_at = find!(
                at: compass::IntervalValue,
                pattern!(&facts, [{ note_id @ metadata::created_at: ?at }])
            )
            .next()
            .unwrap();
            Ok((gm, nm, n2m, g_at, n_at))
        })
        .unwrap();

    assert_eq!(
        goal_mentions,
        BTreeSet::from([sol_id, colony_id]),
        "goal title mentions must resolve @sol and @colony and skip email ada@example.org"
    );
    assert_eq!(
        note_mentions,
        BTreeSet::from([ada_id]),
        "note mentions must resolve @Ada. and skip retired @ghost and unknown @nobody"
    );
    assert_eq!(
        note2_mentions,
        BTreeSet::from([ada_id, colony_id]),
        "goals_note mentions must resolve @colony and alias @lovelace"
    );

    let (_, expected_goal_id) = goals::goal_fragment(title, vec![], None, goal_at).unwrap();
    assert_eq!(
        goal_id, expected_goal_id,
        "mentions are post-core annotations and must preserve exact intrinsic goal ID"
    );
    let (_, expected_note_id) = goals::note_fragment(
        goal_id,
        init_note,
        vec![],
        vec![],
        vec![],
        Some(ada_id),
        note_at,
    )
    .unwrap();
    assert_eq!(
        note_id, expected_note_id,
        "resolved persona alias must produce exact intrinsic note ID with ada_id"
    );

    // Byte-for-byte read parity with built-in Rust `Goals::show` (confirming `by` attribution lines match!).
    let rust_goals = Goals::with_storage(f.storage_for_goals(goals_rel.handle()));
    let (lean_show, _) = call_mcp_text(
        &mut server,
        "goals_show",
        json!({ "workspace": ws_auth_hex, "id": &goal_hex[..8] }),
    );
    let rust_show = rust_goals.show(&goal_hex[..8]).unwrap();
    assert_eq!(lean_show, rust_show.text);
    assert!(
        lean_show.contains(&format!("by {ada_id:x}"))
            && lean_show.contains(&format!("by {sol_id:x}")),
        "expected resolved ada + sol attribution in goals_show:\n{lean_show}"
    );
}
