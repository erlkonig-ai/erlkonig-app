//! Core pure-pile Memory journal tools (`memory_raw`, `memory_meta`,
//! `memory_create`, `memory_correct`, `memory_respan`,
//! `memory_respan_instants`, `memory_respan_seams`, `memory_tag`,
//! `memory_list`, `memory_check`, `memory_density`, `memory_provenance`,
//! `memory_consolidate`, `memory_replay`) as a native Rust guest
//! (`guests/memory`), verified byte-for-byte against hosted
//! `faculties::memory::mcp::Memory`, including:
//! - empty journal diagnostics (`memory_tag`, `memory_list`, `memory_check`, `memory_density`),
//! - `memory_create` with explicit TAI/offset/short ranges, built-in (`finding`)
//!   and custom tags, active Relations `persona` attribution (`archive::author`),
//!   hard `[...](memory:<hex>)` references, and optional `image_file_id` from
//!   both Files entity and single-file import IDs,
//! - `memory_raw` exact UTF-8 bytes including trailing whitespace/newlines,
//! - `memory_meta` by prefix and `from..to` range with Relations `written_by`
//!   (and graceful hex fallback when Relations is absent), `references`/
//!   `referenced_by`, `supersedes`/`superseded_by`, and optional Archive
//!   projection metadata (`projects_to`, `raw_author`, `source_locator`),
//! - `memory_respan` preserving tags, `written_at`, and references while
//!   standing the old coordinates aside in temporal diagnostics,
//! - `memory_correct` replace (with `persona`), withdraw, restore, correcting
//!   through a replacement to its original, and settling concurrent conflicts,
//! - `memory_tag` counts + filtered entries + non-fatal missing tag blob,
//! - `memory_list` containment outline & grain layer, `memory_check` gap sweep,
//!   and `memory_density` BUSHY/coarse/balanced classification,
//! - tolerant partial-cover reads and link-free writes vs strict complete-view
//!   refusals on `memory_respan`/`memory_correct`, read-only pin enforcement,
//!   argument/role refusals, and default `RustDepKit` compilation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::mcp::{Bytes, Faculty};
use faculties::memory::{self, mcp as hosted_mcp, ChunkDraft, ChunkDraftContent};
use faculties::out::{Out, Part};
use faculties::relations::{operations::Relations as RelationsOps, ProfileInput};
use faculties::schemas::blockdag::{
    source_projection, DEFAULT_SCOPE_ID as ARCHIVE,
};
use faculties::schemas::cognition::DEFAULT_SCOPE_ID as COGNITION;
use faculties::schemas::files::{file as file_attrs, DEFAULT_SCOPE_ID as FILES, KIND_FILE, KIND_IMPORT};
use faculties::schemas::memory::{
    correction, ctx, DEFAULT_COMB_SCOPE_ID as COMB, DEFAULT_SCOPE_ID as MEMORY, KIND_CHUNK_ID, KIND_CORRECTION,
};
use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS;
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::{RawBytes, SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::NsTAIInterval;
use triblespace::prelude::{genid, Fragment, Id, Inline, TryToInline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_RAW: &str = "erlkonig_memory_raw";
const SYM_META: &str = "erlkonig_memory_meta";
const SYM_CREATE: &str = "erlkonig_memory_create";
const SYM_CORRECT: &str = "erlkonig_memory_correct";
const SYM_RESPAN: &str = "erlkonig_memory_respan";
const SYM_RESPAN_INSTANTS: &str = "erlkonig_memory_respan_instants";
const SYM_RESPAN_SEAMS: &str = "erlkonig_memory_respan_seams";
const SYM_TAG: &str = "erlkonig_memory_tag";
const SYM_LIST: &str = "erlkonig_memory_list";
const SYM_CHECK: &str = "erlkonig_memory_check";
const SYM_DENSITY: &str = "erlkonig_memory_density";
const SYM_PROVENANCE: &str = "erlkonig_memory_provenance";
const SYM_CONSOLIDATE: &str = "erlkonig_memory_consolidate";
const SYM_REPLAY: &str = "erlkonig_memory_replay";

/// Build the `erlkonig-memory-guest` cdylib once per test binary.
static MEMORY_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-memory-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-memory-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_memory_guest.dylib"
    } else {
        "liberlkonig_memory_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

fn tai_point(y: i32, m: u8, d: u8, hh: u8, mm: u8, ss: u8) -> Inline<NsTAIInterval> {
    let epoch = hifitime::Epoch::maybe_from_gregorian_tai(y, m, d, hh, mm, ss, 0).unwrap();
    let ns = epoch.to_tai_duration().total_nanoseconds();
    (ns, ns).try_to_inline().unwrap()
}

struct MemoryFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    memory_source: Collection<SimpleArchive>,
    relations_source: Collection<SimpleArchive>,
    files_source: Collection<SimpleArchive>,
    archive_source: Collection<SimpleArchive>,
    cognition_source: Collection<SimpleArchive>,
    comb_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Memory,
    relations: RelationsOps,
    workspace_id: Id,
    guest: Arc<LoadedFaculty>,
}

impl MemoryFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let (memory_source, relations_source, files_source, archive_source, cognition_source, comb_source) = storage
            .with_store(|store, signer, _| {
                let policy = private_policy(signer.verifying_key());
                let memory_source: Collection<SimpleArchive> = store
                    .collection("memory", policy.clone())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let relations_source: Collection<SimpleArchive> = store
                    .collection("relations", policy.clone())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let files_source: Collection<SimpleArchive> = store
                    .collection("files", policy.clone())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let archive_source: Collection<SimpleArchive> = store
                    .collection("archive", policy.clone())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let cognition_source: Collection<SimpleArchive> = store
                    .collection("cognition", policy.clone())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let comb_source: Collection<SimpleArchive> = store
                    .collection("memory-comb", policy)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok((
                    memory_source,
                    relations_source,
                    files_source,
                    archive_source,
                    cognition_source,
                    comb_source,
                ))
            })
            .unwrap();

        let scoped = storage.with_collections(BTreeMap::from([
            (MEMORY, memory_source.into()),
            (RELATIONS, relations_source.into()),
            (FILES, files_source.into()),
            (ARCHIVE, archive_source.into()),
            (COGNITION, cognition_source.into()),
            (COMB, comb_source.into()),
        ]));
        let hosted = hosted_mcp::Memory::with_storage(scoped.clone());
        let relations = RelationsOps::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xB5; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &MEMORY_IMAGE),
            &MEMORY_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: scoped,
            memory_source,
            relations_source,
            files_source,
            archive_source,
            cognition_source,
            comb_source,
            hosted,
            relations,
            workspace_id: genid().id,
            guest,
        }
    }

    fn commit_to(&self, col: Collection<SimpleArchive>, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(col, fragment)?;
                writer.ensure_downstream(col)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit(&self, collection: Collection<SimpleArchive>, fragment: Fragment) {
        self.storage
            .with_store(|store, signer, _| {
                store
                    .commit(collection, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(())
            })
            .unwrap();
    }

    fn add_person(&self, label: &str) -> Id {
        self.relations
            .add(
                ProfileInput {
                    label: label.to_owned(),
                    ..Default::default()
                },
                None,
                &[],
            )
            .unwrap()
            .person
    }

    fn add_file_and_import(&self, bytes: &[u8]) -> (Id, Id) {
        let mut frag = Fragment::empty();
        let content_h = frag.put::<RawBytes, _>(bytes.to_vec());
        let name_h = frag.put::<UTF8String, _>("still.png".to_owned());
        let file_core = entity! { _ @
            metadata::tag: &KIND_FILE,
            file_attrs::name: name_h,
            file_attrs::content: content_h,
        };
        let file_id = file_core.root().unwrap();
        frag += file_core;
        let import_core = entity! { _ @
            metadata::tag: &KIND_IMPORT,
            file_attrs::root: &file_id,
        };
        let import_id = import_core.root().unwrap();
        frag += import_core;
        self.commit_to(self.files_source, frag);
        (file_id, import_id)
    }

    fn call_guest_roles(
        &self,
        symbol: &str,
        read_roles: BTreeSet<Id>,
        writable: bool,
        args: &Value,
    ) -> Result<Rendered> {
        let host = self.guest_host(symbol, read_roles, writable);
        self.render_guest(symbol, args, &host)
    }

    fn guest_host(
        &self,
        symbol: &str,
        read_roles: BTreeSet<Id>,
        writable: bool,
    ) -> ScopedWorkspaceHost {
        let mut routes = BTreeMap::new();
        if read_roles.contains(&MEMORY) {
            routes.insert(MEMORY, self.memory_source.into());
        }
        if read_roles.contains(&RELATIONS) {
            routes.insert(RELATIONS, self.relations_source.into());
        }
        if read_roles.contains(&FILES) {
            routes.insert(FILES, self.files_source.into());
        }
        if read_roles.contains(&ARCHIVE) {
            routes.insert(ARCHIVE, self.archive_source.into());
        }
        if read_roles.contains(&COGNITION) {
            routes.insert(COGNITION, self.cognition_source.into());
        }
        if read_roles.contains(&COMB) {
            routes.insert(COMB, self.comb_source.into());
        }
        ScopedWorkspaceHost {
            workspace_id: self.workspace_id,
            allowed_roles: read_roles,
            allowed_write_roles: if writable {
                match symbol {
                    SYM_REPLAY => BTreeSet::from([COMB]),
                    SYM_CONSOLIDATE => BTreeSet::from([MEMORY, COMB]),
                    _ => BTreeSet::from([MEMORY]),
                }
            } else {
                BTreeSet::new()
            },
            scoped_storage: self.storage.clone().with_collections(routes),
        }
    }

    fn render_guest(
        &self,
        symbol: &str,
        args: &Value,
        host: &ScopedWorkspaceHost,
    ) -> Result<Rendered> {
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
            &self.guest,
            symbol,
            host,
            args.as_object().unwrap(),
            &mut Out::new(&mut emit),
        )?;
        Ok(rendered)
    }

    fn call_guest(&self, symbol: &str, writable: bool, args: &Value) -> Result<Rendered> {
        self.call_guest_roles(
            symbol,
            match symbol {
                SYM_PROVENANCE => BTreeSet::from([MEMORY, COGNITION, ARCHIVE]),
                SYM_CONSOLIDATE | SYM_REPLAY => BTreeSet::from([MEMORY, COMB]),
                _ => BTreeSet::from([MEMORY, RELATIONS, FILES, ARCHIVE]),
            },
            writable,
            args,
        )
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
                other => panic!("unexpected part: {other:?}"),
            }
            Ok(())
        };
        self.hosted.call(
            tool,
            Bytes::from(serde_json::to_vec(args)?),
            &mut Out::new(&mut emit),
        )?;
        Ok(rendered)
    }

    fn assert_parity(&self, tool: &str, symbol: &str, args: &Value) -> Rendered {
        let hosted = self
            .call_hosted(tool, args)
            .unwrap_or_else(|e| panic!("hosted {tool}({args}) failed: {e:?}"));
        let guest = self
            .call_guest(symbol, false, args)
            .unwrap_or_else(|e| panic!("guest {symbol}({args}) failed: {e:?}"));
        assert_eq!(
            guest.text, hosted.text,
            "byte-for-byte mismatch for {tool}({args})"
        );
        assert_eq!(
            guest.notes, hosted.notes,
            "notes mismatch for {tool}({args})"
        );
        guest
    }
}

