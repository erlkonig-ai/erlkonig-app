//! Decisions faculty (all 7 MCP tools) as a native Rust guest (`guests/decisions`),
//! verified byte-for-byte against hosted `faculties::decisions::mcp::Decisions`,
//! including divergent forks, agreed concurrent heads, invalid resolution graphs,
//! partial-cover strict write refusal (`OP_REQUIRE_COMPLETE`), and compilation
//! through the default `RustDepKit` (`erlkonig-guest`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::decisions::{
    self, mcp as hosted_mcp, Decisions as HostedDecisions, FactorSide, RESULT_BENIGN,
};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::schemas::decide::{
    decide as decide_attr, resolution as resolution_attr, DEFAULT_SCOPE_ID as DECIDE,
    KIND_RESOLUTION_SNAPSHOT,
};
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{
    private_policy, Collection, CollectionStoreExt,
};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::SimpleArchive;
use triblespace::prelude::{genid, ExclusiveId, Fragment, Id};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_PROPOSE: &str = "erlkonig_decisions_propose";
const SYM_FACTOR: &str = "erlkonig_decisions_factor";
const SYM_RESOLVE: &str = "erlkonig_decisions_resolve";
const SYM_RECONCILE: &str = "erlkonig_decisions_reconcile";
const SYM_LIST: &str = "erlkonig_decisions_list";
const SYM_SHOW: &str = "erlkonig_decisions_show";
const SYM_RESOLVE_ID: &str = "erlkonig_decisions_resolve_id";

