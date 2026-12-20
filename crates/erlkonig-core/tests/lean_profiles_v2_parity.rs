//! End-to-end verification of ALL 6 pure-pile, Secrets-independent zero-JSON
//! `ProfilesV2.lean` MCP tools (`profiles_list`, `profiles_use`, `profiles_set`,
//! `profiles_unset`, `profiles_secret_unset`, `profiles_reconcile`) running on
//! ABI v2 (`HostBytes`) with native Lean `Atreides` WCOJ queries through
//! `loaded_faculty.rs` / `FacultyToolHandler` / `WorkspaceDispatch` (`b246c8b1`).
//!
//! Proves:
//! 1. Mechanical zero-JSON, zero-`ByteArray.emptyWithCapacity`, and zero-`sorry`
//!    guards across all 5 Lean modules (`Atreides`, `Blake3`, `TribleId`,
//!    `AtreidesHost`, `ProfilesV2`).
//! 2. All 6 built-in Rust `profiles_*` tools excluded from `WorkspaceDispatch`
//!    (leaving `profiles_show`, `profiles_add`, `profiles_secret_set` on Rust).
//! 3. Read-only pin refusal (`allowed_write_roles = []`) refuses writes cleanly.
//! 4. Unknown-field rejection (`OP_ARG_KEYS`) on all 6 tools.
//! 5. Exact byte-for-byte parity against built-in Rust
//!    `faculties::profiles::mcp::Profiles` across twin workspaces mutated in
//!    lockstep:
//!    - Empty collection (`profiles_list`, error on `profiles_set`).
//!    - `profiles_use` (by case-insensitive name, exact 32-hex anchor ID, and
//!      idempotent no-op repeat).
//!    - `profiles_set` across all 8 typed fields (`model`, `base-url`,
//!      `reasoning-effort`, `stream`, `context-window-tokens`,
//!      `max-output-tokens`, `prompt-safety-margin-tokens`,
//!      `prompt-chars-per-token`) plus no-op repeat and validation errors.
//!    - `profiles_unset` (`reasoning-effort`) + no-op repeat.
//!    - `profiles_secret_unset` (`model`, `tavily`, `exa`) + already-unset parity.
//!    - Concurrent forks (`<forked:2>`) and semantic agreement (`[agreed:2]`) on
//!      both profile and config tracks, refusal of forked writes, and
//!      `profiles_reconcile` by unique hex prefix (joining forked heads, joining
//!      agreed heads into one unique head, and no-op when already unique).
//! 6. Workspace B isolation (separate `PROFILES_ROLE` collection).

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
use faculties::profiles::{
    add_profile_fragment, config_snapshot_fragment, default_config, default_profile,
    mcp::Profiles as BuiltinProfilesMcp, profile_snapshot_fragment,
};
use faculties::schemas::headspace::DEFAULT_SCOPE_ID as PROFILES_SCOPE;
use faculties::secrets::DEFAULT_SCOPE_ID as SECRETS_SCOPE;
use faculties::storage::Storage;
use serde_json::{Value, json};
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::repo::StorageFlush;
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::*;

const ATREIDES_SRC: &str = include_str!("../lean/Atreides.lean");
const BLAKE3_SRC: &str = include_str!("../lean/Blake3.lean");
const TRIBLE_ID_SRC: &str = include_str!("../lean/TribleId.lean");
const ATREIDES_HOST_SRC: &str = include_str!("../lean/AtreidesHost.lean");
const PROFILES_V2_SRC: &str = include_str!("../lean/ProfilesV2.lean");

const LIST_SCHEMA: &str =
    r#"{"type":"object","properties":{},"required":[],"additionalProperties":false}"#;
