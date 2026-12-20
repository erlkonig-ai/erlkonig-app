//! End-to-end byte-for-byte parity test for the FULL zero-JSON ABI v2
//! (`HostBytes`) `Decisions` faculty (`DecisionsV2.lean`, all 7/7 MCP tools:
//! `decisions_propose`, `decisions_factor`, `decisions_resolve`,
//! `decisions_reconcile`, `decisions_list`, `decisions_show`,
//! `decisions_resolve_id`), with ALL 7 built-in Rust `Decisions` tools
//! excluded from `WorkspaceDispatch` (`b246c8b1`).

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
    WorkspaceFacultyRuntime, publish_tool_revision_with_writes, select_workspace_tool_pinned,
    select_workspace_tool_pinned_with_writes,
};
use erlkonig_core::node_store::NodeStore;
use erlkonig_core::paths::Layout;
use erlkonig_core::workspace::Workspace;
use erlkonig_core::workspace_dispatch::WorkspaceDispatch;
use faculties::decisions::{self, Decisions, ListOptions};
use faculties::mcp::{self, Bytes};
use faculties::schemas::decide::{DEFAULT_SCOPE_ID as DECISIONS_SCOPE, RESULT_BENIGN};
use faculties::storage::Storage;
use serde_json::{Value, json};
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::repo::StorageFlush;
use triblespace::prelude::*;

const BLAKE3_SRC: &str = include_str!("../lean/Blake3.lean");
const TRIBLE_ID_SRC: &str = include_str!("../lean/TribleId.lean");
const ATREIDES_SRC: &str = include_str!("../lean/Atreides.lean");
const ATREIDES_HOST_SRC: &str = include_str!("../lean/AtreidesHost.lean");
const DECISIONS_V2_SRC: &str = include_str!("../lean/DecisionsV2.lean");

const PROPOSE_SCHEMA: &str = r#"{"type":"object","properties":{"title":{"type":"string","minLength":1},"context":{"type":"string","minLength":1},"about":{"type":"string"}},"required":["title"],"additionalProperties":false}"#;
const FACTOR_SCHEMA: &str = r#"{"type":"object","properties":{"decision":{"type":"string","minLength":1},"text":{"type":"string","minLength":1},"side":{"type":"string","enum":["pro","con"]}},"required":["decision","text","side"],"additionalProperties":false}"#;
const RESOLVE_SCHEMA: &str = r#"{"type":"object","properties":{"decision":{"type":"string","minLength":1},"outcome":{"type":"string","minLength":1},"result":{"type":"string"},"force":{"type":"boolean","default":false}},"required":["decision","outcome"],"additionalProperties":false}"#;
const LIST_SCHEMA: &str = r#"{"type":"object","properties":{"all":{"type":"boolean","default":false},"forced":{"type":"boolean","default":false}},"additionalProperties":false}"#;
const SHOW_SCHEMA: &str = r#"{"type":"object","properties":{"decision":{"type":"string","minLength":1}},"required":["decision"],"additionalProperties":false}"#;
const RESOLVE_ID_SCHEMA: &str = r#"{"type":"object","properties":{"prefix":{"type":"string","minLength":1}},"required":["prefix"],"additionalProperties":false}"#;

const ALL_SEVEN_DECISIONS_TOOLS: &[&str] = &[
    "decisions_propose",
    "decisions_factor",
    "decisions_resolve",
    "decisions_reconcile",
    "decisions_list",
    "decisions_show",
    "decisions_resolve_id",
];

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

fn call_mcp_text(server: &mut mcp::Server<'_>, workspace: &str, name: &str, args: Value) -> String {
    call_mcp_raw(server, workspace, name, args)
        .unwrap_or_else(|err| panic!("tool {name} unexpectedly failed: {err}"))
}

fn render_builtin_list(ops: &Decisions, opts: ListOptions) -> String {
    let listed = ops.list(opts).unwrap();
    let mut text = String::new();
    let mut emit = |part: faculties::out::Part| {
        if let faculties::out::Part::Text { text: chunk } = part {
            text.push_str(&chunk);
        }
        Ok(())
    };
    let mut out = faculties::out::Out::new(&mut emit);
    decisions::presentation::list(&listed, &mut out).unwrap();
    text
}

