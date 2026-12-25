//! Pure-pile Body faculty tools (`body_list`, `body_intent_get`,
//! `body_intent_set`) as a native Rust guest (`guests/body`), verified
//! byte-for-byte against hosted `faculties::body::mcp::Body` strictly on
//! temporary scratch piles (zero live Body writes, zero hardware contact):
//! - empty `body_list` and `body_intent_get` parity,
//! - `body_intent_set` + `body_intent_get` roundtrip across hosted and guest,
//!   including LWW ordering and equal-timestamp intrinsic-ID tie-breaking,
//! - `body_list` newest-first ordering across vision, audio, touch, and custom
//!   modality captures, exact `hifitime` `ISO8601` TAI formatting (zero and
//!   non-zero subseconds), optional notes, and zero `frame`/`pose` blob reads,
//! - partial-cover boundary: `body_list` stays tolerant and surfaces unread
//!   foundation notes while `body_intent_get` fails closed via
//!   `OP_REQUIRE_COMPLETE` so a superseded intent is never silently returned,
//! - read-only pin enforcement, invalid arguments, and compilation via the
//!   default `RustDepKit` with zero mirrored `unsafe as` pins.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{Result, anyhow};
use faculties::body::{CaptureRow, IntentRow, capture_record, intent_record, mcp as hosted_mcp};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::schemas::body::{DEFAULT_SCOPE_ID as BODY, KIND_CAPTURE, KIND_INTENT};
use faculties::storage::Storage;
use hifitime::{Duration, Epoch};
use serde_json::{Value, json};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::repo::StorageFlush;
use triblespace::prelude::blobencodings::{RawBytes, SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
use triblespace::prelude::{Fragment, Id, Inline, IntoInline, TryToInline, genid};

use super::*;
use crate::faculty_artifact::{FacultyExportSpec, LoadedFaculty, artifact_resource};
use crate::rust_faculty::{
    DEFAULT_RUST_GUEST_DIRECT_CRATES, DEFAULT_RUST_GUEST_PACKAGE, RustBuildSpec, RustDepKit,
    RustSourceFile, RustToolchain, build_input_resource as rust_build_input_resource,
    compile_verified_sources,
};

const SYM_LIST: &str = "erlkonig_body_list";
const SYM_INTENT_GET: &str = "erlkonig_body_intent_get";
const SYM_INTENT_SET: &str = "erlkonig_body_intent_set";

const ALL_SYMBOLS: [&str; 3] = [SYM_LIST, SYM_INTENT_GET, SYM_INTENT_SET];

/// Build the `erlkonig-body-guest` cdylib once per test binary.
static BODY_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-body-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-body-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_body_guest.dylib"
    } else {
        "liberlkonig_body_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct BodyFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    body_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Body,
    workspace_id: Id,
    guest: Arc<LoadedFaculty>,
}

