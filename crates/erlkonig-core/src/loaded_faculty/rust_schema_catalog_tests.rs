//! Parity tests for `guests/schema_catalog` (all 2 Schemas MCP tools:
//! `schemas_list`, `schemas_show`) against hosted `faculties::schema_catalog::mcp::Schemas`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{Result, anyhow};
use faculties::mcp::{Bytes, Faculty as _};
use faculties::out::{Out, Part};
use faculties::schema_catalog::mcp::Schemas as HostedSchemas;
use faculties::schemas::atlas::DEFAULT_SCOPE_ID as ATLAS;
use faculties::storage::Storage;
use serde_json::{Value, json};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::{RawBytes, SimpleArchive, UTF8String, WasmCode};
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::{ExclusiveId, Fragment, Id, Inline, genid};

use super::*;
use crate::faculty_artifact::{FacultyExportSpec, LoadedFaculty, artifact_resource};
use crate::rust_faculty::{
    DEFAULT_RUST_GUEST_DIRECT_CRATES, DEFAULT_RUST_GUEST_PACKAGE, RustBuildSpec, RustDepKit,
    RustSourceFile, RustToolchain, build_input_resource as rust_build_input_resource,
    compile_verified_sources,
};

const SYM_LIST: &str = "erlkonig_schemas_list";
const SYM_SHOW: &str = "erlkonig_schemas_show";

/// Build the `erlkonig-schema-catalog-guest` cdylib once per test binary.
static SCHEMA_CATALOG_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-schema-catalog-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-schema-catalog-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_schema_catalog_guest.dylib"
    } else {
        "liberlkonig_schema_catalog_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct SchemasFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    source: Collection<SimpleArchive>,
    hosted: HostedSchemas,
    host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

impl SchemasFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let source: Collection<SimpleArchive> = storage
            .with_store(|store, signer, _| {
                let source = store
                    .collection("atlas", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(source)
            })
            .unwrap();
        let scoped = storage
            .clone()
            .with_collections(BTreeMap::from([(ATLAS, source.handle())]));
        let hosted = HostedSchemas::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0x66; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &SCHEMA_CATALOG_IMAGE),
            &SCHEMA_CATALOG_IMAGE,
        )
        .unwrap();
        Self {
            _dir: dir,
            storage: scoped.clone(),
            source,
            hosted,
            host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([ATLAS]),
                allowed_write_roles: BTreeSet::new(),
                scoped_storage: scoped,
            },
            guest,
        }
    }

    fn commit(&self, fragment: Fragment) -> String {
        let handle = self.raw_commit(fragment);
        self.maintain();
        handle
    }

    fn raw_commit(&self, fragment: Fragment) -> String {
        self.storage
            .with_store(|store, signer, _| {
                let handle = store
                    .commit(self.source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(hex::encode(handle.data().raw))
            })
            .unwrap()
    }

    fn maintain(&self) {
        self.storage
            .with_authored(|writer, _| {
                writer.ensure_downstream(self.source)?;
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
                other => panic!("unexpected part: {other:?}"),
            }
            Ok(())
        };
        let bytes = Bytes::from(serde_json::to_vec(args).unwrap());
        self.hosted.call(tool, bytes, &mut Out::new(&mut emit))?;
        Ok(rendered)
    }

    fn call_guest(&self, symbol: &str, args: &Value) -> Result<Rendered> {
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
            &self.host,
            args.as_object().unwrap(),
            &mut Out::new(&mut emit),
        )?;
        Ok(rendered)
    }
}

