//! End-to-end verification of migrating the ENTIRE `Decisions` faculty (all 7/7
//! MCP tools: `decisions_propose`, `decisions_factor`, `decisions_resolve`,
//! `decisions_reconcile`, `decisions_list`, `decisions_show`,
//! `decisions_resolve_id`) into proved Lean 4 (`Decisions.lean`) over our
//! domain-agnostic workspace-loaded faculty substrate (`b246c8b1`), with ALL 7
//! built-in Rust `Decisions` tools excluded from `WorkspaceDispatch`.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::sync::Arc;

use anyhow::anyhow;
use ed25519_dalek::SigningKey;
use erlkonig_core::config::NodeBinding;
use erlkonig_core::init;
use erlkonig_core::lean_faculty::{
    ACTION_FACULTY_COMPILE, LeanBuildSpec, LeanExportSpec, LeanModuleSource, LeanToolchain,
    build_input_resource, compile_authorized,
};
use erlkonig_core::loaded_faculty::{
    FACULTY_SCOPE_ID, FACULTY_SELECTION_SCOPE_ID, LeanWorkspaceFacultyRuntime,
    LoadedFacultyRuntime, publish_tool_revision, publish_tool_revision_with_writes,
    select_workspace_tool_pinned, select_workspace_tool_pinned_with_writes,
};
use erlkonig_core::node_store::NodeStore;
use erlkonig_core::paths::Layout;
use erlkonig_core::workspace::Workspace;
use erlkonig_core::workspace_dispatch::WorkspaceDispatch;
use faculties::decisions::{self, Decisions, ListOptions};
use faculties::mcp::{self, Bytes};
use faculties::schemas::decide::{self, DEFAULT_SCOPE_ID as DECISIONS_SCOPE, RESULT_BENIGN};
use faculties::storage::{Storage, read_fact_collection};
use serde_json::{Value, json};
use triblespace::core::capability::{CapabilityProof, capability_action};
use triblespace::core::collection::{
    Collection, CollectionHandle, CollectionStoreExt, private_policy,
};
use triblespace::core::metadata;
use triblespace::core::repo::{BlobStorePut, CapabilityProofStore, StorageFlush};
use triblespace::prelude::*;

const GOALS_LIST_SRC: &str = include_str!("../lean/GoalsList.lean");
const GOALS_READ_SRC: &str = include_str!("../lean/GoalsRead.lean");
const GOALS_WRITE_SRC: &str = include_str!("../lean/GoalsWrite.lean");
const DECISIONS_SRC: &str = include_str!("../lean/Decisions.lean");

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

struct Fixture {
    _dir: tempfile::TempDir,
    layout: Layout,
    signer: SigningKey,
    storage: Storage,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        let signer = init::prepare(&layout.bootstrap()).unwrap();
        let storage = Storage::shared_with_daemon(
            layout.default_pile(),
            Some(layout.default_key()),
            Some(signer.verifying_key()),
        );
        Self {
            _dir: dir,
            layout,
            signer,
            storage,
        }
    }

    fn binding(&self) -> NodeBinding {
        NodeBinding {
            pile: self.layout.default_pile(),
            key: self.layout.default_key(),
            signer: self.signer.verifying_key().to_bytes(),
        }
    }

    fn private_collection(&self, name: &str) -> Collection<blobencodings::SimpleArchive> {
        self.storage
            .with_store(|store, signer, _runtime| {
                let col = store
                    .collection(name, private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("create collection {name}: {e:?}"))?;
                store
                    .flush()
                    .map_err(|e| anyhow!("flush collection {name}: {e:?}"))?;
                Ok(col)
            })
            .unwrap()
    }

    fn register_workspace(
        &self,
        label: &str,
        routes: impl IntoIterator<Item = (Id, CollectionHandle)>,
    ) -> Id {
        let mut ws = Workspace::new(label);
        ws.routes = routes.into_iter().collect();
        let mut store = NodeStore::open(&self.layout.default_pile(), self.signer.clone()).unwrap();
        let view = store.config().unwrap();
        let id = store.put_workspace(&view, &ws).unwrap();
        store.close().unwrap();
        id
    }

    fn dispatch(
        &self,
        runtime: Arc<dyn LoadedFacultyRuntime>,
        excluded_builtins: &[&str],
    ) -> WorkspaceDispatch {
        let pile = self.layout.default_pile();
        let signer = self.signer.clone();
        WorkspaceDispatch::with_shared_storage(self.binding(), self.storage.clone(), move || {
            let mut node = NodeStore::open(&pile, signer.clone())?;
            let view = node.config()?;
            node.close()?;
            Ok(view)
        })
        .unwrap()
        .with_excluded_builtin_tools(excluded_builtins.iter().copied())
        .with_loaded_faculty_runtime(runtime)
    }

    fn storage_for_decisions(&self, handle: CollectionHandle) -> Storage {
        let mut routes = BTreeMap::new();
        routes.insert(DECISIONS_SCOPE, handle);
        self.storage.clone().with_collections(routes)
    }
}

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

