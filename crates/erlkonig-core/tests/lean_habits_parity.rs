//! End-to-end verification of migrating the `Habits` faculty (all 8/8 MCP
//! tools: `habit_add`, `habit_list`, `habit_show`, `habit_due`, `habit_done`,
//! `habit_pause`, `habit_resume`, `habit_check`) into proved Lean 4
//! (`Habits.lean`) over our domain-agnostic workspace-loaded faculty substrate
//! (`b246c8b1`), with ZERO Rust host changes and ALL 8 built-in Rust `Habits`
//! tools excluded from `WorkspaceDispatch`.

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
    LoadedFacultyRuntime, publish_tool_revision, publish_tool_revision_with_roles,
    publish_tool_revision_with_writes, select_workspace_tool_pinned,
    select_workspace_tool_pinned_with_roles, select_workspace_tool_pinned_with_writes,
};
use erlkonig_core::node_store::NodeStore;
use erlkonig_core::paths::Layout;
use erlkonig_core::workspace::Workspace;
use erlkonig_core::workspace_dispatch::WorkspaceDispatch;
use faculties::habits::{self, DeclaredState, Habits};
use faculties::mcp::{self, Bytes, Faculty};
use faculties::relations::{ProfileInput, Relations};
use faculties::schemas::habit::{self, DEFAULT_SCOPE_ID as HABIT_SCOPE};
use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS_SCOPE;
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
const HABITS_SRC: &str = include_str!("../lean/Habits.lean");

const EMPTY_SCHEMA: &str = r#"{"type":"object","properties":{},"additionalProperties":false}"#;
const SELECTOR_SCHEMA: &str = r#"{"type":"object","properties":{"habit":{"type":"string"}},"required":["habit"],"additionalProperties":false}"#;
const ADD_SCHEMA: &str = r#"{"type":"object","properties":{"label":{"type":"string"},"when":{"type":"string"},"nudge":{"type":"string"},"script":{"type":"string"},"script_file_id":{"type":"string","pattern":"^[0-9a-fA-F]{32}$"},"script_path":{"type":"string"},"supersedes":{"type":"array","items":{"type":"string"},"default":[]},"personas":{"type":"array","items":{"type":"string"},"default":[]}},"required":["label","when","nudge"],"additionalProperties":false}"#;
const LIST_SCHEMA: &str = r#"{"type":"object","properties":{"evaluate_conditions":{"type":"boolean","default":false}},"additionalProperties":false}"#;

