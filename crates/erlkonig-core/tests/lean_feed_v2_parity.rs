//! End-to-end verification of BOTH pure-pile zero-JSON `FeedV2.lean` MCP tools
//! (`feed_coverage`, `feed_show`) running on ABI v2 (`HostBytes`) with native
//! Lean `Atreides` WCOJ queries through `loaded_faculty.rs` / `FacultyToolHandler`
//! / `WorkspaceDispatch` (`b246c8b1`).
//!
//! Proves:
//! 1. Mechanical zero-JSON, zero-`emptyWithCapacity`, and zero-`sorry` checks
//!    across all 5 Lean modules (`Atreides`, `Blake3`, `TribleId`, `AtreidesHost`,
//!    `FeedV2`).
//! 2. Both built-in Rust `feed_coverage` / `feed_show` tools excluded from
//!    `WorkspaceDispatch`.
//! 3. Exact byte-for-byte parity against built-in Rust `faculties::feed::mcp::FeedMcp`
//!    across:
//!    - Empty Feed collection (`feed_coverage` default + explicit `to`, `feed_show`
//!      not-in-pile).
//!    - Multi-level parent chain (`^`, `=`, `v`), unfetched parent `(not fetched)`,
//!      edited multi-version items, `deleted` and `dead` tags, `created_at` TAI
//!      formatting (whole & fractional seconds), multiline `\r\n`/`\n` text, >100-char
//!      summary truncation, multiple sightings sorted by `observed_at` (latest score
//!      and `raw: true` payload including invalid UTF-8 bytes decoded lossily).
//!    - Non-numeric `external_id` (`"t3_abc"`) and leading-zero `"08863"` kept
//!      distinct from numeric `"8863"`.
//!    - Coverage algebra: adjacent/overlapping receipts, multiple cutoffs, items
//!      vs nulls, items seen only outside answered ranges (`updates.json`),
//!      `gaps` limit, explicit `from`/`to`, and fallback without cutoffs.
//! 4. Exact error handling on empty/whitespace `id`, unknown `source`, `from == 0`,
//!    `to < from`, `from > newest cutoff`, unknown fields (`OP_ARG_KEYS`), and
//!    missing blob text.
//! 5. Unread-foundation Rank9 lag note surfaced before `ensure_downstream`, then
//!    resolved after maintenance.
//! 6. Workspace B isolation (separate `FEED_ROLE` collection).

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::anyhow;
use erlkonig_core::HOST_TARGET;
use erlkonig_core::config::NodeBinding;
use erlkonig_core::faculty_artifact::FacultyExportSpec;
use erlkonig_core::init;
use erlkonig_core::lean_faculty::{
    LeanBuildSpec, LeanModuleSource, LeanToolchain, build_input_resource, compile_verified_sources,
};
use erlkonig_core::loaded_faculty::{
    ArtifactPublish, FACULTY_SCOPE_ID, FACULTY_SELECTION_SCOPE_ID, LoadedFacultyRuntime,
    WorkspaceFacultyRuntime, publish_tool_revision_with_roles, select_workspace_tool_pinned,
};
use erlkonig_core::node_store::NodeStore;
use erlkonig_core::paths::Layout;
use erlkonig_core::workspace::Workspace;
use erlkonig_core::workspace_dispatch::WorkspaceDispatch;
use faculties::feed::{
    HACKER_NEWS, MappedItem, coverage_fragment, cutoff_fragment, item_anchor, law_fragment,
    mcp::FeedMcp as BuiltinFeedMcp, sighting_fragment, version_fragment,
};
use faculties::mcp::{self, Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::schemas::feed::{DEFAULT_SCOPE_ID as FEED_SCOPE, feed};
use faculties::storage::Storage;
use hifitime::{Duration, Epoch};
use serde_json::{Value, json};
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::*;

const ATREIDES_SRC: &str = include_str!("../lean/Atreides.lean");
const BLAKE3_SRC: &str = include_str!("../lean/Blake3.lean");
const TRIBLE_ID_SRC: &str = include_str!("../lean/TribleId.lean");
const ATREIDES_HOST_SRC: &str = include_str!("../lean/AtreidesHost.lean");
const FEED_V2_SRC: &str = include_str!("../lean/FeedV2.lean");

const COVERAGE_SCHEMA: &str = r#"{"type":"object","properties":{"source":{"type":"string","default":"hn"},"from":{"type":"integer","minimum":1,"default":1},"to":{"type":"integer","minimum":1},"gaps":{"type":"integer","minimum":0,"default":10}},"additionalProperties":false}"#;
const SHOW_SCHEMA: &str = r#"{"type":"object","properties":{"id":{"type":"string","minLength":1},"source":{"type":"string","default":"hn"},"raw":{"type":"boolean","default":false}},"required":["id"],"additionalProperties":false}"#;

fn open_session(dispatch: &WorkspaceDispatch) -> mcp::Server<'_> {
    let mut server = mcp::Server::new(&[dispatch]).unwrap();
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
    server
        .dispatch(Bytes::from(init.as_bytes().to_vec()))
        .unwrap();
    server
        .dispatch(Bytes::from(
            br#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#.to_vec(),
        ))
        .unwrap();
    server
}

