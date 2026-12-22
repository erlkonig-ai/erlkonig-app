//! End-to-end integration test for `b246c8b1` wired into ordinary `Runtime`
//! startup over real Streamable HTTP MCP:
//! - Before trusting `F_A`, Workspace A's loaded Lean `goals_list` refuses
//!   while unmigrated Workspace B still runs built-in `goals_list`.
//! - Trusting `F_A` live (`Runtime::set_trusted_faculty_collection`) enables
//!   both Workspace A's per-workspace Lean `goals_list` override (with exact
//!   parity against built-in `Goals::board`) AND a brand-new unknown-domain
//!   Lean tool appearing live in HTTP `tools/list` and executing via HTTP
//!   `tools/call` on the same open session.
//! - Cold restart (`Runtime::finish()` -> `Runtime::start()`) preserves the
//!   loaded Lean tools strictly from the pile with zero build directory on disk.
//! - Revoking trust live immediately refuses the next HTTP `tools/call` even
//!   though the loaded handler was already cached.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;

use anyhow::anyhow;
use erlkonig_core::{
    HOST_TARGET, credentials,
    faculty_artifact::{ACTION_FACULTY_COMPILE, FacultyExportSpec},
    init,
    lean_faculty::{
        LeanBuildSpec, LeanModuleSource, LeanToolchain, build_input_resource, compile_authorized,
    },
    loaded_faculty::{ArtifactPublish, FACULTY_SCOPE_ID, publish_tool_revision},
    node_store::{NodeSettings, NodeStore},
    paths::Layout,
    runtime::Runtime,
    workspace::Workspace,
};
use faculties::goals::{AddOptions, Goals, ListOptions};
use faculties::schemas::compass::DEFAULT_SCOPE_ID as GOALS_SCOPE;
use faculties::storage::Storage;
use serde_json::{Value, json};
use triblespace::core::blob::IntoBlob;
use triblespace::core::capability::{CapabilityProof, capability_action};
use triblespace::core::collection::{CollectionStoreExt, private_policy};
use triblespace::core::repo::{BlobStorePut, CapabilityProofStore, SnapshotSource, StorageFlush};
use triblespace::prelude::*;

const ATREIDES_LEAN: &str = include_str!("../lean/Atreides.lean");
const BLAKE3_LEAN: &str = include_str!("../lean/Blake3.lean");
const TRIBLE_ID_LEAN: &str = include_str!("../lean/TribleId.lean");
const ATREIDES_HOST_LEAN: &str = include_str!("../lean/AtreidesHost.lean");
const GOALS_V2_LEAN: &str = include_str!("../lean/GoalsV2.lean");
const GOALS_LIST_SCHEMA: &str = r#"{"type":"object","properties":{"all":{"type":"boolean","default":false},"tags":{"type":"array","items":{"type":"string"},"default":[]},"statuses":{"type":"array","items":{"type":"string"},"default":[]}},"additionalProperties":false}"#;

const CUSTOM_LEAN: &str = r#"namespace CustomStatus
def banner : String := "custom-lean-runtime-ok"
theorem banner_nonempty : banner.length > 0 := by decide

@[export erlkonig_custom_status]
def run (wsInput : ByteArray) : IO ByteArray :=
  pure (banner ++ ":" ++ toString wsInput.size).toUTF8
end CustomStatus
"#;

fn kiln_lean_source(custom_role_hex: &str, desc_attr_hex: &str) -> String {
    format!(
        r#"import Atreides
import AtreidesHost

open Atreides
open AtreidesHost

namespace KilnStatus
def KILN_ROLE : ByteArray := idBytes "{custom_role_hex}"
def ATTR_DESC : ByteArray := idBytes "{desc_attr_hex}"

@[export erlkonig_kiln_status]
def run (_wsInput : ByteArray) : IO ByteArray := do
  let vE : VarId := 0
  let vD : VarId := 1
  let rows ← solveBatchedIO (leafPattern KILN_ROLE (.var vE) (.const (genId32 ATTR_DESC)) (.var vD))
  for row in rows do
    match row.get? vD with
    | some h32 =>
      match ← getUtf8Blob? h32 with
      | some txt =>
        if txt == "Kiln Blue @ 1220C" then
          return "kiln-read-verified:Kiln Blue @ 1220C".toUTF8
      | none => pure ()
    | none => pure ()
  pure "kiln-missing-fact".toUTF8
end KilnStatus
"#
    )
}

struct McpHttpSession {
    client: reqwest::blocking::Client,
    url: String,
    token: String,
    session_id: String,
    next_id: u64,
}

impl McpHttpSession {
    fn open(runtime: &Runtime, layout: &Layout) -> Self {
        let url = runtime.status().mcp_url.expect("runtime HTTP MCP url");
        let token = credentials::load(&layout.dir.join("mcp.token")).unwrap();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream".parse().unwrap(),
        );
        let client = reqwest::blocking::Client::builder()
            .default_headers(headers)
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap();
        let init_body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "loaded-faculty-runtime-test", "version": "1"}
            }
        });
        let resp = client
            .post(&url)
            .bearer_auth(&token)
            .json(&init_body)
            .send()
            .unwrap();
        assert!(resp.status().is_success(), "init HTTP {}", resp.status());
        let session_id = resp.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let notif = client
            .post(&url)
            .bearer_auth(&token)
            .header("mcp-session-id", &session_id)
            .header("mcp-protocol-version", "2025-06-18")
            .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .send()
            .unwrap();
        assert!(notif.status().is_success());
        Self {
            client,
            url,
            token,
            session_id,
            next_id: 2,
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let resp = self
            .client
            .post(&self.url)
            .bearer_auth(&self.token)
            .header("mcp-session-id", &self.session_id)
            .header("mcp-protocol-version", "2025-06-18")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params
            }))
            .send()
            .unwrap();
        assert!(resp.status().is_success(), "HTTP {}", resp.status());
        resp.json().unwrap()
    }

    fn tool_names(&mut self) -> Vec<String> {
        let listed = self.request("tools/list", json!({}));
        listed["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("expected tools array, got {listed}"))
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    }

    fn call(&mut self, name: &str, args: Value) -> Value {
        self.request("tools/call", json!({"name": name, "arguments": args}))
    }

    /// Execute a `config_*` mutation taking an `observation` token, re-inspecting
    /// if background node startup (`write_sync_addresses`) advances `config`
    /// between `config_inspect` and the mutation call.
    fn call_config_mut(&mut self, name: &str, mut args: Value) -> Value {
        for attempt in 0..4 {
            let inspect: Value =
                serde_json::from_str(&call_text(&self.call("config_inspect", json!({})))).unwrap();
            args["observation"] = inspect["observation"].clone();
            let reply = self.call(name, args.clone());
            if reply["result"]["isError"] == Value::Bool(true)
                && reply
                    .to_string()
                    .contains("node configuration changed since inspection")
                && attempt < 3
            {
                continue;
            }
            return serde_json::from_str(&call_text(&reply)).unwrap();
        }
        unreachable!()
    }
}