fn parse_created_id(output: &str) -> String {
    output
        .lines()
        .find_map(|line| line.strip_prefix("id: "))
        .expect("id: <hex>")
        .trim()
        .to_owned()
}

#[test]
fn memory_guest_matches_hosted_across_all_nine_pure_pile_tools() {
    let fx = MemoryFixture::new();
    let _fern = fx.add_person("Fern");
    let moss = fx.add_person("Moss");
    fx.relations.retire(&format!("{moss:x}")).unwrap();
    let (file_id, import_id) = fx.add_file_and_import(b"\x89PNG\r\n\x1a\ntest-bytes");

    // Empty journal parity.
    fx.assert_parity("memory_tag", SYM_TAG, &json!({}));
    fx.assert_parity("memory_tag", SYM_TAG, &json!({"tag": "missing"}));
    fx.assert_parity("memory_list", SYM_LIST, &json!({}));
    fx.assert_parity("memory_check", SYM_CHECK, &json!({"grain": "1h"}));
    fx.assert_parity("memory_density", SYM_DENSITY, &json!({}));

    // Retired persona refused on write (include_retired = false).
    assert!(fx
        .call_guest(
            SYM_CREATE,
            true,
            &json!({"summary": "By retired persona", "persona": "Moss"})
        )
        .is_err());

    // Create base chunk via guest (with built-in `finding` + custom `journal` tags + persona + exact whitespace).
    let created1 = fx
        .call_guest(
            SYM_CREATE,
            true,
            &json!({
                "summary": "First morning note with trailing space  \nsecond line",
                "range": "2026-12-20T08:00:00..2026-12-20T09:00:00",
                "tags": ["finding", "Journal"],
                "persona": "Fern"
            }),
        )
        .unwrap();
    let id1 = parse_created_id(&created1.text);
    assert!(created1
        .text
        .starts_with("range: 2026-12-20T08:00:00..2026-12-20T09:00:00\n"));

    // Verify `memory_raw` preserves exact trailing spaces and newlines byte-for-byte.
    let raw1 = fx.assert_parity("memory_raw", SYM_RAW, &json!({"id": id1}));
    assert_eq!(
        raw1.text,
        "First morning note with trailing space  \nsecond line"
    );

    // Create second chunk via guest with hard reference + written-stamp offset + Files image_file_id.
    let created2 = fx
        .call_guest(
            SYM_CREATE,
            true,
            &json!({
                "summary": format!("Following up on [morning](memory:{}) with picture.", &id1[..10]),
                "range": "2026-12-20 11:00+01:00..2026-12-20 12:00+01:00",
                "tags": ["journal"],
                "persona": "Fern",
                "image_file_id": format!("{file_id:x}")
            }),
        )
        .unwrap();
    let id2 = parse_created_id(&created2.text);
    assert!(created2
        .text
        .starts_with("range: 2026-12-20T10:00:00..2026-12-20T11:00:00\n"));

    // Also verify single-file import ID works identically for image_file_id.
    let created_imp = fx
        .call_guest(
            SYM_CREATE,
            true,
            &json!({
                "summary": "Via import id",
                "range": "2026-12-20T11:00:00Z..2026-12-20T11:30:00Z",
                "image_file_id": format!("{import_id:x}")
            }),
        )
        .unwrap();
    let _id_imp = parse_created_id(&created_imp.text);

    // Add a coarse parent arc + 5 more short leaves under it to exercise BUSHY density + containment outline + gap check.
    let _arc = fx
        .call_guest(
            SYM_CREATE,
            true,
            &json!({
                "summary": "Whole morning arc covering everything",
                "range": "2026-12-20T08:00:00..2026-12-20T18:00:00",
                "tags": ["arc"]
            }),
        )
        .unwrap();
    for idx in 0..5 {
        let h = 12 + idx;
        fx.call_guest(
            SYM_CREATE,
            true,
            &json!({
                "summary": format!("Leaf {idx}"),
                "range": format!("2026-12-20T{h:02}:00:00..2026-12-20T{h:02}:10:00")
            }),
        )
        .unwrap();
    }

    // Add an archive-linked chunk to test `memory_meta`'s Archive projection lines.
    let mut arch_frag = Fragment::empty();
    let block_id = genid().id;
    let ns_id = genid().id;
    let raw_author_h = arch_frag.put::<UTF8String, _>("rowan".to_owned());
    let loc_h = arch_frag.put::<UTF8String, _>("session/test-archive-loc".to_owned());
    let proj_core = entity! { _ @
        source_projection::projects_to: &block_id,
        source_projection::raw_author: raw_author_h,
        source_projection::source_namespace: &ns_id,
        source_projection::source_locator: loc_h,
    };
    let arch_msg_id = proj_core.root().unwrap();
    arch_frag += proj_core;
    fx.commit_to(fx.archive_source, arch_frag);

    let (arch_chunk_frag, arch_chunk_id) = memory::chunk_fragment(ChunkDraft {
        content: ChunkDraftContent::Text("Linked archive memory".to_owned()),
        start_at: tai_point(2026, 12, 20, 17, 0, 0),
        end_at: tai_point(2026, 12, 20, 17, 5, 0),
        tags: BTreeSet::new(),
        references: BTreeSet::new(),
        about_exec_result: None,
        about_archive_message: Some(arch_msg_id),
        observed_at: BTreeSet::from([tai_point(2026, 12, 20, 17, 5, 0)]),
        aliases: BTreeSet::new(),
        corrects: None,
    })
    .unwrap();
    fx.commit_to(fx.memory_source, arch_chunk_frag);

    // Byte-for-byte parity across meta (prefix, range, archive-linked), tag, list, check, density.
    fx.assert_parity("memory_meta", SYM_META, &json!({"selector": &id1[..10]}));
    fx.assert_parity("memory_meta", SYM_META, &json!({"selector": &id2[..10]}));
    fx.assert_parity(
        "memory_meta",
        SYM_META,
        &json!({"selector": "2026-12-20T08:00:00..2026-12-20T09:00:00"}),
    );
    let arch_meta = fx.assert_parity(
        "memory_meta",
        SYM_META,
        &json!({"selector": format!("{arch_chunk_id:x}")}),
    );
    assert!(arch_meta.text.contains("raw_author: rowan"));
    assert!(arch_meta
        .text
        .contains("source_locator: session/test-archive-loc"));

    // Graceful Relations-absent fallback on `memory_meta` (shows hex writer id instead of label).
    let no_rel_meta = fx
        .call_guest_roles(
            SYM_META,
            BTreeSet::from([MEMORY]),
            false,
            &json!({"selector": &id1[..10]}),
        )
        .unwrap();
    assert!(no_rel_meta.text.contains("written_by: "));
    assert!(!no_rel_meta.text.contains("written_by: Fern"));

    fx.assert_parity("memory_tag", SYM_TAG, &json!({}));
    fx.assert_parity("memory_tag", SYM_TAG, &json!({"tag": "JOURNAL"}));
    fx.assert_parity("memory_tag", SYM_TAG, &json!({"tag": "finding"}));
    fx.assert_parity("memory_list", SYM_LIST, &json!({}));
    fx.assert_parity("memory_list", SYM_LIST, &json!({"grain": "2h"}));
    fx.assert_parity("memory_check", SYM_CHECK, &json!({"grain": "30m"}));
    fx.assert_parity("memory_check", SYM_CHECK, &json!({"grain": "12h"}));
    fx.assert_parity("memory_density", SYM_DENSITY, &json!({}));
    fx.assert_parity("memory_density", SYM_DENSITY, &json!({"grain": "12h"}));

    // Respan id1 via guest, verify parity on meta, list, check, density.
    let respanned = fx
        .call_guest(
            SYM_RESPAN,
            true,
            &json!({
                "id": &id1[..10],
                "range": "2026-12-20T08:15:00..2026-12-20T09:15:00"
            }),
        )
        .unwrap();
    let id1_moved = parse_created_id(&respanned.text);
    assert!(respanned.text.contains("which stands aside"));
    fx.assert_parity("memory_meta", SYM_META, &json!({"selector": &id1_moved}));
    fx.assert_parity("memory_meta", SYM_META, &json!({"selector": &id1}));
    fx.assert_parity("memory_list", SYM_LIST, &json!({}));

    // Correct id1_moved (replace -> withdraw -> restore) alongside an independent identical-text
    // sibling at the exact same span (f0b97dfa / Pisib b059aaf3): `correction::of` keeps the
    // replacement distinct from the independent sibling, which remains visible throughout.
    let indep_sibling = fx
        .call_guest(
            SYM_CREATE,
            true,
            &json!({
                "summary": "Corrected morning note",
                "range": "2026-12-20T08:15:00..2026-12-20T09:15:00"
            }),
        )
        .unwrap();
    let indep_id = parse_created_id(&indep_sibling.text);

    let replaced = fx
        .call_guest(
            SYM_CORRECT,
            true,
            &json!({
                "id": &id1_moved[..10],
                "text": "Corrected morning note",
                "persona": "Fern"
            }),
        )
        .unwrap();
    let repl_id = parse_created_id(&replaced.text);
    assert_ne!(
        repl_id, indep_id,
        "correction::of must keep replacement ID distinct from independent identical-text sibling"
    );
    assert!(replaced
        .text
        .contains(&format!("stands in the place of {id1} in recall")));
    fx.assert_parity("memory_raw", SYM_RAW, &json!({"id": repl_id}));
    let list_after_replace = fx.assert_parity("memory_list", SYM_LIST, &json!({}));
    assert!(list_after_replace.text.contains(&repl_id));
    assert!(list_after_replace.text.contains(&indep_id));

    // Naming the replacement corrects its original (`id1`); independent sibling stays visible.
    let withdrawn = fx
        .call_guest(SYM_CORRECT, true, &json!({"id": &repl_id, "withdraw": true}))
        .unwrap();
    assert!(withdrawn.text.contains(&format!("withdrew {id1} from recall")));
    let list_after_withdraw = fx.assert_parity("memory_list", SYM_LIST, &json!({}));
    assert!(!list_after_withdraw.text.contains(&repl_id));
    assert!(!list_after_withdraw.text.contains(&id1_moved));
    assert!(list_after_withdraw.text.contains(&indep_id));

    // Restore through the original (`id1`); both the respanned original and independent sibling are visible.
    let restored = fx
        .call_guest(SYM_CORRECT, true, &json!({"id": &id1, "restore": true}))
        .unwrap();
    assert!(restored.text.contains(&format!("restored {id1} to recall")));
    let list_after_restore = fx.assert_parity("memory_list", SYM_LIST, &json!({}));
    assert!(list_after_restore.text.contains(&id1_moved));
    assert!(list_after_restore.text.contains(&indep_id));
}