#[test]
fn schema_catalog_guest_matches_hosted_across_empty_variants_and_open_world_facts() {
    let fx = SchemasFixture::new();

    // 1. Empty collection parity.
    assert_eq!(
        fx.call_guest(SYM_LIST, &json!({})).unwrap(),
        fx.call_hosted("schemas_list", &json!({})).unwrap()
    );
    assert_eq!(fx.call_guest(SYM_LIST, &json!({})).unwrap().text, "");

    // 2. Multi-variant entity, tie-break entities with identical names, unnamed tags/members,
    //    self-tag, duplicate text, and unrequested open-world payloads (WasmCode formatter).
    let multi = Id::new([0x41; 16]).unwrap();
    let tag_a = Id::new([0x10; 16]).unwrap();
    let tag_b = Id::new([0x20; 16]).unwrap();
    let member_unnamed = Id::new([0x30; 16]).unwrap();
    let tie_low = Id::new([0x71; 16]).unwrap();
    let tie_high = Id::new([0x79; 16]).unwrap();
    let unrelated = Id::new([0x52; 16]).unwrap();

    let mut fragment = Fragment::empty();
    let alpha = fragment.put::<UTF8String, _>("Alpha".to_owned());
    let beta = fragment.put::<UTF8String, _>("Beta".to_owned());
    let first_desc = fragment.put::<UTF8String, _>("First description".to_owned());
    let second_desc = fragment.put::<UTF8String, _>("Second description".to_owned());
    let mod_a = fragment.put::<UTF8String, _>("crate::alpha".to_owned());
    let mod_b = fragment.put::<UTF8String, _>("crate::beta".to_owned());
    let same_name = fragment.put::<UTF8String, _>("SharedName".to_owned());
    let unnamed_desc =
        fragment.put::<UTF8String, _>("Ignored description on unnamed entity".to_owned());

    // Add variants in reverse order and include a self-tag + multiple tags + duplicate name fact.
    fragment += entity! { ExclusiveId::force_ref(&multi) @
        metadata::name: beta,
        metadata::description: second_desc,
        metadata::source_module: mod_b,
        metadata::tag: &tag_b,
    };
    fragment += entity! { ExclusiveId::force_ref(&multi) @
        metadata::name: alpha,
        metadata::description: first_desc,
        metadata::source_module: mod_a,
        metadata::tag: &tag_a,
        metadata::tag: &multi,
    };
    fragment += entity! { ExclusiveId::force_ref(&member_unnamed) @
        metadata::tag: &multi,
        metadata::description: unnamed_desc,
    };
    fragment += entity! { ExclusiveId::force_ref(&tie_high) @ metadata::name: same_name };
    fragment += entity! { ExclusiveId::force_ref(&tie_low) @ metadata::name: same_name };
    // Unrequested open-world blob handle (not even resident in the pile) must be ignored.
    fragment += entity! { ExclusiveId::force_ref(&unrelated) @
        metadata::value_formatter: Inline::<Handle<WasmCode>>::new([0x53; 32]),
    };
    fragment += entity! { ExclusiveId::force_ref(&multi) @
        metadata::value_formatter: Inline::<Handle<WasmCode>>::new([0x54; 32]),
    };
    fx.commit(fragment);

    let guest_list = fx.call_guest(SYM_LIST, &json!({})).unwrap();
    let hosted_list = fx.call_hosted("schemas_list", &json!({})).unwrap();
    assert_eq!(guest_list, hosted_list);
    assert!(guest_list.text.contains("Alpha / Beta [2 name variants]"));
    assert!(guest_list.text.contains("@crate::alpha / crate::beta"));
    assert!(
        guest_list
            .text
            .contains("First description / Second description")
    );
    assert!(!guest_list.text.contains(&format!("{unrelated:x}")));
    // Verify tie-breaking by entity id when names match.
    let pos_low = guest_list.text.find(&format!("{tie_low:x}")).unwrap();
    let pos_high = guest_list.text.find(&format!("{tie_high:x}")).unwrap();
    assert!(pos_low < pos_high, "expected tie_low before tie_high");

    // 3. `schemas_show` parity across full lowercase, padded uppercase, and unique short prefix.
    for query in [
        format!("{multi:x}"),
        format!("  {:X}  ", multi),
        format!("{multi:x}")[..6].to_owned(),
        format!("{tie_low:x}")[..4].to_owned(),
        format!("{tie_high:x}")[..4].to_owned(),
    ] {
        assert_eq!(
            fx.call_guest(SYM_SHOW, &json!({ "id": query })).unwrap(),
            fx.call_hosted("schemas_show", &json!({ "id": query }))
                .unwrap(),
            "show mismatch for query {query:?}"
        );
    }

    // 4. Additive third name variant updates both guest and hosted identically.
    let mut addition = Fragment::empty();
    let gamma = addition.put::<UTF8String, _>("Gamma".to_owned());
    addition += entity! { ExclusiveId::force_ref(&multi) @ metadata::name: gamma };
    fx.commit(addition);

    let guest_after_list = fx.call_guest(SYM_LIST, &json!({})).unwrap();
    let hosted_after_list = fx.call_hosted("schemas_list", &json!({})).unwrap();
    assert_eq!(guest_after_list, hosted_after_list);
    assert!(
        guest_after_list
            .text
            .contains("Alpha / Beta / Gamma [3 name variants]")
    );

    let show_args = json!({ "id": format!("{multi:x}") });
    assert_eq!(
        fx.call_guest(SYM_SHOW, &show_args).unwrap(),
        fx.call_hosted("schemas_show", &show_args).unwrap()
    );
}

