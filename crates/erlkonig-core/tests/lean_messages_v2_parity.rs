//! End-to-end verification of ALL 4/4 zero-JSON `MessagesV2.lean` MCP tools
//! (`message_send`, `message_list`, `message_ack`, `message_ack_all`) running
//! on ABI v2 (`HostBytes`) with cross-collection `Atreides` WCOJ join
//! (`MESSAGE_ROLE` ⋈ `RELATIONS_ROLE`) through `loaded_faculty.rs` /
//! `FacultyToolHandler` / `WorkspaceDispatch` (`b246c8b1`).
//!
//! Proves:
//! 1. Mechanical zero-JSON check across all 5 modules (`Atreides`, `Blake3`,
//!    `TribleId`, `AtreidesHost`, `MessagesV2`).
//! 2. All 4 built-in Rust `message_*` tools excluded from `WorkspaceDispatch`.
//! 3. Read-only selection pin refusal, unknown-field refusal (`OP_ARG_KEYS`),
//!    and retired person sender/recipient refusal.
//! 4. Frozen group snapshot delivery via cross-collection `Atreides` WCOJ join
//!    (`local::group_snapshot` ⋈ `group::member`): editing group membership
//!    after send never rewrites the old message's audience.
//! 5. Settled Relations identity equivalence (`identity_resolve(..., true)`):
//!    messages sent to a merged anchor appear in the primary anchor's inbox,
//!    can be acknowledged by either anchor, and show `read-by:` to the sender.
//! 6. Idempotent `message_ack` and single-commit `message_ack_all` (with
//!    optional `from` filter).
//! 7. Byte-for-byte parity against built-in Rust `faculties::message::mcp::Message`
//!    across `message_list` (`unread: false/true`, `limit`, Alice/Bob/Carol).
//! 8. Workspace B isolation (separate Message & Relations collections).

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
use faculties::message::mcp::Message as BuiltinMessageMcp;
use faculties::out::{Out, Part};
use faculties::relations::{ProfileInput, Relations};
use faculties::schemas::message::DEFAULT_SCOPE_ID as MESSAGE_SCOPE;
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
const MESSAGES_V2_SRC: &str = include_str!("../lean/MessagesV2.lean");

const SEND_SCHEMA: &str = r#"{"type":"object","properties":{"from":{"type":"string","minLength":1},"to":{"type":"string","minLength":1},"text":{"type":"string","minLength":1}},"required":["from","to","text"],"additionalProperties":false}"#;
const LIST_SCHEMA: &str = r#"{"type":"object","properties":{"reader":{"type":"string","minLength":1},"unread":{"type":"boolean","default":false},"limit":{"type":"integer","minimum":0,"default":20}},"required":["reader"],"additionalProperties":false}"#;
const ACK_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string","minLength":1},"by":{"type":"string","minLength":1}},"required":["id","by"],"additionalProperties":false}"#;
const ACK_ALL_SCHEMA: &str = r#"{"type":"object","properties":{"by":{"type":"string","minLength":1},"from":{"type":"string","minLength":1}},"required":["by"],"additionalProperties":false}"#;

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