#[test]
fn memory_guest_settles_concurrent_correction_conflict() {
    let fx = MemoryFixture::new();
    let created = fx
        .call_guest(
            SYM_CREATE,
            true,
            &json!({
                "summary": "Original memory",
                "range": "2026-12-21T01:00:00..2026-12-21T01:05:00"
            }),
        )
        .unwrap();
    let orig_id = Id::from_hex(&parse_created_id(&created.text)).unwrap();

    // Commit two concurrent correction heads directly.
    let (c1_frag, c1_id) = memory::chunk_fragment(ChunkDraft {
        content: ChunkDraftContent::Text("Branch A".to_owned()),
        start_at: tai_point(2026, 12, 21, 1, 0, 0),
        end_at: tai_point(2026, 12, 21, 1, 5, 0),
        tags: BTreeSet::new(),
        references: BTreeSet::new(),
        about_exec_result: None,
        about_archive_message: None,
        observed_at: BTreeSet::from([tai_point(2026, 12, 21, 1, 6, 0)]),
        aliases: BTreeSet::new(),
        corrects: Some(orig_id),
    })
    .unwrap();
    let (c2_frag, c2_id) = memory::chunk_fragment(ChunkDraft {
        content: ChunkDraftContent::Text("Branch B".to_owned()),
        start_at: tai_point(2026, 12, 21, 1, 0, 0),
        end_at: tai_point(2026, 12, 21, 1, 5, 0),
        tags: BTreeSet::new(),
        references: BTreeSet::new(),
        about_exec_result: None,
        about_archive_message: None,
        observed_at: BTreeSet::from([tai_point(2026, 12, 21, 1, 7, 0)]),
        aliases: BTreeSet::new(),
        corrects: Some(orig_id),
    })
    .unwrap();
    let rec_a = entity! { _ @
        metadata::tag: &KIND_CORRECTION,
        correction::of: orig_id,
        correction::presents: c1_id,
    };
    let rec_b = entity! { _ @
        metadata::tag: &KIND_CORRECTION,
        correction::of: orig_id,
        correction::presents: c2_id,
    };
    let mut frag = Fragment::empty();
    frag += c1_frag;
    frag += c2_frag;
    frag += rec_a;
    frag += rec_b;
    fx.commit_to(fx.memory_source, frag);

    // Settling via `memory_correct(restore: true)` names both conflicting heads.
    let settled = fx
        .call_guest(
            SYM_CORRECT,
            true,
            &json!({"id": format!("{orig_id:x}"), "restore": true}),
        )
        .unwrap();
    assert!(
        settled.text.contains("settles a conflict of 2 corrections:"),
        "unexpected output:\n{}",
        settled.text
    );
    fx.assert_parity("memory_list", SYM_LIST, &json!({}));
}