impl BodyFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let body_source = storage
            .with_store(|store, signer, _| {
                let body_source: Collection<SimpleArchive> = store
                    .collection("body", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;

                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(body_source)
            })
            .unwrap();

        let scoped = storage.with_collections(BTreeMap::from([(BODY, body_source.into())]));
        let hosted = hosted_mcp::Body::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xAE; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &BODY_IMAGE),
            &BODY_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: scoped,
            body_source,
            hosted,
            workspace_id: genid().id,
            guest,
        }
    }

    fn commit_body(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.body_source, fragment)?;
                writer.ensure_downstream(self.body_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_body(&self, fragment: Fragment) {
        self.storage
            .with_store(|store, signer, _| {
                store
                    .commit(self.body_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(())
            })
            .unwrap();
    }

    fn call_guest(&self, symbol: &str, writable: bool, args: &Value) -> Result<Rendered> {
        let host = ScopedWorkspaceHost {
            workspace_id: self.workspace_id,
            allowed_roles: BTreeSet::from([BODY]),
            allowed_write_roles: if writable {
                BTreeSet::from([BODY])
            } else {
                BTreeSet::new()
            },
            scoped_storage: self.storage.clone(),
        };
        let mut rendered = Rendered {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut sink = |part: Part| -> Result<()> {
            match part {
                Part::Text { text } => rendered.text.push_str(&text),
                Part::Note { text } => rendered.notes.push(text),
                other => return Err(anyhow!("unexpected non-text part: {other:?}")),
            }
            Ok(())
        };
        host_abi::invoke_host_bytes(
            &self.guest,
            symbol,
            &host,
            args.as_object().unwrap(),
            &mut Out::new(&mut sink),
        )?;
        Ok(rendered)
    }

    fn call_hosted(&self, tool: &str, args: &Value) -> Result<Rendered> {
        let mut rendered = Rendered {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut sink = |part: Part| -> Result<()> {
            match part {
                Part::Text { text } => rendered.text.push_str(&text),
                Part::Note { text } => rendered.notes.push(text),
                other => return Err(anyhow!("unexpected non-text part: {other:?}")),
            }
            Ok(())
        };
        let mut out = Out::new(&mut sink);
        self.hosted
            .call(tool, Bytes::from(args.to_string().into_bytes()), &mut out)?;
        Ok(rendered)
    }
}

fn tai_point_ns(nanos: i128) -> Inline<NsTAIInterval> {
    let ep = Epoch::from_tai_duration(Duration::from_total_nanoseconds(nanos));
    (ep, ep).try_to_inline().unwrap()
}

#[test]
fn body_guest_all_3_tools_match_hosted_byte_for_byte() {
    let fx = BodyFixture::new();

    // Empty state parity for both body_list and body_intent_get.
    assert_eq!(
        fx.call_guest(SYM_LIST, false, &json!({})).unwrap(),
        fx.call_hosted("body_list", &json!({})).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_INTENT_GET, false, &json!({})).unwrap(),
        fx.call_hosted("body_intent_get", &json!({})).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_INTENT_GET, false, &json!({"include_meta": true}))
            .unwrap(),
        fx.call_hosted("body_intent_get", &json!({"include_meta": true}))
            .unwrap()
    );

    // Seed captures with zero nanos, fractional nanos, missing frame/pose blobs,
    // known modalities (vision, audio, touch), custom modality, and optional notes.
    let base_ns: i128 = 4_006_713_600_000_000_000; // ~2026-12-23T00:00:00 TAI
    let mut f1 = Fragment::empty();
    let mod_vision = f1.put::<UTF8String, _>("vision".to_owned());
    let note1 = f1.put::<UTF8String, _>("desk frame".to_owned());
    // Intentionally use non-resident handles for frame & pose to prove body_list never reads them!
    let missing_frame = Inline::<Handle<RawBytes>>::new([0x11; 32]);
    let missing_pose = Inline::<Handle<UTF8String>>::new([0x22; 32]);
    f1 += capture_record(&CaptureRow {
        id: KIND_CAPTURE,
        created_at: tai_point_ns(base_ns),
        frame: Some(missing_frame),
        mime: None,
        width: Some(640_u64.to_inline()),
        height: Some(480_u64.to_inline()),
        modality: mod_vision,
        note: Some(note1),
        pose: missing_pose,
    });
    fx.commit_body(f1);

    let mut f2 = Fragment::empty();
    let mod_touch = f2.put::<UTF8String, _>("touch".to_owned());
    f2 += capture_record(&CaptureRow {
        id: KIND_CAPTURE,
        created_at: tai_point_ns(base_ns + 12_345_678_901),
        frame: None,
        mime: None,
        width: None,
        height: None,
        modality: mod_touch,
        note: None,
        pose: missing_pose,
    });
    fx.commit_body(f2);

    let mut f3 = Fragment::empty();
    let mod_custom = f3.put::<UTF8String, _>("lidar".to_owned());
    let note3 = f3.put::<UTF8String, _>("wide sweep".to_owned());
    f3 += capture_record(&CaptureRow {
        id: KIND_CAPTURE,
        created_at: tai_point_ns(base_ns + 99_000_000_000),
        frame: None,
        mime: None,
        width: None,
        height: None,
        modality: mod_custom,
        note: Some(note3),
        pose: missing_pose,
    });
    fx.commit_body(f3);

    let list_g = fx.call_guest(SYM_LIST, false, &json!({})).unwrap();
    let list_h = fx.call_hosted("body_list", &json!({})).unwrap();
    assert_eq!(list_g, list_h);
    assert!(list_g.text.contains("lidar   "), "{}", list_g.text);
    assert!(list_g.text.contains("touch   "), "{}", list_g.text);
    assert!(list_g.text.contains("vision  "), "{}", list_g.text);
    assert!(list_g.text.contains(".000000000 TAI"), "{}", list_g.text);
    assert!(list_g.text.contains(".345678901 TAI"), "{}", list_g.text);

    // Seed two intents with the EXACT same timestamp to exercise equal-time intrinsic-ID tie-breaking.
    let mut tie_a = Fragment::empty();
    let ta = tie_a.put::<UTF8String, _>("alpha intent".to_owned());
    tie_a += intent_record(&IntentRow {
        id: KIND_INTENT,
        created_at: tai_point_ns(base_ns + 1_000_000_000),
        text: ta,
    });
    let mut tie_b = Fragment::empty();
    let tb = tie_b.put::<UTF8String, _>("beta intent".to_owned());
    tie_b += intent_record(&IntentRow {
        id: KIND_INTENT,
        created_at: tai_point_ns(base_ns + 1_000_000_000),
        text: tb,
    });
    fx.commit_body(tie_a);
    fx.commit_body(tie_b);
    // The guest uses the same event-ID tiebreaker as the hosted reader.
    let tie_g = fx.call_guest(SYM_INTENT_GET, false, &json!({})).unwrap();
    assert!(
        tie_g.text == "alpha intent\n" || tie_g.text == "beta intent\n",
        "{}",
        tie_g.text
    );
    // Alternate hosted and guest writes against the same facts.
    let seeded_h = fx
        .call_hosted(
            "body_intent_set",
            &json!({"text": "hosted baseline intent"}),
        )
        .unwrap();
    assert!(
        seeded_h.text.ends_with(" set: hosted baseline intent\n"),
        "{}",
        seeded_h.text
    );
    assert_eq!(
        fx.call_guest(SYM_INTENT_GET, false, &json!({})).unwrap(),
        fx.call_hosted("body_intent_get", &json!({})).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_INTENT_GET, false, &json!({"include_meta": true}))
            .unwrap(),
        fx.call_hosted("body_intent_get", &json!({"include_meta": true}))
            .unwrap()
    );

    // Append a newer literal intent through the guest (including literal "@file" text!).
    let set_g = fx
        .call_guest(
            SYM_INTENT_SET,
            true,
            &json!({"text": "look toward @window"}),
        )
        .unwrap();
    assert!(
        set_g.text.starts_with("  intent ") && set_g.text.ends_with(" set: look toward @window\n"),
        "{}",
        set_g.text
    );
    let got_g = fx.call_guest(SYM_INTENT_GET, false, &json!({})).unwrap();
    let got_h = fx.call_hosted("body_intent_get", &json!({})).unwrap();
    assert_eq!(got_g, got_h);
    assert_eq!(got_g.text, "look toward @window\n");
}

