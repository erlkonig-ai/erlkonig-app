//! Pure-pile Files faculty tools (`files_list`, `files_show`, `files_tag`,
//! `files_search`, `files_imports`, `files_tree`, `files_resolve`,
//! `files_diff`) as a native Rust guest (`guests/files`), verified
//! byte-for-byte against hosted `faculties::files::mcp::Files`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::files::{self as files_model, mcp as hosted_mcp};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::schemas::files::{
    file as file_attrs, DEFAULT_SCOPE_ID as FILES, KIND_DIRECTORY, KIND_FILE, KIND_IMPORT,
};
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::{RawBytes, SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
use triblespace::prelude::{genid, ExclusiveId, Fragment, Id, Inline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_LIST: &str = "erlkonig_files_list";
const SYM_SHOW: &str = "erlkonig_files_show";
const SYM_TAG: &str = "erlkonig_files_tag";
const SYM_SEARCH: &str = "erlkonig_files_search";
const SYM_IMPORTS: &str = "erlkonig_files_imports";
const SYM_IMPORTS_VIEW: &str = "erlkonig_files_imports_view";
const SYM_TREE: &str = "erlkonig_files_tree";
const SYM_RESOLVE: &str = "erlkonig_files_resolve";
const SYM_DIFF: &str = "erlkonig_files_diff";

const ALL_SYMBOLS: [&str; 8] = [
    SYM_LIST,
    SYM_SHOW,
    SYM_TAG,
    SYM_SEARCH,
    SYM_IMPORTS,
    SYM_TREE,
    SYM_RESOLVE,
    SYM_DIFF,
];

pub(super) static FILES_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-files-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-files-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_files_guest.dylib"
    } else {
        "liberlkonig_files_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

/// Encode TAI nanoseconds since 1900-01-01T00:00:00 TAI as a point `NsTAIInterval`.
fn tai_point_secs(tai_secs_since_1900: i64) -> Inline<NsTAIInterval> {
    let ns = i128::from(tai_secs_since_1900) * 1_000_000_000;
    let be = ((ns as u128) ^ (1u128 << 127)).to_be_bytes();
    let mut raw = [0u8; 32];
    raw[0..16].copy_from_slice(&be);
    raw[16..32].copy_from_slice(&be);
    Inline::new(raw)
}

struct FilesFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    files_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Files,
    guest_host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

impl FilesFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let files_source: Collection<SimpleArchive> = storage
            .with_store(|store, signer, _| {
                let f = store
                    .collection("files-guest", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(f)
            })
            .unwrap();

        let scoped = storage.with_collections(BTreeMap::from([(FILES, files_source.into())]));
        let hosted = hosted_mcp::Files::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xAB; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &FILES_IMAGE),
            &FILES_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: scoped.clone(),
            files_source,
            hosted,
            guest_host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([FILES]),
                allowed_write_roles: BTreeSet::new(),
                scoped_storage: scoped,
            },
            guest,
        }
    }

    fn commit_files(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.files_source, fragment)?;
                writer.ensure_downstream(self.files_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_files(&self, fragment: Fragment) -> String {
        self.storage
            .with_store(|store, signer, _| {
                let handle = store
                    .commit(self.files_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(hex::encode(handle.data().raw))
            })
            .unwrap()
    }

    fn files_foundation_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot()?;
                let admitted = self.files_source.admitted(&snap)?;
                Ok(admitted.len())
            })
            .unwrap()
    }

    fn add_file(&self, name: &str, mime: &str, bytes: &[u8]) -> (Id, String) {
        let mut frag = Fragment::empty();
        let mt = files_model::media_type_fragment(mime).unwrap();
        let mt_id = mt.root().unwrap();
        frag += mt;
        let content: Inline<Handle<RawBytes>> = frag.put(bytes.to_vec());
        let fname: Inline<Handle<UTF8String>> = frag.put(name.to_owned());
        let file_ent = entity! {
            metadata::tag: &KIND_FILE,
            file_attrs::content: content,
            file_attrs::name: fname,
            file_attrs::media_type: &mt_id,
        };
        let fid = file_ent.root().unwrap();
        frag += file_ent;
        self.commit_files(frag);
        (fid, files_model::content_hash_hex(content))
    }

    fn add_dir(&self, name: &str, children: &[Id]) -> Id {
        let mut frag = Fragment::empty();
        let dname: Inline<Handle<UTF8String>> = frag.put(name.to_owned());
        let dir_ent = entity! {
            metadata::tag: &KIND_DIRECTORY,
            file_attrs::name: dname,
            file_attrs::children*: children.iter(),
        };
        let did = dir_ent.root().unwrap();
        frag += dir_ent;
        self.commit_files(frag);
        did
    }

    fn add_import(&self, root: Id, source_path: &str, tai_secs: i64, tags: &[&str]) -> Id {
        let mut frag = Fragment::empty();
        let sp: Inline<Handle<UTF8String>> = frag.put(source_path.to_owned());
        let mut imp = entity! {
            metadata::tag: &KIND_IMPORT,
            file_attrs::root: &root,
            file_attrs::source_path: sp,
            file_attrs::imported_at: tai_point_secs(tai_secs),
        };
        let imp_id = imp.root().unwrap();
        for &t in tags {
            imp += entity! { ExclusiveId::force_ref(&imp_id) @ file_attrs::tag: t };
        }
        frag += imp;
        self.commit_files(frag);
        imp_id
    }

    fn call_guest(&self, symbol: &str, writable: bool, args: &Value) -> Result<Rendered> {
        let host = ScopedWorkspaceHost {
            workspace_id: self.guest_host.workspace_id,
            allowed_roles: self.guest_host.allowed_roles.clone(),
            allowed_write_roles: if writable {
                BTreeSet::from([FILES])
            } else {
                BTreeSet::new()
            },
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

    fn assert_parity(&self, symbol: &str, tool: &str, writable: bool, args: &Value) -> Rendered {
        let g = self
            .call_guest(symbol, writable, args)
            .unwrap_or_else(|e| panic!("guest {tool}({args}) failed: {e:#}"));
        let h = self
            .call_hosted(tool, args)
            .unwrap_or_else(|e| panic!("hosted {tool}({args}) failed: {e:#}"));
        assert_eq!(g, h, "byte-for-byte mismatch for {tool}({args})");
        g
    }
}

#[test]
fn files_list_limits_before_sorting_like_native() {
    let fx = FilesFixture::new();
    let mut frag = Fragment::empty();
    for i in 0..101 {
        let content: Inline<Handle<RawBytes>> = frag.put(vec![i]);
        let name: Inline<Handle<UTF8String>> = frag.put(format!("{i:03}.txt"));
        frag += entity! {
            metadata::tag: &KIND_FILE,
            file_attrs::content: content,
            file_attrs::name: name,
        };
    }
    fx.commit_files(frag);
    for (args, count) in [
        (json!({}), 100),
        (json!({"limit": 2}), 2),
        (json!({"limit": 0}), 101),
    ] {
        let result = fx.assert_parity(SYM_LIST, "files_list", false, &args);
        assert_eq!(
            result.text.lines().filter(|l| l.contains(".txt")).count(),
            count
        );
        assert_eq!(result.text.contains("more exist"), count < 101);
    }
    assert!(fx
        .call_guest(SYM_LIST, false, &json!({"limit": -1}))
        .is_err());
}

#[test]
fn files_list_filtered_exact_fit_and_multi_reading_match_hosted() {
    use faculties::schemas::files::KIND_MEDIA_TYPE;
    let fx = FilesFixture::new();
    let mut frag = Fragment::empty();
    let mt_png = entity! {
        metadata::tag: &KIND_MEDIA_TYPE,
        metadata::name: "image/png",
    };
    let mt_png_id = mt_png.root().unwrap();
    frag += mt_png;
    let mt_txt = entity! {
        metadata::tag: &KIND_MEDIA_TYPE,
        metadata::name: "text/plain",
    };
    let mt_txt_id = mt_txt.root().unwrap();
    frag += mt_txt;

    for i in 0..8u8 {
        let content: Inline<Handle<RawBytes>> = frag.put(vec![i, i.wrapping_add(1)]);
        let name: Inline<Handle<UTF8String>> = frag.put(format!("f{i}.bin"));
        let is_wanted = i == 0 || i == 3;
        let mt = if is_wanted { &mt_png_id } else { &mt_txt_id };
        let tag = if is_wanted { "wanted" } else { "other" };
        frag += entity! {
            metadata::tag: &KIND_FILE,
            file_attrs::content: content,
            file_attrs::name: name,
            file_attrs::media_type: mt,
            file_attrs::tag: tag,
        };
    }
    let multi_content: Inline<Handle<RawBytes>> = frag.put(b"multi-name".to_vec());
    let name_a: Inline<Handle<UTF8String>> = frag.put("alpha.csv");
    let name_b: Inline<Handle<UTF8String>> = frag.put("beta.csv");
    frag += entity! {
        metadata::tag: &KIND_FILE,
        file_attrs::content: multi_content,
        file_attrs::name: name_a,
        file_attrs::name: name_b,
        file_attrs::media_type: &mt_txt_id,
        file_attrs::tag: "multi",
    };
    fx.commit_files(frag);

    for (args, expected_rows, expect_trunc) in [
        (json!({"tags": ["wanted"], "limit": 2}), 2, false),
        (json!({"mime": "image/", "limit": 2}), 2, false),
        (json!({"mime": "image/", "limit": 1}), 1, true),
        (json!({"mime": "", "limit": 2}), 2, true),
        (json!({"tags": ["multi"], "limit": 1}), 1, true),
        (json!({"tags": ["multi"], "limit": 2}), 2, false),
        (json!({"tags": ["multi"], "limit": 0}), 2, false),
    ] {
        let res = fx.assert_parity(SYM_LIST, "files_list", false, &args);
        let rows = res
            .text
            .lines()
            .filter(|l| !l.starts_with("(showing first "))
            .count();
        assert_eq!(rows, expected_rows, "args={args}: {}", res.text);
        assert_eq!(
            res.text.contains("more exist"),
            expect_trunc,
            "args={args}: {}",
            res.text
        );
    }
}

#[test]
fn files_guest_all_8_tools_match_hosted_byte_for_byte() {
    let fx = FilesFixture::new();

    // 1. Empty workspace parity.
    assert_eq!(
        fx.assert_parity(SYM_LIST, "files_list", false, &json!({}))
            .text,
        "(no files)\n"
    );
    assert_eq!(
        fx.assert_parity(SYM_IMPORTS, "files_imports", false, &json!({}))
            .text,
        "(no imports)\n"
    );
    assert_eq!(
        fx.assert_parity(SYM_SEARCH, "files_search", false, &json!({"query": "nope"}))
            .text,
        "No files matching 'nope'\n"
    );

    // 2. Seed files, nested directories, and two imports (incl. 2016-12-31 leap-second day
    //    and 2026-12-22 modern date).
    let (f_readme, h_readme) = fx.add_file("README.md", "text/markdown", b"# Hello world\n");
    let (f_big, _) = fx.add_file("data.bin", "application/octet-stream", &vec![7u8; 2048]);
    let (f_readme_v2, _) = fx.add_file(
        "README.md",
        "text/markdown",
        b"# Hello world v2 with more bytes\n",
    );
    let (f_notes, _) = fx.add_file("notes.txt", "text/plain", b"some notes\n");

    let sub_a = fx.add_dir("docs", &[f_readme]);
    let root_a = fx.add_dir("project", &[sub_a, f_big]);
    let sub_b = fx.add_dir("docs", &[f_readme_v2, f_notes]);
    let root_b = fx.add_dir("project", &[sub_b]);

    // Hosted `format_date` formats `Epoch::from_tai_duration` in `TimeScale::TAI`:
    // 3_692_217_635 s TAI since 1900-01-01 is 2017-01-01T00:00:35 TAI (even though
    // it is 2016-12-31T23:59:59 UTC), while 3_692_217_599 s TAI is 2016-12-31T23:59:59 TAI.
    let imp_old = fx.add_import(root_a, "/archive/project-v1", 3_692_217_635, &["release"]);
    let imp_pre_tai = fx.add_import(f_notes, "/archive/pre-tai-midnight", 3_692_217_599, &[]);
    // 2026-12-22 12:00:37 TAI (unix 1797940800 + 37s) -> 2026-12-22.
    let imp_new = fx.add_import(root_b, "/archive/project-v2", 4_006_929_637, &["latest"]);

    // 3. `files_tag` (new tag via guest, then idempotent repeat parity in both!).
    let tag_out = fx
        .call_guest(
            SYM_TAG,
            true,
            &json!({"id": format!("{f_readme:x}")[..10], "name": "important"}),
        )
        .unwrap();
    assert_eq!(tag_out.text, "Tagged README.md with 'important'\n");
    let before_noop = fx.files_foundation_count();
    fx.assert_parity(
        SYM_TAG,
        "files_tag",
        true,
        &json!({"id": format!("files:{h_readme}"), "name": "important"}),
    );
    assert_eq!(
        fx.files_foundation_count(),
        before_noop,
        "idempotent files_tag must not append a commit"
    );

    // Tag an ancestor directory (`sub_a`) to cover directory-tag propagation too.
    let dir_tag_out = fx
        .call_guest(
            SYM_TAG,
            true,
            &json!({"id": format!("{sub_a:x}")[..10], "name": "docs-dir"}),
        )
        .unwrap();
    assert_eq!(dir_tag_out.text, "Tagged docs with 'docs-dir'\n");

    // 4. `files_list`: unfiltered, direct/import/directory tag-filtered, AND across
    //    file + directory + import tags, and MIME-prefix-filtered.
    let all_listed = fx.assert_parity(SYM_LIST, "files_list", false, &json!({}));
    assert!(
        all_listed.text.contains("[docs-dir, important, release]"),
        "{}",
        all_listed.text
    );
    assert!(all_listed.text.contains("[latest]"), "{}", all_listed.text);
    fx.assert_parity(
        SYM_LIST,
        "files_list",
        false,
        &json!({"tags": ["important"]}),
    );
    let import_listed =
        fx.assert_parity(SYM_LIST, "files_list", false, &json!({"tags": ["release"]}));
    assert!(
        import_listed.text.contains("README.md"),
        "{}",
        import_listed.text
    );
    assert!(
        import_listed.text.contains("data.bin"),
        "{}",
        import_listed.text
    );
    let combo_listed = fx.assert_parity(
        SYM_LIST,
        "files_list",
        false,
        &json!({"tags": ["important", "docs-dir", "release"]}),
    );
    assert_eq!(
        combo_listed.text.lines().count(),
        1,
        "{}",
        combo_listed.text
    );
    fx.assert_parity(SYM_LIST, "files_list", false, &json!({"mime": "text/"}));
    fx.assert_parity(
        SYM_LIST,
        "files_list",
        false,
        &json!({"tags": ["important"], "mime": "application/"}),
    );

    // 5. `files_show`: file (by prefix & by 64-hex hash), directory, import (checks date!).
    fx.assert_parity(
        SYM_SHOW,
        "files_show",
        false,
        &json!({"id": format!("{f_readme:x}")[..8]}),
    );
    fx.assert_parity(
        SYM_SHOW,
        "files_show",
        false,
        &json!({"id": format!("files:{h_readme}")}),
    );
    fx.assert_parity(
        SYM_SHOW,
        "files_show",
        false,
        &json!({"id": format!("{root_a:x}")[..8]}),
    );
    let shown_old = fx.assert_parity(
        SYM_SHOW,
        "files_show",
        false,
        &json!({"id": format!("{imp_old:x}")[..8]}),
    );
    assert!(shown_old.text.contains("2017-01-01"), "{}", shown_old.text);
    let shown_pre = fx.assert_parity(
        SYM_SHOW,
        "files_show",
        false,
        &json!({"id": format!("{imp_pre_tai:x}")[..8]}),
    );
    assert!(shown_pre.text.contains("2016-12-31"), "{}", shown_pre.text);
    let shown_new = fx.assert_parity(
        SYM_SHOW,
        "files_show",
        false,
        &json!({"id": format!("{imp_new:x}")[..8]}),
    );
    assert!(shown_new.text.contains("2026-12-22"), "{}", shown_new.text);

    // 6. `files_search`: by name, MIME, tag, duplicate-holder identical lines, and
    //    tag-only multi-(name x MIME) cross-product (Astra `3db3f93b`).
    fx.assert_parity(
        SYM_SEARCH,
        "files_search",
        false,
        &json!({"query": "readme"}),
    );
    fx.assert_parity(
        SYM_SEARCH,
        "files_search",
        false,
        &json!({"query": "octet-stream"}),
    );
    fx.assert_parity(
        SYM_SEARCH,
        "files_search",
        false,
        &json!({"query": "IMPORTANT"}),
    );
    let release_search = fx.assert_parity(
        SYM_SEARCH,
        "files_search",
        false,
        &json!({"query": "release"}),
    );
    assert!(
        release_search.text.contains("data.bin"),
        "{}",
        release_search.text
    );
    let dir_search = fx.assert_parity(
        SYM_SEARCH,
        "files_search",
        false,
        &json!({"query": "docs-dir"}),
    );
    assert!(dir_search.text.contains("README.md"), "{}", dir_search.text);

    // Two distinct holder IDs with identical content, name, MIME, and tags -> two identical lines!
    let h1 = Id::new([0xD1; 16]).unwrap();
    let h2 = Id::new([0xD2; 16]).unwrap();
    let mut dup_frag = Fragment::empty();
    let mt_plain = files_model::media_type_fragment("text/plain").unwrap();
    let mt_plain_id = mt_plain.root().unwrap();
    let mt_csv = files_model::media_type_fragment("text/csv").unwrap();
    let mt_csv_id = mt_csv.root().unwrap();
    dup_frag += mt_plain;
    dup_frag += mt_csv;
    let shared_bytes: Inline<Handle<RawBytes>> = dup_frag.put(b"shared payload".to_vec());
    let shared_name: Inline<Handle<UTF8String>> = dup_frag.put("twin.txt".to_owned());
    let alt_name: Inline<Handle<UTF8String>> = dup_frag.put("twin-alt.txt".to_owned());
    for holder in [h1, h2] {
        dup_frag += entity! { ExclusiveId::force_ref(&holder) @
            metadata::tag: &KIND_FILE,
            file_attrs::content: shared_bytes,
            file_attrs::name: shared_name,
            file_attrs::media_type: &mt_plain_id,
            file_attrs::tag: "twin-tag",
        };
    }
    // Single holder with 2 names x 2 MIMEs matched only via tag -> 4 cross-product rows.
    let multi_holder = Id::new([0xD3; 16]).unwrap();
    dup_frag += entity! { ExclusiveId::force_ref(&multi_holder) @
        metadata::tag: &KIND_FILE,
        file_attrs::content: shared_bytes,
        file_attrs::name: shared_name,
        file_attrs::name: alt_name,
        file_attrs::media_type: &mt_plain_id,
        file_attrs::media_type: &mt_csv_id,
        file_attrs::tag: "cross-only-tag",
    };
    fx.commit_files(dup_frag);

    let twin_search = fx.assert_parity(
        SYM_SEARCH,
        "files_search",
        false,
        &json!({"query": "twin-tag"}),
    );
    assert_eq!(twin_search.text.lines().count(), 2, "{}", twin_search.text);
    let cross_search = fx.assert_parity(
        SYM_SEARCH,
        "files_search",
        false,
        &json!({"query": "cross-only-tag"}),
    );
    assert_eq!(
        cross_search.text.lines().count(),
        4,
        "{}",
        cross_search.text
    );

    // 7. `files_imports`.
    fx.assert_parity(SYM_IMPORTS, "files_imports", false, &json!({}));

    // 8. `files_tree`: import, depth-bounded, and cyclic directory.
    fx.assert_parity(
        SYM_TREE,
        "files_tree",
        false,
        &json!({"id": format!("{imp_old:x}")[..8]}),
    );
    fx.assert_parity(
        SYM_TREE,
        "files_tree",
        false,
        &json!({"id": format!("{root_a:x}")[..8], "depth": 1}),
    );

    // Cyclic directory (`cyc_dir` lists itself and `cyc_file` as children, and carries a tag).
    let (cyc_file, _) = fx.add_file(
        "in-cycle.txt",
        "text/plain",
        b"inside cyclic dir
",
    );
    let cyc_dir = Id::new([0xC1; 16]).unwrap();
    let mut cyc_frag = Fragment::empty();
    let cyc_name: Inline<Handle<UTF8String>> = cyc_frag.put("loop".to_owned());
    cyc_frag += entity! { ExclusiveId::force_ref(&cyc_dir) @
        metadata::tag: &KIND_DIRECTORY,
        file_attrs::name: cyc_name,
        file_attrs::children: &cyc_dir,
        file_attrs::children: &cyc_file,
        file_attrs::tag: "cyclic-tag",
    };
    fx.commit_files(cyc_frag);
    let cyc_tree = fx.assert_parity(
        SYM_TREE,
        "files_tree",
        false,
        &json!({"id": format!("{cyc_dir:x}")}),
    );
    assert!(cyc_tree.text.contains("(cycle)"), "{}", cyc_tree.text);
    let cyc_list = fx.assert_parity(
        SYM_LIST,
        "files_list",
        false,
        &json!({"tags": ["cyclic-tag"]}),
    );
    assert!(cyc_list.text.contains("in-cycle.txt"), "{}", cyc_list.text);
    let cyc_show = fx.assert_parity(
        SYM_SHOW,
        "files_show",
        false,
        &json!({"id": format!("{cyc_file:x}")[..8]}),
    );
    assert!(
        cyc_show.text.contains("Tags:     cyclic-tag"),
        "{}",
        cyc_show.text
    );
    let cyc_search = fx.assert_parity(
        SYM_SEARCH,
        "files_search",
        false,
        &json!({"query": "cyclic-tag"}),
    );
    assert!(
        cyc_search.text.contains("in-cycle.txt"),
        "{}",
        cyc_search.text
    );

    // 9. `files_resolve`: batch mix of valid entity/content prefixes + unresolved/invalid.
    let resolved = fx.assert_parity(
        SYM_RESOLVE,
        "files_resolve",
        false,
        &json!({
            "selectors": [
                format!("{f_readme:x}")[..10],
                format!("files:{}", &h_readme[..12]),
                format!("{imp_new:x}"),
                "deadbeef",
                "not-hex!"
            ]
        }),
    );
    assert!(resolved.text.contains(&format!("files:{f_readme:x}")));
    assert!(resolved.text.contains(&format!("files:{h_readme}")));
    assert!(resolved
        .notes
        .iter()
        .any(|n| n.contains("3 resolved, 2 unresolved")));

    // 10. `files_diff`: identical shortcut, import-to-import tree diff, file-to-dir mismatch.
    let same = fx.assert_parity(
        SYM_DIFF,
        "files_diff",
        false,
        &json!({"left": format!("{imp_old:x}")[..8], "right": format!("{root_a:x}")[..8]}),
    );
    assert_eq!(same.text, "Identical (same entity).\n");

    let diffed = fx.assert_parity(
        SYM_DIFF,
        "files_diff",
        false,
        &json!({"left": format!("{imp_old:x}")[..8], "right": format!("{imp_new:x}")[..8]}),
    );
    assert!(
        diffed.text.contains("1 added, 1 removed, 1 modified"),
        "{}",
        diffed.text
    );

    fx.assert_parity(
        SYM_DIFF,
        "files_diff",
        false,
        &json!({"left": format!("{f_big:x}")[..8], "right": format!("{sub_a:x}")[..8]}),
    );
}

#[test]
fn files_guest_partial_cover_stays_tolerant_and_surfaces_unread_notes() {
    let fx = FilesFixture::new();
    let (fid, _) = fx.add_file("partial.txt", "text/plain", b"hello\n");
    let imp = fx.add_import(fid, "/tmp/partial.txt", 4_006_929_637, &[]);

    // Raw-commit an un-maintained foundation to create an unread partial cover on FILES.
    let mut extra = Fragment::empty();
    let extra_name = extra.put("unmaintained-files".to_owned());
    extra += entity! { metadata::name: extra_name };
    let unread_hash = fx.raw_commit_files(extra);

    for (sym, writable, args) in [
        (SYM_LIST, false, json!({})),
        (SYM_SHOW, false, json!({"id": format!("{fid:x}")[..8]})),
        (SYM_SEARCH, false, json!({"query": "partial"})),
        (SYM_IMPORTS, false, json!({})),
        (SYM_TREE, false, json!({"id": format!("{imp:x}")[..8]})),
        (
            SYM_RESOLVE,
            false,
            json!({"selectors": [format!("{fid:x}")[..8]]}),
        ),
        (
            SYM_DIFF,
            false,
            json!({"left": format!("{fid:x}")[..8], "right": format!("{fid:x}")[..8]}),
        ),
        (
            SYM_TAG,
            true,
            json!({"id": format!("{fid:x}")[..8], "name": "partial-tag"}),
        ),
    ] {
        let out = fx.call_guest(sym, writable, &args).unwrap();
        assert!(
            out.notes.iter().any(|n| n.contains(&unread_hash)),
            "{sym} should surface unread foundation {unread_hash}: {:?}",
            out.notes
        );
    }
}

#[test]
fn files_guest_refuses_invalid_args_and_read_only_pin() {
    let fx = FilesFixture::new();
    let (fid, _) = fx.add_file("only.txt", "text/plain", b"abc");
    fx.call_guest(
        SYM_TAG,
        true,
        &json!({"id": format!("{fid:x}"), "name": "already"}),
    )
    .unwrap();

    let before = fx.files_foundation_count();
    let bad_calls: &[(&str, Value)] = &[
        (SYM_LIST, json!({"bogus": 1})),
        (SYM_SHOW, json!({"id": "not-hex!"})),
        (SYM_SHOW, json!({"id": "11111111111111111111111111111111"})), // unknown entity kind
        (SYM_SHOW, json!({"id": format!("{fid:x}"), "bogus": 1})),
        (SYM_TAG, json!({"id": format!("{fid:x}")})), // missing name
        (
            SYM_TAG,
            json!({"id": format!("{fid:x}"), "name": "x", "bogus": 1}),
        ),
        (SYM_SEARCH, json!({"bogus": 1})),
        (SYM_IMPORTS, json!({"bogus": 1})),
        (SYM_TREE, json!({"id": format!("{fid:x}"), "depth": -1})),
        (SYM_TREE, json!({"id": format!("{fid:x}"), "bogus": 1})),
        (SYM_RESOLVE, json!({})), // missing selectors
        (SYM_RESOLVE, json!({"selectors": [], "bogus": 1})),
        (SYM_DIFF, json!({"left": format!("{fid:x}")})), // missing right
        (
            SYM_DIFF,
            json!({"left": format!("{fid:x}"), "right": format!("{fid:x}"), "bogus": 1}),
        ),
    ];
    for (sym, args) in bad_calls {
        assert!(
            fx.call_guest(sym, true, args).is_err(),
            "expected refusal for {sym}({args})"
        );
    }
    assert_eq!(fx.files_foundation_count(), before);

    // Read-only pin refuses writing a NEW tag with 0 commits while existing tag & reads succeed.
    assert!(fx
        .call_guest(
            SYM_TAG,
            false,
            &json!({"id": format!("{fid:x}"), "name": "ro-blocked"})
        )
        .is_err());
    assert_eq!(fx.files_foundation_count(), before);
    assert_eq!(
        fx.call_guest(
            SYM_TAG,
            false,
            &json!({"id": format!("{fid:x}"), "name": "already"})
        )
        .unwrap()
        .text,
        "Tag 'already' already present.\n"
    );
    assert!(fx.call_guest(SYM_LIST, false, &json!({})).is_ok());
}

fn compile_files_guest(
    fx: &FilesFixture,
    lib_src: String,
) -> crate::faculty_artifact::CompiledArtifact {
    let rust_tc = RustToolchain::discover().unwrap();
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("files-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let h_lib = fx
        .storage
        .with_store(|store, _, _| {
            let h: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok(h)
        })
        .unwrap();

    let spec = RustBuildSpec {
        crate_root: "lib.rs",
        files: vec![RustSourceFile {
            path: "lib.rs",
            blob_handle: h_lib,
        }],
        exports: ALL_SYMBOLS
            .iter()
            .map(|sym| FacultyExportSpec::host_bytes(*sym))
            .collect(),
        kit: Some(&kit),
    };
    let inputs =
        rust_build_input_resource(&rust_tc.version, &rust_tc.target_triple, &spec).unwrap();
    let scratch = tempfile::tempdir().unwrap();
    compile_verified_sources(
        &rust_tc,
        inputs,
        &spec,
        &[("lib.rs", lib_src)],
        scratch.path(),
    )
    .expect("compile files guest via default erlkonig-guest RustDepKit")
}

const FILES_SOURCE: &str = include_str!("../../../../guests/files/src/lib.rs");

#[test]
fn files_imports_view_follows_pinned_guest_and_rolls_back() -> Result<()> {
    let fx = FilesFixture::new();
    let invoice = |bytes: &[u8], time| {
        let (file, _) = fx.add_file("invoice.txt", "text/plain", bytes);
        let folder = fx.add_dir("Suppliers", &[file]);
        let root = fx.add_dir("Rechnungen", &[folder]);
        let import = fx.add_import(root, "/archive/Rechnungen", time, &[]);
        (import, root)
    };
    let dec = invoice(b"draft", 4_007_707_200);
    let jan = invoice(b"final", 4_007_793_600);
    assert_ne!(dec.0, jan.0);
    assert_ne!(dec.1, jan.1);
    // Neither the path nor the human-readable tree distinguishes these roots.
    let tree = |id: Id| fx.call_guest(SYM_TREE, false, &json!({"id": format!("{id:x}")}));
    assert_eq!(tree(dec.0)?.text, tree(jan.0)?.text);
    // A newer import may arrive before its root. It must not blank both
    // usable rows by offering an action the host cannot substantiate.
    fx.add_import(genid().id, "/pending", 4_007_793_700, &[]);

    // One workspace, one collection, one runtime. Only the selection changes.
    let collection = fx.files_source;
    let storage = fx.storage.clone().with_collections(BTreeMap::from([
        (FILES, collection.handle()),
        (FACULTY_SCOPE_ID, collection.handle()),
        (FACULTY_SELECTION_SCOPE_ID, collection.handle()),
    ]));
    let runtime = WorkspaceFacultyRuntime::with_host_trusted_collections([collection.handle()]);
    let publish = |source: String| -> Result<_> {
        let image = compile_files_guest(&fx, source);
        let inputs = hex::encode(image.build_inputs.as_bytes());
        let artifact = hex::encode(image.artifact_resource.as_bytes());
        let revision = publish_tool_revision(
            &storage,
            collection,
            "files_imports",
            "List stored imports.",
            r#"{"type":"object","properties":{},"additionalProperties":false}"#,
            &[FILES],
            SYM_IMPORTS,
            None,
            Some(&ArtifactPublish {
                bytes: &image.bytes,
                build_input_digest: &inputs,
                artifact_digest: &artifact,
                target: crate::HOST_TARGET,
                toolchain: None,
            }),
            &[],
        )?;
        Ok((revision, inputs, artifact))
    };
    let visible = publish(FILES_SOURCE.to_owned())?;
    // This revision still exports all eight tools, but has no companion at
    // the agreed symbol. Both artifacts stay in the same store throughout.
    let plain = publish(FILES_SOURCE.replace(SYM_IMPORTS_VIEW, "other_view"))?;
    assert_ne!(visible.2, plain.2);
    let select = |(revision, inputs, artifact): &(Id, String, String), previous: &[Id]| {
        select_workspace_tool_pinned(
            &storage, collection, "files_imports", *revision, inputs, artifact, previous,
        )
    };
    let observe = || storage.with_store(|store, _, _| Ok(store.snapshot()?));
    let view = |snapshot: &faculties::storage::FacultySnapshot| {
        let facts = stored_canonical_facts_view(snapshot, collection)?;
        files_view(&runtime, fx.guest_host.workspace_id(), &storage, &facts, snapshot)
    };
    let first = select(&visible, &[])?;
    let before = observe()?;
    let original = view(&before)?.expect("selected companion");
    assert_eq!((original.selection_id, original.revision_id), (first, visible.0));
    assert_eq!(original.rows.len(), 2);
    for (row, expected, date) in [
        (&original.rows[0], jan, "2027-01-01"),
        (&original.rows[1], dec, "2026-12-31"),
    ] {
        assert_eq!((row.import, row.root), expected);
        assert_eq!(row.label, format!("{date}  /archive/Rechnungen"));
    }
    let second = select(&plain, &[first])?;
    assert!(view(&observe()?)?.is_none());
    let third = select(&visible, &[second])?;
    // Both ends name the same revision, but the first selection is stale.
    assert!(view(&before).is_err());
    let restored = view(&observe()?)?.expect("restored companion");
    assert_ne!(first, third);
    assert_eq!((restored.selection_id, restored.revision_id), (third, visible.0));
    assert_eq!(original.rows, restored.rows);

    // Same root on different imports. Keep the newest twenty even when the
    // newest path would split a UTF-8 character at the byte limit.
    let long_path = format!("/x{}", "🌱".repeat(1100));
    let mut ids = Vec::new();
    for i in 1..=21 {
        ids.push(fx.add_import(jan.1, &long_path, 4_007_793_600 + i, &[]));
    }
    let page = view(&observe()?)?.unwrap();
    assert_eq!(page.rows.len(), 20);
    for (row, import) in page.rows.iter().zip(ids.iter().rev()) {
        assert_eq!((row.import, row.root), (*import, jan.1));
        assert!(row.label.ends_with("🌱…") && row.label.len() <= 4096);
    }
    Ok(())
}

#[test]
fn files_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = FilesFixture::new();
    let compiled = compile_files_guest(&fx, FILES_SOURCE.to_owned());

    fx.guest = LoadedFaculty::load_verified_bytes(
        compiled.build_inputs,
        compiled.artifact_resource,
        &compiled.bytes,
    )
    .unwrap();
    assert_eq!(
        fx.guest.export_kind(SYM_IMPORTS_VIEW),
        Some(FacultyExportKind::HostBytes)
    );

    let (fid, _) = fx.add_file("kit.txt", "text/plain", b"kit payload");
    let imp = fx.add_import(fid, "/kit/kit.txt", 4_006_929_637, &["kit"]);
    let fpre = format!("{fid:x}")[..8].to_owned();

    fx.assert_parity(SYM_LIST, "files_list", false, &json!({}));
    fx.assert_parity(SYM_SHOW, "files_show", false, &json!({"id": fpre}));
    fx.assert_parity(SYM_SEARCH, "files_search", false, &json!({"query": "kit"}));
    fx.assert_parity(SYM_IMPORTS, "files_imports", false, &json!({}));
    fx.assert_parity(
        SYM_TREE,
        "files_tree",
        false,
        &json!({"id": format!("{imp:x}")[..8]}),
    );
    fx.assert_parity(
        SYM_RESOLVE,
        "files_resolve",
        false,
        &json!({"selectors": [fpre]}),
    );
    fx.assert_parity(
        SYM_DIFF,
        "files_diff",
        false,
        &json!({"left": format!("{imp:x}")[..8], "right": format!("{fid:x}")[..8]}),
    );
    assert_eq!(
        fx.call_guest(
            SYM_TAG,
            true,
            &json!({"id": format!("{fid:x}"), "name": "k"})
        )
        .unwrap()
        .text,
        "Tagged kit.txt with 'k'\n"
    );
    fx.assert_parity(SYM_LIST, "files_list", false, &json!({"tags": ["k"]}));
}