/// Build the `erlkonig-decisions-guest` cdylib once per test binary.
static DECISIONS_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-decisions-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-decisions-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_decisions_guest.dylib"
    } else {
        "liberlkonig_decisions_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct DecisionsFixture {
    _dir: tempfile::TempDir,
    pile_path: PathBuf,
    storage: Storage,
    source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Decisions,
    ops: HostedDecisions,
    host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

impl DecisionsFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path.clone(), Some(layout.default_key()));
        let source: Collection<SimpleArchive> = storage
            .with_store(|store, signer, _| {
                let source = store
                    .collection("decisions", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(source)
            })
            .unwrap();
        let scoped = storage
            .clone()
            .with_collections(BTreeMap::from([(DECIDE, source.handle())]));
        let hosted = hosted_mcp::Decisions::with_storage(scoped.clone());
        let ops = HostedDecisions::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0x44; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &DECISIONS_IMAGE),
            &DECISIONS_IMAGE,
        )
        .unwrap();
        Self {
            _dir: dir,
            pile_path,
            storage: scoped.clone(),
            source,
            hosted,
            ops,
            host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([DECIDE]),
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
            .with_authored(|writer, _| {
                writer.ensure_downstream(self.source)?;
                Ok(())
            })
            .unwrap();
    }

    fn pile_len(&self) -> u64 {
        std::fs::metadata(&self.pile_path).unwrap().len()
    }

    fn foundation_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot()?;
                let admitted = self.source.admitted(&snap)?;
                Ok(admitted.len())
            })
            .unwrap()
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

    fn call_guest(&self, symbol: &str, writable: bool, args: &Value) -> Result<Rendered> {
        let host = ScopedWorkspaceHost {
            workspace_id: self.host.workspace_id,
            allowed_roles: self.host.allowed_roles.clone(),
            allowed_write_roles: if writable {
                BTreeSet::from([DECIDE])
            } else {
                BTreeSet::new()
            },
            scoped_storage: self.host.scoped_storage.clone(),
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
}

fn point(seconds: f64) -> decisions::IntervalValue {
    let epoch = hifitime::Epoch::from_unix_seconds(seconds);
    (epoch, epoch).try_to_inline().unwrap()
}

fn parse_proposed_id(text: &str) -> String {
    text.trim()
        .strip_prefix("Proposed decision ")
        .unwrap_or_else(|| panic!("unexpected propose output: {text:?}"))
        .to_owned()
}

#[test]
fn decisions_guest_matches_hosted_across_all_states_and_filters() {
    let fx = DecisionsFixture::new();

    // 1. Empty collection parity.
    for args in [
        json!({}),
        json!({"all": true}),
        json!({"forced": true}),
        json!({"all": true, "forced": true}),
    ] {
        assert_eq!(
            fx.call_guest(SYM_LIST, false, &args).unwrap(),
            fx.call_hosted("decisions_list", &args).unwrap(),
            "empty list {args}"
        );
    }

    // 2. Seed every decision state: open (with context + about), resolved normal (benign),
    //    resolved forced (custom result ID + multiline outcome), agreed concurrent heads,
    //    forked concurrent heads (differing outcome / differing result), and invalid (cycle +
    //    missing predecessor).
    let about_target = genid().id;
    let open = fx
        .ops
        .propose(
            "Open with context",
            Some("Line one\nLine two"),
            Some(about_target),
        )
        .unwrap();
    let open_id = format!("{:x}", open.decision);
    fx.ops
        .factor(&open_id, "Strong upside", FactorSide::Pro)
        .unwrap();

    let resolved = fx.ops.propose("Resolved benign", None, None).unwrap();
    let resolved_id = format!("{:x}", resolved.decision);
    fx.ops
        .factor(&resolved_id, "Matches invariant", FactorSide::Pro)
        .unwrap();
    fx.ops
        .factor(&resolved_id, "Costs one call", FactorSide::Con)
        .unwrap();
    fx.ops
        .resolve(
            &resolved_id,
            "Proceed cleanly — verified on both sides",
            Some(RESULT_BENIGN),
            false,
        )
        .unwrap();

    let forced = fx.ops.propose("Forced custom result", None, None).unwrap();
    let forced_id = format!("{:x}", forced.decision);
    let custom_result = genid().id;
    fx.ops
        .resolve(
            &forced_id,
            "First line of a very long forced outcome that exceeds sixty characters easily for truncation check\nSecond line",
            Some(custom_result),
            true,
        )
        .unwrap();

    // Agreed concurrent heads (identical outcome, result, forced bit).
    let agreed = fx.ops.propose("Agreed concurrent", None, None).unwrap();
    let agreed_id = format!("{:x}", agreed.decision);
    let a_pro = fx.ops.factor(&agreed_id, "p", FactorSide::Pro).unwrap();
    let a_con = fx.ops.factor(&agreed_id, "c", FactorSide::Con).unwrap();
    let (mut frag_a, _) = decisions::resolution_fragment(
        agreed.decision,
        "Same conclusion",
        Some(RESULT_BENIGN),
        false,
        &[a_pro.factor, a_con.factor],
        &[],
        point(1_766_000_001.0),
    )
    .unwrap();
    let (frag_b, _) = decisions::resolution_fragment(
        agreed.decision,
        "Same conclusion",
        Some(RESULT_BENIGN),
        false,
        &[a_pro.factor, a_con.factor],
        &[],
        point(1_766_000_002.25),
    )
    .unwrap();
    frag_a += frag_b;
    fx.raw_commit(frag_a);

    // Forked concurrent heads (same prose, differing result tag!).
    let forked = fx.ops.propose("Forked on result tag", None, None).unwrap();
    let forked_id = format!("{:x}", forked.decision);
    let f_pro = fx.ops.factor(&forked_id, "p", FactorSide::Pro).unwrap();
    let f_con = fx.ops.factor(&forked_id, "c", FactorSide::Con).unwrap();
    let (mut ff_a, _) = decisions::resolution_fragment(
        forked.decision,
        "Ship it",
        Some(RESULT_BENIGN),
        false,
        &[f_pro.factor, f_con.factor],
        &[],
        point(1_766_000_010.0),
    )
    .unwrap();
    let (ff_b, _) = decisions::resolution_fragment(
        forked.decision,
        "Ship it",
        None,
        false,
        &[f_pro.factor, f_con.factor],
        &[],
        point(1_766_000_011.5),
    )
    .unwrap();
    ff_a += ff_b;
    fx.raw_commit(ff_a);

    // Invalid resolution (cites missing predecessor).
    let invalid = fx.ops.propose("Invalid missing pred", None, None).unwrap();
    let invalid_id = format!("{:x}", invalid.decision);
    let missing_pred = genid().id;
    let (inv_frag, _) = decisions::resolution_fragment(
        invalid.decision,
        "Broken history",
        None,
        true,
        &[],
        &[missing_pred],
        point(1_766_000_020.0),
    )
    .unwrap();
    fx.raw_commit(inv_frag);

    // Invalid resolution (cycle in supersedes).
    let cyclic = fx.ops.propose("Invalid cycle", None, None).unwrap();
    let cyclic_id = format!("{:x}", cyclic.decision);
    let (c_a, c_b) = (genid().id, genid().id);
    let mut cyc_frag = Fragment::empty();
    let out_h = cyc_frag.put("cyclic".to_owned());
    cyc_frag += entity! { ExclusiveId::force_ref(&c_a) @
        metadata::tag: &KIND_RESOLUTION_SNAPSHOT,
        resolution_attr::of: &cyclic.decision,
        decide_attr::outcome: out_h,
        resolution_attr::forced: true,
        metadata::supersedes: &c_b,
        metadata::finished_at: point(1_766_000_030.0),
    };
    cyc_frag += entity! { ExclusiveId::force_ref(&c_b) @
        metadata::tag: &KIND_RESOLUTION_SNAPSHOT,
        resolution_attr::of: &cyclic.decision,
        decide_attr::outcome: out_h,
        resolution_attr::forced: true,
        metadata::supersedes: &c_a,
        metadata::finished_at: point(1_766_000_031.0),
    };
    fx.raw_commit(cyc_frag);

    fx.maintain();

    // Verify exact byte-for-byte parity on all list filter combinations.
    for args in [
        json!({}),
        json!({"all": true}),
        json!({"forced": true}),
        json!({"all": true, "forced": true}),
    ] {
        let guest = fx.call_guest(SYM_LIST, false, &args).unwrap();
        let hosted = fx.call_hosted("decisions_list", &args).unwrap();
        assert_eq!(guest.text, hosted.text, "list text mismatch for {args}");
        assert_eq!(guest.notes, hosted.notes, "list notes mismatch for {args}");
    }

    // Verify exact byte-for-byte parity on `decisions_show` and `decisions_resolve_id`
    // for every single seeded decision (using short 8-char prefixes).
    for full_id in [
        &open_id,
        &resolved_id,
        &forced_id,
        &agreed_id,
        &forked_id,
        &invalid_id,
        &cyclic_id,
    ] {
        let prefix = &full_id[..8];
        let guest_show = fx
            .call_guest(SYM_SHOW, false, &json!({"decision": prefix}))
            .unwrap();
        let hosted_show = fx
            .call_hosted("decisions_show", &json!({"decision": prefix}))
            .unwrap();
        assert_eq!(guest_show.text, hosted_show.text, "show mismatch {full_id}");
        assert_eq!(guest_show.notes, hosted_show.notes, "show notes {full_id}");

        let guest_res = fx
            .call_guest(SYM_RESOLVE_ID, false, &json!({"prefix": prefix}))
            .unwrap();
        let hosted_res = fx
            .call_hosted("decisions_resolve_id", &json!({"prefix": prefix}))
            .unwrap();
        assert_eq!(guest_res, hosted_res, "resolve_id mismatch {full_id}");
    }

    // Missing prefix error.
    assert!(fx
        .call_guest(SYM_RESOLVE_ID, false, &json!({"prefix": "deadbeef"}))
        .is_err());
}

#[test]
fn decisions_guest_writes_lifecycle_reconcile_and_cross_compat() {
    let fx = DecisionsFixture::new();

    // 1. Propose via guest (with context + about).
    let about_id = format!("{:x}", genid().id);
    let proposed = fx
        .call_guest(
            SYM_PROPOSE,
            true,
            &json!({
                "title": "  Use OP_REQUIRE_COMPLETE  ",
                "context": "Keep Goals permissive while Decisions stays strict.",
                "about": about_id,
            }),
        )
        .unwrap();
    let dec_id = parse_proposed_id(&proposed.text);
    assert_eq!(dec_id.len(), 32);

    // Hosted immediately sees the guest-proposed decision byte-for-byte identically.
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"decision": &dec_id[..8]}))
            .unwrap(),
        fx.call_hosted("decisions_show", &json!({"decision": &dec_id[..8]}))
            .unwrap(),
    );

    // 2. Read-only invocation refuses write without changing foundation count.
    let before = fx.foundation_count();
    assert!(fx
        .call_guest(
            SYM_FACTOR,
            false,
            &json!({"decision": dec_id, "text": "blocked", "side": "pro"}),
        )
        .is_err());
    assert_eq!(fx.foundation_count(), before);

    // 3. Invalid arguments refuse cleanly without writing.
    for (sym, args) in [
        (SYM_PROPOSE, json!({"title": "   "})),
        (SYM_PROPOSE, json!({"title": "a\0b"})),
        (SYM_PROPOSE, json!({"title": "ok", "about": "not-hex"})),
        (SYM_PROPOSE, json!({"title": "ok", "bogus": true})),
        (
            SYM_FACTOR,
            json!({"decision": "xyz", "text": "bad selector", "side": "pro"}),
        ),
        (
            SYM_FACTOR,
            json!({"decision": dec_id, "text": "ok", "side": "neutral"}),
        ),
        (
            SYM_RESOLVE,
            json!({"decision": dec_id, "outcome": "ok", "result": "unknown_tag", "force": true}),
        ),
    ] {
        assert!(
            fx.call_guest(sym, true, &args).is_err(),
            "expected refusal for {sym} {args}"
        );
    }
    assert_eq!(fx.foundation_count(), before);

    // 4. Add two identical pro factors -> distinct occurrence IDs.
    let p1 = fx
        .call_guest(
            SYM_FACTOR,
            true,
            &json!({"decision": &dec_id[..8], "text": "Zero JSON in guest", "side": "pro"}),
        )
        .unwrap();
    let p2 = fx
        .call_guest(
            SYM_FACTOR,
            true,
            &json!({"decision": &dec_id[..8], "text": "Zero JSON in guest", "side": "pro"}),
        )
        .unwrap();
    assert_ne!(p1.text, p2.text, "identical factors must get distinct IDs");

    // Non-forced resolve must fail without a con factor.
    let err = fx
        .call_guest(
            SYM_RESOLVE,
            true,
            &json!({"decision": dec_id, "outcome": "Too early"}),
        )
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("at least one pro and one con"),
        "{err:#}"
    );

    // Reconcile on an open decision must fail.
    let err = fx
        .call_guest(
            SYM_RECONCILE,
            true,
            &json!({"decision": dec_id, "outcome": "No fork yet", "force": true}),
        )
        .unwrap_err();
    assert!(format!("{err:#}").contains("is unresolved"), "{err:#}");

    // Add con factor and resolve cleanly with `result: "benign"`.
    fx.call_guest(
        SYM_FACTOR,
        true,
        &json!({"decision": dec_id, "text": "One new opcode", "side": "con"}),
    )
    .unwrap();
    let res = fx
        .call_guest(
            SYM_RESOLVE,
            true,
            &json!({"decision": dec_id, "outcome": "Ship OP_REQUIRE_COMPLETE", "result": "benign"}),
        )
        .unwrap();
    assert!(res.text.contains("Resolved decision "));
    assert!(res.text.contains("Result: benign (0d9e3d34cc9107372c0ae255c599e424)"));

    // Factor & resolve & reconcile on closed unique decision all refuse.
    assert!(fx
        .call_guest(
            SYM_FACTOR,
            true,
            &json!({"decision": dec_id, "text": "late", "side": "pro"}),
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_RESOLVE,
            true,
            &json!({"decision": dec_id, "outcome": "again", "force": true}),
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_RECONCILE,
            true,
            &json!({"decision": dec_id, "outcome": "not forked", "force": true}),
        )
        .is_err());

    // Hosted agrees byte-for-byte on list + show after guest writes.
    assert_eq!(
        fx.call_guest(SYM_LIST, false, &json!({"all": true}))
            .unwrap(),
        fx.call_hosted("decisions_list", &json!({"all": true}))
            .unwrap(),
    );
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"decision": dec_id}))
            .unwrap(),
        fx.call_hosted("decisions_show", &json!({"decision": dec_id}))
            .unwrap(),
    );

    // 5. Genuine fork -> guest reconciles both heads, hosted agrees byte-for-byte.
    let forked_out = fx
        .call_guest(SYM_PROPOSE, true, &json!({"title": "Fork to reconcile"}))
        .unwrap();
    let forked_id = parse_proposed_id(&forked_out.text);
    let forked_entity = Id::from_hex(&forked_id).unwrap();
    let (mut fa, head_a) = decisions::resolution_fragment(
        forked_entity,
        "Left branch",
        None,
        true,
        &[],
        &[],
        point(1_766_000_100.0),
    )
    .unwrap();
    let (fb, head_b) = decisions::resolution_fragment(
        forked_entity,
        "Right branch",
        None,
        true,
        &[],
        &[],
        point(1_766_000_101.0),
    )
    .unwrap();
    fa += fb;
    fx.raw_commit(fa);
    fx.maintain();

    let rec = fx
        .call_guest(
            SYM_RECONCILE,
            true,
            &json!({
                "decision": &forked_id[..8],
                "outcome": "Unified outcome",
                "result": "benign",
                "force": true,
            }),
        )
        .unwrap();
    assert!(
        rec.text
            .contains(&format!("Reconciled 2 resolution heads for {forked_id} at ")),
        "{}",
        rec.text
    );
    assert!(rec.text.contains("Reconciliation is explicitly forced"));

    let show_after = fx
        .call_guest(SYM_SHOW, false, &json!({"decision": forked_id}))
        .unwrap();
    assert!(show_after.text.contains("resolution: UNIQUE"));
    assert!(show_after.text.contains(&format!("{head_a:x}")));
    assert!(show_after.text.contains(&format!("{head_b:x}")));
    assert_eq!(
        show_after,
        fx.call_hosted("decisions_show", &json!({"decision": forked_id}))
            .unwrap(),
    );
}