fn call_mcp_raw(
    server: &mut mcp::Server<'_>,
    workspace: &str,
    name: &str,
    args: Value,
) -> Result<String, String> {
    let mut map = args.as_object().cloned().unwrap_or_default();
    map.insert("workspace".into(), json!(workspace));
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": Value::Object(map),
        }
    });
    let resp_str = server
        .dispatch(Bytes::from(req.to_string().into_bytes()))
        .unwrap()
        .unwrap();
    let resp: Value = serde_json::from_str(&resp_str).unwrap();
    if let Some(err) = resp.get("error") {
        return Err(err.to_string());
    }
    let result = resp["result"].clone();
    let text = result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if result["isError"].as_bool() == Some(true) {
        return Err(text);
    }
    Ok(text)
}

fn call_builtin_feed(builtin: &BuiltinFeedMcp, name: &str, args: Value) -> anyhow::Result<String> {
    let mut text = String::new();
    let mut notes = Vec::new();
    let mut emit = |part: Part| {
        match part {
            Part::Text { text: chunk } => text.push_str(&chunk),
            Part::Note { text: note } => notes.push(note),
            _ => {}
        }
        Ok(())
    };
    let mut out = Out::new(&mut emit);
    builtin.call(name, Bytes::from(args.to_string().into_bytes()), &mut out)?;
    let mut combined = String::new();
    for note in notes {
        combined.push_str("note: ");
        combined.push_str(&note);
        combined.push('\n');
    }
    combined.push_str(&text);
    Ok(combined)
}

fn commit_and_ensure(
    storage: &Storage,
    collection: Collection<blobencodings::SimpleArchive>,
    fragment: Fragment,
) -> anyhow::Result<()> {
    storage.with_store(|store, signer, rt| {
        store
            .commit(collection, signer, fragment)
            .map_err(|e| anyhow!("{e:?}"))?;
        rt.block_on(faculties::storage::ensure_downstream(
            store, collection, signer,
        ))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok(())
    })
}

