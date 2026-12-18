//! End-to-end verification of ABI v2 (`HostBytes`) zero-JSON Lean faculties
//! wired into `loaded_faculty.rs` / `LeanToolHandler` / `WorkspaceDispatch`
//! (`b246c8b1`).
//!
//! Proves:
//! 1. Zero `Lean.Data.Json` anywhere in `Atreides.lean`, `AtreidesHost.lean`,
//!    or `GoalsV2.lean`.
//! 2. Real `WorkspaceDispatch` + `LeanWorkspaceFacultyRuntime` executes
//!    `HostBytes` exports (`goals_add`, `goals_move`, `goals_note`,
//!    `goals_list`, `goals_show`) with zero JSON entering Lean and exact
//!    parity against built-in Rust `faculties::goals::Goals`.
//! 3. Lagging `LwwQuery` visibility parity (Astra `46f74600`) through the real
//!    `LeanToolHandler`: an unmaintained status commit does NOT surface until
//!    `ensure_downstream` updates the attached `LwwQuery` register.
//! 4. Lazy fact-projected `OP_GET_BLOB` refuses unreferenced handles from
//!    another collection (Astra `01b23871` / `4aa8f3eb`).
//! 5. Read-only selection pins refuse writes before committing bytes, and an
//!    error after `OP_STAGE_INTRINSIC` rolls back cleanly with zero bytes
//!    committed.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::anyhow;
use erlkonig_core::config::NodeBinding;
use erlkonig_core::init;
use erlkonig_core::lean_faculty::{
    LeanBuildSpec, LeanExportSpec, LeanModuleSource, LeanToolchain, build_input_resource,
    compile_verified_sources,
};
use erlkonig_core::loaded_faculty::{
    FACULTY_SCOPE_ID, FACULTY_SELECTION_SCOPE_ID, LeanWorkspaceFacultyRuntime,
    LoadedFacultyRuntime, publish_tool_revision_with_writes, select_workspace_tool_pinned,
    select_workspace_tool_pinned_with_writes,
};
use erlkonig_core::node_store::NodeStore;
use erlkonig_core::paths::Layout;
use erlkonig_core::workspace::Workspace;
use erlkonig_core::workspace_dispatch::WorkspaceDispatch;
use faculties::goals::{self, Goals};
use faculties::mcp::{self, Bytes};
use faculties::schemas::compass::{self, DEFAULT_SCOPE_ID as GOALS_SCOPE};
use faculties::storage::Storage;
use serde_json::{Value, json};
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::metadata;
use triblespace::core::repo::{BlobStorePut, StorageFlush};
use triblespace::prelude::*;

const ATREIDES_SRC: &str = include_str!("../lean/Atreides.lean");
const ATREIDES_HOST_SRC: &str = include_str!("../lean/AtreidesHost.lean");
const GOALS_V2_SRC: &str = include_str!("../lean/GoalsV2.lean");

const LIST_SCHEMA: &str = r#"{"type":"object","properties":{"all":{"type":"boolean","default":false},"statuses":{"type":"array","items":{"type":"string"},"default":[]},"tags":{"type":"array","items":{"type":"string"},"default":[]}},"additionalProperties":false}"#;
const SHOW_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string"}},"required":["id"],"additionalProperties":false}"#;
const ADD_SCHEMA: &str = r#"{"type":"object","properties":{"title":{"type":"string"},"status":{"type":"string","default":"todo"},"tags":{"type":"array","items":{"type":"string"},"default":[]},"note":{"type":"string"}},"required":["title"],"additionalProperties":false}"#;
const MOVE_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string"},"status":{"type":"string"}},"required":["id","status"],"additionalProperties":false}"#;
const NOTE_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string"},"note":{"type":"string"},"tags":{"type":"array","items":{"type":"string"},"default":[]}},"required":["id","note"],"additionalProperties":false}"#;
const BLOB_PROBE_SCHEMA: &str = r#"{"type":"object","properties":{"handle":{"type":"string"}},"required":["handle"],"additionalProperties":false}"#;
const EMPTY_SCHEMA: &str = r#"{"type":"object","properties":{},"additionalProperties":false}"#;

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