#[test]
fn decisions_guest_partial_cover_refuses_strict_writes_and_notes_reads() {
    let fx = DecisionsFixture::new();

    // Seed an open decision on a complete maintained Rank9 cover.
    let proposed = fx
        .call_guest(SYM_PROPOSE, true, &json!({"title": "Visible open decision"}))
        .unwrap();
    let dec_id = parse_proposed_id(&proposed.text);
    let dec_entity = Id::from_hex(&dec_id).unwrap();
    assert!(proposed.notes.is_empty());

    // Commit a raw un-indexed resolution directly to the collection WITHOUT running
    // maintenance: Rank9 still shows `dec_id` as open, while the hidden foundation
    // already resolved it!
    let (hidden_res, _) = decisions::resolution_fragment(
        dec_entity,
        "Hidden prior resolution",
        Some(RESULT_BENIGN),
        true,
        &[],
        &[],
        point(1_766_000_200.0),
    )
    .unwrap();
    let unread_handle = fx.raw_commit(hidden_res);
    let count_before_refusals = fx.foundation_count();
    let pile_len_before_refusals = fx.pile_len();

    // Reads continue over what is visible and name the unread foundation.
    let listed = fx
        .call_guest(SYM_LIST, false, &json!({"all": true}))
        .unwrap();
    assert!(listed.text.contains("Visible open decision"));
    assert!(
        listed.notes.iter().any(|n| n.contains(&unread_handle)),
        "list notes missing unread handle {unread_handle}: {:?}",
        listed.notes
    );

    let shown = fx
        .call_guest(SYM_SHOW, false, &json!({"decision": &dec_id[..8]}))
        .unwrap();
    assert!(shown.notes.iter().any(|n| n.contains(&unread_handle)));

    let resolved_id = fx
        .call_guest(SYM_RESOLVE_ID, false, &json!({"prefix": &dec_id[..8]}))
        .unwrap();
    assert!(resolved_id.notes.iter().any(|n| n.contains(&unread_handle)));

    // Missing decision error carries the unread-foundation note.
    let missing_err = fx
        .call_guest(
            SYM_SHOW,
            false,
            &json!({"decision": format!("{:x}", genid().id)}),
        )
        .unwrap_err();
    assert!(
        format!("{missing_err:#}").contains(&unread_handle),
        "missing-decision error omitted unread handle {unread_handle}: {missing_err:#}"
    );

    // Strict writes (`factor`, `resolve`, `reconcile`) MUST refuse via OP_REQUIRE_COMPLETE
    // naming the unread foundation and MUST commit zero bytes!
    for (sym, args) in [
        (
            SYM_FACTOR,
            json!({"decision": dec_id, "text": "forbidden late factor", "side": "pro"}),
        ),
        (
            SYM_RESOLVE,
            json!({"decision": dec_id, "outcome": "blind duplicate resolution", "force": true}),
        ),
        (
            SYM_RECONCILE,
            json!({"decision": dec_id, "outcome": "blind reconcile", "force": true}),
        ),
    ] {
        let err = fx.call_guest(sym, true, &args).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("cannot read 1 selected foundation") && msg.contains(&unread_handle),
            "{sym} expected IncompleteAttachedRead naming {unread_handle}, got: {msg}"
        );
    }
    assert_eq!(
        fx.foundation_count(),
        count_before_refusals,
        "strict write refusals must commit zero foundations"
    );
    assert_eq!(
        fx.pile_len(),
        pile_len_before_refusals,
        "strict write refusals must append zero physical bytes to the pile"
    );

    // `propose` reads nothing it could miss: succeeds and surfaces the unread note!
    let proposed_while_lagging = fx
        .call_guest(SYM_PROPOSE, true, &json!({"title": "Meanwhile proposal"}))
        .unwrap();
    assert!(
        proposed_while_lagging
            .notes
            .iter()
            .any(|n| n.contains(&unread_handle)),
        "propose notes missing unread handle {unread_handle}: {:?}",
        proposed_while_lagging.notes
    );
    assert_eq!(fx.foundation_count(), count_before_refusals + 1);
}

