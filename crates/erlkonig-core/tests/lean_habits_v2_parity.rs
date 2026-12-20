//! End-to-end byte-for-byte parity test for the FULL zero-JSON ABI v2
//! (`HostBytes`) `Habits` faculty (`HabitsV2.lean`, all 8/8 MCP tools:
//! `habit_add`, `habit_list`, `habit_due`, `habit_show`, `habit_done`,
//! `habit_pause`, `habit_resume`, `habit_check`), with ALL 8 built-in Rust
//! `Habits` tools excluded from `WorkspaceDispatch` (`b246c8b1`).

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
use faculties::relations::{self, Relations};
use faculties::schemas::habit::{self, DEFAULT_SCOPE_ID as HABIT_SCOPE};
use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS_SCOPE;
use faculties::storage::Storage;
use serde_json::{Value, json};
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::prelude::*;

const BLAKE3_SRC: &str = include_str!("../lean/Blake3.lean");
const TRIBLE_ID_SRC: &str = include_str!("../lean/TribleId.lean");
const ATREIDES_SRC: &str = include_str!("../lean/Atreides.lean");
const ATREIDES_HOST_SRC: &str = include_str!("../lean/AtreidesHost.lean");
const HABITS_V2_SRC: &str = include_str!("../lean/HabitsV2.lean");

const ADD_SCHEMA: &str = r#"{"type":"object","properties":{"label":{"type":"string","minLength":1},"when":{"type":"string","minLength":1},"nudge":{"type":"string","minLength":1},"script":{"type":"string"},"script_file_id":{"type":"string"},"script_path":{"type":"string"},"supersedes":{"type":"array","items":{"type":"string"}},"personas":{"type":"array","items":{"type":"string"}}},"required":["label","when","nudge"],"additionalProperties":false}"#;
const LIST_SCHEMA: &str = r#"{"type":"object","properties":{"evaluate_conditions":{"type":"boolean","default":false}},"additionalProperties":false}"#;
const EMPTY_SCHEMA: &str = r#"{"type":"object","properties":{},"additionalProperties":false}"#;
const HABIT_SEL_SCHEMA: &str = r#"{"type":"object","properties":{"habit":{"type":"string","minLength":1}},"required":["habit"],"additionalProperties":false}"#;

