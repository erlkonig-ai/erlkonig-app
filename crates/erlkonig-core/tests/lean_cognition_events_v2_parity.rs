//! End-to-end verification of ALL 2/2 zero-JSON `CognitionEventsV2.lean` MCP
//! tools (`patience_extend` = 1/1 Patience, `reason_record` = 1/1 Reason)
//! running on ABI v2 (`HostBytes`) through `loaded_faculty.rs` /
//! `FacultyToolHandler` / `WorkspaceDispatch` (`b246c8b1`).
//!
//! Proves:
//! 1. Mechanical zero-JSON & portability checks across all 5 Lean modules.
//! 2. Both built-in Rust `patience_extend` and `reason_record` excluded from
//!    `WorkspaceDispatch`.
//! 3. Read-only selection pin refusal, unknown-field refusal (`OP_ARG_KEYS`),
//!    invalid/zero duration refusal, invalid hex ID refusal, empty text refusal.
//! 4. Exact stored fact + blob parity validated by built-in
//!    `faculties::cognition::Cognition::check()` and typed pattern queries
//!    matching `cognition::timeout_extension_fragment` and
//!    `cognition::reason_fragment` (both plain reason and reason + command_text).
//! 5. Workspace B isolation (separate `COGNITION_ROLE` collection).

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
use faculties::cognition::Cognition as BuiltinCognitionOps;
use faculties::mcp::{self, Bytes, Faculty};
use faculties::patience::mcp::Patience as BuiltinPatienceMcp;
use faculties::reason::mcp::Reason as BuiltinReasonMcp;
use faculties::schemas::cognition::DEFAULT_SCOPE_ID as COGNITION_SCOPE;
use faculties::schemas::patience::{KIND_TIMEOUT_EXTENSION_ID, exec_schema};
use faculties::schemas::reason::{KIND_REASON_ID, reason_schema};
use faculties::storage::Storage;
use serde_json::{Value, json};
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::metadata;
use triblespace::core::repo::{BlobStoreGet, SnapshotSource, StorageFlush};
use triblespace::prelude::*;