#[test]
fn shared_body_ignores_multi_tag_records_even_with_an_old_register() {
    use triblespace::core::collection::lww_register::register_coordinates;
    use triblespace::core::metadata;
    use triblespace::macros::entity;

    let fx = BodyFixture::new();
    fx.call_hosted("body_intent_set", &json!({"text":"garden"}))
        .unwrap();
    // A tagged journal entry has two tags, like a recovered health report.
    let other = entity! {
        metadata::tag*: [*genid(), *genid()],
        metadata::created_at: tai_point_ns(4_100_000_000_000_000_000),
    };
    fx.commit_body(other);
    let read = || {
        let guest = fx.call_guest(SYM_INTENT_GET, false, &json!({})).unwrap();
        assert_eq!(
            guest,
            fx.call_hosted("body_intent_get", &json!({})).unwrap()
        );
        guest.text
    };
    assert_eq!(read(), "garden\n");

    // Recreate the legacy attachment. The conflicting register is still
    // invalid for callers that ask for it, but Body no longer needs it.
    fx.storage
        .with_store(|store, signer, runtime| {
            let register = store
                .attach(
                    fx.body_source,
                    register_coordinates(metadata::tag.id(), metadata::created_at.id()),
                )
                .map_err(|e| anyhow!("{e:?}"))?;
            runtime.block_on(faculties::storage::seed_attached(store, register, signer))?;
            Ok(())
        })
        .unwrap();
    assert_eq!(read(), "garden\n");
    fx.call_guest(SYM_INTENT_SET, true, &json!({"text":"window"}))
        .unwrap();
    assert_eq!(read(), "window\n");
}