fn call_builtin_message(
    builtin: &BuiltinMessageMcp,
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

/// Normalize only the second-granularity age token (`0s`/`1s`) in case the
/// Lean and Rust `message_list` calls straddle a wall-clock second boundary.
fn assert_message_list_parity(lean: &str, rust: &str, label: &str) {
    let lean_lines: Vec<&str> = lean.lines().collect();
    let rust_lines: Vec<&str> = rust.lines().collect();
    assert_eq!(
        lean_lines.len(),
        rust_lines.len(),
        "{label}: line count mismatch\nLEAN:\n{lean}\nRUST:\n{rust}"
    );
    for (i, (l, r)) in lean_lines.iter().zip(rust_lines.iter()).enumerate() {
        if l == r {
            continue;
        }
        // Allow at most a 1-second tick difference on the age column (token 1).
        let l_parts: Vec<&str> = l.splitn(3, ' ').collect();
        let r_parts: Vec<&str> = r.splitn(3, ' ').collect();
        let age_close = l_parts.len() == 3
            && r_parts.len() == 3
            && l_parts[0] == r_parts[0]
            && l_parts[2] == r_parts[2]
            && l_parts[1].ends_with('s')
            && r_parts[1].ends_with('s')
            && l_parts[1]
                .trim_end_matches('s')
                .parse::<i64>()
                .ok()
                .zip(r_parts[1].trim_end_matches('s').parse::<i64>().ok())
                .is_some_and(|(a, b)| (a - b).abs() <= 1);
        assert!(
            age_close,
            "{label} line {i} mismatch:\nLEAN: {l}\nRUST: {r}"
        );
    }
}

#[test]
fn full_zero_json_messages_v2_matches_builtin_byte_for_byte() -> anyhow::Result<()> {
    // 1. Mechanical zero-JSON import check across all 5 Lean modules.
    for (name, src) in [
        ("Atreides.lean", ATREIDES_SRC),
        ("Blake3.lean", BLAKE3_SRC),
        ("TribleId.lean", TRIBLE_ID_SRC),
        ("AtreidesHost.lean", ATREIDES_HOST_SRC),
        ("MessagesV2.lean", MESSAGES_V2_SRC),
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

    let (faculty_col, sel_col, msg_a, rel_a, msg_b, rel_b): (
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
    ) = storage.with_store(|store, signer, _rt| {
        let fac = store
            .collection("faculty-msg-v2", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let sel = store
            .collection("faculty-msg-v2-sel", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let ma = store
            .collection("msg-v2-a", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let ra = store
            .collection("rel-v2-a", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let mb = store
            .collection("msg-v2-b", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let rb = store
            .collection("rel-v2-b", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok((fac, sel, ma, ra, mb, rb))
    })?;

    // Seed Workspace A Relations: Alice, Bob (alias "sol"), BobAlt (settled same as Bob),
    // Carol, retired Ghost, and group "colony" initially containing [Alice, Bob].
    let mut rel_a_routes = BTreeMap::new();
    rel_a_routes.insert(RELATIONS_SCOPE, rel_a.handle());
    let rel_ops_a = Relations::with_storage(storage.clone().with_collections(rel_a_routes));
    let alice = rel_ops_a
        .add(
            ProfileInput {
                label: "Alice".into(),
                ..Default::default()
            },
            None,
            &[],
        )?
        .value
        .person;
    let bob = rel_ops_a
        .add(
            ProfileInput {
                label: "Bob".into(),
                aliases: vec!["sol".into()],
                ..Default::default()
            },
            None,
            &[],
        )?
        .value
        .person;
    let bob_alt = rel_ops_a
        .add(
            ProfileInput {
                label: "BobAlt".into(),
                ..Default::default()
            },
            None,
            &[],
        )?
        .value
        .person;
    rel_ops_a.identity_resolve(&format!("{bob:x}"), &format!("{bob_alt:x}"), true)?;
    let carol = rel_ops_a
        .add(
            ProfileInput {
                label: "Carol".into(),
                ..Default::default()
            },
            None,
            &[],
        )?
        .value
        .person;
    let ghost = rel_ops_a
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
    rel_ops_a.retire(&format!("{ghost:x}"))?;
    let colony = rel_ops_a.group_create("colony")?.group;
    rel_ops_a.group_add("colony", &format!("{alice:x}"))?;
    rel_ops_a.group_add("colony", &format!("{bob:x}"))?;

    // Seed Workspace B Relations with only "Dave".
    let mut rel_b_routes = BTreeMap::new();
    rel_b_routes.insert(RELATIONS_SCOPE, rel_b.handle());
    let rel_ops_b = Relations::with_storage(storage.clone().with_collections(rel_b_routes));
    rel_ops_b.add(
        ProfileInput {
            label: "Dave".into(),
            ..Default::default()
        },
        None,
        &[],
    )?;

    // Compile all 5 zero-JSON Lean 4 modules into ONE HostBytes artifact exporting all 4 Message tools.
    let tc = LeanToolchain::discover()?;
    let build_dir = dir.path().join("lean-build-msg-v2");
    std::fs::create_dir_all(&build_dir)?;
    let mk_mod = |name: &'static str, src: &str| LeanModuleSource {
        module_name: name,
        blob_handle: IntoBlob::<blobencodings::UTF8String>::to_blob(src.to_owned())
            .get_handle()
            .into(),
    };
    let spec = LeanBuildSpec {
        entry_module: "MessagesV2",
        modules: vec![
            mk_mod("Atreides", ATREIDES_SRC),
            mk_mod("Blake3", BLAKE3_SRC),
            mk_mod("TribleId", TRIBLE_ID_SRC),
            mk_mod("AtreidesHost", ATREIDES_HOST_SRC),
            mk_mod("MessagesV2", MESSAGES_V2_SRC),
        ],
        exports: vec![
            FacultyExportSpec::host_bytes("erlkonig_message_v2_send"),
            FacultyExportSpec::host_bytes("erlkonig_message_v2_list"),
            FacultyExportSpec::host_bytes("erlkonig_message_v2_ack"),
            FacultyExportSpec::host_bytes("erlkonig_message_v2_ack_all"),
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
            ("MessagesV2", MESSAGES_V2_SRC.to_owned()),
        ],
        &build_dir,
    )?;
    std::fs::remove_dir_all(&build_dir)?;

    let build_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    let tool_defs: Vec<(&str, &str, &str, &str, Vec<Id>)> = vec![
        (
            "message_send",
            "Zero-JSON message send",
            SEND_SCHEMA,
            "erlkonig_message_v2_send",
            vec![MESSAGE_SCOPE],
        ),
        (
            "message_list",
            "Zero-JSON message list",
            LIST_SCHEMA,
            "erlkonig_message_v2_list",
            vec![],
        ),
        (
            "message_ack",
            "Zero-JSON message ack",
            ACK_SCHEMA,
            "erlkonig_message_v2_ack",
            vec![MESSAGE_SCOPE],
        ),
        (
            "message_ack_all",
            "Zero-JSON message ack all",
            ACK_ALL_SCHEMA,
            "erlkonig_message_v2_ack_all",
            vec![MESSAGE_SCOPE],
        ),
    ];

    let mut send_rev = None;
    let mut send_sel = None;
    for (name, desc, schema, sym, writes) in &tool_defs {
        let rev = publish_tool_revision_with_roles(
            &storage,
            faculty_col,
            name,
            desc,
            schema,
            &[MESSAGE_SCOPE, RELATIONS_SCOPE],
            &[],
            writes,
            sym,
            Some(MESSAGES_V2_SRC.as_bytes()),
            Some(&ArtifactPublish {
                bytes: &compiled.bytes,
                build_input_digest: &build_hex,
                artifact_digest: &art_hex,
                target: HOST_TARGET,
                toolchain: None,
            }),
            &[],
        )?;
        if *name == "message_send" {
            // Pin `message_send` READ-ONLY first to verify write refusal.
            let sel = select_workspace_tool_pinned(
                &storage,
                sel_col,
                name,
                rev,
                &build_hex,
                &art_hex,
                &[],
            )?;
            send_rev = Some(rev);
            send_sel = Some(sel);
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

    let mut ws_a = Workspace::new("msg-v2-a");
    ws_a.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_a.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws_a.routes.insert(MESSAGE_SCOPE, msg_a.handle());
    ws_a.routes.insert(RELATIONS_SCOPE, rel_a.handle());
    let mut ws_b = Workspace::new("msg-v2-b");
    ws_b.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_b.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws_b.routes.insert(MESSAGE_SCOPE, msg_b.handle());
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
    let excluded = [
        "message_send",
        "message_list",
        "message_ack",
        "message_ack_all",
    ];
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

    // 2. Read-only selection pin MUST refuse `message_send`.
    let ro_err = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "message_send",
        json!({ "from": "Alice", "to": "sol", "text": "blocked" }),
    )
    .expect_err("read-only pin must refuse message_send");
    assert!(
        ro_err.contains("undeclared write_role"),
        "unexpected read-only error: {ro_err}"
    );

    // Upgrade `message_send` pin to authorize MESSAGE_SCOPE writes.
    select_workspace_tool_pinned_with_roles(
        &storage,
        sel_col,
        "message_send",
        send_rev.unwrap(),
        &build_hex,
        &art_hex,
        &[],
        &[MESSAGE_SCOPE],
        &[send_sel.unwrap()],
    )?;

    // 3. Unknown-field rejection (`OP_ARG_KEYS`) and retired person refusal.
    let unknown_err = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "message_list",
        json!({ "reader": "Alice", "bogus": 1 }),
    )
    .expect_err("unknown field must fail");
    assert!(unknown_err.contains("bogus"));

    let retired_sender_err = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "message_send",
        json!({ "from": "Ghost", "to": "Alice", "text": "boo" }),
    )
    .expect_err("retired sender must fail");
    assert!(retired_sender_err.contains("no active person matches"));

    let retired_recip_err = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "message_send",
        json!({ "from": "Alice", "to": "Ghost", "text": "hi ghost" }),
    )
    .expect_err("retired recipient must fail");
    assert!(retired_recip_err.contains("no person or group matches"));

    // 4. Direct send (via alias "sol", multiline body) + send to settled merged anchor BobAlt.
    let sent1 = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "message_send",
        json!({ "from": "Alice", "to": "sol", "text": "Hello Bob\nLine two" }),
    )
    .map_err(|e| anyhow!("send 1 failed: {e}"))?;
    let m1_hex = sent1
        .strip_prefix('[')
        .unwrap()
        .split(']')
        .next()
        .unwrap()
        .to_owned();
    assert_eq!(
        sent1,
        format!("[{m1_hex}] {alice:x} -> {bob:x}: Hello Bob Line two\n")
    );

    let sent_alt = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "message_send",
        json!({ "from": "Alice", "to": "BobAlt", "text": "Sent to merged identity" }),
    )
    .map_err(|e| anyhow!("send alt failed: {e}"))?;
    let m_alt_hex = sent_alt
        .strip_prefix('[')
        .unwrap()
        .split(']')
        .next()
        .unwrap()
        .to_owned();

    // 5. Frozen group snapshot delivery:
    //    Send to "colony" while members = [Alice, Bob], then mutate "colony" to [Alice, Carol],
    //    then send again to "colony".
    let sent_g1 = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "message_send",
        json!({ "from": "Alice", "to": "colony", "text": "Before membership edit" }),
    )
    .map_err(|e| anyhow!("send g1 failed: {e}"))?;
    let mg1_hex = sent_g1
        .strip_prefix('[')
        .unwrap()
        .split(']')
        .next()
        .unwrap()
        .to_owned();
    assert!(sent_g1.contains(&format!("-> {colony:x}: Before membership edit")));

    rel_ops_a.group_remove("colony", &format!("{bob:x}"))?;
    rel_ops_a.group_add("colony", &format!("{carol:x}"))?;

    let sent_g2 = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "message_send",
        json!({ "from": "Alice", "to": "colony", "text": "After membership edit" }),
    )
    .map_err(|e| anyhow!("send g2 failed: {e}"))?;
    let mg2_hex = sent_g2
        .strip_prefix('[')
        .unwrap()
        .split(']')
        .next()
        .unwrap()
        .to_owned();

    // Carol sends a message to Bob so we can test `message_ack_all` with `from` filter.
    let sent_carol = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "message_send",
        json!({ "from": "Carol", "to": "Bob", "text": "From Carol only" }),
    )
    .map_err(|e| anyhow!("send carol failed: {e}"))?;
    let mc_hex = sent_carol
        .strip_prefix('[')
        .unwrap()
        .split(']')
        .next()
        .unwrap()
        .to_owned();

    // 6. Verify frozen group snapshots + settled identity BEFORE acking:
    let bob_unread = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "message_list",
        json!({ "reader": "Bob", "unread": true }),
    )
    .map_err(|e| anyhow!("bob unread failed: {e}"))?;
    assert!(bob_unread.contains(&m1_hex), "Bob must see direct message");
    assert!(
        bob_unread.contains(&m_alt_hex),
        "Bob must see BobAlt merged-identity message"
    );
    assert!(
        bob_unread.contains(&mg1_hex),
        "Bob must still see pre-edit frozen group snapshot"
    );
    assert!(
        !bob_unread.contains(&mg2_hex),
        "Bob must NOT see post-edit group snapshot"
    );
    assert!(bob_unread.contains(&mc_hex), "Bob must see Carol's message");

    let carol_unread = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "message_list",
        json!({ "reader": "Carol", "unread": true }),
    )
    .map_err(|e| anyhow!("carol unread failed: {e}"))?;
    assert!(
        !carol_unread.contains(&mg1_hex),
        "Carol must NOT see pre-edit group snapshot"
    );
    assert!(
        carol_unread.contains(&mg2_hex),
        "Carol must see post-edit group snapshot"
    );

    // 7. `message_ack` on BobAlt's message BY Bob (settled identity!) + idempotency check.
    let ack1 = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "message_ack",
        json!({ "id": &m_alt_hex[..8], "by": "sol" }),
    )
    .map_err(|e| anyhow!("ack1 failed: {e}"))?;
    assert_eq!(ack1, format!("Marked {m_alt_hex} as read by {bob:x}.\n"));

    let ack1_again = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "message_ack",
        json!({ "id": &m_alt_hex[..8], "by": "Bob" }),
    )
    .map_err(|e| anyhow!("ack1 repeat failed: {e}"))?;
    assert_eq!(
        ack1_again,
        format!("Message {m_alt_hex} was already read by {bob:x}.\n")
    );

    // 8. `message_ack_all` filtered by `from: "Alice"` leaves Carol's message unread!
    let ack_alice = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "message_ack_all",
        json!({ "by": "Bob", "from": "Alice" }),
    )
    .map_err(|e| anyhow!("ack_all Alice failed: {e}"))?;
    assert_eq!(
        ack_alice,
        format!("Marked 2 message(s) as read by {bob:x}.\n")
    );

    let ack_alice_repeat = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "message_ack_all",
        json!({ "by": "Bob", "from": "Alice" }),
    )
    .map_err(|e| anyhow!("ack_all Alice repeat failed: {e}"))?;
    assert_eq!(
        ack_alice_repeat,
        format!("No unread messages for {bob:x}.\n")
    );

    // 9. BYTE-FOR-BYTE parity against built-in Rust `faculties::message::mcp::Message`!
    let mut builtin_routes = BTreeMap::new();
    builtin_routes.insert(MESSAGE_SCOPE, msg_a.handle());
    builtin_routes.insert(RELATIONS_SCOPE, rel_a.handle());
    let builtin_msg =
        BuiltinMessageMcp::with_storage(storage.clone().with_collections(builtin_routes));

    for (label, args) in [
        ("Alice all", json!({ "reader": "Alice" })),
        ("Alice limit=2", json!({ "reader": "Alice", "limit": 2 })),
        ("Bob all", json!({ "reader": "Bob" })),
        ("Bob unread", json!({ "reader": "Bob", "unread": true })),
        ("Carol all", json!({ "reader": "Carol" })),
        ("Carol unread", json!({ "reader": "Carol", "unread": true })),
    ] {
        let lean_out = call_mcp_raw(&mut server, &ws_a_hex, "message_list", args.clone())
            .map_err(|e| anyhow!("lean message_list ({label}) failed: {e}"))?;
        let rust_out = call_builtin_message(&builtin_msg, "message_list", args)?;
        assert_message_list_parity(&lean_out, &rust_out, label);
    }

    // Confirm Alice's outbox shows `read-by:BobAlt` and `read-by:Bob`, while group send stays `(sent)`!
    let alice_all = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "message_list",
        json!({ "reader": "Alice" }),
    )
    .map_err(|e| anyhow!("alice all failed: {e}"))?;
    assert!(
        alice_all.contains("(read-by:BobAlt)"),
        "Alice should see read-by:BobAlt:\n{alice_all}"
    );
    assert!(
        alice_all.contains("(read-by:Bob)"),
        "Alice should see read-by:Bob:\n{alice_all}"
    );
    assert!(
        alice_all.contains("-> colony (sent)"),
        "Group send must stay (sent):\n{alice_all}"
    );

    // 10. Workspace B isolation: Dave sees "No messages." and cannot resolve Workspace A's Alice!
    let dave_list = call_mcp_raw(
        &mut server,
        &ws_b_hex,
        "message_list",
        json!({ "reader": "Dave" }),
    )
    .map_err(|e| anyhow!("dave list failed: {e}"))?;
    assert_eq!(dave_list, "No messages.\n");
    let cross_ws_err = call_mcp_raw(
        &mut server,
        &ws_b_hex,
        "message_send",
        json!({ "from": "Dave", "to": "Alice", "text": "leak?" }),
    )
    .expect_err("Workspace B must not see Workspace A's Alice");
    assert!(cross_ws_err.contains("no person or group matches"));

    Ok(())
}