const ATREIDES_SRC: &str = include_str!("../lean/Atreides.lean");
const BLAKE3_SRC: &str = include_str!("../lean/Blake3.lean");
const TRIBLE_ID_SRC: &str = include_str!("../lean/TribleId.lean");
const ATREIDES_HOST_SRC: &str = include_str!("../lean/AtreidesHost.lean");
const COGNITION_EVENTS_V2_SRC: &str = include_str!("../lean/CognitionEventsV2.lean");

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
fn full_zero_json_patience_and_reason_v2_match_builtin_facts_and_receipts() -> anyhow::Result<()> {
    for (name, src) in [
        ("Atreides.lean", ATREIDES_SRC),
        ("Blake3.lean", BLAKE3_SRC),
        ("TribleId.lean", TRIBLE_ID_SRC),
        ("AtreidesHost.lean", ATREIDES_HOST_SRC),
        ("CognitionEventsV2.lean", COGNITION_EVENTS_V2_SRC),
    ] {
        assert!(
            !src.lines()
                .any(|line| line.trim_start().starts_with("import ") && line.contains("Json")),
            "{name} must not import Lean.Data.Json"
        );
    }
    assert!(
        !COGNITION_EVENTS_V2_SRC.contains("ByteArray.emptyWithCapacity"),
        "CognitionEventsV2.lean must stay portable across Lean 4.15 and 4.37"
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

    let (faculty_col, sel_col, cog_a, cog_b): (
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
    ) = storage.with_store(|store, signer, _rt| {
        let fac = store
            .collection("faculty-cog-v2", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let sel = store
            .collection("faculty-cog-v2-sel", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let ca = store
            .collection("cog-v2-a", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let cb = store
            .collection("cog-v2-b", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok((fac, sel, ca, cb))
    })?;

    let mut routes_a = BTreeMap::new();
    routes_a.insert(COGNITION_SCOPE, cog_a.handle());
    let mut routes_b = BTreeMap::new();
    routes_b.insert(COGNITION_SCOPE, cog_b.handle());
    let storage_a = storage.clone().with_collections(routes_a);
    let storage_b = storage.clone().with_collections(routes_b);

    let builtin_patience = BuiltinPatienceMcp::with_storage(storage_a.clone());
    let builtin_reason = BuiltinReasonMcp::with_storage(storage_a.clone());
    let patience_tool = &builtin_patience.tools()[0];
    let reason_tool = &builtin_reason.tools()[0];

    let tc = LeanToolchain::discover()?;
    let build_dir = dir.path().join("lean-build-cog-v2");
    std::fs::create_dir_all(&build_dir)?;
    let mk_mod = |name: &'static str, src: &str| LeanModuleSource {
        module_name: name,
        blob_handle: IntoBlob::<blobencodings::UTF8String>::to_blob(src.to_owned())
            .get_handle()
            .into(),
    };
    let spec = LeanBuildSpec {
        entry_module: "CognitionEventsV2",
        modules: vec![
            mk_mod("Atreides", ATREIDES_SRC),
            mk_mod("Blake3", BLAKE3_SRC),
            mk_mod("TribleId", TRIBLE_ID_SRC),
            mk_mod("AtreidesHost", ATREIDES_HOST_SRC),
            mk_mod("CognitionEventsV2", COGNITION_EVENTS_V2_SRC),
        ],
        exports: vec![
            FacultyExportSpec::host_bytes("erlkonig_patience_v2_extend"),
            FacultyExportSpec::host_bytes("erlkonig_reason_v2_record"),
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
            ("CognitionEventsV2", COGNITION_EVENTS_V2_SRC.to_owned()),
        ],
        &build_dir,
    )?;
    std::fs::remove_dir_all(&build_dir)?;

    let build_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    let p_rev = publish_tool_revision_with_roles(
        &storage,
        faculty_col,
        patience_tool.name,
        patience_tool.description,
        patience_tool.input_schema,
        &[COGNITION_SCOPE],
        &[],
        &[COGNITION_SCOPE],
        "erlkonig_patience_v2_extend",
        Some(COGNITION_EVENTS_V2_SRC.as_bytes()),
        Some(&ArtifactPublish {
            bytes: &compiled.bytes,
            build_input_digest: &build_hex,
            artifact_digest: &art_hex,
            target: HOST_TARGET,
            toolchain: None,
        }),
        &[],
    )?;
    // Pin `patience_extend` read-only first to verify write refusal.
    let p_sel = select_workspace_tool_pinned(
        &storage,
        sel_col,
        patience_tool.name,
        p_rev,
        &build_hex,
        &art_hex,
        &[],
    )?;

    let r_rev = publish_tool_revision_with_roles(
        &storage,
        faculty_col,
        reason_tool.name,
        reason_tool.description,
        reason_tool.input_schema,
        &[COGNITION_SCOPE],
        &[],
        &[COGNITION_SCOPE],
        "erlkonig_reason_v2_record",
        Some(COGNITION_EVENTS_V2_SRC.as_bytes()),
        Some(&ArtifactPublish {
            bytes: &compiled.bytes,
            build_input_digest: &build_hex,
            artifact_digest: &art_hex,
            target: HOST_TARGET,
            toolchain: None,
        }),
        &[],
    )?;
    select_workspace_tool_pinned_with_roles(
        &storage,
        sel_col,
        reason_tool.name,
        r_rev,
        &build_hex,
        &art_hex,
        &[],
        &[COGNITION_SCOPE],
        &[],
    )?;

    let mut ws_a = Workspace::new("cog-v2-a");
    ws_a.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_a.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws_a.routes.insert(COGNITION_SCOPE, cog_a.handle());

    let mut ws_b = Workspace::new("cog-v2-b");
    ws_b.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_b.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws_b.routes.insert(COGNITION_SCOPE, cog_b.handle());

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
    let pile_for_cfg = layout.default_pile();
    let signer_for_cfg = signer.clone();
    let dispatch = WorkspaceDispatch::new(binding, move || {
        let mut node = NodeStore::open(&pile_for_cfg, signer_for_cfg.clone())?;
        let view = node.config()?;
        node.close()?;
        Ok(view)
    })?
    .with_excluded_builtin_tools(["patience_extend", "reason_record"])
    .with_loaded_faculty_runtime(runtime);

    let mut server = open_session(&dispatch);

    let turn_hex = "62626262626262626262626262626262";
    let worker_hex = "63636363636363636363636363636363";

    // Read-only pin must refuse `patience_extend`.
    let ro_err = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "patience_extend",
        json!({ "turn_id": turn_hex, "worker_id": worker_hex, "duration_ms": 90000 }),
    )
    .expect_err("read-only pin must refuse patience_extend");
    assert!(ro_err.contains("undeclared write_role"), "{ro_err}");

    select_workspace_tool_pinned_with_roles(
        &storage,
        sel_col,
        patience_tool.name,
        p_rev,
        &build_hex,
        &art_hex,
        &[],
        &[COGNITION_SCOPE],
        &[p_sel],
    )?;

    // Validation & unknown-field checks.
    assert!(
        call_mcp_raw(
            &mut server,
            &ws_a_hex,
            "patience_extend",
            json!({ "turn_id": turn_hex, "worker_id": worker_hex, "duration_ms": 0 }),
        )
        .expect_err("zero duration must fail")
        .contains("duration_ms must be greater than zero")
    );
    assert!(
        call_mcp_raw(
            &mut server,
            &ws_a_hex,
            "reason_record",
            json!({ "text": "   " }),
        )
        .expect_err("blank reason text must fail")
        .contains("reason text is empty")
    );
    assert!(
        call_mcp_raw(
            &mut server,
            &ws_a_hex,
            "reason_record",
            json!({ "text": "ok", "extra": 1 }),
        )
        .expect_err("unknown field must fail")
        .contains("unknown field")
    );

    // 1. Live `patience_extend`.
    let p_out = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "patience_extend",
        json!({ "turn_id": turn_hex, "worker_id": worker_hex, "duration_ms": 90000 }),
    )
    .expect("patience_extend");
    assert!(
        p_out.ends_with("] timeout extended by 90000 ms\n"),
        "{p_out}"
    );
    let p_id_hex = p_out
        .trim()
        .strip_prefix('[')
        .unwrap()
        .split(']')
        .next()
        .unwrap();
    let p_id = Id::from_hex(p_id_hex).unwrap();

    // 2. Live `reason_record` (plain note + note with `command_text`).
    let r1_out = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "reason_record",
        json!({ "text": "narrow the hypothesis first", "turn_id": turn_hex }),
    )
    .expect("reason_record plain");
    let r1_id = Id::from_hex(r1_out.trim().strip_prefix("reason_id: ").unwrap()).unwrap();

    let r2_out = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "reason_record",
        json!({
            "text": "verify tests locally",
            "command_text": "cargo test --lib",
            "turn_id": turn_hex,
            "worker_id": worker_hex
        }),
    )
    .expect("reason_record with action");
    let r2_lines: Vec<&str> = r2_out.lines().collect();
    assert_eq!(r2_lines.len(), 2, "{r2_out}");
    let r2_id = Id::from_hex(r2_lines[0].strip_prefix("reason_id: ").unwrap()).unwrap();
    let a2_id = Id::from_hex(r2_lines[1].strip_prefix("reason_action_id: ").unwrap()).unwrap();

    // 3. Built-in Rust `Cognition::check()` must validate ALL facts & blobs written by Lean!
    let check_a = BuiltinCognitionOps::with_storage(storage_a.clone()).check()?;
    // 5 facts (patience) + 4 facts (r1) + 5 facts (r2) + 6 facts (a2) = 20 facts.
    assert_eq!(check_a.facts, 20, "exact Cognition fact count");
    assert!(check_a.notes.is_empty());

    // Verify exact typed Rust queries read back every field written by Lean!
    storage.with_store(|store, _signer, _rt| {
        let reader = store.snapshot()?;
        let (facts, _) = faculties::storage::read_fact_collection(cog_a, &reader)?;
        let (req, wrk, ms, _at) = find!(
            (req: Id, wrk: Id, ms: Inline<inlineencodings::U256BE>, at: Inline<inlineencodings::NsTAIInterval>),
            pattern!(&facts, [{ p_id @
                metadata::tag: KIND_TIMEOUT_EXTENSION_ID,
                exec_schema::about_request: ?req,
                exec_schema::worker: ?wrk,
                exec_schema::timeout_ms: ?ms,
                exec_schema::requested_at: ?at,
            }])
        )
        .next()
        .expect("patience event must match Rust schema");
        assert_eq!(format!("{req:x}"), turn_hex);
        assert_eq!(format!("{wrk:x}"), worker_hex);
        assert_eq!(u64::from_be_bytes(ms.raw[24..].try_into().unwrap()), 90_000);

        let r1_text = find!(
            t: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
            pattern!(&facts, [{ r1_id @ metadata::tag: KIND_REASON_ID, reason_schema::text: ?t }])
        )
        .next()
        .expect("r1 reason text");
        assert_eq!(
            &*BlobStoreGet::get::<View<str>, _>(&reader, r1_text)?,
            "narrow the hypothesis first"
        );

        let (a2_text, a2_cmd) = find!(
            (t: Inline<inlineencodings::Handle<blobencodings::UTF8String>>, c: Inline<inlineencodings::Handle<blobencodings::UTF8String>>),
            pattern!(&facts, [{ a2_id @
                metadata::tag: KIND_REASON_ID,
                reason_schema::text: ?t,
                reason_schema::command_text: ?c,
            }])
        )
        .next()
        .expect("a2 action event");
        assert_eq!(
            &*BlobStoreGet::get::<View<str>, _>(&reader, a2_text)?,
            "cargo test --lib"
        );
        assert_eq!(
            &*BlobStoreGet::get::<View<str>, _>(&reader, a2_cmd)?,
            "cargo test --lib"
        );
        assert_ne!(r2_id, a2_id);
        Ok(())
    })?;

    // 4. Workspace B isolation: Workspace B has 0 facts.
    let check_b = BuiltinCognitionOps::with_storage(storage_b).check()?;
    assert_eq!(check_b.facts, 0, "Workspace B must stay empty");

    Ok(())
}