fn call_text(reply: &Value) -> String {
    assert_eq!(
        reply["result"]["isError"],
        Value::Bool(false),
        "expected success reply, got {reply}"
    );
    reply["result"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn runtime_serves_host_trusted_lean_faculties_over_http_across_cold_restart_and_live_revocation() {
    let tc = LeanToolchain::discover()
        .expect("Lean 4 toolchain must be installed for Runtime Lean faculty E2E test");
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().join("data"));
    std::fs::create_dir_all(&layout.dir).unwrap();
    let signer = init::prepare(&layout.bootstrap()).unwrap();
    let pub_key = signer.verifying_key();
    let trust = vec![pub_key];
    let one = NonZeroUsize::new(1).unwrap();

    // Put settings with mcp_port=0, maintenance_enabled=false so test stays fast and quiet.
    {
        let mut node = NodeStore::open(&layout.default_pile(), signer.clone()).unwrap();
        let view = node.config().unwrap();
        node.put_settings(
            &view,
            &NodeSettings {
                mcp_port: 0,
                maintenance_enabled: false,
                relays: Some(Default::default()),
                mesh_seeds: Default::default(),
            },
        )
        .unwrap();
        node.close().unwrap();
    }

    let storage = Storage::shared_local(layout.default_pile(), Some(layout.default_key()));
    let make_col = |name: &str| {
        storage
            .with_store(|store, signer, _| {
                let col = store
                    .collection(name, private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(col)
            })
            .unwrap()
    };

    let faculty_a = make_col("runtime-lean-faculties-a");
    let goals_a = make_col("runtime-goals-a");
    let goals_b = make_col("runtime-goals-b");

    // Seed distinct goals in Workspace A and Workspace B.
    let add_goal = |handle, title, status| {
        let mut routes = BTreeMap::new();
        routes.insert(GOALS_SCOPE, handle);
        let g = Goals::with_storage(storage.clone().with_collections(routes));
        g.add(
            title,
            AddOptions {
                status,
                parent: None,
                tags: &[],
                note: None,
                persona: None,
            },
        )
        .unwrap();
    };
    add_goal(goals_a.handle(), "Runtime Lean A goal", "doing");
    add_goal(goals_b.handle(), "Runtime Builtin B goal", "todo");

    // Compute exact expected goals_list board for Workspace A from built-in Rust Goals::board.
    let expected_a = {
        let mut routes = BTreeMap::new();
        routes.insert(GOALS_SCOPE, goals_a.handle());
        Goals::with_storage(storage.clone().with_collections(routes))
            .board(ListOptions {
                statuses: &[],
                tags: &[],
                all: false,
            })
            .unwrap()
            .text
    };

    // Compile real GoalsV2.lean and CustomStatus.lean into .dylib/.so (HostBytes ABI),
    // store into faculty_a, and delete both build directories before Runtime ever starts!
    let compile_into = |module_name: &str,
                        export_sym: &str,
                        tool_name: &str,
                        schema_str: &str,
                        roles: &[Id],
                        source: &str| {
        let (atr_h, b3_h, tid_h, host_h, src_h) = storage
            .with_store(|store, _, _| {
                let atr_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                    .put(ATREIDES_LEAN.to_owned())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let b3_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                    .put(BLAKE3_LEAN.to_owned())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let tid_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                    .put(TRIBLE_ID_LEAN.to_owned())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let host_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                    .put(ATREIDES_HOST_LEAN.to_owned())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
                    store.put(source.to_owned()).map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok((atr_h, b3_h, tid_h, host_h, h))
            })
            .unwrap();
        let mut modules = Vec::new();
        if module_name == "GoalsV2" {
            modules.push(LeanModuleSource {
                module_name: "Atreides",
                blob_handle: atr_h,
            });
            modules.push(LeanModuleSource {
                module_name: "Blake3",
                blob_handle: b3_h,
            });
            modules.push(LeanModuleSource {
                module_name: "TribleId",
                blob_handle: tid_h,
            });
            modules.push(LeanModuleSource {
                module_name: "AtreidesHost",
                blob_handle: host_h,
            });
        }
        modules.push(LeanModuleSource {
            module_name,
            blob_handle: src_h,
        });
        let spec = LeanBuildSpec {
            entry_module: module_name,
            modules,
            exports: vec![FacultyExportSpec::host_bytes(export_sym)],
        };
        let inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();
        storage
            .with_store(|store, signer, _| {
                let cap = IntoBlob::<blobencodings::SimpleArchive>::to_blob(
                    entity! { capability_action: ACTION_FACULTY_COMPILE }
                        .facts()
                        .clone(),
                );
                let cap_h = store.put(cap).map_err(|e| anyhow!("{e:?}"))?;
                store
                    .insert_proof(CapabilityProof::new(inputs, signer, cap_h, pub_key))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(())
            })
            .unwrap();
        let build_dir = dir.path().join(format!("build-{module_name}"));
        let compiled = storage
            .with_store(|store, _, _| {
                let snap = store.snapshot()?;
                compile_authorized(&snap, &tc, &trust, pub_key, one, &spec, &build_dir)
                    .map_err(|e| anyhow!("compile {module_name}: {e}"))
            })
            .unwrap();
        std::fs::remove_dir_all(&build_dir).unwrap();

        publish_tool_revision(
            &storage,
            faculty_a,
            tool_name,
            &format!("Runtime Lean {module_name}"),
            schema_str,
            roles,
            export_sym,
            Some(source.as_bytes()),
            Some(&ArtifactPublish {
                bytes: &compiled.bytes,
                build_input_digest: &hex::encode(compiled.build_inputs.as_bytes()),
                artifact_digest: &hex::encode(compiled.artifact_resource.as_bytes()),
                target: HOST_TARGET,
                toolchain: None,
            }),
            &[],
        )
        .unwrap();
    };

    compile_into(
        "GoalsV2",
        "erlkonig_goals_v2_list",
        "goals_list",
        GOALS_LIST_SCHEMA,
        &[GOALS_SCOPE],
        GOALS_V2_LEAN,
    );
    compile_into(
        "CustomStatus",
        "erlkonig_custom_status",
        "custom_lean_status",
        r#"{"type":"object","properties":{},"additionalProperties":false}"#,
        &[],
        CUSTOM_LEAN,
    );

    // Register Workspace A (routed to faculty_a + goals_a) and Workspace B (built-in goals_b only).
    let (ws_a, ws_b) = {
        let mut node = NodeStore::open(&layout.default_pile(), signer.clone()).unwrap();
        let mut a = Workspace::new("Runtime WS A (Lean)");
        a.routes.insert(GOALS_SCOPE, goals_a.handle());
        a.routes.insert(FACULTY_SCOPE_ID, faculty_a.handle());
        let view = node.config().unwrap();
        let ws_a = node.put_workspace(&view, &a).unwrap();

        let mut b = Workspace::new("Runtime WS B (Builtin)");
        b.routes.insert(GOALS_SCOPE, goals_b.handle());
        let view = node.config().unwrap();
        let ws_b = node.put_workspace(&view, &b).unwrap();
        node.close().unwrap();
        (ws_a, ws_b)
    };
    storage.close().unwrap();

    // 1. Start ordinary Runtime: faculty_a is NOT yet host-trusted.
    let mut runtime1 = Runtime::start(&layout).unwrap();
    let mut http1 = McpHttpSession::open(&runtime1, &layout);

    // Brand-new tool appears in live HTTP tools/list alongside built-in goals_list (no duplicate!).
    let names = http1.tool_names();
    assert!(names.iter().any(|n| n == "custom_lean_status"), "{names:?}");
    assert_eq!(
        names.iter().filter(|n| n.as_str() == "goals_list").count(),
        1
    );

    // Before trusting faculty_a: Workspace A's loaded Lean goals_list refuses; unmigrated B succeeds!
    let refused_a = http1.call("goals_list", json!({"workspace": format!("{ws_a:X}")}));
    assert_eq!(
        refused_a["result"]["isError"],
        Value::Bool(true),
        "{refused_a}"
    );
    assert!(
        refused_a.to_string().contains("host has not consented"),
        "{refused_a}"
    );
    let ok_b = call_text(&http1.call("goals_list", json!({"workspace": format!("{ws_b:X}")})));
    assert!(ok_b.contains("Runtime Builtin B goal"), "{ok_b}");
    assert!(!ok_b.contains("Runtime Lean A goal"), "{ok_b}");

    // 2. Trust faculty_a LIVE on the running Runtime (zero restart!):
    let view = runtime1.config().unwrap();
    runtime1
        .set_trusted_faculty_collection(&view, faculty_a.handle(), true)
        .unwrap();

    let ok_a = call_text(&http1.call("goals_list", json!({"workspace": format!("{ws_a:X}")})));
    assert_eq!(
        ok_a, expected_a,
        "Runtime Lean goals_list must match built-in Goals::board byte-for-byte"
    );
    let ok_custom = call_text(&http1.call(
        "custom_lean_status",
        json!({"workspace": format!("{ws_a:X}")}),
    ));
    assert!(
        ok_custom.starts_with("custom-lean-runtime-ok:"),
        "{ok_custom}"
    );

    // 3. Cold restart: stop Runtime completely, start a brand-new Runtime with no build dirs on disk.
    runtime1.finish().unwrap();
    let mut runtime2 = Runtime::start(&layout).unwrap();
    let mut http2 = McpHttpSession::open(&runtime2, &layout);

    assert!(http2.tool_names().iter().any(|n| n == "custom_lean_status"));
    let cold_a = call_text(&http2.call("goals_list", json!({"workspace": format!("{ws_a:X}")})));
    assert_eq!(cold_a, expected_a);
    let cold_custom = call_text(&http2.call(
        "custom_lean_status",
        json!({"workspace": format!("{ws_a:X}")}),
    ));
    assert!(
        cold_custom.starts_with("custom-lean-runtime-ok:"),
        "{cold_custom}"
    );

    // 4. Live trust revocation: revoking faculty_a immediately refuses even the cached handler!
    let view2 = runtime2.config().unwrap();
    runtime2
        .set_trusted_faculty_collection(&view2, faculty_a.handle(), false)
        .unwrap();
    let revoked_a = http2.call("goals_list", json!({"workspace": format!("{ws_a:X}")}));
    assert_eq!(
        revoked_a["result"]["isError"],
        Value::Bool(true),
        "{revoked_a}"
    );
    assert!(
        revoked_a.to_string().contains("host has not consented"),
        "{revoked_a}"
    );

    runtime2.finish().unwrap();
}

#[test]
fn runtime_config_mcp_trusts_custom_domain_role_and_revokes_lean_faculty_live() {
    let tc = LeanToolchain::discover()
        .expect("Lean 4 toolchain must be installed for Runtime ConfigMcp Lean E2E test");
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().join("data"));
    std::fs::create_dir_all(&layout.dir).unwrap();
    let signer = init::prepare(&layout.bootstrap()).unwrap();
    let pub_key = signer.verifying_key();
    let trust = vec![pub_key];
    let one = NonZeroUsize::new(1).unwrap();

    // Start ordinary Runtime with quiet settings (mcp_port=0, maintenance_enabled=false).
    {
        let mut node = NodeStore::open(&layout.default_pile(), signer.clone()).unwrap();
        let view = node.config().unwrap();
        node.put_settings(
            &view,
            &NodeSettings {
                mcp_port: 0,
                maintenance_enabled: false,
                relays: Some(Default::default()),
                mesh_seeds: Default::default(),
            },
        )
        .unwrap();
        node.close().unwrap();
    }

    let mut runtime = Runtime::start(&layout).unwrap();
    let mut http = McpHttpSession::open(&runtime, &layout);

    // 1. Create workspace + add "faculty" + open-world custom 32-hex domain role entirely via ConfigMcp!
    let custom_role_id = genid().id;
    let custom_role_hex = format!("{custom_role_id:X}");

    let inspect0: Value =
        serde_json::from_str(&call_text(&http.call("config_inspect", json!({})))).unwrap();
    assert_eq!(inspect0["trusted_faculty_collections"], json!([]));
    let ws0 = http.call_config_mut(
        "config_create_workspace",
        json!({"label": "Pottery Studio"}),
    )["workspace"]
        .as_str()
        .unwrap()
        .to_owned();

    let ws1 = http.call_config_mut(
        "config_edit_workspace",
        json!({"workspace": ws0, "add_private_role": "faculty"}),
    )["workspace"]
        .as_str()
        .unwrap()
        .to_owned();

    let ws2 = http.call_config_mut(
        "config_edit_workspace",
        json!({"workspace": ws1, "add_private_role": custom_role_hex}),
    )["workspace"]
        .as_str()
        .unwrap()
        .to_owned();

    let inspect3: Value =
        serde_json::from_str(&call_text(&http.call("config_inspect", json!({})))).unwrap();
    let ws_obj = inspect3["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"].as_str() == Some(ws2.as_str()))
        .unwrap();
    let faculty_root_str = ws_obj["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"].as_str() == Some("faculty"))
        .unwrap()["root"]
        .as_str()
        .unwrap()
        .to_owned();
    let custom_root_str = ws_obj["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role_id"].as_str() == Some(custom_role_hex.as_str()))
        .unwrap()["root"]
        .as_str()
        .unwrap()
        .to_owned();

    // 2. Publish one brand-new Lean 4 tool reading the custom 32-hex domain role into the workspace's faculty collection.
    let faculty_handle = erlkonig_core::config::parse_handle(&faculty_root_str).unwrap();
    let custom_handle = erlkonig_core::config::parse_handle(&custom_root_str).unwrap();
    let storage = Storage::shared_local(layout.default_pile(), Some(layout.default_key()));
    let faculty_col = storage
        .with_store(|store, _, _| {
            let snap = store.snapshot()?;
            triblespace::core::collection::Collection::<blobencodings::SimpleArchive>::open(
                &snap,
                faculty_handle,
            )
            .map_err(|e| anyhow!("{e:?}"))
        })
        .unwrap();
    let custom_col = storage
        .with_store(|store, _, _| {
            let snap = store.snapshot()?;
            triblespace::core::collection::Collection::<blobencodings::SimpleArchive>::open(
                &snap,
                custom_handle,
            )
            .map_err(|e| anyhow!("{e:?}"))
        })
        .unwrap();

    // Seed one fact in the custom domain collection (unknown to Rust) and maintain
    // its stored Rank9 fact index (matching every ordinary faculties writer).
    storage
        .with_store(|store, signer, runtime| {
            let frag = entity! { triblespace::core::metadata::description: "Kiln Blue @ 1220C" };
            store
                .commit(custom_col, signer, frag)
                .map_err(|e| anyhow!("{e:?}"))?;
            runtime.block_on(faculties::storage::ensure_downstream(
                store, custom_col, signer,
            ))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok(())
        })
        .unwrap();

    let desc_attr_hex = format!("{:X}", triblespace::core::metadata::description.id());
    let kiln_lean = kiln_lean_source(&custom_role_hex, &desc_attr_hex);
    let (atr_h, host_h, src_h) = storage
        .with_store(|store, _, _| {
            let atr_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                .put(ATREIDES_LEAN.to_owned())
                .map_err(|e| anyhow!("{e:?}"))?;
            let host_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> = store
                .put(ATREIDES_HOST_LEAN.to_owned())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
                store.put(kiln_lean.clone()).map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((atr_h, host_h, h))
        })
        .unwrap();
    let spec = LeanBuildSpec {
        entry_module: "KilnStatus",
        modules: vec![
            LeanModuleSource {
                module_name: "Atreides",
                blob_handle: atr_h,
            },
            LeanModuleSource {
                module_name: "AtreidesHost",
                blob_handle: host_h,
            },
            LeanModuleSource {
                module_name: "KilnStatus",
                blob_handle: src_h,
            },
        ],
        exports: vec![FacultyExportSpec::host_bytes("erlkonig_kiln_status")],
    };
    let inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();
    storage
        .with_store(|store, signer, _| {
            let cap = IntoBlob::<blobencodings::SimpleArchive>::to_blob(
                entity! { capability_action: ACTION_FACULTY_COMPILE }
                    .facts()
                    .clone(),
            );
            let cap_h = store.put(cap).map_err(|e| anyhow!("{e:?}"))?;
            store
                .insert_proof(CapabilityProof::new(inputs, signer, cap_h, pub_key))
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok(())
        })
        .unwrap();
    let build_dir = dir.path().join("build-custom-config-mcp");
    let compiled = storage
        .with_store(|store, _, _| {
            let snap = store.snapshot()?;
            compile_authorized(&snap, &tc, &trust, pub_key, one, &spec, &build_dir)
                .map_err(|e| anyhow!("{e}"))
        })
        .unwrap();
    std::fs::remove_dir_all(&build_dir).unwrap();

    publish_tool_revision(
        &storage,
        faculty_col,
        "kiln_status",
        "Unknown-domain kiln status over custom 32-hex role",
        r#"{"type":"object","properties":{},"additionalProperties":false}"#,
        &[custom_role_id],
        "erlkonig_kiln_status",
        Some(kiln_lean.as_bytes()),
        Some(&ArtifactPublish {
            bytes: &compiled.bytes,
            build_input_digest: &hex::encode(compiled.build_inputs.as_bytes()),
            artifact_digest: &hex::encode(compiled.artifact_resource.as_bytes()),
            target: HOST_TARGET,
            toolchain: None,
        }),
        &[],
    )
    .unwrap();
    storage.close().unwrap();

    // 3. Before trusting via ConfigMcp: appears in tools/list, refuses execution.
    assert!(http.tool_names().iter().any(|n| n == "kiln_status"));
    let refused = http.call("kiln_status", json!({"workspace": ws2}));
    assert_eq!(refused["result"]["isError"], Value::Bool(true), "{refused}");
    assert!(
        refused.to_string().contains("host has not consented"),
        "{refused}"
    );

    // 4. Trust live via ConfigMcp (`config_set_trusted_faculty_collection`) -> immediate execution!
    let trust_ok = http.call_config_mut(
        "config_set_trusted_faculty_collection",
        json!({"root": faculty_root_str, "trusted": true}),
    );
    assert_eq!(
        trust_ok["trusted_faculty_collections"],
        json!([faculty_root_str])
    );

    let ok = call_text(&http.call("kiln_status", json!({"workspace": ws2})));
    assert_eq!(ok, "kiln-read-verified:Kiln Blue @ 1220C", "{ok}");

    // 5. Revoke live via ConfigMcp -> immediate refusal on the next call!
    let revoke_ok = http.call_config_mut(
        "config_set_trusted_faculty_collection",
        json!({"root": faculty_root_str, "trusted": false}),
    );
    assert_eq!(revoke_ok["trusted_faculty_collections"], json!([]));

    let revoked = http.call("kiln_status", json!({"workspace": ws2}));
    assert_eq!(revoked["result"]["isError"], Value::Bool(true), "{revoked}");
    assert!(
        revoked.to_string().contains("host has not consented"),
        "{revoked}"
    );

    runtime.finish().unwrap();
}