fn render_builtin_show(ops: &Decisions, id: &str) -> String {
    let detail = ops.show(id).unwrap();
    let mut text = String::new();
    let mut emit = |part: faculties::out::Part| {
        if let faculties::out::Part::Text { text: chunk } = part {
            text.push_str(&chunk);
        }
        Ok(())
    };
    let mut out = faculties::out::Out::new(&mut emit);
    decisions::presentation::show(&detail, &mut out).unwrap();
    text
}

#[test]
fn full_zero_json_decisions_v2_matches_builtin_byte_for_byte() -> anyhow::Result<()> {
    // 1. Mechanical zero-JSON check across every Lean module in the 5-module stack.
    for (name, src) in [
        ("Blake3.lean", BLAKE3_SRC),
        ("TribleId.lean", TRIBLE_ID_SRC),
        ("Atreides.lean", ATREIDES_SRC),
        ("AtreidesHost.lean", ATREIDES_HOST_SRC),
        ("DecisionsV2.lean", DECISIONS_V2_SRC),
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

    let (faculty_col, sel_col, dec_a, dec_b): (
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
    ) = storage.with_store(|store, signer, _runtime| {
        let fac = store
            .collection("faculty-dec-v2", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let sel = store
            .collection("faculty-dec-v2-sel", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let da = store
            .collection("decisions-a", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let db = store
            .collection("decisions-b", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok((fac, sel, da, db))
    })?;

    // 2. Compile the 5-module zero-JSON DecisionsV2 artifact.
    let tc = LeanToolchain::discover()?;
    let build_dir = dir.path().join("lean-dec-v2-build");
    std::fs::create_dir_all(&build_dir)?;

    let m_blake3 = IntoBlob::<blobencodings::UTF8String>::to_blob(BLAKE3_SRC.to_owned())
        .get_handle()
        .into();
    let m_tid = IntoBlob::<blobencodings::UTF8String>::to_blob(TRIBLE_ID_SRC.to_owned())
        .get_handle()
        .into();
    let m_atr = IntoBlob::<blobencodings::UTF8String>::to_blob(ATREIDES_SRC.to_owned())
        .get_handle()
        .into();
    let m_host = IntoBlob::<blobencodings::UTF8String>::to_blob(ATREIDES_HOST_SRC.to_owned())
        .get_handle()
        .into();
    let m_dec = IntoBlob::<blobencodings::UTF8String>::to_blob(DECISIONS_V2_SRC.to_owned())
        .get_handle()
        .into();

    let spec = LeanBuildSpec {
        entry_module: "DecisionsV2",
        modules: vec![
            LeanModuleSource {
                module_name: "Blake3",
                blob_handle: m_blake3,
            },
            LeanModuleSource {
                module_name: "TribleId",
                blob_handle: m_tid,
            },
            LeanModuleSource {
                module_name: "Atreides",
                blob_handle: m_atr,
            },
            LeanModuleSource {
                module_name: "AtreidesHost",
                blob_handle: m_host,
            },
            LeanModuleSource {
                module_name: "DecisionsV2",
                blob_handle: m_dec,
            },
        ],
        exports: vec![
            FacultyExportSpec::host_bytes("erlkonig_decisions_v2_propose"),
            FacultyExportSpec::host_bytes("erlkonig_decisions_v2_factor"),
            FacultyExportSpec::host_bytes("erlkonig_decisions_v2_resolve"),
            FacultyExportSpec::host_bytes("erlkonig_decisions_v2_reconcile"),
            FacultyExportSpec::host_bytes("erlkonig_decisions_v2_list"),
            FacultyExportSpec::host_bytes("erlkonig_decisions_v2_show"),
            FacultyExportSpec::host_bytes("erlkonig_decisions_v2_resolve_id"),
        ],
    };
    let build_inputs = build_input_resource(&tc.version, &tc.target_triple, &spec)?;
    let compiled = compile_verified_sources(
        &tc,
        build_inputs,
        &spec,
        &[
            ("Blake3", BLAKE3_SRC.to_owned()),
            ("TribleId", TRIBLE_ID_SRC.to_owned()),
            ("Atreides", ATREIDES_SRC.to_owned()),
            ("AtreidesHost", ATREIDES_HOST_SRC.to_owned()),
            ("DecisionsV2", DECISIONS_V2_SRC.to_owned()),
        ],
        &build_dir,
    )?;
    std::fs::remove_dir_all(&build_dir)?;

    let build_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    let tool_defs: Vec<(&str, &str, &str, &str, Vec<Id>)> = vec![
        (
            "decisions_propose",
            "Zero-JSON Lean decisions_propose",
            PROPOSE_SCHEMA,
            "erlkonig_decisions_v2_propose",
            vec![DECISIONS_SCOPE],
        ),
        (
            "decisions_factor",
            "Zero-JSON Lean decisions_factor",
            FACTOR_SCHEMA,
            "erlkonig_decisions_v2_factor",
            vec![DECISIONS_SCOPE],
        ),
        (
            "decisions_resolve",
            "Zero-JSON Lean decisions_resolve",
            RESOLVE_SCHEMA,
            "erlkonig_decisions_v2_resolve",
            vec![DECISIONS_SCOPE],
        ),
        (
            "decisions_reconcile",
            "Zero-JSON Lean decisions_reconcile",
            RESOLVE_SCHEMA,
            "erlkonig_decisions_v2_reconcile",
            vec![DECISIONS_SCOPE],
        ),
        (
            "decisions_list",
            "Zero-JSON Lean decisions_list",
            LIST_SCHEMA,
            "erlkonig_decisions_v2_list",
            vec![],
        ),
        (
            "decisions_show",
            "Zero-JSON Lean decisions_show",
            SHOW_SCHEMA,
            "erlkonig_decisions_v2_show",
            vec![],
        ),
        (
            "decisions_resolve_id",
            "Zero-JSON Lean decisions_resolve_id",
            RESOLVE_ID_SCHEMA,
            "erlkonig_decisions_v2_resolve_id",
            vec![],
        ),
    ];

    for (name, desc, schema, sym, writes) in &tool_defs {
        let rev = publish_tool_revision_with_writes(
            &storage,
            faculty_col,
            name,
            desc,
            schema,
            &[DECISIONS_SCOPE],
            writes,
            sym,
            Some(DECISIONS_V2_SRC.as_bytes()),
            Some(&ArtifactPublish {
                bytes: &compiled.bytes,
                build_input_digest: &build_hex,
                artifact_digest: &art_hex,
                target: HOST_TARGET,
                toolchain: None,
            }),
            &[],
        )?;
        if writes.is_empty() {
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

    let register_ws = |label: &str, dec_col: Collection<blobencodings::SimpleArchive>| -> Id {
        let mut ws = Workspace::new(label);
        ws.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
        ws.routes
            .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
        ws.routes.insert(DECISIONS_SCOPE, dec_col.handle());
        let mut store = NodeStore::open(&layout.default_pile(), signer.clone()).unwrap();
        let view = store.config().unwrap();
        let id = store.put_workspace(&view, &ws).unwrap();
        store.close().unwrap();
        id
    };
    let ws_a = register_ws("dec-v2-a", dec_a);
    let ws_b = register_ws("dec-v2-b", dec_b);
    let ws_a_hex = format!("{ws_a:X}");
    let ws_b_hex = format!("{ws_b:X}");

    let runtime: Arc<dyn LoadedFacultyRuntime> =
        Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
            faculty_col.handle(),
            sel_col.handle(),
        ]));

    let pile_path = layout.default_pile();
    let signer_clone = signer.clone();
    let dispatch = WorkspaceDispatch::with_shared_storage(binding, storage.clone(), move || {
        let mut node = NodeStore::open(&pile_path, signer_clone.clone())?;
        let view = node.config()?;
        node.close()?;
        Ok(view)
    })?
    .with_excluded_builtin_tools(ALL_SEVEN_DECISIONS_TOOLS.iter().copied())
    .with_loaded_faculty_runtime(runtime);

    let mut server = open_session(&dispatch);

    let mut routes_a = BTreeMap::new();
    routes_a.insert(DECISIONS_SCOPE, dec_a.handle());
    let builtin_a = Decisions::with_storage(storage.clone().with_collections(routes_a));

    // 3. Empty list matches built-in byte for byte.
    assert_eq!(
        call_mcp_text(&mut server, &ws_a_hex, "decisions_list", json!({})),
        render_builtin_list(&builtin_a, ListOptions::default())
    );

    // 4. Unknown field rejected via OP_ARG_KEYS.
    let bad_arg = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "decisions_list",
        json!({"bogus": true}),
    )
    .expect_err("unknown field must be rejected");
    assert!(bad_arg.contains("unknown field"), "got: {bad_arg}");

    // 5. Propose Decision 1 (with multiline context & about), add pro + con, test non-forced guard, resolve with `result: "benign"`.
    let about_hex = "112233445566778899aabbccddeeff00";
    let p1 = call_mcp_text(
        &mut server,
        &ws_a_hex,
        "decisions_propose",
        json!({
            "title": "Ship zero-JSON DecisionsV2",
            "context": "Line one of context.\nLine two of context.",
            "about": about_hex
        }),
    );
    let d1 = p1
        .strip_prefix("Proposed decision ")
        .and_then(|s| s.strip_suffix('\n'))
        .expect("propose output format")
        .to_string();
    assert_eq!(d1.len(), 32);

    // Prefix resolution parity.
    let resolved_d1 = call_mcp_text(
        &mut server,
        &ws_a_hex,
        "decisions_resolve_id",
        json!({"prefix": &d1[..8]}),
    );
    assert_eq!(resolved_d1, format!("{d1}\n"));

    // Add pro factor only -> non-forced resolve MUST fail.
    let f1_out = call_mcp_text(
        &mut server,
        &ws_a_hex,
        "decisions_factor",
        json!({"decision": &d1[..8], "side": "pro", "text": "Zero JSON inside Lean"}),
    );
    assert!(f1_out.starts_with("Added pro factor "), "got: {f1_out}");

    let err_no_con = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "decisions_resolve",
        json!({"decision": &d1[..8], "outcome": "Premature resolve"}),
    )
    .expect_err("must refuse non-forced resolve without con");
    assert!(
        err_no_con.contains("cannot resolve without force"),
        "got: {err_no_con}"
    );

    // Add con factor -> resolve with result = "benign" (using derived ATTR_RES_RESULT!).
    let f2_out = call_mcp_text(
        &mut server,
        &ws_a_hex,
        "decisions_factor",
        json!({"decision": &d1[..8], "side": "con", "text": "New ABI v2 module to verify"}),
    );
    assert!(f2_out.starts_with("Added con factor "), "got: {f2_out}");

    let r1_out = call_mcp_text(
        &mut server,
        &ws_a_hex,
        "decisions_resolve",
        json!({
            "decision": &d1[..8],
            "outcome": "Verified byte-for-byte parity.\nSecond line of outcome.",
            "result": "benign"
        }),
    );
    assert!(r1_out.contains(&format!("benign ({RESULT_BENIGN:x})")));

    // 6. Propose Decision 2 -> forced resolve with zero factors.
    let p2 = call_mcp_text(
        &mut server,
        &ws_a_hex,
        "decisions_propose",
        json!({"title": "Urgent forced decision"}),
    );
    let d2 = p2
        .strip_prefix("Proposed decision ")
        .unwrap()
        .trim()
        .to_string();
    let r2_out = call_mcp_text(
        &mut server,
        &ws_a_hex,
        "decisions_resolve",
        json!({
            "decision": d2,
            "outcome": "Forced bypass",
            "force": true
        }),
    );
    assert!(r2_out.contains("Resolution is explicitly forced"));

    // 7. Propose Decision 3, create a concurrent divergent FORK directly via built-in Rust API,
    //    verify `decisions_show` + `decisions_list` match built-in byte-for-byte on FORKED,
    //    then reconcile via zero-JSON Lean `decisions_reconcile`!
    let p3 = call_mcp_text(
        &mut server,
        &ws_a_hex,
        "decisions_propose",
        json!({"title": "Concurrent fork test"}),
    );
    let d3 = p3
        .strip_prefix("Proposed decision ")
        .unwrap()
        .trim()
        .to_string();
    call_mcp_text(
        &mut server,
        &ws_a_hex,
        "decisions_factor",
        json!({"decision": d3, "side": "pro", "text": "Fast"}),
    );
    call_mcp_text(
        &mut server,
        &ws_a_hex,
        "decisions_factor",
        json!({"decision": d3, "side": "con", "text": "Complex"}),
    );

    // Commit two divergent concurrent heads using built-in Rust `decisions::resolution_fragment`.
    let d3_id = Id::from_hex(&d3).unwrap();
    let d3_detail = builtin_a.show(&d3).unwrap();
    let ev_ids: Vec<Id> = d3_detail.factors.iter().map(|f| f.record.id).collect();
    storage.with_store(|store, signer, runtime| {
        let now = faculties::clock::point_now()?;
        let (f1, _) = decisions::resolution_fragment(
            d3_id,
            "Head A",
            Some(RESULT_BENIGN),
            false,
            &ev_ids,
            &[],
            now,
        )?;
        let (f2, _) =
            decisions::resolution_fragment(d3_id, "Head B", None, false, &ev_ids, &[], now)?;
        store.commit(dec_a, signer, f1)?;
        store.commit(dec_a, signer, f2)?;
        runtime.block_on(faculties::storage::ensure_downstream(store, dec_a, signer))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok(())
    })?;

    // Byte-for-byte parity while d3 is FORKED!
    assert_eq!(
        call_mcp_text(
            &mut server,
            &ws_a_hex,
            "decisions_show",
            json!({"decision": d3})
        ),
        render_builtin_show(&builtin_a, &d3),
        "decisions_show mismatch on FORKED decision"
    );
    assert_eq!(
        call_mcp_text(&mut server, &ws_a_hex, "decisions_list", json!({})),
        render_builtin_list(&builtin_a, ListOptions::default()),
        "decisions_list (default) mismatch on FORKED decision"
    );

    // Reconcile the fork via zero-JSON Lean!
    let rec_out = call_mcp_text(
        &mut server,
        &ws_a_hex,
        "decisions_reconcile",
        json!({
            "decision": d3,
            "outcome": "Reconciled cleanly in ABI v2",
            "result": "benign"
        }),
    );
    assert!(rec_out.starts_with(&format!("Reconciled 2 resolution heads for {d3} at ")));

    // 8. Exact byte-for-byte parity across ALL list modes and ALL show calls!
    for (args, opts, label) in [
        (json!({}), ListOptions::default(), "default"),
        (
            json!({"all": true}),
            ListOptions {
                all: true,
                forced: false,
            },
            "all",
        ),
        (
            json!({"forced": true}),
            ListOptions {
                all: false,
                forced: true,
            },
            "forced",
        ),
    ] {
        assert_eq!(
            call_mcp_text(&mut server, &ws_a_hex, "decisions_list", args),
            render_builtin_list(&builtin_a, opts),
            "decisions_list ({label}) byte-for-byte mismatch"
        );
    }

    for dec_id in [&d1, &d2, &d3] {
        assert_eq!(
            call_mcp_text(
                &mut server,
                &ws_a_hex,
                "decisions_show",
                json!({"decision": dec_id})
            ),
            render_builtin_show(&builtin_a, dec_id),
            "decisions_show mismatch on {dec_id}"
        );
    }

    // 9. Workspace B isolation: empty list & prefix refusal.
    assert_eq!(
        call_mcp_text(&mut server, &ws_b_hex, "decisions_list", json!({})),
        "(no decisions)\n"
    );
    assert!(
        call_mcp_raw(
            &mut server,
            &ws_b_hex,
            "decisions_resolve_id",
            json!({"prefix": &d1[..8]})
        )
        .is_err()
    );

    Ok(())
}