fn call_mcp_raw(server: &mut mcp::Server<'_>, name: &str, args: Value) -> Result<Value, String> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": args,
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
    if result["isError"].as_bool() == Some(true) {
        let msg = result["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        return Err(msg);
    }
    Ok(result)
}

fn call_mcp_text(server: &mut mcp::Server<'_>, name: &str, args: Value) -> String {
    let result = call_mcp_raw(server, name, args)
        .unwrap_or_else(|err| panic!("tool {name} unexpectedly failed: {err}"));
    result["content"]
        .as_array()
        .unwrap()
        .first()
        .and_then(|item| item["text"].as_str())
        .unwrap_or("")
        .to_owned()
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
fn full_lean_decisions_faculty_matches_builtin_byte_for_byte() {
    let res_attr_hex = format!("{:x}", decide::resolution::result.id());
    assert!(
        DECISIONS_SRC.contains(&res_attr_hex),
        "Decisions.lean ATTR_RES_RESULT must match derived resolution::result.id() = {res_attr_hex}"
    );

    let tc = LeanToolchain::discover().expect("Lean 4 toolchain required on test host");
    let f = Fixture::new();
    let k_root = SigningKey::from_bytes(&[107; 32]);
    let trust = vec![k_root.verifying_key()];
    let one = NonZeroUsize::new(1).unwrap();
    let node_pub = f.signer.verifying_key();

    let (h_list, h_read, h_write, h_dec) = f
        .storage
        .with_store(|store, _signer, _runtime| {
            let hl: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
                store.put(GOALS_LIST_SRC.to_owned()).unwrap();
            let hr: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
                store.put(GOALS_READ_SRC.to_owned()).unwrap();
            let hw: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
                store.put(GOALS_WRITE_SRC.to_owned()).unwrap();
            let hd: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
                store.put(DECISIONS_SRC.to_owned()).unwrap();
            store.flush().unwrap();
            Ok((hl, hr, hw, hd))
        })
        .unwrap();

    let spec = LeanBuildSpec {
        entry_module: "Decisions",
        modules: vec![
            LeanModuleSource {
                module_name: "GoalsList",
                blob_handle: h_list,
            },
            LeanModuleSource {
                module_name: "GoalsRead",
                blob_handle: h_read,
            },
            LeanModuleSource {
                module_name: "GoalsWrite",
                blob_handle: h_write,
            },
            LeanModuleSource {
                module_name: "Decisions",
                blob_handle: h_dec,
            },
        ],
        exports: vec![
            LeanExportSpec::utf8("erlkonig_decisions_propose"),
            LeanExportSpec::utf8("erlkonig_decisions_factor"),
            LeanExportSpec::utf8("erlkonig_decisions_resolve"),
            LeanExportSpec::utf8("erlkonig_decisions_reconcile"),
            LeanExportSpec::utf8("erlkonig_decisions_list"),
            LeanExportSpec::utf8("erlkonig_decisions_show"),
            LeanExportSpec::utf8("erlkonig_decisions_resolve_id"),
        ],
    };
    let build_inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();
    f.storage
        .with_store(|store, _signer, _runtime| {
            let cap_blob = IntoBlob::<blobencodings::SimpleArchive>::to_blob(
                entity! { capability_action: ACTION_FACULTY_COMPILE }
                    .facts()
                    .clone(),
            );
            let cap_h = store.put(cap_blob).unwrap();
            store
                .insert_proof(CapabilityProof::new(build_inputs, &k_root, cap_h, node_pub))
                .unwrap();
            store.flush().unwrap();
            Ok(())
        })
        .unwrap();

    let build_dir = f._dir.path().join("lean-build-decisions");
    let compiled = f
        .storage
        .with_store(|store, _signer, _runtime| {
            let snap = store.snapshot()?;
            compile_authorized(&snap, &tc, &trust, node_pub, one, &spec, &build_dir)
                .map_err(|e| anyhow!("compile Decisions.lean: {e}"))
        })
        .unwrap();
    std::fs::remove_dir_all(&build_dir).unwrap();

    let build_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    let dec_a = f.private_collection("decisions-a");
    let dec_b = f.private_collection("decisions-b");
    let fac_col = f.private_collection("fac-defs-decisions");
    let sel_a = f.private_collection("fac-sel-dec-a");
    let sel_b = f.private_collection("fac-sel-dec-b");

    for (name, schema, sym) in [
        ("decisions_list", LIST_SCHEMA, "erlkonig_decisions_list"),
        ("decisions_show", SHOW_SCHEMA, "erlkonig_decisions_show"),
        (
            "decisions_resolve_id",
            RESOLVE_ID_SCHEMA,
            "erlkonig_decisions_resolve_id",
        ),
    ] {
        let rev = publish_tool_revision(
            &f.storage,
            fac_col,
            name,
            &format!("Lean 4 proved {name}"),
            schema,
            &[DECISIONS_SCOPE],
            sym,
            Some(DECISIONS_SRC.as_bytes()),
            Some(&compiled.bytes),
            Some(&build_hex),
            Some(&art_hex),
            &[],
        )
        .unwrap();
        for sel in [sel_a, sel_b] {
            select_workspace_tool_pinned(&f.storage, sel, name, rev, &build_hex, &art_hex, &[])
                .unwrap();
        }
    }

    for (name, schema, sym) in [
        (
            "decisions_propose",
            PROPOSE_SCHEMA,
            "erlkonig_decisions_propose",
        ),
        (
            "decisions_factor",
            FACTOR_SCHEMA,
            "erlkonig_decisions_factor",
        ),
        (
            "decisions_resolve",
            RESOLVE_SCHEMA,
            "erlkonig_decisions_resolve",
        ),
        (
            "decisions_reconcile",
            RESOLVE_SCHEMA,
            "erlkonig_decisions_reconcile",
        ),
    ] {
        let rev = publish_tool_revision_with_writes(
            &f.storage,
            fac_col,
            name,
            &format!("Lean 4 proved {name}"),
            schema,
            &[DECISIONS_SCOPE],
            &[DECISIONS_SCOPE],
            sym,
            Some(DECISIONS_SRC.as_bytes()),
            Some(&compiled.bytes),
            Some(&build_hex),
            Some(&art_hex),
            &[],
        )
        .unwrap();
        select_workspace_tool_pinned_with_writes(
            &f.storage,
            sel_a,
            name,
            rev,
            &build_hex,
            &art_hex,
            &[DECISIONS_SCOPE],
            &[],
        )
        .unwrap();
    }

    let ws_a = f.register_workspace(
        "Decisions WS A",
        [
            (DECISIONS_SCOPE, dec_a.handle()),
            (FACULTY_SCOPE_ID, fac_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_a.handle()),
        ],
    );
    let ws_b = f.register_workspace(
        "Decisions WS B (Empty)",
        [
            (DECISIONS_SCOPE, dec_b.handle()),
            (FACULTY_SCOPE_ID, fac_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_b.handle()),
        ],
    );
    let ws_a_hex = format!("{ws_a:X}");
    let ws_b_hex = format!("{ws_b:X}");

    let trusted = BTreeSet::from([sel_a.handle(), sel_b.handle()]);
    let runtime = Arc::new(LeanWorkspaceFacultyRuntime::with_host_trusted_collections(
        trusted.clone(),
    ));
    let dispatch = f.dispatch(runtime, ALL_SEVEN_DECISIONS_TOOLS);
    let mut server = open_session(&dispatch);

    // Empty list parity
    let rust_dec_a = Decisions::with_storage(f.storage_for_decisions(dec_a.handle()));
    assert_eq!(
        call_mcp_text(
            &mut server,
            "decisions_list",
            json!({ "workspace": ws_a_hex })
        ),
        "(no decisions)\n"
    );

    // 1. Propose Decision 1 (balanced pro+con -> resolved with `benign` result tag)
    let about_hex = "abcdef0123456789abcdef0123456789";
    let prop1_out = call_mcp_text(
        &mut server,
        "decisions_propose",
        json!({
            "workspace": ws_a_hex,
            "title": "Use Lean 4 for workspace faculties",
            "context": "Line one of context\nLine two of context",
            "about": about_hex,
        }),
    );
    let dec1_hex = prop1_out
        .trim()
        .strip_prefix("Proposed decision ")
        .unwrap()
        .to_owned();
    let dec1_id = Id::from_hex(&dec1_hex).unwrap();

    // Add pro factor, then confirm non-forced resolve is refused (0 cons!)
    let fac_pro_out = call_mcp_text(
        &mut server,
        "decisions_factor",
        json!({
            "workspace": ws_a_hex,
            "decision": &dec1_hex[..8],
            "text": "Machine-checked proofs guard domain invariants",
            "side": "pro",
        }),
    );
    let fac_pro_hex = fac_pro_out
        .trim()
        .strip_prefix("Added pro factor ")
        .unwrap()
        .strip_suffix(&format!(" to {dec1_hex}"))
        .unwrap()
        .to_owned();
    let fac_pro_id = Id::from_hex(&fac_pro_hex).unwrap();

    let need_con_err = call_mcp_raw(
        &mut server,
        "decisions_resolve",
        json!({
            "workspace": ws_a_hex,
            "decision": &dec1_hex[..8],
            "outcome": "Premature resolve",
        }),
    )
    .expect_err("non-forced resolve without con must fail");
    assert!(
        need_con_err.contains("at least one pro and one con (have 1 pro, 0 con)"),
        "{need_con_err}"
    );

    // Add con factor -> now non-forced resolve with `result: "benign"` succeeds!
    let fac_con_out = call_mcp_text(
        &mut server,
        "decisions_factor",
        json!({
            "workspace": ws_a_hex,
            "decision": &dec1_hex[..8],
            "text": "Requires Lean toolchain on build host",
            "side": "con",
        }),
    );
    let fac_con_hex = fac_con_out
        .trim()
        .strip_prefix("Added con factor ")
        .unwrap()
        .strip_suffix(&format!(" to {dec1_hex}"))
        .unwrap()
        .to_owned();
    let fac_con_id = Id::from_hex(&fac_con_hex).unwrap();

    let res1_out = call_mcp_text(
        &mut server,
        "decisions_resolve",
        json!({
            "workspace": ws_a_hex,
            "decision": &dec1_hex[..8],
            "outcome": "Adopt Lean 4 for workspace faculties.\nSecond line of outcome.",
            "result": "benign",
        }),
    );
    let res1_lines: Vec<&str> = res1_out.lines().collect();
    assert_eq!(res1_lines.len(), 2, "{res1_out}");
    let head1_hex = res1_lines[0]
        .strip_prefix(&format!("Resolved decision {dec1_hex} at "))
        .unwrap()
        .to_owned();
    let head1_id = Id::from_hex(&head1_hex).unwrap();
    assert_eq!(res1_lines[1], format!("Result: benign ({RESULT_BENIGN:x})"));

    // Verify exact intrinsic ID parity on `head1_id` against `decisions::resolution_fragment`!
    let head1_finished = f
        .storage_for_decisions(dec_a.handle())
        .with_store(|store, signer, runtime| {
            let col = f
                .storage_for_decisions(dec_a.handle())
                .open_collection_read(store, DECISIONS_SCOPE, signer.verifying_key(), runtime)?;
            let snap = store.snapshot()?;
            let (facts, _) = read_fact_collection(col, &snap)?;
            let at = find!(
                t: decisions::IntervalValue,
                pattern!(&facts, [{ head1_id @ metadata::finished_at: ?t }])
            )
            .next()
            .unwrap();
            Ok(at)
        })
        .unwrap();
    let (_, expected_head1_id) = decisions::resolution_fragment(
        dec1_id,
        "Adopt Lean 4 for workspace faculties.\nSecond line of outcome.",
        Some(RESULT_BENIGN),
        false,
        &[fac_pro_id, fac_con_id],
        &[],
        head1_finished,
    )
    .unwrap();
    assert_eq!(
        head1_id, expected_head1_id,
        "Lean resolution head must derive the exact same intrinsic ID as decisions::resolution_fragment"
    );

    // Adding a factor or resolving again on a resolved decision MUST fail!
    let closed_fac_err = call_mcp_raw(
        &mut server,
        "decisions_factor",
        json!({ "workspace": ws_a_hex, "decision": &dec1_hex[..8], "text": "Late factor", "side": "pro" }),
    )
    .expect_err("adding factor to resolved decision must fail");
    assert!(
        closed_fac_err.contains("is already resolved at head"),
        "{closed_fac_err}"
    );

    let no_fork_err = call_mcp_raw(
        &mut server,
        "decisions_reconcile",
        json!({ "workspace": ws_a_hex, "decision": &dec1_hex[..8], "outcome": "No fork", "force": true }),
    )
    .expect_err("reconciling a unique resolution must fail");
    assert!(
        no_fork_err.contains("there is no fork to reconcile"),
        "{no_fork_err}"
    );

    // 2. Propose Decision 2 -> forced resolution without factors (`force: true`, prose-only)
    let prop2_out = call_mcp_text(
        &mut server,
        "decisions_propose",
        json!({
            "workspace": ws_a_hex,
            "title": "Emergency forced decision",
        }),
    );
    let dec2_hex = prop2_out
        .trim()
        .strip_prefix("Proposed decision ")
        .unwrap()
        .to_owned();
    let res2_out = call_mcp_text(
        &mut server,
        "decisions_resolve",
        json!({
            "workspace": ws_a_hex,
            "decision": &dec2_hex[..8],
            "outcome": "Forced through with explicit audit trail",
            "force": true,
        }),
    );
    assert!(res2_out.contains("Result: none — no gate will read this outcome"));
    assert!(res2_out.contains("Resolution is explicitly forced"));

    // 3. Propose Decision 3 -> inject two concurrent divergent heads -> verify FORKED -> reconcile!
    let prop3_out = call_mcp_text(
        &mut server,
        "decisions_propose",
        json!({
            "workspace": ws_a_hex,
            "title": "Forked decision needing reconciliation",
        }),
    );
    let dec3_hex = prop3_out
        .trim()
        .strip_prefix("Proposed decision ")
        .unwrap()
        .to_owned();
    let dec3_id = Id::from_hex(&dec3_hex).unwrap();

    f.storage
        .with_store(|store, signer, runtime| {
            let now1 = faculties::clock::point_now()?;
            let (f1, _) = decisions::resolution_fragment(
                dec3_id,
                "Peer A chooses option Alpha",
                None,
                true,
                &[],
                &[],
                now1,
            )?;
            let (f2, _) = decisions::resolution_fragment(
                dec3_id,
                "Peer B chooses option Beta",
                Some(RESULT_BENIGN),
                true,
                &[],
                &[],
                now1,
            )?;
            store.commit(dec_a, signer, f1)?;
            store.commit(dec_a, signer, f2)?;
            runtime.block_on(faculties::storage::ensure_downstream(store, dec_a, signer))?;
            store.flush()?;
            Ok(())
        })
        .unwrap();

    // Check FORKED parity BEFORE reconciling!
    assert_eq!(
        call_mcp_text(
            &mut server,
            "decisions_list",
            json!({ "workspace": ws_a_hex })
        ),
        render_builtin_list(&rust_dec_a, ListOptions::default()),
        "decisions_list (open+forked) parity before reconcile"
    );
    assert_eq!(
        call_mcp_text(
            &mut server,
            "decisions_show",
            json!({ "workspace": ws_a_hex, "decision": &dec3_hex[..8] }),
        ),
        render_builtin_show(&rust_dec_a, &dec3_hex[..8]),
        "decisions_show FORKED parity"
    );

    // Reconcile the 2 divergent heads!
    let rec3_out = call_mcp_text(
        &mut server,
        "decisions_reconcile",
        json!({
            "workspace": ws_a_hex,
            "decision": &dec3_hex[..8],
            "outcome": "Reconciled on unified option Gamma",
            "result": "benign",
            "force": true,
        }),
    );
    assert!(rec3_out.starts_with(&format!("Reconciled 2 resolution heads for {dec3_hex} at ")));
    assert!(rec3_out.contains("Reconciliation is explicitly forced"));

    // 4. Propose Decision 4 -> open (remains in default `decisions_list`)
    let prop4_out = call_mcp_text(
        &mut server,
        "decisions_propose",
        json!({
            "workspace": ws_a_hex,
            "title": "Still open decision",
        }),
    );
    let dec4_hex = prop4_out
        .trim()
        .strip_prefix("Proposed decision ")
        .unwrap()
        .to_owned();

    // Full byte-for-byte parity across ALL list modes, show, and resolve_id!
    for (all, forced) in [(false, false), (true, false), (false, true)] {
        assert_eq!(
            call_mcp_text(
                &mut server,
                "decisions_list",
                json!({ "workspace": ws_a_hex, "all": all, "forced": forced }),
            ),
            render_builtin_list(&rust_dec_a, ListOptions { all, forced }),
            "decisions_list(all={all}, forced={forced}) parity"
        );
    }

    for did in [&dec1_hex, &dec2_hex, &dec3_hex, &dec4_hex] {
        assert_eq!(
            call_mcp_text(
                &mut server,
                "decisions_show",
                json!({ "workspace": ws_a_hex, "decision": &did[..8] }),
            ),
            render_builtin_show(&rust_dec_a, &did[..8]),
            "decisions_show parity for {did}"
        );
        assert_eq!(
            call_mcp_text(
                &mut server,
                "decisions_resolve_id",
                json!({ "workspace": ws_a_hex, "prefix": &did[..8] }),
            ),
            format!("{did}\n"),
            "decisions_resolve_id parity for {did}"
        );
    }

    // Cross-workspace isolation
    assert_eq!(
        call_mcp_text(
            &mut server,
            "decisions_list",
            json!({ "workspace": ws_b_hex, "all": true }),
        ),
        "(no decisions)\n"
    );

    // Cold restart + confirm all 7 Decisions tools are served purely from Lean 4
    drop(server);
    drop(dispatch);
    let cold_runtime = Arc::new(LeanWorkspaceFacultyRuntime::with_host_trusted_collections(
        trusted,
    ));
    let cold_dispatch = f.dispatch(cold_runtime, ALL_SEVEN_DECISIONS_TOOLS);
    let mut cold_server = open_session(&cold_dispatch);
    assert_eq!(
        call_mcp_text(
            &mut cold_server,
            "decisions_list",
            json!({ "workspace": ws_a_hex, "all": true }),
        ),
        render_builtin_list(
            &rust_dec_a,
            ListOptions {
                all: true,
                forced: false
            }
        ),
        "cold-restart decisions_list parity"
    );
}
