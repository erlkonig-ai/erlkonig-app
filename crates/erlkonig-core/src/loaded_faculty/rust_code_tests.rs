//! Pure-pile Code tools as a native Rust guest,
//! verified against hosted Code, including revision-scoped compiler bindings,
//! - compiler-backed architecture rules, Lean certificates and ordered Git history,
//! - empty-pile provenance footer ("searched NOTHING"),
//! - multi-repo and multi-revision selection (`main` ref-mark recency,
//!   fallback "newest observed; no scan of this repository is marked main",
//!   `worktree`, `repo@commit`, `ref:<name>`, `repo` and `kind` filters),
//! - `code_find` exact hits with signatures & docs, ABSENT verdict with
//!   camelCase/snake_case near-miss declarations,
//! - `code_uses` exact mentions, `kind`-filtered mentions, `imports: true`
//!   root counting, NOT NAMED ANYWHERE, and the >=60-item unresolved-mention
//!   spread caveat,
//! - `code_show` by exact name and hex id prefix, multi-placement deduplication
//!   across repos, `source: true` line slicing, and non-fatal missing unit
//!   content blobs via `OP_TRY_GET_BLOB`,
//! - `code_dup` exact cross-repo and same-repo duplicate grouping with
//!   `min_lines` and `cross_repo` filtering,
//! - `code_stats` per-revision unit/placement/parse-failure/kind tallies,
//! - tolerant partial-cover reads with unread-foundation notes, argument
//!   validation and missing-role refusals, and default `RustDepKit`
//!   compilation with zero mirrored `code::*` pins.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::code::{
    self, extract, mcp as hosted_mcp, navigate::store as nav_store, IntervalValue,
};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::schemas::code::{
    attrs as code_attrs, Language, DEFAULT_SCOPE_ID as CODE, EXTRACTOR_RUST_SYN_V1, KIND_UNIT,
};
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::repo::StorageFlush;
use triblespace::prelude::blobencodings::{SimpleArchive, UTF8String};
use triblespace::prelude::{genid, Fragment, Id, TryToInline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_SEARCH: &str = "erlkonig_code_search";
const SYM_FIND: &str = "erlkonig_code_find";
const SYM_USES: &str = "erlkonig_code_uses";
const SYM_SHOW: &str = "erlkonig_code_show";
const SYM_DUP: &str = "erlkonig_code_dup";
const SYM_STATS: &str = "erlkonig_code_stats";
const SYM_STRUCTURE: &str = "erlkonig_code_structure";

const SYM_DEF: &str = "erlkonig_code_definition";
const SYM_REFS: &str = "erlkonig_code_references";
const SYM_ARCH: &str = "erlkonig_code_arch";
const SYM_HISTORY: &str = "erlkonig_code_history";

/// Build the `erlkonig-code-guest` cdylib once per test binary.
static CODE_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-code-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-code-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_code_guest.dylib"
    } else {
        "liberlkonig_code_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

fn tai_point(secs: i128) -> IntervalValue {
    let ns = secs * 1_000_000_000;
    (ns, ns).try_to_inline().expect("valid point TAI interval")
}

struct CodeFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    code_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Code,
    workspace_id: Id,
    guest: Arc<LoadedFaculty>,
}

