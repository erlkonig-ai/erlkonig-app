//! End-to-end verification of ALL 14/14 pure-pile zero-JSON `KnowledgeV2.lean`
//! MCP tools (all 6/6 `KnowledgeHealth` tools + 8 pure-pile `Knowledge` tools)
//! running on ABI v2 (`HostBytes` + Lean `Atreides` WCOJ) through
//! `loaded_faculty.rs` / `FacultyToolHandler` / `WorkspaceDispatch` (`b246c8b1`).
//!
//! Proves:
//! 1. Mechanical zero-JSON import check across all 6 Lean modules (`Atreides`,
//!    `Blake3`, `TribleId`, `AtreidesHost`, `KnowledgeCore`, `KnowledgeV2`) and
//!    zero `ByteArray.emptyWithCapacity` in `KnowledgeCore`/`KnowledgeV2`.
//! 2. All 14 built-in Rust `knowledge_*` tools excluded from `WorkspaceDispatch`.
//! 3. Read-only selection pin refusal on `knowledge_tag_mint` and unknown-field
//!    rejection (`OP_ARG_KEYS`).
//! 4. Exact byte-for-byte parity against built-in Rust
//!    `faculties::knowledge::mcp::Knowledge` and
//!    `faculties::knowledge::health::mcp::KnowledgeHealth` across:
//!    - Empty workspace.
//!    - Multi-revision history with persona `by=` labels (`RELATIONS_ROLE`),
//!      `knowledge_diff` (default and explicit 1-based `from`/`to`).
//!    - Forked entry (`knowledge_show` fork banner vs `exact: true`, `[fork]`
//!      in `knowledge_list`, fork counts in `knowledge_health`/`knowledge_quality`).
//!    - Citations (`#link("wiki:...")`, `#link("knowledge:supports:...")`,
//!      archived-target breakage, unwritten forward references, `strict: true`
//!      refusal, backlink tag/type filters, hubs, risk scan, unanimous orphans).
//!    - Tag listing and idempotent content-derived `knowledge_tag_mint`.
//! 5. Workspace B isolation (separate `KNOWLEDGE_ROLE` collection).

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
use faculties::knowledge::Knowledge as KnowledgeOps;
use faculties::knowledge::health::mcp::KnowledgeHealth as BuiltinKnowledgeHealthMcp;
use faculties::knowledge::mcp::Knowledge as BuiltinKnowledgeMcp;
use faculties::mcp::{self, Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::relations::{ProfileInput, Relations};
use faculties::schemas::files::DEFAULT_SCOPE_ID as FILES_SCOPE;
use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS_SCOPE;
use faculties::schemas::wiki::DEFAULT_SCOPE_ID as KNOWLEDGE_SCOPE;
use faculties::storage::Storage;
use serde_json::{Value, json};
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::repo::StorageFlush;
use triblespace::prelude::*;

const ATREIDES_SRC: &str = include_str!("../lean/Atreides.lean");
const BLAKE3_SRC: &str = include_str!("../lean/Blake3.lean");
const TRIBLE_ID_SRC: &str = include_str!("../lean/TribleId.lean");
const ATREIDES_HOST_SRC: &str = include_str!("../lean/AtreidesHost.lean");
const KNOWLEDGE_CORE_SRC: &str = include_str!("../lean/KnowledgeCore.lean");
const KNOWLEDGE_V2_SRC: &str = include_str!("../lean/KnowledgeV2.lean");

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

fn call_builtin_faculty(faculty: &dyn Faculty, name: &str, args: Value) -> anyhow::Result<String> {
    let mut text = String::new();
    let mut notes = Vec::new();
    let mut emit = |part: Part| {
        match part {
            Part::Text { text: chunk } => text.push_str(&chunk),
            Part::Note { text: note } => notes.push(note),
            _ => {}
        }
        Ok(())
    };
    let mut out = Out::new(&mut emit);
    faculty.call(name, Bytes::from(args.to_string().into_bytes()), &mut out)?;
    let mut combined = String::new();
    for note in notes {
        combined.push_str("note: ");
        combined.push_str(&note);
        combined.push('\n');
    }
    combined.push_str(&text);
    Ok(combined)
}

#[test]
fn full_zero_json_knowledge_v2_matches_builtin_byte_for_byte() -> anyhow::Result<()> {
    // 1. Mechanical zero-JSON & Lean 4.15/4.37 portability checks across all 6 modules.
    for (name, src) in [
        ("Atreides.lean", ATREIDES_SRC),
        ("Blake3.lean", BLAKE3_SRC),
        ("TribleId.lean", TRIBLE_ID_SRC),
        ("AtreidesHost.lean", ATREIDES_HOST_SRC),
        ("KnowledgeCore.lean", KNOWLEDGE_CORE_SRC),
        ("KnowledgeV2.lean", KNOWLEDGE_V2_SRC),
    ] {
        assert!(
            !src.lines()
                .any(|line| line.trim_start().starts_with("import ") && line.contains("Json")),
            "{name} must not import Lean.Data.Json"
        );
    }
    for (name, src) in [
        ("KnowledgeCore.lean", KNOWLEDGE_CORE_SRC),
        ("KnowledgeV2.lean", KNOWLEDGE_V2_SRC),
    ] {
        assert!(
            !src.contains("ByteArray.emptyWithCapacity"),
            "{name} must stay portable across Lean 4.15 and 4.37"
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

    let (faculty_col, sel_col, know_a, rel_a, files_a, know_b, rel_b): (
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
    ) = storage.with_store(|store, signer, _rt| {
        let fac = store
            .collection("faculty-know-v2", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let sel = store
            .collection(
                "faculty-know-v2-sel",
                private_policy(signer.verifying_key()),
            )
            .map_err(|e| anyhow!("{e:?}"))?;
        let ka = store
            .collection("know-v2-a", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let ra = store
            .collection("rel-know-a", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let fa = store
            .collection("files-know-a", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let kb = store
            .collection("know-v2-b", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let rb = store
            .collection("rel-know-b", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok((fac, sel, ka, ra, fa, kb, rb))
    })?;

    let mut routes_a = BTreeMap::new();
    routes_a.insert(KNOWLEDGE_SCOPE, know_a.handle());
    routes_a.insert(RELATIONS_SCOPE, rel_a.handle());
    routes_a.insert(FILES_SCOPE, files_a.handle());
    let mut routes_b = BTreeMap::new();
    routes_b.insert(KNOWLEDGE_SCOPE, know_b.handle());
    routes_b.insert(RELATIONS_SCOPE, rel_b.handle());

    let storage_a = storage.clone().with_collections(routes_a);
    let storage_b = storage.clone().with_collections(routes_b);
    let builtin_know_a = BuiltinKnowledgeMcp::with_storage(storage_a.clone());
    let builtin_health_a = BuiltinKnowledgeHealthMcp::with_storage(storage_a.clone());
    let builtin_know_b = BuiltinKnowledgeMcp::with_storage(storage_b.clone());
    let builtin_health_b = BuiltinKnowledgeHealthMcp::with_storage(storage_b.clone());

    let mut schemas: BTreeMap<&str, (&str, &str)> = BTreeMap::new();
    for t in builtin_know_a
        .tools()
        .iter()
        .chain(builtin_health_a.tools().iter())
    {
        schemas.insert(t.name, (t.description, t.input_schema));
    }

    let tool_specs: Vec<(&str, &str, bool)> = vec![
        // KnowledgeHealth (6/6)
        ("knowledge_health", "erlkonig_knowledge_v2_health", false),
        (
            "knowledge_tag_counts",
            "erlkonig_knowledge_v2_tag_counts",
            false,
        ),
        ("knowledge_quality", "erlkonig_knowledge_v2_quality", false),
        ("knowledge_hubs", "erlkonig_knowledge_v2_hubs", false),
        ("knowledge_risk", "erlkonig_knowledge_v2_risk", false),
        ("knowledge_orphans", "erlkonig_knowledge_v2_orphans", false),
        // Pure-pile Knowledge (8)
        ("knowledge_show", "erlkonig_knowledge_v2_show", false),
        ("knowledge_list", "erlkonig_knowledge_v2_list", false),
        ("knowledge_history", "erlkonig_knowledge_v2_history", false),
        ("knowledge_diff", "erlkonig_knowledge_v2_diff", false),
        (
            "knowledge_tag_list",
            "erlkonig_knowledge_v2_tag_list",
            false,
        ),
        ("knowledge_tag_mint", "erlkonig_knowledge_v2_tag_mint", true),
        ("knowledge_links", "erlkonig_knowledge_v2_links", false),
        ("knowledge_check", "erlkonig_knowledge_v2_check", false),
    ];
    assert_eq!(tool_specs.len(), 14);

    // Compile all 6 zero-JSON Lean 4 modules into ONE HostBytes artifact exporting all 14 tools.
    let tc = LeanToolchain::discover()?;
    let build_dir = dir.path().join("lean-build-know-v2");
    std::fs::create_dir_all(&build_dir)?;
    let mk_mod = |name: &'static str, src: &str| LeanModuleSource {
        module_name: name,
        blob_handle: IntoBlob::<blobencodings::UTF8String>::to_blob(src.to_owned())
            .get_handle()
            .into(),
    };
    let spec = LeanBuildSpec {
        entry_module: "KnowledgeV2",
        modules: vec![
            mk_mod("Atreides", ATREIDES_SRC),
            mk_mod("Blake3", BLAKE3_SRC),
            mk_mod("TribleId", TRIBLE_ID_SRC),
            mk_mod("AtreidesHost", ATREIDES_HOST_SRC),
            mk_mod("KnowledgeCore", KNOWLEDGE_CORE_SRC),
            mk_mod("KnowledgeV2", KNOWLEDGE_V2_SRC),
        ],
        exports: tool_specs
            .iter()
            .map(|(_, sym, _)| FacultyExportSpec::host_bytes(*sym))
            .collect(),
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
            ("KnowledgeCore", KNOWLEDGE_CORE_SRC.to_owned()),
            ("KnowledgeV2", KNOWLEDGE_V2_SRC.to_owned()),
        ],
        &build_dir,
    )?;
    std::fs::remove_dir_all(&build_dir)?;

    let build_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    let mut mint_rev = None;
    let mut mint_sel = None;
    for &(name, sym, writes_know) in &tool_specs {
        let (desc, schema) = schemas[name];
        let writes: &[Id] = if writes_know { &[KNOWLEDGE_SCOPE] } else { &[] };
        let roles: &[Id] = if name == "knowledge_history" {
            &[KNOWLEDGE_SCOPE, RELATIONS_SCOPE]
        } else {
            &[KNOWLEDGE_SCOPE]
        };
        let rev = publish_tool_revision_with_roles(
            &storage,
            faculty_col,
            name,
            desc,
            schema,
            roles,
            &[],
            writes,
            sym,
            Some(KNOWLEDGE_V2_SRC.as_bytes()),
            Some(&ArtifactPublish {
                bytes: &compiled.bytes,
                build_input_digest: &build_hex,
                artifact_digest: &art_hex,
                target: HOST_TARGET,
                toolchain: None,
            }),
            &[],
        )?;
        if name == "knowledge_tag_mint" {
            let sel = select_workspace_tool_pinned(
                &storage,
                sel_col,
                name,
                rev,
                &build_hex,
                &art_hex,
                &[],
            )?;
            mint_rev = Some(rev);
            mint_sel = Some(sel);
        } else {
            select_workspace_tool_pinned_with_roles(
                &storage,
                sel_col,
                name,
                rev,
                &build_hex,
                &art_hex,
                &[],
                writes,
                &[],
            )?;
        }
    }

    let mut ws_a = Workspace::new("know-v2-a");
    ws_a.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_a.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws_a.routes.insert(KNOWLEDGE_SCOPE, know_a.handle());
    ws_a.routes.insert(RELATIONS_SCOPE, rel_a.handle());

    let mut ws_b = Workspace::new("know-v2-b");
    ws_b.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_b.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws_b.routes.insert(KNOWLEDGE_SCOPE, know_b.handle());
    ws_b.routes.insert(RELATIONS_SCOPE, rel_b.handle());

    let mut node_store = NodeStore::open(&layout.default_pile(), signer.clone())?;
    let view = node_store.config()?;
    let ws_a_id = node_store.put_workspace(&view, &ws_a)?;
    let view2 = node_store.config()?;
    let ws_b_id = node_store.put_workspace(&view2, &ws_b)?;
    node_store.close()?;
    let ws_a_hex = format!("{ws_a_id:X}");
    let ws_b_hex = format!("{ws_b_id:X}");

    let runtime: Arc<dyn LoadedFacultyRuntime> =
        Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
            faculty_col.handle(),
            sel_col.handle(),
        ]));
    let excluded: Vec<&str> = tool_specs.iter().map(|(name, _, _)| *name).collect();
    let pile_for_cfg = layout.default_pile();
    let signer_for_cfg = signer.clone();
    let dispatch = WorkspaceDispatch::new(binding, move || {
        let mut node = NodeStore::open(&pile_for_cfg, signer_for_cfg.clone())?;
        let view = node.config()?;
        node.close()?;
        Ok(view)
    })?
    .with_excluded_builtin_tools(excluded)
    .with_loaded_faculty_runtime(runtime);

    let mut server = open_session(&dispatch);

    // 2. Empty workspace parity across all health & read tools.
    for (tool, faculty_ref, args) in [
        (
            "knowledge_health",
            &builtin_health_a as &dyn Faculty,
            json!({}),
        ),
        (
            "knowledge_tag_counts",
            &builtin_health_a as &dyn Faculty,
            json!({}),
        ),
        (
            "knowledge_quality",
            &builtin_health_a as &dyn Faculty,
            json!({}),
        ),
        (
            "knowledge_hubs",
            &builtin_health_a as &dyn Faculty,
            json!({}),
        ),
        (
            "knowledge_risk",
            &builtin_health_a as &dyn Faculty,
            json!({}),
        ),
        (
            "knowledge_orphans",
            &builtin_health_a as &dyn Faculty,
            json!({}),
        ),
        ("knowledge_list", &builtin_know_a as &dyn Faculty, json!({})),
        (
            "knowledge_tag_list",
            &builtin_know_a as &dyn Faculty,
            json!({}),
        ),
        (
            "knowledge_links",
            &builtin_know_a as &dyn Faculty,
            json!({}),
        ),
        (
            "knowledge_check",
            &builtin_know_a as &dyn Faculty,
            json!({}),
        ),
    ] {
        let lean_out = call_mcp_raw(&mut server, &ws_a_hex, tool, args.clone())
            .unwrap_or_else(|e| panic!("empty {tool} failed: {e}"));
        let rust_out = call_builtin_faculty(faculty_ref, tool, args)?;
        assert_eq!(lean_out, rust_out, "empty {tool} parity");
    }

    // 3. Read-only selection pin MUST refuse `knowledge_tag_mint`, and OP_ARG_KEYS rejects unknown fields.
    let ro_err = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "knowledge_tag_mint",
        json!({ "name": "blocked-tag" }),
    )
    .expect_err("read-only pin must refuse knowledge_tag_mint");
    assert!(ro_err.contains("undeclared write_role"), "{ro_err}");

    select_workspace_tool_pinned_with_roles(
        &storage,
        sel_col,
        "knowledge_tag_mint",
        mint_rev.unwrap(),
        &build_hex,
        &art_hex,
        &[],
        &[KNOWLEDGE_SCOPE],
        &[mint_sel.unwrap()],
    )?;

    let extra_err = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "knowledge_health",
        json!({ "bogus": 1 }),
    )
    .expect_err("unknown field must be refused");
    assert!(extra_err.contains("unknown field"), "{extra_err}");

    // 4. Mint a custom tag AND a canonical TAG_SPECS tag via Lean `knowledge_tag_mint`.
    let lean_mint1 = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "knowledge_tag_mint",
        json!({ "name": "Custom-Research" }),
    )
    .expect("mint custom-research");
    let lean_mint1_repeat = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "knowledge_tag_mint",
        json!({ "name": "custom-research" }),
    )
    .expect("repeat mint custom-research");
    assert_eq!(lean_mint1, lean_mint1_repeat);
    let rust_mint1 = call_builtin_faculty(
        &builtin_know_a,
        "knowledge_tag_mint",
        json!({ "name": "custom-research" }),
    )?;
    assert_eq!(lean_mint1, rust_mint1, "custom tag mint ID parity");

    let lean_mint_finding = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "knowledge_tag_mint",
        json!({ "name": "Finding" }),
    )
    .expect("mint finding");
    let rust_mint_finding = call_builtin_faculty(
        &builtin_know_a,
        "knowledge_tag_mint",
        json!({ "name": "finding" }),
    )?;
    assert_eq!(
        lean_mint_finding, rust_mint_finding,
        "TAG_SPECS mint ID parity"
    );

    // 5. Seed rich multi-entry Knowledge corpus + Relations author "Alice".
    let rel_ops = Relations::with_storage(storage_a.clone());
    rel_ops.add(
        ProfileInput {
            label: "Alice".into(),
            ..Default::default()
        },
        None,
        &[],
    )?;
    let know_ops = KnowledgeOps::with_storage(storage_a.clone());

    // Entry A: published, 3 revisions authored by Alice.
    let a_v1 = know_ops
        .by(Some("Alice"))
        .create_noted(
            "Foundational Result",
            "= Foundational Result\n\nLine one.\nLine two.\n",
            &["published".into(), "custom-research".into()],
            true,
        )?
        .value;
    let a_v2 = know_ops.by(Some("Alice")).edit(
        &format!("{a_v1:x}"),
        Some("= Foundational Result\n\nLine one.\nLine two revised.\nLine three.\n"),
        None,
        &[],
        true,
    )?;

    // Entry B: refuted + audit-warning, with a deliberate fork (two concurrent heads).
    let b_v1 = know_ops
        .create_noted(
            "Flawed Hypothesis",
            "= Flawed Hypothesis\n\nInitial claim.\n",
            &["refuted".into()],
            true,
        )?
        .value;
    let b_head_1 = know_ops.edit(
        &format!("{b_v1:x}"),
        Some("= Flawed Hypothesis\n\nBranch one details.\n"),
        Some("Flawed Hypothesis (Branch A)"),
        &["refuted".into(), "audit-warning".into()],
        true,
    )?;
    // Commit a second concurrent revision directly superseding `b_v1` to form a real fork.
    storage.with_store(|store, signer, runtime| {
        let (author_frag, author_id) = faculties::knowledge::author_record(&signer.verifying_key());
        let (refuted_frag, refuted_tag, _) = faculties::knowledge::tag_record("refuted")?;
        let mut tags = std::collections::BTreeSet::new();
        tags.insert(refuted_tag);
        let mut preds = std::collections::BTreeSet::new();
        preds.insert(b_v1);
        let (rev_frag, _rev_id) =
            faculties::knowledge::revision_record(faculties::knowledge::RevisionDraft {
                title: "Flawed Hypothesis (Branch B)".into(),
                content: "= Flawed Hypothesis\n\nBranch two details.\n".into(),
                tags,
                predecessors: preds,
                author: author_id,
                authored_at: faculties::clock::point_now()?,
            })?;
        let mut frag = author_frag;
        frag += refuted_frag;
        frag += rev_frag;
        store
            .commit(know_a, signer, frag)
            .map_err(|e| anyhow!("{e:?}"))?;
        runtime.block_on(faculties::storage::ensure_downstream(store, know_a, signer))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok(())
    })?;

    // Entry D: archived entry.
    let d_v1 = know_ops
        .create_noted(
            "Retired Note",
            "= Retired Note\n\nOld text.\n",
            &["finding".into()],
            true,
        )?
        .value;
    know_ops.archive(&format!("{d_v1:x}"))?;

    // Entry C: cites A (typed `supports`), B (risky refuted), D (archived -> BROKEN_LINK), and unwritten target.
    let c_content = format!(
        "= Synthesis Page\n\n\
         Builds on #link(\"knowledge:supports:{a_v1:x}\")[A], \
         checks #link(\"wiki:{b_v1:x}\")[B], \
         mentions #link(\"knowledge:{d_v1:x}\")[D], \
         and queues #link(\"knowledge:ffffffffffffffffffffffffffffffff\")[TODO].\n"
    );
    let c_v1 = know_ops
        .create_noted("Synthesis Page", &c_content, &["finding".into()], true)?
        .value;

    // Entry E: unanimous orphan (no outgoing links).
    let _e_v1 = know_ops
        .create_noted(
            "Standalone Essay",
            "= Standalone Essay\n\nNo citations here.\n",
            &["concept".into()],
            true,
        )?
        .value;

    // 6. Byte-for-byte parity across ALL 14 tools!
    let checks: Vec<(&str, &dyn Faculty, Value)> = vec![
        // All 6 KnowledgeHealth tools
        ("knowledge_health", &builtin_health_a, json!({})),
        ("knowledge_tag_counts", &builtin_health_a, json!({})),
        ("knowledge_quality", &builtin_health_a, json!({})),
        ("knowledge_hubs", &builtin_health_a, json!({ "top": 10 })),
        ("knowledge_risk", &builtin_health_a, json!({})),
        ("knowledge_orphans", &builtin_health_a, json!({ "top": 10 })),
        // Pure-pile Knowledge tools
        (
            "knowledge_show",
            &builtin_know_a,
            json!({ "id": format!("{a_v1:x}")[..8].to_string() }),
        ),
        (
            "knowledge_show",
            &builtin_know_a,
            json!({ "id": format!("{a_v1:x}"), "exact": true }),
        ),
        (
            "knowledge_show",
            &builtin_know_a,
            json!({ "id": format!("{b_v1:x}") }),
        ),
        (
            "knowledge_show",
            &builtin_know_a,
            json!({ "id": format!("{b_head_1:x}"), "exact": true }),
        ),
        ("knowledge_list", &builtin_know_a, json!({})),
        ("knowledge_list", &builtin_know_a, json!({ "all": true })),
        (
            "knowledge_list",
            &builtin_know_a,
            json!({ "tags": ["published"] }),
        ),
        (
            "knowledge_list",
            &builtin_know_a,
            json!({ "with_backlink_type": ["supports"] }),
        ),
        (
            "knowledge_list",
            &builtin_know_a,
            json!({ "without_backlink_type": ["supports"] }),
        ),
        (
            "knowledge_list",
            &builtin_know_a,
            json!({ "with_backlink_tag": ["finding"] }),
        ),
        (
            "knowledge_history",
            &builtin_know_a,
            json!({ "id": format!("{a_v2:x}")[..10].to_string() }),
        ),
        (
            "knowledge_history",
            &builtin_know_a,
            json!({ "id": format!("{b_v1:x}") }),
        ),
        (
            "knowledge_diff",
            &builtin_know_a,
            json!({ "id": format!("{a_v2:x}") }),
        ),
        (
            "knowledge_diff",
            &builtin_know_a,
            json!({ "id": format!("{a_v2:x}"), "from": 1, "to": 2 }),
        ),
        ("knowledge_tag_list", &builtin_know_a, json!({})),
        (
            "knowledge_links",
            &builtin_know_a,
            json!({ "id": format!("{c_v1:x}") }),
        ),
        (
            "knowledge_links",
            &builtin_know_a,
            json!({ "id": format!("{a_v1:x}") }),
        ),
        ("knowledge_links", &builtin_know_a, json!({ "top": 10 })),
        ("knowledge_check", &builtin_know_a, json!({})),
    ];

    for (tool, faculty_ref, args) in checks {
        let lean_out = call_mcp_raw(&mut server, &ws_a_hex, tool, args.clone())
            .unwrap_or_else(|e| panic!("{tool}({args}) failed: {e}"));
        let rust_out = call_builtin_faculty(faculty_ref, tool, args.clone())?;
        assert_eq!(lean_out, rust_out, "{tool}({args}) byte-for-byte parity");
    }

    // Strict link audit MUST fail because Entry C cites archived Entry D!
    let strict_err = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "knowledge_links",
        json!({ "strict": true }),
    )
    .expect_err("strict link audit must fail on archived target citation");
    assert!(
        strict_err.contains("frontier citation(s) point into an archived entry"),
        "{strict_err}"
    );

    // 7. Workspace B isolation: Workspace B stays empty and sees nothing from Workspace A.
    let lean_b_health =
        call_mcp_raw(&mut server, &ws_b_hex, "knowledge_health", json!({})).expect("ws B health");
    let rust_b_health = call_builtin_faculty(&builtin_health_b, "knowledge_health", json!({}))?;
    assert_eq!(lean_b_health, rust_b_health);
    assert!(
        lean_b_health.contains("Logical entries:       0"),
        "{lean_b_health}"
    );

    let lean_b_list =
        call_mcp_raw(&mut server, &ws_b_hex, "knowledge_list", json!({})).expect("ws B list");
    let rust_b_list = call_builtin_faculty(&builtin_know_b, "knowledge_list", json!({}))?;
    assert_eq!(lean_b_list, rust_b_list);
    assert!(lean_b_list.is_empty(), "{lean_b_list}");

    Ok(())
}