const ALL_EIGHT_HABIT_TOOLS: &[&str] = &[
    "habit_add",
    "habit_list",
    "habit_due",
    "habit_show",
    "habit_done",
    "habit_pause",
    "habit_resume",
    "habit_check",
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

fn call_builtin_habits_mcp(storage: Storage, name: &str, args: Value) -> String {
    let fac = faculties::habits::mcp::Habits::with_storage(storage);
    let mut text = String::new();
    let mut notes = Vec::new();
    let mut emit = |part: faculties::out::Part| {
        match part {
            faculties::out::Part::Text { text: chunk } => text.push_str(&chunk),
            faculties::out::Part::Note { text: note } => notes.push(note),
            _ => {}
        }
        Ok(())
    };
    let mut out = faculties::out::Out::new(&mut emit);
    fac.call(name, Bytes::from(args.to_string().into_bytes()), &mut out)
        .unwrap_or_else(|err| panic!("builtin {name} failed: {err}"));
    let mut combined = String::new();
    for note in notes {
        combined.push_str("note: ");
        combined.push_str(&note);
        combined.push('\n');
    }
    combined.push_str(&text);
    combined
}

#[test]
fn full_zero_json_habits_v2_matches_builtin_byte_for_byte() -> anyhow::Result<()> {
    // 1. Mechanical zero-JSON check across every Lean module in the 5-module stack.
    for (name, src) in [
        ("Blake3.lean", BLAKE3_SRC),
        ("TribleId.lean", TRIBLE_ID_SRC),
        ("Atreides.lean", ATREIDES_SRC),
        ("AtreidesHost.lean", ATREIDES_HOST_SRC),
        ("HabitsV2.lean", HABITS_V2_SRC),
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

    let (faculty_col, sel_col, hab_a, hab_b, rel_a): (
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
    ) = storage.with_store(|store, signer, _runtime| {
        let fac = store
            .collection("faculty-hab-v2", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let sel = store
            .collection("faculty-hab-v2-sel", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let ha = store
            .collection("habits-a", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let hb = store
            .collection("habits-b", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let ra = store
            .collection("relations-a", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok((fac, sel, ha, hb, ra))
    })?;

    // Seed one Relations person ("liora-dikap-nufuh" with alias "Dikap") in Workspace A.
    let mut rel_routes = BTreeMap::new();
    rel_routes.insert(RELATIONS_SCOPE, rel_a.handle());
    let rel_ops = Relations::with_storage(storage.clone().with_collections(rel_routes));
    let dikap_person_id = rel_ops
        .add(
            relations::ProfileInput {
                label: "liora-dikap-nufuh".into(),
                aliases: vec!["Dikap".into()],
                ..Default::default()
            },
            None,
            &[],
        )?
        .value
        .person;

    // 2. Compile the 5-module zero-JSON HabitsV2 artifact.
    let tc = LeanToolchain::discover()?;
    let build_dir = dir.path().join("lean-hab-v2-build");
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
    let m_hab = IntoBlob::<blobencodings::UTF8String>::to_blob(HABITS_V2_SRC.to_owned())
        .get_handle()
        .into();

    let spec = LeanBuildSpec {
        entry_module: "HabitsV2",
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
                module_name: "HabitsV2",
                blob_handle: m_hab,
            },
        ],
        exports: vec![
            FacultyExportSpec::host_bytes("erlkonig_habit_v2_add"),
            FacultyExportSpec::host_bytes("erlkonig_habit_v2_list"),
            FacultyExportSpec::host_bytes("erlkonig_habit_v2_due"),
            FacultyExportSpec::host_bytes("erlkonig_habit_v2_show"),
            FacultyExportSpec::host_bytes("erlkonig_habit_v2_done"),
            FacultyExportSpec::host_bytes("erlkonig_habit_v2_pause"),
            FacultyExportSpec::host_bytes("erlkonig_habit_v2_resume"),
            FacultyExportSpec::host_bytes("erlkonig_habit_v2_check"),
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
            ("HabitsV2", HABITS_V2_SRC.to_owned()),
        ],
        &build_dir,
    )?;
    std::fs::remove_dir_all(&build_dir)?;

    let build_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    let tool_defs: Vec<(&str, &str, &str, &str, Vec<Id>, Vec<Id>)> = vec![
        (
            "habit_add",
            "Zero-JSON Lean habit_add",
            ADD_SCHEMA,
            "erlkonig_habit_v2_add",
            vec![RELATIONS_SCOPE],
            vec![HABIT_SCOPE],
        ),
        (
            "habit_list",
            "Zero-JSON Lean habit_list",
            LIST_SCHEMA,
            "erlkonig_habit_v2_list",
            vec![],
            vec![],
        ),
        (
            "habit_due",
            "Zero-JSON Lean habit_due",
            EMPTY_SCHEMA,
            "erlkonig_habit_v2_due",
            vec![],
            vec![],
        ),
        (
            "habit_show",
            "Zero-JSON Lean habit_show",
            HABIT_SEL_SCHEMA,
            "erlkonig_habit_v2_show",
            vec![],
            vec![],
        ),
        (
            "habit_done",
            "Zero-JSON Lean habit_done",
            HABIT_SEL_SCHEMA,
            "erlkonig_habit_v2_done",
            vec![],
            vec![HABIT_SCOPE],
        ),
        (
            "habit_pause",
            "Zero-JSON Lean habit_pause",
            HABIT_SEL_SCHEMA,
            "erlkonig_habit_v2_pause",
            vec![],
            vec![HABIT_SCOPE],
        ),
        (
            "habit_resume",
            "Zero-JSON Lean habit_resume",
            HABIT_SEL_SCHEMA,
            "erlkonig_habit_v2_resume",
            vec![],
            vec![HABIT_SCOPE],
        ),
        (
            "habit_check",
            "Zero-JSON Lean habit_check",
            EMPTY_SCHEMA,
            "erlkonig_habit_v2_check",
            vec![],
            vec![],
        ),
    ];

    for (name, desc, schema, sym, opt_roles, writes) in &tool_defs {
        let rev = publish_tool_revision_with_roles(
            &storage,
            faculty_col,
            name,
            desc,
            schema,
            &[HABIT_SCOPE],
            opt_roles,
            writes,
            sym,
            Some(HABITS_V2_SRC.as_bytes()),
            Some(&ArtifactPublish {
                bytes: &compiled.bytes,
                build_input_digest: &build_hex,
                artifact_digest: &art_hex,
                target: HOST_TARGET,
                toolchain: None,
            }),
            &[],
        )?;
        if opt_roles.is_empty() && writes.is_empty() {
            select_workspace_tool_pinned(&storage, sel_col, name, rev, &build_hex, &art_hex, &[])?;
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

    let register_ws = |label: &str,
                       hab_col: Collection<blobencodings::SimpleArchive>,
                       rel_opt: Option<Collection<blobencodings::SimpleArchive>>|
     -> Id {
        let mut ws = Workspace::new(label);
        ws.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
        ws.routes
            .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
        ws.routes.insert(HABIT_SCOPE, hab_col.handle());
        if let Some(rc) = rel_opt {
            ws.routes.insert(RELATIONS_SCOPE, rc.handle());
        }
        let mut store = NodeStore::open(&layout.default_pile(), signer.clone()).unwrap();
        let view = store.config().unwrap();
        let id = store.put_workspace(&view, &ws).unwrap();
        store.close().unwrap();
        id
    };
    let ws_a = register_ws("hab-v2-a", hab_a, Some(rel_a));
    let ws_b = register_ws("hab-v2-b", hab_b, None);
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
    .with_excluded_builtin_tools(ALL_EIGHT_HABIT_TOOLS.iter().copied())
    .with_loaded_faculty_runtime(runtime);

    let mut server = open_session(&dispatch);

    let mut routes_a = BTreeMap::new();
    routes_a.insert(HABIT_SCOPE, hab_a.handle());
    routes_a.insert(RELATIONS_SCOPE, rel_a.handle());
    let builtin_storage_a = storage.clone().with_collections(routes_a);

    // 3. Empty workspace exact parity: list, due, check.
    assert_eq!(
        call_mcp_text(&mut server, &ws_a_hex, "habit_list", json!({})),
        call_builtin_habits_mcp(builtin_storage_a.clone(), "habit_list", json!({}))
    );
    assert_eq!(
        call_mcp_text(&mut server, &ws_a_hex, "habit_due", json!({})),
        call_builtin_habits_mcp(builtin_storage_a.clone(), "habit_due", json!({}))
    );
    assert_eq!(
        call_mcp_text(&mut server, &ws_a_hex, "habit_check", json!({})),
        call_builtin_habits_mcp(builtin_storage_a.clone(), "habit_check", json!({}))
    );

    // 4. Unknown arg rejected via OP_ARG_KEYS.
    let bad_arg = call_mcp_raw(&mut server, &ws_a_hex, "habit_due", json!({"bogus": true}))
        .expect_err("unknown field must be rejected");
    assert!(bad_arg.contains("unknown field"), "got: {bad_arg}");

    // 5. Add habit 1 ("stretch", every 24h) targeting persona alias "Dikap" via optional Relations!
    let add1 = call_mcp_text(
        &mut server,
        &ws_a_hex,
        "habit_add",
        json!({
            "label": "stretch",
            "when": "every 24h",
            "nudge": "Stand up and stretch.",
            "personas": ["Dikap"]
        }),
    );
    assert!(
        add1.contains(&format!("{dikap_person_id:x}")),
        "habit_add must resolve alias Dikap -> {dikap_person_id:x}, got:\n{add1}"
    );
    let h1_id = add1
        .split('[')
        .nth(1)
        .and_then(|s| s.split(']').next())
        .unwrap()
        .to_string();
    assert_eq!(h1_id.len(), 32);

    // Idempotent duplicate add!
    let dup1 = call_mcp_text(
        &mut server,
        &ws_a_hex,
        "habit_add",
        json!({
            "label": "stretch",
            "when": "every 24h",
            "nudge": "Stand up and stretch.",
            "personas": ["Dikap"]
        }),
    );
    assert!(dup1.starts_with(&format!("Habit already present [{h1_id}]")));

    // 6. Add habit 2 with carried script + check script-agreement guard!
    let bad_script = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "habit_add",
        json!({
            "label": "bad-script",
            "when": "when @script --due",
            "nudge": "missing script"
        }),
    )
    .expect_err("missing script must fail");
    assert!(
        bad_script.contains("carries no script"),
        "got: {bad_script}"
    );

    let add2 = call_mcp_text(
        &mut server,
        &ws_a_hex,
        "habit_add",
        json!({
            "label": "audit-script",
            "when": "when @script --due",
            "nudge": "Run the audit script.",
            "script": "#!/bin/sh\nexit 0\n"
        }),
    );
    assert!(add2.contains("carried in the pile"), "got: {add2}");

    // 7. Supersede habit 1 with a revised cooldown (every 12h), verifying supersession + history show!
    let add1_v2 = call_mcp_text(
        &mut server,
        &ws_a_hex,
        "habit_add",
        json!({
            "label": "stretch",
            "when": "every 12h",
            "nudge": "Stretch twice a day.",
            "supersedes": [&h1_id[..8]]
        }),
    );
    assert!(add1_v2.contains(&format!("supersedes [{h1_id}]")));
    let h1_v2_id = add1_v2
        .split('[')
        .nth(1)
        .and_then(|s| s.split(']').next())
        .unwrap()
        .to_string();

    // Pause `audit-script` (so `habit_due` evaluates cleanly on pure `every 12h` habit!),
    // verify idempotent pause, verify `habit_due` shows `stretch`, mark `stretch` done,
    // verify `habit_due` cools down to `"nothing due\n"`!
    let pause_out = call_mcp_text(
        &mut server,
        &ws_a_hex,
        "habit_pause",
        json!({"habit": "audit-script"}),
    );
    assert!(pause_out.starts_with("paused audit-script ["));
    let pause_again = call_mcp_text(
        &mut server,
        &ws_a_hex,
        "habit_pause",
        json!({"habit": "audit-script"}),
    );
    assert_eq!(pause_again, "audit-script already paused\n");

    assert_eq!(
        call_mcp_text(&mut server, &ws_a_hex, "habit_due", json!({})),
        call_builtin_habits_mcp(builtin_storage_a.clone(), "habit_due", json!({})),
        "habit_due mismatch while stretch is due"
    );

    let done_out = call_mcp_text(
        &mut server,
        &ws_a_hex,
        "habit_done",
        json!({"habit": "stretch"}),
    );
    assert!(done_out.starts_with("done stretch ["));

    assert_eq!(
        call_mcp_text(&mut server, &ws_a_hex, "habit_due", json!({})),
        "nothing due\n"
    );

    // 8. Inject a waiting completion for an unknown habit ID to test `habit_check` OP_EMIT_NOTE parity!
    let ghost_id = Id::from_hex("AABBCCDDEEFF00112233445566778899").unwrap();
    let now = faculties::clock::point_now()?;
    let ghost_done = triblespace::prelude::entity! {
        metadata::tag: habit::KIND_DONE_ID,
        habit::attrs::of: ghost_id,
        metadata::created_at: now,
    };
    storage.with_store(|store, signer, runtime| {
        store.commit(hab_a, signer, ghost_done)?;
        runtime.block_on(faculties::storage::ensure_downstream(store, hab_a, signer))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok(())
    })?;

    // 9. Exact byte-for-byte parity across list (passive + evaluated), due, show (live + superseded + scripted), and check (incl. notes)!
    assert_eq!(
        call_mcp_text(&mut server, &ws_a_hex, "habit_list", json!({})),
        call_builtin_habits_mcp(builtin_storage_a.clone(), "habit_list", json!({})),
        "habit_list (passive) byte-for-byte mismatch"
    );
    assert_eq!(
        call_mcp_text(
            &mut server,
            &ws_a_hex,
            "habit_list",
            json!({"evaluate_conditions": true})
        ),
        call_builtin_habits_mcp(
            builtin_storage_a.clone(),
            "habit_list",
            json!({"evaluate_conditions": true})
        ),
        "habit_list (evaluated) byte-for-byte mismatch"
    );
    assert_eq!(
        call_mcp_text(&mut server, &ws_a_hex, "habit_due", json!({})),
        call_builtin_habits_mcp(builtin_storage_a.clone(), "habit_due", json!({})),
        "habit_due (cooling) byte-for-byte mismatch"
    );
    for sel in [
        "stretch".to_string(),
        h1_id.clone(),
        h1_v2_id.clone(),
        "audit-script".to_string(),
    ] {
        assert_eq!(
            call_mcp_text(&mut server, &ws_a_hex, "habit_show", json!({"habit": sel})),
            call_builtin_habits_mcp(
                builtin_storage_a.clone(),
                "habit_show",
                json!({"habit": sel})
            ),
            "habit_show byte-for-byte mismatch for {sel}"
        );
    }
    assert_eq!(
        call_mcp_text(&mut server, &ws_a_hex, "habit_check", json!({})),
        call_builtin_habits_mcp(builtin_storage_a.clone(), "habit_check", json!({})),
        "habit_check (with note) byte-for-byte mismatch"
    );

    // Resume `audit-script` cleanly via ABI v2.
    let res_out = call_mcp_text(
        &mut server,
        &ws_a_hex,
        "habit_resume",
        json!({"habit": "audit-script"}),
    );
    assert!(res_out.starts_with("active audit-script ["));

    // 10. Workspace B isolation (no Relations mounted -> alias persona refused, empty list).
    assert_eq!(
        call_mcp_text(&mut server, &ws_b_hex, "habit_list", json!({})),
        "no habits yet\n"
    );
    let no_rel_err = call_mcp_raw(
        &mut server,
        &ws_b_hex,
        "habit_add",
        json!({
            "label": "solo",
            "when": "every 1h",
            "nudge": "ping",
            "personas": ["Dikap"]
        }),
    )
    .expect_err("alias persona without Relations must fail");
    assert!(
        no_rel_err.contains("Relations is not mounted"),
        "got: {no_rel_err}"
    );

    Ok(())
}