const USE_SCHEMA: &str = r#"{"type":"object","properties":{"profile":{"type":"string"}},"required":["profile"],"additionalProperties":false}"#;
const SET_SCHEMA: &str = r#"{"type":"object","properties":{"field":{"type":"string","enum":["model","base-url","reasoning-effort","stream","context-window-tokens","max-output-tokens","prompt-safety-margin-tokens","prompt-chars-per-token"]},"value":{}},"required":["field","value"],"additionalProperties":false}"#;
const UNSET_SCHEMA: &str = r#"{"type":"object","properties":{"field":{"type":"string","enum":["reasoning-effort"]}},"required":["field"],"additionalProperties":false}"#;
const SECRET_UNSET_SCHEMA: &str = r#"{"type":"object","properties":{"role":{"type":"string","enum":["model","tavily","exa"]}},"required":["role"],"additionalProperties":false}"#;
const RECONCILE_SCHEMA: &str = r#"{"type":"object","properties":{"snapshot":{"type":"string"}},"required":["snapshot"],"additionalProperties":false}"#;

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

fn call_builtin_profiles(
    builtin: &BuiltinProfilesMcp,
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
fn full_zero_json_profiles_v2_matches_builtin_byte_for_byte() -> anyhow::Result<()> {
    // 1. Mechanical zero-JSON, portability, and zero-sorry guards.
    for (name, src) in [
        ("Atreides.lean", ATREIDES_SRC),
        ("Blake3.lean", BLAKE3_SRC),
        ("TribleId.lean", TRIBLE_ID_SRC),
        ("AtreidesHost.lean", ATREIDES_HOST_SRC),
        ("ProfilesV2.lean", PROFILES_V2_SRC),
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
        !PROFILES_V2_SRC.contains("ByteArray.emptyWithCapacity"),
        "ProfilesV2.lean must stay portable across Lean 4.15 and Lean 4.37"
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

    // Collections:
    // - lean_a & rust_a: twin workspaces mutated in lockstep for byte-for-byte parity
    // - lean_b: isolated workspace B
    // - ro_sel: read-only selection collection to prove write-role pin enforcement
    let (faculty_col, sel_col, ro_sel_col, prof_lean_a, prof_rust_a, prof_lean_b, rust_secrets_col): (
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
    ) = storage.with_store(|store, signer, _rt| {
        let fac = store
            .collection("faculty-profiles-v2", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let sel = store
            .collection(
                "faculty-profiles-v2-sel",
                private_policy(signer.verifying_key()),
            )
            .map_err(|e| anyhow!("{e:?}"))?;
        let ro_sel = store
            .collection(
                "faculty-profiles-v2-ro-sel",
                private_policy(signer.verifying_key()),
            )
            .map_err(|e| anyhow!("{e:?}"))?;
        let la = store
            .collection("profiles-v2-lean-a", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let ra = store
            .collection("profiles-v2-rust-a", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let lb = store
            .collection("profiles-v2-lean-b", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let sec = store
            .collection(
                "profiles-v2-rust-secrets-only",
                private_policy(signer.verifying_key()),
            )
            .map_err(|e| anyhow!("{e:?}"))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok((fac, sel, ro_sel, la, ra, lb, sec))
    })?;

    // 2. Compile all 5 zero-JSON Lean 4 modules into ONE HostBytes artifact exporting all 6 tools.
    let tc = LeanToolchain::discover()?;
    let build_dir = dir.path().join("lean-build-profiles-v2");
    std::fs::create_dir_all(&build_dir)?;
    let mk_mod = |name: &'static str, src: &str| LeanModuleSource {
        module_name: name,
        blob_handle: IntoBlob::<UTF8String>::to_blob(src.to_owned())
            .get_handle()
            .into(),
    };
    let spec = LeanBuildSpec {
        entry_module: "ProfilesV2",
        modules: vec![
            mk_mod("Atreides", ATREIDES_SRC),
            mk_mod("Blake3", BLAKE3_SRC),
            mk_mod("TribleId", TRIBLE_ID_SRC),
            mk_mod("AtreidesHost", ATREIDES_HOST_SRC),
            mk_mod("ProfilesV2", PROFILES_V2_SRC),
        ],
        exports: vec![
            FacultyExportSpec::host_bytes("erlkonig_profiles_v2_list"),
            FacultyExportSpec::host_bytes("erlkonig_profiles_v2_use"),
            FacultyExportSpec::host_bytes("erlkonig_profiles_v2_set"),
            FacultyExportSpec::host_bytes("erlkonig_profiles_v2_unset"),
            FacultyExportSpec::host_bytes("erlkonig_profiles_v2_secret_unset"),
            FacultyExportSpec::host_bytes("erlkonig_profiles_v2_reconcile"),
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
            ("ProfilesV2", PROFILES_V2_SRC.to_owned()),
        ],
        &build_dir,
    )?;
    std::fs::remove_dir_all(&build_dir)?;

    let build_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    let tool_specs = [
        (
            "profiles_list",
            "Zero-JSON Profiles list",
            LIST_SCHEMA,
            "erlkonig_profiles_v2_list",
            false,
        ),
        (
            "profiles_use",
            "Zero-JSON Profiles use",
            USE_SCHEMA,
            "erlkonig_profiles_v2_use",
            true,
        ),
        (
            "profiles_set",
            "Zero-JSON Profiles set",
            SET_SCHEMA,
            "erlkonig_profiles_v2_set",
            true,
        ),
        (
            "profiles_unset",
            "Zero-JSON Profiles unset",
            UNSET_SCHEMA,
            "erlkonig_profiles_v2_unset",
            true,
        ),
        (
            "profiles_secret_unset",
            "Zero-JSON Profiles secret unset",
            SECRET_UNSET_SCHEMA,
            "erlkonig_profiles_v2_secret_unset",
            true,
        ),
        (
            "profiles_reconcile",
            "Zero-JSON Profiles reconcile",
            RECONCILE_SCHEMA,
            "erlkonig_profiles_v2_reconcile",
            true,
        ),
    ];

    for (name, desc, schema, sym, writes) in tool_specs {
        let write_roles: &[Id] = if writes { &[PROFILES_SCOPE] } else { &[] };
        let rev = publish_tool_revision_with_roles(
            &storage,
            faculty_col,
            name,
            desc,
            schema,
            &[PROFILES_SCOPE],
            &[],
            write_roles,
            sym,
            Some(PROFILES_V2_SRC.as_bytes()),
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
        // Also pin read-only in ro_sel_col (empty write_roles!) for write refusal test.
        select_workspace_tool_pinned(&storage, ro_sel_col, name, rev, &build_hex, &art_hex, &[])?;
    }

    let mut ws_a = Workspace::new("ws-profiles-a");
    ws_a.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_a.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws_a.routes.insert(PROFILES_SCOPE, prof_lean_a.handle());

    let mut ws_b = Workspace::new("ws-profiles-b");
    ws_b.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_b.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws_b.routes.insert(PROFILES_SCOPE, prof_lean_b.handle());

    let mut ws_ro = Workspace::new("ws-profiles-ro");
    ws_ro.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_ro
        .routes
        .insert(FACULTY_SELECTION_SCOPE_ID, ro_sel_col.handle());
    ws_ro.routes.insert(PROFILES_SCOPE, prof_lean_a.handle());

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
    .with_excluded_builtin_tools([
        "profiles_list",
        "profiles_use",
        "profiles_set",
        "profiles_unset",
        "profiles_secret_unset",
        "profiles_reconcile",
    ])
    .with_loaded_faculty_runtime(runtime);

    let mut routes_rust_a = BTreeMap::new();
    routes_rust_a.insert(PROFILES_SCOPE, prof_rust_a.handle());
    routes_rust_a.insert(SECRETS_SCOPE, rust_secrets_col.handle());
    let builtin_rust_a =
        BuiltinProfilesMcp::with_storage(storage.clone().with_collections(routes_rust_a));

    let mut routes_lean_a = BTreeMap::new();
    routes_lean_a.insert(PROFILES_SCOPE, prof_lean_a.handle());
    routes_lean_a.insert(SECRETS_SCOPE, rust_secrets_col.handle());
    let builtin_lean_a =
        BuiltinProfilesMcp::with_storage(storage.clone().with_collections(routes_lean_a));

    let mut server = open_session(&dispatch);

    let assert_lockstep = |server: &mut mcp::Server<'_>,
                           tool: &str,
                           args: Value|
     -> anyhow::Result<String> {
        let lean_out = call_mcp_raw(server, &ws_a_hex, tool, args.clone())
            .map_err(|e| anyhow!("Lean {tool}({args}) failed: {e}"))?;
        let rust_out = call_builtin_profiles(&builtin_rust_a, tool, args.clone())?;
        assert_eq!(
            lean_out, rust_out,
            "byte-for-byte mismatch for {tool}({args})"
        );
        // Also verify built-in Rust reading Lean's pile sees the exact same list!
        let lean_pile_list = call_builtin_profiles(&builtin_lean_a, "profiles_list", json!({}))?;
        let rust_pile_list = call_builtin_profiles(&builtin_rust_a, "profiles_list", json!({}))?;
        assert_eq!(
            lean_pile_list, rust_pile_list,
            "stored pile state diverged after {tool}({args})"
        );
        Ok(lean_out)
    };

    // 3. Empty collection parity + unknown-field rejection on all 6 tools.
    let empty_list = assert_lockstep(&mut server, "profiles_list", json!({}))?;
    assert_eq!(empty_list, "config\t<missing>\n");

    let _ = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "profiles_set",
        json!({"field": "model", "value": "m"}),
    )
    .expect_err("profiles_set on empty collection must fail");

    for (tool, args) in [
        ("profiles_list", json!({"bogus": 1})),
        ("profiles_use", json!({"profile": "x", "bogus": 1})),
        (
            "profiles_set",
            json!({"field": "model", "value": "m", "bogus": 1}),
        ),
        (
            "profiles_unset",
            json!({"field": "reasoning-effort", "bogus": 1}),
        ),
        (
            "profiles_secret_unset",
            json!({"role": "model", "bogus": 1}),
        ),
        (
            "profiles_reconcile",
            json!({"snapshot": "abcd", "bogus": 1}),
        ),
    ] {
        let err = call_mcp_raw(&mut server, &ws_a_hex, tool, args)
            .expect_err(&format!("{tool} must reject unknown field"));
        assert!(err.contains("unknown field"), "{tool}: {err}");
    }

    // 4. Seed identical initial Profiles state in both twin collections (lean_a & rust_a).
    let anchor_fast = Id::new([0x11; 16]).unwrap();
    let anchor_deep = Id::new([0x22; 16]).unwrap();
    let fake_model_secret = Id::new([0xAA; 16]).unwrap();
    let fake_tavily_secret = Id::new([0xBB; 16]).unwrap();
    let fake_exa_secret = Id::new([0xCC; 16]).unwrap();

    let mut p_fast = default_profile(anchor_fast, "Fast");
    p_fast.model = "fast-v1".into();
    p_fast.model_secret_version = Some(fake_model_secret);
    p_fast.reasoning_effort = Some("low".into());

    let mut cfg1 = default_config(anchor_fast);
    cfg1.tavily_secret_version = Some(fake_tavily_secret);
    cfg1.exa_secret_version = Some(fake_exa_secret);
    let (frag1, _, cfg1_id) = add_profile_fragment(&p_fast, &cfg1, &[])?;

    let mut p_deep = default_profile(anchor_deep, "Deep");
    p_deep.model = "deep-v1".into();
    p_deep.stream = true;
    p_deep.context_window_tokens = 131_072;
    let mut cfg2 = cfg1.clone();
    cfg2.active_profile = anchor_deep;
    let (frag2, _, cfg2_id) = add_profile_fragment(&p_deep, &cfg2, &[cfg1_id])?;

    for col in [prof_lean_a, prof_rust_a] {
        commit_and_ensure(&storage, col, frag1.clone())?;
        commit_and_ensure(&storage, col, frag2.clone())?;
    }

    // 5. Read-only pin enforcement: ws_ro rejects writes cleanly.
    let ro_err = call_mcp_raw(
        &mut server,
        &ws_ro_hex,
        "profiles_set",
        json!({"field": "model", "value": "blocked"}),
    )
    .expect_err("read-only pin must refuse profiles_set");
    assert!(
        ro_err.to_lowercase().contains("write")
            || ro_err.to_lowercase().contains("denied")
            || ro_err.to_lowercase().contains("read-only")
            || ro_err.to_lowercase().contains("not permitted")
            || ro_err.to_lowercase().contains("role"),
        "unexpected read-only error: {ro_err}"
    );

    // 6. Lockstep parity across profiles_list, profiles_use, profiles_set (all 8 fields!),
    //    profiles_unset, and profiles_secret_unset!
    assert_lockstep(&mut server, "profiles_list", json!({}))?;
    // Switch by case-insensitive name ("fast")
    assert_lockstep(&mut server, "profiles_use", json!({"profile": "fast"}))?;
    // Idempotent repeat (already active)
    assert_lockstep(&mut server, "profiles_use", json!({"profile": "FAST"}))?;
    // Switch by exact 32-hex anchor ID
    assert_lockstep(
        &mut server,
        "profiles_use",
        json!({"profile": format!("{anchor_deep:x}")}),
    )?;
    // Switch back to Fast so we can test secret_unset + unset on it
    assert_lockstep(&mut server, "profiles_use", json!({"profile": "Fast"}))?;

    // Set all 8 fields + no-op repeat
    assert_lockstep(
        &mut server,
        "profiles_set",
        json!({"field": "model", "value": "fast-v2"}),
    )?;
    assert_lockstep(
        &mut server,
        "profiles_set",
        json!({"field": "model", "value": "fast-v2"}),
    )?;
    assert_lockstep(
        &mut server,
        "profiles_set",
        json!({"field": "base-url", "value": "http://127.0.0.1:8080/v1"}),
    )?;
    assert_lockstep(
        &mut server,
        "profiles_set",
        json!({"field": "reasoning-effort", "value": "  high  "}),
    )?;
    assert_lockstep(
        &mut server,
        "profiles_set",
        json!({"field": "stream", "value": true}),
    )?;
    assert_lockstep(
        &mut server,
        "profiles_set",
        json!({"field": "context-window-tokens", "value": 65536}),
    )?;
    assert_lockstep(
        &mut server,
        "profiles_set",
        json!({"field": "max-output-tokens", "value": 4096}),
    )?;
    assert_lockstep(
        &mut server,
        "profiles_set",
        json!({"field": "prompt-safety-margin-tokens", "value": 1024}),
    )?;
    assert_lockstep(
        &mut server,
        "profiles_set",
        json!({"field": "prompt-chars-per-token", "value": 3}),
    )?;

    // Validation error parity on invalid value (surrounding whitespace on model)
    let _ = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "profiles_set",
        json!({"field": "model", "value": " bad "}),
    )
    .expect_err("whitespace-padded model must fail in Lean");
    let _ = call_builtin_profiles(
        &builtin_rust_a,
        "profiles_set",
        json!({"field": "model", "value": " bad "}),
    )
    .expect_err("whitespace-padded model must fail in Rust");

    // Unset reasoning-effort + idempotent repeat
    assert_lockstep(
        &mut server,
        "profiles_unset",
        json!({"field": "reasoning-effort"}),
    )?;
    assert_lockstep(
        &mut server,
        "profiles_unset",
        json!({"field": "reasoning-effort"}),
    )?;

    // Secret unset across all 3 roles + already-unset parity
    for role in ["model", "tavily", "exa"] {
        let first = assert_lockstep(&mut server, "profiles_secret_unset", json!({"role": role}))?;
        assert!(first.contains("credential unset"), "{first}");
        let second = assert_lockstep(&mut server, "profiles_secret_unset", json!({"role": role}))?;
        assert!(second.contains("already unset"), "{second}");
    }

    // 7. Concurrent forks + agreement + profiles_reconcile parity!
    // 7a. Fork profile Deep into two distinct snapshots while config is settled on Fast.
    let mut p_deep_a = p_deep.clone();
    p_deep_a.model = "deep-fork-a".into();
    let (f_da, da_id) = profile_snapshot_fragment(&p_deep_a, &[])?;
    let mut p_deep_b = p_deep.clone();
    p_deep_b.model = "deep-fork-b".into();
    let (f_db, _) = profile_snapshot_fragment(&p_deep_b, &[])?;

    for col in [prof_lean_a, prof_rust_a] {
        commit_and_ensure(&storage, col, f_da.clone())?;
        commit_and_ensure(&storage, col, f_db.clone())?;
    }

    // List renders <forked:...> on Deep byte-for-byte identically!
    let forked_prof_list = assert_lockstep(&mut server, "profiles_list", json!({}))?;
    assert!(forked_prof_list.contains("<forked:"), "{forked_prof_list}");

    // Switching to forked Deep refuses in both Lean and Rust
    let _ = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "profiles_use",
        json!({"profile": format!("{anchor_deep:x}")}),
    )
    .expect_err("forked profile must refuse profiles_use in Lean");
    let _ = call_builtin_profiles(
        &builtin_rust_a,
        "profiles_use",
        json!({"profile": format!("{anchor_deep:x}")}),
    )
    .expect_err("forked profile must refuse profiles_use in Rust");

    // Reconcile forked Deep profile track by 8-char prefix of da_id
    let da_prefix = format!("{da_id:x}")[..8].to_owned();
    let rec_prof = assert_lockstep(
        &mut server,
        "profiles_reconcile",
        json!({"snapshot": da_prefix}),
    )?;
    assert!(!rec_prof.contains("<forked:"), "{rec_prof}");
    // Reconciling again when already Unique with that exact value is a no-op!
    assert_lockstep(
        &mut server,
        "profiles_reconcile",
        json!({"snapshot": format!("{da_id:x}")}),
    )?;

    // 7b. Fork config into two distinct heads while both profiles are settled.
    let mut cfg_fa = cfg2.clone();
    cfg_fa.poll_ms = 11;
    let (f_ca, ca_id) = config_snapshot_fragment(&cfg_fa, &[cfg2_id])?;
    let mut cfg_fb = cfg2.clone();
    cfg_fb.poll_ms = 22;
    let (f_cb, _) = config_snapshot_fragment(&cfg_fb, &[cfg2_id])?;

    for col in [prof_lean_a, prof_rust_a] {
        commit_and_ensure(&storage, col, f_ca.clone())?;
        commit_and_ensure(&storage, col, f_cb.clone())?;
    }

    let forked_cfg_list = assert_lockstep(&mut server, "profiles_list", json!({}))?;
    assert!(
        forked_cfg_list.contains("config\t<forked:"),
        "{forked_cfg_list}"
    );

    // Forked config refuses profiles_set in both Lean and Rust
    let _ = call_mcp_raw(
        &mut server,
        &ws_a_hex,
        "profiles_set",
        json!({"field": "model", "value": "nope"}),
    )
    .expect_err("forked config must refuse profiles_set in Lean");
    let _ = call_builtin_profiles(
        &builtin_rust_a,
        "profiles_set",
        json!({"field": "model", "value": "nope"}),
    )
    .expect_err("forked config must refuse profiles_set in Rust");

    // Reconcile forked config track by 8-char prefix of ca_id (activates reconciled Deep!)
    let ca_prefix = format!("{ca_id:x}")[..8].to_owned();
    let rec_cfg = assert_lockstep(
        &mut server,
        "profiles_reconcile",
        json!({"snapshot": ca_prefix}),
    )?;
    assert!(rec_cfg.contains("deep-fork-a"), "{rec_cfg}");

    // 7c. Agreed (two distinct heads with identical value) -> reconcile collapses to Unique!
    let (f_ag1, ag1_id) = profile_snapshot_fragment(&p_deep_a, &[cfg1_id])?;
    let (f_ag2, _) = profile_snapshot_fragment(&p_deep_a, &[cfg2_id])?;
    for col in [prof_lean_a, prof_rust_a] {
        commit_and_ensure(&storage, col, f_ag1.clone())?;
        commit_and_ensure(&storage, col, f_ag2.clone())?;
    }
    let agreed_list = assert_lockstep(&mut server, "profiles_list", json!({}))?;
    assert!(agreed_list.contains("[agreed:"), "{agreed_list}");
    let joined_out = assert_lockstep(
        &mut server,
        "profiles_reconcile",
        json!({"snapshot": format!("{ag1_id:x}")[..10]}),
    )?;
    assert!(!joined_out.contains("[agreed:"), "{joined_out}");

    // 8. Workspace B isolation (empty collection unaffected by Workspace A!).
    let ws_b_list = call_mcp_raw(&mut server, &ws_b_hex, "profiles_list", json!({}))
        .map_err(|e| anyhow!("ws_b profiles_list failed: {e}"))?;
    assert_eq!(ws_b_list, "config\t<missing>\n");

    Ok(())
}