#[test]
fn schema_catalog_guest_refuses_bad_arguments_prefix_errors_and_missing_blobs() {
    let fx = SchemasFixture::new();

    // Two named entities sharing hex prefix "aa" and one unnamed entity with hex prefix "bb".
    let id_a1 = Id::new([0xaa, 0x11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]).unwrap();
    let id_a2 = Id::new([0xaa, 0x22, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]).unwrap();
    let unnamed_bb = Id::new([0xbb; 16]).unwrap();

    let mut fragment = Fragment::empty();
    let n1 = fragment.put::<UTF8String, _>("One".to_owned());
    let n2 = fragment.put::<UTF8String, _>("Two".to_owned());
    let desc_only = fragment.put::<UTF8String, _>("No name".to_owned());
    fragment += entity! { ExclusiveId::force_ref(&id_a1) @ metadata::name: n1 };
    fragment += entity! { ExclusiveId::force_ref(&id_a2) @ metadata::name: n2 };
    fragment += entity! { ExclusiveId::force_ref(&unnamed_bb) @ metadata::description: desc_only };
    fx.commit(fragment);

    // Argument validation refusals.
    for (sym, args) in [
        (SYM_LIST, json!({ "pile": "caller.pile" })),
        (SYM_LIST, json!({ "extra": true })),
        (SYM_SHOW, json!({})),
        (SYM_SHOW, json!({ "id": 42 })),
        (SYM_SHOW, json!({ "id": "aa11", "key": "caller.key" })),
    ] {
        assert!(
            fx.call_guest(sym, &args).is_err(),
            "expected refusal for {sym} {args}"
        );
    }

    // Prefix resolution error messages match hosted semantics.
    for (prefix, expected_substr) in [
        ("", "id prefix is empty"),
        ("   ", "id prefix is empty"),
        ("not-an-id", "no id matches prefix 'not-an-id'"),
        ("bbbb", "no id matches prefix 'bbbb'"),
        ("aa", "multiple ids match prefix 'aa'"),
        ("  AA  ", "multiple ids match prefix 'aa'"),
    ] {
        let guest_err = fx
            .call_guest(SYM_SHOW, &json!({ "id": prefix }))
            .unwrap_err()
            .to_string();
        let hosted_err = fx
            .call_hosted("schemas_show", &json!({ "id": prefix }))
            .unwrap_err()
            .to_string();
        assert!(
            guest_err.contains(expected_substr),
            "guest error for {prefix:?}: {guest_err}"
        );
        assert!(
            hosted_err.contains(expected_substr),
            "hosted error for {prefix:?}: {hosted_err}"
        );
    }

    // Missing text blob for a named entity fails cleanly instead of fabricating a label.
    let broken = Id::new([0xcc; 16]).unwrap();
    let missing_handle = Inline::<Handle<UTF8String>>::new([0xde; 32]);
    let mut bad = Fragment::empty();
    bad += entity! { ExclusiveId::force_ref(&broken) @ metadata::name: missing_handle };
    fx.commit(bad);

    assert!(fx.call_guest(SYM_LIST, &json!({})).is_err());
    assert!(fx.call_hosted("schemas_list", &json!({})).is_err());
    assert!(
        fx.call_guest(SYM_SHOW, &json!({ "id": format!("{broken:x}") }))
            .is_err()
    );

    // Invalid UTF-8 bytes behind a text handle also fail cleanly in both guest and hosted.
    let bad_utf8 = Id::new([0xcd; 16]).unwrap();
    let mut bad_utf8_frag = Fragment::empty();
    let raw_handle = bad_utf8_frag.put::<RawBytes, _>(vec![0xffu8, 0xfe]);
    let utf8_handle = Inline::<Handle<UTF8String>>::new(raw_handle.raw);
    bad_utf8_frag += entity! { ExclusiveId::force_ref(&bad_utf8) @ metadata::name: utf8_handle };
    fx.commit(bad_utf8_frag);

    assert!(
        fx.call_guest(SYM_SHOW, &json!({ "id": format!("{bad_utf8:x}") }))
            .is_err()
    );
    assert!(
        fx.call_hosted("schemas_show", &json!({ "id": format!("{bad_utf8:x}") }))
            .is_err()
    );
}

