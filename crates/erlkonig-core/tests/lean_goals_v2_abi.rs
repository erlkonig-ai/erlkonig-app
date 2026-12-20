//! End-to-end verification of the FULL 10/10 zero-JSON `GoalsV2.lean` faculty
//! running on ABI v2 (`HostBytes`) through `loaded_faculty.rs` /
//! `FacultyToolHandler` / `WorkspaceDispatch` (`b246c8b1`).
//!
//! Proves:
//! 1. Zero `Lean.Data.Json` imports anywhere in `Atreides.lean`, `Blake3.lean`,
//!    `TribleId.lean`, `AtreidesHost.lean`, or `GoalsV2.lean`.
//! 2. ALL 10/10 Goals MCP tools (`goals_list`, `goals_resolve`,
//!    `goals_priorities`, `goals_show`, `goals_add`, `goals_move`, `goals_tag`,
//!    `goals_note`, `goals_prioritize`, `goals_deprioritize`) run from one
//!    proved zero-JSON Lean 4 `.dylib`/`.so` with all 10 built-in Rust Goals
//!    tools excluded, matching built-in Rust `Goals::{list, priorities, show,
//!    resolve}` BYTE FOR BYTE!
//! 3. Optional `Relations` persona alias + active/retired `@mention` resolution
//!    (emitting `board::mention` via `OP_STAGE_ROOTED` without perturbing
//!    intrinsic IDs) and unapproved optional-role isolation.
//! 4. Lagging `LwwQuery` visibility parity (Astra `46f74600`) through the real
//!    `FacultyToolHandler`: an unmaintained status commit stays hidden until
//!    `ensure_downstream` updates the attached `LwwQuery` register.
//! 5. Lazy fact-projected `OP_GET_BLOB` refuses unreferenced handles from
//!    another collection (`01b23871`/`4aa8f3eb`), while allowing an
//!    invocation's own staged `PUT -> GET` (`7d223151`).
//! 6. Read-only selection pins refuse writes before committing bytes, and an
//!    error after `OP_STAGE_INTRINSIC` rolls back cleanly with zero bytes
//!    committed.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::anyhow;
use erlkonig_core::HOST_TARGET;
use erlkonig_core::config::NodeBinding;
use erlkonig_core::faculty_artifact::FacultyExportSpec;
use erlkonig_core::init;
use erlkonig_core::lean_faculty::{
    LeanBuildSpec, LeanModuleSource, LeanToolchain, build_input_resource, compile_verified_sources,
};
use erlkonig_core::loaded_faculty::{
    ArtifactPublish, FACULTY_SCOPE_ID, FACULTY_SELECTION_SCOPE_ID, LoadedFacultyRuntime,
    WorkspaceFacultyRuntime, publish_tool_revision_with_roles, select_workspace_tool_pinned,
    select_workspace_tool_pinned_with_roles,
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
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::metadata;
use triblespace::core::repo::{BlobStorePut, StorageFlush};
use triblespace::prelude::*;

const ATREIDES_SRC: &str = include_str!("../lean/Atreides.lean");
const BLAKE3_SRC: &str = include_str!("../lean/Blake3.lean");
const TRIBLE_ID_SRC: &str = include_str!("../lean/TribleId.lean");
const ATREIDES_HOST_SRC: &str = include_str!("../lean/AtreidesHost.lean");
const GOALS_V2_SRC: &str = include_str!("../lean/GoalsV2.lean");

const LIST_SCHEMA: &str = r#"{"type":"object","properties":{"all":{"type":"boolean","default":false},"tags":{"type":"array","items":{"type":"string"},"default":[]},"statuses":{"type":"array","items":{"type":"string"},"default":[]}},"additionalProperties":false}"#;
const PRIORITIES_SCHEMA: &str = LIST_SCHEMA;
const RESOLVE_SCHEMA: &str = r#"{"type":"object","properties":{"prefix":{"type":"string"}},"required":["prefix"],"additionalProperties":false}"#;
const SHOW_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string"}},"required":["id"],"additionalProperties":false}"#;
const ADD_SCHEMA: &str = r#"{"type":"object","properties":{"title":{"type":"string"},"status":{"type":"string","default":"todo"},"parent":{"type":"string"},"tags":{"type":"array","items":{"type":"string"},"default":[]},"note":{"type":"string"},"persona":{"type":"string"}},"required":["title"],"additionalProperties":false}"#;
const MOVE_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string"},"status":{"type":"string"},"persona":{"type":"string"}},"required":["id","status"],"additionalProperties":false}"#;
const TAG_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string"},"tags":{"type":"array","items":{"type":"string"},"minItems":1}},"required":["id","tags"],"additionalProperties":false}"#;
const NOTE_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string"},"note":{"type":"string"},"tags":{"type":"array","items":{"type":"string"},"default":[]},"references":{"type":"array","items":{"type":"string"},"default":[]},"supersedes":{"type":"array","items":{"type":"string"},"default":[]},"persona":{"type":"string"}},"required":["id","note"],"additionalProperties":false}"#;
const PRIORITY_SCHEMA: &str = r#"{"type":"object","properties":{"higher":{"type":"string"},"over":{"type":"string"},"persona":{"type":"string"}},"required":["higher","over"],"additionalProperties":false}"#;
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
    // 1. Mechanical zero-JSON import check across all 5 Lean modules.
    for (name, src) in [
        ("Atreides.lean", ATREIDES_SRC),
        ("Blake3.lean", BLAKE3_SRC),
        ("TribleId.lean", TRIBLE_ID_SRC),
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

    let (faculty_col, sel_col, goals_col, goals_col_b, relations_col, other_blob_handle): (
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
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
        let goals_b = store
            .collection("goals-v2-b", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let rel = store
            .collection("relations-v2", private_policy(signer.verifying_key()))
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
        runtime.block_on(faculties::storage::ensure_downstream(store, goals, signer))?;
        store.commit(goals_b, signer, goals::kind_catalog_fragment())?;
        let status_b = store.attach(
            goals_b,
            triblespace::core::collection::lww_register::register_coordinates(
                compass::board::status_of.id(),
                metadata::created_at.id(),
            ),
        )?;
        runtime.block_on(faculties::storage::seed_attached(store, status_b, signer))?;
        runtime.block_on(faculties::storage::ensure_downstream(
            store, goals_b, signer,
        ))?;
        let other = store
            .put::<blobencodings::UTF8String, _>("secret-other-collection-blob".to_owned())
            .map_err(|e| anyhow!("{e:?}"))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok((fac, sel, goals, goals_b, rel, other.raw))
    })?;

    // Seed Relations with active person Ada (alias "sol"), retired person Ghost, and group "colony".
    let mut rel_routes = BTreeMap::new();
    rel_routes.insert(RELATIONS_SCOPE, relations_col.handle());
    let relations = Relations::with_storage(storage.clone().with_collections(rel_routes));
    let ada_person = relations
        .add(
            ProfileInput {
                label: "Ada".into(),
                aliases: vec!["sol".into()],
                ..Default::default()
            },
            None,
            &[],
        )?
        .value
        .person;
    let ghost_person = relations
        .add(
            ProfileInput {
                label: "Ghost".into(),
                ..Default::default()
            },
            None,
            &[],
        )?
        .value
        .person;
    relations.retire(&format!("{ghost_person:x}"))?;
    let colony_group = relations.group_create("colony")?.group;

    // Compile all 5 zero-JSON Lean 4 modules into ONE HostBytes artifact exporting all 10 Goals tools + 2 probes.
    let tc = LeanToolchain::discover()?;
    let build_dir = dir.path().join("lean-build-v2");
    std::fs::create_dir_all(&build_dir)?;

    let mk_mod = |name: &'static str, src: &str| LeanModuleSource {
        module_name: name,
        blob_handle: IntoBlob::<blobencodings::UTF8String>::to_blob(src.to_owned())
            .get_handle()
            .into(),
    };
    let spec = LeanBuildSpec {
        entry_module: "GoalsV2",
        modules: vec![
            mk_mod("Atreides", ATREIDES_SRC),
            mk_mod("Blake3", BLAKE3_SRC),
            mk_mod("TribleId", TRIBLE_ID_SRC),
            mk_mod("AtreidesHost", ATREIDES_HOST_SRC),
            mk_mod("GoalsV2", GOALS_V2_SRC),
        ],
        exports: vec![
            FacultyExportSpec::host_bytes("erlkonig_goals_v2_list"),
            FacultyExportSpec::host_bytes("erlkonig_goals_v2_resolve"),
            FacultyExportSpec::host_bytes("erlkonig_goals_v2_priorities"),
            FacultyExportSpec::host_bytes("erlkonig_goals_v2_show"),
            FacultyExportSpec::host_bytes("erlkonig_goals_v2_add"),
            FacultyExportSpec::host_bytes("erlkonig_goals_v2_move"),
            FacultyExportSpec::host_bytes("erlkonig_goals_v2_tag"),
            FacultyExportSpec::host_bytes("erlkonig_goals_v2_note"),
            FacultyExportSpec::host_bytes("erlkonig_goals_v2_prioritize"),
            FacultyExportSpec::host_bytes("erlkonig_goals_v2_deprioritize"),
            FacultyExportSpec::host_bytes("erlkonig_goals_v2_blob_probe"),
            FacultyExportSpec::host_bytes("erlkonig_goals_v2_rollback_probe"),
        ],
    };
    let build_inputs = build_input_resource(&tc.version, &tc.target_triple, &spec)?;
    let compiled = compile_verified_sources(
        &tc,
        build_inputs,
        &spec,
        &[
            ("Atreides", ATREIDES_SRC.to_owned()),
            ("Blake3", BLAKE3_SRC.to_owned()),
            ("TribleId", TRIBLE_ID_SRC.to_owned()),
            ("AtreidesHost", ATREIDES_HOST_SRC.to_owned()),
            ("GoalsV2", GOALS_V2_SRC.to_owned()),
        ],
        &build_dir,
    )?;
    std::fs::remove_dir_all(&build_dir)?;

    let build_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    let tool_defs: Vec<(&str, &str, &str, &str, Vec<Id>, Vec<Id>)> = vec![
        (
            "goals_list",
            "Zero-JSON Goals list",
            LIST_SCHEMA,
            "erlkonig_goals_v2_list",
            vec![],
            vec![],
        ),
        (
            "goals_resolve",
            "Zero-JSON Goals resolve",
            RESOLVE_SCHEMA,
            "erlkonig_goals_v2_resolve",
            vec![],
            vec![],
        ),
        (
            "goals_priorities",
            "Zero-JSON Goals priorities",
            PRIORITIES_SCHEMA,
            "erlkonig_goals_v2_priorities",
            vec![],
            vec![],
        ),
        (
            "goals_show",
            "Zero-JSON Goals show",
            SHOW_SCHEMA,
            "erlkonig_goals_v2_show",
            vec![],
            vec![],
        ),
        (
            "goals_add",
            "Zero-JSON Goals add",
            ADD_SCHEMA,
            "erlkonig_goals_v2_add",
            vec![RELATIONS_SCOPE],
            vec![GOALS_SCOPE],
        ),
        (
            "goals_move",
            "Zero-JSON Goals move",
            MOVE_SCHEMA,
            "erlkonig_goals_v2_move",
            vec![RELATIONS_SCOPE],
            vec![GOALS_SCOPE],
        ),
        (
            "goals_tag",
            "Zero-JSON Goals tag",
            TAG_SCHEMA,
            "erlkonig_goals_v2_tag",
            vec![],
            vec![GOALS_SCOPE],
        ),
        (
            "goals_note",
            "Zero-JSON Goals note",
            NOTE_SCHEMA,
            "erlkonig_goals_v2_note",
            vec![RELATIONS_SCOPE],
            vec![GOALS_SCOPE],
        ),
        (
            "goals_prioritize",
            "Zero-JSON Goals prioritize",
            PRIORITY_SCHEMA,
            "erlkonig_goals_v2_prioritize",
            vec![RELATIONS_SCOPE],
            vec![GOALS_SCOPE],
        ),
        (
            "goals_deprioritize",
            "Zero-JSON Goals deprioritize",
            PRIORITY_SCHEMA,
            "erlkonig_goals_v2_deprioritize",
            vec![RELATIONS_SCOPE],
            vec![GOALS_SCOPE],
        ),
        (
            "goals_blob_probe",
            "Unreferenced blob probe",
            BLOB_PROBE_SCHEMA,
            "erlkonig_goals_v2_blob_probe",
            vec![],
            vec![],
        ),
        (
            "goals_rollback_probe",
            "Rollback + staged PUT->GET probe",
            EMPTY_SCHEMA,
            "erlkonig_goals_v2_rollback_probe",
            vec![],
            vec![GOALS_SCOPE],
        ),
    ];

    let mut add_rev_id = None;
    let mut add_sel_head = None;
    for (name, desc, schema, sym, opt_roles, writes) in &tool_defs {
        let rev = publish_tool_revision_with_roles(
            &storage,
            faculty_col,
            name,
            desc,
            schema,
            &[GOALS_SCOPE],
            opt_roles,
            writes,
            sym,
            Some(GOALS_V2_SRC.as_bytes()),
            Some(&ArtifactPublish {
                bytes: &compiled.bytes,
                build_input_digest: &build_hex,
                artifact_digest: &art_hex,
                target: HOST_TARGET,
                toolchain: None,
            }),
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
        } else {
            select_workspace_tool_pinned_with_roles(
                &storage,
                sel_col,
                name,
                rev,
                &build_hex,
                &art_hex,
                opt_roles,
                writes,
                &[],
            )?;
        }
    }

    let mut ws = Workspace::new("lean-v2");
    ws.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws.routes.insert(GOALS_SCOPE, goals_col.handle());
    ws.routes.insert(RELATIONS_SCOPE, relations_col.handle());
    let mut ws_b = Workspace::new("lean-v2-b");
    ws_b.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_b.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws_b.routes.insert(GOALS_SCOPE, goals_col_b.handle());
    let mut node_store = NodeStore::open(&layout.default_pile(), signer.clone())?;
    let view = node_store.config()?;
    let ws_id = node_store.put_workspace(&view, &ws)?;
    let view2 = node_store.config()?;
    let ws_b_id = node_store.put_workspace(&view2, &ws_b)?;
    node_store.close()?;
    let ws_hex = format!("{ws_id:X}");
    let ws_b_hex = format!("{ws_b_id:X}");

    let runtime: Arc<dyn LoadedFacultyRuntime> =
        Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
            faculty_col.handle(),
            sel_col.handle(),
        ]));
    let excluded = [
        "goals_list",
        "goals_show",
        "goals_add",
        "goals_move",
        "goals_tag",
        "goals_note",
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

    // Upgrade `goals_add` pin to authorize GOALS_SCOPE writes + RELATIONS_SCOPE optional read.
    select_workspace_tool_pinned_with_roles(
        &storage,
        sel_col,
        "goals_add",
        add_rev_id.unwrap(),
        &build_hex,
        &art_hex,
        &[RELATIONS_SCOPE],
        &[GOALS_SCOPE],
        &[add_sel_head.unwrap()],
    )?;

    // 3. Exercise ALL 10/10 zero-JSON Goals tools + Relations alias & @mentions!
    let add1 = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_add",
        json!({
            "title": "Ship zero-JSON Goals @sol @colony @ghost",
            "status": "todo",
            "tags": ["lean", "abi-v2"],
            "note": "Initial note referencing [spec](wiki:deadbeef) for @sol",
            "persona": "sol"
        }),
    )
    .map_err(|e| anyhow!("goals_add 1 failed: {e}"))?;
    let lines1: Vec<&str> = add1.lines().collect();
    let g1_hex = lines1[0].strip_prefix("Added goal ").unwrap().to_owned();
    let n1_hex = lines1[1]
        .strip_prefix("Added note ")
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();

    let add2 = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_add",
        json!({
            "title": "Retire JSON v1 bridge",
            "status": "todo",
            "parent": &g1_hex[..8],
            "persona": "Ada"
        }),
    )
    .map_err(|e| anyhow!("goals_add 2 failed: {e}"))?;
    let g2_hex = add2.trim().strip_prefix("Added goal ").unwrap().to_owned();

    let add3 = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_add",
        json!({
            "title": "Independent parallel goal",
            "status": "doing",
            "tags": ["lean"]
        }),
    )
    .map_err(|e| anyhow!("goals_add 3 failed: {e}"))?;
    let g3_hex = add3.trim().strip_prefix("Added goal ").unwrap().to_owned();

    // `goals_resolve`
    let resolved = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_resolve",
        json!({ "prefix": &g1_hex[..8] }),
    )
    .map_err(|e| anyhow!("goals_resolve failed: {e}"))?;
    assert_eq!(resolved, format!("{g1_hex}\n"));

    // `goals_move`
    let moved = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_move",
        json!({ "id": &g1_hex[..8], "status": "doing", "persona": "sol" }),
    )
    .map_err(|e| anyhow!("goals_move failed: {e}"))?;
    assert_eq!(moved, format!("Moved goal {g1_hex} to doing\n"));

    // `goals_tag` (mix of new + existing)
    let tagged = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_tag",
        json!({ "id": &g1_hex[..8], "tags": ["lean", "zero-json"] }),
    )
    .map_err(|e| anyhow!("goals_tag failed: {e}"))?;
    assert_eq!(
        tagged,
        format!("Tagged goal {g1_hex}: zero-json\nGoal {g1_hex} already has: lean\n")
    );

    // `goals_note` (with tags, references, supersedes, inline ref, @mention, persona)
    let noted = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_note",
        json!({
            "id": &g1_hex[..8],
            "note": "Follow-up for @colony citing [commit](git:cafe1234)",
            "tags": ["verified"],
            "references": ["files:1234abcd"],
            "supersedes": [&n1_hex],
            "persona": "sol"
        }),
    )
    .map_err(|e| anyhow!("goals_note failed: {e}"))?;
    let n2_hex = noted
        .trim()
        .strip_prefix("Added note ")
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();

    // Verify `board::mention` facts on g1 (Ada + colony, NOT retired ghost!) and n2 (colony).
    let facts_now = storage.with_store(|store, _s, _rt| {
        let snap = store.snapshot()?;
        let (facts, _) = read_fact_collection(goals_col, &snap)?;
        Ok(facts)
    })?;
    let g1_id = Id::from_hex(&g1_hex).unwrap();
    let n2_id = Id::from_hex(&n2_hex).unwrap();
    let g1_mentions: Vec<Id> = find!(
        (m: Id),
        pattern!(&facts_now, [{ &g1_id @ compass::board::mention: ?m }])
    )
    .map(|(m,)| m)
    .collect();
    assert!(
        g1_mentions.contains(&ada_person),
        "g1 should mention active Ada"
    );
    assert!(
        g1_mentions.contains(&colony_group),
        "g1 should mention active group colony"
    );
    assert!(
        !g1_mentions.contains(&ghost_person),
        "g1 must not mention retired Ghost"
    );
    let n2_mentions: Vec<Id> = find!(
        (m: Id),
        pattern!(&facts_now, [{ &n2_id @ compass::board::mention: ?m }])
    )
    .map(|(m,)| m)
    .collect();
    assert_eq!(n2_mentions, vec![colony_group]);

    // Unknown-field rejection via OP_ARG_KEYS.
    let unknown_err = call_mcp_raw(&mut server, &ws_hex, "goals_list", json!({ "bogus": true }))
        .expect_err("unknown field must be refused");
    assert!(
        unknown_err.contains("unknown") || unknown_err.contains("bogus"),
        "unexpected unknown-field error: {unknown_err}"
    );

    // Retired persona MUST be rejected!
    let retired_err = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_move",
        json!({ "id": &g1_hex[..8], "status": "doing", "persona": "Ghost" }),
    )
    .expect_err("retired persona must be refused");
    assert!(
        retired_err.contains("is retired"),
        "unexpected retired persona error: {retired_err}"
    );

    // `goals_prioritize` + self/parent/cycle refusal + `goals_priorities` + `goals_deprioritize`
    let self_err = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_prioritize",
        json!({ "higher": &g1_hex[..8], "over": &g1_hex[..8] }),
    )
    .expect_err("self-priority must fail");
    assert!(self_err.contains("cannot prioritize a goal over itself"));

    let child_err = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_prioritize",
        json!({ "higher": &g1_hex[..8], "over": &g2_hex[..8] }),
    )
    .expect_err("parent over child must fail");
    assert!(child_err.contains("children are implicitly prioritized over their parents"));

    let pri_out = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_prioritize",
        json!({ "higher": &g1_hex[..8], "over": &g3_hex[..8], "persona": "sol" }),
    )
    .map_err(|e| anyhow!("goals_prioritize failed: {e}"))?;
    assert_eq!(
        pri_out,
        "Ship zero-JSON Goals @sol @colony @ghost > Independent parallel goal\n"
    );

    // Priority cycle refusal: g2 is child of g1 (implicit g2 > g1) and g1 > g3
    // is active, so g3 > g2 closes a 3-cycle g3 > g2 > g1 > g3 where neither
    // g3 nor g2 is an ancestor of the other.
    let cycle_err = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_prioritize",
        json!({ "higher": &g3_hex[..8], "over": &g2_hex[..8] }),
    )
    .expect_err("priority 3-cycle must fail");
    assert!(
        cycle_err.contains("would create a priority cycle"),
        "unexpected cycle error: {cycle_err}"
    );

    // 4. BYTE-FOR-BYTE parity against built-in Rust `Goals::{list, priorities, show, resolve}`!
    let mut goals_routes = BTreeMap::new();
    goals_routes.insert(GOALS_SCOPE, goals_col.handle());
    let rust_goals = Goals::with_storage(storage.clone().with_collections(goals_routes));

    let lean_list = call_mcp_raw(&mut server, &ws_hex, "goals_list", json!({}))
        .map_err(|e| anyhow!("goals_list failed: {e}"))?;
    let rust_list = rust_goals.list(ListOptions::default())?;
    assert_eq!(
        lean_list, rust_list,
        "goals_list byte-for-byte parity mismatch"
    );

    let lean_pri = call_mcp_raw(&mut server, &ws_hex, "goals_priorities", json!({}))
        .map_err(|e| anyhow!("goals_priorities failed: {e}"))?;
    let rust_pri = rust_goals.priorities(ListOptions::default())?.text;
    assert_eq!(
        lean_pri, rust_pri,
        "goals_priorities byte-for-byte parity mismatch"
    );

    let lean_show = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_show",
        json!({ "id": &g1_hex[..8] }),
    )
    .map_err(|e| anyhow!("goals_show failed: {e}"))?;
    let rust_show = rust_goals.show(&g1_hex)?.text;
    assert_eq!(
        lean_show, rust_show,
        "goals_show byte-for-byte parity mismatch"
    );

    // `goals_deprioritize` + re-check byte-for-byte parity
    let depri = call_mcp_raw(
        &mut server,
        &ws_hex,
        "goals_deprioritize",
        json!({ "higher": &g1_hex[..8], "over": &g3_hex[..8], "persona": "sol" }),
    )
    .map_err(|e| anyhow!("goals_deprioritize failed: {e}"))?;
    assert_eq!(
        depri,
        "Removed: Ship zero-JSON Goals @sol @colony @ghost > Independent parallel goal\n"
    );
    let lean_pri2 = call_mcp_raw(&mut server, &ws_hex, "goals_priorities", json!({}))
        .map_err(|e| anyhow!("goals_priorities 2 failed: {e}"))?;
    let rust_pri2 = rust_goals.priorities(ListOptions::default())?.text;
    assert_eq!(
        lean_pri2, rust_pri2,
        "goals_priorities after deprioritize mismatch"
    );

    // 5. Lagging `LwwQuery` visibility test (Astra 46f74600):
    //    Commit a `done` status event WITHOUT running `ensure_downstream`.
    let later = faculties::clock::point_now()?;
    let done_frag = goals::status_fragment(g1_id, "done", None, later)?;
    storage.with_store(|store, _s, _rt| {
        store
            .commit(goals_col, &signer, done_frag)
            .map_err(|e| anyhow!("{e:?}"))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok(())
    })?;

    // Before upkeep: maintained LwwQuery still holds `doing` AND unread-foundation lag note is surfaced!
    let list_lagging = call_mcp_raw(&mut server, &ws_hex, "goals_list", json!({ "all": true }))
        .map_err(|e| anyhow!("goals_list lagging failed: {e}"))?;
    assert!(
        list_lagging.contains("1 foundation(s) of role"),
        "lagging read must transparently note unread foundations:\n{list_lagging}"
    );
    assert!(
        list_lagging.contains("== DOING (2) =="),
        "lagging LwwQuery should still keep g1 in DOING before upkeep:\n{list_lagging}"
    );
    assert!(
        !list_lagging.contains("== DONE"),
        "lagging LwwQuery must not admit unmaintained DONE:\n{list_lagging}"
    );

    // After upkeep: LwwQuery advances to `done` and Lean matches Rust byte for byte!
    storage.with_store(|store, signer, runtime| {
        runtime.block_on(faculties::storage::ensure_downstream(
            store, goals_col, signer,
        ))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok(())
    })?;
    let list_refreshed = call_mcp_raw(&mut server, &ws_hex, "goals_list", json!({ "all": true }))
        .map_err(|e| anyhow!("goals_list refreshed failed: {e}"))?;
    let rust_refreshed = rust_goals.list(ListOptions {
        all: true,
        ..Default::default()
    })?;
    assert!(list_refreshed.contains("== DONE (1) =="));
    assert_eq!(list_refreshed, rust_refreshed);

    // 6. Unreferenced blob probe MUST be refused (Astra 01b23871 / 4aa8f3eb).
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

    // 7. Rollback + staged PUT->GET probe (Astra 7d223151): stages a blob,
    //    reads it back via OP_GET_BLOB, stages a goal, then fails -> zero new goals committed!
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

    // 8. Workspace B isolation (separate Goals collection, no Relations mounted).
    let list_b0 = call_mcp_raw(&mut server, &ws_b_hex, "goals_list", json!({ "all": true }))
        .map_err(|e| anyhow!("ws_b goals_list failed: {e}"))?;
    assert!(
        !list_b0.contains("Ship zero-JSON Goals"),
        "Workspace B must not see Workspace A goals:\n{list_b0}"
    );
    let no_rel_err = call_mcp_raw(
        &mut server,
        &ws_b_hex,
        "goals_add",
        json!({ "title": "ws_b alias test", "persona": "sol" }),
    )
    .expect_err("non-hex persona without Relations mounted must fail");
    assert!(
        no_rel_err.contains("Relations") || no_rel_err.contains("hex"),
        "unexpected no-Relations persona error: {no_rel_err}"
    );
    let add_b = call_mcp_raw(
        &mut server,
        &ws_b_hex,
        "goals_add",
        json!({ "title": "Isolated Workspace B goal" }),
    )
    .map_err(|e| anyhow!("ws_b goals_add failed: {e}"))?;
    assert!(add_b.starts_with("Added goal "));
    let list_a_after_b = call_mcp_raw(&mut server, &ws_hex, "goals_list", json!({ "all": true }))
        .map_err(|e| anyhow!("ws_a goals_list after ws_b failed: {e}"))?;
    assert_eq!(
        list_a_after_b, list_refreshed,
        "Workspace B writes must not leak into Workspace A"
    );

    Ok(())
}