#[test]
fn runtime_faculty_mcp_compiles_proves_hotswaps_rolls_back_and_withdraws_live() {
    let _tc = LeanToolchain::discover()
        .expect("Lean 4 toolchain must be installed for live faculty_mcp HTTP E2E test");
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().join("data"));
    std::fs::create_dir_all(&layout.dir).unwrap();
    let signer = init::prepare(&layout.bootstrap()).unwrap();

    // Start completely blank ordinary Runtime — zero Rust compile/publish helpers!
    {
        let mut node = NodeStore::open(&layout.default_pile(), signer).unwrap();
        let view = node.config().unwrap();
        node.put_settings(
            &view,
            &NodeSettings {
                mcp_port: 0,
                maintenance_enabled: false,
                relays: Some(Default::default()),
                mesh_seeds: Default::default(),
            },
        )
        .unwrap();
        node.close().unwrap();
    }

    let mut runtime = Runtime::start(&layout).unwrap();
    let mut http = McpHttpSession::open(&runtime, &layout);

    // 1. Create workspace with "faculty" + "faculty-selection" purely over HTTP ConfigMcp.
    let ws0 = http.call_config_mut(
        "config_create_workspace",
        json!({"label": "Self-Hosted Lean Workshop"}),
    )["workspace"]
        .as_str()
        .unwrap()
        .to_owned();

    let ws1 = http.call_config_mut(
        "config_edit_workspace",
        json!({"workspace": ws0, "add_private_role": "faculty"}),
    )["workspace"]
        .as_str()
        .unwrap()
        .to_owned();

    let ws = http.call_config_mut(
        "config_edit_workspace",
        json!({"workspace": ws1, "add_private_role": "faculty-selection"}),
    )["workspace"]
        .as_str()
        .unwrap()
        .to_owned();

    let inspect3: Value =
        serde_json::from_str(&call_text(&http.call("config_inspect", json!({})))).unwrap();
    let ws_obj = inspect3["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"].as_str() == Some(ws.as_str()))
        .unwrap();
    let faculty_root = ws_obj["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"].as_str() == Some("faculty"))
        .unwrap()["root"]
        .as_str()
        .unwrap()
        .to_owned();
    let selection_root = ws_obj["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"].as_str() == Some("faculty-selection"))
        .unwrap()["root"]
        .as_str()
        .unwrap()
        .to_owned();

    let lean_v1 = r#"namespace WorkshopCalc
def tag : String := "calc-v1"
theorem tag_ok : tag.length = 7 := by decide

@[export erlkonig_calc]
def run (wsInput : ByteArray) : IO ByteArray :=
  pure (tag ++ ":" ++ toString wsInput.size).toUTF8
end WorkshopCalc
"#;
    let lean_broken = r#"namespace WorkshopCalc
def tag : String := "calc-broken"
theorem tag_ok : tag.length = 7 := by decide

@[export erlkonig_calc]
def run (_wsInput : ByteArray) : IO ByteArray :=
  pure tag.toUTF8
end WorkshopCalc
"#;
    let lean_v2 = r#"namespace WorkshopCalc
def tag : String := "calc-v2"
theorem tag_ok : tag.length = 7 := by decide

@[export erlkonig_calc]
def run (wsInput : ByteArray) : IO ByteArray :=
  pure (tag ++ ":" ++ toString wsInput.size).toUTF8