const ALL_EIGHT_HABITS_TOOLS: &[&str] = &[
    "habit_add",
    "habit_list",
    "habit_show",
    "habit_due",
    "habit_done",
    "habit_pause",
    "habit_resume",
    "habit_check",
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

    fn storage_for_habits(
        &self,
        habit_handle: CollectionHandle,
        relations_handle: Option<CollectionHandle>,
    ) -> Storage {
        let mut routes = BTreeMap::new();
        routes.insert(HABIT_SCOPE, habit_handle);
        if let Some(rel) = relations_handle {
            routes.insert(RELATIONS_SCOPE, rel);
        }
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
fn full_lean_habits_faculty_matches_builtin_byte_for_byte() {
    let label_hex = format!("{:x}", habit::attrs::label.id());
    let state_hex = format!("{:x}", habit::attrs::state.id());
    let script_hex = format!("{:x}", habit::attrs::script.id());
    let persona_hex = format!("{:x}", habit::attrs::persona.id());
    assert!(
        HABITS_SRC.contains(&label_hex)
            && HABITS_SRC.contains(&state_hex)
            && HABITS_SRC.contains(&script_hex)
            && HABITS_SRC.contains(&persona_hex),
        "Habits.lean derived attr IDs must match Rust:\n  label={label_hex}\n  state={state_hex}\n  script={script_hex}\n  persona={persona_hex}"
    );

    let tc = LeanToolchain::discover().expect("Lean 4 toolchain required on test host");
    let f = Fixture::new();
    let k_root = SigningKey::from_bytes(&[109; 32]);
    let trust = vec![k_root.verifying_key()];
    let one = NonZeroUsize::new(1).unwrap();
    let node_pub = f.signer.verifying_key();

    let (h_list, h_read, h_write, h_hab) = f
        .storage
        .with_store(|store, _signer, _runtime| {
            let hl: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
                store.put(GOALS_LIST_SRC.to_owned()).unwrap();
            let hr: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
                store.put(GOALS_READ_SRC.to_owned()).unwrap();
            let hw: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
                store.put(GOALS_WRITE_SRC.to_owned()).unwrap();
            let hh: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
                store.put(HABITS_SRC.to_owned()).unwrap();
            store.flush().unwrap();
            Ok((hl, hr, hw, hh))
        })
        .unwrap();

    let spec = LeanBuildSpec {
        entry_module: "Habits",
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
                module_name: "Habits",
                blob_handle: h_hab,
            },
        ],
        exports: vec![
            LeanExportSpec::utf8("erlkonig_habit_add"),
            LeanExportSpec::utf8("erlkonig_habit_list"),
            LeanExportSpec::utf8("erlkonig_habit_show"),
            LeanExportSpec::utf8("erlkonig_habit_due"),
            LeanExportSpec::utf8("erlkonig_habit_done"),
            LeanExportSpec::utf8("erlkonig_habit_pause"),
            LeanExportSpec::utf8("erlkonig_habit_resume"),
            LeanExportSpec::utf8("erlkonig_habit_check"),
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

    let build_dir = f._dir.path().join("lean-build-habits");
    let compiled = f
        .storage
        .with_store(|store, _signer, _runtime| {
            let snap = store.snapshot()?;
            compile_authorized(&snap, &tc, &trust, node_pub, one, &spec, &build_dir)
                .map_err(|e| anyhow!("compile Habits.lean: {e}"))
        })
        .unwrap();
    std::fs::remove_dir_all(&build_dir).unwrap();

    let build_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    let hab_a = f.private_collection("habits-a");
    let hab_b = f.private_collection("habits-b");
    let rel_a = f.private_collection("relations-a");
    let fac_col = f.private_collection("fac-defs-habits");
    let sel_a = f.private_collection("fac-sel-hab-a");
    let sel_b = f.private_collection("fac-sel-hab-b");

    // Seed one person in Relations to test persona label resolution in `habit_add`.
    let rel_storage_a = f.storage_for_habits(hab_a.handle(), Some(rel_a.handle()));
    let rel_ops = Relations::with_storage(rel_storage_a.clone());
    let liora_person_id = rel_ops
        .add(
            ProfileInput {
                label: "liora-dikap-nufuh".to_owned(),
                aliases: vec!["dikap".to_owned()],
                ..Default::default()
            },
            None,
            &[],
        )
        .unwrap()
        .value
        .person;
    let liora_hex = format!("{liora_person_id:x}");

    // Publish & select read-only tools.
    for (name, schema, sym) in [
        ("habit_list", LIST_SCHEMA, "erlkonig_habit_list"),
        ("habit_show", SELECTOR_SCHEMA, "erlkonig_habit_show"),
        ("habit_due", EMPTY_SCHEMA, "erlkonig_habit_due"),
        ("habit_check", EMPTY_SCHEMA, "erlkonig_habit_check"),
    ] {
        let rev = publish_tool_revision(
            &f.storage,
            fac_col,
            name,
            &format!("Lean 4 proved {name}"),
            schema,
            &[HABIT_SCOPE],
            sym,
            Some(HABITS_SRC.as_bytes()),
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

    // Publish & select `habit_add` (optional Relations role, writes HABIT_SCOPE).
    {
        let rev = publish_tool_revision_with_roles(
            &f.storage,
            fac_col,
            "habit_add",
            "Lean 4 proved habit_add",
            ADD_SCHEMA,
            &[HABIT_SCOPE],
            &[RELATIONS_SCOPE],
            &[HABIT_SCOPE],
            "erlkonig_habit_add",
            Some(HABITS_SRC.as_bytes()),
            Some(&compiled.bytes),
            Some(&build_hex),
            Some(&art_hex),
            &[],
        )
        .unwrap();
        select_workspace_tool_pinned_with_roles(
            &f.storage,
            sel_a,
            "habit_add",
            rev,
            &build_hex,
            &art_hex,
            &[RELATIONS_SCOPE],
            &[HABIT_SCOPE],
            &[],
        )
        .unwrap();
    }

    // Publish & select write tools (`habit_done`, `habit_pause`, `habit_resume`).
    for (name, schema, sym) in [
        ("habit_done", SELECTOR_SCHEMA, "erlkonig_habit_done"),
        ("habit_pause", SELECTOR_SCHEMA, "erlkonig_habit_pause"),
        ("habit_resume", SELECTOR_SCHEMA, "erlkonig_habit_resume"),
    ] {
        let rev = publish_tool_revision_with_writes(
            &f.storage,
            fac_col,
            name,
            &format!("Lean 4 proved {name}"),
            schema,
            &[HABIT_SCOPE],
            &[HABIT_SCOPE],
            sym,
            Some(HABITS_SRC.as_bytes()),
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
            &[HABIT_SCOPE],
            &[],
        )
        .unwrap();
    }

    let ws_a = f.register_workspace(
        "Habits WS A",
        [
            (HABIT_SCOPE, hab_a.handle()),
            (RELATIONS_SCOPE, rel_a.handle()),
            (FACULTY_SCOPE_ID, fac_col.handle()),
            (FACULTY_SELECTION_SCOPE_ID, sel_a.handle()),
        ],
    );
    let ws_b = f.register_workspace(
        "Habits WS B (Empty)",
        [
            (HABIT_SCOPE, hab_b.handle()),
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
    let dispatch = f.dispatch(runtime, ALL_EIGHT_HABITS_TOOLS);
    let mut server = open_session(&dispatch);

    // 0. Empty state parity
    assert_eq!(
        call_mcp_text(&mut server, "habit_list", json!({ "workspace": ws_a_hex })),
        call_builtin_habits_mcp(rel_storage_a.clone(), "habit_list", json!({})),
    );
    assert_eq!(
        call_mcp_text(&mut server, "habit_due", json!({ "workspace": ws_a_hex })),
        call_builtin_habits_mcp(rel_storage_a.clone(), "habit_due", json!({})),
    );

    // 1. Validation rejections (script agreement + bad durations/times)
    let no_script_err = call_mcp_raw(
        &mut server,
        "habit_add",
        json!({
            "workspace": ws_a_hex,
            "label": "bad-script",
            "when": "when @script --check",
            "nudge": "run check"
        }),
    )
    .expect_err("when @script without script must fail");
    assert!(
        no_script_err.contains("names `@script` but carries no script"),
        "{no_script_err}"
    );

    let unused_script_err = call_mcp_raw(
        &mut server,
        "habit_add",
        json!({
            "workspace": ws_a_hex,
            "label": "unused-script",
            "when": "every 1h",
            "nudge": "hourly",
            "script": "#!/bin/sh\nexit 0\n"
        }),
    )
    .expect_err("every 1h with carried script must fail");
    assert!(
        unused_script_err.contains("carries a script no condition reaches"),
        "{unused_script_err}"
    );

    let zero_dur_err = call_mcp_raw(
        &mut server,
        "habit_add",
        json!({
            "workspace": ws_a_hex,
            "label": "zero",
            "when": "every 0h",
            "nudge": "nope"
        }),
    )
    .expect_err("every 0h must fail");
    assert!(zero_dur_err.contains("must be positive"), "{zero_dur_err}");

    // 2. Add Habit 1: pure cadence (`every 24h`), targeted via Relations alias `dikap`
    let add1_out = call_mcp_text(
        &mut server,
        "habit_add",
        json!({
            "workspace": ws_a_hex,
            "label": "morning-sweep",
            "when": "every 24h",
            "nudge": "Check colony health and open lanes",
            "personas": ["dikap"]
        }),
    );
    let (_, expected_h1_id) = habits::habit_fragment(
        "morning-sweep",
        "every 24h",
        "Check colony health and open lanes",
        None,
        &[],
        &[liora_person_id],
    )
    .unwrap();
    let expected_add1 = format!(
        "added morning-sweep [{expected_h1_id:x}] · cooldown 86400s\n  personas: {liora_hex}\n"
    );
    assert_eq!(
        add1_out, expected_add1,
        "habit_add receipt and intrinsic ID must match built-in byte-for-byte"
    );

    // Re-adding exact same habit -> already present, zero commit
    let dup1_out = call_mcp_text(
        &mut server,
        "habit_add",
        json!({
            "workspace": ws_a_hex,
            "label": "morning-sweep",
            "when": "every 24h",
            "nudge": "Check colony health and open lanes",
            "personas": ["dikap"]
        }),
    );
    assert_eq!(
        dup1_out,
        format!("Habit already present [{expected_h1_id:x}]\n  personas: {liora_hex}\n")
    );

    // 3. Before completion: `morning-sweep` is DUE in BOTH `habit_due` and `habit_list(evaluate_conditions=true)`!
    assert_eq!(
        call_mcp_text(&mut server, "habit_due", json!({ "workspace": ws_a_hex })),
        call_builtin_habits_mcp(rel_storage_a.clone(), "habit_due", json!({})),
        "habit_due parity when due"
    );
    assert_eq!(
        call_mcp_text(
            &mut server,
            "habit_list",
            json!({ "workspace": ws_a_hex, "evaluate_conditions": true })
        ),
        call_builtin_habits_mcp(
            rel_storage_a.clone(),
            "habit_list",
            json!({ "evaluate_conditions": true })
        ),
        "habit_list(evaluate_conditions=true) parity when due"
    );

    // 4. Mark `morning-sweep` done -> exact intrinsic completion ID parity + transitions to `cooling`!
    let done1_out = call_mcp_text(
        &mut server,
        "habit_done",
        json!({ "workspace": ws_a_hex, "habit": "morning-sweep" }),
    );
    let done1_hex = done1_out
        .trim()
        .strip_prefix("done morning-sweep [")
        .unwrap()
        .strip_suffix(']')
        .unwrap()
        .to_owned();
    let done1_id = Id::from_hex(&done1_hex).unwrap();
    let done1_at = rel_storage_a
        .with_store(|store, signer, runtime| {
            let col = rel_storage_a.open_collection_read(
                store,
                HABIT_SCOPE,
                signer.verifying_key(),
                runtime,
            )?;
            let snap = store.snapshot()?;
            let (facts, _) = read_fact_collection(col, &snap)?;
            let at = find!(
                t: habits::IntervalValue,
                pattern!(&facts, [{ done1_id @ metadata::created_at: ?t }])
            )
            .next()
            .unwrap();
            Ok(at)
        })
        .unwrap();
    let (_, expected_done1_id) = habits::completion_fragment(expected_h1_id, done1_at).unwrap();
    assert_eq!(
        done1_id, expected_done1_id,
        "Lean completion event must derive the exact same intrinsic ID as habits::completion_fragment"
    );

    // Now `morning-sweep` is cooling -> `habit_due` returns `"nothing due\n"`!
    assert_eq!(
        call_mcp_text(&mut server, "habit_due", json!({ "workspace": ws_a_hex })),
        call_builtin_habits_mcp(rel_storage_a.clone(), "habit_due", json!({})),
        "habit_due parity when cooling"
    );
    assert_eq!(
        call_mcp_text(
            &mut server,
            "habit_list",
            json!({ "workspace": ws_a_hex, "evaluate_conditions": true })
        ),
        call_builtin_habits_mcp(
            rel_storage_a.clone(),
            "habit_list",
            json!({ "evaluate_conditions": true })
        ),
        "habit_list(evaluate_conditions=true) parity when cooling"
    );

    // 5. Supersede `morning-sweep` -> completion on predecessor STILL cools the successor!
    let h1_prefix = &format!("{expected_h1_id:x}")[..8];
    let add1_v2_out = call_mcp_text(
        &mut server,
        "habit_add",
        json!({
            "workspace": ws_a_hex,
            "label": "morning-sweep",
            "when": "every 12h",
            "nudge": "Check colony health, lanes, and memory",
            "supersedes": [h1_prefix]
        }),
    );
    let (_, expected_h1_v2_id) = habits::habit_fragment(
        "morning-sweep",
        "every 12h",
        "Check colony health, lanes, and memory",
        None,
        &[expected_h1_id],
        &[],
    )
    .unwrap();
    assert_eq!(
        add1_v2_out,
        format!(
            "added morning-sweep [{expected_h1_v2_id:x}] · cooldown 43200s\n  personas: everyone\n  supersedes [{expected_h1_id:x}]\n"
        )
    );
    // Transitive ancestry: predecessor completion cools v2!
    assert_eq!(
        call_mcp_text(&mut server, "habit_due", json!({ "workspace": ws_a_hex })),
        "nothing due\n"
    );
    assert_eq!(
        call_mcp_text(
            &mut server,
            "habit_list",
            json!({ "workspace": ws_a_hex, "evaluate_conditions": true })
        ),
        call_builtin_habits_mcp(
            rel_storage_a.clone(),
            "habit_list",
            json!({ "evaluate_conditions": true })
        ),
        "habit_list parity after superseding (revision ancestry + superseded count)"
    );

    // Superseded revision stays readable via `habit_show` by ID, and mutating it fails!
    assert_eq!(
        call_mcp_text(
            &mut server,
            "habit_show",
            json!({ "workspace": ws_a_hex, "habit": h1_prefix })
        ),
        call_builtin_habits_mcp(
            rel_storage_a.clone(),
            "habit_show",
            json!({ "habit": h1_prefix })
        ),
        "habit_show parity on superseded revision"
    );
    let sup_mut_err = call_mcp_raw(
        &mut server,
        "habit_done",
        json!({ "workspace": ws_a_hex, "habit": h1_prefix }),
    )
    .expect_err("mutating superseded habit must fail");
    assert!(
        sup_mut_err.contains("is superseded history and cannot be mutated"),
        "{sup_mut_err}"
    );

    // 6. Add Habit 2: `every 6h` -> pause -> pause no-op -> inject concurrent fork -> reconcile with resume!
    let add2_out = call_mcp_text(
        &mut server,
        "habit_add",
        json!({
            "workspace": ws_a_hex,
            "label": "disk-audit",
            "when": "every 6h",
            "nudge": "Check Spark and Mac free space"
        }),
    );
    let (_, expected_h2_id) = habits::habit_fragment(
        "disk-audit",
        "every 6h",
        "Check Spark and Mac free space",
        None,
        &[],
        &[],
    )
    .unwrap();
    assert!(add2_out.starts_with(&format!("added disk-audit [{expected_h2_id:x}]")));

    let pause2_out = call_mcp_text(
        &mut server,
        "habit_pause",
        json!({ "workspace": ws_a_hex, "habit": "disk-audit" }),
    );
    let pause2_hex = pause2_out
        .trim()
        .strip_prefix("paused disk-audit [")
        .unwrap()
        .strip_suffix(']')
        .unwrap()
        .to_owned();
    let pause2_id = Id::from_hex(&pause2_hex).unwrap();
    let pause2_at = rel_storage_a
        .with_store(|store, signer, runtime| {
            let col = rel_storage_a.open_collection_read(
                store,
                HABIT_SCOPE,
                signer.verifying_key(),
                runtime,
            )?;
            let snap = store.snapshot()?;
            let (facts, _) = read_fact_collection(col, &snap)?;
            let at = find!(
                t: habits::IntervalValue,
                pattern!(&facts, [{ pause2_id @ metadata::created_at: ?t }])
            )
            .next()
            .unwrap();
            Ok(at)
        })
        .unwrap();
    let (_, expected_pause2_id) =
        habits::state_fragment(expected_h2_id, DeclaredState::Paused, &[], pause2_at).unwrap();
    assert_eq!(
        pause2_id, expected_pause2_id,
        "Lean state assertion must derive the exact same intrinsic ID as habits::state_fragment"
    );

    // Idempotent pause -> no-op
    assert_eq!(
        call_mcp_text(
            &mut server,
            "habit_pause",
            json!({ "workspace": ws_a_hex, "habit": "disk-audit" })
        ),
        "disk-audit already paused\n"
    );

    // Paused habit is NOT due!
    assert_eq!(
        call_mcp_text(&mut server, "habit_due", json!({ "workspace": ws_a_hex })),
        "nothing due\n"
    );

    // Inject concurrent `active` state head (without superseding `pause2_id`) -> FORKED!
    f.storage
        .with_store(|store, signer, runtime| {
            let now = faculties::clock::point_now()?;
            let (frag, _) =
                habits::state_fragment(expected_h2_id, DeclaredState::Active, &[], now)?;
            store.commit(hab_a, signer, frag)?;
            runtime.block_on(faculties::storage::ensure_downstream(store, hab_a, signer))?;
            store.flush()?;
            Ok(())
        })
        .unwrap();

    // Passive `habit_list` shows FORKED state heads byte-for-byte matching built-in!
    assert_eq!(
        call_mcp_text(&mut server, "habit_list", json!({ "workspace": ws_a_hex })),
        call_builtin_habits_mcp(rel_storage_a.clone(), "habit_list", json!({})),
        "passive habit_list FORKED parity"
    );

    // Reconcile the fork with `habit_resume` -> now `disk-audit` is active AND DUE!
    let resume2_out = call_mcp_text(
        &mut server,
        "habit_resume",
        json!({ "workspace": ws_a_hex, "habit": "disk-audit" }),
    );
    assert!(
        resume2_out.starts_with("active disk-audit ["),
        "{resume2_out}"
    );
    assert_eq!(
        call_mcp_text(
            &mut server,
            "habit_resume",
            json!({ "workspace": ws_a_hex, "habit": "disk-audit" })
        ),
        "disk-audit already active\n"
    );
    assert_eq!(
        call_mcp_text(&mut server, "habit_due", json!({ "workspace": ws_a_hex })),
        call_builtin_habits_mcp(rel_storage_a.clone(), "habit_due", json!({})),
        "habit_due parity after fork reconciliation"
    );

    // 7. Add Habit 3 (2-chunk >1024B script) & Habit 4 (3-chunk >2048B script)
    //    & Habit 5 (short <64B script) -> verifies pure Lean BLAKE3 across
    //    single-chunk, balanced 2-chunk, and unbalanced 3-chunk Merkle trees!
    let long_script = format!(
        "#!/bin/sh\n# {}\nexit 0\n",
        "multi-chunk-blake3-check-".repeat(60)
    );
    assert!(long_script.len() > 1024 && long_script.len() < 2048);
    let expected_script_digest = habits::script_digest(long_script.as_bytes());
    let add3_out = call_mcp_text(
        &mut server,
        "habit_add",
        json!({
            "workspace": ws_a_hex,
            "label": "scripted-check",
            "when": "when @script --verbose",
            "nudge": "Review carried script output",
            "script": long_script
        }),
    );
    let (_, expected_h3_id) = habits::habit_fragment(
        "scripted-check",
        "when @script --verbose",
        "Review carried script output",
        Some(long_script.as_bytes().to_vec()),
        &[],
        &[],
    )
    .unwrap();
    assert_eq!(
        add3_out,
        format!(
            "added scripted-check [{expected_h3_id:x}] · cooldown 3600s · script {} ({} bytes, carried in the pile)\n  personas: everyone\n",
            &expected_script_digest[..8],
            long_script.len()
        ),
        "habit_add 2-chunk BLAKE3 script parity"
    );

    let three_chunk_script = format!(
        "#!/bin/sh\n# {}\nexit 0\n",
        "three-chunk-unbalanced-tree-".repeat(90)
    );
    assert!(three_chunk_script.len() > 2048);
    let expected_3c_digest = habits::script_digest(three_chunk_script.as_bytes());
    let add4_out = call_mcp_text(
        &mut server,
        "habit_add",
        json!({
            "workspace": ws_a_hex,
            "label": "scripted-three-chunk",
            "when": "when @script --deep",
            "nudge": "Review 3-chunk script",
            "script": three_chunk_script
        }),
    );
    assert!(
        add4_out.contains(&format!(
            "· script {} ({} bytes, carried in the pile)",
            &expected_3c_digest[..8],
            three_chunk_script.len()
        )),
        "habit_add 3-chunk BLAKE3 script parity: {add4_out}"
    );

    let short_script = "#!/bin/sh\nexit 0\n";
    let expected_short_digest = habits::script_digest(short_script.as_bytes());
    let add5_out = call_mcp_text(
        &mut server,
        "habit_add",
        json!({
            "workspace": ws_a_hex,
            "label": "scripted-short",
            "when": "when @script",
            "nudge": "Short script",
            "script": short_script
        }),
    );
    assert!(
        add5_out.contains(&format!(
            "· script {} ({} bytes, carried in the pile)",
            &expected_short_digest[..8],
            short_script.len()
        )),
        "habit_add 1-chunk BLAKE3 script parity: {add5_out}"
    );

    // Full byte-for-byte parity on passive `habit_list` and `habit_show` across all habits!
    assert_eq!(
        call_mcp_text(&mut server, "habit_list", json!({ "workspace": ws_a_hex })),
        call_builtin_habits_mcp(rel_storage_a.clone(), "habit_list", json!({})),
        "passive habit_list parity with scripted + active + superseded habits"
    );
    for sel in ["morning-sweep", "disk-audit", "scripted-check"] {
        assert_eq!(
            call_mcp_text(
                &mut server,
                "habit_show",
                json!({ "workspace": ws_a_hex, "habit": sel })
            ),
            call_builtin_habits_mcp(rel_storage_a.clone(), "habit_show", json!({ "habit": sel })),
            "habit_show parity for {sel}"
        );
    }

    // `habit_check` counts parity against built-in `Habits::check`
    let lean_check = call_mcp_text(&mut server, "habit_check", json!({ "workspace": ws_a_hex }));
    let builtin_check = Habits::with_storage(rel_storage_a.clone()).check().unwrap();
    let expected_counts = format!(
        "(scope {:X}): {} definitions ({} live, {} carrying their own script), {} completions, {} state assertions read\n",
        HABIT_SCOPE,
        builtin_check.audit.definitions,
        builtin_check.audit.live,
        builtin_check.audit.scripted,
        builtin_check.audit.completions,
        builtin_check.audit.assertions,
    );
    assert!(
        lean_check.ends_with(&expected_counts),
        "lean_check:\n{lean_check}\nexpected suffix:\n{expected_counts}"
    );

    // Cross-workspace isolation
    assert_eq!(
        call_mcp_text(&mut server, "habit_list", json!({ "workspace": ws_b_hex })),
        "no habits yet\n"
    );

    // Cold restart confirming all 8/8 Habits tools run purely from Lean 4
    drop(server);
    drop(dispatch);
    let cold_runtime = Arc::new(LeanWorkspaceFacultyRuntime::with_host_trusted_collections(
        trusted,
    ));
    let cold_dispatch = f.dispatch(cold_runtime, ALL_EIGHT_HABITS_TOOLS);
    let mut cold_server = open_session(&cold_dispatch);
    assert_eq!(
        call_mcp_text(
            &mut cold_server,
            "habit_list",
            json!({ "workspace": ws_a_hex })
        ),
        call_builtin_habits_mcp(rel_storage_a, "habit_list", json!({})),
        "cold-restart habit_list parity"
    );
}