#[test]
fn memory_guest_partial_cover_and_refusals() {
    let fx = MemoryFixture::new();
    let created = fx
        .call_guest(
            SYM_CREATE,
            true,
            &json!({
                "summary": "Maintained memory",
                "range": "2026-12-21T02:00:00..2026-12-21T02:10:00"
            }),
        )
        .unwrap();
    let id1 = parse_created_id(&created.text);

    fx.call_hosted("memory_replay_start", &json!({"persona":"p","grain":"1h"})).unwrap();
    fx.call_hosted("memory_consolidate_start", &json!({
        "persona":"p", "timestamp":"2026-12-21T02:00:00"
    })).unwrap();

    // Commit one unmaintained raw foundation so the maintained Rank9 index has partial cover.
    let (extra_frag, _extra_id) = memory::chunk_fragment(ChunkDraft {
        content: ChunkDraftContent::Text("Unmaintained memory".to_owned()),
        start_at: tai_point(2026, 12, 21, 3, 0, 0),
        end_at: tai_point(2026, 12, 21, 3, 10, 0),
        tags: BTreeSet::new(),
        references: BTreeSet::new(),
        about_exec_result: None,
        about_archive_message: None,
        observed_at: BTreeSet::from([tai_point(2026, 12, 21, 3, 10, 0)]),
        aliases: BTreeSet::new(),
        corrects: None,
    })
    .unwrap();
    fx.raw_commit(fx.memory_source, extra_frag);

    // Tolerant reads succeed and emit unread-foundation notes.
    let args = json!({"id": id1});
    let guest = fx.call_guest(SYM_PROVENANCE, false, &args).unwrap();
    let hosted = fx.call_hosted("memory_provenance", &args).unwrap();
    assert_eq!(guest.text, hosted.text);
    // The host ABI labels lag notes by role ID, the built-in by collection name.
    assert_eq!(guest.notes.len(), 1);
    assert_eq!(hosted.notes.len(), 1);
    assert_eq!(
        guest.notes[0].replace(&format!("role {MEMORY:X}"), "Memory"),
        hosted.notes[0]
    );

    let list_guest = fx.call_guest(SYM_LIST, false, &json!({})).unwrap();
    let list_hosted = fx.call_hosted("memory_list", &json!({})).unwrap();
    assert_eq!(list_guest.text, list_hosted.text);
    assert!(!list_guest.notes.is_empty());

    for (symbol, args) in [
        (SYM_REPLAY, json!({"persona":"p"})),
        (SYM_CONSOLIDATE, json!({"persona":"p","until":"2026-12-21T03:00:00","summary":"arc"})),
    ] {
        assert!(fx.call_guest(symbol, true, &args).is_err());
    }
    // Strict `memory_respan`, `memory_correct`, `memory_respan_instants`, and
    // `memory_respan_seams` refuse while the cover is incomplete (even dry_run).
    assert!(fx
        .call_guest(
            SYM_RESPAN,
            true,
            &json!({"id": id1, "range": "2026-12-21T02:05:00..2026-12-21T02:15:00"})
        )
        .is_err());
    assert!(fx
        .call_guest(SYM_CORRECT, true, &json!({"id": id1, "withdraw": true}))
        .is_err());
    assert!(fx
        .call_guest(SYM_RESPAN_INSTANTS, true, &json!({"dry_run": true}))
        .is_err());
    assert!(fx
        .call_guest(SYM_RESPAN_SEAMS, true, &json!({"dry_run": true}))
        .is_err());
    assert!(fx
        .call_hosted("memory_respan_instants", &json!({"dry_run": true}))
        .is_err());
    assert!(fx
        .call_hosted("memory_respan_seams", &json!({"dry_run": true}))
        .is_err());

    // Link-free `memory_create` still succeeds under partial cover (reads nothing, then commits & maintains).
    let created_partial = fx
        .call_guest(
            SYM_CREATE,
            true,
            &json!({"summary": "Written during partial cover"}),
        )
        .unwrap();
    assert!(created_partial.text.contains("id: "));

    // Read-only pin enforcement: writable=false rejects `memory_create`.
    assert!(fx
        .call_guest(SYM_CREATE, false, &json!({"summary": "Denied"}))
        .is_err());

    // Invalid argument refusals.
    assert!(fx.call_guest(SYM_RAW, false, &json!({"id": "short"})).is_err());
    assert!(fx
        .call_guest(SYM_CREATE, true, &json!({"summary": ""}))
        .is_err());
    assert!(fx
        .call_guest(
            SYM_CREATE,
            true,
            &json!({"summary": "Instant", "range": "2026-12-21T04:00:00..2026-12-21T04:00:00"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_CORRECT,
            true,
            &json!({"id": id1, "withdraw": true, "restore": true})
        )
        .is_err());
    assert!(fx
        .call_guest(SYM_CHECK, false, &json!({"grain": "0h"}))
        .is_err());
    assert!(fx
        .call_guest(SYM_RESPAN_INSTANTS, false, &json!({"bogus": true}))
        .is_err());
    assert!(fx
        .call_guest(SYM_RESPAN_SEAMS, false, &json!({"bogus": true}))
        .is_err());
    assert!(fx
        .call_guest_roles(SYM_RESPAN_INSTANTS, BTreeSet::new(), false, &json!({}))
        .is_err());
    assert!(fx
        .call_guest_roles(SYM_RESPAN_SEAMS, BTreeSet::new(), false, &json!({}))
        .is_err());
    assert!(fx
        .call_guest_roles(SYM_LIST, BTreeSet::new(), false, &json!({}))
        .is_err());
}

#[test]
fn memory_guest_compiles_via_default_rust_dep_kit_and_runs() {
    let mut fx = MemoryFixture::new();
    let _fern = fx.add_person("Fern");

    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("memory-kit");
    let rust_tc = RustToolchain::discover().expect("discover rustc toolchain");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    // Compile the actual manifest bundle, with the same relative paths as Cargo.
    let manifest = guest_manifest::parse_cargo_toml_manifest(
        &std::fs::read_to_string(guests_dir.join("memory/Cargo.toml")).unwrap(),
    )
    .unwrap();
    let app = guests_dir.join("..");
    let sources: Vec<_> = manifest
        .files
        .iter()
        .map(|file| {
            let repo = match file.repo.as_str() {
                "erlkonig-app" => app.clone(),
                "faculties" => app.join("../faculties"),
                other => panic!("unexpected Memory source repository {other}"),
            };
            let path = repo.join(&file.source_path);
            (file.path.as_str(), std::fs::read_to_string(path).unwrap())
        })
        .collect();
    let files = fx
        .storage
        .with_store(|store, _, _| {
            let mut files = Vec::new();
            for &(path, ref source) in &sources {
                let blob_handle = store
                    .put::<UTF8String, _>(source.clone())
                    .map_err(|e| anyhow!("{e:?}"))?;
                files.push(RustSourceFile { path, blob_handle });
            }
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok(files)
        })
        .unwrap();

    let spec = RustBuildSpec {
        crate_root: &manifest.crate_root,
        files,
        exports: manifest
            .tools
            .iter()
            .map(|tool| FacultyExportSpec::host_bytes(&tool.entry_symbol))
            .collect(),
        kit: Some(&kit),
    };
    let inputs =
        rust_build_input_resource(&rust_tc.version, &rust_tc.target_triple, &spec).unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let compiled = compile_verified_sources(&rust_tc, inputs, &spec, &sources, scratch.path())
        .expect("compile memory guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    let created = fx
        .call_guest(
            SYM_CREATE,
            true,
            &json!({
                "summary": "Kit-compiled memory entry",
                "range": "2026-12-22T01:00:00..2026-12-22T01:05:00",
                "tags": ["journal"],
                "persona": "Fern"
            }),
        )
        .unwrap();
    let id = parse_created_id(&created.text);
    fx.assert_parity("memory_provenance", SYM_PROVENANCE, &json!({"id": id}));
    fx.call_hosted(
        "memory_consolidate_start",
        &json!({
            "persona":"kit", "timestamp":"2026-12-22T01:00:00"
        }),
    )
    .unwrap();
    fx.call_guest(
        SYM_CONSOLIDATE,
        true,
        &json!({
            "persona":"kit", "until":"2026-12-22T02:00:00", "summary":"kit arc"
        }),
    )
    .unwrap();
    fx.call_hosted(
        "memory_replay_start",
        &json!({"persona":"kit","grain":"1h"}),
    )
    .unwrap();
    let replay = fx
        .call_guest(SYM_REPLAY, true, &json!({"persona":"kit"}))
        .unwrap();
    assert!(replay.text.contains("kit arc"));
    fx.assert_parity("memory_raw", SYM_RAW, &json!({"id": id}));
    fx.assert_parity("memory_meta", SYM_META, &json!({"selector": id}));
    fx.assert_parity("memory_tag", SYM_TAG, &json!({}));
    fx.assert_parity("memory_list", SYM_LIST, &json!({}));
    fx.assert_parity("memory_check", SYM_CHECK, &json!({"grain": "1h"}));
    fx.assert_parity("memory_density", SYM_DENSITY, &json!({}));
    fx.assert_parity(
        "memory_respan_instants",
        SYM_RESPAN_INSTANTS,
        &json!({"dry_run": true}),
    );
    fx.assert_parity(
        "memory_respan_seams",
        SYM_RESPAN_SEAMS,
        &json!({"dry_run": true}),
    );
}

#[test]
fn memory_guest_respan_instants_matches_hosted_across_all_categories() {
    let seed = |fx: &MemoryFixture| {
        let add_chunk = |content: ChunkDraftContent,
                             start: Inline<NsTAIInterval>,
                             end: Inline<NsTAIInterval>| {
            let (frag, id) = memory::chunk_fragment(ChunkDraft {
                content,
                start_at: start,
                end_at: end,
                tags: BTreeSet::new(),
                references: BTreeSet::new(),
                about_exec_result: None,
                about_archive_message: None,
                observed_at: BTreeSet::from([end]),
                aliases: BTreeSet::new(),
                corrects: None,
            })
            .unwrap();
            fx.commit_to(fx.memory_source, frag);
            id
        };

        // 1. Explicit DATE..DATE near stamp (`range in its own text`).
        add_chunk(
            ChunkDraftContent::Text(
                "2026-12-20T09:00:00..2026-12-20T09:15:00 Morning note".to_owned(),
            ),
            tai_point(2026, 12, 20, 9, 15, 0),
            tai_point(2026, 12, 20, 9, 15, 0),
        );
        // 2. Explicit DATE TIME/DATE TIME with offset near stamp.
        add_chunk(
            ChunkDraftContent::Text(
                "2026-12-20 10:00+01:00/2026-12-20 10:30+01:00 Slash offset note".to_owned(),
            ),
            tai_point(2026, 12, 20, 9, 30, 0),
            tai_point(2026, 12, 20, 9, 30, 0),
        );
        // 3. Duration prefix (`10m ...`) near stamp.
        add_chunk(
            ChunkDraftContent::Text("10m Quick debugging pass".to_owned()),
            tai_point(2026, 12, 20, 10, 0, 0),
            tai_point(2026, 12, 20, 10, 0, 0),
        );
        // 4. Far-off range (>2 days from stamp) -> moment + review category.
        add_chunk(
            ChunkDraftContent::Text(
                "2025-01-01T00:00:00..2025-01-01T01:00:00 Quoted old range".to_owned(),
            ),
            tai_point(2026, 12, 20, 11, 0, 0),
            tai_point(2026, 12, 20, 11, 0, 0),
        );
        // 5. Four plain zero-length entries (>3 exercises the 3-example cap).
        for minute in [10u8, 11, 12, 13] {
            add_chunk(
                ChunkDraftContent::Text(format!("Plain instant entry at 12:{minute:02}")),
                tai_point(2026, 12, 20, 12, minute, 0),
                tai_point(2026, 12, 20, 12, minute, 0),
            );
        }
        // 6. Historical inverted range (`start > end`) committed directly -> turned forward.
        {
            let inv_id = Id::from_hex("A1B2C3D4E5F60718293A4B5C6D7E8F90").unwrap();
            let mut inv_frag = Fragment::empty();
            let summary_h = inv_frag.put::<UTF8String, _>("Inverted span text".to_owned());
            let inv_start = tai_point(2026, 12, 20, 13, 30, 0);
            let inv_end = tai_point(2026, 12, 20, 13, 0, 0);
            inv_frag += entity! { triblespace::prelude::ExclusiveId::force_ref(&inv_id) @
                metadata::tag: KIND_CHUNK_ID,
                ctx::summary: summary_h,
                ctx::start_at: inv_start,
                ctx::end_at: inv_end,
                metadata::created_at: inv_end,
            };
            fx.commit_to(fx.memory_source, inv_frag);
        }
        // 7. Zero-length image chunk -> `image (skipped)`.
        add_chunk(
            ChunkDraftContent::Image(vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4]),
            tai_point(2026, 12, 20, 14, 0, 0),
            tai_point(2026, 12, 20, 14, 0, 0),
        );
        // 8. Already-respanned zero-length text chunk -> `already respanned`.
        let already_old = add_chunk(
            ChunkDraftContent::Text("Already moved instant".to_owned()),
            tai_point(2026, 12, 20, 15, 0, 0),
            tai_point(2026, 12, 20, 15, 0, 0),
        );
        let (moved_frag, moved_id) = memory::chunk_fragment(ChunkDraft {
            content: ChunkDraftContent::Text("Already moved instant".to_owned()),
            start_at: tai_point(2026, 12, 20, 14, 59, 57),
            end_at: tai_point(2026, 12, 20, 15, 0, 0),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::from([tai_point(2026, 12, 20, 15, 0, 0)]),
            aliases: BTreeSet::new(),
            corrects: None,
        })
        .unwrap();
        let mut combined = moved_frag;
        combined += memory::respan_edge(moved_id, already_old);
        fx.commit_to(fx.memory_source, combined);
    };

    let fx_h = MemoryFixture::new();
    let fx_g = MemoryFixture::new();
    seed(&fx_h);
    seed(&fx_g);

    // dry_run: true on read-only pin matches hosted byte-for-byte with zero writes.
    let h_dry = fx_h
        .call_hosted("memory_respan_instants", &json!({"dry_run": true}))
        .unwrap();
    let g_dry = fx_g
        .call_guest(SYM_RESPAN_INSTANTS, false, &json!({"dry_run": true}))
        .unwrap();
    assert_eq!(g_dry, h_dry);
    assert!(g_dry.text.contains("range in its own text"));
    assert!(g_dry.text.contains("far-off range in text (given a moment; review)"));
    assert!(g_dry.text.contains("a moment ending at the stamp"));
    assert!(g_dry.text.contains("inverted, turned forward"));
    assert!(g_dry.text.contains("image (skipped)"));
    assert!(g_dry.text.contains("already respanned"));
    assert!(g_dry.text.contains("dry run: 9 respan(s) would be written as one commit"));

    // Read-only pin refuses mutating dry_run=false.
    assert!(fx_g
        .call_guest(SYM_RESPAN_INSTANTS, false, &json!({"dry_run": false}))
        .is_err());

    // Apply in one commit on both hosted and guest.
    let h_apply = fx_h
        .call_hosted("memory_respan_instants", &json!({"dry_run": false}))
        .unwrap();
    let g_apply = fx_g
        .call_guest(SYM_RESPAN_INSTANTS, true, &json!({"dry_run": false}))
        .unwrap();
    assert_eq!(g_apply, h_apply);
    assert!(g_apply.text.contains("9 respan(s) written as one commit"));

    // Post-commit state matches byte-for-byte via list & check.
    assert_eq!(
        fx_g.call_guest(SYM_LIST, false, &json!({})).unwrap(),
        fx_h.call_hosted("memory_list", &json!({})).unwrap()
    );
    assert_eq!(
        fx_g.call_guest(SYM_CHECK, false, &json!({"grain": "1h"})).unwrap(),
        fx_h.call_hosted("memory_check", &json!({"grain": "1h"})).unwrap()
    );

    // Repeat apply finds nothing to do (all 10 text instants now `already respanned`).
    let h_repeat = fx_h
        .call_hosted("memory_respan_instants", &json!({}))
        .unwrap();
    let g_repeat = fx_g
        .call_guest(SYM_RESPAN_INSTANTS, true, &json!({}))
        .unwrap();
    assert_eq!(g_repeat, h_repeat);
    assert!(g_repeat.text.contains("nothing to do"));
}

#[test]
fn memory_guest_respan_seams_matches_hosted_and_preserves_image_atomicity() {
    let seed = |fx: &MemoryFixture| {
        let add = |text: String, start: Inline<NsTAIInterval>, end: Inline<NsTAIInterval>| {
            let (frag, _) = memory::chunk_fragment(ChunkDraft {
                content: ChunkDraftContent::Text(text),
                start_at: start,
                end_at: end,
                tags: BTreeSet::new(),
                references: BTreeSet::new(),
                about_exec_result: None,
                about_archive_message: None,
                observed_at: BTreeSet::from([end]),
                aliases: BTreeSet::new(),
                corrects: None,
            })
            .unwrap();
            fx.commit_to(fx.memory_source, frag);
        };

        // 1. Exact 1h arc ending 60s before next chunk (exact boundaries -> closed).
        add(
            "Exact 1h arc with 60s gap".to_owned(),
            tai_point(2026, 12, 10, 0, 0, 0),
            tai_point(2026, 12, 10, 1, 0, 0),
        );
        add(
            "Follower at +60s".to_owned(),
            tai_point(2026, 12, 10, 1, 1, 0),
            tai_point(2026, 12, 10, 1, 5, 0),
        );

        // 2. 1h arc ending 61s before next chunk (outside minute -> NOT closed).
        add(
            "1h arc with 61s gap".to_owned(),
            tai_point(2026, 12, 10, 3, 0, 0),
            tai_point(2026, 12, 10, 4, 0, 0),
        );
        add(
            "Follower at +61s".to_owned(),
            tai_point(2026, 12, 10, 4, 1, 1),
            tai_point(2026, 12, 10, 4, 5, 0),
        );

        // 3. Narrow (<1h) chunk ending 1s before next chunk (NOT closed).
        add(
            "59m59s chunk".to_owned(),
            tai_point(2026, 12, 10, 6, 0, 1),
            tai_point(2026, 12, 10, 7, 0, 0),
        );
        add(
            "Follower at +1s".to_owned(),
            tai_point(2026, 12, 10, 7, 0, 1),
            tai_point(2026, 12, 10, 7, 5, 0),
        );

        // 4. Pisib's two-step seam case (`c87a0c6d`): 1h arc ending 12:00:00 with
        //    an exact-end chunk at 12:00:00 plus entries at 12:00:20 and 12:00:40.
        //    First run extends to :20; second run extends again to :40.
        add(
            "Noon arc".to_owned(),
            tai_point(2026, 12, 10, 11, 0, 0),
            tai_point(2026, 12, 10, 12, 0, 0),
        );
        add(
            "Exact-end entry at 12:00:00".to_owned(),
            tai_point(2026, 12, 10, 12, 0, 0),
            tai_point(2026, 12, 10, 12, 0, 10),
        );
        add(
            "Entry at 12:00:20".to_owned(),
            tai_point(2026, 12, 10, 12, 0, 20),
            tai_point(2026, 12, 10, 12, 0, 30),
        );
        add(
            "Entry at 12:00:40".to_owned(),
            tai_point(2026, 12, 10, 12, 0, 40),
            tai_point(2026, 12, 10, 12, 1, 0),
        );

        // 5. Twelve more 1h arcs on Dec 11..12 so total seams > 12 (exercises `... N more`).
        for idx in 0u8..12 {
            let day = 11 + (idx / 6);
            let h = (idx % 6) * 4;
            add(
                format!("Bulk seam arc #{idx}"),
                tai_point(2026, 12, day, h, 0, 0),
                tai_point(2026, 12, day, h + 1, 0, 0),
            );
            add(
                format!("Bulk seam follower #{idx}"),
                tai_point(2026, 12, day, h + 1, 0, 5),
                tai_point(2026, 12, day, h + 1, 2, 0),
            );
        }
    };

    let fx_h = MemoryFixture::new();
    let fx_g = MemoryFixture::new();
    seed(&fx_h);
    seed(&fx_g);

    // dry_run: true on read-only pin matches hosted byte-for-byte including `... N more`.
    let h_dry = fx_h
        .call_hosted("memory_respan_seams", &json!({"dry_run": true}))
        .unwrap();
    let g_dry = fx_g
        .call_guest(SYM_RESPAN_SEAMS, false, &json!({"dry_run": true}))
        .unwrap();
    assert_eq!(g_dry, h_dry);
    assert!(g_dry.text.contains("... 2 more"));
    assert!(g_dry.text.contains("dry run: 14 seam(s) would be closed as one commit"));

    // Run 1: closes 14 seams (including Noon arc -> 12:00:20).
    let h_run1 = fx_h.call_hosted("memory_respan_seams", &json!({})).unwrap();
    let g_run1 = fx_g
        .call_guest(SYM_RESPAN_SEAMS, true, &json!({}))
        .unwrap();
    assert_eq!(g_run1, h_run1);
    assert!(g_run1.text.contains("14 seam(s) closed as one commit"));

    // Run 2: Pisib's second step extends Noon arc from 12:00:20 -> 12:00:40.
    let h_run2 = fx_h.call_hosted("memory_respan_seams", &json!({})).unwrap();
    let g_run2 = fx_g
        .call_guest(SYM_RESPAN_SEAMS, true, &json!({}))
        .unwrap();
    assert_eq!(g_run2, h_run2);
    assert!(g_run2.text.contains("1 seam(s) closed as one commit"));
    assert!(g_run2.text.contains("2026-12-10T11:00:00..2026-12-10T12:00:40"));

    // Run 3: settled -> `nothing to do`.
    let h_run3 = fx_h.call_hosted("memory_respan_seams", &json!({})).unwrap();
    let g_run3 = fx_g
        .call_guest(SYM_RESPAN_SEAMS, true, &json!({}))
        .unwrap();
    assert_eq!(g_run3, h_run3);
    assert_eq!(g_run3.text, "nothing to do
");

    assert_eq!(
        fx_g.call_guest(SYM_LIST, false, &json!({})).unwrap(),
        fx_h.call_hosted("memory_list", &json!({})).unwrap()
    );

    // Astra's wide-image atomicity control (`74591687`): one qualifying text seam
    // followed by one qualifying 1h image-only seam. dry_run plans both; apply
    // fails on the image seam and commits ZERO earlier text repairs.
    let seed_img = |fx: &MemoryFixture| {
        let (text_arc, _) = memory::chunk_fragment(ChunkDraft {
            content: ChunkDraftContent::Text("Earlier text seam".to_owned()),
            start_at: tai_point(2026, 12, 15, 0, 0, 0),
            end_at: tai_point(2026, 12, 15, 1, 0, 0),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::from([tai_point(2026, 12, 15, 1, 0, 0)]),
            aliases: BTreeSet::new(),
            corrects: None,
        })
        .unwrap();
        let (text_next, _) = memory::chunk_fragment(ChunkDraft {
            content: ChunkDraftContent::Text("Follower 1".to_owned()),
            start_at: tai_point(2026, 12, 15, 1, 0, 10),
            end_at: tai_point(2026, 12, 15, 1, 2, 0),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::from([tai_point(2026, 12, 15, 1, 2, 0)]),
            aliases: BTreeSet::new(),
            corrects: None,
        })
        .unwrap();
        let (img_arc, _) = memory::chunk_fragment(ChunkDraft {
            content: ChunkDraftContent::Image(vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 5, 6, 7, 8]),
            start_at: tai_point(2026, 12, 15, 3, 0, 0),
            end_at: tai_point(2026, 12, 15, 4, 0, 0),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::from([tai_point(2026, 12, 15, 4, 0, 0)]),
            aliases: BTreeSet::new(),
            corrects: None,
        })
        .unwrap();
        let (img_next, _) = memory::chunk_fragment(ChunkDraft {
            content: ChunkDraftContent::Text("Follower 2".to_owned()),
            start_at: tai_point(2026, 12, 15, 4, 0, 10),
            end_at: tai_point(2026, 12, 15, 4, 2, 0),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::from([tai_point(2026, 12, 15, 4, 2, 0)]),
            aliases: BTreeSet::new(),
            corrects: None,
        })
        .unwrap();
        fx.commit_to(fx.memory_source, text_arc + text_next + img_arc + img_next);
    };

    let fx_ih = MemoryFixture::new();
    let fx_ig = MemoryFixture::new();
    seed_img(&fx_ih);
    seed_img(&fx_ig);

    let before_list = fx_ig.call_guest(SYM_LIST, false, &json!({})).unwrap();
    let ih_dry = fx_ih
        .call_hosted("memory_respan_seams", &json!({"dry_run": true}))
        .unwrap();
    let ig_dry = fx_ig
        .call_guest(SYM_RESPAN_SEAMS, false, &json!({"dry_run": true}))
        .unwrap();
    assert_eq!(ig_dry, ih_dry);
    assert!(ig_dry.text.contains("dry run: 2 seam(s) would be closed as one commit"));

    let ih_err = fx_ih
        .call_hosted("memory_respan_seams", &json!({}))
        .unwrap_err();
    let ig_err = fx_ig
        .call_guest(SYM_RESPAN_SEAMS, true, &json!({}))
        .unwrap_err();
    assert!(
        ih_err.to_string().contains("respanning an image memory is not supported yet")
            && ig_err.to_string().contains("respanning an image memory is not supported yet"),
        "hosted={ih_err:?}, guest={ig_err:?}"
    );

    // Atomic: earlier text seam was NOT committed on either host or guest.
    assert_eq!(
        fx_ig.call_guest(SYM_LIST, false, &json!({})).unwrap(),
        before_list
    );
    assert_eq!(
        fx_ih.call_hosted("memory_list", &json!({})).unwrap(),
        before_list
    );
}

#[test]
fn memory_provenance_includes_both_boundaries_and_only_tagged_results() {
    use faculties::schemas::triage::KIND_EXEC_RESULT_ID;
    let fx = MemoryFixture::new();
    let entry = fx
        .call_hosted(
            "memory_create",
            &json!({
                "summary": "Edges", "range": "2026-03-01T10:00:00..2026-03-01T11:00:00"
            }),
        )
        .unwrap();
    let id = parse_created_id(&entry.text);
    let args = json!({"id": &id[..12]});
    let empty = fx.assert_parity("memory_provenance", SYM_PROVENANCE, &args);
    assert!(empty.text.contains("cognition exec results in range: 0"));
    assert!(empty.text.contains("archive projections in range: 0"));

    let mut events = Fragment::empty();
    for hour in [11, 12, 10, 10, 9] {
        let result = genid();
        events += entity! { &result @
            metadata::tag: &KIND_EXEC_RESULT_ID,
            metadata::finished_at: tai_point(2026, 3, 1, hour, 0, 0),
        };
    }
    events += entity! { _ @ metadata::finished_at: tai_point(2026, 3, 1, 10, 1, 0) };
    fx.commit_to(fx.cognition_source, events);
    let result = fx.assert_parity("memory_provenance", SYM_PROVENANCE, &args);
    assert!(
        result.text.contains("cognition exec results in range: 3"),
        "{result:?}"
    );
    for missing in [MEMORY, COGNITION, ARCHIVE] {
        let mut roles = BTreeSet::from([MEMORY, COGNITION, ARCHIVE]);
        roles.remove(&missing);
        assert!(
            fx.call_guest_roles(SYM_PROVENANCE, roles, false, &args)
                .is_err()
        );
    }
    for bad in [
        json!({}),
        json!({"id": 13}),
        json!({"id": ""}),
        json!({"id": id, "extra": true}),
    ] {
        assert!(fx.call_hosted("memory_provenance", &bad).is_err());
        assert!(fx.call_guest(SYM_PROVENANCE, false, &bad).is_err());
    }
}

#[test]
fn memory_provenance_prefers_source_time_before_filtering_by_range() {
    use faculties::schemas::blockdag::block;
    let fx = MemoryFixture::new();
    let entry = fx
        .call_hosted(
            "memory_create",
            &json!({
                "summary": "Projection", "range": "2026-03-01T10:00:00..2026-03-01T11:00:00"
            }),
        )
        .unwrap();
    let args = json!({"id": parse_created_id(&entry.text)});
    let inside = tai_point(2026, 3, 1, 10, 30, 0);
    let outside = tai_point(2026, 3, 1, 12, 0, 0);
    let mut archive = entity! { _ @ block::timestamp: inside };
    let block_id = archive.root().unwrap();
    let fallback = entity! { _ @
        metadata::tag: &source_projection::KIND,
        source_projection::projects_to: &block_id,
    };
    let fallback_id = fallback.root().unwrap();
    archive += fallback;
    archive += entity! { _ @
        metadata::tag: &source_projection::KIND,
        source_projection::projects_to: &block_id,
        source_projection::source_timestamp: outside,
    };
    archive += entity! { _ @
        metadata::tag: &source_projection::KIND,
        source_projection::source_timestamp: inside,
    };
    archive += entity! { _ @ source_projection::projects_to: &block_id };
    fx.commit_to(fx.archive_source, archive);
    let result = fx.assert_parity("memory_provenance", SYM_PROVENANCE, &args);
    assert!(
        result.text.contains("archive projections in range: 2"),
        "{result:?}"
    );
    assert!(result.text.contains(&format!("{fallback_id:x}")));
}

fn journal_entry(fx: &MemoryFixture, summary: &str, from: &str, until: &str) -> String {
    let entry = fx
        .call_hosted(
            "memory_create",
            &json!({
                "summary": summary, "range": format!("2026-03-01T{from}..2026-03-01T{until}"),
            }),
        )
        .unwrap();
    parse_created_id(&entry.text)
}

#[test]
fn memory_consolidate_advances_only_after_publishing_the_same_chunk_as_hosted() {
    // Separate stores ensure a hosted write can never mask a missing guest write.
    let guest = MemoryFixture::new();
    let hosted = MemoryFixture::new();
    let leaf = journal_entry(&guest, "leaf", "10:10:00", "10:15:00");
    assert_eq!(leaf, journal_entry(&hosted, "leaf", "10:10:00", "10:15:00"));
    let start = json!({"persona":"writer","timestamp":"2026-03-01T10:00:00"});
    for fx in [&hosted, &guest] {
        fx.call_hosted("memory_consolidate_start", &start).unwrap();
    }
    let summary = format!("first [leaf](memory:{leaf})  \n");
    let args = json!({"persona":"writer","until":"2026-03-01T11:00:00","summary":summary});
    assert!(guest.call_guest(SYM_CONSOLIDATE, false, &args).is_err());
    let mut journal_only = guest.guest_host(SYM_CONSOLIDATE, BTreeSet::from([MEMORY, COMB]), true);
    journal_only.allowed_write_roles.remove(&COMB);
    assert!(
        guest
            .render_guest(SYM_CONSOLIDATE, &args, &journal_only)
            .is_err()
    );
    let expected = hosted.call_hosted("memory_consolidate", &args).unwrap();
    let id = parse_created_id(&expected.text);
    assert!(guest.call_hosted("memory_raw", &json!({"id":id})).is_err());
    let mut bad = args.clone();
    bad["summary"] = json!("[missing](memory:deadbeef)");
    assert!(guest.call_guest(SYM_CONSOLIDATE, true, &bad).is_err());

    let result = guest.call_guest(SYM_CONSOLIDATE, true, &args).unwrap();
    assert_eq!(result, expected);
    assert_eq!(
        guest
            .assert_parity("memory_raw", SYM_RAW, &json!({"id":id}))
            .text,
        summary
    );
    let meta = guest
        .call_hosted("memory_meta", &json!({"selector":id}))
        .unwrap();
    assert!(meta.text.contains(&leaf));
    assert!(!meta.text.contains("written_by:"));
    assert!(
        guest
            .call_guest(SYM_CONSOLIDATE, true, &args)
            .unwrap_err()
            .to_string()
            .contains("not after")
    );
    let next = json!({"persona":"writer","until":"2026-03-01T12:00:00","summary":"second"});
    assert_eq!(
        guest.call_guest(SYM_CONSOLIDATE, true, &next).unwrap(),
        hosted.call_hosted("memory_consolidate", &next).unwrap()
    );
}

#[test]
fn memory_replay_keeps_same_start_siblings_and_retries_rejected_output() {
    let fx = MemoryFixture::new();
    for text in ["one", "two  \n"] {
        journal_entry(&fx, text, "10:00:00", "11:00:00");
    }
    journal_entry(&fx, "nested", "10:10:00", "10:15:00");
    journal_entry(&fx, "too wide", "09:00:00", "13:00:00");
    journal_entry(&fx, "later", "11:00:00", "11:30:00");
    for persona in ["guest", "hosted"] {
        fx.call_hosted(
            "memory_replay_start",
            &json!({
                "persona":persona, "grain":"1h", "from":"2026-03-01T10:00:00"
            }),
        )
        .unwrap();
    }
    let first = json!({"persona":"guest","count":1});
    assert!(fx.call_guest(SYM_REPLAY, false, &first).is_err());
    let host = fx.guest_host(SYM_REPLAY, BTreeSet::from([MEMORY, COMB]), true);
    let mut reject = |part: Part| {
        assert!(
            matches!(part, Part::Text {text} if text.contains("one") && !text.contains("— batch:"))
        );
        Err(anyhow!("batch rejected"))
    };
    let err = host_abi::invoke_host_bytes(
        &fx.guest,
        SYM_REPLAY,
        &host,
        first.as_object().unwrap(),
        &mut Out::new(&mut reject),
    )
    .unwrap_err();
    assert!(err.to_string().contains("batch rejected"), "{err:?}");

    for (count, expected) in [
        (Some(1), "batch: 2"),
        (None, "later"),
        (None, "nothing after"),
    ] {
        let args = |persona: &str| {
            let mut args = json!({"persona":persona});
            if let Some(n) = count {
                args["count"] = json!(n);
            }
            args
        };
        let batch = fx.call_guest(SYM_REPLAY, true, &args("guest")).unwrap();
        assert_eq!(
            batch,
            fx.call_hosted("memory_replay", &args("hosted")).unwrap()
        );
        assert!(batch.text.contains(expected), "{batch:?}");
    }
}

#[test]
fn memory_comb_refuses_missing_stopped_and_forked_cursors_and_bad_args() {
    let fx = MemoryFixture::new();
    for (tool, args, expected) in [
        (
            "memory_consolidate",
            json!({"persona":"p","until":"2026-03-01T11:00:00","summary":"arc"}),
            "no open consolidation edge",
        ),
        (
            "memory_replay",
            json!({"persona":"p"}),
            "no active memory replay",
        ),
    ] {
        let symbol = format!("erlkonig_{tool}");
        for stopped in [false, true] {
            if stopped {
                fx.call_hosted(&format!("{tool}_stop"), &json!({"persona":"p"}))
                    .unwrap();
            }
            let err = fx.call_guest(&symbol, true, &args).unwrap_err().to_string();
            assert!(err.contains(expected), "{err}");
            assert!(
                fx.call_hosted(tool, &args)
                    .unwrap_err()
                    .to_string()
                    .contains(expected)
            );
        }
        let replay = tool == "memory_replay";
        for hour in [8, 9] {
            let (fragment, _) = faculties::comb::cursor_fragment(faculties::comb::CursorDraft {
                stream: if replay {
                    "memory-replay"
                } else {
                    "consolidate-edge"
                }
                .into(),
                persona: "p".into(),
                position: Some(tai_point(2026, 3, 1, hour, 0, 0)),
                grain: replay.then(|| "1h".into()),
                anchor: None,
                predecessors: BTreeSet::new(),
                observed_at: BTreeSet::new(),
            })
            .unwrap();
            fx.commit_to(fx.comb_source, fragment);
        }
        let err = fx.call_hosted(tool, &args).unwrap_err().to_string();
        assert!(err.contains("forked"), "{err}");
        assert!(
            fx.call_guest(&symbol, true, &args)
                .unwrap_err()
                .to_string()
                .contains(&err)
        );
    }
    for (symbol, args, expected) in [
        (
            SYM_REPLAY,
            json!({"persona":"p","count":0}),
            "greater than zero",
        ),
        (SYM_REPLAY, json!({"persona":""}), "persona"),
        (
            SYM_REPLAY,
            json!({"persona":"p","extra":0}),
            "unknown argument",
        ),
        (
            SYM_CONSOLIDATE,
            json!({"persona":"p","until":"2026-02-29T01:00:00","summary":"s"}),
            "timestamp",
        ),
        (
            SYM_CONSOLIDATE,
            json!({"persona":"p","until":"2026-03-01T01:00:00","summary":""}),
            "empty",
        ),
    ] {
        let err = fx.call_guest(symbol, true, &args).unwrap_err();
        assert!(err.to_string().contains(expected), "{err:?}");
    }
}

#[test]
fn memory_replay_never_passes_a_missing_summary_or_an_incomplete_comb() {
    use triblespace::prelude::inlineencodings::Handle;
    let fx = MemoryFixture::new();
    journal_entry(&fx, "first", "10:00:00", "10:01:00");
    let missing = Inline::<Handle<UTF8String>>::new([0xab; 32]);
    fx.commit_to(
        fx.memory_source,
        entity! {
            metadata::tag: &KIND_CHUNK_ID,
            ctx::start_at: tai_point(2026, 3, 1, 11, 0, 0),
            ctx::end_at: tai_point(2026, 3, 1, 11, 1, 0),
            ctx::summary: missing,
        },
    );
    let args = json!({"persona":"reader"});
    fx.call_hosted(
        "memory_replay_start",
        &json!({"persona":"reader","grain":"1h"}),
    )
    .unwrap();
    assert!(fx.call_hosted("memory_replay", &args).is_err());
    assert!(fx.call_guest(SYM_REPLAY, true, &args).is_err());
    let first = fx
        .call_guest(SYM_REPLAY, true, &json!({"persona":"reader","count":1}))
        .unwrap();
    assert!(first.text.contains("first"));

    fx.call_hosted(
        "memory_consolidate_start",
        &json!({"persona":"reader","timestamp":"2026-03-01T10:00:00"}),
    )
    .unwrap();
    fx.raw_commit(fx.comb_source, entity! { metadata::name: "pending" });
    let args = json!({"persona":"reader","until":"2026-03-01T11:00:00","summary":"arc"});
    assert!(fx.call_hosted("memory_consolidate", &args).is_err());
    assert!(fx.call_guest(SYM_CONSOLIDATE, true, &args).is_err());
}