fn call_mcp_raw(
    server: &mut mcp::Server<'_>,
    workspace: &str,
    name: &str,
    args: Value,
) -> Result<String, String> {
    let mut map = args.as_object().cloned().unwrap_or_default();
    map.insert("workspace".into(), json!(workspace));
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": Value::Object(map),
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
    let text = result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if result["isError"].as_bool() == Some(true) {
        return Err(text);
    }
    Ok(text)
}

#[test]
fn zero_json_host_bytes_goals_faculty_end_to_end_with_lww_lag_and_security_gates()
-> anyhow::Result<()> {
    // 1. Mechanical zero-JSON check across every Lean module in the stack.
    for (name, src) in [
        ("Atreides.lean", ATREIDES_SRC),
        ("AtreidesHost.lean", ATREIDES_HOST_SRC),
        ("GoalsV2.lean", GOALS_V2_SRC),
    ] {
        assert!(
            !src.lines()
                .any(|line| line.trim_start().starts_with("import ") && line.contains("Json")),
            "{name} must not import Lean.Data.Json"
        );
    }

    let dir = tempfile::tempdir()?;
    let layout = Layout::new(dir.path().join("data"));
    std::fs::create_dir_all(&layout.dir)?;
    let signer = init::prepare(&layout.bootstrap()).map_err(|e| anyhow!("{e}"))?;
    let binding = NodeBinding {
        pile: layout.default_pile(),
        key: layout.default_key(),
        signer: signer.verifying_key().to_bytes(),
    };
    let storage = Storage::shared_with_daemon(
        layout.default_pile(),
        Some(layout.default_key()),
        Some(signer.verifying_key()),
    );

    let (faculty_col, sel_col, goals_col, other_blob_handle): (
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        [u8; 32],
    ) = storage.with_store(|store, signer, runtime| {
        let fac = store
            .collection("faculty-v2", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let sel = store
            .collection("faculty-v2-sel", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let goals = store
            .collection("goals-v2", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        store.commit(goals, signer, goals::kind_catalog_fragment())?;
        let status = store.attach(
            goals,
            triblespace::core::collection::lww_register::register_coordinates(
                compass::board::status_of.id(),
                metadata::created_at.id(),
            ),
        )?;
        runtime.block_on(faculties::storage::seed_attached(store, status, signer))?;
        let other = store
            .put::<blobencodings::UTF8String, _>("secret-other-collection-blob".to_owned())
            .map_err(|e| anyhow!("{e:?}"))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok((fac, sel, goals, other.raw))
    })?;

    // Compile the zero-JSON 3-module Lean 4 HostBytes artifact.
    let tc = LeanToolchain::discover()?;
    let build_dir = dir.path().join("lean-build-v2");
    std::fs::create_dir_all(&build_dir)?;

    let m_atreides = IntoBlob::<blobencodings::UTF8String>::to_blob(ATREIDES_SRC.to_owned())
        .get_handle()
        .into();
    let m_host = IntoBlob::<blobencodings::UTF8String>::to_blob(ATREIDES_HOST_SRC.to_owned())
        .get_handle()
        .into();
    let m_goals = IntoBlob::<blobencodings::UTF8String>::to_blob(GOALS_V2_SRC.to_owned())
        .get_handle()
        .into();

    let spec = LeanBuildSpec {
        entry_module: "GoalsV2",
        modules: vec![
            LeanModuleSource {
                module_name: "Atreides",
                blob_handle: m_atreides,
            },
            LeanModuleSource {
                module_name: "AtreidesHost",
                blob_handle: m_host,
            },
            LeanModuleSource {
                module_name: "GoalsV2",
                blob_handle: m_goals,
            },
        ],
        exports: vec![
            LeanExportSpec::host_bytes("erlkonig_goals_v2_list"),
            LeanExportSpec::host_bytes("erlkonig_goals_v2_show"),
            LeanExportSpec::host_bytes("erlkonig_goals_v2_add"),
            LeanExportSpec::host_bytes("erlkonig_goals_v2_move"),
            LeanExportSpec::host_bytes("erlkonig_goals_v2_note"),
            LeanExportSpec::host_bytes("erlkonig_goals_v2_blob_probe"),
            LeanExportSpec::host_bytes("erlkonig_goals_v2_rollback_probe"),
        ],
    };
    let build_inputs = build_input_resource(&tc.version, &tc.target_triple, &spec)?;
    let compiled = compile_verified_sources(
        &tc,
        build_inputs,
        &spec,
        &[
            ("Atreides", ATREIDES_SRC.to_owned()),
            ("AtreidesHost", ATREIDES_HOST_SRC.to_owned()),
            ("GoalsV2", GOALS_V2_SRC.to_owned()),
        ],
        &build_dir,
    )?;
    std::fs::remove_dir_all(&build_dir)?;

    let build_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    let tool_defs: Vec<(&str, &str, &str, &str, Vec<Id>)> = vec![
        (
            "goals_list",
            "Zero-JSON Lean Goals list",
            LIST_SCHEMA,
            "erlkonig_goals_v2_list",
            vec![],
        ),
        (
            "goals_show",
            "Zero-JSON Lean Goals show",
            SHOW_SCHEMA,
            "erlkonig_goals_v2_show",
            vec![],
        ),
        (
            "goals_add",
            "Zero-JSON Lean Goals add",
            ADD_SCHEMA,
            "erlkonig_goals_v2_add",
            vec![GOALS_SCOPE],
        ),
        (
            "goals_move",
            "Zero-JSON Lean Goals move",
            MOVE_SCHEMA,
            "erlkonig_goals_v2_move",
            vec![GOALS_SCOPE],
        ),
        (
            "goals_note",
            "Zero-JSON Lean Goals note",
            NOTE_SCHEMA,
            "erlkonig_goals_v2_note",
            vec![GOALS_SCOPE],
        ),
        (
            "goals_blob_probe",
            "Unreferenced blob probe",
            BLOB_PROBE_SCHEMA,
            "erlkonig_goals_v2_blob_probe",
            vec![],
        ),
        (
            "goals_rollback_probe",
            "Rollback probe",
            EMPTY_SCHEMA,
            "erlkonig_goals_v2_rollback_probe",
            vec![GOALS_SCOPE],
        ),
    ];

    let mut add_rev_id = None;
    let mut add_sel_head = None;
    for (name, desc, schema, sym, writes) in &tool_defs {
        let rev = publish_tool_revision_with_writes(
            &storage,
            faculty_col,
            name,
            desc,
            schema,
            &[GOALS_SCOPE],
            writes,
            sym,
            Some(GOALS_V2_SRC.as_bytes()),
            Some(&compiled.bytes),
            Some(&build_hex),
            Some(&art_hex),
            &[],
        )?;
        if *name == "goals_add" {
            // Start `goals_add` pinned READ-ONLY to verify write refusal first!
            let sel = select_workspace_tool_pinned(
                &storage,
                sel_col,
                name,
                rev,
                &build_hex,
                &art_hex,
                &[],
            )?;
            add_rev_id = Some(rev);
            add_sel_head = Some(sel);
        } else if writes.is_empty() {
            select_workspace_tool_pinned(&storage, sel_col, name, rev, &build_hex, &art_hex, &[])?;
        } else {
            select_workspace_tool_pinned_with_writes(
                &storage,
                sel_col,
                name,
                rev,
                &build_hex,
                &art_hex,
                writes,
                &[],
            )?;
        }
    }

    // Create workspace with faculty + faculty-selection + goals routes.
    let mut ws = Workspace::new("lean-v2");
    ws.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws.routes.insert(GOALS_SCOPE, goals_col.handle());
    let mut node_store = NodeStore::open(&layout.default_pile(), signer.clone())?;
    let view = node_store.config()?;
    let ws_id = node_store.put_workspace(&view, &ws)?;
    node_store.close()?;
    let ws_hex = format!("{ws_id:X}");

    let runtime: Arc<dyn LoadedFacultyRuntime> =
        Arc::new(LeanWorkspaceFacultyRuntime::with_host_trusted_collections(
            [faculty_col.handle(), sel_col.handle()],
        ));
    let excluded = [
        "goals_list",
        "goals_show",
        "goals_add",
        "goals_move",
        "goals_note",
        "goals_tag",
        "goals_priorities",
        "goals_prioritize",
        "goals_deprioritize",
        "goals_resolve",
    ];
    let pile_for_cfg = layout.default_pile();
    let signer_for_cfg = signer.clone();
    let dispatch = WorkspaceDispatch::with_shared_storage(binding, storage.clone(), move || {
        let mut node = NodeStore::open(&pile_for_cfg, signer_for_cfg.clone())?;
        let view = node.config()?;
        node.close()?;
        Ok(view)
    })?
    .with_excluded_builtin_tools(excluded)
    .with_loaded_faculty_runtime(runtime);

    let mut server = open_session(&dispatch);

    // 2. Read-only selection pin MUST refuse `goals_add` before writing anything.
    let ro_err = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_add",
        json!({ "title": "blocked write", "status": "todo" }),
    )
    .expect_err("read-only selection pin must refuse OP_STAGE_INTRINSIC");
    assert!(
        ro_err.contains("undeclared write_role"),
        "unexpected read-only error: {ro_err}"
    );

    // Upgrade `goals_add` pin to authorize GOALS_SCOPE writes.
    select_workspace_tool_pinned_with_writes(
        &storage,
        sel_col,
        "goals_add",
        add_rev_id.unwrap(),
        &build_hex,
        &art_hex,
        &[GOALS_SCOPE],
        &[add_sel_head.unwrap()],
    )?;

    // 3. Add a goal, move it to `doing`, add a note — ALL through zero-JSON HostBytes Lean!
    let add_out = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_add",
        json!({
            "title": "Zero-JSON Goals on ABI v2",
            "status": "todo",
            "tags": ["lean", "abi-v2"],
            "note": "Initial note from Lean ABI v2"
        }),
    )
    .map_err(|e| anyhow!("goals_add failed: {e}"))?;
    assert!(add_out.contains("Added goal "), "add_out={add_out}");
    let goal_id_hex = add_out
        .split_whitespace()
        .nth(2)
        .expect("goal id token")
        .to_owned();
    assert_eq!(goal_id_hex.len(), 32);

    let move_out = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_move",
        json!({ "id": &goal_id_hex[..8], "status": "doing" }),
    )
    .map_err(|e| anyhow!("goals_move failed: {e}"))?;
    assert!(move_out.contains("to doing"), "move_out={move_out}");

    let note_out = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_note",
        json!({ "id": &goal_id_hex[..8], "note": "Second note via OP_STAGE_INTRINSIC" }),
    )
    .map_err(|e| anyhow!("goals_note failed: {e}"))?;
    assert!(note_out.contains("Added note "), "note_out={note_out}");
    let note_id_hex = note_out
        .split_whitespace()
        .nth(2)
        .expect("note id token")
        .to_owned();

    // Verify Lean `goals_list` and `goals_show` match built-in Rust `Goals::reading`!
    let list_out = call_mcp_raw(&mut server, &ws_hex, "goals_list", json!({}))
        .map_err(|e| anyhow!("goals_list failed: {e}"))?;
    assert!(
        list_out.contains(&format!(
            "[{goal_id_hex}] (doing) Zero-JSON Goals on ABI v2 #abi-v2 #lean (2 notes)"
        )),
        "unexpected list_out:\n{list_out}"
    );
    let show_out = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_show",
        json!({ "id": &goal_id_hex[..8] }),
    )
    .map_err(|e| anyhow!("goals_show failed: {e}"))?;
    assert!(show_out.contains("Status: doing"), "show_out={show_out}");
    assert!(show_out.contains(&note_id_hex), "show_out={show_out}");

    let mut goals_routes = BTreeMap::new();
    goals_routes.insert(GOALS_SCOPE, goals_col.handle());
    let rust_goals = Goals::with_storage(storage.clone().with_collections(goals_routes));
    let rust_reading = rust_goals.reading(&goal_id_hex)?;
    assert_eq!(rust_reading.titles, vec!["Zero-JSON Goals on ABI v2"]);
    assert_eq!(
        rust_reading.status.as_ref().map(|(_, s)| s.as_str()),
        Some("doing")
    );
    assert_eq!(rust_reading.notes.len(), 2);
    assert!(
        rust_reading.notes.iter().any(|n| {
            format!("{:x}", n.id) == note_id_hex && n.text == "Second note via OP_STAGE_INTRINSIC"
        }),
        "Rust Goals::reading missed Lean ABI v2 note {note_id_hex}"
    );

    // 4. Lagging `LwwQuery` visibility test (Astra 46f74600):
    //    Commit a `done` status event WITHOUT running `ensure_downstream`.
    let goal_id = Id::from_hex(&goal_id_hex).expect("valid goal id");
    let later = faculties::clock::point_now()?;
    let done_frag = goals::status_fragment(goal_id, "done", None, later)?;
    storage.with_store(|store, _s, _rt| {
        store
            .commit(goals_col, &signer, done_frag)
            .map_err(|e| anyhow!("{e:?}"))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok(())
    })?;

    // Before upkeep: maintained LwwQuery still holds `doing`, NOT `done`!
    let list_lagging = call_mcp_raw(&mut server, &ws_hex, "goals_list", json!({ "all": true }))
        .map_err(|e| anyhow!("goals_list lagging failed: {e}"))?;
    assert!(
        list_lagging.contains("(doing)"),
        "lagging LwwQuery should still show (doing) before upkeep, got:\n{list_lagging}"
    );
    assert!(
        !list_lagging.contains("(done)"),
        "lagging LwwQuery must not admit unmaintained (done), got:\n{list_lagging}"
    );

    // After upkeep: LwwQuery advances to `done` and Lean immediately sees `(done)`!
    storage.with_store(|store, signer, runtime| {
        runtime.block_on(faculties::storage::ensure_downstream(
            store, goals_col, signer,
        ))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok(())
    })?;
    let list_refreshed = call_mcp_raw(&mut server, &ws_hex, "goals_list", json!({ "all": true }))
        .map_err(|e| anyhow!("goals_list refreshed failed: {e}"))?;
    assert!(
        list_refreshed.contains("(done)"),
        "after upkeep Lean must see (done), got:\n{list_refreshed}"
    );

    // 5. Unreferenced blob probe MUST be refused (Astra 01b23871 / 4aa8f3eb).
    let probe_err = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_blob_probe",
        json!({ "handle": hex::encode(other_blob_handle) }),
    )
    .expect_err("unreferenced blob handle must be refused");
    assert!(
        probe_err.contains("was not projected"),
        "unexpected blob probe error: {probe_err}"
    );

    // 6. Rollback probe: stage a goal then fail -> zero new goals committed!
    let rb_err = call_mcp_raw(&mut server, &ws_hex, "goals_rollback_probe", json!({}))
        .expect_err("rollback probe must fail");
    assert!(
        rb_err.contains("intentional failure after staging"),
        "unexpected rollback error: {rb_err}"
    );
    let list_after_rb = call_mcp_raw(&mut server, &ws_hex, "goals_list", json!({ "all": true }))
        .map_err(|e| anyhow!("goals_list after rollback failed: {e}"))?;
    assert!(
        !list_after_rb.contains("should never be committed"),
        "failed tool must not commit staged writes:\n{list_after_rb}"
    );

    Ok(())
}