impl CodeFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let code_source = storage
            .with_store(|store, signer, _| {
                let code_source: Collection<SimpleArchive> = store
                    .collection("code", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(code_source)
            })
            .unwrap();

        let scoped = storage.with_collections(BTreeMap::from([(CODE, code_source.into())]));
        let hosted = hosted_mcp::Code::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xC0; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &CODE_IMAGE),
            &CODE_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: scoped,
            code_source,
            hosted,
            workspace_id: genid().id,
            guest,
        }
    }

    fn commit_code(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.code_source, fragment)?;
                writer.ensure_downstream(self.code_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_code(&self, fragment: Fragment) {
        self.storage
            .with_store(|store, signer, _| {
                store
                    .commit(self.code_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(())
            })
            .unwrap();
    }

    fn add_scan(
        &self,
        repo: &str,
        commit: &str,
        observed_secs: i128,
        mode: &str,
        refs: &[(&str, i128)],
        files: &[(&str, &str)],
    ) -> Id {
        let mut frag = code::law_fragment();
        let repo_h = frag.put::<UTF8String, _>(repo.to_owned());
        let commit_h = frag.put::<UTF8String, _>(commit.to_owned());
        let scan_core = code::scan_core(repo_h, commit_h);
        let scan = scan_core.root().expect("scan root");
        frag += scan_core;
        frag += code::scan_annotation(scan, tai_point(observed_secs), mode);

        for (ref_name, seen_secs) in refs {
            let ref_h = frag.put::<UTF8String, _>((*ref_name).to_owned());
            let mark_core = code::ref_mark_core(scan, ref_h);
            let mark = mark_core.root().expect("mark root");
            frag += mark_core;
            frag += code::ref_mark_seen(mark, tai_point(*seen_secs));
        }

        for (path, source) in files {
            let lang = Language::of_path(path).expect("supported language");
            let extracted = extract::extract(source, lang);
            let (unit_frag, unit) =
                code::unit_fragment(repo, path, lang, source.as_bytes(), &extracted);
            frag += unit_frag;
            frag += code::scan_holds(scan, unit);
        }

        self.commit_code(frag);
        scan
    }

    fn add_resolved_scan(
        &self,
        repo: &str,
        commit: &str,
        observed_secs: i128,
        mode: &str,
        refs: &[(&str, i128)],
        files: &[(&str, &str)],
    ) -> Id {
        let mut frag = code::law_fragment();
        let repo_h = frag.put::<UTF8String, _>(repo.to_owned());
        let commit_h = frag.put::<UTF8String, _>(commit.to_owned());
        let scan_core = code::scan_core(repo_h, commit_h);
        let scan = scan_core.root().expect("scan root");
        frag += scan_core;
        frag += code::scan_annotation(scan, tai_point(observed_secs), mode);

        for (ref_name, seen_secs) in refs {
            let ref_h = frag.put::<UTF8String, _>((*ref_name).to_owned());
            let mark_core = code::ref_mark_core(scan, ref_h);
            let mark = mark_core.root().expect("mark root");
            frag += mark_core;
            frag += code::ref_mark_seen(mark, tai_point(*seen_secs));
        }

        let mut sources = Vec::new();
        let mut units = HashMap::new();
        for (path, source) in files {
            let lang = Language::of_path(path).expect("supported language");
            let extracted = extract::extract(source, lang);
            let (unit_frag, unit) =
                code::unit_fragment(repo, path, lang, source.as_bytes(), &extracted);
            frag += unit_frag;
            frag += code::scan_holds(scan, unit);
            sources.push(((*path).to_owned(), source.as_bytes().to_vec()));
            units.insert((*path).to_owned(), unit);
        }

        nav_store::stage_scan(scan, &sources, &units, &nav_store::Fresh, |nav_frag| {
            frag += nav_frag;
            Ok(())
        })
        .expect("stage rust-nav-v1 bindings for test scan");

        self.commit_code(frag);
        scan
    }

    fn add_v1_scan(
        &self,
        repo: &str,
        commit: &str,
        observed_secs: i128,
        refs: &[(&str, i128)],
        v1_paths: &[&str],
        v2_files: &[(&str, &str)],
    ) -> Id {
        let mut frag = code::law_fragment();
        let repo_h = frag.put::<UTF8String, _>(repo.to_owned());
        let commit_h = frag.put::<UTF8String, _>(commit.to_owned());
        let scan_core = code::scan_core(repo_h, commit_h);
        let scan = scan_core.root().expect("scan root");
        frag += scan_core;
        frag += code::scan_annotation(scan, tai_point(observed_secs), "commit");

        for (ref_name, seen_secs) in refs {
            let ref_h = frag.put::<UTF8String, _>((*ref_name).to_owned());
            let mark_core = code::ref_mark_core(scan, ref_h);
            let mark = mark_core.root().expect("mark root");
            frag += mark_core;
            frag += code::ref_mark_seen(mark, tai_point(*seen_secs));
        }

        for path in v1_paths {
            let path_h = frag.put::<UTF8String, _>((*path).to_owned());
            let unit = genid();
            frag += triblespace::macros::entity! { &unit @
                triblespace::core::metadata::tag: KIND_UNIT,
                code_attrs::path: path_h,
                code_attrs::extractor: EXTRACTOR_RUST_SYN_V1,
            };
            frag += code::scan_holds(scan, unit.id);
        }

        for (path, source) in v2_files {
            let lang = Language::of_path(path).expect("supported language");
            let extracted = extract::extract(source, lang);
            let (unit_frag, unit) =
                code::unit_fragment(repo, path, lang, source.as_bytes(), &extracted);
            frag += unit_frag;
            frag += code::scan_holds(scan, unit);
        }

        self.commit_code(frag);
        scan
    }

    fn call_guest_roles(
        &self,
        symbol: &str,
        read_roles: BTreeSet<Id>,
        args: &Value,
    ) -> Result<Rendered> {
        let mut routes = BTreeMap::new();
        if read_roles.contains(&CODE) {
            routes.insert(CODE, self.code_source.into());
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
                other => panic!("unexpected part: {other:?}"),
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
        self.call_guest_roles(symbol, BTreeSet::from([CODE]), args)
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
            .call_guest(symbol, args)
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

const SHARED_HELPER_SRC: &str = r#"use alpha_crate::signal::Beacon;

/// Shared multi-line helper kept byte-identical across repositories.
pub fn shared_lattice_step(input: u64) -> u64 {
    let a = input.wrapping_add(1);
    let b = a.wrapping_mul(3);
    let c = b ^ 0x55aa;
    let d = c.rotate_left(7);
    let e = d.wrapping_add(a);
    let f = e.wrapping_sub(b);
    let g = f ^ c;
    g + 42
}

/// Core learner state.
pub struct Learner {
    pub steps: u64,
}
"#;

const SHORT_DUP_SRC: &str = r#"/// Tiny duplicate below default 8-line floor.
pub fn tiny_dup(x: u64) -> u64 {
    x + 1
}
"#;

fn populate_corpus(fx: &CodeFixture) {
    // Repo alpha: old main commit.
    fx.add_scan(
        "alpha",
        "11111111aaaa0000",
        1_700_000_100,
        "commit",
        &[("main", 1_700_000_100)],
        &[(
            "src/legacy.rs",
            "/// Old definition removed before latest main.\npub fn retired_probe() -> bool {\n    true\n}\n",
        )],
    );

    // Build a file with 62 functions mentioning `CommonToken` to exercise the >=60 spread caveat.
    let mut noisy_src = String::from("use common_root::Thing;\n\npub struct CommonToken;\n\n");
    for idx in 0..62 {
        noisy_src.push_str(&format!(
            "pub fn use_common_{idx}(_t: CommonToken) -> usize {{ {idx} }}\n"
        ));
    }

    // Repo alpha: newer main commit + lane/x ref mark + broken file for parse_failures.
    fx.add_scan(
        "alpha",
        "22222222bbbb0000",
        1_700_000_200,
        "head",
        &[("main", 1_700_000_250), ("lane/x", 1_700_000_260)],
        &[
            ("src/lib.rs", SHARED_HELPER_SRC),
            ("src/short_a.rs", SHORT_DUP_SRC),
            ("src/short_b.rs", SHORT_DUP_SRC),
            ("src/noisy.rs", &noisy_src),
            ("src/broken.rs", "pub fn broken_syntax( -> {\n"),
        ],
    );

    // Repo alpha: worktree scan.
    fx.add_scan(
        "alpha",
        "worktree:deadbeef01234567",
        1_700_000_300,
        "worktree",
        &[],
        &[(
            "src/wip.rs",
            "/// Worktree-only helper.\npub fn wip_only() -> u32 {\n    7\n}\n",
        )],
    );

    // Repo beta: NO `main` mark — exercises newest-observed fallback + cross-repo exact duplicate.
    fx.add_scan(
        "beta",
        "33333333cccc0000",
        1_700_000_150,
        "commit",
        &[],
        &[(
            "src/mirror.rs",
            &format!("{SHARED_HELPER_SRC}\npub struct Builder;\n"),
        )],
    );
}

#[test]
fn code_guest_matches_hosted_across_all_five_pure_pile_tools() {
    let fx = CodeFixture::new();

    // Empty pile: every tool emits the exact "searched NOTHING" provenance footer.
    fx.assert_parity("code_find", SYM_FIND, &json!({"name": "Anything"}));
    fx.assert_parity("code_uses", SYM_USES, &json!({"identifier": "Anything"}));
    fx.assert_parity(
        "code_uses",
        SYM_USES,
        &json!({"identifier": "std", "imports": true}),
    );
    fx.assert_parity("code_dup", SYM_DUP, &json!({}));
    fx.assert_parity("code_stats", SYM_STATS, &json!({}));

    populate_corpus(&fx);

    // 1. code_find: exact hits, filters, ABSENT with camelCase near-misses, and revision selectors.
    let found = fx.assert_parity("code_find", SYM_FIND, &json!({"name": "shared_lattice_step"}));
    assert!(found.text.contains("shared_lattice_step — 2 declaration(s)"));
    assert!(found.text.contains("alpha@22222222 (main)"));
    assert!(found.text.contains("beta@33333333 (newest observed; no scan of this repository is marked main)"));

    fx.assert_parity(
        "code_find",
        SYM_FIND,
        &json!({"name": "shared_lattice_step", "repo": "alpha", "kind": "fn"}),
    );
    let absent = fx.assert_parity("code_find", SYM_FIND, &json!({"name": "LearnerBuilder"}));
    assert!(absent.text.contains("LearnerBuilder — ABSENT"));
    assert!(absent.text.contains("nearby (NOT answers; name-similar declarations):"));
    assert!(absent.text.contains("Learner"));
    assert!(absent.text.contains("Builder"));

    fx.assert_parity(
        "code_find",
        SYM_FIND,
        &json!({"name": "retired_probe", "at": "alpha@11111111"}),
    );
    fx.assert_parity(
        "code_find",
        SYM_FIND,
        &json!({"name": "wip_only", "at": "worktree"}),
    );
    fx.assert_parity(
        "code_find",
        SYM_FIND,
        &json!({"name": "Learner", "at": "alpha@ref:lane/x"}),
    );

    // 2. code_uses: exact mentions, kind filter, imports count, NOT NAMED ANYWHERE, and >=60 caveat.
    fx.assert_parity("code_uses", SYM_USES, &json!({"identifier": "Beacon"}));
    fx.assert_parity(
        "code_uses",
        SYM_USES,
        &json!({"identifier": "alpha_crate", "imports": true}),
    );
    fx.assert_parity(
        "code_uses",
        SYM_USES,
        &json!({"identifier": "never_named_anywhere_xyz"}),
    );
    let spread = fx.assert_parity("code_uses", SYM_USES, &json!({"identifier": "CommonToken"}));
    assert!(spread.text.contains("`mentions` is UNRESOLVED:"));
    fx.assert_parity(
        "code_uses",
        SYM_USES,
        &json!({"identifier": "CommonToken", "kind": "struct", "repo": "alpha"}),
    );

    // 3. code_show: by name, multi-placement, with source, and by hex prefix.
    let shown = fx.assert_parity(
        "code_show",
        SYM_SHOW,
        &json!({"selector": "shared_lattice_step", "source": true}),
    );
    assert!(shown.text.contains("placed in 2 location(s)"));
    assert!(shown.text.contains("pub fn shared_lattice_step(input: u64) -> u64 {"));
    let item_hex = shown
        .text
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("item "))
        .expect("item <hex> header")
        .to_owned();
    fx.assert_parity(
        "code_show",
        SYM_SHOW,
        &json!({"selector": &item_hex[..8], "source": false, "repo": "beta"}),
    );

    // 4. code_dup: default min_lines=8 (only shared_lattice_step), min_lines=2 (adds tiny_dup),
    //    and cross_repo=true (keeps shared_lattice_step, drops same-repo tiny_dup).
    let dup_default = fx.assert_parity("code_dup", SYM_DUP, &json!({}));
    assert!(dup_default.text.contains("fn shared_lattice_step — 2 placement(s)"));
    assert!(!dup_default.text.contains("tiny_dup"));

    let dup_low = fx.assert_parity("code_dup", SYM_DUP, &json!({"min_lines": 2}));
    assert!(dup_low.text.contains("tiny_dup"));

    let dup_cross = fx.assert_parity(
        "code_dup",
        SYM_DUP,
        &json!({"min_lines": 2, "cross_repo": true}),
    );
    assert!(dup_cross.text.contains("shared_lattice_step"));
    assert!(!dup_cross.text.contains("tiny_dup"));

    // 5. code_stats: full corpus + single-repo + revision selector.
    let stats = fx.assert_parity("code_stats", SYM_STATS, &json!({}));
    assert!(stats.text.contains("1 parse failure(s)"));
    fx.assert_parity(
        "code_stats",
        SYM_STATS,
        &json!({"repo": "alpha", "at": "ref:lane/x"}),
    );
}

#[test]
fn code_guest_tolerates_missing_unit_content_blob_on_source_show() {
    let fx = CodeFixture::new();
    let src = "/// Source whose content blob is deliberately omitted.\npub fn ghost_body() -> u32 {\n    9\n}\n";
    let lang = Language::Rust;
    let extracted = extract::extract(src, lang);
    let (unit_frag, unit) =
        code::unit_fragment("gamma", "src/ghost.rs", lang, src.as_bytes(), &extracted);

    // Strip ONLY the raw content blob while keeping the unit facts and text blobs intact.
    let content_handle = code::bytes_handle(src.as_bytes());
    let (unit_facts, mut unit_blobs) = unit_frag.into_facts_and_blobs();
    let mut filtered_blobs = triblespace::core::blob::MemoryBlobStore::new();
    for (handle, blob) in triblespace::core::repo::SnapshotSource::snapshot(&mut unit_blobs)
        .unwrap()
        .iter()
    {
        if handle.raw != content_handle.raw {
            filtered_blobs.insert(blob);
        }
    }
    let mut rebuilt = Fragment::empty();
    let repo_h = rebuilt.put::<UTF8String, _>("gamma".to_owned());
    let commit_h = rebuilt.put::<UTF8String, _>("44444444dddd0000".to_owned());
    let scan_core = code::scan_core(repo_h, commit_h);
    let scan = scan_core.root().unwrap();
    rebuilt += code::law_fragment();
    rebuilt += scan_core;
    rebuilt += code::scan_annotation(scan, tai_point(1_700_000_400), "head");
    rebuilt += code::scan_holds(scan, unit);
    rebuilt += Fragment::from_facts_and_blobs(unit_facts, filtered_blobs);
    fx.commit_code(rebuilt);

    // Hosted and guest both skip the missing raw content blob cleanly without failing.
    let shown = fx.assert_parity(
        "code_show",
        SYM_SHOW,
        &json!({"selector": "ghost_body", "source": true}),
    );
    assert!(shown.text.contains("ghost_body"));
    assert!(!shown.text.contains("pub fn ghost_body() -> u32 {"));
}

#[test]
fn code_guest_tolerates_partial_cover_and_reports_unread_notes() {
    let fx = CodeFixture::new();
    populate_corpus(&fx);

    // Commit an unmaintained raw foundation so the maintained Rank9 index has one unread foundation.
    let mut extra = Fragment::empty();
    let repo_h = extra.put::<UTF8String, _>("delta".to_owned());
    let commit_h = extra.put::<UTF8String, _>("55555555eeee0000".to_owned());
    let scan_core = code::scan_core(repo_h, commit_h);
    let scan = scan_core.root().unwrap();
    extra += scan_core;
    extra += code::scan_annotation(scan, tai_point(1_700_000_500), "commit");
    fx.raw_commit_code(extra);

    let history = json!({"name":"value","at":"alpha@ref:main"});
    let hosted = fx.call_hosted("code_history", &history).unwrap_err();
    let guest = fx.call_guest(SYM_HISTORY, &history).unwrap_err();
    assert!(hosted.to_string().contains("cannot infer history from partial facts"), "{hosted}");
    assert!(guest.to_string().contains("selected foundation"), "{guest}");

    let hosted = fx
        .call_hosted("code_stats", &json!({}))
        .expect("hosted tolerant stats");
    let guest = fx
        .call_guest(SYM_STATS, &json!({}))
        .expect("guest tolerant stats");
    assert_eq!(guest.text, hosted.text);
    assert!(
        !hosted.notes.is_empty() && !guest.notes.is_empty(),
        "both hosted and guest must report the unread foundation"
    );
    assert!(
        guest.notes[0].contains("could not be loaded"),
        "expected unread foundation note, got {:?}",
        guest.notes
    );
}

#[test]
fn code_guest_refuses_unknown_arguments_and_missing_role() {
    let fx = CodeFixture::new();

    // Missing required argument.
    assert!(fx.call_guest(SYM_FIND, &json!({})).is_err());
    assert!(fx.call_guest(SYM_USES, &json!({})).is_err());
    assert!(fx.call_guest(SYM_SHOW, &json!({})).is_err());

    // Unknown argument refused.
    assert!(fx
        .call_guest(SYM_STATS, &json!({"bogus": true}))
        .is_err());

    // Negative min_lines refused.
    assert!(fx
        .call_guest(SYM_DUP, &json!({"min_lines": -1}))
        .is_err());

    // Unknown arg and negative limit on code_structure refused.
    assert!(fx
        .call_guest(SYM_STRUCTURE, &json!({"bogus": true}))
        .is_err());
    assert!(fx
        .call_guest(SYM_STRUCTURE, &json!({"limit": -1}))
        .is_err());

    // Missing code role refused.
    let missing_role = fx
        .call_guest_roles(SYM_STATS, BTreeSet::new(), &json!({}))
        .unwrap_err();
    let missing_struct_role = fx
        .call_guest_roles(SYM_STRUCTURE, BTreeSet::new(), &json!({}))
        .unwrap_err();
    assert!(
        missing_struct_role.to_string().contains("unconfigured"),
        "unexpected error: {missing_struct_role}"
    );
    assert!(
        missing_role.to_string().contains("unconfigured"),
        "unexpected error: {missing_role}"
    );

    // Unknown code_show selector refused.
    let missing_item = fx
        .call_guest(SYM_SHOW, &json!({"selector": "nonexistent_symbol"}))
        .unwrap_err();
    assert!(
        missing_item
            .to_string()
            .contains("no catalogued item matches"),
        "unexpected error: {missing_item}"
    );
}

#[test]
fn code_guest_compiles_via_default_rust_dep_kit_and_runs() {
    let mut fx = CodeFixture::new();
    populate_corpus(&fx);

    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("code-kit");
    let rust_tc = RustToolchain::discover().expect("discover rustc toolchain");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    // Compile the actual publish layout without rewriting any module paths.
    let manifest = guest_manifest::parse_cargo_toml_manifest(
        &std::fs::read_to_string(guests_dir.join("code/Cargo.toml")).unwrap(),
    )
    .unwrap();
    let app = guests_dir.parent().unwrap();
    let sources: Vec<_> = manifest
        .files
        .iter()
        .map(|file| {
            let root = match file.repo.as_str() {
                "erlkonig-app" => app.to_owned(),
                "faculties" => app.join("../faculties"),
                repo => panic!("unexpected source repository {repo}"),
            };
            (
                file.path.as_str(),
                std::fs::read_to_string(root.join(&file.source_path)).unwrap(),
            )
        })
        .collect();
    let files = fx
        .storage
        .with_store(|store, _, _| {
            let mut files = Vec::new();
            for &(path, ref text) in &sources {
                files.push(RustSourceFile {
                    path,
                    blob_handle: store.put(text.clone()).map_err(|e| anyhow!("{e:?}"))?,
                });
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
            .map(|tool| FacultyExportSpec::host_bytes(tool.entry_symbol.as_str()))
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
        &sources,
        scratch.path(),
    )
    .expect("compile code guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    fx.assert_parity("code_find", SYM_FIND, &json!({"name": "shared_lattice_step"}));
    fx.assert_parity("code_uses", SYM_USES, &json!({"identifier": "Beacon"}));
    fx.assert_parity(
        "code_show",
        SYM_SHOW,
        &json!({"selector": "shared_lattice_step", "source": true}),
    );
    fx.assert_parity("code_dup", SYM_DUP, &json!({"cross_repo": true}));
    fx.assert_parity("code_stats", SYM_STATS, &json!({}));
    fx.assert_parity(
        "code_structure",
        SYM_STRUCTURE,
        &json!({"repo": "alpha", "holds": ["u64"], "uml": true}),
    );
    let files = [(
        "src/lib.rs",
        "fn start() {}\nfn run() { start(); start(); }",
    )];
    fx.add_resolved_scan("kit", "aaaa1111", 1_700_000_000, "commit", &[], &files);
    let mut pos = json!({"repo":"kit", "file":"src/lib.rs", "line":2, "column":12});
    let def = fx.assert_parity("code_definition", SYM_DEF, &pos);
    assert!(def.text.contains("fn start  src/lib.rs:1:4"));
    pos["limit"] = json!(1);
    let refs = fx.assert_parity("code_references", SYM_REFS, &pos);
    assert!(refs.text.contains("more (raise --limit)"));
    check_history(&fx);
    check_arch(&fx);
    fx.call_hosted("code_index", &json!({})).unwrap();
    let result = fx.assert_parity("code_search", SYM_SEARCH, &json!({"query":"sharedLatticeStep"}));
    assert!(result.text.contains("shared_lattice_step"));
}

#[test]
fn code_structure_guest_matches_hosted_across_containment_uml_and_revisions() {
    let fx = CodeFixture::new();

    // 0 matching scans refused on both hosted and guest.
    let h_empty = fx.call_hosted("code_structure", &json!({})).unwrap_err();
    let g_empty = fx.call_guest(SYM_STRUCTURE, &json!({})).unwrap_err();
    assert!(
        h_empty.to_string().contains("no catalogued revision matches")
            && g_empty.to_string().contains("no catalogued revision matches"),
        "hosted={h_empty:?}, guest={g_empty:?}"
    );

    const OLD_LIB: &str = r#"pub mod leaf;
pub mod mid;
pub mod top;
"#;
    const OLD_LEAF: &str = r#"use std::collections::{BTreeMap, BTreeSet};

pub struct LeafMap {
    pub inner: BTreeMap<String, u64>,
}

pub type SetAlias = BTreeSet<u32>;

pub struct OldOnly {
    pub marker: OldTarget,
}

pub struct OldTarget {
    pub id: u64,
}

/// Lexical-only mention of BTreeMap inside a where bound without holding a BTreeMap field.
pub struct LexicalOnly<T>
where
    T: From<BTreeMap<u8, u8>>,
{
    pub raw: T,
}
"#;
    const OLD_MID: &str = r#"use crate::leaf::{LeafMap, SetAlias};

pub struct BetaMid {
    pub leaf: LeafMap,
}

pub struct AlphaMid {
    pub leaf: LeafMap,
}

pub struct LongHopB {
    pub leaf: LeafMap,
}

pub struct LongHopA {
    pub b: LongHopB,
}

pub struct AliasHolder {
    pub s: SetAlias,
}
"#;
    const OLD_TOP: &str = r#"use crate::leaf::LeafMap;
use crate::mid::{AliasHolder, AlphaMid, BetaMid, LongHopA};

pub struct ShortestTest {
    pub long: LongHopA,
    pub beta: BetaMid,
    pub alpha: AlphaMid,
}

pub struct AliasOuter {
    pub h: AliasHolder,
}

pub fn inspect(t: &ShortestTest) -> &LeafMap {
    &t.alpha.leaf
}
"#;

    // Older scan of `omega` reaches BTreeMap/BTreeSet/OldTarget with two equal-length
    // short routes (AlphaMid vs BetaMid) and one longer 3-hop route (LongHopA -> LongHopB).
    fx.add_resolved_scan(
        "omega",
        "1111aaaa00001111",
        1_700_000_100,
        "commit",
        &[("old-scan", 1_700_000_100)],
        &[
            ("src/lib.rs", OLD_LIB),
            ("src/leaf.rs", OLD_LEAF),
            ("src/mid.rs", OLD_MID),
            ("src/top.rs", OLD_TOP),
        ],
    );

    // Newer `main` scan of `omega` removes BTreeMap, BTreeSet, and OldOnly/OldTarget.
    const NEW_LIB: &str = r#"pub mod leaf;
pub mod top;
"#;
    const NEW_LEAF: &str = r#"pub struct LeafMap {
    pub count: u64,
}
"#;
    const NEW_TOP: &str = r#"use crate::leaf::LeafMap;

pub struct ShortestTest {
    pub leaf: LeafMap,
}

pub fn inspect(t: &ShortestTest) -> &LeafMap {
    &t.leaf
}
"#;
    fx.add_resolved_scan(
        "omega",
        "2222bbbb00002222",
        1_700_000_200,
        "commit",
        &[("main", 1_700_000_200)],
        &[
            ("src/lib.rs", NEW_LIB),
            ("src/leaf.rs", NEW_LEAF),
            ("src/top.rs", NEW_TOP),
        ],
    );

    // 1. Newer `main` scan must NOT inherit older scan's BTreeMap / OldTarget containment.
    let new_main = fx.assert_parity(
        "code_structure",
        SYM_STRUCTURE,
        &json!({
            "repo": "omega",
            "holds": [" BTreeMap ", "", "OldTarget", "BTreeMap"],
            "uml": true
        }),
    );
    assert!(new_main.text.contains("rust-nav-v1 covered"));
    assert!(new_main.text.contains("direct field_type: 0 · direct alias_type: 0 · transitive-only: 0"));

    // 2. Older scan (`at: "omega@1111aaaa"` and `at: "omega@ref:old-scan"`) reaches targets,
    //    picks shortest deterministic witness (`src/mid.rs::AlphaMid -> src/leaf.rs::LeafMap`),
    //    traces through type alias (`AliasOuter -> src/mid.rs::AliasHolder -> src/leaf.rs::SetAlias`),
    //    eliminates lexical-only `LexicalOnly`, and emits Mermaid composes + uses edges.
    let old_full = fx.assert_parity(
        "code_structure",
        SYM_STRUCTURE,
        &json!({
            "at": "omega@1111aaaa",
            "holds": [" BTreeSet ", "", "BTreeMap", "OldTarget", "BTreeMap"],
            "uml": true
        }),
    );
    assert!(old_full.text.contains("direct field_type:"));
    assert!(old_full.text.contains("direct alias_type:"));
    assert!(old_full.text.contains("src/leaf.rs :: SetAlias (type) -> BTreeSet"));
    assert!(
        old_full.text.contains(
            "src/top.rs :: ShortestTest (struct) -> BTreeMap  [via src/mid.rs::AlphaMid -> src/leaf.rs::LeafMap]"
        ),
        "expected shortest deterministic witness via AlphaMid, got:
{}",
        old_full.text
    );
    assert!(
        old_full.text.contains("src/top.rs :: AliasOuter (struct) -> BTreeSet"),
        "expected transitive hit through type alias, got:
{}",
        old_full.text
    );
    assert!(
        old_full.text.contains("lexical-only mentions eliminated:")
            && old_full.text.contains("src/leaf.rs :: LexicalOnly (mentions BTreeMap)"),
        "expected lexical-only elimination for LexicalOnly, got:
{}",
        old_full.text
    );
    assert!(old_full.text.contains("```mermaid"));
    assert!(old_full.text.contains("*--"));
    assert!(old_full.text.contains("..>"));

    // 3. Same older scan via `ref:old-scan` + `path_prefix` + `limit: 1` truncation + `limit: 0` unlimited + `uml: false` + `path_prefix: ""`.
    let limited = fx.assert_parity(
        "code_structure",
        SYM_STRUCTURE,
        &json!({
            "at": "omega@ref:old-scan",
            "holds": ["BTreeMap"],
            "path_prefix": "src/top",
            "uml": true,
            "limit": 1
        }),
    );
    assert!(limited.text.contains("  path filter: src/top"));
    assert!(limited.text.contains("showing 1/"));

    fx.assert_parity(
        "code_structure",
        SYM_STRUCTURE,
        &json!({
            "at": "omega@ref:old-scan",
            "holds": ["BTreeMap"],
            "path_prefix": "",
            "uml": true,
            "limit": 0
        }),
    );
    fx.assert_parity(
        "code_structure",
        SYM_STRUCTURE,
        &json!({
            "at": "omega@ref:old-scan",
            "holds": ["BTreeMap"],
            "path_prefix": "src/top",
            "uml": false
        }),
    );

    // 4. Scan without rust-nav-v1 coverage mark reports `rust-nav-v1 absent` note.
    fx.add_scan(
        "nonav",
        "3333cccc00003333",
        1_700_000_300,
        "commit",
        &[("main", 1_700_000_300)],
        &[("src/lib.rs", "pub struct Boxed { pub m: BTreeMap<u8, u8> }")],
    );
    let nonav = fx.assert_parity(
        "code_structure",
        SYM_STRUCTURE,
        &json!({"repo": "nonav", "holds": ["BTreeMap"]}),
    );
    assert!(nonav.text.contains("rust-nav-v1 absent"));
    assert!(nonav.text.contains("note: scan lacks rust-nav-v1 coverage mark"));

    // 5. Multiple matching revisions refused on both hosted and guest.
    let h_multi = fx.call_hosted("code_structure", &json!({})).unwrap_err();
    let g_multi = fx.call_guest(SYM_STRUCTURE, &json!({})).unwrap_err();
    assert!(
        h_multi.to_string().contains("revisions match")
            && g_multi.to_string().contains("revisions match"),
        "hosted={h_multi:?}, guest={g_multi:?}"
    );

    // 6. Partial v2 scan (1/2) emits v2 coverage warning; v1-only scan (0/1) refuses `holds`
    //    while still succeeding when `holds` is empty.
    fx.add_v1_scan(
        "mixed",
        "4444dddd00004444",
        1_700_000_400,
        &[("main", 1_700_000_400)],
        &["src/old.rs"],
        &[("src/new.rs", "pub struct Fresh { pub m: BTreeMap<u8, u8> }")],
    );
    let mixed = fx.assert_parity(
        "code_structure",
        SYM_STRUCTURE,
        &json!({"repo": "mixed", "holds": ["BTreeMap"]}),
    );
    assert!(mixed.text.contains("warning: only 1/2 units carry rust-syn-v2"));

    fx.add_v1_scan(
        "legacy",
        "5555eeee00005555",
        1_700_000_500,
        &[("main", 1_700_000_500)],
        &["src/v1.rs"],
        &[],
    );
    let h_v1 = fx
        .call_hosted("code_structure", &json!({"repo": "legacy", "holds": ["BTreeMap"]}))
        .unwrap_err();
    let g_v1 = fx
        .call_guest(SYM_STRUCTURE, &json!({"repo": "legacy", "holds": ["BTreeMap"]}))
        .unwrap_err();
    assert!(
        h_v1.to_string().contains("has 0/1 rust-syn-v2 units")
            && g_v1.to_string().contains("has 0/1 rust-syn-v2 units"),
        "hosted={h_v1:?}, guest={g_v1:?}"
    );
    fx.assert_parity(
        "code_structure",
        SYM_STRUCTURE,
        &json!({"repo": "legacy"}),
    );
}

#[test]
fn navigation_rejects_bad_positions_and_requires_code_access() {
    let fx = CodeFixture::new();
    let files = [("src/lib.rs", "pub fn start() {}")];
    fx.add_resolved_scan("demo", "aaaa1111", 1_700_000_000, "commit", &[], &files);
    let pos = json!({"file":"src/lib.rs", "line":1, "column":8});
    for (name, symbol) in [("code_definition", SYM_DEF), ("code_references", SYM_REFS)] {
        fx.assert_parity(name, symbol, &pos);
        let err = fx
            .call_guest_roles(symbol, BTreeSet::new(), &pos)
            .unwrap_err();
        assert!(err.to_string().contains("unconfigured"), "{err}");
        for (field, invalid) in [
            ("file", json!("")),
            ("line", json!(0)),
            ("column", json!(-1)),
            ("line", json!("1")),
            ("bogus", json!(true)),
            ("limit", json!(-2)),
            ("file", json!("absent.rs")),
            ("repo", json!("absent")),
        ] {
            let mut args = pos.clone();
            args[field] = invalid;
            assert!(fx.call_hosted(name, &args).is_err(), "{name} {args}");
            assert!(fx.call_guest(symbol, &args).is_err(), "{symbol} {args}");
        }
        for field in ["file", "line", "column"] {
            let mut args = pos.clone();
            args.as_object_mut().unwrap().remove(field);
            assert!(fx.call_hosted(name, &args).is_err());
            assert!(fx.call_guest(symbol, &args).is_err());
        }
    }
}

#[test]
fn navigation_keeps_syntactic_methods_in_covered_scans() {
    use triblespace::prelude::{ExclusiveId, IntoInline, entity};
    let fx = CodeFixture::new();
    let caller =
        "use crate::widget::Widget;\n\npub fn call_ping(w: Widget) -> usize {\n    w.ping()\n}\n";
    let widget = "pub struct Widget;\n\nimpl Widget {\n    pub fn ping(&self) -> usize { 1 }\n}\n";
    let files = [
        ("src/lib.rs", "pub mod caller;\npub mod widget;\n"),
        ("src/widget.rs", widget),
        ("src/caller.rs", caller),
    ];
    let old = fx.add_scan("demo", "aaaa1111", 1_700_000_000, "commit", &[], &files);
    let mut legacy = nav_store::resolution_core(old);
    let call = nav_store::occurrence_core(
        nav_unit("src/caller.rs", caller),
        (4u64, 6u64, 4u64, 10u64).to_inline(),
    );
    let id = call.root().unwrap();
    legacy += call;
    let method = legacy.put::<UTF8String, _>("method".to_owned());
    let ping = legacy.put::<UTF8String, _>("ping".to_owned());
    legacy += entity! { ExclusiveId::force_ref(&id) @
        code_attrs::role: method, code_attrs::mentions: ping, code_attrs::unresolved: method,
    };
    fx.commit_code(legacy);
    fx.add_resolved_scan(
        "demo",
        "bbbb2222",
        1_700_000_001,
        "commit",
        &[("main", 1_700_000_001)],
        &files,
    );

    for (at, expected) in [
        ("demo@aaaa1111", "UNRESOLVED (method)"),
        ("demo@ref:main", "unique syntactic candidate"),
    ] {
        let call = json!({"at":at, "file":"src/caller.rs", "line":4, "column":7});
        let def = fx.assert_parity("code_definition", SYM_DEF, &call);
        assert!(def.text.contains(expected), "{}", def.text);
        let decl = json!({"at":at, "file":"src/widget.rs", "line":4, "column":12});
        let refs = fx.assert_parity("code_references", SYM_REFS, &decl);
        assert_eq!(
            refs.text.contains("src/caller.rs:4:7"),
            at == "demo@ref:main",
            "{}",
            refs.text
        );
    }
    // A cross-file path binding uses v1 name facts even under v2 coverage.
    let pos = json!({"file":"src/caller.rs","line":3,"column":21});
    let def = fx.assert_parity("code_definition", SYM_DEF, &pos);
    assert!(def.text.contains("relies on"), "{}", def.text);
    fx.assert_parity("code_references", SYM_REFS, &pos);
}

fn nav_unit(path: &str, source: &str) -> Id {
    code::unit_core(
        code::text_handle("demo"),
        code::text_handle(path),
        code::bytes_handle(source.as_bytes()),
    )
    .root()
    .unwrap()
}

#[test]
fn navigation_isolates_compiler_targets_and_reports_conflict() {
    use nav_store::{CompilerResolution, CompilerSite, CompilerTarget};
    let fx = CodeFixture::new();
    let lib = "pub mod provider;\npub mod caller;\n";
    let caller = concat!(
        "use crate::provider::Carrier;\n",
        "pub fn run() -> u32 {\n",
        "    let x = crate::provider::make().take();\n",
        "    x.play()\n",
        "}\n",
    );
    let provider_r1 = concat!(
        "pub struct Alpha;\n",
        "impl Alpha {\n",
        "    pub fn play(&self) -> u32 { 1 }\n",
        "}\n",
        "pub struct Beta;\n",
        "impl Beta {\n",
        "    pub fn play(&self) -> u32 { 2 }\n",
        "}\n",
        "pub trait Carrier {\n",
        "    type Output<K>;\n",
        "    fn take(self) -> Self::Output<u8>;\n",
        "}\n",
        "pub struct Boxed;\n",
        "impl Carrier for Boxed {\n",
        "    type Output<K> = Alpha;\n",
        "    fn take(self) -> Self::Output<u8> { Alpha }\n",
        "}\n",
        "pub fn make() -> Boxed { Boxed }\n",
    );
    let provider_r2 = provider_r1
        .replace("type Output<K> = Alpha;", "type Output<K> = Beta;")
        .replace(
            "fn take(self) -> Self::Output<u8> { Alpha }",
            "fn take(self) -> Self::Output<u8> { Beta }",
        );

    let scan = |commit, time, provider: &str| {
        fx.add_resolved_scan(
            "demo",
            commit,
            time,
            "commit",
            &[],
            &[
                ("src/lib.rs", lib),
                ("src/provider.rs", provider),
                ("src/caller.rs", caller),
            ],
        )
    };
    let r1 = scan("aaaa1111", 1_700_000_001, provider_r1);
    let r2 = scan("bbbb2222", 1_700_000_002, &provider_r2);
    scan("cccc3333", 1_700_000_003, &provider_r2);

    let bind = |scan, provider: &str, line, receiver: &str| {
        let resolution = CompilerResolution {
            site: CompilerSite {
                unit: nav_unit("src/caller.rs", caller),
                range: (4, 6, 4, 10),
                role: "method".into(),
                spelling: "play".into(),
            },
            target: CompilerTarget {
                unit: nav_unit("src/provider.rs", provider),
                range: (line, 11, line, 15),
                kind: "method".into(),
                name: "play".into(),
                qualified: Some(format!("provider::{receiver}::play")),
            },
        };
        let mut facts = Fragment::empty();
        nav_store::stage_compiler_bindings(scan, &[resolution], |fragment| {
            facts += fragment;
            Ok(())
        })
        .unwrap();
        fx.commit_code(facts);
    };
    bind(r1, provider_r1, 3, "Alpha");
    bind(r2, &provider_r2, 7, "Beta");

    let call = |at: &str| json!({"at":at,"file":"src/caller.rs","line":4,"column":7});
    for (at, target, line) in [("aaaa1111", "Alpha", 3), ("bbbb2222", "Beta", 7)] {
        let def = fx.assert_parity("code_definition", SYM_DEF, &call(at));
        assert!(
            def.text.contains(&format!(
                "provider::{target}::play  src/provider.rs:{line}:12"
            )),
            "{}",
            def.text
        );
        assert!(
            def.text
                .contains("compiler-checked in this revision (rustc-v1")
        );
        fx.assert_parity("code_references", SYM_REFS, &call(at));
        for candidate in [3, 7] {
            let decl = json!({"at":at,"file":"src/provider.rs","line":candidate,"column":12});
            let refs = fx.assert_parity("code_references", SYM_REFS, &decl);
            let hit = refs.text.lines().any(|row| {
                row.trim_start().starts_with("src/caller.rs:4:7 ") && !row.contains(" -> ")
            });
            assert_eq!(hit, line == candidate, "{}", refs.text);
        }
    }

    // Keep the second observation alongside the first one on R1 alone.
    bind(r1, provider_r1, 7, "Beta");
    for (at, verdict) in [
        ("aaaa1111", "CONFLICTING stored answers (2)"),
        ("cccc3333", "UNRESOLVED (method)"),
    ] {
        let def = fx.assert_parity("code_definition", SYM_DEF, &call(at));
        assert!(def.text.contains(verdict), "{}", def.text);
        let refs = fx.assert_parity("code_references", SYM_REFS, &call(at));
        assert!(
            refs.text
                .contains("no references: the selection does not bind to one declaration")
        );
    }
    let beta = fx.assert_parity("code_definition", SYM_DEF, &call("bbbb2222"));
    assert!(beta.text.contains("provider::Beta::play"));
}

#[test]
fn compiler_only_scan_reports_external_target_without_guessing_local_references() {
    use nav_store::{CompilerExternalResolution, CompilerExternalTarget, CompilerSite};
    let fx = CodeFixture::new();
    let src = "fn go() { util::run(); }";
    let scan = fx.add_scan(
        "demo",
        "aaaa1111",
        1_700_000_000,
        "commit",
        &[],
        &[("src/lib.rs", src)],
    );
    let pos = json!({"file":"src/lib.rs","line":1,"column":17});
    for (name, symbol) in [("code_definition", SYM_DEF), ("code_references", SYM_REFS)] {
        let hosted = fx.call_hosted(name, &pos).unwrap_err();
        let guest = fx.call_guest(symbol, &pos).unwrap_err();
        for err in [hosted, guest] {
            assert!(
                err.to_string().contains("has no stored Rust bindings"),
                "{err}"
            );
        }
    }

    let unit = nav_unit("src/lib.rs", src);
    let ext = CompilerExternalResolution {
        site: CompilerSite {
            unit,
            range: (1, 16, 1, 19),
            role: "call".into(),
            spelling: "run".into(),
        },
        target: CompilerExternalTarget {
            crate_name: "util".into(),
            qualified: "util::run".into(),
            kind: "fn".into(),
        },
    };
    let mut facts = Fragment::empty();
    nav_store::stage_compiler_facts(scan, &[unit], &[], &[ext], |fragment| {
        facts += fragment;
        Ok(())
    })
    .unwrap();
    fx.commit_code(facts);
    let def = fx.assert_parity("code_definition", SYM_DEF, &pos);
    assert!(def.text.contains("EXTERNAL fn util::run"), "{}", def.text);
    let refs = fx.assert_parity("code_references", SYM_REFS, &pos);
    assert!(refs.text.contains("no references:"));
}

fn check_history(fx: &CodeFixture) {
    use triblespace::prelude::entity;

    // A diamond with one unchanged branch. The merge takes the second
    // parent's body, but the new version must still remember both parents.
    let tree = |oid: &str, body: &str, parents: &[Id]| {
        let path = "src/history.rs";
        let scan = fx.add_scan("demo", oid, 1_700_000_000, "commit", &[], &[(path, body)]);
        let unit = nav_unit(path, body);
        let mut links = Fragment::empty();
        for (i, parent) in parents.iter().enumerate() {
            links += entity! {
                code_attrs::git_parent: parent,
                code_attrs::parent_position: i as u64,
            };
        }
        let observation = entity! {
            code_attrs::git_scan: &scan,
            code_attrs::parent_link*: links,
            code_attrs::holds: &unit,
            code_attrs::skipped_files: 0u64,
        };
        let id = observation.root().unwrap();
        fx.commit_code(observation);
        id
    };
    let old = "fn value() -> u8 { 1 }";
    let new = "fn value() -> u8 { 2 }";
    let root = tree("aa001111", old, &[]);
    let same = tree("aa002222", old, &[root]);
    let changed = tree("bb003333", new, &[root]);
    tree("cc004444", new, &[same, changed]);
    let args = json!({"name":"value","at":"demo@cc004444"});
    let report = fx.assert_parity("code_history", SYM_HISTORY, &args).text;
    assert!(report.contains("4 reachable Git commits"), "{report}");
    assert!(report.contains("commit cc004444 parents [aa002222,bb003333]"));
    assert!(report.contains(" inherited version="));
    assert!(report.lines().any(|line| line.contains(" p1=different(")
        && line.contains(" p2=same(")
        && line.contains(" predecessors=[")));
    fx.assert_parity(
        "code_history",
        SYM_HISTORY,
        &json!({"name":"absent","at":"demo@bb00"}),
    );
}

#[test]
fn code_history_follows_ordered_parents_and_refuses_uncertain_tips() {
    let fx = CodeFixture::new();
    check_history(&fx);
    fx.add_scan("demo", "ff005555", 1_700_000_001, "commit", &[], &[]);
    for (at, reason) in [
        ("aa00", "history needs one revision, selected 2"),
        ("deadbeef", "history needs one revision, selected 0"),
        ("ff005555", "expected one imported Git tree"),
    ] {
        let args = json!({"name":"value","at":at});
        let hosted = fx
            .call_hosted("code_history", &args)
            .unwrap_err()
            .to_string();
        let guest = fx.call_guest(SYM_HISTORY, &args).unwrap_err().to_string();
        assert!(hosted.contains(reason), "{hosted}");
        assert!(guest.contains(&hosted), "{guest}");
    }
    for args in [
        json!({"name":"value"}),
        json!({"at":"aa001111"}),
        json!({"name":"value","at":1}),
        json!({"name":"value","at":"aa001111","extra":false}),
    ] {
        assert!(fx.call_hosted("code_history", &args).is_err());
        assert!(fx.call_guest(SYM_HISTORY, &args).is_err());
    }
}

fn check_arch(fx: &CodeFixture) {
    use nav_store::{
        CompilerExternalResolution, CompilerExternalTarget, CompilerResolution, CompilerSite,
        CompilerTarget,
    };
    let files = [
        ("src/main.rs", "fn top() { bridge(); }"),
        ("src/api/mod.rs", "fn bridge() { inner(); }"),
        ("src/helper.rs", "fn inner() { alias::read(); }"),
        ("src/unused.rs", "fn unused() {}"),
    ];
    let scan = fx.add_scan("demo", "ee001234", 1_700_000_001, "commit", &[], &files);
    let at = "demo@ee001234";
    let mut args = json!({"at":at,"rules":[{"crate":"canonical"}]});
    for err in [
        fx.call_hosted("code_arch", &args).unwrap_err(),
        fx.call_guest(SYM_ARCH, &args).unwrap_err(),
    ] {
        assert!(err.to_string().contains("rustc-v1"), "{err}");
    }
    let units = files.map(|(path, src)| nav_unit(path, src));
    let local = |i: usize, col: u64, name: &str| {
        let len = name.len() as u64;
        CompilerResolution {
            site: CompilerSite {
                unit: units[i],
                range: (1, col, 1, col + len),
                role: "call".into(),
                spelling: name.into(),
            },
            target: CompilerTarget {
                unit: units[i + 1],
                range: (1, 3, 1, 3 + len),
                kind: "fn".into(),
                name: name.into(),
                qualified: Some(format!("demo::{name}")),
            },
        }
    };
    // rustc resolves --extern alias=... to the canonical target.
    let ext = CompilerExternalResolution {
        site: CompilerSite {
            unit: units[2],
            range: (1, 20, 1, 24),
            role: "call".into(),
            spelling: "read".into(),
        },
        target: CompilerExternalTarget {
            crate_name: "canonical".into(),
            qualified: "canonical::read".into(),
            kind: "fn".into(),
        },
    };
    let mut facts = Fragment::empty();
    nav_store::stage_compiler_facts(
        scan,
        &units[..3],
        &[local(0, 11, "bridge"), local(1, 14, "inner")],
        &[ext],
        |fragment| {
            facts += fragment;
            Ok(())
        },
    )
    .unwrap();
    fx.commit_code(facts);
    let report = fx.assert_parity("code_arch", SYM_ARCH, &args).text;
    assert!(report.contains("coverage: 3/4 Rust units"), "{report}");
    assert!(report.contains("uncovered Rust units (unknown, 1): src/unused.rs"));
    assert!(
        report.contains("1 direct violation(s), 2 transitive violation(s)"),
        "{report}"
    );
    assert!(report.contains("canonical::read"));
    args["lean_certificate"] = json!(true);
    args["rules"] = json!([
        {"crate":"canonical"},
        {"crate":"canonical","allow":["src/api"],"roles":["call"],"symbol_prefix":"canonical::read"},
        {"crate":"canonical","transitive":false},
        {"crate":"canonical","allow":["src/helper.rs"]},
        {"crate":"alias"},
        {"crate":"canonical","roles":["type"]},
        {"crate":"canonical","symbol_prefix":"canonical::rea"}
    ]);
    let report = fx.assert_parity("code_arch", SYM_ARCH, &args).text;
    assert!(report.contains("1 direct violation(s), 2 transitive violation(s)"));
    assert_eq!(
        report
            .matches("1 direct violation(s), 0 transitive violation(s)")
            .count(),
        2
    );
    assert_eq!(report.matches("1 allowed use(s)").count(), 1);
    assert_eq!(
        report
            .matches("0 allowed use(s), 0 direct violation(s)")
            .count(),
        3
    );
    assert!(report.contains("import CodeArchCert\n"));
}

#[test]
fn code_arch_checks_canonical_targets_boundaries_and_certificates() {
    let fx = CodeFixture::new();
    check_arch(&fx);
    for (symbol, args) in [
        (SYM_ARCH, json!({"rules":[{"crate":"canonical"}]})),
        (SYM_HISTORY, json!({"name":"value","at":"main"})),
    ] {
        let err = fx
            .call_guest_roles(symbol, BTreeSet::new(), &args)
            .unwrap_err();
        assert!(err.to_string().contains("unconfigured"), "{err}");
    }
    for rules in [
        json!([]),
        json!([{}]),
        json!([null]),
        json!({"crate":"canonical"}),
        json!([{"crate":"canonical","bad":1}]),
        json!([{"crate":"canonical","allow":1}]),
        json!([{"crate":"canonical","allow":null}]),
        json!([{"crate":"canonical","transitive":null}]),
    ] {
        let args = json!({"rules":rules});
        assert!(fx.call_hosted("code_arch", &args).is_err());
        assert!(fx.call_guest(SYM_ARCH, &args).is_err());
    }
}

#[test]
fn code_search_ranks_files_by_attribute_and_places_only_selected_items() {
    let fx = CodeFixture::new();
    populate_corpus(&fx);
    let source = "pub fn crimsonFalcon() {}";
    let tokens = extract::extract(source, Language::Rust)
        .items
        .remove(0)
        .tokens;
    fx.add_scan(
        "gamma",
        "44444444",
        1_700_000_400,
        "commit",
        &[],
        &[
            ("readme.md", &tokens),
            ("falcon.rs", source),
            (
                "extra.rs",
                "use std::io; use rare::R; use alpha_crate::B; use third::C; use fourth::D;
                /// Shared lattice step
                fn shared_lattice_step() {}",
            ),
        ],
    );
    let search = |args: Value| fx.assert_parity("code_search", SYM_SEARCH, &args);
    let stale = "no lexical cover answered this query. If the catalogue holds facts, its BM25 cover is behind them: run `code index`.\n";
    // Try the guest before native even registers the descriptors.
    let args = json!({"query":"crimson_falcon"});
    let absent = fx.call_guest(SYM_SEARCH, &args).unwrap();
    assert_eq!(absent.text, stale);
    assert!(absent.notes.is_empty());
    assert_eq!(absent, search(args.clone()));
    assert!(
        fx.call_guest_roles(SYM_SEARCH, BTreeSet::new(), &args)
            .is_err()
    );
    fx.call_hosted("code_index", &json!({})).unwrap();

    let docs = search(json!({"query":"crimson_falcon","in":"docs"}));
    assert!(docs.text.contains("gamma/readme.md"));
    assert!(!docs.text.contains("falcon.rs") && !docs.text.contains("crimsonFalcon"));
    let tokens = search(json!({"query":"crimsonFalcon","in":"text"}));
    assert!(tokens.text.contains("gamma/falcon.rs") && tokens.text.contains("crimsonFalcon"));
    assert!(!tokens.text.contains("readme.md"));
    let both = search(args);
    assert_eq!(both, search(json!({"query":"crimsonFalcon","in":"both"})));
    for single in [docs, tokens] {
        let line = single
            .text
            .lines()
            .next()
            .unwrap()
            .strip_prefix("1. ")
            .unwrap();
        assert!(both.text.contains(line), "independent score for {line}");
    }
    assert!(!both.text.contains("shares "));
    let shared = search(json!({"query":"sharedLatticeStep"}));
    assert!(shared.text.contains("distinguishing imports:"));
    assert!(shared.text.contains("distinguishing imports with #1"));
    let one = search(json!({"query":"shared_lattice_step","top":1}));
    assert!(one.text.starts_with("1. ") && !one.text.contains("\n2. "));
    let old =
        search(json!({"query":"retiredProbe","repo":"alpha","at":"alpha@11111111","kind":"fn"}));
    assert!(old.text.contains("retired_probe"), "{}", old.text);
    let many = search(json!({"query":"commonToken","repo":"alpha","in":"text","kind":"fn"}));
    assert_eq!(many.text.matches("use_common_").count(), 4);
    for args in [
        json!({"query":"crimson","kind":"struct","in":"text"}),
        json!({"query":"crimson","repo":"alpha"}),
        json!({"query":"shared","top":0}),
    ] {
        assert!(search(args).text.contains("— no lexical hits"));
    }
    for query in ["+++", "", "neveroccurs"] {
        assert_eq!(search(json!({"query":query})).text, stale);
    }
    for bad in [
        json!({"query":"foo","in":"source"}),
        json!({"query":"foo","top":-1}),
        json!({"query":"foo","top":null}),
        json!({"query":"foo","in":null}),
        json!({"query":"foo","extra":true}),
        json!({}),
    ] {
        let native = fx.call_hosted("code_search", &bad).unwrap_err();
        let guest = fx.call_guest(SYM_SEARCH, &bad).unwrap_err();
        if bad["in"] == "source" {
            let message = "Code search tier must be one of: docs, text, both";
            assert!(native.to_string().contains(message) && format!("{guest:#}").contains(message));
        }
    }
}

#[test]
fn code_search_reports_only_additional_index_gaps_in_provenance() {
    let fx = CodeFixture::new();
    fx.add_scan(
        "alpha",
        "11111111",
        1_700_000_100,
        "commit",
        &[],
        &[("lib.rs", SHARED_HELPER_SRC)],
    );
    fx.call_hosted("code_index", &json!({})).unwrap();
    let append = |text: &str| {
        let extracted = extract::extract(text, Language::Markdown);
        let (fragment, _) = code::unit_fragment(
            "alpha",
            text,
            Language::Markdown,
            text.as_bytes(),
            &extracted,
        );
        fx.raw_commit_code(fragment);
    };
    let search = |query: &str| fx.assert_parity("code_search", SYM_SEARCH, &json!({"query":query}));
    let refresh_facts = || {
        fx.storage
            .with_authored(|writer, _| {
                assert!(
                    writer
                        .prepare_fact_indexes(
                            fx.code_source,
                            triblespace::core::budget::Budget::Full
                        )?
                        .is_complete()
                );
                Ok(())
            })
            .unwrap()
    };
    append("orchid");
    let partial = search("shared");
    assert_eq!(partial.notes.len(), 1);
    assert!(partial.notes[0].contains("of Code could not"));
    refresh_facts();
    let lagging = search("shared");
    assert!(lagging.text.contains("shared_lattice_step"));
    assert_eq!(lagging.notes.len(), 1);
    assert!(lagging.notes[0].contains("of the Code search index"));
    append("jasmine");
    let mixed = search("shared");
    assert_eq!(mixed.notes.len(), 2);
    assert!(mixed.notes[0].contains("1 foundation(s) of Code"));
    assert!(mixed.notes[1].contains("2 foundation(s) of the Code search index"));
    let filtered = fx.assert_parity(
        "code_search",
        SYM_SEARCH,
        &json!({"query":"shared","top":0}),
    );
    assert_eq!(filtered.notes, mixed.notes);
    for query in ["orchid", "jasmine", "+++"] {
        let stale = search(query);
        assert!(stale.text.starts_with("no lexical cover answered"));
        assert!(stale.notes.is_empty());
    }
    // Advance only the token index, then the facts. One further fact
    // separates the two index notes and makes their ordering observable.
    fx.storage
        .with_authored(|writer, runtime| {
            use triblespace_search::text_bm25::{Bm25Tokenizer, TextAttributeToBm25};
            let tokens = writer.store().attach(
                fx.code_source,
                TextAttributeToBm25 {
                    attribute: code_attrs::source_tokens.id(),
                    tokenizer: Bm25Tokenizer::Code,
                },
            )?;
            writer.maintain_attached(tokens, runtime)
        })
        .unwrap();
    append("rose");
    refresh_facts();
    let distinct = search("shared");
    assert_eq!(distinct.notes.len(), 2);
    assert!(distinct.notes[0].starts_with("3 foundation(s) of the Code search index"));
    assert!(distinct.notes[1].starts_with("1 foundation(s) of the Code search index"));
    fx.call_hosted("code_index", &json!({})).unwrap();
    assert!(search("orchid").text.contains("alpha/orchid"));
}

#[test]
fn code_search_needs_no_builtin_on_legacy_or_switched_keys() -> Result<()> {
    check_guest_dispatch(false)?;
    check_guest_dispatch(true)
}

fn check_guest_dispatch(keyed: bool) -> Result<()> {
    use crate::config::NodeBinding;
    use crate::node_store::NodeStore;
    use crate::workspace::Workspace;
    use crate::workspace_dispatch::WorkspaceDispatch;
    use triblespace::core::{signing::SCHEME_ML_DSA_44, signing_key_file};

    let dir = tempfile::tempdir()?;
    let layout = crate::paths::Layout::new(dir.path().join("data"));
    std::fs::create_dir_all(&layout.dir)?;
    let signer = crate::init::prepare(&layout.bootstrap()).map_err(anyhow::Error::msg)?;
    let binding = NodeBinding {
        pile: layout.default_pile(),
        key: layout.default_key(),
        signer: signer.verifying_key().to_bytes(),
    };
    let storage = Storage::shared_local(binding.pile.clone(), Some(binding.key.clone()));
    if keyed {
        std::fs::rename(
            &binding.key,
            binding
                .key
                .with_file_name(signing_key_file::switch::RETIRED_NAME),
        )?;
        signing_key_file::init_typed(&binding.key, SCHEME_ML_DSA_44)?;
    }
    let mut node = NodeStore::open_node(&binding.pile, &binding.key)?;
    let faculty = node.writer.private_collection(&mut node.pile, "faculty")?;
    let code = node.writer.private_collection(&mut node.pile, "code")?;
    let mut ws = Workspace::new("Code search");
    ws.routes = BTreeMap::from([(FACULTY_SCOPE_ID, faculty.handle()), (CODE, code.handle())]);
    let view = node.config()?;
    let id = node.put_workspace(&view, &ws)?;
    node.close()?;

    let scoped = storage.clone().with_collections(ws.routes.clone());
    scoped.with_authored(|writer, _| {
        let doc = "rareOrchid";
        let extracted = extract::extract(doc, Language::Markdown);
        let (unit, _) = code::unit_fragment(
            "plants",
            "orchid.md",
            Language::Markdown,
            doc.as_bytes(),
            &extracted,
        );
        writer.commit(code, unit)?;
        writer.ensure_downstream(code)?;
        Ok(())
    })?;
    code::operations::Code::with_storage(scoped).index()?;

    let dispatch = || {
        let node = binding.clone();
        WorkspaceDispatch::with_shared_storage(binding.clone(), storage.clone(), move || {
            let mut store = NodeStore::open_node(&node.pile, &node.key)?;
            let view = store.config()?;
            store.close()?;
            Ok(view)
        })
    };
    let native = dispatch()?;
    let loaded = dispatch()?
        .with_excluded_builtin_tools(["code_search"])
        .with_loaded_faculty_runtime(Arc::new(
            WorkspaceFacultyRuntime::with_host_trusted_collections([faculty.handle()]),
        ));
    let name = "code_search";
    let args = json!({"workspace": format!("{id:X}"), "query":"orchid"});
    let call = |dispatch: &WorkspaceDispatch| -> Result<String> {
        let mut text = String::new();
        let mut emit = |part| {
            match part {
                Part::Text { text: part } => text.push_str(&part),
                other => panic!("unexpected Code output part: {other:?}"),
            }
            Ok(())
        };
        dispatch.call(
            name,
            Bytes::from_source(serde_json::to_vec(&args)?),
            &mut Out::new(&mut emit),
        )?;
        Ok(text)
    };
    let expected = call(&native)?;
    assert!(expected.contains("plants/orchid.md"));
    assert!(
        call(&loaded)
            .unwrap_err()
            .to_string()
            .contains("not enabled")
    );
    let schemas = guest_manifest::builtin_tool_schemas()?;
    let tool = &schemas[name];
    let input = CapabilityResource::new([0xE4; 32]);
    publish_tool_revision(
        &storage,
        faculty,
        name,
        &tool.description,
        &tool.input_schema,
        &[CODE],
        SYM_SEARCH,
        None,
        Some(&ArtifactPublish {
            bytes: &CODE_IMAGE,
            build_input_digest: &hex::encode(input.as_bytes()),
            artifact_digest: &hex::encode(artifact_resource(input, &CODE_IMAGE).as_bytes()),
            target: crate::HOST_TARGET,
            toolchain: None,
        }),
        &[],
    )?;
    assert_eq!(call(&loaded)?, expected);
    Ok(())
}
