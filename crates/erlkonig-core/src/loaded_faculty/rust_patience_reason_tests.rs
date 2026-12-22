//! Patience (`guests/patience`: `patience_extend`) and Reason (`guests/reason`:
//! `reason_record`) faculties as native Rust guests, verified against hosted
//! `faculties::patience::mcp::Patience`, `faculties::reason::mcp::Reason`, and
//! `faculties::cognition` fragment builders, including validation refusals,
//! partial-cover note surfacing, and compilation through the default `RustDepKit`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::cognition as hosted_cognition;
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::patience::mcp as hosted_patience_mcp;
use faculties::reason::mcp as hosted_reason_mcp;
use faculties::schemas::cognition::DEFAULT_SCOPE_ID as COGNITION;
use faculties::schemas::patience::{exec_schema, KIND_TIMEOUT_EXTENSION_ID};
use faculties::schemas::reason::{reason_schema, KIND_REASON_ID};
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::{BlobStoreGet, StorageFlush};
use triblespace::macros::{find, pattern};
use triblespace::prelude::blobencodings::{SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::{self, Handle, NsTAIInterval};
use triblespace::prelude::{genid, Fragment, Id, Inline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_PATIENCE_EXTEND: &str = "erlkonig_patience_extend";
const SYM_REASON_RECORD: &str = "erlkonig_reason_record";

fn build_guest_cdylib(package: &str, lib_stem: &str) -> Vec<u8> {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args(["build", "--release", "--locked", "-p", package])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build {package} failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        format!("lib{lib_stem}.dylib")
    } else {
        format!("lib{lib_stem}.so")
    };
    std::fs::read(target.join("release").join(name)).unwrap()
}

static PATIENCE_IMAGE: LazyLock<Vec<u8>> =
    LazyLock::new(|| build_guest_cdylib("erlkonig-patience-guest", "erlkonig_patience_guest"));
static REASON_IMAGE: LazyLock<Vec<u8>> =
    LazyLock::new(|| build_guest_cdylib("erlkonig-reason-guest", "erlkonig_reason_guest"));

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct CognitionFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    cognition_source: Collection<SimpleArchive>,
    hosted_patience: hosted_patience_mcp::Patience,
    hosted_reason: hosted_reason_mcp::Reason,
    host: ScopedWorkspaceHost,
    patience_guest: Arc<LoadedFaculty>,
    reason_guest: Arc<LoadedFaculty>,
}

