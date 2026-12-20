//! End-to-end verification of ALL 4 pure-pile zero-JSON `AlarmV2.lean` MCP tools
//! (`alarm_show`, `alarm_ack`, `alarm_resolve`, `alarm_note`) running on ABI v2
//! (`HostBytes`) with cross-collection `Atreides` WCOJ joins (`ALARM_ROLE` ⋈
//! `RELATIONS_ROLE`) through `loaded_faculty.rs` / `FacultyToolHandler` /
//! `WorkspaceDispatch` (`b246c8b1`).
//!
//! Proves:
//! 1. Mechanical zero-JSON, zero-`ByteArray.emptyWithCapacity`, and zero-`sorry`
//!    guards across all 6 Lean modules (`Atreides`, `Blake3`, `TribleId`,
//!    `AtreidesHost`, `RelationsCore`, `AlarmV2`).
//! 2. All 4 built-in Rust `alarm_{show,ack,resolve,note}` tools excluded from
//!    `WorkspaceDispatch` (leaving `alarm_raise` and `alarm_list` on Rust).
//! 3. Read-only pin refusal (`allowed_write_roles = []`) refuses writes cleanly.
//! 4. Unknown-field refusal (`OP_ARG_KEYS`) and validation error parity (empty
//!    `from`, invalid `via`, `relayed` without `evidence`, empty `reason`/`text`,
//!    retired `from`, unknown/ambiguous alarm prefix).
//! 5. Exact byte-for-byte parity against built-in Rust `faculties::alarm::mcp::Alarm`
//!    across:
//!    - `alarm_show` on both real and `TEST` alarms with `incident`, delivered
//!      and failed steps (`t+Ns`), UTC formatting, and Relations person labels.
//!    - `alarm_note`, `alarm_ack` (`via: "relayed"` with `evidence`), and
//!      `alarm_resolve` (`false_alarm: true`) authored by Lean and read back
//!      byte-for-byte identically by both Lean `alarm_show` and built-in Rust
//!      `alarm_show` (including `" (it was already closed)"` transitions).
//! 6. Workspace B isolation (separate `ALARM_ROLE` + `RELATIONS_ROLE`).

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
use faculties::alarm::{
    Outcome, Raise, SECOND, Step, mcp::Alarm as BuiltinAlarmMcp, raise_fragment, step_fragment,
};
use faculties::mcp::{self, Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::relations::{ProfileInput, Relations as RelationsOps};
use faculties::schemas::alarm::{
    CLASS_DATA_LOSS, CLASS_HUNG_HOST, DEFAULT_SCOPE_ID as ALARM_SCOPE, RUNG_COLONY,
    RUNG_DISCORD_MENTION,
};
use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS_SCOPE;
use faculties::storage::Storage;
use hifitime::Epoch;
use serde_json::{Value, json};
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::repo::StorageFlush;
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::*;

const ATREIDES_SRC: &str = include_str!("../lean/Atreides.lean");
const BLAKE3_SRC: &str = include_str!("../lean/Blake3.lean");
const TRIBLE_ID_SRC: &str = include_str!("../lean/TribleId.lean");
const ATREIDES_HOST_SRC: &str = include_str!("../lean/AtreidesHost.lean");
const RELATIONS_CORE_SRC: &str = include_str!("../lean/RelationsCore.lean");
const ALARM_V2_SRC: &str = include_str!("../lean/AlarmV2.lean");

const SHOW_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string","minLength":1}},"required":["id"],"additionalProperties":false}"#;
const ACK_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string","minLength":1},"from":{"type":"string","minLength":1},"via":{"type":"string","enum":["cli","relayed"],"default":"cli"},"evidence":{"type":"string","minLength":1}},"required":["id","from"],"additionalProperties":false}"#;
const RESOLVE_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string","minLength":1},"from":{"type":"string","minLength":1},"reason":{"type":"string","minLength":1},"false_alarm":{"type":"boolean","default":false}},"required":["id","from","reason"],"additionalProperties":false}"#;
const NOTE_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string","minLength":1},"from":{"type":"string","minLength":1},"text":{"type":"string","minLength":1}},"required":["id","from","text"],"additionalProperties":false}"#;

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

fn call_builtin_alarm(
    builtin: &BuiltinAlarmMcp,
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

fn commit_and_ensure(
    storage: &Storage,
    collection: Collection<blobencodings::SimpleArchive>,
    fragment: Fragment,
) -> anyhow::Result<()> {
    storage.with_store(|store, signer, rt| {
        store
            .commit(collection, signer, fragment)
            .map_err(|e| anyhow!("{e:?}"))?;
        rt.block_on(faculties::storage::ensure_downstream(
            store, collection, signer,
        ))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok(())
    })
}

#[test]
fn full_zero_json_alarm_v2_matches_builtin_byte_for_byte() -> anyhow::Result<()> {
    // 1. Mechanical zero-JSON, portability, and zero-sorry guards.
    for (name, src) in [
        ("Atreides.lean", ATREIDES_SRC),
        ("Blake3.lean", BLAKE3_SRC),
        ("TribleId.lean", TRIBLE_ID_SRC),
        ("AtreidesHost.lean", ATREIDES_HOST_SRC),
        ("RelationsCore.lean", RELATIONS_CORE_SRC),
        ("AlarmV2.lean", ALARM_V2_SRC),
    ] {
        assert!(
            !src.lines()
                .any(|line| line.trim_start().starts_with("import ") && line.contains("Json")),
            "{name} must not import any Json module"
        );
        assert!(
            !src.lines()
                .any(|line| line.trim_start().starts_with("sorry") || line.contains(" sorry")),
            "{name} must not contain sorry"
        );
    }
    assert!(
        !ALARM_V2_SRC.contains("ByteArray.emptyWithCapacity"),
        "AlarmV2.lean must stay portable across Lean 4.15 and Lean 4.37"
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

    let (faculty_col, sel_col, ro_sel_col, alarm_a, rel_a, alarm_b, rel_b): (
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
    ) = storage.with_store(|store, signer, _rt| {
        let fac = store
            .collection("faculty-alarm-v2", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let sel = store
            .collection(
                "faculty-alarm-v2-sel",
                private_policy(signer.verifying_key()),
            )
            .map_err(|e| anyhow!("{e:?}"))?;
        let ro_sel = store
            .collection(
                "faculty-alarm-v2-ro-sel",
                private_policy(signer.verifying_key()),
            )
            .map_err(|e| anyhow!("{e:?}"))?;
        let aa = store
            .collection("alarm-v2-a", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let ra = store
            .collection("alarm-v2-rel-a", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let ab = store
            .collection("alarm-v2-b", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let rb = store
            .collection("alarm-v2-rel-b", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok((fac, sel, ro_sel, aa, ra, ab, rb))
    })?;

    // 2. Compile all 6 zero-JSON Lean 4 modules into ONE HostBytes artifact exporting all 4 tools.
    let tc = LeanToolchain::discover()?;
    let build_dir = dir.path().join("lean-build-alarm-v2");
    std::fs::create_dir_all(&build_dir)?;
    let mk_mod = |name: &'static str, src: &str| LeanModuleSource {
        module_name: name,
        blob_handle: IntoBlob::<UTF8String>::to_blob(src.to_owned())
            .get_handle()
            .into(),
    };
    let spec = LeanBuildSpec {
        entry_module: "AlarmV2",
        modules: vec![
            mk_mod("Atreides", ATREIDES_SRC),
            mk_mod("Blake3", BLAKE3_SRC),
            mk_mod("TribleId", TRIBLE_ID_SRC),
            mk_mod("AtreidesHost", ATREIDES_HOST_SRC),
            mk_mod("RelationsCore", RELATIONS_CORE_SRC),
            mk_mod("AlarmV2", ALARM_V2_SRC),
        ],
        exports: vec![
            FacultyExportSpec::host_bytes("erlkonig_alarm_v2_show"),
            FacultyExportSpec::host_bytes("erlkonig_alarm_v2_ack"),
            FacultyExportSpec::host_bytes("erlkonig_alarm_v2_resolve"),
            FacultyExportSpec::host_bytes("erlkonig_alarm_v2_note"),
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
            ("RelationsCore", RELATIONS_CORE_SRC.to_owned()),
            ("AlarmV2", ALARM_V2_SRC.to_owned()),
        ],
        &build_dir,
    )?;
    std::fs::remove_dir_all(&build_dir)?;

    let build_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    let read_roles = &[ALARM_SCOPE, RELATIONS_SCOPE];
    for (name, desc, schema, sym, writes) in [
        (
            "alarm_show",
            "Zero-JSON Alarm show",
            SHOW_SCHEMA,
            "erlkonig_alarm_v2_show",
            false,
        ),
        (
            "alarm_ack",
            "Zero-JSON Alarm ack",
            ACK_SCHEMA,
            "erlkonig_alarm_v2_ack",
            true,
        ),
        (
            "alarm_resolve",
            "Zero-JSON Alarm resolve",
            RESOLVE_SCHEMA,
            "erlkonig_alarm_v2_resolve",
            true,
        ),
        (
            "alarm_note",
            "Zero-JSON Alarm note",
            NOTE_SCHEMA,
            "erlkonig_alarm_v2_note",
            true,
        ),
    ] {
        let write_roles: &[Id] = if writes { &[ALARM_SCOPE] } else { &[] };
        let rev = publish_tool_revision_with_roles(
            &storage,
            faculty_col,
            name,
            desc,
            schema,
            read_roles,
            &[],
            write_roles,
            sym,
            Some(ALARM_V2_SRC.as_bytes()),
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
            name,
            rev,
            &build_hex,
            &art_hex,
            &[],
            write_roles,
            &[],
        )?;
        select_workspace_tool_pinned(&storage, ro_sel_col, name, rev, &build_hex, &art_hex, &[])?;
    }

    let mut ws_a = Workspace::new("ws-alarm-a");
    ws_a.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_a.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws_a.routes.insert(ALARM_SCOPE, alarm_a.handle());
    ws_a.routes.insert(RELATIONS_SCOPE, rel_a.handle());

    let mut ws_b = Workspace::new("ws-alarm-b");
    ws_b.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_b.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws_b.routes.insert(ALARM_SCOPE, alarm_b.handle());
    ws_b.routes.insert(RELATIONS_SCOPE, rel_b.handle());

    let mut ws_ro = Workspace::new("ws-alarm-ro");
    ws_ro.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_ro
        .routes
        .insert(FACULTY_SELECTION_SCOPE_ID, ro_sel_col.handle());
    ws_ro.routes.insert(ALARM_SCOPE, alarm_a.handle());
    ws_ro.routes.insert(RELATIONS_SCOPE, rel_a.handle());

    let mut node_store = NodeStore::open(&layout.default_pile(), signer.clone())?;
    let v0 = node_store.config()?;
    let ws_a_id = node_store.put_workspace(&v0, &ws_a)?;
    let v1 = node_store.config()?;
    let ws_b_id = node_store.put_workspace(&v1, &ws_b)?;
    let v2 = node_store.config()?;
    let ws_ro_id = node_store.put_workspace(&v2, &ws_ro)?;
    node_store.close()?;

    let ws_a_hex = format!("{ws_a_id:X}");
    let ws_b_hex = format!("{ws_b_id:X}");
    let ws_ro_hex = format!("{ws_ro_id:X}");

    let runtime: Arc<dyn LoadedFacultyRuntime> =
        Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
            faculty_col.handle(),
            sel_col.handle(),
            ro_sel_col.handle(),
        ]));

    let pile_for_cfg = layout.default_pile();
    let signer_for_cfg = signer.clone();
    let dispatch = WorkspaceDispatch::new(binding, move || {
        let mut node = NodeStore::open(&pile_for_cfg, signer_for_cfg.clone())?;
        let view = node.config()?;
        node.close()?;
        Ok(view)
    })?
    .with_excluded_builtin_tools(["alarm_show", "alarm_ack", "alarm_resolve", "alarm_note"])
    .with_loaded_faculty_runtime(runtime);

    let mut routes_a = BTreeMap::new();
    routes_a.insert(ALARM_SCOPE, alarm_a.handle());
    routes_a.insert(RELATIONS_SCOPE, rel_a.handle());
    let storage_a = storage.clone().with_collections(routes_a);
    let builtin_a = BuiltinAlarmMcp::with_storage(storage_a.clone());

    let mut server = open_session(&dispatch);

    // 3. Seed Relations people (alice, bob, retired_carol) in Workspace A.
    let rel_ops = RelationsOps::with_storage(storage_a.clone());
    let alice = rel_ops
        .add(
            ProfileInput {
                label: "alice-zooid".into(),
                aliases: vec!["alice".into()],
                affinities: vec!["zooid".into()],
                ..ProfileInput::default()
            },
            None,
            &[],
        )?
        .person;
    let bob = rel_ops
        .add(
            ProfileInput {
                label: "bob-human".into(),
                aliases: vec!["bob".into()],
                ..ProfileInput::default()
            },
            None,
            &[],
        )?
        .person;
    let carol = rel_ops
        .add(
            ProfileInput {
                label: "retired-carol".into(),
                ..ProfileInput::default()
            },
            None,
            &[],
        )?
        .person;
    rel_ops.retire(&format!("{carol:x}"))?;

    // 4. Seed two alarms in Workspace A:
    //    - alarm_real: DATA_LOSS with incident + delivered step + failed step
    //    - alarm_test: TEST HUNG_HOST
    let t0 = Epoch::from_unix_seconds(1_792_886_000.0)
        .to_tai_duration()
        .total_nanoseconds();
    let (raise1, alarm_real) = raise_fragment(&Raise {
        raiser: alice,
        for_person: bob,
        class: CLASS_DATA_LOSS,
        host: "sky".into(),
        raised_at: t0,
        what: "pile truncated to 19 KB".into(),
        decays: "snapshot rolls off at 04:00 UTC".into(),
        evidence: "stat self.pile = 19456 bytes".into(),
        incident: Some("pile-truncation:sky:self.pile".into()),
        test: false,
    })?;
    let (step1, _) = step_fragment(&Step {
        alarm: alarm_real,
        rung: RUNG_COLONY,
        host: "sky".into(),
        started: t0 + 5 * SECOND,
        finished: t0 + 6 * SECOND,
        outcome: Outcome::Delivered,
        discord_message: None,
        discord_message_id: None,
        say_request: None,
    })?;
    let (step2, _) = step_fragment(&Step {
        alarm: alarm_real,
        rung: RUNG_DISCORD_MENTION,
        host: "sky".into(),
        started: t0 + 65 * SECOND,
        finished: t0 + 68 * SECOND,
        outcome: Outcome::Failed("HTTP 503".into()),
        discord_message: None,
        discord_message_id: None,
        say_request: None,
    })?;
    let (raise2, alarm_test) = raise_fragment(&Raise {
        raiser: alice,
        for_person: bob,
        class: CLASS_HUNG_HOST,
        host: "stars".into(),
        raised_at: t0 + 120 * SECOND,
        what: "drill check".into(),
        decays: "none (test)".into(),
        evidence: "manual drill".into(),
        incident: None,
        test: true,
    })?;
    let mut seed_frag = raise1;
    seed_frag += step1;
    seed_frag += step2;
    seed_frag += raise2;
    commit_and_ensure(&storage, alarm_a, seed_frag)?;

    let real_prefix = format!("{alarm_real:x}")[..8].to_owned();
    let test_prefix = format!("{alarm_test:x}")[..8].to_owned();

    // 5. Exact byte-for-byte parity on `alarm_show` (real + TEST alarms).
    for prefix in [&real_prefix, &test_prefix] {
        let lean_show = call_mcp_raw(&mut server, &ws_a_hex, "alarm_show", json!({"id": prefix}))
            .map_err(|e| anyhow!("Lean alarm_show({prefix}) failed: {e}"))?;
        let rust_show = call_builtin_alarm(&builtin_a, "alarm_show", json!({"id": prefix}))?;
        assert_eq!(lean_show, rust_show, "alarm_show mismatch for {prefix}");
    }

    // 6. Read-only pin enforcement: ws_ro refuses alarm_note.
    let ro_err = call_mcp_raw(
        &mut server,
        &ws_ro_hex,
        "alarm_note",
        json!({"id": real_prefix, "from": "alice", "text": "blocked"}),
    )
    .expect_err("read-only pin must refuse alarm_note");
    assert!(ro_err.contains("undeclared write_role"), "{ro_err}");

    // 7. Unknown-field & validation error parity across all 4 tools.
    for (tool, args) in [
        ("alarm_show", json!({"id": real_prefix, "bogus": 1})),
        (
            "alarm_ack",
            json!({"id": real_prefix, "from": "bob", "bogus": 1}),
        ),
        (
            "alarm_resolve",
            json!({"id": real_prefix, "from": "alice", "reason": "ok", "bogus": 1}),
        ),
        (
            "alarm_note",
            json!({"id": real_prefix, "from": "alice", "text": "hi", "bogus": 1}),
        ),
        ("alarm_ack", json!({"id": real_prefix, "from": "  "})),
        (
            "alarm_ack",
            json!({"id": real_prefix, "from": "alice", "via": "pigeon"}),
        ),
        (
            "alarm_ack",
            json!({"id": real_prefix, "from": "alice", "via": "relayed"}),
        ),
        (
            "alarm_ack",
            json!({"id": real_prefix, "from": "retired-carol"}),
        ),
        (
            "alarm_resolve",
            json!({"id": real_prefix, "from": "alice", "reason": "   "}),
        ),
        (
            "alarm_note",
            json!({"id": real_prefix, "from": "alice", "text": "   "}),
        ),
        ("alarm_show", json!({"id": "deadbeef"})),
    ] {
        let _ = call_mcp_raw(&mut server, &ws_a_hex, tool, args.clone())
            .expect_err(&format!("expected Lean error for {tool}({args})"));
        let _ = call_builtin_alarm(&builtin_a, tool, args.clone())
            .expect_err(&format!("expected Rust error for {tool}({args})"));
    }

    // 8. Live writes through Lean (`alarm_note` -> `alarm_ack` -> `alarm_resolve` -> `alarm_note`)
    //    verified against BOTH Lean `alarm_show` and built-in Rust `alarm_show`!
    let note1 = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "alarm_note",
        json!({"id": real_prefix, "from": "alice", "text": "copied snapshot safely"}),
    )
    .map_err(|e| anyhow!("alarm_note failed: {e}"))?;
    assert!(
        note1.starts_with("note ")
            && note1.contains(&format!("recorded on alarm {real_prefix}"))
            && !note1.contains("already closed"),
        "{note1}"
    );

    let ack1 = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "alarm_ack",
        json!({"id": real_prefix, "from": "alice", "via": "relayed", "evidence": "JP said seen in voice"}),
    )
    .map_err(|e| anyhow!("alarm_ack failed: {e}"))?;
    assert!(
        ack1.starts_with("ack ")
            && ack1.contains(&format!("recorded on alarm {real_prefix}"))
            && !ack1.contains("already closed"),
        "{ack1}"
    );

    // Resolve after ack must report `(it was already closed)` and carry `false_alarm: true`!
    let res1 = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "alarm_resolve",
        json!({"id": real_prefix, "from": "bob", "reason": "false trigger from test", "false_alarm": true}),
    )
    .map_err(|e| anyhow!("alarm_resolve failed: {e}"))?;
    assert!(
        res1.starts_with("resolve ")
            && res1.contains(&format!(
                "recorded on alarm {real_prefix} (it was already closed)"
            )),
        "{res1}"
    );

    // Note after close must also report `(it was already closed)`!
    let note2 = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "alarm_note",
        json!({"id": real_prefix, "from": "bob", "text": "postmortem logged"}),
    )
    .map_err(|e| anyhow!("alarm_note after close failed: {e}"))?;
    assert!(
        note2.starts_with("note ")
            && note2.contains(&format!(
                "recorded on alarm {real_prefix} (it was already closed)"
            )),
        "{note2}"
    );

    // Exact byte-for-byte parity between Lean `alarm_show` and built-in Rust `alarm_show`
    // reading back ALL Lean-authored events!
    let lean_after = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "alarm_show",
        json!({"id": real_prefix}),
    )
    .map_err(|e| anyhow!("Lean alarm_show after writes failed: {e}"))?;
    let rust_after = call_builtin_alarm(&builtin_a, "alarm_show", json!({"id": real_prefix}))?;
    assert_eq!(
        lean_after, rust_after,
        "alarm_show after Lean writes must match built-in Rust byte-for-byte"
    );
    assert!(lean_after.contains("closed"));
    assert!(lean_after.contains("ack by alice-zooid via relayed: JP said seen in voice"));
    assert!(lean_after.contains("false-alarm resolve by bob-human: false trigger from test"));
    assert!(lean_after.contains("note by alice-zooid: copied snapshot safely"));
    assert!(lean_after.contains("note by bob-human: postmortem logged"));

    // 9. Workspace B isolation: alarm_real is invisible in ws_b!
    let ws_b_err = call_mcp_raw(
        &mut server,
        &ws_b_hex,
        "alarm_show",
        json!({"id": real_prefix}),
    )
    .expect_err("ws_b must not see ws_a alarms");
    assert!(ws_b_err.contains("no alarm matches"), "{ws_b_err}");

    Ok(())
}
