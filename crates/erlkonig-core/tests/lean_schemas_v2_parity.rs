//! End-to-end verification of ALL 2/2 zero-JSON `SchemasV2.lean` MCP tools
//! (`schemas_list`, `schemas_show`) running on ABI v2 (`HostBytes`) with
//! native Lean `Atreides` WCOJ queries through `loaded_faculty.rs` /
//! `FacultyToolHandler` / `WorkspaceDispatch` (`b246c8b1`).
//!
//! Proves:
//! 1. Mechanical zero-JSON and zero-`emptyWithCapacity` check across all 5
//!    Lean modules (`Atreides`, `Blake3`, `TribleId`, `AtreidesHost`, `SchemasV2`).
//! 2. Both built-in Rust `schemas_list` / `schemas_show` tools excluded from
//!    `WorkspaceDispatch`.
//! 3. Exact byte-for-byte parity against built-in Rust
//!    `faculties::schema_catalog::mcp::Schemas` across:
//!    - Empty collection (`schemas_list` returns empty text).
//!    - Multi-variant entities (multiple `metadata::name`, `metadata::description`,
//!      `metadata::source_module`, `metadata::tag`, and reverse `grouped_by`
//!      members) with deterministic sorting.
//!    - Open-world safety: unnamed entities carrying `metadata::value_formatter`
//!      and non-`GenId` raw 32-byte values on `metadata::tag` are ignored.
//!    - Case-insensitive hex prefix resolution on `schemas_show`.
//! 4. Exact error handling on empty, whitespace, missing, and ambiguous
//!    prefixes, unknown-field rejection (`OP_ARG_KEYS`), and missing blob text.
//! 5. Unread-foundation lag note surfaced by `host_abi` when a Schemas commit
//!    has not yet been maintained into Rank9, then resolved after `ensure_downstream`.
//! 6. Workspace B isolation (separate `SCHEMAS_ROLE` collection).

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
};
use erlkonig_core::node_store::NodeStore;
use erlkonig_core::paths::Layout;
use erlkonig_core::workspace::Workspace;
use erlkonig_core::workspace_dispatch::WorkspaceDispatch;
use faculties::mcp::{self, Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::schema_catalog::mcp::Schemas as BuiltinSchemasMcp;
use faculties::schemas::atlas::DEFAULT_SCOPE_ID as SCHEMAS_SCOPE;
use faculties::storage::Storage;
use serde_json::{Value, json};
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::prelude::blobencodings::{UTF8String, WasmCode};
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::*;

const ATREIDES_SRC: &str = include_str!("../lean/Atreides.lean");
const BLAKE3_SRC: &str = include_str!("../lean/Blake3.lean");
const TRIBLE_ID_SRC: &str = include_str!("../lean/TribleId.lean");
const ATREIDES_HOST_SRC: &str = include_str!("../lean/AtreidesHost.lean");
const SCHEMAS_V2_SRC: &str = include_str!("../lean/SchemasV2.lean");

const LIST_SCHEMA: &str = r#"{"type":"object","properties":{},"additionalProperties":false}"#;
const SHOW_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string","description":"Entity id or unique prefix"}},"required":["id"],"additionalProperties":false}"#;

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

fn call_builtin_schemas(
    builtin: &BuiltinSchemasMcp,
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

#[test]
fn full_zero_json_schemas_v2_matches_builtin_byte_for_byte() -> anyhow::Result<()> {
    // 1. Mechanical zero-JSON import check across all 5 Lean modules, plus
    //    portable Lean 4.15/4.37 guard (`ByteArray.emptyWithCapacity` absent
    //    from `SchemasV2.lean`).
    for (name, src) in [
        ("Atreides.lean", ATREIDES_SRC),
        ("Blake3.lean", BLAKE3_SRC),
        ("TribleId.lean", TRIBLE_ID_SRC),
        ("AtreidesHost.lean", ATREIDES_HOST_SRC),
        ("SchemasV2.lean", SCHEMAS_V2_SRC),
    ] {
        assert!(
            !src.lines()
                .any(|line| line.trim_start().starts_with("import ") && line.contains("Json")),
            "{name} must not import Lean.Data.Json"
        );
    }
    assert!(
        !SCHEMAS_V2_SRC.contains("ByteArray.emptyWithCapacity"),
        "SchemasV2.lean must stay portable across Lean 4.15 and 4.37"
    );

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

    let (faculty_col, sel_col, schemas_a, schemas_b): (
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
    ) = storage.with_store(|store, signer, _rt| {
        let fac = store
            .collection("faculty-schemas-v2", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let sel = store
            .collection(
                "faculty-schemas-v2-sel",
                private_policy(signer.verifying_key()),
            )
            .map_err(|e| anyhow!("{e:?}"))?;
        let sa = store
            .collection("schemas-v2-a", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let sb = store
            .collection("schemas-v2-b", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok((fac, sel, sa, sb))
    })?;

    // Compile all 5 zero-JSON Lean 4 modules into ONE HostBytes artifact exporting both Schemas tools.
    let tc = LeanToolchain::discover()?;
    let build_dir = dir.path().join("lean-build-schemas-v2");
    std::fs::create_dir_all(&build_dir)?;
    let mk_mod = |name: &'static str, src: &str| LeanModuleSource {
        module_name: name,
        blob_handle: IntoBlob::<UTF8String>::to_blob(src.to_owned())
            .get_handle()
            .into(),
    };
    let spec = LeanBuildSpec {
        entry_module: "SchemasV2",
        modules: vec![
            mk_mod("Atreides", ATREIDES_SRC),
            mk_mod("Blake3", BLAKE3_SRC),
            mk_mod("TribleId", TRIBLE_ID_SRC),
            mk_mod("AtreidesHost", ATREIDES_HOST_SRC),
            mk_mod("SchemasV2", SCHEMAS_V2_SRC),
        ],
        exports: vec![
            FacultyExportSpec::host_bytes("erlkonig_schemas_v2_list"),
            FacultyExportSpec::host_bytes("erlkonig_schemas_v2_show"),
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
            ("SchemasV2", SCHEMAS_V2_SRC.to_owned()),
        ],
        &build_dir,
    )?;
    std::fs::remove_dir_all(&build_dir)?;

    let build_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    for (name, desc, schema, sym) in [
        (
            "schemas_list",
            "Zero-JSON Schemas list",
            LIST_SCHEMA,
            "erlkonig_schemas_v2_list",
        ),
        (
            "schemas_show",
            "Zero-JSON Schemas show",
            SHOW_SCHEMA,
            "erlkonig_schemas_v2_show",
        ),
    ] {
        let rev = publish_tool_revision_with_roles(
            &storage,
            faculty_col,
            name,
            desc,
            schema,
            &[SCHEMAS_SCOPE],
            &[],
            &[],
            sym,
            Some(SCHEMAS_V2_SRC.as_bytes()),
            Some(&ArtifactPublish {
                bytes: &compiled.bytes,
                build_input_digest: &build_hex,
                artifact_digest: &art_hex,
                target: HOST_TARGET,
                toolchain: None,
            }),
            &[],
        )?;
        select_workspace_tool_pinned(&storage, sel_col, name, rev, &build_hex, &art_hex, &[])?;
    }

    let mut routes_a = BTreeMap::new();
    routes_a.insert(SCHEMAS_SCOPE, schemas_a.handle());
    let mut routes_b = BTreeMap::new();
    routes_b.insert(SCHEMAS_SCOPE, schemas_b.handle());

    let mut ws_a = Workspace::new("ws-schemas-a");
    ws_a.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_a.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws_a.routes.insert(SCHEMAS_SCOPE, schemas_a.handle());

    let mut ws_b = Workspace::new("ws-schemas-b");
    ws_b.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_b.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws_b.routes.insert(SCHEMAS_SCOPE, schemas_b.handle());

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

    // Exclude both built-in Rust `schemas_*` tools so every call runs strictly through Lean.
    let pile_for_cfg = layout.default_pile();
    let signer_for_cfg = signer.clone();
    let dispatch = WorkspaceDispatch::new(binding, move || {
        let mut node = NodeStore::open(&pile_for_cfg, signer_for_cfg.clone())?;
        let view = node.config()?;
        node.close()?;
        Ok(view)
    })?
    .with_excluded_builtin_tools(["schemas_list", "schemas_show"])
    .with_loaded_faculty_runtime(runtime);

    let builtin_a = BuiltinSchemasMcp::with_storage(storage.clone().with_collections(routes_a));
    let builtin_b = BuiltinSchemasMcp::with_storage(storage.clone().with_collections(routes_b));

    let mut server = open_session(&dispatch);

    // 2. Empty collection parity.
    let lean_empty = call_mcp_raw(&mut server, &ws_a_hex, "schemas_list", json!({}))
        .expect("empty schemas_list should succeed");
    let rust_empty = call_builtin_schemas(&builtin_a, "schemas_list", json!({}))?;
    assert_eq!(lean_empty, rust_empty, "empty schemas_list must match");

    // 3. Unknown-field rejection via OP_ARG_KEYS.
    let extra_list = call_mcp_raw(&mut server, &ws_a_hex, "schemas_list", json!({"extra": 1}))
        .expect_err("schemas_list must reject unknown fields");
    assert!(
        extra_list.contains("unknown field"),
        "unexpected error: {extra_list}"
    );
    let extra_show = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "schemas_show",
        json!({"id": "41", "extra": true}),
    )
    .expect_err("schemas_show must reject unknown fields");
    assert!(
        extra_show.contains("unknown field"),
        "unexpected error: {extra_show}"
    );

    // 4. Seed Workspace A with multi-variant entities, tags, reverse members,
    //    shared prefix ambiguity, and open-world noise (unnamed entity +
    //    non-GenId tag value).
    let id_alpha = Id::new([
        0x41, 0x41, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x01,
    ])
    .unwrap();
    let id_member = Id::new([
        0x41, 0x42, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x02,
    ])
    .unwrap();
    let id_tag_only = Id::new([
        0x55, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x03,
    ])
    .unwrap();
    let id_unnamed = Id::new([
        0x66, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x04,
    ])
    .unwrap();

    storage.with_store(|store, signer, runtime| {
        let mut frag = Fragment::empty();
        let beta_name = frag.put::<UTF8String, _>("Beta".to_owned());
        let alpha_name = frag.put::<UTF8String, _>("Alpha".to_owned());
        let desc_2 = frag.put::<UTF8String, _>("Second description".to_owned());
        let desc_1 = frag.put::<UTF8String, _>("First description".to_owned());
        let mod_b = frag.put::<UTF8String, _>("faculties::schemas::z".to_owned());
        let mod_a = frag.put::<UTF8String, _>("faculties::schemas::a".to_owned());
        let member_name = frag.put::<UTF8String, _>("Member".to_owned());
        let member_desc = frag.put::<UTF8String, _>("Tagged by Alpha".to_owned());
        let tag_only_name = frag.put::<UTF8String, _>("KindMarker".to_owned());

        frag += entity! { ExclusiveId::force_ref(&id_alpha) @
            metadata::name: beta_name,
            metadata::description: desc_2,
            metadata::source_module: mod_b,
            metadata::tag: &id_tag_only,
        };
        frag += entity! { ExclusiveId::force_ref(&id_alpha) @
            metadata::name: alpha_name,
            metadata::description: desc_1,
            metadata::source_module: mod_a,
        };
        frag += entity! { ExclusiveId::force_ref(&id_member) @
            metadata::name: member_name,
            metadata::description: member_desc,
            metadata::tag: &id_alpha,
        };
        frag += entity! { ExclusiveId::force_ref(&id_tag_only) @
            metadata::name: tag_only_name,
        };
        // Open-world unnamed entity with value_formatter (must be ignored).
        frag += entity! { ExclusiveId::force_ref(&id_unnamed) @
            metadata::value_formatter: Inline::<Handle<WasmCode>>::new([0x53; 32]),
        };
        // Open-world non-GenId raw 32-byte value on metadata::tag (upper 16 bytes non-zero -> ignored).
        let mut raw_facts = TribleSet::new();
        let alpha_excl = ExclusiveId::force_ref(&id_alpha);
        raw_facts.insert(&Trible::new(
            &alpha_excl,
            &metadata::tag.id(),
            &Inline::<inlineencodings::U256BE>::new([0xAA; 32]),
        ));
        frag += Fragment::from(raw_facts);

        store
            .commit(schemas_a, signer, frag)
            .map_err(|e| anyhow!("{e:?}"))?;
        runtime.block_on(faculties::storage::ensure_downstream(
            store, schemas_a, signer,
        ))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok(())
    })?;

    // 5. Byte-for-byte parity on `schemas_list` and `schemas_show` (including
    //    uppercase prefix matching and every variant/tag/group field).
    let lean_list = call_mcp_raw(&mut server, &ws_a_hex, "schemas_list", json!({}))
        .expect("schemas_list should succeed");
    let rust_list = call_builtin_schemas(&builtin_a, "schemas_list", json!({}))?;
    assert_eq!(lean_list, rust_list, "schemas_list byte-for-byte parity");
    assert!(lean_list.contains("[2 name variants]"), "{lean_list}");
    assert!(lean_list.contains("[tags:"), "{lean_list}");
    assert!(lean_list.contains("[groups:"), "{lean_list}");
    assert!(
        !lean_list.contains(&format!("{id_unnamed:x}")),
        "unnamed open-world entity must not appear"
    );

    for prefix in ["4141", "414100", "4142", "5500"] {
        let lean_show = call_mcp_raw(
            &mut server,
            &ws_a_hex,
            "schemas_show",
            json!({"id": prefix.to_uppercase()}),
        )
        .unwrap_or_else(|e| panic!("schemas_show({prefix}) failed: {e}"));
        let rust_show = call_builtin_schemas(&builtin_a, "schemas_show", json!({"id": prefix}))?;
        assert_eq!(
            lean_show, rust_show,
            "schemas_show({prefix}) byte-for-byte parity"
        );
    }

    // 6. Exact prefix error handling (empty, whitespace, missing, ambiguous).
    let err_empty = call_mcp_raw(&mut server, &ws_a_hex, "schemas_show", json!({"id": "  "}))
        .expect_err("whitespace prefix must fail");
    assert!(err_empty.contains("id prefix is empty"), "{err_empty}");

    let err_missing = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "schemas_show",
        json!({"id": "deadbeef"}),
    )
    .expect_err("missing prefix must fail");
    assert!(
        err_missing.contains("no id matches prefix 'deadbeef'"),
        "{err_missing}"
    );

    let err_ambig = call_mcp_raw(&mut server, &ws_a_hex, "schemas_show", json!({"id": "41"}))
        .expect_err("ambiguous prefix '41' must fail");
    assert!(
        err_ambig.contains("multiple ids match prefix '41'"),
        "{err_ambig}"
    );

    // 7. Workspace B isolation + unread-foundation lag note when unmaintained.
    let id_b = Id::new([0xBB; 16]).unwrap();
    storage.with_store(|store, signer, _rt| {
        let mut frag = Fragment::empty();
        let name_b = frag.put::<UTF8String, _>("WorkspaceBOnly".to_owned());
        frag += entity! { ExclusiveId::force_ref(&id_b) @ metadata::name: name_b };
        // Commit WITHOUT `ensure_downstream` first so Rank9 lags by 1 foundation.
        store
            .commit(schemas_b, signer, frag)
            .map_err(|e| anyhow!("{e:?}"))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok(())
    })?;

    let lean_b_lag = call_mcp_raw(&mut server, &ws_b_hex, "schemas_list", json!({}))
        .expect("lagging schemas_list should succeed with unread note");
    assert!(
        lean_b_lag.contains("1 foundation(s) of role"),
        "expected unread foundation note during Rank9 lag, got: {lean_b_lag}"
    );
    assert!(
        !lean_b_lag.contains("Alpha"),
        "Workspace B must not see Workspace A schemas"
    );

    storage.with_store(|store, signer, runtime| {
        runtime.block_on(faculties::storage::ensure_downstream(
            store, schemas_b, signer,
        ))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok(())
    })?;

    let lean_b = call_mcp_raw(&mut server, &ws_b_hex, "schemas_list", json!({}))
        .expect("maintained schemas_list on B should succeed");
    let rust_b = call_builtin_schemas(&builtin_b, "schemas_list", json!({}))?;
    assert_eq!(lean_b, rust_b, "Workspace B schemas_list parity");
    assert!(lean_b.contains("WorkspaceBOnly"), "{lean_b}");
    assert!(!lean_b.contains("Alpha"), "{lean_b}");

    // 8. Missing blob error check on a dangling name handle.
    let id_dangling = Id::new([0xDD; 16]).unwrap();
    storage.with_store(|store, signer, runtime| {
        let frag = entity! { ExclusiveId::force_ref(&id_dangling) @
            metadata::name: Inline::<Handle<UTF8String>>::new([0xEE; 32]),
        };
        store
            .commit(schemas_b, signer, frag)
            .map_err(|e| anyhow!("{e:?}"))?;
        runtime.block_on(faculties::storage::ensure_downstream(
            store, schemas_b, signer,
        ))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok(())
    })?;

    let err_blob = call_mcp_raw(
        &mut server,
        &ws_b_hex,
        "schemas_show",
        json!({"id": "dddd"}),
    )
    .expect_err("dangling blob handle must fail");
    assert!(
        err_blob.contains("read Schemas name for"),
        "unexpected dangling blob error: {err_blob}"
    );

    Ok(())
}