impl CognitionFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let cognition_source: Collection<SimpleArchive> = storage
            .with_store(|store, signer, _| {
                let c = store
                    .collection("cognition", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(c)
            })
            .unwrap();
        let scoped = storage.with_collections(BTreeMap::from([(COGNITION, cognition_source.into())]));
        let hosted_patience = hosted_patience_mcp::Patience::with_storage(scoped.clone());
        let hosted_reason = hosted_reason_mcp::Reason::with_storage(scoped.clone());

        let p_in = CapabilityResource::new([0x61; 32]);
        let patience_guest = LoadedFaculty::load_verified_bytes(
            p_in,
            artifact_resource(p_in, &PATIENCE_IMAGE),
            &PATIENCE_IMAGE,
        )
        .unwrap();
        let r_in = CapabilityResource::new([0x62; 32]);
        let reason_guest = LoadedFaculty::load_verified_bytes(
            r_in,
            artifact_resource(r_in, &REASON_IMAGE),
            &REASON_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: scoped.clone(),
            cognition_source,
            hosted_patience,
            hosted_reason,
            host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([COGNITION]),
                allowed_write_roles: BTreeSet::new(),
                scoped_storage: scoped,
            },
            patience_guest,
            reason_guest,
        }
    }

    fn foundation_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot()?;
                Ok(self.cognition_source.admitted(&snap)?.len())
            })
            .unwrap()
    }

    fn raw_commit(&self, fragment: Fragment) -> String {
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

    fn call_hosted_patience(&self, args: &Value) -> Result<Rendered> {
        let mut rendered = Rendered {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut emit = |part| {
            match part {
                Part::Text { text } => rendered.text.push_str(&text),
                Part::Note { text } => rendered.notes.push(text),
                other => panic!("unexpected part: {other:?}"),
            }
            Ok(())
        };
        let bytes = Bytes::from(serde_json::to_vec(args).unwrap());
        self.hosted_patience
            .call("patience_extend", bytes, &mut Out::new(&mut emit))?;
        Ok(rendered)
    }

    fn call_hosted_reason(&self, args: &Value) -> Result<Rendered> {
        let mut rendered = Rendered {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut emit = |part| {
            match part {
                Part::Text { text } => rendered.text.push_str(&text),
                Part::Note { text } => rendered.notes.push(text),
                other => panic!("unexpected part: {other:?}"),
            }
            Ok(())
        };
        let bytes = Bytes::from(serde_json::to_vec(args).unwrap());
        self.hosted_reason
            .call("reason_record", bytes, &mut Out::new(&mut emit))?;
        Ok(rendered)
    }

    fn call_guest(
        &self,
        guest: &Arc<LoadedFaculty>,
        symbol: &str,
        writable: bool,
        args: &Value,
    ) -> Result<Rendered> {
        let host = ScopedWorkspaceHost {
            workspace_id: self.host.workspace_id,
            allowed_roles: self.host.allowed_roles.clone(),
            allowed_write_roles: if writable {
                BTreeSet::from([COGNITION])
            } else {
                BTreeSet::new()
            },
            scoped_storage: self.host.scoped_storage.clone(),
        };
        let mut rendered = Rendered {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut emit = |part| {
            match part {
                Part::Text { text } => rendered.text.push_str(&text),
                Part::Note { text } => rendered.notes.push(text),
                other => panic!("unexpected part: {other:?}"),
            }
            Ok(())
        };
        host_abi::invoke_host_bytes(
            guest,
            symbol,
            &host,
            args.as_object().unwrap(),
            &mut Out::new(&mut emit),
        )?;
        Ok(rendered)
    }
}

fn u256be_to_u64(value: Inline<inlineencodings::U256BE>) -> u64 {
    assert!(value.raw[..24].iter().all(|&b| b == 0));
    u64::from_be_bytes(value.raw[24..].try_into().unwrap())
}

#[test]
fn patience_guest_publishes_canonical_event_and_matches_hosted_validation() {
    let fx = CognitionFixture::new();
    let turn = genid().id;
    let worker = genid().id;

    // Validation errors commit zero foundations.
    for bad in [
        json!({"turn_id": format!("{turn:x}"), "worker_id": format!("{worker:x}"), "duration_ms": 0}),
        json!({"turn_id": format!("{turn:x}"), "worker_id": format!("{worker:x}"), "duration_ms": -5}),
        json!({"turn_id": "not-hex", "worker_id": format!("{worker:x}"), "duration_ms": 1000}),
        json!({"turn_id": format!("{turn:x}"), "worker_id": "bad", "duration_ms": 1000}),
        json!({"turn_id": format!("{turn:x}"), "worker_id": format!("{worker:x}"), "duration_ms": 1000, "extra": 1}),
    ] {
        assert!(
            fx.call_guest(&fx.patience_guest, SYM_PATIENCE_EXTEND, true, &bad)
                .is_err(),
            "expected refusal for {bad}"
        );
    }
    assert_eq!(fx.foundation_count(), 0);

    // Read-only grant refuses staging.
    let valid_args = json!({
        "turn_id": format!("{turn:x}"),
        "worker_id": format!("{worker:x}"),
        "duration_ms": 45_000
    });
    assert!(
        fx.call_guest(&fx.patience_guest, SYM_PATIENCE_EXTEND, false, &valid_args)
            .is_err()
    );
    assert_eq!(fx.foundation_count(), 0);

    // Guest write produces exact output format and canonical intrinsic ID matching
    // `faculties::cognition::timeout_extension_fragment`.
    let out = fx
        .call_guest(&fx.patience_guest, SYM_PATIENCE_EXTEND, true, &valid_args)
        .unwrap();
    assert!(out.notes.is_empty());
    assert!(out.text.ends_with("] timeout extended by 45000 ms\n"), "{}", out.text);
    let event_hex = &out.text[1..33];
    let event_id = Id::from_hex(event_hex).expect("32-hex event id");

    fx.storage
        .with_store(|store, _, _| {
            let snap = store.snapshot()?;
            let (facts, _) = faculties::storage::read_fact_collection(fx.cognition_source, &snap)?;
            let (found_turn, found_worker, timeout, requested_at) = find!(
                (
                    turn: Id,
                    worker: Id,
                    timeout: Inline<inlineencodings::U256BE>,
                    at: Inline<NsTAIInterval>
                ),
                pattern!(&facts, [{ event_id @
                    metadata::tag: &KIND_TIMEOUT_EXTENSION_ID,
                    exec_schema::about_request: ?turn,
                    exec_schema::worker: ?worker,
                    exec_schema::timeout_ms: ?timeout,
                    exec_schema::requested_at: ?at,
                }])
            )
            .next()
            .expect("canonical timeout extension row present");
            assert_eq!(found_turn, turn);
            assert_eq!(found_worker, worker);
            assert_eq!(u256be_to_u64(timeout), 45_000);
            let canonical =
                hosted_cognition::timeout_extension_fragment(turn, worker, 45_000, requested_at);
            assert_eq!(canonical.root().unwrap(), event_id);
            Ok(())
        })
        .unwrap();

    // Hosted tool output format matches (`[<32-hex>] timeout extended by 45000 ms\n`).
    let hosted_out = fx.call_hosted_patience(&valid_args).unwrap();
    assert!(hosted_out.text.ends_with("] timeout extended by 45000 ms\n"));
    assert_eq!(hosted_out.text.len(), out.text.len());
}

#[test]
fn reason_guest_publishes_prose_and_action_events_matching_hosted_schema() {
    let fx = CognitionFixture::new();
    let turn = genid().id;
    let worker = genid().id;

    // Validation errors commit zero foundations.
    for bad in [
        json!({"text": "   "}),
        json!({"text": "ok", "command_text": "  "}),
        json!({"text": "ok", "turn_id": "bad"}),
        json!({"text": "ok", "worker_id": "bad"}),
        json!({"text": "ok", "extra": true}),
    ] {
        assert!(
            fx.call_guest(&fx.reason_guest, SYM_REASON_RECORD, true, &bad)
                .is_err(),
            "expected refusal for {bad}"
        );
    }
    assert_eq!(fx.foundation_count(), 0);

    // 1. Prose-only note (with literal `@` prefix).
    let prose_args = json!({"text": "@literal check first"});
    let prose_out = fx
        .call_guest(&fx.reason_guest, SYM_REASON_RECORD, true, &prose_args)
        .unwrap();
    let prose_hex = prose_out
        .text
        .trim()
        .strip_prefix("reason_id: ")
        .expect("reason_id prefix");
    let prose_id = Id::from_hex(prose_hex).unwrap();

    let hosted_prose = fx.call_hosted_reason(&prose_args).unwrap();
    assert!(hosted_prose.text.starts_with("reason_id: "));
    assert_eq!(hosted_prose.text.len(), prose_out.text.len());

    // 2. Reason + intended-action command_text (metadata only, never executed) with turn + worker.
    let action_args = json!({
        "text": "choose the narrowest next constraint",
        "command_text": "cargo test --lib",
        "turn_id": format!("{turn:x}"),
        "worker_id": format!("{worker:x}"),
    });
    let action_out = fx
        .call_guest(&fx.reason_guest, SYM_REASON_RECORD, true, &action_args)
        .unwrap();
    let lines: Vec<&str> = action_out.text.lines().collect();
    assert_eq!(lines.len(), 2, "{}", action_out.text);
    let reason_id = Id::from_hex(lines[0].strip_prefix("reason_id: ").unwrap()).unwrap();
    let action_id = Id::from_hex(lines[1].strip_prefix("reason_action_id: ").unwrap()).unwrap();
    assert_ne!(reason_id, action_id);

    let hosted_action = fx.call_hosted_reason(&action_args).unwrap();
    assert_eq!(hosted_action.text.lines().count(), 2);
    assert_eq!(hosted_action.text.len(), action_out.text.len());

    // Verify exact stored facts and intrinsic IDs against `faculties::cognition::reason_fragment`.
    fx.storage
        .with_store(|store, _, _| {
            let snap = store.snapshot()?;
            let (facts, _) = faculties::storage::read_fact_collection(fx.cognition_source, &snap)?;

            let (prose_h, prose_at) = find!(
                (text: Inline<Handle<UTF8String>>, at: Inline<NsTAIInterval>),
                pattern!(&facts, [{ prose_id @
                    metadata::tag: &KIND_REASON_ID,
                    reason_schema::text: ?text,
                    metadata::created_at: ?at,
                }])
            )
            .next()
            .expect("prose reason row");
            assert_eq!(
                &*BlobStoreGet::get::<triblespace::prelude::View<str>, _>(&snap, prose_h).unwrap(),
                "@literal check first"
            );
            assert_eq!(
                hosted_cognition::reason_fragment(None, None, "@literal check first", None, prose_at)
                    .root()
                    .unwrap(),
                prose_id
            );

            let (r_h, r_at, r_turn, r_worker) = find!(
                (
                    text: Inline<Handle<UTF8String>>,
                    at: Inline<NsTAIInterval>,
                    turn: Id,
                    worker: Id
                ),
                pattern!(&facts, [{ reason_id @
                    metadata::tag: &KIND_REASON_ID,
                    reason_schema::text: ?text,
                    metadata::created_at: ?at,
                    reason_schema::about_turn: ?turn,
                    reason_schema::worker: ?worker,
                }])
            )
            .next()
            .expect("reason row");
            assert_eq!(r_turn, turn);
            assert_eq!(r_worker, worker);
            assert_eq!(
                &*BlobStoreGet::get::<triblespace::prelude::View<str>, _>(&snap, r_h).unwrap(),
                "choose the narrowest next constraint"
            );
            assert_eq!(
                hosted_cognition::reason_fragment(
                    Some(turn),
                    Some(worker),
                    "choose the narrowest next constraint",
                    None,
                    r_at,
                )
                .root()
                .unwrap(),
                reason_id
            );

            let (a_text_h, a_cmd_h, a_at, a_turn, a_worker) = find!(
                (
                    text: Inline<Handle<UTF8String>>,
                    cmd: Inline<Handle<UTF8String>>,
                    at: Inline<NsTAIInterval>,
                    turn: Id,
                    worker: Id
                ),
                pattern!(&facts, [{ action_id @
                    metadata::tag: &KIND_REASON_ID,
                    reason_schema::text: ?text,
                    reason_schema::command_text: ?cmd,
                    metadata::created_at: ?at,
                    reason_schema::about_turn: ?turn,
                    reason_schema::worker: ?worker,
                }])
            )
            .next()
            .expect("action row");
            assert_eq!(a_turn, turn);
            assert_eq!(a_worker, worker);
            assert_eq!(a_at, r_at, "reason and action share one timestamp");
            assert_eq!(&*BlobStoreGet::get::<triblespace::prelude::View<str>, _>(&snap, a_text_h).unwrap(), "cargo test --lib");
            assert_eq!(&*BlobStoreGet::get::<triblespace::prelude::View<str>, _>(&snap, a_cmd_h).unwrap(), "cargo test --lib");
            assert_eq!(
                hosted_cognition::reason_fragment(
                    Some(turn),
                    Some(worker),
                    "cargo test --lib",
                    Some("cargo test --lib"),
                    a_at,
                )
                .root()
                .unwrap(),
                action_id
            );
            Ok(())
        })
        .unwrap();

    // Partial Cognition cover: writer succeeds and host_abi surfaces the unread foundation note.
    let lagging = hosted_cognition::reason_fragment(
        None,
        None,
        "unindexed prior note",
        None,
        faculties::clock::point_now().unwrap(),
    );
    let unread_handle = fx.raw_commit(lagging);
    let out_lagging = fx
        .call_guest(&fx.reason_guest, SYM_REASON_RECORD, true, &json!({"text": "meanwhile"}))
        .unwrap();
    assert!(
        out_lagging.notes.iter().any(|n| n.contains(&unread_handle)),
        "expected unread handle {unread_handle} in {:?}",
        out_lagging.notes
    );
}

#[test]
fn patience_and_reason_guests_compile_with_default_rust_dep_kit_and_run() {
    let rust_tc = RustToolchain::discover().expect("Rust toolchain must be installed");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let guests_dir = manifest_dir.join("../../guests");
    let kit_target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("patience-reason-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &kit_target,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let cog_src =
        std::fs::read_to_string(manifest_dir.join("../../../faculties/src/schemas/cognition.rs"))
            .unwrap();
    let pat_schema_src =
        std::fs::read_to_string(manifest_dir.join("../../../faculties/src/schemas/patience.rs"))
            .unwrap();
    let rea_schema_src =
        std::fs::read_to_string(manifest_dir.join("../../../faculties/src/schemas/reason.rs"))
            .unwrap();

    let raw_pat_lib = std::fs::read_to_string(guests_dir.join("patience/src/lib.rs")).unwrap();
    let pat_lib_src = raw_pat_lib
        .replace("#[path = \"../../../../faculties/src/schemas/cognition.rs\"]\n", "")
        .replace("#[path = \"../../../../faculties/src/schemas/patience.rs\"]\n", "");
    assert_ne!(pat_lib_src, raw_pat_lib);

    let raw_rea_lib = std::fs::read_to_string(guests_dir.join("reason/src/lib.rs")).unwrap();
    let rea_lib_src = raw_rea_lib
        .replace("#[path = \"../../../../faculties/src/schemas/cognition.rs\"]\n", "")
        .replace("#[path = \"../../../../faculties/src/schemas/reason.rs\"]\n", "");
    assert_ne!(rea_lib_src, raw_rea_lib);

    let mut fx = CognitionFixture::new();
    let (h_cog, h_pat_schema, h_rea_schema, h_pat_lib, h_rea_lib) = fx
        .storage
        .with_store(|store, _, _| {
            let mut put = |s: &String| -> Result<Inline<Handle<UTF8String>>> {
                store.put(s.clone()).map_err(|e| anyhow!("{e:?}"))
            };
            let handles = (
                put(&cog_src)?,
                put(&pat_schema_src)?,
                put(&rea_schema_src)?,
                put(&pat_lib_src)?,
                put(&rea_lib_src)?,
            );
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok(handles)
        })
        .unwrap();

    // Compile and run Patience via default kit.
    let pat_spec = RustBuildSpec {
        crate_root: "lib.rs",
        files: vec![
            RustSourceFile { path: "lib.rs", blob_handle: h_pat_lib },
            RustSourceFile { path: "cognition_schema.rs", blob_handle: h_cog },
            RustSourceFile { path: "patience_schema.rs", blob_handle: h_pat_schema },
        ],
        exports: vec![FacultyExportSpec::host_bytes(SYM_PATIENCE_EXTEND)],
        kit: Some(&kit),
    };
    let pat_inputs =
        rust_build_input_resource(&rust_tc.version, &rust_tc.target_triple, &pat_spec).unwrap();
    let pat_scratch = tempfile::tempdir().unwrap();
    let pat_compiled = compile_verified_sources(
        &rust_tc,
        pat_inputs,
        &pat_spec,
        &[
            ("lib.rs", pat_lib_src),
            ("cognition_schema.rs", cog_src.clone()),
            ("patience_schema.rs", pat_schema_src),
        ],
        pat_scratch.path(),
    )
    .expect("compile patience guest via default erlkonig-guest RustDepKit");
    fx.patience_guest = LoadedFaculty::load_verified_bytes(
        pat_inputs,
        pat_compiled.artifact_resource,
        &pat_compiled.bytes,
    )
    .unwrap();

    let pat_out = fx
        .call_guest(
            &fx.patience_guest,
            SYM_PATIENCE_EXTEND,
            true,
            &json!({
                "turn_id": format!("{:x}", genid().id),
                "worker_id": format!("{:x}", genid().id),
                "duration_ms": 12_000,
            }),
        )
        .unwrap();
    assert!(pat_out.text.ends_with("] timeout extended by 12000 ms\n"));

    // Compile and run Reason via default kit.
    let rea_spec = RustBuildSpec {
        crate_root: "lib.rs",
        files: vec![
            RustSourceFile { path: "lib.rs", blob_handle: h_rea_lib },
            RustSourceFile { path: "cognition_schema.rs", blob_handle: h_cog },
            RustSourceFile { path: "reason_schema.rs", blob_handle: h_rea_schema },
        ],
        exports: vec![FacultyExportSpec::host_bytes(SYM_REASON_RECORD)],
        kit: Some(&kit),
    };
    let rea_inputs =
        rust_build_input_resource(&rust_tc.version, &rust_tc.target_triple, &rea_spec).unwrap();
    let rea_scratch = tempfile::tempdir().unwrap();
    let rea_compiled = compile_verified_sources(
        &rust_tc,
        rea_inputs,
        &rea_spec,
        &[
            ("lib.rs", rea_lib_src),
            ("cognition_schema.rs", cog_src),
            ("reason_schema.rs", rea_schema_src),
        ],
        rea_scratch.path(),
    )
    .expect("compile reason guest via default erlkonig-guest RustDepKit");
    fx.reason_guest = LoadedFaculty::load_verified_bytes(
        rea_inputs,
        rea_compiled.artifact_resource,
        &rea_compiled.bytes,
    )
    .unwrap();

    let rea_out = fx
        .call_guest(
            &fx.reason_guest,
            SYM_REASON_RECORD,
            true,
            &json!({"text": "compiled from default kit", "command_text": "echo hi"}),
        )
        .unwrap();
    assert_eq!(rea_out.text.lines().count(), 2);
}
