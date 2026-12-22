//! Knowledge Health faculty (all 6 MCP tools) as a native Rust guest
//! (`guests/knowledge_health`), verified byte-for-byte against hosted
//! `faculties::knowledge::health::mcp::KnowledgeHealth`, including forks,
//! legacy + native revisions, supersedes cycles, archived entries, relation-
//! prefixed `wiki:`/`knowledge:` links, partial-cover note surfacing, and
//! compilation through the default `RustDepKit`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::knowledge::{self as host_knowledge, health::mcp as hosted_mcp, RevisionDraft};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::schemas::wiki::{
    attrs as wiki_attrs, DEFAULT_SCOPE_ID as WIKI, KIND_VERSION_ID, TAG_ARCHIVED_ID, TAG_SPECS,
};
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::SimpleArchive;
use triblespace::prelude::{genid, ExclusiveId, Fragment, Id, TryToInline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_HEALTH: &str = "erlkonig_knowledge_health";
const SYM_TAG_COUNTS: &str = "erlkonig_knowledge_tag_counts";
const SYM_QUALITY: &str = "erlkonig_knowledge_quality";
const SYM_HUBS: &str = "erlkonig_knowledge_hubs";
const SYM_RISK: &str = "erlkonig_knowledge_risk";
const SYM_ORPHANS: &str = "erlkonig_knowledge_orphans";

const ALL_SYMBOLS: &[&str] = &[
    SYM_HEALTH,
    SYM_TAG_COUNTS,
    SYM_QUALITY,
    SYM_HUBS,
    SYM_RISK,
    SYM_ORPHANS,
];

static KNOWLEDGE_HEALTH_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-knowledge-health-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-knowledge-health-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_knowledge_health_guest.dylib"
    } else {
        "liberlkonig_knowledge_health_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct KhFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    source: Collection<SimpleArchive>,
    hosted: hosted_mcp::KnowledgeHealth,
    host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

impl KhFixture {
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
                    .collection("knowledge", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(source)
            })
            .unwrap();
        let scoped = storage
            .clone()
            .with_collections(BTreeMap::from([(WIKI, source.handle())]));
        let hosted = hosted_mcp::KnowledgeHealth::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0x66; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &KNOWLEDGE_HEALTH_IMAGE),
            &KNOWLEDGE_HEALTH_IMAGE,
        )
        .unwrap();
        Self {
            _dir: dir,
            storage: scoped.clone(),
            source,
            hosted,
            host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([WIKI]),
                allowed_write_roles: BTreeSet::new(),
                scoped_storage: scoped,
            },
            guest,
        }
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
            .with_authored(|writer, runtime| {
                let latest = writer.store().attach(
                    self.source,
                    triblespace::core::collection::latest::latest_states(metadata::supersedes.id()),
                )?;
                writer.maintain_attached(latest, runtime)?;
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

    fn assert_all_six_match_hosted(&self) {
        let cases: &[(&str, &str, Value)] = &[
            (SYM_HEALTH, "knowledge_health", json!({})),
            (SYM_TAG_COUNTS, "knowledge_tag_counts", json!({})),
            (SYM_QUALITY, "knowledge_quality", json!({})),
            (SYM_HUBS, "knowledge_hubs", json!({})),
            (SYM_HUBS, "knowledge_hubs", json!({"top": 2})),
            (SYM_RISK, "knowledge_risk", json!({})),
            (SYM_ORPHANS, "knowledge_orphans", json!({})),
            (SYM_ORPHANS, "knowledge_orphans", json!({"top": 2})),
        ];
        for (sym, hosted, args) in cases {
            assert_eq!(
                self.call_guest(sym, args).unwrap(),
                self.call_hosted(hosted, args).unwrap(),
                "mismatch on {hosted} with {args}"
            );
        }
    }
}

fn rev(
    author: Id,
    title: &str,
    content: &str,
    tags: BTreeSet<Id>,
    predecessors: BTreeSet<Id>,
) -> (Fragment, Id) {
    let epoch = hifitime::Epoch::from_tai_seconds(1_766_000_000.0);
    let authored_at = (epoch, epoch).try_to_inline().unwrap();
    host_knowledge::revision_record(RevisionDraft {
        title: title.to_owned(),
        content: content.to_owned(),
        tags,
        predecessors,
        author,
        authored_at,
    })
    .unwrap()
}

#[test]
fn knowledge_health_guest_matches_hosted_across_empty_forks_legacy_cycles_and_risk() {
    let fx = KhFixture::new();

    // Empty collection parity across all 6 tools.
    fx.assert_all_six_match_hosted();

    let author = genid().id;
    let (pub_frag, tag_published, _) = host_knowledge::tag_record("published").unwrap();
    let (ref_frag, tag_refuted, _) = host_knowledge::tag_record("refuted").unwrap();
    let (warn_frag, tag_warn, _) = host_knowledge::tag_record("audit-warning").unwrap();
    let (arch_frag, _, _) = host_knowledge::tag_record("archived").unwrap();
    // Built-in TAG_SPECS tag without an explicit metadata::name entity ("hypothesis").
    let tag_hypothesis = TAG_SPECS
        .iter()
        .find_map(|(id, name)| (*name == "hypothesis").then_some(*id))
        .unwrap();
    // Multi-named custom tag ("alpha / beta") + unnamed unknown tag (hex fallback).
    let multi_tag = genid().id;
    let mut multi_tag_frag = Fragment::empty();
    let h_a = multi_tag_frag.put("alpha".to_owned());
    let h_b = multi_tag_frag.put("beta".to_owned());
    multi_tag_frag += entity! { ExclusiveId::force_ref(&multi_tag) @ metadata::name: h_a, metadata::name: h_b };
    let unnamed_tag = genid().id;

    // 1. Hub entry with supersession chain (v1 -> v2), tagged published + hypothesis.
    let (hub_v1_f, hub_v1) = rev(author, "Hub v1", "Initial body", BTreeSet::new(), BTreeSet::new());
    let (hub_v2_f, hub_v2) = rev(
        author,
        "Hub Entry",
        "No outgoing links here",
        BTreeSet::from([tag_published, tag_hypothesis]),
        BTreeSet::from([hub_v1]),
    );

    // 2. Refuted entry (cited by others).
    let (refuted_f, refuted_id) = rev(
        author,
        "Refuted Claim",
        "Superseded theory",
        BTreeSet::from([tag_refuted, multi_tag]),
        BTreeSet::new(),
    );

    // 3. Audit-warning entry.
    let (warn_f, warn_id) = rev(
        author,
        "Audit Warned Note",
        "Needs recheck",
        BTreeSet::from([tag_warn, unnamed_tag]),
        BTreeSet::new(),
    );

    // 4. Divergent fork entry: one head cites Hub (via old v1!) + Refuted (relation prefix) + missing + files:,
    //    the other head has no links -> mixed_orphans = 1, forks = 1!
    let (fork_root_f, fork_root) = rev(author, "Fork Base", "base", BTreeSet::new(), BTreeSet::new());
    let missing_id = genid().id;
    let (fork_left_f, _) = rev(
        author,
        "Fork Left",
        &format!(
            "see #link(\"wiki:{hub_v1:x}\") and #link(\"knowledge:cites:{refuted_id:x}\") and #link(\"wiki:{missing_id:x}\") and #link(\"files:{missing_id:x}\")"
        ),
        BTreeSet::from([tag_published]),
        BTreeSet::from([fork_root]),
    );
    let (fork_right_f, _) = rev(
        author,
        "Fork Right",
        "plain orphan branch",
        BTreeSet::new(),
        BTreeSet::from([fork_root]),
    );

    // 5. Legacy KIND_VERSION_ID entry citing Hub v2 and Audit Warned Note.
    let legacy_id = genid().id;
    let mut legacy_f = Fragment::empty();
    let leg_title = legacy_f.put("Legacy Version Entry".to_owned());
    let leg_body = legacy_f.put(format!(
        "#link(\"knowledge:{hub_v2:x}\") #link(\"wiki:depends_on:{warn_id:x}\")"
    ));
    legacy_f += entity! { ExclusiveId::force_ref(&legacy_id) @
        metadata::tag: &KIND_VERSION_ID,
        wiki_attrs::title: leg_title,
        wiki_attrs::content: leg_body,
    };

    // 6. Archived entry (hidden from active counts, still in selectors).
    let (arch_rev_f, arch_rev_id) = rev(
        author,
        "Archived Entry",
        "retired text",
        BTreeSet::from([TAG_ARCHIVED_ID]),
        BTreeSet::new(),
    );

    // 7. Entry citing Archived Entry (resolves uniquely in health, not active hub).
    let (cites_arch_f, _) = rev(
        author,
        "Cites Archived",
        &format!("#link(\"wiki:{arch_rev_id:x}\")"),
        BTreeSet::new(),
        BTreeSet::new(),
    );

    // 8. Supersedes cycle (both members superseded -> inactive).
    let cyc_a = genid().id;
    let cyc_b = genid().id;
    let mut cyc_f = Fragment::empty();
    let ct = cyc_f.put("Cycle".to_owned());
    let cb = cyc_f.put("loop".to_owned());
    cyc_f += entity! { ExclusiveId::force_ref(&cyc_a) @
        metadata::tag: &KIND_VERSION_ID,
        wiki_attrs::title: ct,
        wiki_attrs::content: cb,
        metadata::supersedes: &cyc_b,
    };
    cyc_f += entity! { ExclusiveId::force_ref(&cyc_b) @
        metadata::tag: &KIND_VERSION_ID,
        wiki_attrs::title: ct,
        wiki_attrs::content: cb,
        metadata::supersedes: &cyc_a,
    };

    fx.raw_commit(
        pub_frag
            + ref_frag
            + warn_frag
            + arch_frag
            + multi_tag_frag
            + hub_v1_f
            + hub_v2_f
            + refuted_f
            + warn_f
            + fork_root_f
            + fork_left_f
            + fork_right_f
            + legacy_f
            + arch_rev_f
            + cites_arch_f
            + cyc_f,
    );
    fx.maintain();

    fx.assert_all_six_match_hosted();
}

#[test]
fn knowledge_health_guest_partial_cover_notes_and_invalid_arguments() {
    let fx = KhFixture::new();
    let author = genid().id;
    let (vis_f, _) = rev(author, "Visible", "body", BTreeSet::new(), BTreeSet::new());
    fx.raw_commit(vis_f);
    fx.maintain();

    // Commit an un-indexed raw foundation so Rank9 cover is partial.
    let (hidden_f, _) = rev(author, "Hidden", "body", BTreeSet::new(), BTreeSet::new());
    let unread_hex = fx.raw_commit(hidden_f);

    for (sym, args) in [
        (SYM_HEALTH, json!({})),
        (SYM_TAG_COUNTS, json!({})),
        (SYM_QUALITY, json!({})),
        (SYM_HUBS, json!({})),
        (SYM_RISK, json!({})),
        (SYM_ORPHANS, json!({})),
    ] {
        let out = fx.call_guest(sym, &args).unwrap();
        assert!(
            out.notes.iter().any(|n| n.contains(&unread_hex)),
            "{sym} missed unread foundation note {unread_hex}: {:?}",
            out.notes
        );
    }

    // Argument validation.
    for sym in [SYM_HEALTH, SYM_TAG_COUNTS, SYM_QUALITY, SYM_RISK] {
        assert!(fx.call_guest(sym, &json!({"extra": 1})).is_err());
    }
    for sym in [SYM_HUBS, SYM_ORPHANS] {
        assert!(fx.call_guest(sym, &json!({"top": -1})).is_err());
        assert!(fx.call_guest(sym, &json!({"extra": 1})).is_err());
    }
}

#[test]
fn knowledge_health_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let rust_tc = RustToolchain::discover().expect("Rust toolchain must be installed");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let guests_dir = manifest_dir.join("../../guests");
    let kit_target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("knowledge-health-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &kit_target,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let lib_src =
        std::fs::read_to_string(guests_dir.join("knowledge_health/src/lib.rs")).unwrap();

    let mut fx = KhFixture::new();
    let h_lib = fx
        .storage
        .with_store(|store, _, _| {
            let h: triblespace::prelude::Inline<
                triblespace::prelude::inlineencodings::Handle<
                    triblespace::prelude::blobencodings::UTF8String,
                >,
            > = store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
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
    let compiled = compile_verified_sources(
        &rust_tc,
        inputs,
        &spec,
        &[("lib.rs", lib_src)],
        scratch.path(),
    )
    .expect("compile knowledge_health guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    let author = genid().id;
    let (pub_f, tag_pub, _) = host_knowledge::tag_record("published").unwrap();
    let (a_f, a_id) = rev(author, "Kit Root", "root", BTreeSet::from([tag_pub]), BTreeSet::new());
    let (b_f, _) = rev(
        author,
        "Kit Leaf",
        &format!("cites #link(\"knowledge:{a_id:x}\")"),
        BTreeSet::new(),
        BTreeSet::new(),
    );
    fx.raw_commit(pub_f + a_f + b_f);
    fx.maintain();
    fx.assert_all_six_match_hosted();
}