end WorkshopCalc
"#;
    let schema = r#"{"type":"object","properties":{},"additionalProperties":false}"#;

    // 2. Before host trust: faculty_compile_publish refuses BEFORE invoking Lean!
    let untrusted_compile = http.call(
        "faculty_compile_publish",
        json!({
            "workspace": ws,
            "entry_module": "WorkshopCalc",
            "modules": [{"module_name": "WorkshopCalc", "source": lean_v1}],
            "tools": [{
                "name": "workshop_calc",
                "description": "Live Lean calculator v1",
                "input_schema": schema,
                "entry_symbol": "erlkonig_calc",
            }],
        }),
    );
    assert_eq!(
        untrusted_compile["result"]["isError"],
        Value::Bool(true),
        "{untrusted_compile}"
    );
    assert!(
        untrusted_compile
            .to_string()
            .contains("host has not consented"),
        "{untrusted_compile}"
    );

    // 3. Trust both faculty and faculty-selection via ConfigMcp.
    http.call_config_mut(
        "config_set_trusted_faculty_collection",
        json!({"root": faculty_root, "trusted": true}),
    );
    http.call_config_mut(
        "config_set_trusted_faculty_collection",
        json!({"root": selection_root, "trusted": true}),
    );

    // 4. Broken Lean proof is rejected and publishes ZERO revisions.
    let broken_reply = http.call(
        "faculty_compile_publish",
        json!({
            "workspace": ws,
            "entry_module": "WorkshopCalc",
            "modules": [{"module_name": "WorkshopCalc", "source": lean_broken}],
            "tools": [{
                "name": "workshop_calc",
                "description": "Broken Lean calculator",
                "input_schema": schema,
                "entry_symbol": "erlkonig_calc",
            }],
        }),
    );
    assert_eq!(
        broken_reply["result"]["isError"],
        Value::Bool(true),
        "{broken_reply}"
    );
    assert!(
        broken_reply
            .to_string()
            .contains("Lean compile/proof failed"),
        "{broken_reply}"
    );
    let listed_empty: Value = serde_json::from_str(&call_text(
        &http.call("faculty_list", json!({"workspace": ws})),
    ))
    .unwrap();
    assert_eq!(listed_empty["revisions"], json!([]));
    assert_eq!(listed_empty["active_tools"], json!([]));

    // 5. Compile & publish proved Lean v1 purely over HTTP MCP -> appears live and executes!
    let pub_v1: Value = serde_json::from_str(&call_text(&http.call(
        "faculty_compile_publish",
        json!({
            "workspace": ws,
            "entry_module": "WorkshopCalc",
            "modules": [{"module_name": "WorkshopCalc", "source": lean_v1}],
            "tools": [{
                "name": "workshop_calc",
                "description": "Live Lean calculator v1",
                "input_schema": schema,
                "entry_symbol": "erlkonig_calc",
            }],
        }),
    )))
    .unwrap();
    let rev_v1 = pub_v1["published"][0]["revision"]
        .as_str()
        .unwrap()
        .to_owned();
    let build_v1 = pub_v1["build_input_digest"].as_str().unwrap().to_owned();
    let art_v1 = pub_v1["artifact_digest"].as_str().unwrap().to_owned();

    assert!(http.tool_names().iter().any(|n| n == "workshop_calc"));
    let out_v1 = call_text(&http.call("workshop_calc", json!({"workspace": ws})));
    assert!(out_v1.starts_with("calc-v1:"), "{out_v1}");

    // 6. Hot-swap to proved Lean v2 on the exact same open HTTP session!
    let pub_v2: Value = serde_json::from_str(&call_text(&http.call(
        "faculty_compile_publish",
        json!({
            "workspace": ws,
            "entry_module": "WorkshopCalc",
            "modules": [{"module_name": "WorkshopCalc", "source": lean_v2}],
            "tools": [{
                "name": "workshop_calc",
                "description": "Live Lean calculator v2",
                "input_schema": schema,
                "entry_symbol": "erlkonig_calc",
            }],
        }),
    )))
    .unwrap();
    let rev_v2 = pub_v2["published"][0]["revision"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(rev_v1, rev_v2);
    let out_v2 = call_text(&http.call("workshop_calc", json!({"workspace": ws})));
    assert!(out_v2.starts_with("calc-v2:"), "{out_v2}");

    // 7. faculty_list shows BOTH historical v1 and active v2, with consented=true.
    let listed: Value = serde_json::from_str(&call_text(
        &http.call("faculty_list", json!({"workspace": ws})),
    ))
    .unwrap();
    assert_eq!(listed["faculty_collection_trusted"], json!(true));
    assert_eq!(listed["selection_collection_trusted"], json!(true));
    assert_eq!(listed["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(listed["active_tools"][0]["revision"], json!(rev_v2));
    assert_eq!(listed["active_tools"][0]["consented"], json!(true));

    // 8. Roll back live to v1 via faculty_select!
    let rolled: Value = serde_json::from_str(&call_text(&http.call(
        "faculty_select",
        json!({
            "workspace": ws,
            "tool": "workshop_calc",
            "active": true,
            "revision": rev_v1,
            "build_input_digest": build_v1,
            "artifact_digest": art_v1,
        }),
    )))
    .unwrap();
    assert_eq!(rolled["revision"], json!(rev_v1));
    let out_back = call_text(&http.call("workshop_calc", json!({"workspace": ws})));
    assert!(out_back.starts_with("calc-v1:"), "{out_back}");

    // 9. Withdraw live via faculty_select(active: false) -> gone from tools/list and calls refused!
    let withdrawn: Value = serde_json::from_str(&call_text(&http.call(
        "faculty_select",
        json!({
            "workspace": ws,
            "tool": "workshop_calc",
            "active": false,
        }),
    )))
    .unwrap();
    assert_eq!(withdrawn["active"], json!(false));
    assert!(!http.tool_names().iter().any(|n| n == "workshop_calc"));
    let refused_after = http.call("workshop_calc", json!({"workspace": ws}));
    assert!(
        refused_after["error"].is_object()
            || refused_after["result"]["isError"] == Value::Bool(true),
        "{refused_after}"
    );

    runtime.finish().unwrap();
}

#[test]
fn runtime_faculty_mcp_compiles_from_code_collection_and_views_source_without_checkout() {
    let _tc = LeanToolchain::discover()
        .expect("Lean 4 toolchain must be installed for Code-backed faculty_mcp E2E test");
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().join("data"));
    std::fs::create_dir_all(&layout.dir).unwrap();
    let signer = init::prepare(&layout.bootstrap()).unwrap();

    {
        let mut node = NodeStore::open(&layout.default_pile(), signer).unwrap();
        let view = node.config().unwrap();
        node.put_settings(
            &view,
            &NodeSettings {
                mcp_port: 0,
                maintenance_enabled: false,
                relays: Some(Default::default()),
                mesh_seeds: Default::default(),
            },
        )
        .unwrap();
        node.close().unwrap();
    }

    let mut runtime = Runtime::start(&layout).unwrap();
    let mut http = McpHttpSession::open(&runtime, &layout);

    // 1. Create workspace (which already includes a private `code` role) + add `faculty`.
    let ws0 = http.call_config_mut(
        "config_create_workspace",
        json!({"label": "Code-Backed Lean"}),
    )["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let ws = http.call_config_mut(
        "config_edit_workspace",
        json!({"workspace": ws0, "add_private_role": "faculty"}),
    )["workspace"]
        .as_str()
        .unwrap()
        .to_owned();

    let inspect: Value =
        serde_json::from_str(&call_text(&http.call("config_inspect", json!({})))).unwrap();
    let faculty_root = inspect["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"].as_str() == Some(ws.as_str()))
        .unwrap()["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"].as_str() == Some("faculty"))
        .unwrap()["root"]
        .as_str()
        .unwrap()
        .to_owned();

    http.call_config_mut(
        "config_set_trusted_faculty_collection",
        json!({"root": faculty_root, "trusted": true}),
    );

    // 2. Build a scratch git repo `demo-lean` with v1 & v2 of `lean/CodeCalc.lean`,
    //    ingest BOTH commits into `Code` purely over HTTP MCP (`code_ingest`), then
    //    DELETE the git repository completely from disk!
    let repo_dir = dir.path().join("demo-lean");
    std::fs::create_dir_all(repo_dir.join("lean")).unwrap();
    let run_git = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .current_dir(&repo_dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Sol")
            .env("GIT_AUTHOR_EMAIL", "sol@example.invalid")
            .env("GIT_COMMITTER_NAME", "Sol")
            .env("GIT_COMMITTER_EMAIL", "sol@example.invalid")
            .output()
            .expect("git must be installed");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    run_git(&["init", "-b", "main"]);

    let lean_v1 = r#"namespace CodeCalc
def banner : String := "code-calc-v1"
theorem banner_len : banner.length = 12 := by decide

@[export erlkonig_code_calc]
def run (wsInput : ByteArray) : IO ByteArray :=
  pure (banner ++ ":" ++ toString wsInput.size).toUTF8
end CodeCalc
"#;
    std::fs::write(repo_dir.join("lean/CodeCalc.lean"), lean_v1).unwrap();
    run_git(&["add", "lean/CodeCalc.lean"]);
    run_git(&["commit", "-m", "v1"]);
    let sha_v1 = run_git(&["rev-parse", "HEAD"]);
    call_text(&http.call(
        "code_ingest",
        json!({"workspace": ws, "dirs": [repo_dir.to_str().unwrap()], "refs": ["main"]}),
    ));

    let lean_v2 = r#"namespace CodeCalc
def banner : String := "code-calc-v2"
theorem banner_len : banner.length = 12 := by decide

@[export erlkonig_code_calc]
def run (wsInput : ByteArray) : IO ByteArray :=
  pure (banner ++ ":" ++ toString wsInput.size).toUTF8
end CodeCalc
"#;
    std::fs::write(repo_dir.join("lean/CodeCalc.lean"), lean_v2).unwrap();
    run_git(&["add", "lean/CodeCalc.lean"]);
    run_git(&["commit", "-m", "v2"]);
    let sha_v2 = run_git(&["rev-parse", "HEAD"]);
    call_text(&http.call(
        "code_ingest",
        json!({"workspace": ws, "dirs": [repo_dir.to_str().unwrap()], "refs": ["main"]}),
    ));

    // Delete the git checkout completely before compiling anything!
    std::fs::remove_dir_all(&repo_dir).unwrap();
    assert!(!repo_dir.exists());

    let schema = r#"{"type":"object","properties":{},"additionalProperties":false}"#;

    // 3. Compile & publish v1 strictly from the workspace Code collection (zero inline source, zero checkout)!
    let pub_v1: Value = serde_json::from_str(&call_text(&http.call(
        "faculty_compile_publish",
        json!({
            "workspace": ws,
            "entry_module": "CodeCalc",
            "modules": [{
                "module_name": "CodeCalc",
                "code": {
                    "repo": "demo-lean",
                    "revision": sha_v1,
                    "path": "lean/CodeCalc.lean",
                }
            }],
            "tools": [{
                "name": "code_calc",
                "description": "Code-backed Lean calc v1",
                "input_schema": schema,
                "entry_symbol": "erlkonig_code_calc",
            }],
        }),
    )))
    .unwrap();
    let rev_v1 = pub_v1["published"][0]["revision"]
        .as_str()
        .unwrap()
        .to_owned();

    // 4. "View source" via faculty_list(revision: rev_v1) returns exact v1 Lean source & schema!
    let view_v1: Value = serde_json::from_str(&call_text(
        &http.call("faculty_list", json!({"workspace": ws, "revision": rev_v1})),
    ))
    .unwrap();
    assert_eq!(view_v1["source"].as_str(), Some(lean_v1));
    assert_eq!(view_v1["input_schema"].as_str(), Some(schema));
    assert_eq!(view_v1["active"], json!(true));
    assert_eq!(view_v1["consented"], json!(true));

    let out_v1 = call_text(&http.call("code_calc", json!({"workspace": ws})));
    assert!(out_v1.starts_with("code-calc-v1:"), "{out_v1}");

    // 5. Live hot-swap to v2 strictly from the workspace Code collection (still zero checkout on disk)!
    let pub_v2: Value = serde_json::from_str(&call_text(&http.call(
        "faculty_compile_publish",
        json!({
            "workspace": ws,
            "entry_module": "CodeCalc",
            "modules": [{
                "module_name": "CodeCalc",
                "code": {
                    "repo": "demo-lean",
                    "revision": sha_v2,
                    "path": "lean/CodeCalc.lean",
                }
            }],
            "tools": [{
                "name": "code_calc",
                "description": "Code-backed Lean calc v2",
                "input_schema": schema,
                "entry_symbol": "erlkonig_code_calc",
            }],
        }),
    )))
    .unwrap();
    let rev_v2 = pub_v2["published"][0]["revision"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(rev_v1, rev_v2);

    let view_v2: Value = serde_json::from_str(&call_text(
        &http.call("faculty_list", json!({"workspace": ws, "revision": rev_v2})),
    ))
    .unwrap();
    assert_eq!(view_v2["source"].as_str(), Some(lean_v2));
    assert_eq!(view_v2["active"], json!(true));

    let out_v2 = call_text(&http.call("code_calc", json!({"workspace": ws})));
    assert!(out_v2.starts_with("code-calc-v2:"), "{out_v2}");

    runtime.finish().unwrap();
}

#[test]
fn runtime_controller_notifies_live_stdio_bridge_on_external_faculty_commit_without_mcp_call() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().join("data"));
    std::fs::create_dir_all(&layout.dir).unwrap();
    let signer = init::prepare(&layout.bootstrap()).unwrap();
    let pile_path = layout.default_pile();
    let key_path = layout.default_key();

    // Configure mcp_port=0, maintenance_enabled=false before starting Runtime.
    {
        let mut node = NodeStore::open(&pile_path, signer.clone()).unwrap();
        let view = node.config().unwrap();
        node.put_settings(
            &view,
            &NodeSettings {
                mcp_port: 0,
                maintenance_enabled: false,
                relays: Some(Default::default()),
                mesh_seeds: Default::default(),
            },
        )
        .unwrap();
        node.close().unwrap();
    }

    let mut runtime = Runtime::start(&layout).unwrap();
    let mcp_url = runtime.status().mcp_url.expect("runtime MCP url");

    // Create a workspace with a private `faculty` collection via ConfigMcp.
    let mut http = McpHttpSession::open(&runtime, &layout);
    let created = http.call_config_mut(
        "config_create_workspace",
        json!({"label": "Sync Notify WS"}),
    );
    let ws0 = created["workspace"].as_str().unwrap().to_owned();
    let edited = http.call_config_mut(
        "config_edit_workspace",
        json!({"workspace": ws0, "add_private_role": "faculty"}),
    );
    let ws_hex = edited["workspace"].as_str().unwrap().to_owned();
    let ws_id = Id::from_hex(&ws_hex).unwrap();
    let inspect: Value =
        serde_json::from_str(&call_text(&http.call("config_inspect", json!({})))).unwrap();
    let fac_root_str = inspect["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"].as_str() == Some(ws_hex.as_str()))
        .unwrap()["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"].as_str() == Some("faculty"))
        .unwrap()["root"]
        .as_str()
        .unwrap();
    let fac_root_bytes: [u8; 32] = hex::decode(fac_root_str.strip_prefix("blake3:").unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let faculty_root = triblespace::core::collection::CollectionHandle::new(fac_root_bytes);

    // Open a live `erlkonig mcp-stdio` bridge against the real Runtime HTTP server.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (mut client_in, bridge_in) = tokio::io::duplex(64 * 1024);
        let (bridge_out, client_out) = tokio::io::duplex(64 * 1024);
        let layout_c = layout.clone();
        let url_c = mcp_url.clone();
        let bridge = tokio::spawn(async move {
            erlkonig_core::transport::forward(&layout_c, &url_c, bridge_in, bridge_out).await
        });
        let mut lines = BufReader::new(client_out).lines();

        client_in
            .write_all(
                br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"sync-notify-test","version":"1"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}
"#,
            )
            .await
            .unwrap();
        let init_line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(init_line.contains(r#""listChanged":true"#), "{init_line}");
        let list_before =
            tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        assert!(!list_before.contains("synced_external_tool"), "{list_before}");

        // Wait briefly so controller has seeded its baseline snapshot and the
        // companion GET SSE stream is registered before the external write lands.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        // Simulate a remote peer sync arriving directly into `faculty_root` on the
        // pile (bypassing `faculty_compile_publish` / `WorkspaceDispatch` completely!).
        let pile_c = pile_path.clone();
        let key_c = key_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut routes = BTreeMap::new();
            routes.insert(FACULTY_SCOPE_ID, faculty_root);
            let storage = Storage::shared(pile_c, Some(key_c)).with_collections(routes);
            let fac_col = storage
                .with_authored(|writer, rt| {
                    let id = writer.key().id();
                    storage.open_collection_write_as(writer.store(), FACULTY_SCOPE_ID, &id, rt)
                })
                .unwrap();
            let schema = r#"{"type":"object","properties":{},"additionalProperties":false}"#;
            publish_tool_revision(
                &storage,
                fac_col,
                "synced_external_tool",
                "Arrived via external pile append",
                schema,
                &[],
                "erlkonig_synced_dummy",
                None,
                None,
                &[],
            )
            .unwrap();
        })
        .await
        .unwrap();

        // Controller's 200ms FacultyRouteObserver detects the new foundation on
        // `faculty_root` and pushes `notifications/tools/list_changed` live to our bridge!
        let notif = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .expect("expected live notifications/tools/list_changed after external pile append")
            .unwrap()
            .unwrap();
        assert!(notif.contains("notifications/tools/list_changed"), "{notif}");

        // Re-listing tools on the exact same live bridge immediately shows the synced tool!
        client_in
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\",\"params\":{}}\n")
            .await
            .unwrap();
        let list_after =
            tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        assert!(
            list_after.contains("synced_external_tool")
                && list_after.contains("Arrived via external pile append"),
            "workspace {ws_id:X} synced tool missing: {list_after}"
        );

        drop(client_in);
        bridge.await.unwrap().unwrap();
    });

    runtime.finish().unwrap();
}