#[test]
fn schema_catalog_guest_partial_cover_notes_reads_and_missing_show() {
    let fx = SchemasFixture::new();

    let visible = Id::new([0x21; 16]).unwrap();
    let hidden = Id::new([0x29; 16]).unwrap();

    // Commit and maintain the first entity so Rank9 covers foundation 1.
    let mut f1 = Fragment::empty();
    let n1 = f1.put::<UTF8String, _>("VisibleSchema".to_owned());
    f1 += entity! { ExclusiveId::force_ref(&visible) @ metadata::name: n1 };
    fx.commit(f1);

    // Commit a second foundation WITHOUT running maintenance so it stays un-indexed.
    let mut f2 = Fragment::empty();
    let n2 = f2.put::<UTF8String, _>("HiddenSchema".to_owned());
    f2 += entity! { ExclusiveId::force_ref(&hidden) @ metadata::name: n2 };
    let unread_handle = fx.raw_commit(f2);

    // `schemas_list` reads visible entries and names the unread foundation.
    let listed = fx.call_guest(SYM_LIST, &json!({})).unwrap();
    assert!(listed.text.contains("VisibleSchema"));
    assert!(!listed.text.contains("HiddenSchema"));
    assert!(
        listed.notes.iter().any(|n| n.contains(&unread_handle)),
        "list notes missing unread handle {unread_handle}: {:?}",
        listed.notes
    );

    // `schemas_show` on the visible entity succeeds and names the unread foundation.
    let shown = fx
        .call_guest(SYM_SHOW, &json!({ "id": format!("{visible:x}")[..6] }))
        .unwrap();
    assert!(shown.text.contains("name: VisibleSchema"));
    assert!(
        shown.notes.iter().any(|n| n.contains(&unread_handle)),
        "show notes missing unread handle {unread_handle}: {:?}",
        shown.notes
    );

    // `schemas_show` on the hidden entity fails and attaches the unread foundation note.
    let missing_err = fx
        .call_guest(SYM_SHOW, &json!({ "id": format!("{hidden:x}")[..6] }))
        .unwrap_err();
    let missing_msg = format!("{missing_err:#}");
    assert!(
        missing_msg.contains("no id matches prefix"),
        "unexpected error: {missing_msg}"
    );
    assert!(
        missing_msg.contains(&unread_handle),
        "missing-show error omitted unread handle {unread_handle}: {missing_msg}"
    );

    // After maintenance, both entities are visible with zero notes and exact hosted parity.
    fx.maintain();
    assert_eq!(
        fx.call_guest(SYM_LIST, &json!({})).unwrap(),
        fx.call_hosted("schemas_list", &json!({})).unwrap()
    );
    assert!(
        fx.call_guest(SYM_LIST, &json!({}))
            .unwrap()
            .notes
            .is_empty()
    );
    let hidden_args = json!({ "id": format!("{hidden:x}")[..6] });
    assert_eq!(
        fx.call_guest(SYM_SHOW, &hidden_args).unwrap(),
        fx.call_hosted("schemas_show", &hidden_args).unwrap()
    );
}

#[test]
fn schema_catalog_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let rust_tc = RustToolchain::discover().expect("Rust toolchain must be installed");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let guests_dir = manifest_dir.join("../../guests");
    let kit_target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("schema-catalog-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &kit_target,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let raw_lib = std::fs::read_to_string(guests_dir.join("schema_catalog/src/lib.rs")).unwrap();
    let lib_src = raw_lib.replace(
        "#[path = \"../../../../faculties/src/schemas/atlas.rs\"]\n",
        "",
    );
    assert_ne!(lib_src, raw_lib, "guest lib.rs #[path] line moved");
    let atlas_src =
        std::fs::read_to_string(manifest_dir.join("../../../faculties/src/schemas/atlas.rs"))
            .unwrap();

    let mut fx = SchemasFixture::new();
    let entity_id = Id::new([0x88; 16]).unwrap();
    let mut seed = Fragment::empty();
    let name_a = seed.put::<UTF8String, _>("KitAlpha".to_owned());
    let name_b = seed.put::<UTF8String, _>("KitBeta".to_owned());
    let desc = seed.put::<UTF8String, _>("Compiled through default RustDepKit".to_owned());
    seed += entity! { ExclusiveId::force_ref(&entity_id) @
        metadata::name: name_b,
        metadata::name: name_a,
        metadata::description: desc,
    };
    fx.commit(seed);

    let (h_lib, h_atlas) = fx
        .storage
        .with_store(|store, _signer, _runtime| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_atlas: Inline<Handle<UTF8String>> =
                store.put(atlas_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_atlas))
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
                path: "atlas.rs",
                blob_handle: h_atlas,
            },
        ],
        exports: vec![
            FacultyExportSpec::host_bytes(SYM_LIST),
            FacultyExportSpec::host_bytes(SYM_SHOW),
        ],
        kit: Some(&kit),
    };
    let inputs =
        rust_build_input_resource(&rust_tc.version, &rust_tc.target_triple, &spec).unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let compiled = compile_verified_sources(
        &rust_tc,
        inputs,
        &spec,
        &[("lib.rs", lib_src), ("atlas.rs", atlas_src)],
        scratch.path(),
    )
    .expect("compile schema_catalog guest via default erlkonig-guest RustDepKit");

    let loaded =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    fx.guest = loaded;
    assert_eq!(
        fx.call_guest(SYM_LIST, &json!({})).unwrap(),
        fx.call_hosted("schemas_list", &json!({})).unwrap()
    );
    let show_args = json!({ "id": format!("{entity_id:x}")[..8] });
    assert_eq!(
        fx.call_guest(SYM_SHOW, &show_args).unwrap(),
        fx.call_hosted("schemas_show", &show_args).unwrap()
    );
}
