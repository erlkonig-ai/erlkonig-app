//! Knowledge guest queries and successor writes, compared with hosted
//! `faculties::knowledge::mcp::Knowledge`.
//!
//! Covers:
//! 1. Empty workspace + multi-revision history with persona `by=` labels (both
//!    with `RELATIONS` routed and falling back to hex IDs when `RELATIONS` is
//!    absent), `knowledge_diff` (default and explicit 1-based `from`/`to`),
//!    forked entries (`knowledge_show` fork banner vs `exact: true`, `[fork]`
//!    in `knowledge_list`), original-source provenance citations, legacy
//!    `KIND_VERSION_ID` + legacy fragment anchors, archived-target breakage &
//!    `strict: true` refusal, backlink tag & relation-type filters, supersedes
//!    cycles (stateless entries) & multi-reading notes on `knowledge_check`,
//!    and `knowledge_tag_list` / idempotent `knowledge_tag_mint`.
//! 2. Partial-cover tolerance on reads (unread-foundation note surfaced) vs
//!    strict `knowledge_tag_mint` refusal with 0 foundations and 0 pile bytes
//!    appended.
//! 3. Invalid arguments, read-only pin refusal on `knowledge_tag_mint` (while
//!    idempotent existing-tag lookup & reads still succeed), and selector
//!    diagnostics (`explain_selector` for legacy anchors / tags / unwritten).
//! 4. Fork reconciliation and no-op writes on independent piles with matching signers.
//! 5. Compilation + execution of all exports via the default `RustDepKit`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{Result, anyhow};
use faculties::knowledge::{self as knowledge_model, RevisionDraft, mcp as hosted_mcp};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::relations::{self as relations_model, ProfileInput};
use faculties::schemas::files::{
    file as file_attrs, DEFAULT_SCOPE_ID as FILES, KIND_DIRECTORY, KIND_FILE, KIND_IMPORT,
};
use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS;
use faculties::schemas::wiki::{
    DEFAULT_SCOPE_ID as WIKI, KIND_SOURCE_PROVENANCE, KIND_VERSION_ID, TAG_ARCHIVED_ID,
    attrs as wiki_attrs, authorship_fragment,
};
use faculties::storage::{Author, NodeKey, Storage};
use serde_json::{Value, json};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::latest::latest_states;
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::{RawBytes, SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
use triblespace::prelude::{ExclusiveId, Fragment, Id, Inline, genid};

use super::*;
use crate::faculty_artifact::{FacultyExportSpec, LoadedFaculty, artifact_resource};
use crate::rust_faculty::{
    DEFAULT_RUST_GUEST_DIRECT_CRATES, DEFAULT_RUST_GUEST_PACKAGE, RustBuildSpec, RustDepKit,
    RustSourceFile, RustToolchain, build_input_resource as rust_build_input_resource,
    compile_verified_sources,
};

const SYM_SHOW: &str = "erlkonig_knowledge_show";
const SYM_LIST: &str = "erlkonig_knowledge_list";
const SYM_HISTORY: &str = "erlkonig_knowledge_history";
const SYM_DIFF: &str = "erlkonig_knowledge_diff";
const SYM_TAG_LIST: &str = "erlkonig_knowledge_tag_list";
const SYM_TAG_MINT: &str = "erlkonig_knowledge_tag_mint";
const SYM_LINKS: &str = "erlkonig_knowledge_links";
const SYM_CHECK: &str = "erlkonig_knowledge_check";
const SYM_FIX_TRUNCATED: &str = "erlkonig_knowledge_fix_truncated";

const ALL_SYMBOLS: [&str; 14] = [
    SYM_SHOW,
    SYM_LIST,
    SYM_HISTORY,
    SYM_DIFF,
    SYM_TAG_LIST,
    SYM_TAG_MINT,
    SYM_LINKS,
    SYM_CHECK,
    SYM_FIX_TRUNCATED,
    "erlkonig_knowledge_archive",
    "erlkonig_knowledge_restore",
    "erlkonig_knowledge_revert",
    "erlkonig_knowledge_tag_add",
    "erlkonig_knowledge_tag_remove",
];

static KNOWLEDGE_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "--offline",
            "-p",
            "erlkonig-knowledge-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-knowledge-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_knowledge_guest.dylib"
    } else {
        "liberlkonig_knowledge_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

fn tai_point(secs: i64) -> Inline<NsTAIInterval> {
    let ns = i128::from(secs) * 1_000_000_000;
    let be = ((ns as u128) ^ (1u128 << 127)).to_be_bytes();
    let mut raw = [0u8; 32];
    raw[0..16].copy_from_slice(&be);
    raw[16..32].copy_from_slice(&be);
    Inline::new(raw)
}

struct KnowledgeFixture {
    _dir: tempfile::TempDir,
    pile_path: PathBuf,
    storage: Storage,
    wiki_source: Collection<SimpleArchive>,
    relations_source: Collection<SimpleArchive>,
    files_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Knowledge,
    guest_host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

fn test_collection(storage: &Storage, name: &str) -> Collection<SimpleArchive> {
    storage
        .with_authored(|writer, _| match writer.key() {
            NodeKey::Legacy(signer) => writer
                .store()
                .collection(name, private_policy(signer.verifying_key()))
                .map_err(|e| anyhow!("{e:?}")),
            NodeKey::Keyed(node) => {
                Storage::register_keyed_private_named(writer.store(), name, node.public_key())
            }
        })
        .unwrap()
}

impl KnowledgeFixture {
    fn new() -> Self {
        Self::with_key(None)
    }

    fn with_key(test_key: Option<PathBuf>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        let pile_path = layout.default_pile();
        let key = test_key.unwrap_or_else(|| {
            crate::init::prepare(&layout.bootstrap()).unwrap();
            layout.default_key()
        });
        crate::init::ensure_pile(&pile_path, true).unwrap();
        let storage = Storage::shared_local(pile_path.clone(), Some(key));
        let wiki_source = test_collection(&storage, "knowledge-guest");
        let relations_source = test_collection(&storage, "knowledge-relations");
        let files_source = test_collection(&storage, "knowledge-files");
        storage
            .with_authored(|writer, _| {
                let store = writer.store();
                store.attach(wiki_source, latest_states(metadata::supersedes.id()))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))
            })
            .unwrap();

        let scoped = storage.with_collections(BTreeMap::from([
            (WIKI, wiki_source.into()),
            (RELATIONS, relations_source.into()),
            (FILES, files_source.into()),
        ]));
        let hosted = hosted_mcp::Knowledge::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xAA; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &KNOWLEDGE_IMAGE),
            &KNOWLEDGE_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            pile_path,
            storage: scoped.clone(),
            wiki_source,
            relations_source,
            files_source,
            hosted,
            guest_host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([WIKI, RELATIONS, FILES]),
                allowed_write_roles: BTreeSet::new(),
                scoped_storage: scoped,
            },
            guest,
        }
    }

    fn commit_wiki(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, runtime| {
                writer.commit(self.wiki_source, fragment)?;
                let latest = writer
                    .store()
                    .attach(self.wiki_source, latest_states(metadata::supersedes.id()))?;
                writer.maintain_attached(latest, runtime)?;
                writer.ensure_downstream(self.wiki_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn maintain_wiki_latest(&self) {
        self.storage
            .with_authored(|writer, runtime| {
                let latest = writer
                    .store()
                    .attach(self.wiki_source, latest_states(metadata::supersedes.id()))?;
                writer.maintain_attached(latest, runtime)?;
                writer.ensure_downstream(self.wiki_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn commit_relations(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.relations_source, fragment)?;
                writer.ensure_downstream(self.relations_source)?;
                Ok(())
            })
            .unwrap();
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

    fn raw_commit_files(&self, fragment: Fragment) {
        self.storage
            .with_store(|store, signer, _| {
                store
                    .commit(self.files_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_wiki(&self, fragment: Fragment) -> String {
        self.storage
            .with_store(|store, signer, _| {
                let handle = store
                    .commit(self.wiki_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(hex::encode(handle.data().raw))
            })
            .unwrap()
    }

    fn wiki_foundation_count(&self) -> usize {
        self.storage
            .with_authored(|writer, _| {
                let snap = writer.store().snapshot()?;
                let admitted = self.wiki_source.admitted(&snap)?;
                Ok(admitted.len())
            })
            .unwrap()
    }

    fn pile_len(&self) -> u64 {
        std::fs::metadata(&self.pile_path).unwrap().len()
    }

    fn call_guest_with_roles(
        &self,
        symbol: &str,
        allowed_roles: BTreeSet<Id>,
        writable: bool,
        args: &Value,
    ) -> Result<Rendered> {
        let host = ScopedWorkspaceHost {
            workspace_id: self.guest_host.workspace_id,
            allowed_roles,
            allowed_write_roles: if writable {
                BTreeSet::from([WIKI])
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

    fn call_guest(&self, symbol: &str, writable: bool, args: &Value) -> Result<Rendered> {
        self.call_guest_with_roles(
            symbol,
            self.guest_host.allowed_roles.clone(),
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
fn knowledge_guest_full_8_tool_parity_against_hosted() {
    let fx = KnowledgeFixture::new();

    // 1. Empty workspace parity.
    fx.assert_parity(SYM_LIST, "knowledge_list", false, &json!({}));
    fx.assert_parity(SYM_TAG_LIST, "knowledge_tag_list", false, &json!({}));
    fx.assert_parity(SYM_LINKS, "knowledge_links", false, &json!({}));
    fx.assert_parity(SYM_CHECK, "knowledge_check", false, &json!({}));

    // 2. Seed a Relations persona ("Scribe") for `knowledge_history` `by=` labels.
    let person_anchor = Id::new([0x10; 16]).unwrap();
    let (person_frag, _, _) = relations_model::person_fragment(
        person_anchor,
        ProfileInput {
            label: "Scribe".to_owned(),
            ..ProfileInput::default()
        },
    )
    .unwrap();
    fx.commit_relations(person_frag);

    // 3. Seed tags, multi-revision history with persona authorship, provenance citation,
    //    forked entry, archived entry, legacy version + fragment anchor, backlinks, and a cycle.
    let signer_author = Id::new([0x20; 16]).unwrap();
    let (tag_design_frag, tag_design, _) = knowledge_model::tag_record("design").unwrap();
    let (tag_spec_frag, tag_spec, _) = knowledge_model::tag_record("spec").unwrap();
    let (tag_arch_frag, tag_arch, _) = knowledge_model::tag_record("archived").unwrap();
    assert_eq!(tag_arch, TAG_ARCHIVED_ID);
    fx.commit_wiki(tag_design_frag);
    fx.commit_wiki(tag_spec_frag);
    fx.commit_wiki(tag_arch_frag);

    // Entry A: archived target (to trigger archived-target breakage in links & check)
    let (rev_a_frag, rev_a) = knowledge_model::revision_record(RevisionDraft {
        title: "Archived Old Page".into(),
        content: "Historical text.\n".into(),
        tags: BTreeSet::from([TAG_ARCHIVED_ID]),
        predecessors: BTreeSet::new(),
        author: signer_author,
        authored_at: tai_point(1_700_000_010),
    })
    .unwrap();
    fx.commit_wiki(rev_a_frag);

    // Entry B: 2-revision entry with persona authorship on v2 + source provenance + citations
    let (rev_b1_frag, rev_b1) = knowledge_model::revision_record(RevisionDraft {
        title: "Core Architecture".into(),
        content: "Line one.\nLine two.\n".into(),
        tags: BTreeSet::from([tag_design]),
        predecessors: BTreeSet::new(),
        author: signer_author,
        authored_at: tai_point(1_700_000_020),
    })
    .unwrap();
    fx.commit_wiki(rev_b1_frag);

    let legacy_anchor = Id::new([0x99; 16]).unwrap();
    let unwritten_target = Id::new([0x88; 16]).unwrap();
    let (mut rev_b2_frag, rev_b2) = knowledge_model::revision_record(RevisionDraft {
        title: "Core Architecture v2".into(),
        content: format!(
            "Line one.\nLine two updated.\nSee #link(\"knowledge:supports:{rev_a:x}\")[Old] \
             and #link(\"wiki:{legacy_anchor:x}\")[Legacy] \
             and #link(\"knowledge:{unwritten_target:x}\")[Future].\n"
        ),
        tags: BTreeSet::from([tag_design, tag_spec]),
        predecessors: BTreeSet::from([rev_b1]),
        author: signer_author,
        authored_at: tai_point(1_700_000_030),
    })
    .unwrap();
    rev_b2_frag +=
        authorship_fragment(rev_b2, Some(person_anchor), Some(tai_point(1_700_000_031))).unwrap();
    // Attach a `KIND_SOURCE_PROVENANCE` record pointing at a content hash.
    let file_hash: Inline<Handle<RawBytes>> = Inline::new([0xAB; 32]);
    rev_b2_frag += entity! {
        metadata::tag: &KIND_SOURCE_PROVENANCE,
        wiki_attrs::revision: &rev_b2,
        wiki_attrs::references_file_content: file_hash,
    };
    fx.commit_wiki(rev_b2_frag);

    // Entry C: forked entry citing rev_b1 (with relation `refines`) + legacy version with anchor
    let legacy_rev = Id::new([0x33; 16]).unwrap();
    let mut legacy_frag = Fragment::empty();
    let leg_title = legacy_frag.put("Legacy Page".to_owned());
    let leg_content = legacy_frag.put(format!(
        "Links #link(\"knowledge:refines:{rev_b1:x}\")[B].\n"
    ));
    legacy_frag += entity! { ExclusiveId::force_ref(&legacy_rev) @
        metadata::tag: &KIND_VERSION_ID,
        wiki_attrs::title: leg_title,
        wiki_attrs::content: leg_content,
        wiki_attrs::fragment: &legacy_anchor,
        metadata::created_at: tai_point(1_700_000_040),
    };
    fx.commit_wiki(legacy_frag);

    let (fork_1_frag, fork_1) = knowledge_model::revision_record(RevisionDraft {
        title: "Forked Note Left".into(),
        content: format!("Left cites #link(\"wiki:refines:{rev_b2:x}\")[B2].\n"),
        tags: BTreeSet::from([tag_spec]),
        predecessors: BTreeSet::from([legacy_rev]),
        author: signer_author,
        authored_at: tai_point(1_700_000_050),
    })
    .unwrap();
    let (fork_2_frag, fork_2) = knowledge_model::revision_record(RevisionDraft {
        title: "Forked Note Right".into(),
        content: "Right branch.\n".into(),
        tags: BTreeSet::from([tag_design]),
        predecessors: BTreeSet::from([legacy_rev]),
        author: signer_author,
        authored_at: tai_point(1_700_000_060),
    })
    .unwrap();
    fx.commit_wiki(fork_1_frag);
    fx.commit_wiki(fork_2_frag);

    // Entry D: supersedes cycle (stateless entry -> emits observation note on knowledge_check)
    let cyc_1 = Id::new([0x41; 16]).unwrap();
    let cyc_2 = Id::new([0x42; 16]).unwrap();
    let mut cyc_frag = Fragment::empty();
    let c1t = cyc_frag.put("Cycle One".to_owned());
    let c1c = cyc_frag.put("Body one.\n".to_owned());
    let c2t = cyc_frag.put("Cycle Two".to_owned());
    let c2c = cyc_frag.put("Body two.\n".to_owned());
    cyc_frag += entity! { ExclusiveId::force_ref(&cyc_1) @
        metadata::tag: &KIND_VERSION_ID,
        wiki_attrs::title: c1t,
        wiki_attrs::content: c1c,
        metadata::supersedes: &cyc_2,
    };
    cyc_frag += entity! { ExclusiveId::force_ref(&cyc_2) @
        metadata::tag: &KIND_VERSION_ID,
        wiki_attrs::title: c2t,
        wiki_attrs::content: c2c,
        metadata::supersedes: &cyc_1,
    };
    fx.commit_wiki(cyc_frag);

    // 4. Verify byte-for-byte parity across all 8 tools!
    let b1_prefix = format!("{rev_b1:x}")[..8].to_owned();
    let show_b = fx.assert_parity(SYM_SHOW, "knowledge_show", false, &json!({"id": b1_prefix}));
    assert!(show_b.text.contains("Core Architecture v2"));
    assert!(show_b.text.contains("Originalquelle"));
    fx.assert_parity(
        SYM_SHOW,
        "knowledge_show",
        false,
        &json!({"id": b1_prefix, "exact": true}),
    );

    // Forked entry show (banner) vs exact pin.
    let fork_show = fx.assert_parity(
        SYM_SHOW,
        "knowledge_show",
        false,
        &json!({"id": format!("{legacy_rev:x}")[..8]}),
    );
    assert!(fork_show.text.starts_with("fork: 2 current revisions"));
    fx.assert_parity(
        SYM_SHOW,
        "knowledge_show",
        false,
        &json!({"id": format!("{fork_1:x}")[..8], "exact": true}),
    );
    // Cycle entry show falls back to named revision cleanly.
    fx.assert_parity(
        SYM_SHOW,
        "knowledge_show",
        false,
        &json!({"id": format!("{cyc_1:x}")[..8]}),
    );

    // `knowledge_list`: default, all=true, tag filter, backlink tag & type filters.
    fx.assert_parity(SYM_LIST, "knowledge_list", false, &json!({}));
    fx.assert_parity(SYM_LIST, "knowledge_list", false, &json!({"all": true}));
    fx.assert_parity(
        SYM_LIST,
        "knowledge_list",
        false,
        &json!({"tags": ["design"]}),
    );
    fx.assert_parity(
        SYM_LIST,
        "knowledge_list",
        false,
        &json!({"with_backlink_tag": ["spec"], "with_backlink_type": ["refines"]}),
    );
    fx.assert_parity(
        SYM_LIST,
        "knowledge_list",
        false,
        &json!({"without_backlink_type": ["supports"], "all": true}),
    );
    fx.assert_parity(
        SYM_LIST,
        "knowledge_list",
        false,
        &json!({"without_backlink_tag": ["design"], "all": true}),
    );

    // `knowledge_history`: with persona `by=Scribe` label, cycle, and forked entry.
    let hist_b = fx.assert_parity(
        SYM_HISTORY,
        "knowledge_history",
        false,
        &json!({"id": b1_prefix}),
    );
    assert!(hist_b.text.contains("by=Scribe"), "{}", hist_b.text);
    fx.assert_parity(
        SYM_HISTORY,
        "knowledge_history",
        false,
        &json!({"id": format!("{fork_2:x}")[..8]}),
    );
    fx.assert_parity(
        SYM_HISTORY,
        "knowledge_history",
        false,
        &json!({"id": format!("{cyc_1:x}")[..8]}),
    );

    // Guest `knowledge_history` WITHOUT `RELATIONS` routed falls back to hex person ID cleanly!
    let hist_no_rel = fx
        .call_guest_with_roles(
            SYM_HISTORY,
            BTreeSet::from([WIKI]),
            false,
            &json!({"id": b1_prefix}),
        )
        .unwrap();
    assert!(
        hist_no_rel.text.contains(&format!("by={person_anchor:x}")),
        "{}",
        hist_no_rel.text
    );

    // `knowledge_diff`: default last-two and explicit 1-based `from`/`to`.
    fx.assert_parity(SYM_DIFF, "knowledge_diff", false, &json!({"id": b1_prefix}));
    fx.assert_parity(
        SYM_DIFF,
        "knowledge_diff",
        false,
        &json!({"id": format!("{legacy_rev:x}")[..8], "from": 1, "to": 2}),
    );

    // `knowledge_tag_list` and `knowledge_tag_mint` (existing, new, and repeat).
    fx.assert_parity(SYM_TAG_LIST, "knowledge_tag_list", false, &json!({}));
    let before_existing = fx.wiki_foundation_count();
    fx.assert_parity(
        SYM_TAG_MINT,
        "knowledge_tag_mint",
        true,
        &json!({"name": "  DESIGN  "}),
    );
    assert_eq!(
        fx.wiki_foundation_count(),
        before_existing,
        "minting an existing tag must not append a commit"
    );

    // Mint a brand-new tag via guest, then verify hosted sees the exact same tag ID!
    let minted_guest = fx
        .call_guest(SYM_TAG_MINT, true, &json!({"name": "Fresh-Tag"}))
        .unwrap();
    fx.maintain_wiki_latest();
    let minted_hosted = fx
        .call_hosted("knowledge_tag_mint", &json!({"name": "fresh-tag"}))
        .unwrap();
    assert_eq!(minted_guest, minted_hosted);
    fx.assert_parity(SYM_TAG_LIST, "knowledge_tag_list", false, &json!({}));

    // `knowledge_links`: entry mode + global audit mode + strict refusal on archived target.
    fx.assert_parity(
        SYM_LINKS,
        "knowledge_links",
        false,
        &json!({"id": b1_prefix}),
    );
    fx.assert_parity(SYM_LINKS, "knowledge_links", false, &json!({"top": 5}));
    assert!(
        fx.call_guest(SYM_LINKS, false, &json!({"strict": true}))
            .is_err()
    );
    assert!(
        fx.call_hosted("knowledge_links", &json!({"strict": true}))
            .is_err()
    );

    // `knowledge_check`: exact text + stateless-entry note parity!
    let check = fx.assert_parity(SYM_CHECK, "knowledge_check", false, &json!({}));
    assert!(check.text.contains("BROKEN_LINK"), "{}", check.text);
    assert!(check.text.contains("LEGACY_LINK"), "{}", check.text);
    assert!(
        check
            .notes
            .iter()
            .any(|n| n.contains("have no current state")),
        "expected stateless-entry note: {:?}",
        check.notes
    );
}

#[test]
fn knowledge_guest_partial_cover_strict_mint_refuses_and_reads_stay_tolerant() {
    let fx = KnowledgeFixture::new();

    let signer_author = Id::new([0x21; 16]).unwrap();
    let (rev_frag, rev_id) = knowledge_model::revision_record(RevisionDraft {
        title: "Partial Cover Page".into(),
        content: "Body.\n".into(),
        tags: BTreeSet::new(),
        predecessors: BTreeSet::new(),
        author: signer_author,
        authored_at: tai_point(1_700_000_100),
    })
    .unwrap();
    fx.commit_wiki(rev_frag);

    // Raw-commit an un-maintained foundation to create an unread partial cover on WIKI.
    let mut extra = Fragment::empty();
    let extra_name = extra.put("unmaintained-wiki".to_owned());
    extra += entity! { metadata::name: extra_name };
    let unread_hash = fx.raw_commit_wiki(extra);

    // Reads stay tolerant and surface the unread-foundation note.
    for (sym, args) in [
        (SYM_SHOW, json!({"id": format!("{rev_id:x}")[..8]})),
        (SYM_LIST, json!({})),
        (SYM_HISTORY, json!({"id": format!("{rev_id:x}")[..8]})),
        (SYM_TAG_LIST, json!({})),
        (SYM_LINKS, json!({})),
        (SYM_CHECK, json!({})),
    ] {
        let out = fx.call_guest(sym, false, &args).unwrap();
        assert!(
            out.notes.iter().any(|n| n.contains(&unread_hash)),
            "{sym} should surface unread foundation {unread_hash}: {:?}",
            out.notes
        );
    }

    // Every write must refuse the partial cover before staging any blobs.
    let before_foundations = fx.wiki_foundation_count();
    let before_bytes = fx.pile_len();
    for (symbol, args) in mutation_calls(&format!("{rev_id:x}")) {
        let err = fx.call_guest(symbol, true, &args).unwrap_err();
        assert!(format!("{err:#}").contains(&unread_hash), "{symbol}: {err:#}");
    }

    let err = fx
        .call_guest(SYM_TAG_MINT, true, &json!({"name": "blocked-tag"}))
        .expect_err("knowledge_tag_mint must refuse on partial cover");
    assert!(
        format!("{err:#}").contains(&unread_hash)
            || format!("{err:#}").contains("incomplete")
            || format!("{err:#}").contains("unread"),
        "unexpected partial-cover refusal: {err:#}"
    );
    assert_eq!(fx.wiki_foundation_count(), before_foundations);
    assert_eq!(fx.pile_len(), before_bytes);
}

#[test]
fn knowledge_guest_refuses_invalid_args_read_only_pin_and_explains_bad_selectors() {
    let fx = KnowledgeFixture::new();

    let signer_author = Id::new([0x22; 16]).unwrap();
    let (tag_frag, tag_id, _) = knowledge_model::tag_record("kept").unwrap();
    fx.commit_wiki(tag_frag);
    let legacy_anchor = Id::new([0x77; 16]).unwrap();
    let legacy_rev = Id::new([0x78; 16]).unwrap();
    let mut frag = Fragment::empty();
    let t = frag.put("Anchored".to_owned());
    let c = frag.put("Content.\n".to_owned());
    frag += entity! { ExclusiveId::force_ref(&legacy_rev) @
        metadata::tag: &KIND_VERSION_ID,
        wiki_attrs::title: t,
        wiki_attrs::content: c,
        wiki_attrs::fragment: &legacy_anchor,
    };
    fx.commit_wiki(frag);
    let (single_frag, single_rev) = knowledge_model::revision_record(RevisionDraft {
        title: "Single".into(),
        content: "One rev.\n".into(),
        tags: BTreeSet::from([tag_id]),
        predecessors: BTreeSet::new(),
        author: signer_author,
        authored_at: tai_point(1_700_000_200),
    })
    .unwrap();
    fx.commit_wiki(single_frag);

    // `knowledge_links` selector explanations: legacy anchor & tag ID.
    let err_anchor = fx
        .call_guest(
            SYM_LINKS,
            false,
            &json!({"id": format!("{legacy_anchor:x}")}),
        )
        .unwrap_err();
    assert!(
        format!("{err_anchor:#}").contains("LEGACY FRAGMENT ANCHOR"),
        "{err_anchor:#}"
    );
    let err_tag = fx
        .call_guest(SYM_LINKS, false, &json!({"id": format!("{tag_id:x}")}))
        .unwrap_err();
    assert!(
        format!("{err_tag:#}").contains("names a tag"),
        "{err_tag:#}"
    );

    let before = fx.wiki_foundation_count();
    let bad_calls: &[(&str, Value)] = &[
        (SYM_SHOW, json!({"id": "not-hex"})),
        (
            SYM_SHOW,
            json!({"id": format!("{single_rev:x}"), "bogus": 1}),
        ),
        (SYM_LIST, json!({"tags": ["nonexistent-tag"]})),
        (SYM_LIST, json!({"bogus": 1})),
        (SYM_HISTORY, json!({"id": "deadbeef"})),
        (
            SYM_HISTORY,
            json!({"id": format!("{single_rev:x}"), "bogus": 1}),
        ),
        (SYM_DIFF, json!({"id": format!("{single_rev:x}")})), // only 1 revision
        (
            SYM_DIFF,
            json!({"id": format!("{single_rev:x}"), "from": 0}),
        ),
        (SYM_DIFF, json!({"id": format!("{single_rev:x}"), "to": 0})),
        (
            SYM_DIFF,
            json!({"id": format!("{single_rev:x}"), "bogus": 1}),
        ),
        (SYM_TAG_LIST, json!({"bogus": 1})),
        (SYM_TAG_MINT, json!({"name": "   "})),
        (SYM_TAG_MINT, json!({"name": "ok", "bogus": 1})),
        (SYM_LINKS, json!({"top": -1})),
        (SYM_LINKS, json!({"bogus": 1})),
        (SYM_CHECK, json!({"bogus": 1})),
    ];
    for (sym, args) in bad_calls {
        assert!(
            fx.call_guest(sym, true, args).is_err(),
            "expected refusal for {sym}({args})"
        );
    }
    assert_eq!(fx.wiki_foundation_count(), before);

    // Read-only pin refuses minting a NEW tag with 0 commits, while existing tag & reads succeed.
    assert!(
        fx.call_guest(SYM_TAG_MINT, false, &json!({"name": "ro-blocked"}))
            .is_err()
    );
    assert_eq!(fx.wiki_foundation_count(), before);
    let existing = fx
        .call_guest(SYM_TAG_MINT, false, &json!({"name": "kept"}))
        .unwrap();
    assert_eq!(existing.text, format!("{tag_id:x}  kept\n"));
    assert!(fx.call_guest(SYM_LIST, false, &json!({})).is_ok());
}

#[test]
fn knowledge_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = KnowledgeFixture::new();

    let rust_tc = RustToolchain::discover().unwrap();
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("knowledge-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let knowledge_src_dir = guests_dir.join("knowledge/src");
    let schemas_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let lib_src = std::fs::read_to_string(knowledge_src_dir.join("lib.rs"))
        .unwrap()
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/relations.rs"]"#,
            r#"#[path = "relations_schema.rs"]"#,
        );
    let relations_src = std::fs::read_to_string(schemas_dir.join("relations.rs")).unwrap();

    let (h_lib, h_rel) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_rel: Inline<Handle<UTF8String>> = store
                .put(relations_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_rel))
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
                path: "relations_schema.rs",
                blob_handle: h_rel,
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
        &[("lib.rs", lib_src), ("relations_schema.rs", relations_src)],
        scratch.path(),
    )
    .expect("compile knowledge guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    let signer_author = Id::new([0x23; 16]).unwrap();
    let (r1_frag, r1) = knowledge_model::revision_record(RevisionDraft {
        title: "Kit Entry".into(),
        content: "v1 body\n".into(),
        tags: BTreeSet::new(),
        predecessors: BTreeSet::new(),
        author: signer_author,
        authored_at: tai_point(1_700_000_300),
    })
    .unwrap();
    let (r2_frag, _) = knowledge_model::revision_record(RevisionDraft {
        title: "Kit Entry v2".into(),
        content: "v2 body\n".into(),
        tags: BTreeSet::new(),
        predecessors: BTreeSet::from([r1]),
        author: signer_author,
        authored_at: tai_point(1_700_000_310),
    })
    .unwrap();
    fx.commit_wiki(r1_frag);
    fx.commit_wiki(r2_frag);

    let r1_prefix = format!("{r1:x}")[..8].to_owned();
    for (symbol, args) in mutation_calls(&r1_prefix) {
        let output = fx.call_guest(symbol, true, &args).unwrap();
        assert!(output.text.starts_with("revision "), "{symbol}: {output:?}");
        fx.maintain_wiki_latest();
    }
    fx.assert_parity(SYM_SHOW, "knowledge_show", false, &json!({"id": r1_prefix}));
    fx.assert_parity(SYM_LIST, "knowledge_list", false, &json!({}));
    fx.assert_parity(
        SYM_HISTORY,
        "knowledge_history",
        false,
        &json!({"id": r1_prefix}),
    );
    fx.assert_parity(SYM_DIFF, "knowledge_diff", false, &json!({"id": r1_prefix}));
    fx.assert_parity(SYM_LINKS, "knowledge_links", false, &json!({}));
    fx.assert_parity(SYM_CHECK, "knowledge_check", false, &json!({}));
    let minted = fx
        .call_guest(SYM_TAG_MINT, true, &json!({"name": "kit-tag"}))
        .unwrap();
    fx.maintain_wiki_latest();
    assert_eq!(
        minted,
        fx.call_hosted("knowledge_tag_mint", &json!({"name": "kit-tag"}))
            .unwrap()
    );
    fx.assert_parity(SYM_TAG_LIST, "knowledge_tag_list", false, &json!({}));
    fx.assert_parity(
        SYM_FIX_TRUNCATED,
        "knowledge_fix_truncated",
        false,
        &json!({"input": format!("wiki:{r1_prefix}\nknowledge:{r1_prefix}")}),
    );
}

#[test]
fn knowledge_fix_truncated_guest_matches_hosted_across_all_edge_cases() {
    let fx = KnowledgeFixture::new();

    // Seed two Knowledge revisions.
    let signer_author = Id::new([0x41; 16]).unwrap();
    let (r1_frag, r1) = knowledge_model::revision_record(RevisionDraft {
        title: "Alpha".into(),
        content: "Body alpha
".into(),
        tags: BTreeSet::new(),
        predecessors: BTreeSet::new(),
        author: signer_author,
        authored_at: tai_point(1_700_000_500),
    })
    .unwrap();
    let (r2_frag, r2) = knowledge_model::revision_record(RevisionDraft {
        title: "Beta".into(),
        content: "Body beta
".into(),
        tags: BTreeSet::new(),
        predecessors: BTreeSet::new(),
        author: signer_author,
        authored_at: tai_point(1_700_000_510),
    })
    .unwrap();
    fx.commit_wiki(r1_frag);
    fx.commit_wiki(r2_frag);

    let hex32 = |raw: [u8; 32]| -> String {
        raw.iter().map(|b| format!("{b:02x}")).collect()
    };

    // Seed Files cases covering Pisib's `08fa12ba` / `c515b182` distinctions:
    // (A) Two distinct file entities naming the SAME content digest, neither entity ID
    //     matching the digest's prefix -> short digest prefix resolves to ONE reference.
    let mut f_frag = Fragment::empty();
    let shared_handle: Inline<Handle<RawBytes>> =
        f_frag.put::<RawBytes, _>(b"shared payload for fix_truncated".to_vec());
    let shared_hex = hex32(shared_handle.raw);
    let shared_prefix = &shared_hex[..8];
    let other_nibble = if shared_hex.starts_with("a") { "b" } else { "a" };
    let ent_a = Id::from_hex(&format!("{other_nibble}0000000000000000000000000000001")).unwrap();
    let ent_b = Id::from_hex(&format!("{other_nibble}0000000000000000000000000000002")).unwrap();
    f_frag += entity! { ExclusiveId::force_ref(&ent_a) @
        metadata::tag: KIND_FILE,
        file_attrs::content: shared_handle,
    };
    f_frag += entity! { ExclusiveId::force_ref(&ent_b) @
        metadata::tag: KIND_FILE,
        file_attrs::content: shared_handle,
    };

    // (B) ONE file entity whose entity ID AND its own content digest share the same
    //     8-hex prefix -> ambiguous (two distinct FileReference tokens: Entity + Content).
    let collide_handle: Inline<Handle<RawBytes>> =
        f_frag.put::<RawBytes, _>(b"self-colliding file payload".to_vec());
    let collide_hex = hex32(collide_handle.raw);
    let collide_prefix = &collide_hex[..8];
    let collide_ent = Id::from_hex(&format!("{collide_prefix}000000000000000000000099")).unwrap();
    f_frag += entity! { ExclusiveId::force_ref(&collide_ent) @
        metadata::tag: KIND_FILE,
        file_attrs::content: collide_handle,
    };

    // (C) Directory and import entities are also resolvable by short prefix.
    let dir_ent = Id::from_hex("d1d1d1d1000000000000000000000001").unwrap();
    let imp_ent = Id::from_hex("e2e2e2e2000000000000000000000002").unwrap();
    f_frag += entity! { ExclusiveId::force_ref(&dir_ent) @
        metadata::tag: KIND_DIRECTORY,
    };
    f_frag += entity! { ExclusiveId::force_ref(&imp_ent) @
        metadata::tag: KIND_IMPORT,
    };
    fx.commit_files(f_frag);

    let r1_hex = format!("{r1:x}");
    let r1_upper = r1_hex.to_ascii_uppercase();
    let r1_short = &r1_hex[..8];
    let r2_short = &format!("{r2:x}")[..8];
    let digest_first_half = &shared_hex[..32];
    let unknown_32 = "deadbeefdeadbeefdeadbeefdeadbeef";
    let unknown_64 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    let input = [
        "",
        "   ",
        &format!("wiki:{r1_short}"),
        &format!("knowledge:{r1_short}"),
        &format!("wiki:rev:{r2_short}"),
        &format!("knowledge:rev:{r2_short}"),
        &format!("wiki:{r1_short}"),
        &format!("knowledge:{r1_hex}"),
        &format!("wiki:{r1_upper}"),
        &format!("wiki:abc:{r1_short}"),
        &format!("knowledge:{unknown_32}"),
        &format!("files:{shared_prefix}"),
        &format!("files:{collide_prefix}"),
        &format!("files:{digest_first_half}"),
        &format!("files:{unknown_32}"),
        &format!("files:{unknown_64}"),
        &format!("files:{}", shared_hex.to_ascii_uppercase()),
        "files:d1d1d1d1",
        "files:e2e2e2e2",
        "files:blob:d1d1d1d1",
        "memory:abcd1234",
        "no_colon_here",
    ]
    .join("\n");

    let rendered = fx.assert_parity(
        SYM_FIX_TRUNCATED,
        "knowledge_fix_truncated",
        false,
        &json!({"input": input}),
    );
    assert!(rendered.text.contains(&format!("wiki:{r1_short}\twiki:{r1_hex}")));
    assert!(rendered.text.contains(&format!("knowledge:{r1_short}\tknowledge:{r1_hex}")));
    assert!(rendered.text.contains(&format!("wiki:rev:{r2_short}\twiki:rev:{r2:x}")));
    assert!(rendered.text.contains(&format!("files:{shared_prefix}\tfiles:{shared_hex}")));
    assert!(rendered.text.contains(&format!(
        "FAILED: files:{collide_prefix} — file reference selector '{collide_prefix}' is ambiguous"
    )));
    assert!(rendered.text.contains(&format!(
        "FAILED: knowledge:{unknown_32} — no Knowledge id matches '{unknown_32}'"
    )));
    assert!(!rendered.text.contains(&format!("files:{digest_first_half}\t")));
    assert!(!rendered.text.contains(&format!("FAILED: files:{digest_first_half}")));
    assert!(rendered
        .text
        .contains("FAILED: files:blob:d1d1d1d1 — files references do not have typed targets"));
    assert!(rendered
        .text
        .contains("FAILED: memory:abcd1234 — unknown reference scheme 'memory'"));
    assert!(rendered
        .text
        .contains("FAILED: no_colon_here — no scheme:selector format"));

    let empty = fx.assert_parity(
        SYM_FIX_TRUNCATED,
        "knowledge_fix_truncated",
        false,
        &json!({"input": "   \n\n  "}),
    );
    assert_eq!(empty.text, "");

    assert!(fx
        .call_guest(SYM_FIX_TRUNCATED, false, &json!({"input": "", "bogus": 1}))
        .is_err());
    assert!(fx.call_guest(SYM_FIX_TRUNCATED, false, &json!({})).is_err());

    // Missing Files role refused.
    let no_files_host = ScopedWorkspaceHost {
        workspace_id: fx.guest_host.workspace_id,
        allowed_roles: BTreeSet::from([WIKI]),
        allowed_write_roles: BTreeSet::new(),
        scoped_storage: fx
            .storage
            .clone()
            .with_collections(BTreeMap::from([(WIKI, fx.wiki_source.into())])),
    };
    let mut no_files_out = String::new();
    let mut emit = |part| {
        if let Part::Text { text } = part {
            no_files_out.push_str(&text);
        }
        Ok(())
    };
    assert!(host_abi::invoke_host_bytes(
        &fx.guest,
        SYM_FIX_TRUNCATED,
        &no_files_host,
        json!({"input": "files:d1d1d1d1"}).as_object().unwrap(),
        &mut Out::new(&mut emit),
    )
    .is_err());

    // Hosted `fix_truncated` uses strict `self.storage()` on both Knowledge and Files
    // so an unread foundation cannot turn an ambiguous prefix into a false unique match.
    let raw_ent = Id::from_hex("f3f3f3f3000000000000000000000003").unwrap();
    let raw_frag = entity! { ExclusiveId::force_ref(&raw_ent) @
        metadata::tag: KIND_DIRECTORY,
    };
    fx.raw_commit_files(raw_frag);
    assert!(fx
        .call_hosted("knowledge_fix_truncated", &json!({"input": "files:d1d1d1d1"}))
        .is_err());
    assert!(fx
        .call_guest(SYM_FIX_TRUNCATED, false, &json!({"input": "files:d1d1d1d1"}))
        .is_err());

    // Likewise, partial cover on Knowledge alone must also fail closed on both hosted and guest.
    let fx_k = KnowledgeFixture::new();
    let (raw_k_frag, _) = knowledge_model::revision_record(RevisionDraft {
        title: "Unmaintained".into(),
        content: "raw
".into(),
        tags: BTreeSet::new(),
        predecessors: BTreeSet::new(),
        author: signer_author,
        authored_at: tai_point(1_700_000_520),
    })
    .unwrap();
    fx_k.raw_commit_wiki(raw_k_frag);
    assert!(fx_k
        .call_hosted("knowledge_fix_truncated", &json!({"input": "wiki:deadbeef"}))
        .is_err());
    assert!(fx_k
        .call_guest(SYM_FIX_TRUNCATED, false, &json!({"input": "wiki:deadbeef"}))
        .is_err());
}

fn mutation_calls(id: &str) -> [(&'static str, Value); 5] {
    [
        ("erlkonig_knowledge_archive", json!({"id": id})),
        ("erlkonig_knowledge_restore", json!({"id": id})),
        ("erlkonig_knowledge_tag_add", json!({"id": id, "name": "  TeST  "})),
        ("erlkonig_knowledge_tag_remove", json!({"id": id, "name": "TEST"})),
        ("erlkonig_knowledge_revert", json!({"id": id, "to": 1})),
    ]
}

fn seed_fork(fx: &KnowledgeFixture, divergent: bool) -> (Id, BTreeSet<Id>) {
    let (tag, kept, _) = knowledge_model::tag_record("kept").unwrap();
    let mut fragment = tag;
    let mut parents = BTreeSet::new();
    let mut root = None;
    for i in 0..3 {
        let (record, id) = knowledge_model::revision_record(RevisionDraft {
            title: if i == 0 { "Original" } else { "Current" }.into(),
            content: match i {
                0 => "First body.\n",
                2 if divergent => "Other body.\n",
                _ => "Second body.\n",
            }
            .into(),
            tags: BTreeSet::from([kept]),
            predecessors: root.into_iter().collect(),
            author: Id::new([10 + i; 16]).unwrap(),
            authored_at: tai_point(1_700_000_000 + i64::from(i)),
        })
        .unwrap();
        fragment += record;
        if i == 0 {
            root = Some(id);
        } else {
            parents.insert(id);
        }
    }
    fx.commit_wiki(fragment);
    (root.unwrap(), parents)
}

#[test]
fn knowledge_successors_match_hosted_and_join_both_heads() {
    use triblespace::core::{signing::SCHEME_ML_DSA_44, signing_key_file};

    // Independent piles, same signer. The timestamp may differ, the revision ID may not.
    let keys = tempfile::tempdir().unwrap();
    let legacy = keys.path().join("legacy.key");
    let keyed = keys.path().join("typed.key");
    signing_key_file::init(&legacy).unwrap();
    signing_key_file::init_typed(&keyed, SCHEME_ML_DSA_44).unwrap();
    for key in [legacy, keyed] {
        let guest = KnowledgeFixture::with_key(Some(key.clone()));
        let hosted = KnowledgeFixture::with_key(Some(key));
        check_successors(&guest, &hosted);
    }
}

fn check_successors(guest: &KnowledgeFixture, hosted: &KnowledgeFixture) {
    let (root, mut parents) = seed_fork(guest, false);
    assert_eq!(seed_fork(hosted, false), (root, parents.clone()));
    let kept = knowledge_model::tag_record("kept").unwrap().1;
    let test = knowledge_model::tag_record("test").unwrap().1;
    let calls = mutation_calls(&format!("{root:x}")[..12]);
    for (symbol, args) in calls {
        let tool = symbol.strip_prefix("erlkonig_").unwrap();
        let before = guest.wiki_foundation_count();
        let start = faculties::clock::point_now().unwrap();
        let reply = guest.call_guest(symbol, true, &args).unwrap();
        assert_eq!(reply, hosted.call_hosted(tool, &args).unwrap());
        let end = faculties::clock::point_now().unwrap();
        assert_eq!(guest.wiki_foundation_count(), before + 1);
        let id = Id::from_hex(reply.text.trim().strip_prefix("revision ").unwrap()).unwrap();
        let mut tags = BTreeSet::from([kept]);
        if tool == "knowledge_archive" {
            tags.insert(TAG_ARCHIVED_ID);
        } else if tool == "knowledge_tag_add" {
            tags.insert(test);
        }
        let (title, content) = if tool == "knowledge_revert" {
            ("Original", "First body.\n")
        } else {
            ("Current", "Second body.\n")
        };
        for fx in [guest, hosted] {
            fx.storage
                .with_authored(|writer, _| {
                    let snap = writer.store().snapshot()?;
                    let author = match writer.author() {
                        Author::Legacy(key) => knowledge_model::author_record(&key).1,
                        Author::Keyed(key) => entity! { wiki_attrs::author_key: key }.root().unwrap(),
                    };
                    let facts = faculties::storage::stored_facts_complete(&snap, fx.wiki_source)?;
                    let rows = knowledge_model::revision_records(&facts, id);
                    assert_eq!(rows.len(), 1);
                    let row = &rows[0];
                    assert_eq!(row.supersedes, parents);
                    assert_eq!(row.tags, tags);
                    assert_eq!(row.author, Some(author));
                    assert_eq!(row.authorships.len(), 1);
                    let authored_at = row.authored_at().unwrap();
                    assert!((start.raw..=end.raw).contains(&authored_at.raw));
                    let (expected, expected_id) = knowledge_model::revision_record(RevisionDraft {
                        title: title.into(),
                        content: content.into(),
                        tags: tags.clone(),
                        predecessors: parents.clone(),
                        author,
                        authored_at,
                    })?;
                    assert_eq!(expected_id, id);
                    assert_eq!(rows, knowledge_model::revision_records(expected.facts(), id));
                    Ok(())
                })
                .unwrap();
        }
        parents = BTreeSet::from([id]);
        if tool != "knowledge_revert" {
            let before = guest.wiki_foundation_count();
            let repeated = guest.call_guest(symbol, true, &args).unwrap();
            assert_eq!(repeated, hosted.call_hosted(tool, &args).unwrap());
            assert!(repeated.text.starts_with("already "));
            assert_eq!(guest.wiki_foundation_count(), before);
        }
    }
    assert_eq!(
        guest.call_guest(SYM_TAG_LIST, false, &json!({})).unwrap(),
        hosted.call_hosted("knowledge_tag_list", &json!({})).unwrap(),
    );
}

#[test]
fn knowledge_mutations_refuse_invalid_inputs_and_resolve_divergent_fork_by_revert() {
    let fx = KnowledgeFixture::new();
    let (root, parents) = seed_fork(&fx, true);
    let id = format!("{root:x}");
    let before = fx.wiki_foundation_count();
    for (symbol, mut args) in mutation_calls(&id) {
        let tool = symbol.strip_prefix("erlkonig_").unwrap();
        args["extra"] = json!(true);
        assert!(fx.call_guest(symbol, true, &args).is_err());
        assert!(fx.call_hosted(tool, &args).is_err());
        args.as_object_mut().unwrap().remove("extra");
        args.as_object_mut().unwrap().remove("id");
        assert!(fx.call_guest(symbol, true, &args).is_err());
        assert!(fx.call_hosted(tool, &args).is_err());
    }
    for (symbol, args, reason) in [
        ("erlkonig_knowledge_archive", json!({"id": id}), "disagrees on content"),
        ("erlkonig_knowledge_tag_remove", json!({"id": id, "name": "gone"}), "unknown tag"),
        ("erlkonig_knowledge_restore", json!({"id": "invalid"}), "invalid Knowledge selector"),
        ("erlkonig_knowledge_tag_add", json!({"id": id, "name": "  "}), "tag name cannot be empty"),
        ("erlkonig_knowledge_revert", json!({"id": id, "to": 0}), "one-based"),
        ("erlkonig_knowledge_revert", json!({"id": id, "to": 4}), "out of range"),
    ] {
        let guest = fx.call_guest(symbol, true, &args).unwrap_err();
        let hosted = fx
            .call_hosted(symbol.strip_prefix("erlkonig_").unwrap(), &args)
            .unwrap_err();
        assert!(format!("{guest:#}").contains(&hosted.to_string()), "{guest:#} vs {hosted:#}");
        for err in [guest, hosted] {
            assert!(format!("{err:#}").contains(reason), "{symbol}: {err:#}");
        }
    }
    fx.assert_parity(
        "erlkonig_knowledge_tag_add",
        "knowledge_tag_add",
        true,
        &json!({"id": id, "name": "KEPT"}),
    );
    assert_eq!(fx.wiki_foundation_count(), before);
    let reply = fx
        .call_guest("erlkonig_knowledge_revert", true, &json!({"id": id, "to": 3}))
        .unwrap();
    fx.maintain_wiki_latest();
    let new = Id::from_hex(reply.text.trim().strip_prefix("revision ").unwrap()).unwrap();
    fx.storage
        .with_store(|store, _, _| {
            let snap = store.snapshot()?;
            let facts = faculties::storage::stored_facts_complete(&snap, fx.wiki_source)?;
            let rows = knowledge_model::revision_records(&facts, new);
            assert_eq!(rows[0].supersedes, parents);
            assert_eq!(knowledge_model::read_text(&snap, rows[0].content)?, "Other body.\n");
            Ok(())
        })
        .unwrap();
}

#[test]
fn knowledge_mutations_require_wiki_and_write_access() {
    let fx = KnowledgeFixture::new();
    let (root, _) = seed_fork(&fx, false);
    let version = json!({"id": format!("{root:x}"), "name": "Version"});
    let err = fx.call_guest("erlkonig_knowledge_tag_add", true, &version).unwrap_err();
    assert!(format!("{err:#}").contains("reserved record kind"), "{err:#}");
    let archive = json!({"id": format!("{root:x}")});
    for (symbol, mut args) in mutation_calls(&format!("{root:x}")) {
        if symbol.ends_with("_restore") {
            fx.call_guest("erlkonig_knowledge_archive", true, &archive).unwrap();
            fx.maintain_wiki_latest();
        }
        let before = fx.wiki_foundation_count();
        if symbol.ends_with("_remove") {
            args["name"] = json!("kept");
        }
        let missing = fx
            .call_guest_with_roles(symbol, BTreeSet::new(), true, &args)
            .unwrap_err();
        assert!(format!("{missing:#}").contains("not admitted"), "{symbol}: {missing:#}");
        let err = fx.call_guest(symbol, false, &args).unwrap_err();
        assert!(format!("{err:#}").contains("write"), "{symbol}: {err:#}");
        assert_eq!(fx.wiki_foundation_count(), before);
    }
}

#[test]
fn knowledge_tag_mutations_deduplicate_opaque_tags_isolate_specs_and_fold_unicode() {
    let guest = KnowledgeFixture::new();
    let hosted = KnowledgeFixture::new();

    let legacy_arch_a = Id::new([0x01; 16]).unwrap();
    let legacy_arch_b = Id::new([0xfe; 16]).unwrap();
    let stray_archived = Id::new([0x03; 16]).unwrap();
    let (canonical_arch_frag, canonical_arch, _) =
        knowledge_model::tag_record("architecture").unwrap();
    let expected_arch = BTreeSet::from([legacy_arch_a, legacy_arch_b, canonical_arch])
        .into_iter()
        .next()
        .unwrap();

    let seed_fixture = |fx: &KnowledgeFixture| {
        let mut frag = canonical_arch_frag.clone();
        let name_a: faculties::schemas::wiki::TextHandle = frag.put("architecture".to_owned());
        let name_b: faculties::schemas::wiki::TextHandle = frag.put("Architecture".to_owned());
        let stray_name: faculties::schemas::wiki::TextHandle = frag.put("archived".to_owned());
        let aliased_design: faculties::schemas::wiki::TextHandle = frag.put("design".to_owned());
        frag += entity! { ExclusiveId::force_ref(&legacy_arch_a) @ metadata::name: name_a };
        frag += entity! { ExclusiveId::force_ref(&legacy_arch_b) @ metadata::name: name_b };
        frag += entity! { ExclusiveId::force_ref(&stray_archived) @ metadata::name: stray_name };
        frag += entity! { ExclusiveId::force_ref(&TAG_ARCHIVED_ID) @ metadata::name: aliased_design };

        let author = Id::new([0x30; 16]).unwrap();
        let (legacy_frag, legacy_rev) = knowledge_model::revision_record(RevisionDraft {
            title: "Legacy".into(),
            content: "Body.\n".into(),
            tags: BTreeSet::from([legacy_arch_b]),
            predecessors: BTreeSet::new(),
            author,
            authored_at: tai_point(1_700_000_001),
        })
        .unwrap();
        let (untagged_frag, untagged_rev) = knowledge_model::revision_record(RevisionDraft {
            title: "Untagged".into(),
            content: "Body.\n".into(),
            tags: BTreeSet::new(),
            predecessors: BTreeSet::new(),
            author,
            authored_at: tai_point(1_700_000_002),
        })
        .unwrap();
        let (bloated_frag, bloated_rev) = knowledge_model::revision_record(RevisionDraft {
            title: "Bloated".into(),
            content: "Body.\n".into(),
            tags: BTreeSet::from([legacy_arch_a, legacy_arch_b, canonical_arch, stray_archived]),
            predecessors: BTreeSet::new(),
            author,
            authored_at: tai_point(1_700_000_003),
        })
        .unwrap();
        let (aliased_frag, aliased_rev) = knowledge_model::revision_record(RevisionDraft {
            title: "AliasedArchive".into(),
            content: "Body.\n".into(),
            tags: BTreeSet::from([TAG_ARCHIVED_ID]),
            predecessors: BTreeSet::new(),
            author,
            authored_at: tai_point(1_700_000_004),
        })
        .unwrap();
        frag += legacy_frag;
        frag += untagged_frag;
        frag += bloated_frag;
        frag += aliased_frag;
        fx.commit_wiki(frag);
        fx.maintain_wiki_latest();
        (legacy_rev, untagged_rev, bloated_rev, aliased_rev)
    };

    let (legacy_rev, untagged_rev, bloated_rev, aliased_rev) = seed_fixture(&guest);
    let _ = seed_fixture(&hosted);

    // 1. tag_mint picks one deterministic opaque existing ID.
    let mint_args = json!({"name": "Architecture"});
    let g_mint = guest.call_guest(SYM_TAG_MINT, true, &mint_args).unwrap();
    let h_mint = hosted.call_hosted("knowledge_tag_mint", &mint_args).unwrap();
    assert_eq!(g_mint, h_mint);
    assert_eq!(g_mint.text, format!("{expected_arch:x}  architecture\n"));

    // 2. Spec-ID aliasing control: TAG_ARCHIVED_ID is named "design".
    //    Removing "design" from aliased_rev must refuse (not unarchive!),
    //    and adding "design" to untagged_rev must mint an ordinary tag (not TAG_ARCHIVED_ID!).
    let aliased_rm_args = json!({"id": format!("{aliased_rev:x}"), "name": "design"});
    let g_rm_err = guest
        .call_guest("erlkonig_knowledge_tag_remove", true, &aliased_rm_args)
        .unwrap_err();
    let h_rm_err = hosted
        .call_hosted("knowledge_tag_remove", &aliased_rm_args)
        .unwrap_err();
    assert!(format!("{g_rm_err:#}").contains("unknown tag 'design'"));
    assert!(format!("{h_rm_err:#}").contains("unknown tag 'design'"));

    let design_add_args = json!({"id": format!("{untagged_rev:x}"), "name": "design"});
    let g_des = guest
        .call_guest("erlkonig_knowledge_tag_add", true, &design_add_args)
        .unwrap();
    let h_des = hosted
        .call_hosted("knowledge_tag_add", &design_add_args)
        .unwrap();
    guest.maintain_wiki_latest();
    hosted.maintain_wiki_latest();
    for (fx, reply) in [(&guest, g_des), (&hosted, h_des)] {
        let rev = Id::from_hex(reply.text.trim().strip_prefix("revision ").unwrap()).unwrap();
        fx.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot()?;
                let facts = faculties::storage::stored_facts_complete(&snap, fx.wiki_source)?;
                let rows = knowledge_model::revision_records(&facts, rev);
                assert_eq!(rows[0].tags.len(), 1);
                assert!(!rows[0].tags.contains(&TAG_ARCHIVED_ID));
                Ok(())
            })
            .unwrap();
    }

    // 3. tag_add on legacy-tagged revision is an idempotent no-op (no duplicate IDs added).
    let legacy_args = json!({"id": format!("{legacy_rev:x}"), "name": "architecture"});
    let g_noop = guest
        .call_guest("erlkonig_knowledge_tag_add", true, &legacy_args)
        .unwrap();
    let h_noop = hosted
        .call_hosted("knowledge_tag_add", &legacy_args)
        .unwrap();
    assert_eq!(g_noop, h_noop);
    assert_eq!(g_noop.text, "already tagged #architecture\n");

    // 4. Unicode case folding: add/mint/remove "Übung" against stored "übung".
    let u_add = json!({"id": format!("{legacy_rev:x}"), "name": "Übung"});
    let g_u = guest
        .call_guest("erlkonig_knowledge_tag_add", true, &u_add)
        .unwrap();
    let h_u = hosted.call_hosted("knowledge_tag_add", &u_add).unwrap();
    assert!(g_u.text.starts_with("revision "));
    assert!(h_u.text.starts_with("revision "));
    guest.maintain_wiki_latest();
    hosted.maintain_wiki_latest();
    let u_mint = json!({"name": "Übung"});
    let g_u_mint = guest.call_guest(SYM_TAG_MINT, true, &u_mint).unwrap();
    let h_u_mint = hosted.call_hosted("knowledge_tag_mint", &u_mint).unwrap();
    assert_eq!(g_u_mint, h_u_mint);
    assert!(g_u_mint.text.ends_with("  übung\n"), "got: {}", g_u_mint.text);
    let g_u_noop = guest
        .call_guest("erlkonig_knowledge_tag_add", true, &u_add)
        .unwrap();
    let h_u_noop = hosted.call_hosted("knowledge_tag_add", &u_add).unwrap();
    assert_eq!(g_u_noop, h_u_noop);
    assert_eq!(g_u_noop.text, "already tagged #übung\n");
    let g_u_rm = guest
        .call_guest("erlkonig_knowledge_tag_remove", true, &u_add)
        .unwrap();
    let h_u_rm = hosted
        .call_hosted("knowledge_tag_remove", &u_add)
        .unwrap();
    assert!(g_u_rm.text.starts_with("revision "));
    assert!(h_u_rm.text.starts_with("revision "));

    // 5. archive on bloated_rev (carrying only stray_archived) attaches TAG_ARCHIVED_ID,
    //    restore strips BOTH TAG_ARCHIVED_ID and stray_archived, and tag_remove strips all 3 arch IDs.
    let bloated_id = format!("{bloated_rev:x}");
    let arch_args = json!({"id": bloated_id});
    let g_arch = guest
        .call_guest("erlkonig_knowledge_archive", true, &arch_args)
        .unwrap();
    let h_arch = hosted
        .call_hosted("knowledge_archive", &arch_args)
        .unwrap();
    guest.maintain_wiki_latest();
    hosted.maintain_wiki_latest();
    for (fx, reply) in [(&guest, g_arch), (&hosted, h_arch)] {
        let rev = Id::from_hex(reply.text.trim().strip_prefix("revision ").unwrap()).unwrap();
        fx.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot()?;
                let facts = faculties::storage::stored_facts_complete(&snap, fx.wiki_source)?;
                let rows = knowledge_model::revision_records(&facts, rev);
                assert!(rows[0].tags.contains(&TAG_ARCHIVED_ID));
                Ok(())
            })
            .unwrap();
    }
    let g_rest = guest
        .call_guest("erlkonig_knowledge_restore", true, &arch_args)
        .unwrap();
    let h_rest = hosted
        .call_hosted("knowledge_restore", &arch_args)
        .unwrap();
    guest.maintain_wiki_latest();
    hosted.maintain_wiki_latest();
    let rm_args = json!({"id": bloated_id, "name": "architecture"});
    let g_rm = guest
        .call_guest("erlkonig_knowledge_tag_remove", true, &rm_args)
        .unwrap();
    let h_rm = hosted
        .call_hosted("knowledge_tag_remove", &rm_args)
        .unwrap();
    guest.maintain_wiki_latest();
    hosted.maintain_wiki_latest();
    for (fx, rest_reply, rm_reply) in [(&guest, g_rest, g_rm), (&hosted, h_rest, h_rm)] {
        assert!(rest_reply.text.starts_with("revision "));
        let rev = Id::from_hex(rm_reply.text.trim().strip_prefix("revision ").unwrap()).unwrap();
        fx.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot()?;
                let facts = faculties::storage::stored_facts_complete(&snap, fx.wiki_source)?;
                let rows = knowledge_model::revision_records(&facts, rev);
                assert!(rows[0].tags.is_empty());
                Ok(())
            })
            .unwrap();
    }
}
