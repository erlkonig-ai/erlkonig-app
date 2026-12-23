//! Pure-pile Diagnostics read tools (`diagnostics_loops`,
//! `diagnostics_timeline`, `diagnostics_turn`, `diagnostics_chunk`) as a
//! native Rust guest (`guests/diagnostics`), verified byte-for-byte against
//! hosted `faculties::diagnostics::mcp::Diagnostics`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::clock;
use faculties::diagnostics::mcp as hosted_mcp;
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::schemas::cognition::DEFAULT_SCOPE_ID as COGNITION;
use faculties::schemas::headspace::DEFAULT_SCOPE_ID as PROFILES;
use faculties::schemas::memory::{ctx, DEFAULT_SCOPE_ID as MEMORY, KIND_CHUNK_ID};
use faculties::schemas::message::DEFAULT_SCOPE_ID as MESSAGE;
use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS;
use faculties::schemas::triage::{
    cog, exec, model_chat, reason, KIND_EXEC_IN_PROGRESS_ID, KIND_EXEC_REQUEST_ID,
    KIND_EXEC_RESULT_ID, KIND_MODEL_REQUEST_ID, KIND_MODEL_RESULT_ID, KIND_REASON_EVENT_ID,
};
use faculties::secrets::DEFAULT_SCOPE_ID as SECRETS;
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::{entity, id_hex};
use triblespace::prelude::blobencodings::{RawBytes, SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval, U256BE};
use triblespace::prelude::{genid, ExclusiveId, Fragment, Id, Inline, IntoInline, TryToInline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_LOOPS: &str = "erlkonig_diagnostics_loops";
const SYM_TIMELINE: &str = "erlkonig_diagnostics_timeline";
const SYM_TURN: &str = "erlkonig_diagnostics_turn";
const SYM_CHUNK: &str = "erlkonig_diagnostics_chunk";

const ALL_SYMBOLS: [&str; 4] = [SYM_LOOPS, SYM_TIMELINE, SYM_TURN, SYM_CHUNK];

static DIAGNOSTICS_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-diagnostics-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-diagnostics-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_diagnostics_guest.dylib"
    } else {
        "liberlkonig_diagnostics_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct DiagnosticsFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    cognition_source: Collection<SimpleArchive>,
    memory_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Diagnostics,
    guest_host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

impl DiagnosticsFixture {
    /// Builds a fixture with all 6 collections so hosted `DiagnosticsSnapshot::load`
    /// can run, while giving the guest host ONLY `COGNITION` + `MEMORY` (read-only;
    /// zero `PROFILES`, `RELATIONS`, `MESSAGE`, or `SECRETS`).
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let (cognition_source, memory_source, routes) = storage
            .with_store(|store, signer, _| {
                let policy = private_policy(signer.verifying_key());
                let cog: Collection<SimpleArchive> = store
                    .collection("diag-cognition", policy.clone())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let prof: Collection<SimpleArchive> = store
                    .collection("diag-profiles", policy.clone())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let mem: Collection<SimpleArchive> = store
                    .collection("diag-memory", policy.clone())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let rel: Collection<SimpleArchive> = store
                    .collection("diag-relations", policy.clone())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let msg: Collection<SimpleArchive> = store
                    .collection("diag-message", policy.clone())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let sec: Collection<SimpleArchive> = store
                    .collection("diag-secrets", policy)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok((
                    cog,
                    mem,
                    BTreeMap::from([
                        (COGNITION, cog.into()),
                        (PROFILES, prof.into()),
                        (MEMORY, mem.into()),
                        (RELATIONS, rel.into()),
                        (MESSAGE, msg.into()),
                        (SECRETS, sec.into()),
                    ]),
                ))
            })
            .unwrap();

        let hosted_scoped = storage.clone().with_collections(routes);
        let guest_scoped = storage.with_collections(BTreeMap::from([
            (COGNITION, cognition_source.into()),
            (MEMORY, memory_source.into()),
        ]));
        let hosted = hosted_mcp::Diagnostics::with_storage(hosted_scoped.clone());
        let inputs = CapabilityResource::new([0xF3; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &DIAGNOSTICS_IMAGE),
            &DIAGNOSTICS_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: hosted_scoped,
            cognition_source,
            memory_source,
            hosted,
            guest_host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([COGNITION, MEMORY]),
                allowed_write_roles: BTreeSet::new(),
                scoped_storage: guest_scoped,
            },
            guest,
        }
    }

    fn commit_cognition(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.cognition_source, fragment)?;
                writer.ensure_downstream(self.cognition_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn commit_memory(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.memory_source, fragment)?;
                writer.ensure_downstream(self.memory_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_cognition(&self, fragment: Fragment) -> String {
        self.storage
            .with_store(|store, signer, _| {
                let handle = store
                    .commit(self.cognition_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(hex::encode(handle.data().raw))
            })
            .unwrap()
    }

    fn raw_commit_memory(&self, fragment: Fragment) -> String {
        self.storage
            .with_store(|store, signer, _| {
                let handle = store
                    .commit(self.memory_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(hex::encode(handle.data().raw))
            })
            .unwrap()
    }

    fn call_hosted(&self, tool: &str, args: &Value) -> Result<Rendered> {
        let mut rendered = Rendered {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut emit = |part| {
            match part {
                Part::Text { text } => rendered.text.push_str(&text),
                Part::Note { text } => rendered.notes.push(text),
                other => panic!("unexpected hosted Diagnostics output part: {other:?}"),
            }
            Ok(())
        };
        self.hosted.call(
            tool,
            Bytes::from_source(serde_json::to_vec(args)?),
            &mut Out::new(&mut emit),
        )?;
        Ok(rendered)
    }

    fn call_guest_scoped(
        &self,
        symbol: &str,
        allowed_roles: BTreeSet<Id>,
        args: &Value,
    ) -> Result<Rendered> {
        let host = ScopedWorkspaceHost {
            workspace_id: self.guest_host.workspace_id,
            allowed_roles,
            allowed_write_roles: BTreeSet::new(),
            scoped_storage: self.guest_host.scoped_storage.clone(),
        };
        let mut rendered = Rendered {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut emit = |part| {
            match part {
                Part::Text { text } => rendered.text.push_str(&text),
                Part::Note { text } => rendered.notes.push(text),
                other => panic!("unexpected guest Diagnostics output part: {other:?}"),
            }
            Ok(())
        };
        host_abi::invoke_host_bytes(
            &self.guest,
            symbol,
            &host,
            args.as_object().unwrap(),
            &mut Out::new(&mut emit),
        )?;
        Ok(rendered)
    }

    fn call_guest(&self, symbol: &str, args: &Value) -> Result<Rendered> {
        self.call_guest_scoped(symbol, self.guest_host.allowed_roles.clone(), args)
    }

    fn assert_parity(&self, symbol: &str, hosted_tool: &str, args: &Value) -> Rendered {
        let hosted = self
            .call_hosted(hosted_tool, args)
            .unwrap_or_else(|e| panic!("hosted {hosted_tool} failed on {args}: {e:#}"));
        let guest = self
            .call_guest(symbol, args)
            .unwrap_or_else(|e| panic!("guest {symbol} failed on {args}: {e:#}"));
        assert_eq!(
            guest, hosted,
            "parity mismatch for {hosted_tool}({args}):\n--- guest ---\n{}\n--- hosted ---\n{}",
            guest.text, hosted.text
        );
        guest
    }
}

fn tai_point(ns: i128) -> Inline<NsTAIInterval> {
    (ns, ns).try_to_inline().unwrap()
}

fn add_exec(
    frag: &mut Fragment,
    cmd: &str,
    req_ns: i128,
    fin_ns: i128,
    exit_code: Option<u64>,
    stderr: Option<&str>,
    err: Option<&str>,
    attempt: Option<u64>,
) -> Id {
    let req_frag = entity! {
        metadata::tag: &KIND_EXEC_REQUEST_ID,
        exec::command_text: cmd,
        metadata::created_at: tai_point(req_ns),
    };
    let req_id = req_frag.root().unwrap();
    *frag += req_frag;
    let attempt_u256: Option<Inline<U256BE>> = attempt.map(IntoInline::to_inline);
    let exit_u256: Option<Inline<U256BE>> = exit_code.map(IntoInline::to_inline);
    *frag += entity! {
        metadata::tag: &KIND_EXEC_RESULT_ID,
        exec::about_request: &req_id,
        metadata::finished_at: tai_point(fin_ns),
        exec::attempt?: attempt_u256.as_ref(),
        exec::exit_code?: exit_u256.as_ref(),
        exec::stderr_text?: stderr,
        exec::error?: err,
    };
    req_id
}

#[test]
fn diagnostics_guest_loops_and_timeline_match_hosted_byte_for_byte() {
    let fx = DiagnosticsFixture::new();

    // Empty Cognition parity for both tools (guest has COGNITION-only, zero Secrets!).
    let empty_loops = fx.assert_parity(SYM_LOOPS, "diagnostics_loops", &json!({}));
    assert!(empty_loops.text.contains("- recent attempts: 0"));
    assert!(empty_loops
        .text
        .contains("- contiguous head loop: none (threshold 3)"));
    let empty_tl = fx.assert_parity(SYM_TIMELINE, "diagnostics_timeline", &json!({}));
    assert!(empty_tl.text.contains("- rows: 0"));

    // Anchor timestamps well away from minute/hour boundaries (hours ago) so
    // `format_age` is rock-solid deterministic across guest and hosted calls.
    let now_ns = clock::tai_nanoseconds_now().unwrap();
    let hour = 3_600_i128 * 1_000_000_000;
    let mut frag = Fragment::empty();

    // 1. An older successful command (5h ago) -> fingerprint `<ok>`.
    add_exec(
        &mut frag,
        "cargo test",
        now_ns - 5 * hour - 600_000_000_000,
        now_ns - 5 * hour - 500_000_000_000,
        Some(0),
        None,
        None,
        None,
    );

    // 2. Three contiguous failing attempts (4h, 3h, 2h ago) -> triggers contiguous head loop!
    for (idx, hours_ago) in [4_i128, 3, 2].into_iter().enumerate() {
        let base = now_ns - hours_ago * hour - 300_000_000_000;
        add_exec(
            &mut frag,
            "git push origin main\n--dry-run",
            base - 5_000_000_000,
            base,
            Some(1),
            Some("\n  fatal: non-fast-forward\nsecond line"),
            None,
            Some((idx as u64) + 1),
        );
    }

    // 3. Competing-attempt fork (two results in the same `(req, attempt=Some(1))` slot):
    //    MUST appear in `diagnostics_timeline` (`exec-result`), MUST be excluded from `diagnostics_loops`!
    let fork_req = add_exec(
        &mut frag,
        "forked-cmd",
        now_ns - 6 * hour - 400_000_000_000,
        now_ns - 6 * hour - 350_000_000_000,
        Some(2),
        None,
        Some("timeout A"),
        Some(1),
    );
    let att1: Inline<U256BE> = 1u64.to_inline();
    let exit2: Inline<U256BE> = 2u64.to_inline();
    frag += entity! {
        metadata::tag: &KIND_EXEC_RESULT_ID,
        exec::about_request: &fork_req,
        metadata::finished_at: tai_point(now_ns - 6 * hour - 340_000_000_000),
        exec::attempt: &att1,
        exec::exit_code: &exit2,
        exec::error: "timeout B",
    };

    // 4. Mixed numbered + unnumbered attempt for one request -> excluded from `diagnostics_loops`!
    let mixed_req = add_exec(
        &mut frag,
        "mixed-cmd",
        now_ns - 7 * hour - 400_000_000_000,
        now_ns - 7 * hour - 350_000_000_000,
        Some(1),
        Some("err-1"),
        None,
        None,
    );
    frag += entity! {
        metadata::tag: &KIND_EXEC_IN_PROGRESS_ID,
        exec::about_request: &mixed_req,
        metadata::started_at: tai_point(now_ns - 7 * hour - 360_000_000_000),
        exec::attempt: &att1,
    };

    // 5. Exec result whose request is missing -> timeline renders `<missing request>`, loops skips it!
    let orphan_req = genid().id;
    frag += entity! {
        metadata::tag: &KIND_EXEC_RESULT_ID,
        exec::about_request: &orphan_req,
        metadata::finished_at: tai_point(now_ns - 8 * hour - 300_000_000_000),
        exec::exit_code: &exit2,
    };

    // 6. Model request + model error result + successful model result (ignored in timeline) + reason event!
    let model_req_frag = entity! {
        metadata::tag: &KIND_MODEL_REQUEST_ID,
        metadata::created_at: tai_point(now_ns - 9 * hour - 300_000_000_000),
    };
    let model_req_id = model_req_frag.root().unwrap();
    frag += model_req_frag;
    frag += entity! {
        metadata::tag: &KIND_MODEL_RESULT_ID,
        model_chat::about_request: &model_req_id,
        metadata::finished_at: tai_point(now_ns - 9 * hour - 250_000_000_000),
        model_chat::error: "rate limit 429",
    };
    frag += entity! {
        metadata::tag: &KIND_MODEL_RESULT_ID,
        model_chat::about_request: &model_req_id,
        metadata::finished_at: tai_point(now_ns - 9 * hour - 200_000_000_000),
        model_chat::output_text: "normal reply omitted from timeline",
    };

    let turn_id = genid().id;
    frag += entity! {
        metadata::tag: &KIND_REASON_EVENT_ID,
        metadata::created_at: tai_point(now_ns - 10 * hour - 300_000_000_000),
        reason::text: "Checking retry budget",
        reason::about_turn: &turn_id,
        reason::command_text: "cargo check",
    };

    // 7. Missing blob on an exec request's command_text -> non-fatal skip via OP_TRY_GET_BLOB!
    let missing_handle: Inline<Handle<UTF8String>> =
        faculties::voice::text_handle("never-stored-exec-cmd");
    frag += entity! {
        metadata::tag: &KIND_EXEC_REQUEST_ID,
        exec::command_text: &missing_handle,
        metadata::created_at: tai_point(now_ns - 11 * hour - 300_000_000_000),
    };

    fx.commit_cognition(frag);

    // Byte-for-byte parity on loops (default, threshold=4, recent=0) and timeline (default, recent=4, recent=0)!
    let loops_default = fx.assert_parity(SYM_LOOPS, "diagnostics_loops", &json!({}));
    assert!(loops_default.text.contains("- recent attempts: 4"));
    assert!(loops_default
        .text
        .contains("- contiguous head loop: 3x, exit=1, command=git push origin main --dry-run"));
    assert!(!loops_default.text.contains("forked-cmd"));
    assert!(!loops_default.text.contains("mixed-cmd"));

    let loops_high = fx.assert_parity(
        SYM_LOOPS,
        "diagnostics_loops",
        &json!({"recent": 10, "min_repeat": 4}),
    );
    assert!(loops_high
        .text
        .contains("- contiguous head loop: none (threshold 4)"));
    fx.assert_parity(SYM_LOOPS, "diagnostics_loops", &json!({"recent": 0}));

    let tl_default = fx.assert_parity(SYM_TIMELINE, "diagnostics_timeline", &json!({}));
    assert!(tl_default.text.contains("forked-cmd"));
    assert!(tl_default.text.contains("<missing request>"));
    assert!(tl_default.text.contains("model-error"));
    assert!(tl_default.text.contains("rate limit 429"));
    assert!(tl_default
        .text
        .contains("Checking retry budget | cargo check"));
    assert!(!tl_default.text.contains("normal reply omitted"));

    fx.assert_parity(SYM_TIMELINE, "diagnostics_timeline", &json!({"recent": 4}));
    fx.assert_parity(SYM_TIMELINE, "diagnostics_timeline", &json!({"recent": 0}));
}

#[test]
fn diagnostics_guest_partial_cover_corrupt_utf8_and_arg_refusals() {
    let fx = DiagnosticsFixture::new();

    // Invalid arguments & missing role.
    assert!(fx.call_guest(SYM_LOOPS, &json!({"recent": -1})).is_err());
    assert!(fx
        .call_guest(SYM_LOOPS, &json!({"min_repeat": -1}))
        .is_err());
    assert!(fx.call_guest(SYM_LOOPS, &json!({"extra": 1})).is_err());
    assert!(fx.call_guest(SYM_TIMELINE, &json!({"recent": -1})).is_err());
    assert!(fx.call_guest(SYM_TIMELINE, &json!({"extra": 1})).is_err());
    assert!(fx
        .call_guest_scoped(SYM_LOOPS, BTreeSet::new(), &json!({}))
        .is_err());
    assert!(fx
        .call_guest_scoped(SYM_TIMELINE, BTreeSet::new(), &json!({}))
        .is_err());

    // Partial cover: raw-commit an unmaintained foundation -> tolerant notes surfaced!
    let mut extra = Fragment::empty();
    let extra_name = extra.put("unmaintained-cognition".to_owned());
    extra += entity! { metadata::name: extra_name };
    let unread_hash = fx.raw_commit_cognition(extra);
    let prefix = &unread_hash[..12];

    let loops_out = fx.call_guest(SYM_LOOPS, &json!({})).unwrap();
    assert!(
        loops_out.notes.iter().any(|n| n.contains(prefix)),
        "expected unread note containing {prefix}, got {:?}",
        loops_out.notes
    );
    let tl_out = fx.call_guest(SYM_TIMELINE, &json!({})).unwrap();
    assert!(
        tl_out.notes.iter().any(|n| n.contains(prefix)),
        "expected unread note containing {prefix}, got {:?}",
        tl_out.notes
    );

    // Resident invalid-UTF8 text blob MUST fail loudly (matching hosted `read_text`)!
    let mut corrupt = Fragment::empty();
    let bad_raw: Inline<Handle<RawBytes>> = corrupt.put(vec![0xffu8, 0xfe, 0xfd]);
    let bad_utf8: Inline<Handle<UTF8String>> = Inline::new(bad_raw.raw);
    let now_ns = clock::tai_nanoseconds_now().unwrap();
    corrupt += entity! {
        metadata::tag: &KIND_EXEC_REQUEST_ID,
        exec::command_text: &bad_utf8,
        metadata::created_at: tai_point(now_ns - 7_200_000_000_000),
    };
    fx.commit_cognition(corrupt);
    assert!(
        fx.call_guest(SYM_LOOPS, &json!({})).is_err(),
        "corrupt resident UTF-8 must fail loudly in diagnostics_loops"
    );
    assert!(
        fx.call_hosted("diagnostics_loops", &json!({})).is_err(),
        "hosted diagnostics_loops also fails loudly on corrupt resident UTF-8"
    );
}

#[test]
fn diagnostics_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = DiagnosticsFixture::new();
    let now_ns = clock::tai_nanoseconds_now().unwrap();
    let mut frag = Fragment::empty();
    add_exec(
        &mut frag,
        "kit-check",
        now_ns - 7_200_000_000_000,
        now_ns - 7_199_000_000_000,
        Some(0),
        None,
        None,
        None,
    );
    fx.commit_cognition(frag);

    let rust_tc = RustToolchain::discover().unwrap();
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("diagnostics-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let diag_src_dir = guests_dir.join("diagnostics/src");
    let schemas_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let lib_src = std::fs::read_to_string(diag_src_dir.join("lib.rs")).unwrap();
    let cog_schema_src = std::fs::read_to_string(schemas_dir.join("cognition.rs")).unwrap();
    let triage_schema_src = std::fs::read_to_string(schemas_dir.join("triage.rs")).unwrap();
    let mem_schema_src = std::fs::read_to_string(schemas_dir.join("memory.rs")).unwrap();

    let (h_lib, h_cog, h_triage, h_mem) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_cog: Inline<Handle<UTF8String>> = store
                .put(cog_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_triage: Inline<Handle<UTF8String>> = store
                .put(triage_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_mem: Inline<Handle<UTF8String>> = store
                .put(mem_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_cog, h_triage, h_mem))
        })
        .unwrap();

    let spec = RustBuildSpec {
        crate_root: "erlkonig_app/guests/diagnostics/src/lib.rs",
        files: vec![
            RustSourceFile {
                path: "erlkonig_app/guests/diagnostics/src/lib.rs",
                blob_handle: h_lib,
            },
            RustSourceFile {
                path: "faculties/src/schemas/cognition.rs",
                blob_handle: h_cog,
            },
            RustSourceFile {
                path: "faculties/src/schemas/triage.rs",
                blob_handle: h_triage,
            },
            RustSourceFile {
                path: "faculties/src/schemas/memory.rs",
                blob_handle: h_mem,
            },
        ],
        exports: ALL_SYMBOLS
            .iter()
            .map(|sym| FacultyExportSpec::host_bytes(*sym))
            .collect(),
        kit: Some(&kit),
    };
    let inputs =
        rust_build_input_resource(&rust_tc.version, &rust_tc.target_triple, &spec).unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let compiled = compile_verified_sources(
        &rust_tc,
        inputs,
        &spec,
        &[
            ("erlkonig_app/guests/diagnostics/src/lib.rs", lib_src),
            ("faculties/src/schemas/cognition.rs", cog_schema_src),
            ("faculties/src/schemas/triage.rs", triage_schema_src),
            ("faculties/src/schemas/memory.rs", mem_schema_src),
        ],
        scratch.path(),
    )
    .expect("compile diagnostics guest verbatim via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    let chunk_id = id_hex!("C0FFEE00112233445566778899AABBCC");
    let mut mem_frag = Fragment::empty();
    let sum_h = mem_frag.put("kit-chunk-text".to_owned());
    mem_frag += entity! { ExclusiveId::force_ref(&chunk_id) @
        metadata::tag: &KIND_CHUNK_ID,
        ctx::summary: sum_h,
        ctx::start_at: tai_point(now_ns - 7_200_000_000_000),
        ctx::end_at: tai_point(now_ns - 7_190_000_000_000),
    };
    fx.commit_memory(mem_frag);

    let loops_out = fx.call_guest(SYM_LOOPS, &json!({})).unwrap();
    assert!(loops_out.text.contains("kit-check"));
    let tl_out = fx.call_guest(SYM_TIMELINE, &json!({})).unwrap();
    assert!(tl_out.text.contains("kit-check"));
    let turn_out = fx.assert_parity(SYM_TURN, "diagnostics_turn", &json!({"turn": 1}));
    assert!(turn_out.text.contains("kit-check"));
    let chunk_out = fx.assert_parity(SYM_CHUNK, "diagnostics_chunk", &json!({"id": "c0ffee"}));
    assert!(chunk_out.text.contains("kit-chunk-text"));
}

#[test]
fn diagnostics_turn_parity_results_models_contexts_utf8_and_json_errors() {
    let fx = DiagnosticsFixture::new();
    let now_ns = clock::tai_nanoseconds_now().unwrap();
    let base = now_ns - 7_200_000_000_000;

    let mut frag = Fragment::empty();

    // Turn #1 (newest): in-progress exec request with NO exec results yet.
    let pending_cmd = frag.put("pending-long-command\nsecond-line".to_owned());
    let pending_req = entity! {
        metadata::tag: &KIND_EXEC_REQUEST_ID,
        exec::command_text: pending_cmd,
        metadata::created_at: tai_point(base + 300_000_000_000),
    };
    frag += pending_req;

    // Turn #2 (older): rich exec request with two results (ms + minute latency),
    // stdout/stderr/error, thought -> two model requests/results (tokens,
    // reasoning, output, error), and valid context JSON with UTF-8 multibyte
    // (`ü` = 2 bytes), escapes, surrogate pair, and unknown extra field.
    let rich_cmd = frag.put("cargo test --lib\nwith-extra-line".to_owned());
    let rich_req = entity! {
        metadata::tag: &KIND_EXEC_REQUEST_ID,
        exec::command_text: rich_cmd,
        metadata::created_at: tai_point(base),
    };
    let rich_req_id = rich_req.root().unwrap();
    frag += rich_req;

    let thought_json = r#"[
        {"role": "system", "content": "Grüß Gott\nLine 2", "ignored_extra": {"nested": [1, true, null]}},
        {"role": "user", "content": "Check \"quotes\" and \\u00fc and \uD83D\uDE00"},
        {"role": "assistant", "content": "All green over 60 chars: 012345678901234567890123456789012345678901234567890123456789XYZ"}
    ]"#;
    let ctx_h = frag.put(thought_json.to_owned());
    let thought = entity! {
        cog::context: ctx_h,
    };
    let thought_id = thought.root().unwrap();
    frag += thought;

    let res1_out = frag.put("stdout line 1\nstdout line 2".to_owned());
    let res1_err = frag.put("stderr warning".to_owned());
    let res1 = entity! {
        metadata::tag: &KIND_EXEC_RESULT_ID,
        exec::about_request: &rich_req_id,
        exec::exit_code: 0u64.to_inline(),
        exec::stdout_text: res1_out,
        exec::stderr_text: res1_err,
        exec::about_thought: &thought_id,
        metadata::finished_at: tai_point(base + 450_000_000), // 450ms
    };
    frag += res1;

    let res2_err = frag.put("timed out after 90s".to_owned());
    let res2 = entity! {
        metadata::tag: &KIND_EXEC_RESULT_ID,
        exec::about_request: &rich_req_id,
        exec::error: res2_err,
        metadata::finished_at: tai_point(base + 90_000_000_000), // 1.5m
    };
    frag += res2;

    let mreq = entity! {
        metadata::tag: &KIND_MODEL_REQUEST_ID,
        model_chat::about_thought: &thought_id,
        metadata::created_at: tai_point(base + 500_000_000),
    };
    let mreq_id = mreq.root().unwrap();
    frag += mreq;

    let m_reason = frag.put("Überlegung line 1\nline 2".to_owned());
    let m_out = frag.put("Antwort für JP: 01234567890123456789012345678901234567890123456789012345678901234567890123456789".to_owned());
    let m_err = frag.put("transient retry notice".to_owned());
    let mres = entity! {
        metadata::tag: &KIND_MODEL_RESULT_ID,
        model_chat::about_request: &mreq_id,
        model_chat::reasoning_text: m_reason,
        model_chat::output_text: m_out,
        model_chat::error: m_err,
        model_chat::input_tokens: 1200u64.to_inline(),
        model_chat::output_tokens: 340u64.to_inline(),
        model_chat::cache_read_input_tokens: 900u64.to_inline(),
        metadata::finished_at: tai_point(base + 2_350_000_000),
    };
    frag += mres;

    fx.commit_cognition(frag);

    // Default (turn=1, pending) + turn=2 truncated + turn=2 full.
    let t1 = fx.assert_parity(SYM_TURN, "diagnostics_turn", &json!({}));
    assert!(t1.text.contains("Exec results: none (turn may still be in progress)"));

    let t2_short = fx.assert_parity(SYM_TURN, "diagnostics_turn", &json!({"turn": 2}));
    assert!(t2_short.text.contains("450ms"));
    assert!(t2_short.text.contains("1.5m"));
    assert!(t2_short.text.contains("tokens: in=1200 out=340 cache_create=- cache_read=900"));
    assert!(t2_short.text.contains("Context candidates (1)"));
    // Multibyte UTF-8 byte length: "Grüß Gott\nLine 2" = 18 bytes (`ü` = 2, `ß` = 2).
    assert!(t2_short.text.contains("(   18 chars)"));

    let t2_full = fx.assert_parity(SYM_TURN, "diagnostics_turn", &json!({"turn": 2, "full": true}));
    assert!(t2_full.text.contains("    stdout line 1\n    stdout line 2"));
    assert!(t2_full.text.contains("      Überlegung line 1\n      line 2"));
    assert!(t2_full.text.contains("  #0 [system] (18 chars)"));

    // Strict COGNITION-only isolation: works with ONLY COGNITION, fails with ONLY MEMORY.
    assert!(fx
        .call_guest_scoped(SYM_TURN, BTreeSet::from([COGNITION]), &json!({"turn": 2}))
        .is_ok());
    assert!(fx
        .call_guest_scoped(SYM_TURN, BTreeSet::from([MEMORY]), &json!({"turn": 2}))
        .is_err());

    // Arg validation & out-of-range refusals.
    assert!(fx.call_guest(SYM_TURN, &json!({"turn": 0})).is_err());
    assert!(fx.call_guest(SYM_TURN, &json!({"turn": -1})).is_err());
    assert!(fx.call_guest(SYM_TURN, &json!({"turn": 99})).is_err());
    assert!(fx.call_guest(SYM_TURN, &json!({"bogus": 1})).is_err());

    // Duplicate `content` field in context JSON MUST fail just like serde_json (Pisib 7a9c5b9c).
    let mut dup_frag = Fragment::empty();
    let dup_cmd = dup_frag.put("dup-json-turn".to_owned());
    let dup_req = entity! {
        metadata::tag: &KIND_EXEC_REQUEST_ID,
        exec::command_text: dup_cmd,
        metadata::created_at: tai_point(base + 600_000_000_000),
    };
    let dup_req_id = dup_req.root().unwrap();
    dup_frag += dup_req;
    let dup_ctx_h = dup_frag.put(r#"[{"role":"user","content":"first","content":"second"}]"#.to_owned());
    let dup_thought = entity! { cog::context: dup_ctx_h };
    let dup_thought_id = dup_thought.root().unwrap();
    dup_frag += dup_thought;
    dup_frag += entity! {
        metadata::tag: &KIND_EXEC_RESULT_ID,
        exec::about_request: &dup_req_id,
        exec::about_thought: &dup_thought_id,
        metadata::finished_at: tai_point(base + 601_000_000_000),
    };
    fx.commit_cognition(dup_frag);
    assert!(
        fx.call_hosted("diagnostics_turn", &json!({"turn": 1})).is_err(),
        "hosted serde_json rejects duplicate `content` field"
    );
    assert!(
        fx.call_guest(SYM_TURN, &json!({"turn": 1})).is_err(),
        "guest JSON parser must also reject duplicate `content` field"
    );

    // Non-lowercase role ("User") MUST fail just like serde_json.
    let mut bad_role = Fragment::empty();
    let br_cmd = bad_role.put("bad-role-turn".to_owned());
    let br_req = entity! {
        metadata::tag: &KIND_EXEC_REQUEST_ID,
        exec::command_text: br_cmd,
        metadata::created_at: tai_point(base + 700_000_000_000),
    };
    let br_req_id = br_req.root().unwrap();
    bad_role += br_req;
    let br_ctx_h = bad_role.put(r#"[{"role":"User","content":"hi"}]"#.to_owned());
    let br_thought = entity! { cog::context: br_ctx_h };
    let br_thought_id = br_thought.root().unwrap();
    bad_role += br_thought;
    bad_role += entity! {
        metadata::tag: &KIND_EXEC_RESULT_ID,
        exec::about_request: &br_req_id,
        exec::about_thought: &br_thought_id,
        metadata::finished_at: tai_point(base + 701_000_000_000),
    };
    fx.commit_cognition(bad_role);
    assert!(fx.call_hosted("diagnostics_turn", &json!({"turn": 1})).is_err());
    assert!(fx.call_guest(SYM_TURN, &json!({"turn": 1})).is_err());
}

#[test]
fn diagnostics_chunk_parity_ids_aliases_images_refs_blanks_and_partial_cover() {
    let fx = DiagnosticsFixture::new();
    let now_ns = clock::tai_nanoseconds_now().unwrap();
    let base = now_ns - 86_400_000_000_000;

    // Seed 60 irrelevant chunks outside our test prefixes so OP_DOMAIN_IN_RANGE
    // exercises selective range lookups.
    let mut bulk = Fragment::empty();
    for i in 1u16..=60 {
        let mut raw = [0x55u8; 16];
        raw[14..16].copy_from_slice(&i.to_be_bytes());
        let id = Id::new(raw).unwrap();
        let sum = bulk.put(format!("unrelated chunk {i}"));
        bulk += entity! { ExclusiveId::force_ref(&id) @
            metadata::tag: &KIND_CHUNK_ID,
            ctx::summary: sum,
            ctx::start_at: tai_point(base + i128::from(i) * 1_000_000_000),
            ctx::end_at: tai_point(base + i128::from(i) * 2_000_000_000),
        };
    }
    fx.commit_memory(bulk);

    // Core test chunks:
    // 1. `id_a` (`A5F0...`): text + image (text wins!), refs sorted by start_at,
    //    aliases, about_exec_result, about_archive_message, lens, multiple observations.
    // 2. `id_b` (`0000...`): image-only chunk (`<image: 5 bytes>`), zero lower-bound prefix,
    //    AND carries `id_a` as a `metadata::anchor` alias (full 32-hex ID matches BOTH id_a and id_b!).
    // 3. `id_c` (`B7E1...`): missing start/end (`span: ?`), shares alias prefix `D9C` with `id_a`.
    // 4. `non_chunk`: carries alias `D9C...` WITHOUT `KIND_CHUNK_ID` — MUST be excluded!
    let id_a = id_hex!("A5F00000000000000000000000000001");
    let id_b = id_hex!("0000123456789ABCDEF0123456789ABC");
    let id_c = id_hex!("B7E10000000000000000000000000003");
    let alias_shared_1 = id_hex!("D9C00000000000000000000000000011");
    let alias_shared_2 = id_hex!("D9CFFFFFFFFFFFFFFFFFFFFFFFFFFFFF");
    let non_chunk_id = id_hex!("D9C123456789ABCDEF0123456789ABCD");
    let exec_ref = id_hex!("11112222333344445555666677778888");
    let msg_ref = id_hex!("9999AAAABBBBCCCCDDDDEEEEFFFF0000");

    let mut frag = Fragment::empty();
    let sum_a = frag.put("First line of A\nSecond line of A".to_owned());
    let img_a: Inline<Handle<RawBytes>> = frag.put(vec![1u8, 2, 3, 4, 5, 6, 7]);
    let lens_a = frag.put("work-lens".to_owned());
    frag += entity! { ExclusiveId::force_ref(&id_a) @
        metadata::tag: &KIND_CHUNK_ID,
        ctx::summary: sum_a,
        ctx::image: img_a,
        ctx::start_at: tai_point(base + 10_000_000_000),
        ctx::end_at: tai_point(base + 22_500_000_000), // 12.50s
        ctx::reference*: [&id_c, &id_b],
        metadata::anchor: &alias_shared_1,
        ctx::about_exec_result: &exec_ref,
        ctx::about_archive_message: &msg_ref,
        ctx::lens: lens_a,
        metadata::created_at*: [tai_point(base + 100_000_000_000), tai_point(base + 200_000_000_000)],
    };

    let img_b: Inline<Handle<RawBytes>> = frag.put(vec![0x89u8, b'P', b'N', b'G', 0x0D]);
    frag += entity! { ExclusiveId::force_ref(&id_b) @
        metadata::tag: &KIND_CHUNK_ID,
        ctx::image: img_b,
        ctx::start_at: tai_point(base + 5_000_000_000),
        ctx::end_at: tai_point(base + 5_250_000_000), // 250ms
        metadata::anchor: &id_a, // full 32-hex ID of id_a also aliases id_b!
    };

    let sum_c = frag.put("Timeless chunk C".to_owned());
    frag += entity! { ExclusiveId::force_ref(&id_c) @
        metadata::tag: &KIND_CHUNK_ID,
        ctx::summary: sum_c,
        metadata::anchor: &alias_shared_2,
    };

    // Non-chunk entity with matching ID and alias — must never appear in chunk matches.
    let nc_name = frag.put("not-a-chunk".to_owned());
    frag += entity! { ExclusiveId::force_ref(&non_chunk_id) @
        metadata::name: nc_name,
        metadata::anchor: &alias_shared_1,
    };

    fx.commit_memory(frag);

    // 1. Odd-nibble prefix ("a5f") -> matches id_a (summary wins over image!).
    let odd = fx.assert_parity(SYM_CHUNK, "diagnostics_chunk", &json!({"id": "a5f"}));
    assert!(odd.text.contains("Memory match set for 'a5f' (1 chunk(s))"));
    assert!(odd.text.contains("First line of A"));
    assert!(!odd.text.contains("<image:"));
    assert!(odd.text.contains("lens: work-lens"));
    // `id_b` has start_at, `id_c` has no start_at -> id_b sorts before id_c in references!
    let expected_refs = format!("  references: {id_b:x}, {id_c:x}");
    assert!(odd.text.contains(&expected_refs), "got:\n{}", odd.text);

    // 2. Zero lower-bound prefix ("0000") -> matches image-only id_b (`<image: 5 bytes>`).
    let zero = fx.assert_parity(SYM_CHUNK, "diagnostics_chunk", &json!({"id": "0000"}));
    assert!(zero.text.contains("<image: 5 bytes>"));

    // 3. Full 32-hex ID of `id_a` matches BOTH `id_a` (direct) AND `id_b` (via alias) simultaneously!
    let full_both = fx.assert_parity(
        SYM_CHUNK,
        "diagnostics_chunk",
        &json!({"id": format!("  {id_a:x}  ")}),
    );
    assert!(full_both.text.contains("(2 chunk(s))"));

    // 4. Shared alias prefix ("d9c") matches `id_a` and `id_c`, EXCLUDING `non_chunk_id`!
    let alias_pair = fx.assert_parity(SYM_CHUNK, "diagnostics_chunk", &json!({"id": "d9c"}));
    assert!(alias_pair.text.contains("(2 chunk(s))"));
    assert!(alias_pair.text.contains("span: ?"));
    assert!(!alias_pair.text.contains(&format!("{non_chunk_id:x}")));

    // 5. Blank / whitespace prefix matches ALL 63 tagged chunks with original id preserved.
    let blank = fx.assert_parity(SYM_CHUNK, "diagnostics_chunk", &json!({"id": "  "}));
    assert!(blank.text.contains("Memory match set for '  ' (63 chunk(s))"));

    // 6. Non-hex / >32 hex / unmatched prefix -> error preserving original input.
    for bad in ["xyz!", "0123456789ABCDEF0123456789ABCDEF0", "deadbeef"] {
        let h_err = fx.call_hosted("diagnostics_chunk", &json!({"id": bad})).unwrap_err();
        let g_err = fx.call_guest(SYM_CHUNK, &json!({"id": bad})).unwrap_err();
        assert!(h_err.to_string().contains(bad));
        assert!(g_err.to_string().contains(bad));
    }

    // 7. Strict MEMORY-only isolation: works with ONLY MEMORY, fails with ONLY COGNITION.
    assert!(fx
        .call_guest_scoped(SYM_CHUNK, BTreeSet::from([MEMORY]), &json!({"id": "a5f"}))
        .is_ok());
    assert!(fx
        .call_guest_scoped(SYM_CHUNK, BTreeSet::from([COGNITION]), &json!({"id": "a5f"}))
        .is_err());

    // 8. Partial-cover unread foundation note surfaced cleanly in Memory!
    let mut unread_frag = Fragment::empty();
    let unread_name = unread_frag.put("unmaintained-memory".to_owned());
    unread_frag += entity! { metadata::name: unread_name };
    let unread_hash = fx.raw_commit_memory(unread_frag);
    let prefix = &unread_hash[..12];
    let partial = fx.call_guest(SYM_CHUNK, &json!({"id": "a5f"})).unwrap();
    assert!(
        partial.notes.iter().any(|n| n.contains(prefix)),
        "expected unread memory note containing {prefix}, got {:?}",
        partial.notes
    );
}
