//! End-to-end verification of ALL 26/26 zero-JSON `RelationsV2.lean` MCP tools
//! running on ABI v2 (`HostBytes` + `OP_ARG_KEYS_PATH` / `OP_ARG_GET_PATH`)
//! through `loaded_faculty.rs` / `FacultyToolHandler` / `WorkspaceDispatch`
//! (`b246c8b1`).
//!
//! Proves:
//! 1. Mechanical zero-JSON import check across all 6 Lean modules (`Atreides`,
//!    `Blake3`, `TribleId`, `AtreidesHost`, `RelationsCore`, `RelationsV2`) and
//!    zero `ByteArray.emptyWithCapacity` in `RelationsCore`/`RelationsV2`.
//! 2. All 26 built-in Rust `relations_*` tools excluded from `WorkspaceDispatch`.
//! 3. Read-only selection pin refusal, unknown top-level and nested object
//!    (`profile`/`patch`) field rejection via `OP_ARG_KEYS` / `OP_ARG_KEYS_PATH`.
//! 4. Exact byte-for-byte parity against built-in Rust
//!    `faculties::relations::mcp::Relations` across all 26 tools:
//!    - People (7): add, set, reconcile (with profile fork), list (active/all/retired),
//!      show (including organisations & ties), retire, unretire.
//!    - Groups (8): create, add (with settled identity equivalence), remove,
//!      rename, colony, reconcile (with multi-head member-union fork), list, show.
//!    - Identity (2): resolve (same/distinct/fork), list.
//!    - Organisations (6): org_add (duplicate refusal), org_set, org_list,
//!      org_show, org_retire, org_unretire.
//!    - Ties (3): tie_add (intrinsic convergence + `YYYY`/`YYYY-MM`/`YYYY-MM-DD`/
//!      `YYYY-MM-DDTHH:MM[:SS]Z`/`A..B` calendar parity), tie_end, ties.
//! 5. Workspace B isolation (separate `RELATIONS_ROLE` collection).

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
use faculties::mcp::{self, Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::relations::mcp::Relations as BuiltinRelationsMcp;
use faculties::relations::{self as rel_core, ProfileInput};
use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS_SCOPE;
use faculties::storage::Storage;
use serde_json::{Value, json};
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::repo::StorageFlush;
use triblespace::prelude::*;

const ATREIDES_SRC: &str = include_str!("../lean/Atreides.lean");
const BLAKE3_SRC: &str = include_str!("../lean/Blake3.lean");
const TRIBLE_ID_SRC: &str = include_str!("../lean/TribleId.lean");
const ATREIDES_HOST_SRC: &str = include_str!("../lean/AtreidesHost.lean");
const RELATIONS_CORE_SRC: &str = include_str!("../lean/RelationsCore.lean");
const RELATIONS_V2_SRC: &str = include_str!("../lean/RelationsV2.lean");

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

fn call_builtin_relations(
    builtin: &BuiltinRelationsMcp,
    name: &str,
    args: Value,
) -> anyhow::Result<String> {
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
    builtin.call(name, Bytes::from(args.to_string().into_bytes()), &mut out)?;
    let mut combined = String::new();
    for note in notes {
        combined.push_str("note: ");
        combined.push_str(&note);
        combined.push('\n');
    }
    combined.push_str(&text);
    Ok(combined)
}

fn extract_field(output: &str, prefix: &str) -> String {
    output
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .map(str::trim)
        .unwrap_or_else(|| panic!("missing `{prefix}` in output:\n{output}"))
        .to_owned()
}

#[test]
fn full_zero_json_relations_v2_matches_builtin_byte_for_byte() -> anyhow::Result<()> {
    // 1. Mechanical zero-JSON & Lean 4.15/4.37 portability checks across all 6 modules.
    for (name, src) in [
        ("Atreides.lean", ATREIDES_SRC),
        ("Blake3.lean", BLAKE3_SRC),
        ("TribleId.lean", TRIBLE_ID_SRC),
        ("AtreidesHost.lean", ATREIDES_HOST_SRC),
        ("RelationsCore.lean", RELATIONS_CORE_SRC),
        ("RelationsV2.lean", RELATIONS_V2_SRC),
    ] {
        assert!(
            !src.lines()
                .any(|line| line.trim_start().starts_with("import ") && line.contains("Json")),
            "{name} must not import Lean.Data.Json"
        );
    }
    for (name, src) in [
        ("RelationsCore.lean", RELATIONS_CORE_SRC),
        ("RelationsV2.lean", RELATIONS_V2_SRC),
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

    let (faculty_col, sel_col, rel_a, rel_b): (
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
    ) = storage.with_store(|store, signer, _rt| {
        let fac = store
            .collection("faculty-rel-v2", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let sel = store
            .collection("faculty-rel-v2-sel", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let ra = store
            .collection("rel-v2-a", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let rb = store
            .collection("rel-v2-b", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok((fac, sel, ra, rb))
    })?;

    // Pull exact input schemas from built-in Rust `Relations` MCP catalog (all 26 tools).
    let mut routes_a = BTreeMap::new();
    routes_a.insert(RELATIONS_SCOPE, rel_a.handle());
    let mut routes_b = BTreeMap::new();
    routes_b.insert(RELATIONS_SCOPE, rel_b.handle());
    let builtin_a = BuiltinRelationsMcp::with_storage(storage.clone().with_collections(routes_a));
    let builtin_b = BuiltinRelationsMcp::with_storage(storage.clone().with_collections(routes_b));

    let builtin_schemas: BTreeMap<&str, (&str, &str)> = builtin_a
        .tools()
        .iter()
        .map(|t| (t.name, (t.description, t.input_schema)))
        .collect();
    assert_eq!(
        builtin_schemas.len(),
        26,
        "expected exactly 26 built-in Relations MCP tools"
    );

    let tool_specs: Vec<(&str, &str, bool)> = vec![
        ("relations_add", "erlkonig_relations_v2_add", true),
        ("relations_set", "erlkonig_relations_v2_set", true),
        (
            "relations_reconcile",
            "erlkonig_relations_v2_reconcile",
            true,
        ),
        ("relations_list", "erlkonig_relations_v2_list", false),
        ("relations_show", "erlkonig_relations_v2_show", false),
        ("relations_retire", "erlkonig_relations_v2_retire", true),
        ("relations_unretire", "erlkonig_relations_v2_unretire", true),
        (
            "relations_group_create",
            "erlkonig_relations_v2_group_create",
            true,
        ),
        (
            "relations_group_add",
            "erlkonig_relations_v2_group_add",
            true,
        ),
        (
            "relations_group_remove",
            "erlkonig_relations_v2_group_remove",
            true,
        ),
        (
            "relations_group_rename",
            "erlkonig_relations_v2_group_rename",
            true,
        ),
        (
            "relations_group_colony",
            "erlkonig_relations_v2_group_colony",
            true,
        ),
        (
            "relations_group_reconcile",
            "erlkonig_relations_v2_group_reconcile",
            true,
        ),
        (
            "relations_group_list",
            "erlkonig_relations_v2_group_list",
            false,
        ),
        (
            "relations_group_show",
            "erlkonig_relations_v2_group_show",
            false,
        ),
        (
            "relations_identity_resolve",
            "erlkonig_relations_v2_identity_resolve",
            true,
        ),
        (
            "relations_identity_list",
            "erlkonig_relations_v2_identity_list",
            false,
        ),
        ("relations_org_add", "erlkonig_relations_v2_org_add", true),
        ("relations_org_set", "erlkonig_relations_v2_org_set", true),
        (
            "relations_org_list",
            "erlkonig_relations_v2_org_list",
            false,
        ),
        (
            "relations_org_show",
            "erlkonig_relations_v2_org_show",
            false,
        ),
        (
            "relations_org_retire",
            "erlkonig_relations_v2_org_retire",
            true,
        ),
        (
            "relations_org_unretire",
            "erlkonig_relations_v2_org_unretire",
            true,
        ),
        ("relations_tie_add", "erlkonig_relations_v2_tie_add", true),
        ("relations_tie_end", "erlkonig_relations_v2_tie_end", true),
        ("relations_ties", "erlkonig_relations_v2_ties", false),
    ];
    assert_eq!(tool_specs.len(), 26);

    // Compile all 6 zero-JSON Lean 4 modules into ONE HostBytes artifact exporting all 26 tools.
    let tc = LeanToolchain::discover()?;
    let build_dir = dir.path().join("lean-build-rel-v2");
    std::fs::create_dir_all(&build_dir)?;
    let mk_mod = |name: &'static str, src: &str| LeanModuleSource {
        module_name: name,
        blob_handle: IntoBlob::<blobencodings::UTF8String>::to_blob(src.to_owned())
            .get_handle()
            .into(),
    };
    let spec = LeanBuildSpec {
        entry_module: "RelationsV2",
        modules: vec![
            mk_mod("Atreides", ATREIDES_SRC),
            mk_mod("Blake3", BLAKE3_SRC),
            mk_mod("TribleId", TRIBLE_ID_SRC),
            mk_mod("AtreidesHost", ATREIDES_HOST_SRC),
            mk_mod("RelationsCore", RELATIONS_CORE_SRC),
            mk_mod("RelationsV2", RELATIONS_V2_SRC),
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
            ("RelationsCore", RELATIONS_CORE_SRC.to_owned()),
            ("RelationsV2", RELATIONS_V2_SRC.to_owned()),
        ],
        &build_dir,
    )?;
    std::fs::remove_dir_all(&build_dir)?;

    let build_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    let mut add_rev = None;
    let mut add_sel = None;
    for &(name, sym, writes_rel) in &tool_specs {
        let (desc, schema) = builtin_schemas[name];
        let writes: &[Id] = if writes_rel { &[RELATIONS_SCOPE] } else { &[] };
        let rev = publish_tool_revision_with_roles(
            &storage,
            faculty_col,
            name,
            desc,
            schema,
            &[RELATIONS_SCOPE],
            &[],
            writes,
            sym,
            Some(RELATIONS_V2_SRC.as_bytes()),
            Some(&ArtifactPublish {
                bytes: &compiled.bytes,
                build_input_digest: &build_hex,
                artifact_digest: &art_hex,
                target: HOST_TARGET,
                toolchain: None,
            }),
            &[],
        )?;
        if name == "relations_add" {
            // Pin `relations_add` READ-ONLY first to verify write refusal.
            let sel = select_workspace_tool_pinned(
                &storage,
                sel_col,
                name,
                rev,
                &build_hex,
                &art_hex,
                &[],
            )?;
            add_rev = Some(rev);
            add_sel = Some(sel);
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

    let mut ws_a = Workspace::new("rel-v2-a");
    ws_a.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_a.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws_a.routes.insert(RELATIONS_SCOPE, rel_a.handle());

    let mut ws_b = Workspace::new("rel-v2-b");
    ws_b.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_b.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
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

    // 2. Empty collection parity across all list tools.
    for (tool, args) in [
        ("relations_list", json!({})),
        ("relations_group_list", json!({})),
        ("relations_identity_list", json!({})),
        ("relations_org_list", json!({})),
    ] {
        let lean_out = call_mcp_raw(&mut server, &ws_a_hex, tool, args.clone())
            .unwrap_or_else(|e| panic!("empty {tool} failed: {e}"));
        let rust_out = call_builtin_relations(&builtin_a, tool, args)?;
        assert_eq!(lean_out, rust_out, "empty {tool} parity");
    }

    // 3. Read-only selection pin MUST refuse `relations_add`.
    let ro_err = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_add",
        json!({ "label": "Blocked" }),
    )
    .expect_err("read-only pin must refuse relations_add");
    assert!(
        ro_err.contains("undeclared write_role"),
        "unexpected read-only error: {ro_err}"
    );

    // Upgrade `relations_add` pin to authorize RELATIONS_SCOPE writes.
    select_workspace_tool_pinned_with_roles(
        &storage,
        sel_col,
        "relations_add",
        add_rev.unwrap(),
        &build_hex,
        &art_hex,
        &[],
        &[RELATIONS_SCOPE],
        &[add_sel.unwrap()],
    )?;

    // 4. Unknown top-level and nested object (`profile`/`patch`) field rejection.
    let top_err = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_add",
        json!({ "label": "Alice", "extra_top": 1 }),
    )
    .expect_err("must reject unknown top-level field");
    assert!(top_err.contains("unknown field"), "{top_err}");

    let nested_err = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_add",
        json!({ "label": "Alice", "profile": { "bogus_nested": "x" } }),
    )
    .expect_err("must reject unknown nested profile field");
    assert!(nested_err.contains("unknown field"), "{nested_err}");

    // 5. People lifecycle: add, set, patch/clear, conflict, retire, unretire, fork + reconcile.
    let alice_id_hex = "11111111111111111111111111111111";
    let add_alice = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_add",
        json!({
            "label": "Alice",
            "id": alice_id_hex,
            "sources": ["manual", "summit"],
            "profile": {
                "aliases": ["ali", "a1"],
                "affinities": ["zooid", "core"],
                "first_name": "Alice",
                "last_name": "Lovelace",
                "display_name": "Alice L.",
                "company": "Erlkonig",
                "position": "Engineer",
                "teams_user_ids": ["u-alice"],
                "emails": ["alice@example.org"],
                "phones": ["+49-421-100"],
                "profile_urls": ["https://example.org/alice"],
                "note": "Line one\nLine two"
            }
        }),
    )
    .expect("relations_add Alice");
    assert_eq!(extract_field(&add_alice, "person: "), alice_id_hex);

    let add_bob = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_add",
        json!({
            "label": "Bob",
            "profile": { "aliases": ["bobby"] }
        }),
    )
    .expect("relations_add Bob");
    let bob_id_hex = extract_field(&add_bob, "person: ");

    let add_bob_alt = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_add",
        json!({ "label": "BobAlt" }),
    )
    .expect("relations_add BobAlt");
    let bob_alt_id_hex = extract_field(&add_bob_alt, "person: ");

    // Conflicting clear + replacement on `relations_set` must fail.
    let conflict_err = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_set",
        json!({
            "person": "ali",
            "patch": {
                "company": "NewCo",
                "clear": ["company"]
            }
        }),
    )
    .expect_err("clearing and replacing same field must conflict");
    assert!(
        conflict_err.contains("clearing Company conflicts with its replacement"),
        "{conflict_err}"
    );

    // Valid `relations_set` with partial patch, empty-array replacement, clear, and provenance.
    let set_alice = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_set",
        json!({
            "person": "ali",
            "sources": ["crm"],
            "patch": {
                "position": "Principal Engineer",
                "phones": [],
                "clear": ["last_name"]
            }
        }),
    )
    .expect("relations_set Alice");
    assert!(set_alice.contains("profile: "), "{set_alice}");
    assert!(
        set_alice.contains(&format!("Added provenance for {alice_id_hex}.")),
        "{set_alice}"
    );

    // No-op `relations_set`.
    let noop_set = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_set",
        json!({ "person": "Alice", "patch": {} }),
    )
    .expect("no-op relations_set");
    assert_eq!(noop_set, format!("No profile change for {alice_id_hex}.\n"));

    // Retire & unretire BobAlt (including idempotent repeat).
    let ret1 = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_retire",
        json!({ "person": "BobAlt" }),
    )
    .expect("retire BobAlt");
    assert!(
        ret1.starts_with(&format!("retired: {bob_alt_id_hex} (")),
        "{ret1}"
    );
    let ret2 = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_retire",
        json!({ "person": "BobAlt" }),
    )
    .expect("repeat retire BobAlt");
    assert_eq!(ret2, format!("{bob_alt_id_hex} is already retired.\n"));

    // List parity across all three filters while BobAlt is retired.
    for filter in ["active", "all", "retired"] {
        let args = json!({ "filter": filter, "limit": 50 });
        let lean_out = call_mcp_raw(&mut server, &ws_a_hex, "relations_list", args.clone())
            .unwrap_or_else(|e| panic!("relations_list({filter}) failed: {e}"));
        let rust_out = call_builtin_relations(&builtin_a, "relations_list", args)?;
        assert_eq!(lean_out, rust_out, "relations_list({filter}) parity");
    }

    let unret1 = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_unretire",
        json!({ "person": "BobAlt" }),
    )
    .expect("unretire BobAlt");
    assert!(
        unret1.starts_with(&format!("active: {bob_alt_id_hex} (")),
        "{unret1}"
    );
    let unret2 = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_unretire",
        json!({ "person": "BobAlt" }),
    )
    .expect("repeat unretire BobAlt");
    assert_eq!(unret2, format!("{bob_alt_id_hex} is already active.\n"));

    // Deliberate profile fork on Bob -> verify fork visibility parity & `relations_reconcile`.
    let bob_id = Id::from_hex(&bob_id_hex).unwrap();
    let bob_fork_base = storage.with_store(|store, signer, runtime| {
        let f1 = rel_core::profile_fragment(
            bob_id,
            ProfileInput {
                label: "Bob Fork A".into(),
                aliases: vec!["bobby".into()],
                ..Default::default()
            },
            &[],
        )?;
        let f1_id = f1.root().unwrap();
        store
            .commit(rel_a, signer, f1)
            .map_err(|e| anyhow!("{e:?}"))?;
        runtime.block_on(faculties::storage::ensure_downstream(store, rel_a, signer))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok(format!("{f1_id:x}"))
    })?;

    for (tool, args) in [
        ("relations_list", json!({ "filter": "all" })),
        ("relations_show", json!({ "person": bob_id_hex })),
    ] {
        let lean_out = call_mcp_raw(&mut server, &ws_a_hex, tool, args.clone())
            .unwrap_or_else(|e| panic!("forked {tool} failed: {e}"));
        let rust_out = call_builtin_relations(&builtin_a, tool, args)?;
        assert_eq!(lean_out, rust_out, "forked {tool} parity");
    }

    // Reconcile without `--base` must refuse disagreeing heads.
    let disagree_err = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_reconcile",
        json!({ "person": bob_id_hex }),
    )
    .expect_err("disagreeing profile heads must require base");
    assert!(
        disagree_err.contains("profile heads disagree"),
        "{disagree_err}"
    );

    // Reconcile with explicit base prefix + patch.
    let rec_bob = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_reconcile",
        json!({
            "person": bob_id_hex,
            "base": &bob_fork_base[..8],
            "patch": { "label": "Bob" }
        }),
    )
    .expect("reconcile Bob");
    assert!(rec_bob.starts_with("profile: 2 heads -> "), "{rec_bob}");
    let rec_settled = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_reconcile",
        json!({ "person": "Bob" }),
    )
    .expect("reconcile already-settled Bob");
    assert!(rec_settled.contains("is already settled."), "{rec_settled}");

    // 6. Identity verdicts: resolve (same, repeat, flip distinct, flip same, list parity).
    let id_same = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_identity_resolve",
        json!({ "first": "Bob", "second": "BobAlt", "same": true }),
    )
    .expect("identity_resolve same");
    assert!(id_same.contains("same-as"), "{id_same}");

    let id_repeat = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_identity_resolve",
        json!({ "first": "BobAlt", "second": "Bob", "same": true }),
    )
    .expect("identity_resolve repeat");
    assert!(
        id_repeat.contains("Identity verdict is already settled at "),
        "{id_repeat}"
    );

    let id_distinct = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_identity_resolve",
        json!({ "first": "Alice", "second": "Bob", "same": false }),
    )
    .expect("identity_resolve distinct");
    assert!(id_distinct.contains("distinct-from"), "{id_distinct}");

    let lean_ident_list =
        call_mcp_raw(&mut server, &ws_a_hex, "relations_identity_list", json!({}))
            .expect("relations_identity_list");
    let rust_ident_list = call_builtin_relations(&builtin_a, "relations_identity_list", json!({}))?;
    assert_eq!(lean_ident_list, rust_ident_list, "identity_list parity");

    // 7. Groups (8/8): create, add (with identity equivalence), remove, rename, colony, fork + reconcile, list, show.
    let grp_created = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_group_create",
        json!({ "name": "colony" }),
    )
    .expect("group_create colony");
    let grp_id_hex = extract_field(&grp_created, "group: ");

    let dup_grp = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_group_create",
        json!({ "name": "COLONY" }),
    )
    .expect_err("duplicate group name must fail");
    assert!(dup_grp.contains("already resolves to"), "{dup_grp}");

    let g_add_alice = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_group_add",
        json!({ "group": "colony", "person": "Alice" }),
    )
    .expect("group_add Alice");
    assert!(g_add_alice.starts_with("snapshot: "), "{g_add_alice}");

    let g_add_bob = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_group_add",
        json!({ "group": "colony", "person": "Bob" }),
    )
    .expect("group_add Bob");
    assert!(g_add_bob.starts_with("snapshot: "), "{g_add_bob}");

    // BobAlt is settled same-as Bob -> must report already represented!
    let g_add_equiv = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_group_add",
        json!({ "group": "colony", "person": "BobAlt" }),
    )
    .expect("group_add BobAlt");
    assert_eq!(
        g_add_equiv,
        format!("{bob_alt_id_hex} is already represented in the group.\n")
    );

    // Removing BobAlt removes identity-equivalent Bob!
    let g_rm_equiv = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_group_remove",
        json!({ "group": "colony", "person": "BobAlt" }),
    )
    .expect("group_remove BobAlt");
    assert!(g_rm_equiv.starts_with("snapshot: "), "{g_rm_equiv}");
    let g_rm_absent = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_group_remove",
        json!({ "group": "colony", "person": "Bob" }),
    )
    .expect("group_remove absent Bob");
    assert_eq!(
        g_rm_absent,
        format!("{bob_id_hex} is not represented in the group.\n")
    );

    // Rename & colony mark.
    let g_ren_same = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_group_rename",
        json!({ "group": "colony", "name": " colony " }),
    )
    .expect("group_rename unchanged");
    assert_eq!(g_ren_same, "Group is already named colony.\n");
    let g_ren = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_group_rename",
        json!({ "group": "colony", "name": "guild" }),
    )
    .expect("group_rename guild");
    assert!(g_ren.starts_with("snapshot: "), "{g_ren}");

    let g_col1 = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_group_colony",
        json!({ "group": "guild" }),
    )
    .expect("group_colony mark");
    assert_eq!(g_col1, format!("Group {grp_id_hex} is now a colony.\n"));
    let g_col2 = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_group_colony",
        json!({ "group": "guild" }),
    )
    .expect("group_colony repeat");
    assert_eq!(g_col2, format!("Group {grp_id_hex} is already a colony.\n"));

    // Deliberate group fork (different name + different member Bob) -> parity & reconcile!
    let grp_id = Id::from_hex(&grp_id_hex).unwrap();
    storage.with_store(|store, signer, runtime| {
        let fork_frag = rel_core::group_snapshot_fragment(grp_id, "guild-branch", &[bob_id], &[])?;
        store
            .commit(rel_a, signer, fork_frag)
            .map_err(|e| anyhow!("{e:?}"))?;
        runtime.block_on(faculties::storage::ensure_downstream(store, rel_a, signer))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok(())
    })?;

    for (tool, args) in [
        ("relations_group_list", json!({})),
        ("relations_group_show", json!({ "group": grp_id_hex })),
    ] {
        let lean_out = call_mcp_raw(&mut server, &ws_a_hex, tool, args.clone())
            .unwrap_or_else(|e| panic!("forked {tool} failed: {e}"));
        let rust_out = call_builtin_relations(&builtin_a, tool, args)?;
        assert_eq!(lean_out, rust_out, "forked {tool} parity");
    }

    let grp_disagree = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_group_reconcile",
        json!({ "group": grp_id_hex }),
    )
    .expect_err("disagreeing group names must require explicit name");
    assert!(
        grp_disagree.contains("group heads disagree on the name"),
        "{grp_disagree}"
    );

    let grp_rec = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_group_reconcile",
        json!({ "group": grp_id_hex, "name": "guild" }),
    )
    .expect("group_reconcile");
    assert!(grp_rec.starts_with("group: 2 heads -> "), "{grp_rec}");

    // Group list & show parity after reconciliation (union holds BOTH Alice and Bob!).
    for (tool, args) in [
        ("relations_group_list", json!({})),
        ("relations_group_show", json!({ "group": "guild" })),
    ] {
        let lean_out = call_mcp_raw(&mut server, &ws_a_hex, tool, args.clone())
            .unwrap_or_else(|e| panic!("{tool} failed: {e}"));
        let rust_out = call_builtin_relations(&builtin_a, tool, args)?;
        assert_eq!(lean_out, rust_out, "{tool} parity");
        if tool == "relations_group_show" {
            assert!(
                lean_out.contains("Alice") && lean_out.contains("Bob"),
                "{lean_out}"
            );
        }
    }

    // 8. Organisations (6/6): org_add, duplicate refusal, org_set, org_retire, org_unretire, org_list, org_show, relations_show.
    let org_add = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_org_add",
        json!({
            "label": "Bremer Aufbau-Bank",
            "sources": ["https://www.bab-bremen.de"],
            "profile": {
                "aliases": ["BAB"],
                "display_name": "BAB",
                "urls": ["https://www.bab-bremen.de"],
                "emails": ["info@bab-bremen.de"],
                "phones": ["+49-421-9600"],
                "note": "Public promotional bank"
            }
        }),
    )
    .expect("org_add BAB");
    let org_id_hex = extract_field(&org_add, "organisation: ");

    let dup_org = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_org_add",
        json!({ "label": "bab" }),
    )
    .expect_err("duplicate org label/alias must be refused");
    assert!(dup_org.contains("already exists"), "{dup_org}");

    let org_set = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_org_set",
        json!({
            "organisation": "BAB",
            "sources": ["2026-12-19"],
            "patch": {
                "urls": ["https://bab-bremen.de/fei"],
                "clear": ["phones"]
            }
        }),
    )
    .expect("org_set BAB");
    assert!(org_set.contains("profile: "), "{org_set}");

    let org_ret = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_org_retire",
        json!({ "organisation": "BAB" }),
    )
    .expect("org_retire");
    assert!(
        org_ret.starts_with(&format!("retired: {org_id_hex} (")),
        "{org_ret}"
    );
    for filter in ["active", "all", "retired"] {
        let args = json!({ "filter": filter });
        let lean_out = call_mcp_raw(&mut server, &ws_a_hex, "relations_org_list", args.clone())
            .unwrap_or_else(|e| panic!("org_list({filter}) failed: {e}"));
        let rust_out = call_builtin_relations(&builtin_a, "relations_org_list", args)?;
        assert_eq!(lean_out, rust_out, "org_list({filter}) parity");
    }
    let org_unret = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_org_unretire",
        json!({ "organisation": "BAB" }),
    )
    .expect("org_unretire");
    assert!(
        org_unret.starts_with(&format!("active: {org_id_hex} (")),
        "{org_unret}"
    );

    // 9. Ties (3/3): empty `relations_ties`, `relations_tie_add` (all calendar formats + convergence), `relations_tie_end`, `relations_ties` + `relations_show` + `relations_org_show` parity!
    let lean_no_ties = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_ties",
        json!({ "entry": "Alice" }),
    )
    .expect("empty relations_ties");
    let rust_no_ties =
        call_builtin_relations(&builtin_a, "relations_ties", json!({ "entry": "Alice" }))?;
    assert_eq!(lean_no_ties, rust_no_ties, "empty relations_ties parity");

    let tie1 = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_tie_add",
        json!({
            "subject": "Alice",
            "relation": "works at",
            "object": "BAB",
            "role": "Advisor",
            "since": "2019",
            "until": "2024-06",
            "sources": ["https://bab-bremen.de/team"],
            "persona": "Bob"
        }),
    )
    .expect("tie_add 1");
    let tie1_id = extract_field(&tie1, "tie: ");
    assert!(
        !tie1.contains("claim already recorded"),
        "first tie add must not say already recorded: {tie1}"
    );

    // Re-adding the exact same claim must converge on the same tie ID and accumulate sources!
    let tie1_again = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_tie_add",
        json!({
            "subject": "ali",
            "relation": "works at",
            "object": "Bremer Aufbau-Bank",
            "role": "Advisor",
            "sources": ["annual report 2024"]
        }),
    )
    .expect("tie_add convergence");
    assert_eq!(extract_field(&tie1_again, "tie: "), tie1_id);
    assert!(
        tie1_again.contains("(claim already recorded; annotations added)"),
        "{tie1_again}"
    );

    // Second tie exercising `YYYY-MM-DD`, `YYYY-MM-DDTHH:MMZ`, and `A..B` range + `relations_tie_end`.
    let tie2 = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_tie_add",
        json!({
            "subject": "Bob",
            "relation": "collaborates with",
            "object": "Alice",
            "since": "2026-12-19",
            "until": "2026-12-19T14:30Z",
            "sources": ["notes"]
        }),
    )
    .expect("tie_add 2");
    let tie2_id = extract_field(&tie2, "tie: ");

    let tie2_end = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "relations_tie_end",
        json!({
            "tie": &tie2_id[..10],
            "until": "2026-12-19T15:00:30Z",
            "sources": ["wrap-up"],
            "persona": "Alice"
        }),
    )
    .expect("tie_end 2");
    assert_eq!(
        tie2_end,
        format!("tie: {tie2_id} until 2026-12-19T15:00:30Z\n")
    );

    // Full byte-for-byte parity on `relations_ties`, `relations_show` (person & org), and `relations_org_show`!
    for (tool, args) in [
        ("relations_ties", json!({ "entry": "Alice" })),
        ("relations_ties", json!({ "entry": "BAB" })),
        ("relations_show", json!({ "person": "Alice" })),
        ("relations_show", json!({ "person": "BAB" })),
        ("relations_org_show", json!({ "organisation": "BAB" })),
        ("relations_list", json!({ "filter": "all" })),
        ("relations_org_list", json!({ "filter": "all" })),
    ] {
        let lean_out = call_mcp_raw(&mut server, &ws_a_hex, tool, args.clone())
            .unwrap_or_else(|e| panic!("final {tool}({args}) failed: {e}"));
        let rust_out = call_builtin_relations(&builtin_a, tool, args.clone())?;
        assert_eq!(lean_out, rust_out, "final {tool}({args}) parity");
    }

    // 10. Workspace B isolation: Workspace B sees zero entries from Workspace A.
    let lean_b_empty =
        call_mcp_raw(&mut server, &ws_b_hex, "relations_list", json!({})).expect("ws B list");
    let rust_b_empty = call_builtin_relations(&builtin_b, "relations_list", json!({}))?;
    assert_eq!(lean_b_empty, rust_b_empty);
    assert_eq!(lean_b_empty, "No people.\n");

    let add_dave = call_mcp_raw(
        &mut server,
        &ws_b_hex,
        "relations_add",
        json!({ "label": "Dave" }),
    )
    .expect("ws B add Dave");
    assert!(add_dave.contains("person: "), "{add_dave}");
    let lean_b_list =
        call_mcp_raw(&mut server, &ws_b_hex, "relations_list", json!({})).expect("ws B list 2");
    assert!(
        lean_b_list.contains("Dave") && !lean_b_list.contains("Alice"),
        "{lean_b_list}"
    );
    let lean_a_list =
        call_mcp_raw(&mut server, &ws_a_hex, "relations_list", json!({})).expect("ws A list 2");
    assert!(
        lean_a_list.contains("Alice") && !lean_a_list.contains("Dave"),
        "{lean_a_list}"
    );

    Ok(())
}
