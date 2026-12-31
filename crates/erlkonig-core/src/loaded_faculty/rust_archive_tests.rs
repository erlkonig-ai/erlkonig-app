//! Pure-pile read-only Archive inspection tools (`archive_show`,
//! `archive_thread`) as a native Rust guest (`guests/archive`), verified
//! byte-for-byte against hosted `faculties::archive::mcp::Archive`, including:
//! - `archive_show` over source projections (metadata, `COMPACTION_SUMMARY`,
//!   `generated_by`, `raw_record`, `selected_resolution`, `source_timestamp`,
//!   projected blocks), canonical blocks (timestamps, predecessors, turns,
//!   receipts, all content modalities, `preferred_resolution` with JPEG/PNG/WebP
//!   EXIF detection & missing-candidate tolerance via `OP_TRY_GET_BLOB`), and
//!   library files (`library_file::KIND` + `held_by_node`),
//! - O(log N) prefix resolution via `OP_DOMAIN_IN_RANGE` (`HostFacts::domain_in_range`)
//!   with 60+ irrelevant projections/blocks, odd-nibble prefixes, zero lower
//!   bound (`0000`), exact 32-hex lookup, projection precedence over blocks,
//!   and ambiguity count errors,
//! - `archive_thread` across full ancestor DAG, `--limit` refusal, `--tail`
//!   (complete + truncated), `--compact` (byte budget, thinking omission,
//!   pure-Rust JSON `call_gist` for object/array/nested-function/string/malformed
//!   tool calls, resident blob present vs unread), and `session/` (excluding both
//!   `subagent` and `source_detail` receipts), `thread/`, and `zooid/` locators
//!   (v3 context continuation + diverged-tails refusal),
//! - safety-classifier withholding (`guard`, `classifier_stop`,
//!   `classifier_stopped`) across undeclared, `"anthropic"`, unknown typo,
//!   `"openai"`/`"google"`, and `force: true`,
//! - tolerant partial-cover reads (emitting unread-foundation notes), invalid
//!   argument refusals, `ARCHIVE`-only role scoping, and default `RustDepKit`
//!   compilation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::archive::mcp as hosted_mcp;
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::schemas::archive_v3 as v3;
use faculties::schemas::blockdag::{
    self as archive_schema, DEFAULT_SCOPE_ID as ARCHIVE,
};
use faculties::schemas::memory::DEFAULT_COMB_SCOPE_ID as COMB;
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::{entity, id_hex};
use triblespace::prelude::blobencodings::{RawBytes, SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
use triblespace::prelude::{genid, ExclusiveId, Fragment, Id, Inline, TryToInline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_LIST: &str = "erlkonig_archive_list";
const SYM_SHOW: &str = "erlkonig_archive_show";
const SYM_THREAD: &str = "erlkonig_archive_thread";
const SYM_REPLAY: &str = "erlkonig_archive_replay";
const ALL_SYMBOLS: [&str; 4] = [SYM_LIST, SYM_SHOW, SYM_THREAD, SYM_REPLAY];

const CLASSIFIER_STOP_TEXT: &str = "Your response above was stopped by a safety classifier \u{2014} this is not a tool or API error. The rest of it was withheld, and tool calls in it that had not finished did not run. Do not produce that content again, even reworded.";

static ARCHIVE_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-archive-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-archive-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_archive_guest.dylib"
    } else {
        "liberlkonig_archive_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

fn utc_point(y: i32, m: u8, d: u8, hh: u8, mm: u8, ss: u8) -> Inline<NsTAIInterval> {
    let epoch = hifitime::Epoch::maybe_from_gregorian_utc(y, m, d, hh, mm, ss, 0).unwrap();
    (epoch, epoch).try_to_inline().unwrap()
}

fn minimal_jpeg_with_exif() -> Vec<u8> {
    // SOI + APP1 (length 10: 2 len + "Exif\0\0" + 2 bytes) + EOI
    let mut b = vec![0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0x0A];
    b.extend_from_slice(b"Exif\0\0");
    b.extend_from_slice(&[0x49, 0x49, 0xFF, 0xD9]);
    b
}

fn minimal_jpeg_no_exif_larger() -> Vec<u8> {
    // Larger JPEG without EXIF (COM segment) — EXIF candidate must still win!
    let mut b = vec![0xFF, 0xD8, 0xFF, 0xFE, 0x00, 0x22];
    b.extend_from_slice(&[0x41u8; 32]);
    b.extend_from_slice(&[0xFF, 0xD9]);
    b
}

struct ArchiveFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    archive_source: Collection<SimpleArchive>,
    comb_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Archive,
    workspace_id: Id,
    guest: Arc<LoadedFaculty>,
}

impl ArchiveFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let (archive_source, comb_source) = storage
            .with_store(|store, signer, _| {
                let policy = private_policy(signer.verifying_key());
                let archive_source: Collection<SimpleArchive> = store
                    .collection("archive", policy.clone())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let comb_source: Collection<SimpleArchive> = store
                    .collection("memory-comb", policy)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok((archive_source, comb_source))
            })
            .unwrap();

        let scoped = storage.with_collections(BTreeMap::from([
            (ARCHIVE, archive_source.into()),
            (COMB, comb_source.into()),
        ]));
        let hosted = hosted_mcp::Archive::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xD4; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &ARCHIVE_IMAGE),
            &ARCHIVE_IMAGE,
        )
        .unwrap();

        let fx = Self {
            _dir: dir,
            storage: scoped,
            archive_source,
            comb_source,
            hosted,
            workspace_id: genid().id,
            guest,
        };
        // Seed modality & direction display names as importers do.
        fx.commit(faculties::blockdag::vocabulary_fragment());
        fx
    }

    fn commit(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.archive_source, fragment)?;
                writer.ensure_downstream(self.archive_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit(&self, fragment: Fragment) {
        self.storage
            .with_store(|store, signer, _| {
                store
                    .commit(self.archive_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(())
            })
            .unwrap();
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
                other => return Err(anyhow!("unexpected part from hosted {tool}: {other:?}")),
            }
            Ok(())
        };
        let payload = Bytes::from_source(serde_json::to_vec(args)?);
        self.hosted.call(tool, payload, &mut Out::new(&mut emit))?;
        Ok(rendered)
    }

    fn call_guest_roles(
        &self,
        symbol: &str,
        read_roles: BTreeSet<Id>,
        args: &Value,
    ) -> Result<Rendered> {
        let mut routes = BTreeMap::new();
        if read_roles.contains(&ARCHIVE) {
            routes.insert(ARCHIVE, self.archive_source.into());
        }
        let host = ScopedWorkspaceHost {
            workspace_id: self.workspace_id,
            allowed_roles: read_roles,
            allowed_write_roles: BTreeSet::new(),
            scoped_storage: self.storage.clone().with_collections(routes),
        };
        let mut rendered = Rendered {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut emit = |part| {
            match part {
                Part::Text { text } => rendered.text.push_str(&text),
                Part::Note { text } => rendered.notes.push(text),
                other => return Err(anyhow!("unexpected part from guest {symbol}: {other:?}")),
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
        self.call_guest_roles(symbol, BTreeSet::from([ARCHIVE]), args)
    }

    fn assert_parity(&self, tool: &str, symbol: &str, args: &Value) {
        let h = self.call_hosted(tool, args);
        let g = self.call_guest(symbol, args);
        match (h, g) {
            (Ok(hv), Ok(gv)) => {
                assert_eq!(gv.text, hv.text, "text mismatch for {tool} args={args}");
                assert_eq!(gv.notes, hv.notes, "notes mismatch for {tool} args={args}");
            }
            (Err(_), Err(_)) => {}
            (hr, gr) => {
                panic!("parity divergence for {tool} args={args}:\nhosted={hr:?}\nguest={gr:?}")
            }
        }
    }
}

#[test]
fn archive_show_parity_projections_blocks_prefixes_resolutions_exif_and_library() {
    let fx = ArchiveFixture::new();

    // 1. Seed 60 irrelevant noise blocks/projections in `55..` range to exercise OP_DOMAIN_IN_RANGE.
    let mut noise = Fragment::empty();
    for i in 1u16..=60 {
        let mut raw = [0x55u8; 16];
        raw[14..16].copy_from_slice(&i.to_be_bytes());
        let proj = Id::new(raw).unwrap();
        let text = noise.put::<UTF8String, _>(format!("noise-{i}"));
        let fact = entity! { _ @
            archive_schema::content_fact::modality: archive_schema::content_fact::modality::TEXT,
            archive_schema::content_fact::direction: archive_schema::content_fact::direction::IN,
            archive_schema::content_fact::payload: text,
        };
        let fact_id = fact.root().unwrap();
        noise += fact;
        let blk = entity! { _ @ archive_schema::block::holds: fact_id };
        let blk_id = blk.root().unwrap();
        noise += blk;
        noise += entity! { ExclusiveId::force_ref(&proj) @
            metadata::tag: &archive_schema::source_projection::KIND,
            archive_schema::source_projection::projects_to: blk_id,
        };
    }
    fx.commit(noise);

    // 2. Seed a rich projection with odd-nibble prefix `A5F1` and a rich block with EXIF preferred_resolution.
    let proj_odd = id_hex!("A5F10000111122223333444455556666");
    let block_zero = id_hex!("00001111222233334444555566667777");
    let model_id = genid().id;
    let ns_id = genid().id;
    let media_type_id = genid().id;
    let lib_file_id = id_hex!("0000AAAA222233334444555566667777");

    let mut frag = Fragment::empty();
    let jpeg_exif = frag.put::<RawBytes, _>(minimal_jpeg_with_exif());
    let jpeg_plain = frag.put::<RawBytes, _>(minimal_jpeg_no_exif_larger());
    let jpeg_sanitized = frag.put::<RawBytes, _>(b"sanitized-copy".to_vec());
    // Unstored missing resolution handle (must NOT poison Host via OP_TRY_GET_BLOB).
    let missing_res: Inline<Handle<RawBytes>> = Inline::new([0xEE; 32]);
    let img_ptr = frag.put::<UTF8String, _>("file-service://img-1".to_owned());
    let doc_name = frag.put::<UTF8String, _>("report.pdf".to_owned());
    let body_text = frag.put::<UTF8String, _>("Hello line 1\nHello line 2".to_owned());
    let media_label = frag.put::<UTF8String, _>("image/jpeg".to_owned());
    let model_label = frag.put::<UTF8String, _>("claude-opus".to_owned());
    let locator = frag.put::<UTF8String, _>("session/show-1".to_owned());
    let raw_author = frag.put::<UTF8String, _>("JP".to_owned());
    let raw_role = frag.put::<UTF8String, _>("user".to_owned());
    let raw_outcome = frag.put::<UTF8String, _>("end_turn".to_owned());
    let raw_rec = frag.put::<RawBytes, _>(b"{\"raw\":1}".to_vec());

    frag += entity! { ExclusiveId::force_ref(&media_type_id) @ metadata::name: media_label };
    frag += entity! { ExclusiveId::force_ref(&model_id) @ metadata::name: model_label };

    let text_fact = entity! { _ @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TEXT,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::IN,
        archive_schema::content_fact::payload: body_text,
    };
    let text_fact_id = text_fact.root().unwrap();
    frag += text_fact;

    let img_fact = entity! { _ @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::IMAGE,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::IN,
        archive_schema::content_fact::asset_pointer: img_ptr,
        archive_schema::content_fact::media_type: media_type_id,
        archive_schema::content_fact::asset_size: 42_u128,
        archive_schema::content_fact::resolved_to: jpeg_exif,
        archive_schema::content_fact::resolved_to: jpeg_plain,
        archive_schema::content_fact::resolved_to: jpeg_sanitized,
        archive_schema::content_fact::resolved_to: missing_res,
        archive_schema::content_fact::sanitized_to: jpeg_sanitized,
        archive_schema::content_fact::page_of: doc_name,
        archive_schema::content_fact::page: 3_u128,
    };
    let img_fact_id = img_fact.root().unwrap();
    frag += img_fact;

    frag += entity! { ExclusiveId::force_ref(&block_zero) @
        archive_schema::block::timestamp: utc_point(2026, 12, 22, 14, 0, 0),
        archive_schema::block::holds: text_fact_id,
        archive_schema::block::holds: img_fact_id,
    };
    frag += entity! { ExclusiveId::force_ref(&proj_odd) @
        metadata::tag: &archive_schema::source_projection::KIND,
        metadata::tag: archive_schema::source_projection::COMPACTION_SUMMARY,
        archive_schema::source_projection::source_namespace: ns_id,
        archive_schema::source_projection::source_locator: locator,
        archive_schema::source_projection::raw_author: raw_author,
        archive_schema::source_projection::raw_role: raw_role,
        archive_schema::source_projection::raw_outcome: raw_outcome,
        archive_schema::source_projection::generated_by: model_id,
        archive_schema::source_projection::raw_record: raw_rec,
        archive_schema::source_projection::resolution: jpeg_exif,
        archive_schema::source_projection::source_timestamp: utc_point(2026, 12, 22, 14, 0, 5),
        archive_schema::source_projection::projects_to: block_zero,
    };

    // Library file pointing at `jpeg_exif` (exercises `held_by_node: block_zero`).
    let lib_name = frag.put::<UTF8String, _>("photo.jpg".to_owned());
    let lib_origin = frag.put::<UTF8String, _>("msg-77".to_owned());
    let lib_gen = frag.put::<UTF8String, _>("gen-1".to_owned());
    frag += entity! { ExclusiveId::force_ref(&lib_file_id) @
        metadata::tag: &archive_schema::library_file::KIND,
        metadata::name: lib_name,
        archive_schema::source_projection::source_namespace: ns_id,
        archive_schema::source_projection::source_locator: locator,
        archive_schema::library_file::origin_message: lib_origin,
        archive_schema::library_file::generation: lib_gen,
        archive_schema::content_fact::asset_pointer: img_ptr,
        archive_schema::source_projection::source_timestamp: utc_point(2026, 12, 22, 14, 1, 0),
        archive_schema::content_fact::media_type: media_type_id,
        archive_schema::content_fact::blob: jpeg_exif,
    };
    fx.commit(frag);

    // 2b. Odd-length prefix boundary check (Pisib 17bbb379):
    // projection at padded lower endpoint `B3E000...000`, block at upper endpoint
    // `B3EFFF...FFF`, and a third matching ID `B3E555...555` appearing only in V.
    // `show` must prefer the projection over the block, ignore the V-only ID,
    // and match the upper-endpoint block when addressed directly by its own prefix!
    let proj_lo = id_hex!("B3E00000000000000000000000000000");
    let block_hi = id_hex!("B3EFFFFFFFFFFFFFFFFFFFFFFFFFFFFF");
    let v_only_mid = id_hex!("B3E55555555555555555555555555555");
    {
        let mut bf = Fragment::empty();
        let hi_txt = bf.put::<UTF8String, _>("Upper endpoint block text".to_owned());
        let hi_fact = entity! { _ @
            archive_schema::content_fact::modality: archive_schema::content_fact::modality::TEXT,
            archive_schema::content_fact::direction: archive_schema::content_fact::direction::IN,
            archive_schema::content_fact::payload: hi_txt,
        };
        let hi_fact_id = hi_fact.root().unwrap();
        bf += hi_fact;
        bf += entity! { ExclusiveId::force_ref(&block_hi) @
            archive_schema::block::timestamp: utc_point(2026, 12, 22, 15, 0, 0),
            archive_schema::block::holds: hi_fact_id,
        };
        bf += entity! { ExclusiveId::force_ref(&proj_lo) @
            metadata::tag: &archive_schema::source_projection::KIND,
            archive_schema::source_projection::source_namespace: v_only_mid,
            archive_schema::source_projection::projects_to: block_hi,
        };
        fx.commit(bf);
    }

    // Verify exact byte-for-byte parity across odd-nibble prefix, zero-lower-bound prefix,
    // lower/upper odd-prefix endpoints + V-only ID, exact 32-hex IDs, library file, and ambiguous prefix.
    fx.assert_parity("archive_show", SYM_SHOW, &json!({"id": "b3e"}));
    fx.assert_parity("archive_show", SYM_SHOW, &json!({"id": "b3ef"}));
    fx.assert_parity("archive_show", SYM_SHOW, &json!({"id": "b3e5"}));
    fx.assert_parity("archive_show", SYM_SHOW, &json!({"id": "a5f"}));
    fx.assert_parity("archive_show", SYM_SHOW, &json!({"id": format!("{proj_odd:x}")}));
    fx.assert_parity("archive_show", SYM_SHOW, &json!({"id": "0000111"}));
    fx.assert_parity("archive_show", SYM_SHOW, &json!({"id": format!("{block_zero:x}")}));
    fx.assert_parity("archive_show", SYM_SHOW, &json!({"id": format!("{lib_file_id:x}")}));
    fx.assert_parity("archive_show", SYM_SHOW, &json!({"id": "5555"}));
    fx.assert_parity("archive_show", SYM_SHOW, &json!({"id": "deadbeef"}));
}

#[test]
fn archive_thread_parity_full_tail_compact_locators_and_safety_withholding() {
    let fx = ArchiveFixture::new();
    let mut frag = Fragment::empty();

    let sess_loc = frag.put::<UTF8String, _>("session/conv-alpha".to_owned());
    let thread_loc = frag.put::<UTF8String, _>("thread/sub-beta".to_owned());
    let subagent_src = frag.put::<UTF8String, _>("subagent".to_owned());
    let detail_h = frag.put::<UTF8String, _>("subagent-meta".to_owned());
    let model_claude = frag.put::<UTF8String, _>("claude-opus-4-6".to_owned());
    let author_u = frag.put::<UTF8String, _>("user".to_owned());
    let author_a = frag.put::<UTF8String, _>("assistant".to_owned());

    // Node 1: user text
    let t1 = frag.put::<UTF8String, _>("Hello, please inspect the repo and run checks.".to_owned());
    let f1 = entity! { _ @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TEXT,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::IN,
        archive_schema::content_fact::payload: t1,
    };
    let f1_id = f1.root().unwrap();
    frag += f1;
    let b1 = entity! { _ @
        archive_schema::block::timestamp: utc_point(2026, 12, 22, 20, 0, 0),
        archive_schema::block::holds: f1_id,
    };
    let b1_id = b1.root().unwrap();
    frag += b1;

    // Node 2: thinking-only node (omitted in --compact and counted!)
    let t2 = frag.put::<UTF8String, _>("Private internal reasoning".to_owned());
    let f2 = entity! { _ @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::THINKING,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::OUT,
        archive_schema::content_fact::payload: t2,
    };
    let f2_id = f2.root().unwrap();
    frag += f2;
    let b2 = entity! { _ @
        archive_schema::block::previous: b1_id,
        archive_schema::block::timestamp: utc_point(2026, 12, 22, 20, 0, 5),
        archive_schema::block::holds: f2_id,
    };
    let b2_id = b2.root().unwrap();
    frag += b2;

    // Node 3: tool calls (array of nested function objects + string/object args!)
    let call_json = r#"[{"function":{"name":"read_file","arguments":{"z":1,"a":"hello\nworld"}}},{"name":"run_cmd","input":"ls -la"}]"#;
    let t3 = frag.put::<UTF8String, _>(call_json.to_owned());
    let f3 = entity! { _ @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TOOL_CALL,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::OUT,
        archive_schema::content_fact::payload: t3,
    };
    let f3_id = f3.root().unwrap();
    frag += f3;
    let b3 = entity! { _ @
        archive_schema::block::previous: b2_id,
        archive_schema::block::timestamp: utc_point(2026, 12, 22, 20, 0, 10),
        archive_schema::block::holds: f3_id,
    };
    let b3_id = b3.root().unwrap();
    frag += b3;

    // Node 4: long tool result (>200 bytes) + responds_to b3 + resident blob + unread blob
    let big_result = "R".repeat(320);
    let t4 = frag.put::<UTF8String, _>(big_result);
    let res_blob = frag.put::<RawBytes, _>(vec![1u8, 2, 3, 4, 5]);
    let missing_blob: Inline<Handle<RawBytes>> = Inline::new([0xDD; 32]);
    let f4a = entity! { _ @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TOOL_RESULT,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::IN,
        archive_schema::content_fact::payload: t4,
    };
    let f4a_id = f4a.root().unwrap();
    frag += f4a;
    let f4b = entity! { _ @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::IMAGE,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::IN,
        archive_schema::content_fact::blob: res_blob,
        archive_schema::content_fact::blob: missing_blob,
    };
    let f4b_id = f4b.root().unwrap();
    frag += f4b;
    let b4 = entity! { _ @
        archive_schema::block::previous: b3_id,
        archive_schema::block::responds_to: b3_id,
        archive_schema::block::timestamp: utc_point(2026, 12, 22, 20, 0, 15),
        archive_schema::block::holds: f4a_id,
        archive_schema::block::holds: f4b_id,
    };
    let b4_id = b4.root().unwrap();
    frag += b4;

    // Node 5: assistant answer
    let t5 = frag.put::<UTF8String, _>("All checks look clean.".to_owned());
    let f5 = entity! { _ @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TEXT,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::OUT,
        archive_schema::content_fact::payload: t5,
    };
    let f5_id = f5.root().unwrap();
    frag += f5;
    let b5 = entity! { _ @
        archive_schema::block::previous: b4_id,
        archive_schema::block::timestamp: utc_point(2026, 12, 22, 20, 0, 20),
        archive_schema::block::holds: f5_id,
    };
    let b5_id = b5.root().unwrap();
    frag += b5;

    // Receipts for session/conv-alpha: b5 is main leaf; plus two subagent receipts excluded from session/.
    let r_main = entity! { _ @
        metadata::tag: &archive_schema::source_projection::KIND,
        archive_schema::source_projection::source_locator: sess_loc,
        archive_schema::source_projection::raw_role: author_a,
        archive_schema::source_projection::raw_model: model_claude,
        archive_schema::source_projection::source_timestamp: utc_point(2026, 12, 22, 20, 0, 20),
        archive_schema::source_projection::projects_to: b5_id,
    };
    let r_main_id = r_main.root().unwrap();
    frag += r_main;

    // Subagent branch off b5 with newer timestamp — must be excluded by session/conv-alpha,
    // and selected by thread/sub-beta!
    let t_sub = frag.put::<UTF8String, _>("Subagent leaf text".to_owned());
    let f_sub = entity! { _ @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TEXT,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::OUT,
        archive_schema::content_fact::payload: t_sub,
    };
    let f_sub_id = f_sub.root().unwrap();
    frag += f_sub;
    let b_sub = entity! { _ @
        archive_schema::block::previous: b5_id,
        archive_schema::block::timestamp: utc_point(2026, 12, 22, 20, 5, 0),
        archive_schema::block::holds: f_sub_id,
    };
    let b_sub_id = b_sub.root().unwrap();
    frag += b_sub;
    frag += entity! { _ @
        metadata::tag: &archive_schema::source_projection::KIND,
        archive_schema::source_projection::source_locator: sess_loc,
        archive_schema::source_projection::source_thread: thread_loc,
        archive_schema::source_projection::raw_thread_source: subagent_src,
        archive_schema::source_projection::source_timestamp: utc_point(2026, 12, 22, 20, 5, 0),
        archive_schema::source_projection::projects_to: b_sub_id,
    };
    frag += entity! { _ @
        metadata::tag: &archive_schema::source_projection::KIND,
        archive_schema::source_projection::source_locator: sess_loc,
        archive_schema::source_projection::source_detail: detail_h,
        archive_schema::source_projection::source_timestamp: utc_point(2026, 12, 22, 20, 6, 0),
        archive_schema::source_projection::projects_to: b_sub_id,
    };

    // Safety-classifier stop branch: b_sens_in -> b_sens_out -> b_stop
    let t_in = frag.put::<UTF8String, _>("Sensitive prompt".to_owned());
    let f_in = entity! { _ @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TEXT,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::IN,
        archive_schema::content_fact::payload: t_in,
    };
    let f_in_id = f_in.root().unwrap();
    frag += f_in;
    let b_in = entity! { _ @
        archive_schema::block::timestamp: utc_point(2026, 12, 22, 21, 0, 0),
        archive_schema::block::holds: f_in_id,
    };
    let b_in_id = b_in.root().unwrap();
    frag += b_in;

    let t_out = frag.put::<UTF8String, _>("Partial stopped response".to_owned());
    let f_out = entity! { _ @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TEXT,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::OUT,
        archive_schema::content_fact::payload: t_out,
    };
    let f_out_id = f_out.root().unwrap();
    frag += f_out;
    let b_out = entity! { _ @
        archive_schema::block::previous: b_in_id,
        archive_schema::block::timestamp: utc_point(2026, 12, 22, 21, 0, 1),
        archive_schema::block::holds: f_out_id,
    };
    let b_out_id = b_out.root().unwrap();
    frag += b_out;
    frag += entity! { _ @
        metadata::tag: &archive_schema::source_projection::KIND,
        archive_schema::source_projection::raw_role: author_a,
        archive_schema::source_projection::raw_model: model_claude,
        archive_schema::source_projection::projects_to: b_out_id,
    };
    let t_stop = frag.put::<UTF8String, _>(CLASSIFIER_STOP_TEXT.to_owned());
    let f_stop = entity! { _ @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TEXT,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::IN,
        archive_schema::content_fact::payload: t_stop,
    };
    let f_stop_id = f_stop.root().unwrap();
    frag += f_stop;
    let b_stop = entity! { _ @
        archive_schema::block::previous: b_out_id,
        archive_schema::block::timestamp: utc_point(2026, 12, 22, 21, 0, 2),
        archive_schema::block::holds: f_stop_id,
    };
    let b_stop_id = b_stop.root().unwrap();
    frag += b_stop;
    frag += entity! { _ @
        metadata::tag: &archive_schema::source_projection::KIND,
        archive_schema::source_projection::raw_role: author_u,
        archive_schema::source_projection::projects_to: b_stop_id,
    };

    // Native v3 zooid contexts: ctx1 (b1 -> b2) continued by ctx2 (b3) for `zooid/alpha-local`.
    let z_name = frag.put::<UTF8String, _>("alpha-local".to_owned());
    let ctx1 = genid().id;
    let ctx2 = genid().id;
    frag += entity! { ExclusiveId::force_ref(&ctx1) @ v3::context::zooid: z_name };
    frag += entity! { ExclusiveId::force_ref(&ctx2) @
        v3::context::zooid: z_name,
        v3::context::continues: b2_id,
    };
    for (ctx, blk, sec) in [(ctx1, b1_id, 1u8), (ctx1, b2_id, 2u8), (ctx2, b3_id, 3u8)] {
        let w = entity! { _ @ v3::witness::projects_to: blk };
        let w_id = w.root().unwrap();
        frag += w;
        let occ = entity! { _ @
            v3::occurrence::of: w_id,
            v3::context::in_context: ctx,
            v3::witness::timestamp: utc_point(2026, 12, 22, 22, 0, sec),
        };
        frag += occ;
    }

    fx.commit(frag);

    // 1. Thread full, tail (truncated & complete), limit refusal, compact (default & tight budget).
    fx.assert_parity("archive_thread", SYM_THREAD, &json!({"id": format!("{r_main_id:x}")}));
    fx.assert_parity("archive_thread", SYM_THREAD, &json!({"id": format!("{b5_id:x}"), "tail": 2}));
    fx.assert_parity("archive_thread", SYM_THREAD, &json!({"id": format!("{b5_id:x}"), "tail": 10}));
    fx.assert_parity("archive_thread", SYM_THREAD, &json!({"id": format!("{b5_id:x}"), "limit": 2}));
    fx.assert_parity("archive_thread", SYM_THREAD, &json!({"id": format!("{b5_id:x}"), "compact": true}));
    fx.assert_parity(
        "archive_thread",
        SYM_THREAD,
        &json!({"id": format!("{b5_id:x}"), "compact": true, "max_bytes": 1024}),
    );

    // 2. Locators: session/ (excludes subagent), thread/ (selects subagent), zooid/ (v3 continuation).
    fx.assert_parity("archive_thread", SYM_THREAD, &json!({"id": "session/conv-alpha"}));
    fx.assert_parity("archive_thread", SYM_THREAD, &json!({"id": "thread/sub-beta", "tail": 2}));
    fx.assert_parity("archive_thread", SYM_THREAD, &json!({"id": "zooid/alpha-local", "compact": true}));
    fx.assert_parity("archive_thread", SYM_THREAD, &json!({"id": "zooid/missing-zooid"}));

    // 3. Safety-classifier withholding across undeclared, anthropic, typo, openai, and force=true.
    for args in [
        json!({"id": format!("{b_out_id:x}")}),
        json!({"id": format!("{b_out_id:x}"), "reader_provider": "anthropic"}),
        json!({"id": format!("{b_out_id:x}"), "reader_provider": "typo"}),
        json!({"id": format!("{b_out_id:x}"), "reader_provider": "openai"}),
        json!({"id": format!("{b_out_id:x}"), "force": true}),
    ] {
        fx.assert_parity("archive_show", SYM_SHOW, &args);
    }
    for args in [
        json!({"id": format!("{b_stop_id:x}")}),
        json!({"id": format!("{b_stop_id:x}"), "reader_provider": "google"}),
        json!({"id": format!("{b_stop_id:x}"), "compact": true}),
        json!({"id": format!("{b_stop_id:x}"), "compact": true, "reader_provider": "openai"}),
        json!({"id": format!("{b_stop_id:x}"), "compact": true, "force": true}),
    ] {
        fx.assert_parity("archive_thread", SYM_THREAD, &args);
    }
}

#[test]
fn archive_partial_cover_tolerance_invalid_args_and_role_scoping() {
    let fx = ArchiveFixture::new();
    let mut frag = Fragment::empty();
    let t = frag.put::<UTF8String, _>("Covered archive node".to_owned());
    let f = entity! { _ @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TEXT,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::IN,
        archive_schema::content_fact::payload: t,
    };
    let f_id = f.root().unwrap();
    frag += f;
    let b = entity! { _ @
        archive_schema::block::timestamp: utc_point(2026, 12, 22, 23, 0, 0),
        archive_schema::block::holds: f_id,
    };
    let b_id = b.root().unwrap();
    frag += b;
    fx.commit(frag);

    // Raw-commit an unmaintained foundation so Rank9 cover is partial.
    let mut extra = Fragment::empty();
    let et = extra.put::<UTF8String, _>("Unmaintained marker".to_owned());
    extra += entity! { _ @ metadata::name: et };
    fx.raw_commit(extra);

    // Tolerant reads succeed on covered node and emit unread-foundation notes!
    let show_guest = fx
        .call_guest(SYM_SHOW, &json!({"id": format!("{b_id:x}")}))
        .unwrap();
    assert!(show_guest.text.contains("Covered archive node"));
    assert!(!show_guest.notes.is_empty());

    let thread_guest = fx
        .call_guest(SYM_THREAD, &json!({"id": format!("{b_id:x}"), "compact": true}))
        .unwrap();
    assert!(thread_guest.text.contains("Covered archive node"));
    assert!(!thread_guest.notes.is_empty());

    // Invalid arguments & missing role refusals.
    assert!(fx.call_guest(SYM_SHOW, &json!({"id": "not-hex!"})).is_err());
    assert!(fx.call_guest(SYM_SHOW, &json!({"id": format!("{b_id:x}"), "extra": 1})).is_err());
    assert!(fx.call_guest(SYM_THREAD, &json!({"id": format!("{b_id:x}"), "limit": 0})).is_err());
    assert!(fx.call_guest(SYM_THREAD, &json!({"id": format!("{b_id:x}"), "tail": 0})).is_err());
    assert!(fx
        .call_guest(
            SYM_THREAD,
            &json!({"id": format!("{b_id:x}"), "compact": true, "tail": 2})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_THREAD,
            &json!({"id": format!("{b_id:x}"), "compact": true, "max_bytes": 512})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_THREAD,
            &json!({"id": format!("{b_id:x}"), "compact": false, "max_bytes": 2048})
        )
        .is_err());
    assert!(fx
        .call_guest_roles(SYM_SHOW, BTreeSet::new(), &json!({"id": format!("{b_id:x}")}))
        .is_err());
}

#[test]
fn archive_guest_compiles_via_default_rust_dep_kit_and_runs() {
    let mut fx = ArchiveFixture::new();
    let mut frag = Fragment::empty();
    let t = frag.put::<UTF8String, _>("Kit compiled archive node".to_owned());
    let f = entity! { _ @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TEXT,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::OUT,
        archive_schema::content_fact::payload: t,
    };
    let f_id = f.root().unwrap();
    frag += f;
    let b = entity! { _ @
        archive_schema::block::timestamp: utc_point(2026, 12, 23, 0, 0, 0),
        archive_schema::block::holds: f_id,
    };
    let b_id = b.root().unwrap();
    frag += b;
    fx.commit(frag);

    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("archive-kit");
    let rust_tc = RustToolchain::discover().expect("discover rustc toolchain");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let archive_src_dir = guests_dir.join("archive/src");
    let schemas_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let lib_src = std::fs::read_to_string(archive_src_dir.join("lib.rs")).unwrap();
    let blockdag_src = std::fs::read_to_string(schemas_dir.join("blockdag.rs")).unwrap();
    let v3_src = std::fs::read_to_string(schemas_dir.join("archive_v3.rs")).unwrap();

    let (h_lib, h_bd, h_v3) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_bd: Inline<Handle<UTF8String>> = store
                .put(blockdag_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_v3: Inline<Handle<UTF8String>> =
                store.put(v3_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_bd, h_v3))
        })
        .unwrap();

    let spec = RustBuildSpec {
        crate_root: "erlkonig_app/guests/archive/src/lib.rs",
        files: vec![
            RustSourceFile {
                path: "erlkonig_app/guests/archive/src/lib.rs",
                blob_handle: h_lib,
            },
            RustSourceFile {
                path: "faculties/src/schemas/blockdag.rs",
                blob_handle: h_bd,
            },
            RustSourceFile {
                path: "faculties/src/schemas/archive_v3.rs",
                blob_handle: h_v3,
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
            ("erlkonig_app/guests/archive/src/lib.rs", lib_src),
            ("faculties/src/schemas/blockdag.rs", blockdag_src),
            ("faculties/src/schemas/archive_v3.rs", v3_src),
        ],
        scratch.path(),
    )
    .expect("compile archive guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    fx.assert_parity("archive_list", SYM_LIST, &json!({"limit": 10}));
    fx.assert_parity("archive_show", SYM_SHOW, &json!({"id": format!("{b_id:x}")}));
    fx.assert_parity("archive_thread", SYM_THREAD, &json!({"id": format!("{b_id:x}")}));
    fx.assert_parity(
        "archive_thread",
        SYM_THREAD,
        &json!({"id": format!("{b_id:x}"), "compact": true}),
    );
}

#[test]
fn archive_list_matches_hosted_across_pagination_ties_withholding_and_library() {
    let fx = ArchiveFixture::new();

    // 72 timed projections (crossing HostRevAttrValueEntities's 64-row first page
    // to exercise keyset cursor continuation), mixing receipt-timed, block-only-timed,
    // same-timestamp ties, long snippet truncation (>120 chars), resident blob + external
    // asset pointers, and untimed fallback projections.
    let mut frag = Fragment::empty();
    let base_epoch =
        hifitime::Epoch::maybe_from_gregorian_utc(2026, 12, 20, 10, 0, 0, 0).unwrap();
    let long_body = format!("{}\nsecond line {}", "A".repeat(115), "B".repeat(30));
    let mut first_proj = None;
    for i in 0..72u64 {
        let b = genid();
        let f = genid();
        let p = genid();
        if first_proj.is_none() {
            first_proj = Some(p.id);
        }
        // Create explicit timestamp ties every 5th entry.
        let sec_offset = (i / 5) * 5;
        let ep = base_epoch + hifitime::Duration::from_seconds(sec_offset as f64);
        let iv: Inline<NsTAIInterval> = (ep, ep).try_to_inline().unwrap();
        let body = if i == 71 {
            long_body.clone()
        } else {
            format!("turn #{i} payload")
        };
        frag += entity! { &f @
            archive_schema::content_fact::payload: body.as_str(),
        };
        if i == 70 {
            let blob_bytes: Bytes = b"inline-blob-bytes".as_slice().into();
            let blob_handle: Inline<Handle<RawBytes>> = blob_bytes.to_blob().get_handle();
            let f_blob = genid();
            frag += entity! { &f_blob @
                archive_schema::content_fact::blob: blob_handle,
                archive_schema::content_fact::asset_pointer: "s3://bucket/item-70",
            };
            frag += entity! { &b @ archive_schema::block::holds: &f_blob };
        }
        if i % 2 == 0 {
            // Receipt-timed projection.
            frag += entity! { &b @ archive_schema::block::holds: &f };
            frag += entity! { &p @
                metadata::tag: archive_schema::source_projection::KIND,
                archive_schema::source_projection::projects_to: &b,
                archive_schema::source_projection::source_timestamp: iv,
                archive_schema::source_projection::raw_author: "sol",
                archive_schema::source_projection::raw_role: "assistant",
            };
        } else {
            // Block-only-timed projection (no source_timestamp on receipt).
            frag += entity! { &b @
                archive_schema::block::holds: &f,
                archive_schema::block::timestamp: iv,
            };
            frag += entity! { &p @
                metadata::tag: archive_schema::source_projection::KIND,
                archive_schema::source_projection::projects_to: &b,
                archive_schema::source_projection::raw_model: "inkling-mini",
            };
        }
    }

    // Add 2 untimed projections (must sort after timed projections, descending by id).
    for label in ["untimed-a", "untimed-b"] {
        let b = genid();
        let f = genid();
        let p = genid();
        frag += entity! { &f @ archive_schema::content_fact::payload: label };
        frag += entity! { &b @ archive_schema::block::holds: &f };
        frag += entity! { &p @
            metadata::tag: archive_schema::source_projection::KIND,
            archive_schema::source_projection::projects_to: &b,
        };
    }

    // Add a safety-classifier-stopped projection at the newest timestamp so
    // withholding in archive_list snippets is verified across all providers:
    // `withheld_b` (OUT) is followed by `stop_b` (IN, CLASSIFIER_STOP_TEXT).
    let withheld_b = genid();
    let withheld_f = genid();
    let withheld_p = genid();
    let stop_b = genid();
    let stop_f = genid();
    let newest_ep = base_epoch + hifitime::Duration::from_seconds(10_000.0);
    let newest_iv: Inline<NsTAIInterval> = (newest_ep, newest_ep).try_to_inline().unwrap();
    let stop_ep = base_epoch + hifitime::Duration::from_seconds(10_001.0);
    let stop_iv: Inline<NsTAIInterval> = (stop_ep, stop_ep).try_to_inline().unwrap();
    frag += entity! { &withheld_f @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TEXT,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::OUT,
        archive_schema::content_fact::payload: "sensitive withheld line",
    };
    frag += entity! { &withheld_b @
        archive_schema::block::holds: &withheld_f,
        archive_schema::block::timestamp: newest_iv,
    };
    frag += entity! { &withheld_p @
        metadata::tag: archive_schema::source_projection::KIND,
        archive_schema::source_projection::projects_to: &withheld_b,
        archive_schema::source_projection::source_timestamp: newest_iv,
        archive_schema::source_projection::raw_role: "assistant",
    };
    frag += entity! { &stop_f @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TEXT,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::IN,
        archive_schema::content_fact::payload: CLASSIFIER_STOP_TEXT,
    };
    frag += entity! { &stop_b @
        archive_schema::block::previous: &withheld_b,
        archive_schema::block::holds: &stop_f,
        archive_schema::block::timestamp: stop_iv,
    };

    // Add 4 library files (2 sharing a conversation, 1 in another, 1 without conversation).
    let mt_png = genid();
    frag += entity! { &mt_png @ metadata::name: "image/png" };
    for (conv, name, secs) in [
        (Some("session/conv-b"), "b-early.png", 200.0),
        (Some("session/conv-a"), "a-second.png", 300.0),
        (Some("session/conv-a"), "a-first.png", 100.0),
        (None, "orphan.png", 50.0),
    ] {
        let lf = genid();
        let ep = base_epoch + hifitime::Duration::from_seconds(secs);
        let iv: Inline<NsTAIInterval> = (ep, ep).try_to_inline().unwrap();
        frag += entity! { &lf @
            metadata::tag: archive_schema::library_file::KIND,
            metadata::name: name,
            archive_schema::source_projection::source_timestamp: iv,
            archive_schema::content_fact::media_type: &mt_png,
        };
        if let Some(loc) = conv {
            frag += entity! { &lf @ archive_schema::source_projection::source_locator: loc };
        }
    }

    fx.commit(frag);

    // 1. Default limit (50), zero limit (unlimited), small limit, exact timed count (73 + 2 untimed),
    //    exact total (75), and multi-page limit (80 > 75).
    for args in [
        json!({}),
        json!({"limit": 0}),
        json!({"limit": 5}),
        json!({"limit": 64}),
        json!({"limit": 73}),
        json!({"limit": 75}),
        json!({"limit": 80}),
    ] {
        fx.assert_parity("archive_list", SYM_LIST, &args);
    }
    let rendered_default = fx.call_guest(SYM_LIST, &json!({})).unwrap();
    assert!(
        rendered_default.text.contains("(showing newest 50 archive projection(s); more exist"),
        "{}",
        rendered_default.text
    );
    let rendered_timed_only = fx.call_guest(SYM_LIST, &json!({"limit": 73})).unwrap();
    assert!(
        rendered_timed_only.text.contains("(showing newest 73 archive projection(s); more exist"),
        "73 timed + 2 untimed at limit=73 must warn without rendering untimed: {}",
        rendered_timed_only.text
    );
    assert!(!rendered_timed_only.text.contains("untimed-a"));
    let rendered_exact = fx.call_guest(SYM_LIST, &json!({"limit": 75})).unwrap();
    assert!(!rendered_exact.text.contains("(showing newest "), "{}", rendered_exact.text);
    assert_eq!(rendered_exact.text.lines().count(), 75, "72 timed + 1 withheld + 2 untimed");
    let rendered_zero = fx.call_guest(SYM_LIST, &json!({"limit": 0})).unwrap();
    assert_eq!(rendered_zero.text, rendered_exact.text, "limit=0 must return all 75 projections");
    let rendered = fx.call_guest(SYM_LIST, &json!({"limit": 80})).unwrap();
    assert_eq!(rendered.text, rendered_exact.text);
    assert!(rendered.text.contains("..."), "long snippet should truncate at 120 chars");
    assert!(rendered.text.contains("untimed-a"));
    assert!(rendered.text.contains("untimed-b"));

    // 2. Safety-classifier withholding across reader_provider variants.
    let args_def = json!({"limit": 3});
    fx.assert_parity("archive_list", SYM_LIST, &args_def);
    assert!(!fx.call_guest(SYM_LIST, &args_def).unwrap().text.contains("sensitive withheld line"));

    let args_anth = json!({"limit": 3, "reader_provider": "anthropic"});
    fx.assert_parity("archive_list", SYM_LIST, &args_anth);
    assert!(!fx.call_guest(SYM_LIST, &args_anth).unwrap().text.contains("sensitive withheld line"));

    let args_google = json!({"limit": 3, "reader_provider": "google"});
    fx.assert_parity("archive_list", SYM_LIST, &args_google);
    assert!(fx.call_guest(SYM_LIST, &args_google).unwrap().text.contains("sensitive withheld line"));

    let args_openai = json!({"limit": 3, "reader_provider": "openai"});
    fx.assert_parity("archive_list", SYM_LIST, &args_openai);
    assert!(fx.call_guest(SYM_LIST, &args_openai).unwrap().text.contains("sensitive withheld line"));

    // 3. Library file listing (truncated footer, full, zero).
    let args_lib2 = json!({"library": true, "limit": 2});
    fx.assert_parity("archive_list", SYM_LIST, &args_lib2);
    let lib_trunc = fx.call_guest(SYM_LIST, &args_lib2).unwrap();
    assert!(lib_trunc.text.contains("2 of 4 library files"));
    assert!(lib_trunc.text.contains("<no conversation>"));

    let args_lib10 = json!({"library": true, "limit": 10});
    fx.assert_parity("archive_list", SYM_LIST, &args_lib10);
    let lib_all = fx.call_guest(SYM_LIST, &args_lib10).unwrap();
    assert!(!lib_all.text.contains("of 4 library files"));
    assert_eq!(lib_all.text.lines().count(), 4);

    let args_lib0 = json!({"library": true, "limit": 0});
    fx.assert_parity("archive_list", SYM_LIST, &args_lib0);
    let lib_zero = fx.call_guest(SYM_LIST, &args_lib0).unwrap();
    assert_eq!(
        lib_zero.text, lib_all.text,
        "library limit=0 must return all 4 library files with no truncation footer"
    );

    // 4. Invalid arguments refused on both hosted and guest.
    for bad in [json!({"limit": -1}), json!({"bogus": true})] {
        fx.assert_parity("archive_list", SYM_LIST, &bad);
        assert!(fx.call_guest(SYM_LIST, &bad).is_err(), "expected err for {bad}");
    }
}


#[test]
fn archive_replay_matches_hosted_across_batches_ties_withholding_and_out_rejection() {
    let fx_hosted = ArchiveFixture::new();
    let fx_guest = ArchiveFixture::new();

    // Seed identical multi-block timeline (including equal-timestamp split,
    // non-TEXT tool-call-only block filtered when with_tools=false, and a
    // classifier-stopped block) into both isolated fixtures so cursor advances
    // can be compared step by step byte-for-byte.
    let base_epoch =
        hifitime::Epoch::maybe_from_gregorian_utc(2026, 12, 20, 12, 0, 0, 0).unwrap();
    let t1 = (base_epoch + hifitime::Duration::from_seconds(10.0), base_epoch + hifitime::Duration::from_seconds(10.0))
        .try_to_inline()
        .unwrap();
    let t2 = (base_epoch + hifitime::Duration::from_seconds(20.0), base_epoch + hifitime::Duration::from_seconds(20.0))
        .try_to_inline()
        .unwrap();
    let t3 = (base_epoch + hifitime::Duration::from_seconds(30.0), base_epoch + hifitime::Duration::from_seconds(30.0))
        .try_to_inline()
        .unwrap();
    let t4 = (base_epoch + hifitime::Duration::from_seconds(31.0), base_epoch + hifitime::Duration::from_seconds(31.0))
        .try_to_inline()
        .unwrap();

    let mut seed = Fragment::empty();
    let f1 = genid();
    let b1 = genid();
    seed += entity! { &f1 @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TEXT,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::IN,
        archive_schema::content_fact::payload: "first replay message",
    };
    seed += entity! { &b1 @
        metadata::tag: &archive_schema::block::KIND,
        archive_schema::block::timestamp: t1,
        archive_schema::block::holds: &f1,
    };

    // Equal-timestamp sibling b2 at t1 (follows b1 causally) -> split across limit=1 batches!
    let f2 = genid();
    let b2 = genid();
    seed += entity! { &f2 @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TEXT,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::OUT,
        archive_schema::content_fact::payload: "second equal-timestamp message",
    };
    seed += entity! { &b2 @
        metadata::tag: &archive_schema::block::KIND,
        archive_schema::block::previous: &b1,
        archive_schema::block::timestamp: t1,
        archive_schema::block::holds: &f2,
    };

    // Non-TEXT tool-call-only block at t2 (skipped when with_tools=false, included when true).
    let f_tool = genid();
    let b_tool = genid();
    seed += entity! { &f_tool @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TOOL_CALL,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::OUT,
        archive_schema::content_fact::payload: "{\"name\":\"ping\",\"arguments\":{}}",
    };
    seed += entity! { &b_tool @
        metadata::tag: &archive_schema::block::KIND,
        archive_schema::block::previous: &b2,
        archive_schema::block::timestamp: t2,
        archive_schema::block::holds: &f_tool,
    };

    // Classifier-stopped OUT block at t3 followed by stop IN block at t4.
    let f_w = genid();
    let b_w = genid();
    seed += entity! { &f_w @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TEXT,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::OUT,
        archive_schema::content_fact::payload: "secret stopped replay line",
    };
    seed += entity! { &b_w @
        metadata::tag: &archive_schema::block::KIND,
        archive_schema::block::previous: &b_tool,
        archive_schema::block::timestamp: t3,
        archive_schema::block::holds: &f_w,
    };
    let f_s = genid();
    let b_s = genid();
    seed += entity! { &f_s @
        archive_schema::content_fact::modality: archive_schema::content_fact::modality::TEXT,
        archive_schema::content_fact::direction: archive_schema::content_fact::direction::IN,
        archive_schema::content_fact::payload: CLASSIFIER_STOP_TEXT,
    };
    seed += entity! { &b_s @
        metadata::tag: &archive_schema::block::KIND,
        archive_schema::block::previous: &b_w,
        archive_schema::block::timestamp: t4,
        archive_schema::block::holds: &f_s,
    };

    fx_hosted.commit(seed.clone());
    fx_guest.commit(seed);

    let call_guest_replay = |fx: &ArchiveFixture, args: &Value| -> Result<Rendered> {
        let host = ScopedWorkspaceHost {
            workspace_id: fx.workspace_id,
            allowed_roles: BTreeSet::from([ARCHIVE, COMB]),
            allowed_write_roles: BTreeSet::from([COMB]),
            scoped_storage: fx.storage.clone().with_collections(BTreeMap::from([
                (ARCHIVE, fx.archive_source.into()),
                (COMB, fx.comb_source.into()),
            ])),
        };
        let mut rendered = Rendered {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut emit = |part: Part| {
            match part {
                Part::Text { text } => rendered.text.push_str(&text),
                Part::Note { text } => rendered.notes.push(text),
                _ => {}
            }
            Ok(())
        };
        host_abi::invoke_host_bytes(
            &fx.guest,
            SYM_REPLAY,
            &host,
            args.as_object().unwrap(),
            &mut Out::new(&mut emit),
        )?;
        Ok(rendered)
    };

    // 1. No active cursor yet -> both error.
    let no_cur = json!({"persona": "sol", "limit": 1});
    assert!(fx_hosted.call_hosted("archive_replay", &no_cur).is_err());
    assert!(call_guest_replay(&fx_guest, &no_cur).is_err());

    // Start replay cursor identically on both fixtures via hosted archive_replay_start.
    let start_args = json!({"persona": "sol", "from": "2026-12-20T12:00:00"});
    fx_hosted.call_hosted("archive_replay_start", &start_args).unwrap();
    fx_guest.call_hosted("archive_replay_start", &start_args).unwrap();

    // 2. Rejected Out on guest MUST fail BEFORE advancing cursor (retry then succeeds with b1!).
    let host_reject = ScopedWorkspaceHost {
        workspace_id: fx_guest.workspace_id,
        allowed_roles: BTreeSet::from([ARCHIVE, COMB]),
        allowed_write_roles: BTreeSet::from([COMB]),
        scoped_storage: fx_guest.storage.clone().with_collections(BTreeMap::from([
            (ARCHIVE, fx_guest.archive_source.into()),
            (COMB, fx_guest.comb_source.into()),
        ])),
    };
    let mut reject_emit = |_part: Part| -> Result<()> { Err(anyhow!("output budget exceeded")) };
    let reject_res = host_abi::invoke_host_bytes(
        &fx_guest.guest,
        SYM_REPLAY,
        &host_reject,
        json!({"persona": "sol", "limit": 1}).as_object().unwrap(),
        &mut Out::new(&mut reject_emit),
    );
    assert!(reject_res.is_err(), "rejected Out must fail archive_replay");

    // 3. Step through equal-timestamp split (b1 then b2), skipping b_tool, hitting withheld b_w,
    //    then b_s, then EOF — verifying byte-for-byte parity on every step!
    for args in [
        json!({"persona": "sol", "limit": 1}),
        json!({"persona": "sol", "limit": 1}),
        json!({"persona": "sol", "limit": 1, "reader_provider": "anthropic"}),
        json!({"persona": "sol", "limit": 2}),
        json!({"persona": "sol", "limit": 2}),
    ] {
        let h = fx_hosted.call_hosted("archive_replay", &args).unwrap();
        let g = call_guest_replay(&fx_guest, &args).unwrap();
        assert_eq!(g.text, h.text, "replay mismatch for args={args}");
        assert_eq!(g.notes, h.notes, "replay notes mismatch for args={args}");
    }

    // 4. Separate persona with `with_tools: true` + `reader_provider: "google"` sees tool block and unwithheld line.
    let start_t = json!({"persona": "sol-tools", "from": "2026-12-20T12:00:00"});
    fx_hosted.call_hosted("archive_replay_start", &start_t).unwrap();
    fx_guest.call_hosted("archive_replay_start", &start_t).unwrap();
    let args_all = json!({"persona": "sol-tools", "limit": 10, "with_tools": true, "reader_provider": "google"});
    let h = fx_hosted.call_hosted("archive_replay", &args_all).unwrap();
    let g = call_guest_replay(&fx_guest, &args_all).unwrap();
    assert_eq!(g.text, h.text);
    assert!(g.text.contains("ping"));
    assert!(g.text.contains("secret stopped replay line"));
    assert!(g.text.contains("nothing remains"));

    // 5. Invalid args refused on both.
    for bad in [
        json!({"persona": "", "limit": 1}),
        json!({"persona": "sol", "limit": 0}),
        json!({"persona": "sol", "bogus": true}),
    ] {
        assert!(fx_hosted.call_hosted("archive_replay", &bad).is_err());
        assert!(call_guest_replay(&fx_guest, &bad).is_err());
    }
}