#[test]
fn runtime_faculty_mcp_compiles_rust_guests_with_kit_code_and_hotswaps_live() {
    use erlkonig_core::rust_faculty::{RustDepKit, RustToolchain};
    use std::path::PathBuf;

    let _tc = RustToolchain::discover()
        .expect("Rust toolchain must be installed for live Rust faculty_mcp HTTP E2E test");

    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().join("data"));
    std::fs::create_dir_all(&layout.dir).unwrap();
    let signer = init::prepare(&layout.bootstrap()).unwrap();

    {
        let mut node = NodeStore::open(&layout.default_pile(), signer).unwrap();
        let view = node.config().unwrap();
        node.put_settings(
            &view,
            &NodeSettings {
                mcp_port: 0,
                maintenance_enabled: false,
                relays: Some(Default::default()),
                mesh_seeds: Default::default(),
            },
        )
        .unwrap();
        node.close().unwrap();
    }

    let mut runtime = Runtime::start(&layout).unwrap();
    let mut http = McpHttpSession::open(&runtime, &layout);

    // 1. Create a workspace with `faculty` and `faculty-selection` (alongside default `goals` and `code`).
    let ws0 = http.call_config_mut(
        "config_create_workspace",
        json!({"label": "Rust MCP Publish WS"}),
    )["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let ws1 = http.call_config_mut(
        "config_edit_workspace",
        json!({"workspace": ws0, "add_private_role": "faculty"}),
    )["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let ws = http.call_config_mut(
        "config_edit_workspace",
        json!({"workspace": ws1, "add_private_role": "faculty-selection"}),
    )["workspace"]
        .as_str()
        .unwrap()
        .to_owned();

    let inspect: Value =
        serde_json::from_str(&call_text(&http.call("config_inspect", json!({})))).unwrap();
    let roles = inspect["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"].as_str() == Some(ws.as_str()))
        .unwrap()["roles"]
        .as_array()
        .unwrap();
    let role_root = |name: &str| -> String {
        roles
            .iter()
            .find(|r| r["role"].as_str() == Some(name))
            .unwrap()["root"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let faculty_root = role_root("faculty");
    let selection_root = role_root("faculty-selection");

    // Seed a couple of real goals through ordinary MCP so we can compare byte-for-byte later.
    call_text(&http.call(
        "goals_add",
        json!({"workspace": ws, "title": "Rust MCP parent goal", "status": "doing", "tags": ["rust", "urgent"]}),
    ));
    call_text(&http.call(
        "goals_add",
        json!({"workspace": ws, "title": "Rust MCP done goal", "status": "done", "tags": ["shipped"]}),
    ));
    let builtin_board = call_text(&http.call("goals_list", json!({"workspace": ws})));
    let builtin_board_all =
        call_text(&http.call("goals_list", json!({"workspace": ws, "all": true})));
    assert!(
        builtin_board.contains("Rust MCP parent goal"),
        "{builtin_board}"
    );
    assert!(
        !builtin_board.contains("Rust MCP done goal"),
        "{builtin_board}"
    );
    assert!(
        builtin_board_all.contains("Rust MCP done goal"),
        "{builtin_board_all}"
    );

    let zero_dep_lib = r#"mod msg;
use std::ffi::{CStr, c_char, c_int, c_void};

unsafe extern "C" {
    fn malloc(size: usize) -> *mut u8;
    fn free(ptr: *mut u8);
}

#[no_mangle]
pub extern "C" fn erlkonig_faculty_abi_version() -> u32 { 2 }
#[no_mangle]
pub unsafe extern "C" fn erlkonig_faculty_export_kind(name: *const c_char) -> c_int {
    if name.is_null() { return 0; }
    let s = unsafe { CStr::from_ptr(name) }.to_bytes();
    if s == b"erlkonig_rust_calc" { 3 } else { 0 }
}
#[no_mangle]
pub extern "C" fn erlkonig_faculty_init(_: c_int) -> c_int { 0 }
#[no_mangle]
pub extern "C" fn erlkonig_faculty_thread_init() {}
#[no_mangle]
pub extern "C" fn erlkonig_faculty_thread_finalize() {}
#[no_mangle]
pub unsafe extern "C" fn erlkonig_faculty_free(ptr: *mut u8) {
    if !ptr.is_null() {
        unsafe { free(ptr); }
    }
}
#[no_mangle]
pub unsafe extern "C" fn erlkonig_faculty_call_utf8(
    _: *const c_char,
    _: *const u8,
    _: usize,
    out: *mut *mut u8,
    len: *mut usize,
) -> c_int {
    if !out.is_null() { unsafe { *out = std::ptr::null_mut(); } }
    if !len.is_null() { unsafe { *len = 0; } }
    -2
}
#[no_mangle]
pub unsafe extern "C" fn erlkonig_faculty_call_bytes(
    _: *const c_char,
    _: *const u8,
    _: usize,
    out: *mut *mut u8,
    len: *mut usize,
) -> c_int {
    if !out.is_null() { unsafe { *out = std::ptr::null_mut(); } }
    if !len.is_null() { unsafe { *len = 0; } }
    -2
}
#[no_mangle]
pub unsafe extern "C" fn erlkonig_faculty_call_host(
    _name: *const c_char,
    _op: *const c_void,
    _host_free: *const c_void,
    _ctx: *mut c_void,
    _in_ptr: *const u8,
    _in_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> c_int {
    let bytes = msg::banner().into_bytes();
    let buf = unsafe { malloc(bytes.len().max(1)) };
    if buf.is_null() { return -3; }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len());
        *out_ptr = buf;
        *out_len = bytes.len();
    }
    0
}
"#;
    let zero_dep_msg_v1 = "pub fn banner() -> String { \"rust-calc-v1\".to_owned() }\n";
    let empty_schema = r#"{"type":"object","properties":{},"additionalProperties":false}"#;

    // 2. Untrusted faculty collection MUST refuse Rust compile BEFORE touching rustc.
    let untrusted = http.call(
        "faculty_compile_publish",
        json!({
            "workspace": ws,
            "language": "rust",
            "crate_root": "lib.rs",
            "files": [
                {"path": "lib.rs", "source": zero_dep_lib},
                {"path": "msg.rs", "source": zero_dep_msg_v1}
            ],
            "tools": [{
                "name": "rust_calc",
                "description": "Zero-dep Rust calc",
                "input_schema": empty_schema,
                "entry_symbol": "erlkonig_rust_calc"
            }]
        }),
    );
    assert_eq!(untrusted["result"]["isError"], json!(true), "{untrusted}");
    assert!(
        untrusted.to_string().contains("untrusted collection"),
        "{untrusted}"
    );

    // Trust faculty + faculty-selection live.
    http.call_config_mut(
        "config_set_trusted_faculty_collection",
        json!({"root": faculty_root, "trusted": true}),
    );
    http.call_config_mut(
        "config_set_trusted_faculty_collection",
        json!({"root": selection_root, "trusted": true}),
    );

    // 3. Compile & publish zero-dep Rust guest (v1) over live HTTP MCP, check "view source",
    //    and verify failed type error + env! reads publish nothing and keep v1 serving.
    let pub_calc: Value = serde_json::from_str(&call_text(&http.call(
        "faculty_compile_publish",
        json!({
            "workspace": ws,
            "language": "rust",
            "crate_root": "lib.rs",
            "files": [
                {"path": "lib.rs", "source": zero_dep_lib},
                {"path": "msg.rs", "source": zero_dep_msg_v1}
            ],
            "tools": [{
                "name": "rust_calc",
                "description": "Zero-dep Rust calc v1",
                "input_schema": empty_schema,
                "entry_symbol": "erlkonig_rust_calc"
            }]
        }),
    )))
    .unwrap();
    assert_eq!(pub_calc["language"], json!("rust"));
    assert_eq!(pub_calc["target_triple"], json!(HOST_TARGET));
    assert_eq!(pub_calc["file_count"], json!(2));
    assert!(pub_calc["kit"].is_null());
    let rev_calc = pub_calc["published"][0]["revision"]
        .as_str()
        .unwrap()
        .to_owned();

    assert!(
        http.tool_names().iter().any(|n| n == "rust_calc"),
        "rust_calc must appear live in tools/list"
    );
    assert_eq!(
        call_text(&http.call("rust_calc", json!({"workspace": ws}))),
        "rust-calc-v1"
    );

    let view_calc: Value = serde_json::from_str(&call_text(&http.call(
        "faculty_list",
        json!({"workspace": ws, "revision": rev_calc}),
    )))
    .unwrap();
    assert_eq!(view_calc["source"].as_str(), Some(zero_dep_lib));
    assert_eq!(view_calc["active"], json!(true));

    // Type error publishes nothing and leaves rust_calc v1 serving.
    let bad_type = http.call(
        "faculty_compile_publish",
        json!({
            "workspace": ws,
            "language": "rust",
            "crate_root": "lib.rs",
            "files": [
                {"path": "lib.rs", "source": zero_dep_lib},
                {"path": "msg.rs", "source": "pub fn banner() -> String { 123u32 }\n"}
            ],
            "tools": [{
                "name": "rust_calc",
                "description": "Broken v2",
                "input_schema": empty_schema,
                "entry_symbol": "erlkonig_rust_calc"
            }]
        }),
    );
    assert_eq!(bad_type["result"]["isError"], json!(true), "{bad_type}");
    assert_eq!(
        call_text(&http.call("rust_calc", json!({"workspace": ws}))),
        "rust-calc-v1"
    );

    // env! lookup is refused by dep-info check and publishes nothing.
    let bad_env = http.call(
        "faculty_compile_publish",
        json!({
            "workspace": ws,
            "language": "rust",
            "crate_root": "lib.rs",
            "files": [
                {"path": "lib.rs", "source": zero_dep_lib},
                {"path": "msg.rs", "source": "pub fn banner() -> String { env!(\"HOME\").to_owned() }\n"}
            ],
            "tools": [{
                "name": "rust_calc",
                "description": "Env leak v2",
                "input_schema": empty_schema,
                "entry_symbol": "erlkonig_rust_calc"
            }]
        }),
    );
    assert_eq!(bad_env["result"]["isError"], json!(true), "{bad_env}");
    assert!(
        bad_env.to_string().contains("environment variable"),
        "{bad_env}"
    );

    // Unknown host kit name is refused cleanly before rustc runs.
    let unknown_kit = http.call(
        "faculty_compile_publish",
        json!({
            "workspace": ws,
            "language": "rust",
            "kit": "no-such-kit",
            "crate_root": "lib.rs",
            "files": [{"path": "lib.rs", "source": zero_dep_lib}],
            "tools": [{
                "name": "rust_calc",
                "description": "Bad kit",
                "input_schema": empty_schema,
                "entry_symbol": "erlkonig_rust_calc"
            }]
        }),
    );
    assert_eq!(
        unknown_kit["result"]["isError"],
        json!(true),
        "{unknown_kit}"
    );
    assert!(
        unknown_kit
            .to_string()
            .contains("unknown Rust dependency kit"),
        "{unknown_kit}"
    );

    // 4. Register host-owned `RustDepKit` ("erlkonig-guest"), verify `faculty_list` surfaces it,
    //    ingest real `goals_list` (`lib.rs`, `compass.rs`, `read.rs`) into `Code`, delete the
    //    git checkout, and compile + publish `goals_list` strictly from `Code` + pinned kit!
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let guests_dir = manifest_dir.join("../../guests");
    let kit_target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from);
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        "erlkonig-goals-guest",
        &["anybytes", "anyhow", "erlkonig_guest", "triblespace"],
        &kit_target,
    )
    .expect("build pinned erlkonig-guest RustDepKit");
    let expected_kit_digest = hex::encode(kit.digest().unwrap());
    let expected_kit_source_digest = hex::encode(kit.source_digest().unwrap());
    assert_ne!(expected_kit_source_digest, expected_kit_digest);
    runtime
        .register_rust_dep_kit("erlkonig-guest", kit)
        .unwrap();

    let listed_kits: Value = serde_json::from_str(&call_text(
        &http.call("faculty_list", json!({"workspace": ws})),
    ))
    .unwrap();
    let kit_entry = listed_kits["rust_kits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["name"].as_str() == Some("erlkonig-guest"))
        .expect("erlkonig-guest kit listed in faculty_list");
    assert_eq!(
        kit_entry["digest"].as_str(),
        Some(expected_kit_digest.as_str())
    );
    assert_eq!(
        kit_entry["source_digest"].as_str(),
        Some(expected_kit_source_digest.as_str())
    );

    let raw_lib = std::fs::read_to_string(guests_dir.join("goals/src/lib.rs")).unwrap();
    let rust_lib_src = raw_lib
        .replace(
            "#[path = \"../../../../faculties/src/schemas/compass.rs\"]\n",
            "",
        )
        .replace(
            "#[path = \"../../../../faculties/src/goals/read.rs\"]\n",
            "",
        );
    assert_ne!(rust_lib_src, raw_lib);
    let compass_src =
        std::fs::read_to_string(manifest_dir.join("../../../faculties/src/schemas/compass.rs"))
            .unwrap();
    let read_src =
        std::fs::read_to_string(manifest_dir.join("../../../faculties/src/goals/read.rs")).unwrap();

    let repo_dir = dir.path().join("goals-guest-repo");
    std::fs::create_dir_all(repo_dir.join("src")).unwrap();
    std::fs::write(repo_dir.join("src/lib.rs"), &rust_lib_src).unwrap();
    std::fs::write(repo_dir.join("src/compass.rs"), &compass_src).unwrap();
    std::fs::write(repo_dir.join("src/read.rs"), &read_src).unwrap();
    let run_git = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .current_dir(&repo_dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test Author")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test Author")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .expect("git must be installed");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["add", "src/lib.rs", "src/compass.rs", "src/read.rs"]);
    run_git(&["commit", "-m", "goals guest v1"]);
    let sha_v1 = run_git(&["rev-parse", "HEAD"]);
    call_text(&http.call(
        "code_ingest",
        json!({"workspace": ws, "dirs": [repo_dir.to_str().unwrap()], "refs": ["main"]}),
    ));
    let rust_lib_v2 = rust_lib_src.replace(
        "Ok(board.text)",
        "Ok(format!(\"[rust-goals-v2]\\n{}\", board.text))",
    );
    assert_ne!(rust_lib_v2, rust_lib_src);
    std::fs::write(repo_dir.join("src/lib.rs"), &rust_lib_v2).unwrap();
    run_git(&["add", "src/lib.rs"]);
    run_git(&["commit", "-m", "goals guest v2"]);
    let sha_v2 = run_git(&["rev-parse", "HEAD"]);
    call_text(&http.call(
        "code_ingest",
        json!({"workspace": ws, "dirs": [repo_dir.to_str().unwrap()], "refs": ["main"]}),
    ));
    std::fs::remove_dir_all(&repo_dir).unwrap();
    assert!(!repo_dir.exists());

    let pub_goals: Value = serde_json::from_str(&call_text(&http.call(
        "faculty_compile_publish",
        json!({
            "workspace": ws,
            "language": "rust",
            "kit": "erlkonig-guest",
            "crate_root": "lib.rs",
            "files": [
                {"path": "lib.rs", "code": {"repo": "goals-guest-repo", "revision": sha_v1, "path": "src/lib.rs"}},
                {"path": "compass.rs", "code": {"repo": "goals-guest-repo", "revision": sha_v1, "path": "src/compass.rs"}},
                {"path": "read.rs", "code": {"repo": "goals-guest-repo", "revision": sha_v1, "path": "src/read.rs"}}
            ],
            "tools": [{
                "name": "goals_list",
                "description": "Code-backed Rust goals_list v1",
                "input_schema": GOALS_LIST_SCHEMA,
                "entry_symbol": "erlkonig_goals_list",
                "required_roles": ["compass"]
            }]
        }),
    )))
    .unwrap();
    assert_eq!(pub_goals["language"], json!("rust"));
    assert_eq!(pub_goals["kit"], json!("erlkonig-guest"));
    assert_eq!(pub_goals["kit_digest"], json!(expected_kit_digest));
    assert_eq!(
        pub_goals["kit_source_digest"],
        json!(expected_kit_source_digest)
    );
    assert_eq!(pub_goals["file_count"], json!(3));
    let rev_goals_v1 = pub_goals["published"][0]["revision"]
        .as_str()
        .unwrap()
        .to_owned();

    // Live override matches built-in Goals::board byte-for-byte on the same open HTTP session.
    assert_eq!(
        call_text(&http.call("goals_list", json!({"workspace": ws}))),
        builtin_board
    );
    assert_eq!(
        call_text(&http.call("goals_list", json!({"workspace": ws, "all": true}))),
        builtin_board_all
    );

    // Hot-swap to Code revision v2 (observable `[rust-goals-v2]` prefix proves the
    // loaded Rust guest actually replaced built-in `goals_list`), then roll back to v1.
    let pub_goals_v2: Value = serde_json::from_str(&call_text(&http.call(
        "faculty_compile_publish",
        json!({
            "workspace": ws,
            "language": "rust",
            "kit": "erlkonig-guest",
            "crate_root": "lib.rs",
            "files": [
                {"path": "lib.rs", "code": {"repo": "goals-guest-repo", "revision": sha_v2, "path": "src/lib.rs"}},
                {"path": "compass.rs", "code": {"repo": "goals-guest-repo", "revision": sha_v2, "path": "src/compass.rs"}},
                {"path": "read.rs", "code": {"repo": "goals-guest-repo", "revision": sha_v2, "path": "src/read.rs"}}
            ],
            "tools": [{
                "name": "goals_list",
                "description": "Code-backed Rust goals_list v2",
                "input_schema": GOALS_LIST_SCHEMA,
                "entry_symbol": "erlkonig_goals_list",
                "required_roles": ["compass"]
            }]
        }),
    )))
    .unwrap();
    let rev_goals_v2 = pub_goals_v2["published"][0]["revision"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(rev_goals_v2, rev_goals_v1);
    let expected_v2 = format!("[rust-goals-v2]\n{builtin_board}");
    assert_eq!(
        call_text(&http.call("goals_list", json!({"workspace": ws}))),
        expected_v2
    );
    call_text(&http.call(
        "faculty_select",
        json!({"workspace": ws, "tool": "goals_list", "active": true, "revision": rev_goals_v1}),
    ));
    assert_eq!(
        call_text(&http.call("goals_list", json!({"workspace": ws}))),
        builtin_board
    );

    // 5. Cold restart with NO registered Rust kit: precompiled artifacts still serve
    //    from the pile and can still roll forward/back without needing rustc or the kit!
    runtime.finish().unwrap();
    let mut runtime2 = Runtime::start(&layout).unwrap();
    let mut http2 = McpHttpSession::open(&runtime2, &layout);
    assert_eq!(
        call_text(&http2.call("rust_calc", json!({"workspace": ws}))),
        "rust-calc-v1"
    );
    assert_eq!(
        call_text(&http2.call("goals_list", json!({"workspace": ws}))),
        builtin_board
    );
    call_text(&http2.call(
        "faculty_select",
        json!({"workspace": ws, "tool": "goals_list", "active": true, "revision": rev_goals_v2}),
    ));
    assert_eq!(
        call_text(&http2.call("goals_list", json!({"workspace": ws}))),
        expected_v2
    );

    // Withdraw rust_calc live via faculty_select(active: false).
    call_text(&http2.call(
        "faculty_select",
        json!({"workspace": ws, "tool": "rust_calc", "active": false}),
    ));
    assert!(
        !http2.tool_names().iter().any(|n| n == "rust_calc"),
        "withdrawn rust_calc must leave tools/list"
    );

    runtime2.finish().unwrap();
}