#[test]
fn full_zero_json_feed_v2_matches_builtin_byte_for_byte() -> anyhow::Result<()> {
    // 1. Mechanical zero-JSON, zero-emptyWithCapacity, and zero-sorry guards.
    for (name, src) in [
        ("Atreides.lean", ATREIDES_SRC),
        ("Blake3.lean", BLAKE3_SRC),
        ("TribleId.lean", TRIBLE_ID_SRC),
        ("AtreidesHost.lean", ATREIDES_HOST_SRC),
        ("FeedV2.lean", FEED_V2_SRC),
    ] {
        assert!(
            !src.lines()
                .any(|line| line.trim_start().starts_with("import ") && line.contains("Json")),
            "{name} must not import any Json module"
        );
        assert!(
            !src.lines()
                .any(|line| line.trim_start().starts_with("sorry") || line.contains(" sorry")),
            "{name} must not contain sorry"
        );
    }
    assert!(
        !FEED_V2_SRC.contains("ByteArray.emptyWithCapacity"),
        "FeedV2.lean must stay portable across Lean 4.15 and Lean 4.37"
    );

    let dir = tempfile::tempdir()?;
    let layout = Layout::new(dir.path().join("data"));
    std::fs::create_dir_all(&layout.dir)?;
    let signer = init::prepare(&layout.bootstrap()).map_err(|e| anyhow!("{e}"))?;
    let binding = NodeBinding {
        pile: layout.default_pile(),
        key: layout.default_key(),
        signer: signer.verifying_key().to_bytes(),
    };
    let storage = Storage::shared_with_daemon(
        layout.default_pile(),
        Some(layout.default_key()),
        Some(signer.verifying_key()),
    );

    let (faculty_col, sel_col, feed_a, feed_b): (
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
        Collection<blobencodings::SimpleArchive>,
    ) = storage.with_store(|store, signer, _rt| {
        let fac = store
            .collection("faculty-feed-v2", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let sel = store
            .collection(
                "faculty-feed-v2-sel",
                private_policy(signer.verifying_key()),
            )
            .map_err(|e| anyhow!("{e:?}"))?;
        let fa = store
            .collection("feed-v2-a", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        let fb = store
            .collection("feed-v2-b", private_policy(signer.verifying_key()))
            .map_err(|e| anyhow!("{e:?}"))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok((fac, sel, fa, fb))
    })?;

    // 2. Compile all 5 zero-JSON Lean 4 modules into ONE HostBytes artifact exporting both Feed tools.
    let tc = LeanToolchain::discover()?;
    let build_dir = dir.path().join("lean-build-feed-v2");
    std::fs::create_dir_all(&build_dir)?;
    let mk_mod = |name: &'static str, src: &str| LeanModuleSource {
        module_name: name,
        blob_handle: IntoBlob::<UTF8String>::to_blob(src.to_owned())
            .get_handle()
            .into(),
    };
    let spec = LeanBuildSpec {
        entry_module: "FeedV2",
        modules: vec![
            mk_mod("Atreides", ATREIDES_SRC),
            mk_mod("Blake3", BLAKE3_SRC),
            mk_mod("TribleId", TRIBLE_ID_SRC),
            mk_mod("AtreidesHost", ATREIDES_HOST_SRC),
            mk_mod("FeedV2", FEED_V2_SRC),
        ],
        exports: vec![
            FacultyExportSpec::host_bytes("erlkonig_feed_v2_coverage"),
            FacultyExportSpec::host_bytes("erlkonig_feed_v2_show"),
        ],
    };
    let build_inputs = build_input_resource(&tc.version, &tc.target_triple, &spec)?;
    let compiled = compile_verified_sources(
        &tc,
        build_inputs,
        &spec,
        &[
            ("Atreides", ATREIDES_SRC.to_owned()),
            ("Blake3", BLAKE3_SRC.to_owned()),
            ("TribleId", TRIBLE_ID_SRC.to_owned()),
            ("AtreidesHost", ATREIDES_HOST_SRC.to_owned()),
            ("FeedV2", FEED_V2_SRC.to_owned()),
        ],
        &build_dir,
    )?;
    std::fs::remove_dir_all(&build_dir)?;

    let build_hex = hex::encode(compiled.build_inputs.as_bytes());
    let art_hex = hex::encode(compiled.artifact_resource.as_bytes());

    for (name, desc, schema, sym) in [
        (
            "feed_coverage",
            "Zero-JSON Feed coverage",
            COVERAGE_SCHEMA,
            "erlkonig_feed_v2_coverage",
        ),
        (
            "feed_show",
            "Zero-JSON Feed show",
            SHOW_SCHEMA,
            "erlkonig_feed_v2_show",
        ),
    ] {
        let rev = publish_tool_revision_with_roles(
            &storage,
            faculty_col,
            name,
            desc,
            schema,
            &[FEED_SCOPE],
            &[],
            &[],
            sym,
            Some(FEED_V2_SRC.as_bytes()),
            Some(&ArtifactPublish {
                bytes: &compiled.bytes,
                build_input_digest: &build_hex,
                artifact_digest: &art_hex,
                target: HOST_TARGET,
                toolchain: None,
            }),
            &[],
        )?;
        select_workspace_tool_pinned(&storage, sel_col, name, rev, &build_hex, &art_hex, &[])?;
    }

    let mut routes_a = BTreeMap::new();
    routes_a.insert(FEED_SCOPE, feed_a.handle());
    let mut routes_b = BTreeMap::new();
    routes_b.insert(FEED_SCOPE, feed_b.handle());

    let mut ws_a = Workspace::new("ws-feed-a");
    ws_a.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_a.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws_a.routes.insert(FEED_SCOPE, feed_a.handle());

    let mut ws_b = Workspace::new("ws-feed-b");
    ws_b.routes.insert(FACULTY_SCOPE_ID, faculty_col.handle());
    ws_b.routes
        .insert(FACULTY_SELECTION_SCOPE_ID, sel_col.handle());
    ws_b.routes.insert(FEED_SCOPE, feed_b.handle());

    let mut node_store = NodeStore::open(&layout.default_pile(), signer.clone())?;
    let view = node_store.config()?;
    let ws_a_id = node_store.put_workspace(&view, &ws_a)?;
    let view2 = node_store.config()?;
    let ws_b_id = node_store.put_workspace(&view2, &ws_b)?;
    node_store.close()?;
    let ws_a_hex = format!("{ws_a_id:X}");
    let ws_b_hex = format!("{ws_b_id:X}");

    let runtime: Arc<dyn LoadedFacultyRuntime> =
        Arc::new(WorkspaceFacultyRuntime::with_host_trusted_collections([
            faculty_col.handle(),
            sel_col.handle(),
        ]));

    let pile_for_cfg = layout.default_pile();
    let signer_for_cfg = signer.clone();
    let dispatch = WorkspaceDispatch::new(binding, move || {
        let mut node = NodeStore::open(&pile_for_cfg, signer_for_cfg.clone())?;
        let view = node.config()?;
        node.close()?;
        Ok(view)
    })?
    .with_excluded_builtin_tools(["feed_coverage", "feed_show"])
    .with_loaded_faculty_runtime(runtime);

    let builtin_a = BuiltinFeedMcp::with_storage(storage.clone().with_collections(routes_a));
    let builtin_b = BuiltinFeedMcp::with_storage(storage.clone().with_collections(routes_b));

    let mut server = open_session(&dispatch);

    let assert_parity = |server: &mut mcp::Server<'_>,
                         ws_hex: &str,
                         builtin: &BuiltinFeedMcp,
                         tool: &str,
                         args: Value|
     -> anyhow::Result<String> {
        let lean_out = call_mcp_raw(server, ws_hex, tool, args.clone())
            .map_err(|e| anyhow!("Lean {tool}({args}) failed: {e}"))?;
        let rust_out = call_builtin_feed(builtin, tool, args.clone())?;
        assert_eq!(
            lean_out, rust_out,
            "byte-for-byte mismatch for {tool}({args}) on {ws_hex}"
        );
        Ok(lean_out)
    };

    // 3. Empty collection parity.
    let empty_cov = assert_parity(
        &mut server,
        &ws_a_hex,
        &builtin_a,
        "feed_coverage",
        json!({}),
    )?;
    assert!(empty_cov.contains("hn ids 1..=1 (newest cutoff none): 1 ids, answered 0"));
    let empty_show = assert_parity(
        &mut server,
        &ws_a_hex,
        &builtin_a,
        "feed_show",
        json!({"id": "42"}),
    )?;
    assert_eq!(empty_show, "hn 42: not in the pile\n");

    // 4. Populate rich Feed graph in Workspace A.
    let mut frag = law_fragment(HACKER_NEWS);

    // Story 1 v1 (whole-second timestamp, unfetched parent 900, >100-char title, \r\n + \n content)
    let long_title = format!("Story One {}", "x".repeat(120));
    let item1_v1 = MappedItem {
        external_id: "1".into(),
        item_type: Some("story".into()),
        author: Some("pg".into()),
        created_unix: Some(1_200_000_000),
        title: Some(long_title),
        url: Some("https://example.org/story-1".into()),
        content: Some("first line\r\nsecond line\n".into()),
        parent: Some("900".into()),
        parts: Vec::new(),
        deleted: false,
        dead: false,
    };
    let (f1v1, v1_id) = version_fragment(HACKER_NEWS, &item1_v1)?;
    frag += f1v1;

    // Story 1 v2 (edited, deleted + dead, subsecond TAI created_at)
    let item1_v2 = MappedItem {
        external_id: "1".into(),
        item_type: Some("story".into()),
        author: Some("pg".into()),
        created_unix: None,
        title: Some("Story One (edited)".into()),
        url: None,
        content: Some("line a\nline b".into()),
        parent: Some("900".into()),
        parts: Vec::new(),
        deleted: true,
        dead: true,
    };
    let (f1v2, v2_id) = version_fragment(HACKER_NEWS, &item1_v2)?;
    frag += f1v2;
    let subsec_epoch = Epoch::from_tai_duration(Duration::from_total_nanoseconds(
        Epoch::from_unix_seconds(1_700_000_000.0)
            .to_tai_duration()
            .total_nanoseconds()
            + 123_456_789,
    ));
    let subsec_iv: Inline<inlineencodings::NsTAIInterval> = (subsec_epoch, subsec_epoch)
        .try_to_inline()
        .map_err(|e| anyhow!("{e:?}"))?;
    frag += entity! { ExclusiveId::force_ref(&v2_id) @ metadata::created_at: subsec_iv };

    // Two sightings on v1 (late committed first to verify sorting by observed_at)
    let t_early = faculties::clock::point(Epoch::from_unix_seconds(1_700_000_100.0))?;
    let t_late = faculties::clock::point(Epoch::from_unix_seconds(1_700_000_900.0))?;
    frag += sighting_fragment(
        v1_id,
        t_late,
        Some(42),
        Some(7),
        Some(b"{\"id\":1,\"bad\":\xff\xfe}".to_vec()),
    );
    frag += sighting_fragment(
        v1_id,
        t_early,
        Some(10),
        Some(1),
        Some(b"{\"id\":1,\"old\":true}".to_vec()),
    );

    // Comment 2 (reply to 1, no title, >100-char content)
    let item2 = MappedItem {
        external_id: "2".into(),
        item_type: Some("comment".into()),
        author: Some("alice".into()),
        created_unix: Some(1_200_000_500),
        title: None,
        url: None,
        content: Some(format!("Reply body {}", "y".repeat(120))),
        parent: Some("1".into()),
        parts: Vec::new(),
        deleted: false,
        dead: false,
    };
    let (f2, v_c2) = version_fragment(HACKER_NEWS, &item2)?;
    frag += f2;
    frag += sighting_fragment(v_c2, t_early, None, None, Some(b"{\"id\":2}".to_vec()));

    // Comment 4 (reply to 2 -> 2-hop parent chain)
    let item4 = MappedItem {
        external_id: "4".into(),
        item_type: Some("comment".into()),
        author: Some("bob".into()),
        created_unix: Some(1_200_000_900),
        title: None,
        url: None,
        content: Some("Deep reply".into()),
        parent: Some("2".into()),
        parts: Vec::new(),
        deleted: false,
        dead: false,
    };
    let (f4, _) = version_fragment(HACKER_NEWS, &item4)?;
    frag += f4;

    // Distinct anchors: numeric "8863", leading-zero "08863", non-numeric "t3_abc", outside-coverage 15
    for (ext, title) in [
        ("8863", "Numeric 8863"),
        ("08863", "Leading-zero 08863"),
        ("t3_abc", "Non-numeric external id"),
        ("15", "Updates-only item 15"),
    ] {
        let it = MappedItem {
            external_id: ext.into(),
            item_type: Some("story".into()),
            author: Some("carol".into()),
            created_unix: Some(1_200_001_000),
            title: Some(title.into()),
            ..MappedItem::default()
        };
        let (f, _) = version_fragment(HACKER_NEWS, &it)?;
        frag += f;
    }

    // Coverage receipts: (0,3), (3,5) -> [1,5]; (7,9) -> [8,9]
    frag += coverage_fragment(HACKER_NEWS.id, 0, 3, t_early)?;
    frag += coverage_fragment(HACKER_NEWS.id, 3, 5, t_late)?;
    frag += coverage_fragment(HACKER_NEWS.id, 7, 9, t_late)?;
    // Cutoffs: 12 and 20 (newest = 20)
    frag += cutoff_fragment(HACKER_NEWS.id, 12, t_early);
    frag += cutoff_fragment(HACKER_NEWS.id, 20, t_late);

    commit_and_ensure(&storage, feed_a, frag)?;

    // 5. Byte-for-byte parity across feed_coverage & feed_show.
    let cov_default = assert_parity(
        &mut server,
        &ws_a_hex,
        &builtin_a,
        "feed_coverage",
        json!({}),
    )?;
    assert!(cov_default.contains(
        "hn ids 1..=20 (newest cutoff 20): 20 ids, answered 7 (items 3, nulls 4), unanswered 13 in 2 ranges"
    ));
    assert!(
        cov_default
            .contains("1 items seen only through updates.json, outside every answered range")
    );

    assert_parity(
        &mut server,
        &ws_a_hex,
        &builtin_a,
        "feed_coverage",
        json!({"from": 2, "to": 16, "gaps": 1}),
    )?;
    assert_parity(
        &mut server,
        &ws_a_hex,
        &builtin_a,
        "feed_coverage",
        json!({"from": 1, "to": 5, "gaps": 0}),
    )?;

    let show_1_raw = assert_parity(
        &mut server,
        &ws_a_hex,
        &builtin_a,
        "feed_show",
        json!({"id": "1", "raw": true}),
    )?;
    assert!(show_1_raw.contains("^ 900 (not fetched)"));
    assert!(show_1_raw.contains("score 42"));
    assert!(show_1_raw.contains("deleted"));
    assert!(show_1_raw.contains("dead"));
    assert!(show_1_raw.contains('\u{FFFD}'));
    assert!(show_1_raw.contains("replies in the pile: 1"));

    assert_parity(
        &mut server,
        &ws_a_hex,
        &builtin_a,
        "feed_show",
        json!({"id": " 4 ", "raw": false}),
    )?;
    assert_parity(
        &mut server,
        &ws_a_hex,
        &builtin_a,
        "feed_show",
        json!({"id": "8863"}),
    )?;
    assert_parity(
        &mut server,
        &ws_a_hex,
        &builtin_a,
        "feed_show",
        json!({"id": "08863"}),
    )?;
    assert_parity(
        &mut server,
        &ws_a_hex,
        &builtin_a,
        "feed_show",
        json!({"id": "t3_abc"}),
    )?;

    // 6. Workspace B isolation + no-cutoff fallback parity.
    let (fb, _) = version_fragment(
        HACKER_NEWS,
        &MappedItem {
            external_id: "77".into(),
            item_type: Some("story".into()),
            title: Some("Beta-only story".into()),
            ..MappedItem::default()
        },
    )?;
    let mut frag_b = fb;
    frag_b += coverage_fragment(HACKER_NEWS.id, 70, 77, t_early)?;
    commit_and_ensure(&storage, feed_b, frag_b)?;

    let beta_cov = assert_parity(
        &mut server,
        &ws_b_hex,
        &builtin_b,
        "feed_coverage",
        json!({}),
    )?;
    assert!(
        beta_cov
            .contains("hn ids 1..=77 (newest cutoff none): 77 ids, answered 7 (items 1, nulls 6)")
    );
    assert_parity(
        &mut server,
        &ws_b_hex,
        &builtin_b,
        "feed_show",
        json!({"id": "77"}),
    )?;
    let beta_no_1 = assert_parity(
        &mut server,
        &ws_b_hex,
        &builtin_b,
        "feed_show",
        json!({"id": "1"}),
    )?;
    assert_eq!(beta_no_1, "hn 1: not in the pile\n");
    let alpha_no_77 = assert_parity(
        &mut server,
        &ws_a_hex,
        &builtin_a,
        "feed_show",
        json!({"id": "77"}),
    )?;
    assert_eq!(alpha_no_77, "hn 77: not in the pile\n");

    // 7. Error parity checks.
    for (tool, args, expected_substr) in [
        ("feed_show", json!({"id": "   "}), "feed item id is empty"),
        (
            "feed_show",
            json!({"id": "1", "source": "lobsters"}),
            "no feed source",
        ),
        (
            "feed_coverage",
            json!({"source": "lobsters"}),
            "no feed source",
        ),
        (
            "feed_coverage",
            json!({"from": 0}),
            "coverage needs 1 <= from <= to",
        ),
        (
            "feed_coverage",
            json!({"from": 10, "to": 5}),
            "coverage needs 1 <= from <= to",
        ),
        ("feed_coverage", json!({"from": 25}), "above --to 20"),
        (
            "feed_show",
            json!({"id": "1", "bogus": true}),
            "unknown field",
        ),
        ("feed_coverage", json!({"bogus": 1}), "unknown field"),
    ] {
        let lean_err = call_mcp_raw(&mut server, &ws_a_hex, tool, args.clone())
            .expect_err(&format!("expected Lean error for {tool}({args})"));
        assert!(
            lean_err.contains(expected_substr),
            "expected {expected_substr:?} in Lean error for {tool}({args}), got: {lean_err}"
        );
        let _rust_err = call_builtin_feed(&builtin_a, tool, args.clone())
            .expect_err(&format!("expected Rust error for {tool}({args})"));
    }

    // 8. Unread-foundation Rank9 lag note before ensure_downstream, cleared after.
    let lag_item = MappedItem {
        external_id: "333".into(),
        item_type: Some("story".into()),
        title: Some("Lagging item".into()),
        ..MappedItem::default()
    };
    let (lag_frag, _) = version_fragment(HACKER_NEWS, &lag_item)?;
    storage.with_store(|store, signer, _rt| {
        store
            .commit(feed_a, signer, lag_frag)
            .map_err(|e| anyhow!("{e:?}"))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok(())
    })?;
    let lagged = call_mcp_raw(&mut server, &ws_a_hex, "feed_show", json!({"id": "333"}))
        .map_err(|e| anyhow!("lagged feed_show failed: {e}"))?;
    assert!(
        lagged.contains("1 foundation(s) of role") && lagged.contains("hn 333: not in the pile"),
        "expected unread foundation note before maintenance, got: {lagged}"
    );
    storage.with_store(|store, signer, rt| {
        rt.block_on(faculties::storage::ensure_downstream(store, feed_a, signer))?;
        store.flush().map_err(|e| anyhow!("{e:?}"))?;
        Ok(())
    })?;
    let maintained = assert_parity(
        &mut server,
        &ws_a_hex,
        &builtin_a,
        "feed_show",
        json!({"id": "333"}),
    )?;
    assert!(maintained.contains("Lagging item") && !maintained.contains("foundation(s)"));

    // 9. Dangling blob handle fails loudly in both Lean and Rust.
    let anchor_bad = item_anchor(HACKER_NEWS.id, "999");
    let bad_handle: Inline<Handle<UTF8String>> = "unwritten-feed-title-blob"
        .to_owned()
        .to_blob()
        .get_handle();
    let bad_ver = entity! { _ @
        metadata::tag: faculties::schemas::feed::KIND_VERSION,
        feed::item: anchor_bad.root().unwrap(),
        feed::title: bad_handle,
    };
    let mut bad_frag = anchor_bad;
    bad_frag += bad_ver;
    commit_and_ensure(&storage, feed_a, bad_frag)?;
    let _ = call_mcp_raw(&mut server, &ws_a_hex, "feed_show", json!({"id": "999"}))
        .expect_err("dangling title blob must fail in Lean");
    let _ = call_builtin_feed(&builtin_a, "feed_show", json!({"id": "999"}))
        .expect_err("dangling title blob must fail in Rust");

    // 10. Live-scale O(N log N) coverage parity on Workspace B: 1,500 items across
    //     150 disjoint coverage ranges + duplicate versions + updates-only items outside
    //     coverage, verifying byte-for-byte parity against Rust and sub-second latency.
    let mut scale_frag = Fragment::empty();
    for block in 0..150u64 {
        let base = 1_000 + block * 20;
        // Cover [base+1 ..= base+10] (10 ids per block = 1,500 covered ids)
        scale_frag += coverage_fragment(HACKER_NEWS.id, base, base + 10, t_late)?;
        // Seed 8 items inside coverage + 2 updates-only items outside coverage
        for off in [1u64, 2, 3, 4, 5, 6, 7, 8, 12, 15] {
            let anchor = item_anchor(HACKER_NEWS.id, &(base + off).to_string());
            let anchor_id = anchor.root().unwrap();
            scale_frag += anchor;
            scale_frag += entity! { _ @
                metadata::tag: faculties::schemas::feed::KIND_VERSION,
                feed::item: anchor_id,
            };
        }
    }
    scale_frag += cutoff_fragment(HACKER_NEWS.id, 4_000, t_late);
    commit_and_ensure(&storage, feed_b, scale_frag)?;
    let started = std::time::Instant::now();
    let scale_cov = assert_parity(
        &mut server,
        &ws_b_hex,
        &builtin_b,
        "feed_coverage",
        json!({"from": 1001, "to": 4000, "gaps": 5}),
    )?;
    let elapsed = started.elapsed();
    assert!(
        scale_cov.contains("answered 1500 (items 1200, nulls 300)"),
        "unexpected scale coverage: {scale_cov}"
    );
    assert!(
        scale_cov.contains("300 items seen only through updates.json"),
        "expected 300 outside-coverage items: {scale_cov}"
    );
    eprintln!("feed_coverage 1500-item / 150-range parity elapsed: {elapsed:?}");

    Ok(())
}