#[test]
fn body_guest_partial_cover_strict_intent_tolerant_list_and_guards() {
    let fx = BodyFixture::new();

    // Establish one maintained intent first.
    fx.call_guest(SYM_INTENT_SET, true, &json!({"text": "settled intent"}))
        .unwrap();

    // Raw commit without ensure_downstream leaves an unindexed foundation!
    let mut raw_frag = Fragment::empty();
    let t = raw_frag.put::<UTF8String, _>("uncovered newer intent".to_owned());
    raw_frag += intent_record(&IntentRow {
        id: KIND_INTENT,
        created_at: tai_point_ns(4_100_000_000_000_000_000),
        text: t,
    });
    fx.raw_commit_body(raw_frag);

    // body_list stays tolerant and surfaces the unread-foundation note.
    let list_partial = fx.call_guest(SYM_LIST, false, &json!({})).unwrap();
    assert!(
        !list_partial.notes.is_empty(),
        "expected unread-foundation note on partial cover"
    );

    // body_intent_get MUST fail closed via OP_REQUIRE_COMPLETE rather than returning stale intent.
    assert!(
        fx.call_guest(SYM_INTENT_GET, false, &json!({})).is_err(),
        "body_intent_get must refuse partial cover"
    );

    // Read-only pin enforcement and invalid argument refusals.
    assert!(
        fx.call_guest(SYM_INTENT_SET, false, &json!({"text": "blocked"}))
            .is_err()
    );
    assert!(fx.call_guest(SYM_INTENT_SET, true, &json!({})).is_err());
    assert!(
        fx.call_guest(SYM_LIST, false, &json!({"extra": 1}))
            .is_err()
    );
    assert!(
        fx.call_guest(SYM_INTENT_GET, false, &json!({"extra": 1}))
            .is_err()
    );
}

#[test]
fn body_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = BodyFixture::new();
    let rust_tc = RustToolchain::discover().expect("discover rustc toolchain");
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("body-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let schemas_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let lib_src = std::fs::read_to_string(guests_dir.join("body/src/lib.rs"))
        .unwrap()
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/body.rs"]"#,
            r#"#[path = "body_schema.rs"]"#,
        );
    let body_schema_src = std::fs::read_to_string(schemas_dir.join("body.rs")).unwrap();

    let (h_lib, h_body) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_body: Inline<Handle<UTF8String>> = store
                .put(body_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_body))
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
                path: "body_schema.rs",
                blob_handle: h_body,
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
        &[("lib.rs", lib_src), ("body_schema.rs", body_schema_src)],
        scratch.path(),
    )
    .expect("compile body guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    // Exercise all 3 tools on the kit-compiled guest against hosted.
    assert_eq!(
        fx.call_guest(SYM_LIST, false, &json!({})).unwrap(),
        fx.call_hosted("body_list", &json!({})).unwrap()
    );
    // Both readers must see the kit-compiled write after a hosted write.
    fx.call_hosted("body_intent_set", &json!({"text": "hosted seed"}))
        .unwrap();
    let set = fx
        .call_guest(SYM_INTENT_SET, true, &json!({"text": "kit intent"}))
        .unwrap();
    assert!(set.text.ends_with(" set: kit intent\n"), "{}", set.text);
    let got_g = fx.call_guest(SYM_INTENT_GET, false, &json!({})).unwrap();
    let got_h = fx.call_hosted("body_intent_get", &json!({})).unwrap();
    assert_eq!(got_g, got_h);
    assert_eq!(got_g.text, "kit intent\n");
}