#[test]
fn runtime_rust_write_guests_enforce_consent_pin_write_roles_and_write_admission_live() {
    use std::path::PathBuf;

    use erlkonig_core::loaded_faculty::FACULTY_SELECTION_SCOPE_ID;
    use erlkonig_core::rust_faculty::{RustDepKit, RustToolchain};

    let _tc = RustToolchain::discover()
        .expect("rustc must be installed for live Rust write-guest HTTP E2E test");
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().join("data"));
    std::fs::create_dir_all(&layout.dir).unwrap();
    let signer = init::prepare(&layout.bootstrap()).unwrap();

    // Seed a peer-owned Goals collection where this node's signer is granted
    // READ capability only (NO WRITE capability), so we can verify both hosted
    // and Rust-guest reads succeed while both refuse WRITE admission identically.
    let ro_signer = ed25519_dalek::SigningKey::from_bytes(&[0x55; 32]);
    let ro_goals_handle = {
        let storage = Storage::shared_local(layout.default_pile(), Some(layout.default_key()));
        let handle = storage
            .with_store(|store, node_signer, runtime| {
                let col = store
                    .collection("peer-ro-goals", private_policy(ro_signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                let read_cap = IntoBlob::<blobencodings::SimpleArchive>::to_blob(
                    entity! { capability_action: triblespace::core::collection::ACTION_READ }
                        .facts()
                        .clone(),
                );
                let read_cap_h = store.put(read_cap).map_err(|e| anyhow!("{e:?}"))?;
                store
                    .insert_proof(CapabilityProof::new(
                        triblespace::core::capability::CapabilityResource::new(col.handle().raw),
                        &ro_signer,
                        read_cap_h,
                        node_signer.verifying_key(),
                    ))
                    .map_err(|e| anyhow!("{e:?}"))?;
                let now = faculties::clock::point_now()?;
                let mut frag = faculties::goals::kind_catalog_fragment();
                let (goal_frag, goal_id) = faculties::goals::goal_fragment(
                    "Peer-owned read-only goal",
                    vec!["ro".to_owned()],
                    None,
                    now,
                )?;
                frag += goal_frag;
                frag += faculties::goals::status_fragment(goal_id, "todo", None, now)?;
                std::thread::sleep(std::time::Duration::from_millis(1));
                let later = faculties::clock::point_now()?;
                frag += faculties::goals::status_fragment(goal_id, "doing", None, later)?;
                store
                    .commit(col, &ro_signer, frag)
                    .map_err(|e| anyhow!("{e:?}"))?;
                runtime.block_on(faculties::storage::ensure_downstream(
                    store,
                    col,
                    node_signer,
                ))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(col.handle())
            })
            .unwrap();
        storage.close().unwrap();
        handle
    };

    {
        let mut node = NodeStore::open(&layout.default_pile(), signer.clone()).unwrap();
        let view = node.config().unwrap();
        node.put_settings(
            &view,
            &NodeSettings {
                mcp_port: 0,
                maintenance_enabled: false,
                relays: Some(Default::default()),
                mesh_seeds: Default::default(),
            },
        )
        .unwrap();
        node.close().unwrap();
    }

    let mut runtime = Runtime::start(&layout).unwrap();
    let mut http = McpHttpSession::open(&runtime, &layout);

    // Create writable workspace with `faculty` + `faculty-selection` (+ default `compass` & `code`).
    let ws0 = http.call_config_mut(
        "config_create_workspace",
        json!({"label": "Rust Write Guest WS"}),
    )["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let ws1 = http.call_config_mut(
        "config_edit_workspace",
        json!({"workspace": ws0, "add_private_role": "faculty"}),
    )["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let ws_rw = http.call_config_mut(
        "config_edit_workspace",
        json!({"workspace": ws1, "add_private_role": "faculty-selection"}),
    )["workspace"]
        .as_str()
        .unwrap()
        .to_owned();

    let inspect: Value =
        serde_json::from_str(&call_text(&http.call("config_inspect", json!({})))).unwrap();
    let roles = inspect["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"].as_str() == Some(ws_rw.as_str()))
        .unwrap()["roles"]
        .as_array()
        .unwrap();
    let role_root = |name: &str| -> String {
        roles
            .iter()
            .find(|r| r["role"].as_str() == Some(name))
            .unwrap()["root"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let faculty_root = role_root("faculty");
    let selection_root = role_root("faculty-selection");
    let faculty_handle = erlkonig_core::config::parse_handle(&faculty_root).unwrap();
    let selection_handle = erlkonig_core::config::parse_handle(&selection_root).unwrap();

    // Create a second workspace sharing the exact same trusted `faculty` and
    // `faculty-selection`, but routed to the peer-owned READ-ONLY `ro_goals_handle`.
    let ws_ro = {
        let mut ro = Workspace::new("Rust Write Guest RO WS");
        ro.routes.insert(GOALS_SCOPE, ro_goals_handle);
        ro.routes.insert(FACULTY_SCOPE_ID, faculty_handle);
        ro.routes
            .insert(FACULTY_SELECTION_SCOPE_ID, selection_handle);
        let view = runtime.config().unwrap();
        format!("{:X}", runtime.put_workspace(&view, &ro).unwrap())
    };

    // Seed one baseline goal via built-in `goals_add` so `ws_rw`'s `compass`
    // collection has its standard attached LWW status register (as on a
    // maintained workspace); `ws_ro` below deliberately has NO LWW attachment
    // so both the attached fast path and the unattached fallback are verified.
    call_text(&http.call(
        "goals_add",
        json!({"workspace": ws_rw, "title": "Hosted baseline goal", "status": "todo"}),
    ));

    // Trust faculty + faculty-selection live.
    http.call_config_mut(
        "config_set_trusted_faculty_collection",
        json!({"root": faculty_root, "trusted": true}),
    );
    http.call_config_mut(
        "config_set_trusted_faculty_collection",
        json!({"root": selection_root, "trusted": true}),
    );

    // Register pinned `erlkonig-guest` kit and ingest real `guests/goals` into `Code`.
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let guests_dir = manifest_dir.join("../../guests");
    let kit_target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from);
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        "erlkonig-goals-guest",
        &["anybytes", "anyhow", "erlkonig_guest", "triblespace"],
        &kit_target,
    )
    .expect("build pinned erlkonig-guest RustDepKit");
    runtime
        .register_rust_dep_kit("erlkonig-guest", kit)
        .unwrap();

    let raw_lib = std::fs::read_to_string(guests_dir.join("goals/src/lib.rs")).unwrap();
    let rust_lib_src = raw_lib
        .replace(
            "#[path = \"../../../../faculties/src/schemas/compass.rs\"]\n",
            "",
        )
        .replace(
            "#[path = \"../../../../faculties/src/goals/read.rs\"]\n",
            "",
        );
    let compass_src =
        std::fs::read_to_string(manifest_dir.join("../../../faculties/src/schemas/compass.rs"))
            .unwrap();
    let read_src =
        std::fs::read_to_string(manifest_dir.join("../../../faculties/src/goals/read.rs")).unwrap();

    let repo_dir = dir.path().join("goals-write-guest-repo");
    std::fs::create_dir_all(repo_dir.join("src")).unwrap();
    std::fs::write(repo_dir.join("src/lib.rs"), &rust_lib_src).unwrap();
    std::fs::write(repo_dir.join("src/compass.rs"), &compass_src).unwrap();
    std::fs::write(repo_dir.join("src/read.rs"), &read_src).unwrap();
    let run_git = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .current_dir(&repo_dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test Author")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test Author")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .expect("git must be installed");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["add", "src/lib.rs", "src/compass.rs", "src/read.rs"]);
    run_git(&["commit", "-m", "goals write guest v1"]);
    let sha = run_git(&["rev-parse", "HEAD"]);
    call_text(&http.call(
        "code_ingest",
        json!({"workspace": ws_rw, "dirs": [repo_dir.to_str().unwrap()], "refs": ["main"]}),
    ));
    std::fs::remove_dir_all(&repo_dir).unwrap();

    let goals_add_schema = r#"{"type":"object","properties":{"title":{"type":"string"},"status":{"type":"string","default":"todo"},"parent":{"type":"string"},"tags":{"type":"array","items":{"type":"string"},"default":[]},"note":{"type":"string"},"persona":{"type":"string"}},"required":["title"],"additionalProperties":false}"#;
    let goals_move_schema = r#"{"type":"object","properties":{"id":{"type":"string"},"status":{"type":"string"},"persona":{"type":"string"}},"required":["id","status"],"additionalProperties":false}"#;
    let goals_tag_schema = r#"{"type":"object","properties":{"id":{"type":"string"},"tags":{"type":"array","items":{"type":"string"},"minItems":1}},"required":["id","tags"],"additionalProperties":false}"#;

    let published: Value = serde_json::from_str(&call_text(&http.call(
        "faculty_compile_publish",
        json!({
            "workspace": ws_rw,
            "language": "rust",
            "kit": "erlkonig-guest",
            "crate_root": "lib.rs",
            "files": [
                {"path": "lib.rs", "code": {"repo": "goals-write-guest-repo", "revision": sha, "path": "src/lib.rs"}},
                {"path": "compass.rs", "code": {"repo": "goals-write-guest-repo", "revision": sha, "path": "src/compass.rs"}},
                {"path": "read.rs", "code": {"repo": "goals-write-guest-repo", "revision": sha, "path": "src/read.rs"}}
            ],
            "tools": [
                {
                    "name": "goals_list",
                    "description": "Rust guest goals_list",
                    "input_schema": GOALS_LIST_SCHEMA,
                    "entry_symbol": "erlkonig_goals_list",
                    "required_roles": ["compass"]
                },
                {
                    "name": "goals_add",
                    "description": "Rust guest goals_add",
                    "input_schema": goals_add_schema,
                    "entry_symbol": "erlkonig_goals_add",
                    "required_roles": ["compass"],
                    "write_roles": ["compass"]
                },
                {
                    "name": "goals_move",
                    "description": "Rust guest goals_move",
                    "input_schema": goals_move_schema,
                    "entry_symbol": "erlkonig_goals_move",
                    "required_roles": ["compass"],
                    "write_roles": ["compass"]
                },
                {
                    "name": "goals_tag",
                    "description": "Rust guest goals_tag",
                    "input_schema": goals_tag_schema,
                    "entry_symbol": "erlkonig_goals_tag",
                    "required_roles": ["compass"],
                    "write_roles": ["compass"]
                }
            ]
        }),
    )))
    .unwrap();
    let rev_for = |tool: &str| -> String {
        published["published"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["tool"].as_str() == Some(tool))
            .unwrap()["revision"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let rev_list = rev_for("goals_list");
    let rev_move = rev_for("goals_move");

    // 1. Live Rust guest write flow + read-after-write parity with built-in hosted tools.
    let add_out = call_text(&http.call(
        "goals_add",
        json!({
            "workspace": ws_rw,
            "title": "Live Rust write goal",
            "status": "todo",
            "tags": ["rust"],
            "note": "Track [spec](wiki:cafe0123)"
        }),
    ));
    let goal_hex = add_out
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("Added goal "))
        .expect("Added goal receipt")
        .to_owned();
    assert_eq!(goal_hex.len(), 32, "{add_out}");

    let move_out = call_text(&http.call(
        "goals_move",
        json!({"workspace": ws_rw, "id": &goal_hex[..10], "status": "doing"}),
    ));
    assert_eq!(move_out, format!("Moved goal {goal_hex} to doing\n"));

    let tag_out = call_text(&http.call(
        "goals_tag",
        json!({"workspace": ws_rw, "id": &goal_hex[..10], "tags": ["shipped", "rust"]}),
    ));
    assert_eq!(
        tag_out,
        format!("Tagged goal {goal_hex}: shipped\nGoal {goal_hex} already has: rust\n")
    );

    let guest_board = call_text(&http.call("goals_list", json!({"workspace": ws_rw})));
    assert!(guest_board.contains("== DOING (1) =="), "{guest_board}");
    assert!(
        guest_board.contains("Live Rust write goal"),
        "{guest_board}"
    );
    let builtin_show =
        call_text(&http.call("goals_show", json!({"workspace": ws_rw, "id": goal_hex})));
    assert!(builtin_show.contains("Status: doing"), "{builtin_show}");
    assert!(
        builtin_show.contains("Tags: rust, shipped"),
        "{builtin_show}"
    );
    assert!(
        builtin_show.contains("Track [spec](wiki:cafe0123)"),
        "{builtin_show}"
    );
    assert!(builtin_show.contains("wiki:cafe0123"), "{builtin_show}");

    // Withdraw Rust goals_list so built-in hosted goals_list runs and compare byte-for-byte.
    call_text(&http.call(
        "faculty_select",
        json!({"workspace": ws_rw, "tool": "goals_list", "active": false}),
    ));
    let hosted_board = call_text(&http.call("goals_list", json!({"workspace": ws_rw})));
    assert_eq!(guest_board, hosted_board);
    call_text(&http.call(
        "faculty_select",
        json!({"workspace": ws_rw, "tool": "goals_list", "active": true, "revision": rev_list}),
    ));

    // 2. Pin `allowed_write_roles` enforcement: re-pinning `goals_move` read-only
    //    (default `allowed_write_roles: []`) MUST refuse writes even though the
    //    revision declares `write_roles: ["compass"]`.
    call_text(&http.call(
        "faculty_select",
        json!({"workspace": ws_rw, "tool": "goals_move", "active": true, "revision": rev_move}),
    ));
    let pin_refused = http.call(
        "goals_move",
        json!({"workspace": ws_rw, "id": goal_hex, "status": "done"}),
    );
    assert_eq!(
        pin_refused["result"]["isError"],
        Value::Bool(true),
        "{pin_refused}"
    );
    assert!(
        pin_refused.to_string().contains("undeclared write_role"),
        "{pin_refused}"
    );
    assert_eq!(
        call_text(&http.call("goals_list", json!({"workspace": ws_rw}))),
        hosted_board
    );

    // Re-pin with explicit `allowed_write_roles: ["compass"]` -> write succeeds again.
    call_text(&http.call(
        "faculty_select",
        json!({
            "workspace": ws_rw,
            "tool": "goals_move",
            "active": true,
            "revision": rev_move,
            "allowed_write_roles": ["compass"]
        }),
    ));
    assert_eq!(
        call_text(&http.call(
            "goals_move",
            json!({"workspace": ws_rw, "id": goal_hex, "status": "done"}),
        )),
        format!("Moved goal {goal_hex} to done\n")
    );
    let done_board = call_text(&http.call("goals_list", json!({"workspace": ws_rw, "all": true})));
    assert!(done_board.contains("== DONE (1) =="), "{done_board}");

    // 3. Host consent enforcement: revoking trust on both `faculty` and
    //    `faculty-selection` refuses write tools immediately (while a trusted
    //    `faculty-selection` pin alone is allowed to run a digest-pinned
    //    revision from an untrusted/shared `faculty` collection).
    http.call_config_mut(
        "config_set_trusted_faculty_collection",
        json!({"root": faculty_root, "trusted": false}),
    );
    http.call_config_mut(
        "config_set_trusted_faculty_collection",
        json!({"root": selection_root, "trusted": false}),
    );
    let consent_refused = http.call(
        "goals_move",
        json!({"workspace": ws_rw, "id": goal_hex, "status": "todo"}),
    );
    assert_eq!(
        consent_refused["result"]["isError"],
        Value::Bool(true),
        "{consent_refused}"
    );
    assert!(
        consent_refused
            .to_string()
            .contains("host has not consented"),
        "{consent_refused}"
    );
    http.call_config_mut(
        "config_set_trusted_faculty_collection",
        json!({"root": faculty_root, "trusted": true}),
    );
    http.call_config_mut(
        "config_set_trusted_faculty_collection",
        json!({"root": selection_root, "trusted": true}),
    );

    // 4. Collection WRITE admission enforcement on `ws_ro` (same trusted faculty
    //    & `allowed_write_roles: ["compass"]`, but node signer lacks WRITE capability,
    //    and `ro_goals` has NO attached LWW register — verifying the unattached
    //    LWW fallback resolves the latest `doing` status accurately):
    //    read succeeds, Rust guest write refuses, built-in hosted write refuses too.
    let ro_board = call_text(&http.call("goals_list", json!({"workspace": ws_ro})));
    assert!(ro_board.contains("== DOING (1) =="), "{ro_board}");
    assert!(ro_board.contains("Peer-owned read-only goal"), "{ro_board}");
    let ro_goal_hex = ro_board
        .split('[')
        .nth(1)
        .and_then(|s| s.split(']').next())
        .expect("ro goal id in board")
        .to_owned();
    let ro_guest_refused = http.call(
        "goals_move",
        json!({"workspace": ws_ro, "id": ro_goal_hex, "status": "done"}),
    );
    assert_eq!(
        ro_guest_refused["result"]["isError"],
        Value::Bool(true),
        "{ro_guest_refused}"
    );
    assert!(
        ro_guest_refused
            .to_string()
            .contains("not admitted to WRITE workspace collection"),
        "{ro_guest_refused}"
    );
    assert_eq!(
        call_text(&http.call("goals_list", json!({"workspace": ws_ro}))),
        ro_board
    );

    // Withdraw Rust `goals_move` so built-in hosted `goals_move` runs on `ws_ro`:
    // confirms identical WRITE admission refusal.
    call_text(&http.call(
        "faculty_select",
        json!({"workspace": ws_rw, "tool": "goals_move", "active": false}),
    ));
    let ro_hosted_refused = http.call(
        "goals_move",
        json!({"workspace": ws_ro, "id": ro_goal_hex, "status": "done"}),
    );
    assert_eq!(
        ro_hosted_refused["result"]["isError"],
        Value::Bool(true),
        "{ro_hosted_refused}"
    );
    assert!(
        ro_hosted_refused
            .to_string()
            .contains("is not admitted to write the Goals collection"),
        "{ro_hosted_refused}"
    );

    runtime.finish().unwrap();
}
