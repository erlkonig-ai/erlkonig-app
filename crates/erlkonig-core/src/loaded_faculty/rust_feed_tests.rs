//! Pure-pile read-only Feed faculty tools (`feed_show`, `feed_coverage`) as a
//! native Rust guest (`guests/feed`), verified byte-for-byte against hosted
//! `faculties::feed::mcp::FeedMcp`, including:
//! - numbered (`feed::number`) and string (`feed::external_id`) item anchors,
//! - multi-hop parent chains (`^`), fetched & unfetched summaries, `replies in
//!   the pile` (`v`), >100-char first-line truncation, multiline `text:`,
//! - multi-version items (including `deleted`/`dead` tags), `hifitime::Epoch`
//!   TAI Gregorian formatting (whole-second and sub-second nanoseconds),
//!   sighting ordering by `observed_at`, latest `score`, and `raw: true/false`,
//! - coverage interval merging (overlapping + adjacent), cutoffs, nulls vs
//!   items, `updates.json` outside-range items, `gaps` cap, explicit `from`/`to`,
//! - tolerant partial-cover reads with `Part::Note` unread-foundation notices,
//!   argument validation refusals, and compilation via the default `RustDepKit`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::feed::{self, mcp as hosted_mcp, MappedItem, HACKER_NEWS};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::schemas::feed::{DEFAULT_SCOPE_ID as FEED, SOURCE_HACKER_NEWS};
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::repo::StorageFlush;
use triblespace::prelude::blobencodings::{SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
use triblespace::prelude::{genid, Fragment, Id, Inline, TryToInline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_SHOW: &str = "erlkonig_feed_show";
const SYM_COVERAGE: &str = "erlkonig_feed_coverage";

const SYM_SEARCH: &str = "erlkonig_feed_search";
const ALL_SYMBOLS: [&str; 3] = [SYM_SHOW, SYM_COVERAGE, SYM_SEARCH];

/// Build the `erlkonig-feed-guest` cdylib once per test binary.
pub(super) static FEED_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-feed-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-feed-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_feed_guest.dylib"
    } else {
        "liberlkonig_feed_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct FeedFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    feed_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::FeedMcp,
    workspace_id: Id,
    guest: Arc<LoadedFaculty>,
}

impl FeedFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let feed_source = storage
            .with_store(|store, signer, _| {
                let feed_source: Collection<SimpleArchive> = store
                    .collection("feed", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(feed_source)
            })
            .unwrap();

        let scoped = storage.with_collections(BTreeMap::from([(FEED, feed_source.into())]));
        let hosted = hosted_mcp::FeedMcp::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xAA; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &FEED_IMAGE),
            &FEED_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: scoped,
            feed_source,
            hosted,
            workspace_id: genid().id,
            guest,
        }
    }

    fn commit_feed(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.feed_source, fragment)?;
                writer.ensure_downstream(self.feed_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_feed(&self, fragment: Fragment) {
        self.storage
            .with_store(|store, signer, _| {
                store
                    .commit(self.feed_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(())
            })
            .unwrap();
    }

    fn call_guest_roles(
        &self,
        symbol: &str,
        read_roles: BTreeSet<Id>,
        args: &Value,
    ) -> Result<Rendered> {
        let mut routes = BTreeMap::new();
        if read_roles.contains(&FEED) {
            routes.insert(FEED, self.feed_source.into());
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
        self.call_guest_roles(symbol, BTreeSet::from([FEED]), args)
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
}

fn tai_point(tai_ns: i128) -> Inline<NsTAIInterval> {
    (tai_ns, tai_ns).try_to_inline().unwrap()
}

#[test]
fn feed_guest_show_and_coverage_match_hosted_byte_for_byte() {
    let fx = FeedFixture::new();

    // 1. Empty collection parity.
    assert_eq!(
        fx.call_guest(SYM_SHOW, &json!({"id": "42"})).unwrap(),
        fx.call_hosted("feed_show", &json!({"id": "42"})).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_COVERAGE, &json!({})).unwrap(),
        fx.call_hosted("feed_coverage", &json!({})).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_COVERAGE, &json!({"from": 1, "to": 10}))
            .unwrap(),
        fx.call_hosted("feed_coverage", &json!({"from": 1, "to": 10}))
            .unwrap()
    );

    // 2. Seed parent chain:
    //    - unfetched grandparent 5 (referenced as parent by story 10, never fetched itself)
    //    - story 10 (two versions: live with >100-char title + edited with `dead`, multiple sightings)
    //    - comment 11 (reply to 10, multiline text, leap-second timestamp + sub-second sighting)
    //    - reply 12 (reply to 11, `deleted` version)
    //    - outside-range updates.json item 28 (has version, outside coverage receipts)
    //    - non-numeric external_id item "ext-alpha-1"
    let mut frag = feed::law_fragment(HACKER_NEWS);
    let long_title = format!("A very long story title {}", "x".repeat(120));
    let (v10a_frag, v10a) = feed::version_fragment(
        HACKER_NEWS,
        &MappedItem {
            external_id: "10".into(),
            item_type: Some("story".into()),
            author: Some("alice".into()),
            created_unix: Some(1_796_221_800), // 2026-12-02 14:30:00 UTC (+37s TAI)
            title: Some(long_title),
            url: Some("https://example.org/story".into()),
            content: None,
            parent: Some("5".into()),
            parts: vec![],
            deleted: false,
            dead: false,
        },
    )
    .unwrap();
    frag += v10a_frag;
    // Two sightings: earlier score 12, newer score 87 with raw JSON.
    let t_early = tai_point(4_005_000_000_i128 * 1_000_000_000);
    let t_late = tai_point(4_005_000_120_i128 * 1_000_000_000 + 123_456_789);
    frag += feed::sighting_fragment(
        v10a,
        t_early,
        Some(12),
        Some(2),
        Some(br#"{"id":10,"score":12}"#.to_vec()),
    );
    frag += feed::sighting_fragment(
        v10a,
        t_late,
        Some(87),
        Some(4),
        Some(br#"{"id":10,"score":87,"raw":true}"#.to_vec()),
    );

    // Second version of 10 marked dead.
    let (v10b_frag, v10b) = feed::version_fragment(
        HACKER_NEWS,
        &MappedItem {
            external_id: "10".into(),
            item_type: Some("story".into()),
            author: Some("alice".into()),
            created_unix: Some(1_796_221_800),
            title: Some("Edited dead title".into()),
            url: None,
            content: None,
            parent: Some("5".into()),
            parts: vec![],
            deleted: false,
            dead: true,
        },
    )
    .unwrap();
    frag += v10b_frag;
    frag += feed::sighting_fragment(v10b, t_late, Some(87), None, None);

    // Comment 11 replying to 10 (multiline content, leap-second day 2016-12-31 23:59:59 UTC).
    let (v11_frag, v11) = feed::version_fragment(
        HACKER_NEWS,
        &MappedItem {
            external_id: "11".into(),
            item_type: Some("comment".into()),
            author: Some("bob".into()),
            created_unix: Some(1_483_228_799),
            title: None,
            url: None,
            content: Some("First comment line\nSecond comment line\nThird line".into()),
            parent: Some("10".into()),
            parts: vec![],
            deleted: false,
            dead: false,
        },
    )
    .unwrap();
    frag += v11_frag;
    frag += feed::sighting_fragment(v11, t_early, None, None, None);

    // Deleted reply 12 replying to 11.
    let (v12_frag, v12) = feed::version_fragment(
        HACKER_NEWS,
        &MappedItem {
            external_id: "12".into(),
            item_type: Some("comment".into()),
            author: None,
            created_unix: Some(1_796_222_000),
            title: None,
            url: None,
            content: None,
            parent: Some("11".into()),
            parts: vec![],
            deleted: true,
            dead: false,
        },
    )
    .unwrap();
    frag += v12_frag;
    frag += feed::sighting_fragment(v12, t_late, None, None, None);

    // Sub-second created_at on an item + updates.json outside-coverage item 28.
    let (v28_frag, v28) = feed::version_fragment(
        HACKER_NEWS,
        &MappedItem {
            external_id: "28".into(),
            item_type: Some("story".into()),
            author: Some("carol".into()),
            created_unix: None,
            title: Some("Seen via updates.json".into()),
            url: None,
            content: None,
            parent: None,
            parts: vec![],
            deleted: false,
            dead: false,
        },
    )
    .unwrap();
    frag += v28_frag;
    frag += triblespace::macros::entity! {
        triblespace::prelude::ExclusiveId::force_ref(&v28) @
        triblespace::core::metadata::created_at: t_late,
    };

    // Non-numeric external_id item.
    let (vext_frag, vext) = feed::version_fragment(
        HACKER_NEWS,
        &MappedItem {
            external_id: "ext-alpha-1".into(),
            item_type: Some("post".into()),
            author: Some("dana".into()),
            created_unix: Some(1_796_222_100),
            title: Some("String external id item".into()),
            url: None,
            content: Some("Body text".into()),
            parent: None,
            parts: vec![],
            deleted: false,
            dead: false,
        },
    )
    .unwrap();
    frag += vext_frag;
    frag += feed::sighting_fragment(vext, t_early, Some(5), None, None);

    // Coverage receipts: overlapping (0, 10], adjacent (10, 15], overlapping (12, 20], disjoint (30, 40].
    frag += feed::coverage_fragment(SOURCE_HACKER_NEWS, 0, 10, t_early).unwrap();
    frag += feed::coverage_fragment(SOURCE_HACKER_NEWS, 10, 15, t_early).unwrap();
    frag += feed::coverage_fragment(SOURCE_HACKER_NEWS, 12, 20, t_early).unwrap();
    frag += feed::coverage_fragment(SOURCE_HACKER_NEWS, 30, 40, t_late).unwrap();
    // Cutoffs: 45 then 50.
    frag += feed::cutoff_fragment(SOURCE_HACKER_NEWS, 45, t_early);
    frag += feed::cutoff_fragment(SOURCE_HACKER_NEWS, 50, t_late);

    fx.commit_feed(frag);

    let search = |args: Value| {
        let guest = fx.call_guest(SYM_SEARCH, &args).unwrap();
        assert_eq!(guest, fx.call_hosted("feed_search", &args).unwrap());
        guest.text
    };
    let absent = search(json!({"query":"title"}));
    assert!(absent.contains("the Feed search index") && absent.contains("no lexical cover"));
    feed::Feed::new(fx.storage.clone()).index().unwrap();
    let ranked = search(json!({"query":"title comment body"}));
    assert_eq!(ranked.lines().count(), 3);
    assert_eq!(
        search(json!({"query":"title comment body","top":1})).trim(),
        ranked.lines().next().unwrap().trim()
    );
    assert!(search(json!({"query":"absent"})).contains("no items match"));

    // 3. `feed_show` byte-for-byte parity across every item, raw true/false, parent chains & replies.
    for args in [
        json!({"id": "5"}),
        json!({"id": "10"}),
        json!({"id": "10", "raw": true}),
        json!({"id": "11"}),
        json!({"id": "12"}),
        json!({"id": "28"}),
        json!({"id": "ext-alpha-1"}),
        json!({"id": "999999"}),
    ] {
        assert_eq!(
            fx.call_guest(SYM_SHOW, &args).unwrap(),
            fx.call_hosted("feed_show", &args).unwrap(),
            "feed_show mismatch for {args}"
        );
    }

    // Confirm sub-second TAI formatting appeared on item 28.
    let show28 = fx.call_guest(SYM_SHOW, &json!({"id": "28"})).unwrap();
    assert!(show28.text.contains(".123456789 TAI"), "{}", show28.text);
    // Confirm raw JSON appeared only when raw=true.
    let show10_raw = fx.call_guest(SYM_SHOW, &json!({"id": "10", "raw": true})).unwrap();
    assert!(show10_raw.text.contains(r#"{"id":10,"score":87,"raw":true}"#));

    // 4. `feed_coverage` byte-for-byte parity across default cutoff, explicit bounds, gaps=0/1/10, and outside items.
    for args in [
        json!({}),
        json!({"from": 1, "to": 50}),
        json!({"from": 1, "to": 50, "gaps": 0}),
        json!({"from": 1, "to": 50, "gaps": 1}),
        json!({"from": 10, "to": 35}),
        json!({"from": 25, "to": 30}),
    ] {
        let g = fx.call_guest(SYM_COVERAGE, &args).unwrap();
        let h = fx.call_hosted("feed_coverage", &args).unwrap();
        assert_eq!(g, h, "feed_coverage mismatch for {args}");
    }
    let cov = fx.call_guest(SYM_COVERAGE, &json!({})).unwrap();
    assert!(cov.text.contains("outside every answered range"));
    assert!(cov.text.contains("unanswered 21..=30"));
    assert!(cov.text.contains("unanswered 41..=50"));
}

#[test]
fn feed_guest_partial_cover_and_invalid_arguments() {
    let fx = FeedFixture::new();

    // Seed one indexed item + one raw unindexed foundation.
    let (v1_frag, _) = feed::version_fragment(
        HACKER_NEWS,
        &MappedItem {
            external_id: "1".into(),
            item_type: Some("story".into()),
            author: Some("alice".into()),
            created_unix: Some(1_796_221_800),
            title: Some("Indexed story".into()),
            ..Default::default()
        },
    )
    .unwrap();
    fx.commit_feed(v1_frag);

    let (v2_frag, _) = feed::version_fragment(
        HACKER_NEWS,
        &MappedItem {
            external_id: "2".into(),
            item_type: Some("story".into()),
            author: Some("bob".into()),
            created_unix: Some(1_796_221_900),
            title: Some("Unindexed story".into()),
            ..Default::default()
        },
    )
    .unwrap();
    feed::Feed::new(fx.storage.clone()).index().unwrap();
    fx.raw_commit_feed(v2_frag);
    let args = json!({"query":"story"});
    let guest = fx.call_guest(SYM_SEARCH, &args).unwrap();
    assert_eq!(guest, fx.call_hosted("feed_search", &args).unwrap());
    assert_eq!(guest.text.matches("the Feed search index").count(), 2);
    assert!(guest.text.contains("Indexed story") && !guest.text.contains("Unindexed story"));
    assert!(
        fx.call_guest_roles(SYM_SEARCH, BTreeSet::new(), &args)
            .is_err()
    );

    // Partial-cover reads stay tolerant over visible items and emit unread-foundation note.
    let show1 = fx.call_guest(SYM_SHOW, &json!({"id": "1"})).unwrap();
    assert!(show1.text.contains("Indexed story"));
    assert!(show1.notes.iter().any(|n| n.contains("could not be loaded")));

    let cov = fx.call_guest(SYM_COVERAGE, &json!({"from": 1, "to": 5})).unwrap();
    assert!(cov.text.contains("hn ids 1..=5"));
    assert!(cov.notes.iter().any(|n| n.contains("could not be loaded")));

    // Missing FEED role refused cleanly.
    assert!(fx
        .call_guest_roles(SYM_SHOW, BTreeSet::new(), &json!({"id": "1"}))
        .is_err());
    assert!(fx
        .call_guest_roles(SYM_COVERAGE, BTreeSet::new(), &json!({}))
        .is_err());

    // Invalid argument refusals.
    assert!(fx.call_guest(SYM_SHOW, &json!({"id": "   "})).is_err());
    assert!(fx
        .call_guest(SYM_SHOW, &json!({"id": "1", "source": "reddit"}))
        .is_err());
    assert!(fx
        .call_guest(SYM_SHOW, &json!({"id": "1", "extra": true}))
        .is_err());
    assert!(fx
        .call_guest(SYM_COVERAGE, &json!({"from": 0}))
        .is_err());
    assert!(fx
        .call_guest(SYM_COVERAGE, &json!({"from": 10, "to": 5}))
        .is_err());
    assert!(fx
        .call_guest(SYM_COVERAGE, &json!({"gaps": -1}))
        .is_err());
    assert!(fx
        .call_guest(SYM_COVERAGE, &json!({"source": "unknown"}))
        .is_err());
    assert!(fx
        .call_guest(SYM_COVERAGE, &json!({"extra": 1}))
        .is_err());
}

#[test]
fn feed_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = FeedFixture::new();

    let rust_tc = RustToolchain::discover().unwrap();
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("feed-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let feed_src_dir = guests_dir.join("feed/src");
    let schemas_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let lib_src = std::fs::read_to_string(feed_src_dir.join("lib.rs"))
        .unwrap()
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/feed.rs"]"#,
            r#"#[path = "feed_schema.rs"]"#,
        );
    let feed_schema_src = std::fs::read_to_string(schemas_dir.join("feed.rs")).unwrap();

    let (h_lib, h_feed) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_feed: Inline<Handle<UTF8String>> = store
                .put(feed_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_feed))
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
                path: "feed_schema.rs",
                blob_handle: h_feed,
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
        &[("lib.rs", lib_src), ("feed_schema.rs", feed_schema_src)],
        scratch.path(),
    )
    .expect("compile feed guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    let t = tai_point(4_005_000_000_i128 * 1_000_000_000);
    let (mut frag, v) = feed::version_fragment(
        HACKER_NEWS,
        &MappedItem {
            external_id: "7".into(),
            item_type: Some("story".into()),
            author: Some("eve".into()),
            created_unix: Some(1_796_221_800),
            title: Some("Kit verified story".into()),
            ..Default::default()
        },
    )
    .unwrap();
    frag += feed::sighting_fragment(v, t, Some(42), None, None);
    frag += feed::coverage_fragment(SOURCE_HACKER_NEWS, 0, 10, t).unwrap();
    frag += feed::cutoff_fragment(SOURCE_HACKER_NEWS, 12, t);
    fx.commit_feed(frag);

    assert_eq!(
        fx.call_guest(SYM_SHOW, &json!({"id": "7"})).unwrap(),
        fx.call_hosted("feed_show", &json!({"id": "7"})).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_COVERAGE, &json!({})).unwrap(),
        fx.call_hosted("feed_coverage", &json!({})).unwrap()
    );
    feed::Feed::new(fx.storage.clone()).index().unwrap();
    let args = json!({"query":"verified"});
    assert_eq!(
        fx.call_guest(SYM_SEARCH, &args).unwrap(),
        fx.call_hosted("feed_search", &args).unwrap()
    );
}
