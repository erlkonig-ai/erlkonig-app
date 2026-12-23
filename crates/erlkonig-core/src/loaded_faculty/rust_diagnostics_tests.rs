//! Pure-pile `COGNITION`-only Diagnostics read tools (`diagnostics_loops`,
//! `diagnostics_timeline`) as a native Rust guest (`guests/diagnostics`),
//! verified byte-for-byte against hosted
//! `faculties::diagnostics::mcp::Diagnostics`.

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
use faculties::schemas::memory::DEFAULT_SCOPE_ID as MEMORY;
use faculties::schemas::message::DEFAULT_SCOPE_ID as MESSAGE;
use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS;
use faculties::schemas::triage::{
    exec, model_chat, reason, KIND_EXEC_IN_PROGRESS_ID, KIND_EXEC_REQUEST_ID, KIND_EXEC_RESULT_ID,
    KIND_MODEL_REQUEST_ID, KIND_MODEL_RESULT_ID, KIND_REASON_EVENT_ID,
};
use faculties::secrets::DEFAULT_SCOPE_ID as SECRETS;
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::{RawBytes, SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval, U256BE};
use triblespace::prelude::{genid, Fragment, Id, Inline, IntoInline, TryToInline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_LOOPS: &str = "erlkonig_diagnostics_loops";
const SYM_TIMELINE: &str = "erlkonig_diagnostics_timeline";

const ALL_SYMBOLS: [&str; 2] = [SYM_LOOPS, SYM_TIMELINE];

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
    hosted: hosted_mcp::Diagnostics,
    guest_host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

impl DiagnosticsFixture {
    /// Builds a fixture with all 6 collections so hosted `DiagnosticsSnapshot::load`
    /// can run, while giving the guest host ONLY `COGNITION` (read-only).
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let (cognition_source, routes) = storage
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
        let guest_scoped =
            storage.with_collections(BTreeMap::from([(COGNITION, cognition_source.into())]));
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
            hosted,
            guest_host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([COGNITION]),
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
    let lib_src = std::fs::read_to_string(diag_src_dir.join("lib.rs"))
        .unwrap()
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/cognition.rs"]"#,
            r#"#[path = "cognition_schema.rs"]"#,
        )
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/triage.rs"]"#,
            r#"#[path = "triage_schema.rs"]"#,
        );
    let cog_schema_src = std::fs::read_to_string(schemas_dir.join("cognition.rs")).unwrap();
    let triage_schema_src = std::fs::read_to_string(schemas_dir.join("triage.rs")).unwrap();

    let (h_lib, h_cog, h_triage) = fx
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
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_cog, h_triage))
        })
        .unwrap();

    let spec = RustBuildSpec {
        crate_root: "lib.rs",
        files: vec![
            RustSourceFile {
                path: "lib.rs",
                blob_handle: h_lib,
            },
            RustSourceFile {
                path: "cognition_schema.rs",
                blob_handle: h_cog,
            },
            RustSourceFile {
                path: "triage_schema.rs",
                blob_handle: h_triage,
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
            ("lib.rs", lib_src),
            ("cognition_schema.rs", cog_schema_src),
            ("triage_schema.rs", triage_schema_src),
        ],
        scratch.path(),
    )
    .expect("compile diagnostics guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    let loops_out = fx.call_guest(SYM_LOOPS, &json!({})).unwrap();
    assert!(loops_out.text.contains("kit-check"));
    let tl_out = fx.call_guest(SYM_TIMELINE, &json!({})).unwrap();
    assert!(tl_out.text.contains("kit-check"));
}