#[test]
fn decisions_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let rust_tc = RustToolchain::discover().expect("Rust toolchain must be installed");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let guests_dir = manifest_dir.join("../../guests");
    let kit_target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("decisions-kit");
    // Build the exact default kit (from `erlkonig-goals-guest`) in its own target dir so parallel
    // guest cdylib builds cannot rewrite kit `.so` files between digest capture and compile.
    // needs ZERO new crate dependencies in `DEFAULT_RUST_GUEST_KIT_NAME`.
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &kit_target,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let raw_lib = std::fs::read_to_string(guests_dir.join("decisions/src/lib.rs")).unwrap();
    let lib_src = raw_lib.replace(
        "#[path = \"../../../../faculties/src/schemas/decide.rs\"]\n",
        "",
    );
    assert_ne!(lib_src, raw_lib, "guest lib.rs #[path] line moved");
    let decide_src =
        std::fs::read_to_string(manifest_dir.join("../../../faculties/src/schemas/decide.rs"))
            .unwrap();

    let mut fx = DecisionsFixture::new();
    let (h_lib, h_decide) = fx
        .storage
        .with_store(|store, _signer, _runtime| {
            let h_lib: triblespace::prelude::Inline<
                triblespace::prelude::inlineencodings::Handle<
                    triblespace::prelude::blobencodings::UTF8String,
                >,
            > = store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_decide: triblespace::prelude::Inline<
                triblespace::prelude::inlineencodings::Handle<
                    triblespace::prelude::blobencodings::UTF8String,
                >,
            > = store
                .put(decide_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_decide))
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
                path: "decide.rs",
                blob_handle: h_decide,
            },
        ],
        exports: vec![
            FacultyExportSpec::host_bytes(SYM_PROPOSE),
            FacultyExportSpec::host_bytes(SYM_FACTOR),
            FacultyExportSpec::host_bytes(SYM_RESOLVE),
            FacultyExportSpec::host_bytes(SYM_RECONCILE),
            FacultyExportSpec::host_bytes(SYM_LIST),
            FacultyExportSpec::host_bytes(SYM_SHOW),
            FacultyExportSpec::host_bytes(SYM_RESOLVE_ID),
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
        &[("lib.rs", lib_src), ("decide.rs", decide_src)],
        scratch.path(),
    )
    .expect("compile decisions guest via default erlkonig-guest RustDepKit");

    let loaded = LoadedFaculty::load_verified_bytes(
        inputs,
        compiled.artifact_resource,
        &compiled.bytes,
    )
    .unwrap();

    // Run propose + list through the kit-compiled binary on `fx`.
    fx.guest = loaded;
    let out = fx
        .call_guest(SYM_PROPOSE, true, &json!({"title": "Compiled from kit"}))
        .unwrap();
    let id = parse_proposed_id(&out.text);
    let listed = fx.call_guest(SYM_LIST, false, &json!({})).unwrap();
    assert!(listed.text.contains(&id[..8]));
    assert!(listed.text.contains("Compiled from kit"));
    assert_eq!(listed, fx.call_hosted("decisions_list", &json!({})).unwrap());
}
