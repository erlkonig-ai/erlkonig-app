//! Pure-pile Posture faculty tools (`posture_list`, `posture_coverage`,
//! `posture_scans`, `posture_vocab_list`, `posture_vocab_add`,
//! `posture_vocab_release`) as a native Rust guest (`guests/posture`),
//! verified byte-for-byte against hosted `faculties::posture::mcp::Posture`,
//! including:
//! - vocab register lifecycle (`add` -> idempotent no-op -> `release` ->
//!   idempotent no-op -> re-`add`), channel filtering, never-protected release
//!   refusal, and divergent register head detection + multi-head supersession,
//! - `posture_scans`, `posture_coverage` (default newest & explicit scan ID,
//!   checked/unchecked modalities, document outcomes, persisted omissions), and
//!   `posture_list` (examples cap, `include_resolved`, sighting + legacy
//!   finding + legacy bridge projections),
//! - Decisions settlement semantics: `RESULT_BENIGN` hiding, legacy `"benign"`
//!   prose hiding, `UNSAFE_ATTRIBUTE_ID` nonempty-context requirement, and
//!   disputed/non-benign fail-closed visibility,
//! - strict complete-read refusal on `vocab_add`/`vocab_release` vs tolerant
//!   partial-cover reads on `list`/`coverage`/`scans`/`vocab_list`, read-only
//!   pin enforcement, invalid arguments, and compilation via the default
//!   `RustDepKit` with zero mirrored `unsafe as` pins.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::decisions::Decisions as DecisionsOps;
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::posture::{mcp as hosted_mcp, DocumentInput, Posture as PostureOps};
use faculties::schemas::decide::{
    DEFAULT_SCOPE_ID as DECISIONS, RESULT_BENIGN,
};
use faculties::schemas::posture::{
    modality, posture as posture_attrs, CARRIER_GIT_BLOB,
    DEFAULT_POLICY_SCOPE_ID as POLICY, DEFAULT_SCAN_SCOPE_ID as SCAN,
    KIND_CHANNEL, KIND_FINDING, KIND_LEGACY_BRIDGE, KIND_OMISSION, KIND_SCAN, KIND_SIGHTING,
    KIND_TERM,
};
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::{SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::{genid, Fragment, Id, Inline, TryToInline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_LIST: &str = "erlkonig_posture_list";
const SYM_COVERAGE: &str = "erlkonig_posture_coverage";
const SYM_SCANS: &str = "erlkonig_posture_scans";
const SYM_VOCAB_LIST: &str = "erlkonig_posture_vocab_list";
const SYM_VOCAB_ADD: &str = "erlkonig_posture_vocab_add";
const SYM_VOCAB_RELEASE: &str = "erlkonig_posture_vocab_release";

const ALL_SYMBOLS: [&str; 6] = [
    SYM_LIST,
    SYM_COVERAGE,
    SYM_SCANS,
    SYM_VOCAB_LIST,
    SYM_VOCAB_ADD,
    SYM_VOCAB_RELEASE,
];

/// Build the `erlkonig-posture-guest` cdylib once per test binary.
static POSTURE_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-posture-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-posture-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_posture_guest.dylib"
    } else {
        "liberlkonig_posture_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct PostureFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    policy_source: Collection<SimpleArchive>,
    scan_source: Collection<SimpleArchive>,
    decisions_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Posture,
    posture_ops: PostureOps,
    decisions_ops: DecisionsOps,
    workspace_id: Id,
    guest: Arc<LoadedFaculty>,
}

impl PostureFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let (policy_source, scan_source, decisions_source) = storage
            .with_store(|store, signer, _| {
                let policy_source: Collection<SimpleArchive> = store
                    .collection("posture-policy", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                let scan_source: Collection<SimpleArchive> = store
                    .collection("posture-scan", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                let decisions_source: Collection<SimpleArchive> = store
                    .collection("decisions", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok((policy_source, scan_source, decisions_source))
            })
            .unwrap();

        let scoped = storage.with_collections(BTreeMap::from([
            (POLICY, policy_source.into()),
            (SCAN, scan_source.into()),
            (DECISIONS, decisions_source.into()),
        ]));
        let hosted = hosted_mcp::Posture::with_storage(scoped.clone());
        let posture_ops = PostureOps::with_storage(scoped.clone());
        let decisions_ops = DecisionsOps::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xAC; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &POSTURE_IMAGE),
            &POSTURE_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: scoped,
            policy_source,
            scan_source,
            decisions_source,
            hosted,
            posture_ops,
            decisions_ops,
            workspace_id: genid().id,
            guest,
        }
    }

    fn commit_policy(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.policy_source, fragment)?;
                writer.ensure_downstream(self.policy_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_policy(&self, fragment: Fragment) {
        self.storage
            .with_store(|store, signer, _| {
                store
                    .commit(self.policy_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(())
            })
            .unwrap();
    }

    fn commit_scan(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.scan_source, fragment)?;
                writer.ensure_downstream(self.scan_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_scan(&self, fragment: Fragment) {
        self.storage
            .with_store(|store, signer, _| {
                store
                    .commit(self.scan_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(())
            })
            .unwrap();
    }

    fn policy_foundation_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot()?;
                let admitted = self.policy_source.admitted(&snap)?;
                Ok(admitted.len())
            })
            .unwrap()
    }

    fn call_guest_roles(
        &self,
        symbol: &str,
        read_roles: BTreeSet<Id>,
        write_roles: BTreeSet<Id>,
        args: &Value,
    ) -> Result<Rendered> {
        let mut routes = BTreeMap::new();
        if read_roles.contains(&POLICY) {
            routes.insert(POLICY, self.policy_source.into());
        }
        if read_roles.contains(&SCAN) {
            routes.insert(SCAN, self.scan_source.into());
        }
        if read_roles.contains(&DECISIONS) {
            routes.insert(DECISIONS, self.decisions_source.into());
        }
        let host = ScopedWorkspaceHost {
            workspace_id: self.workspace_id,
            allowed_roles: read_roles,
            allowed_write_roles: write_roles,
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

    fn call_guest(&self, symbol: &str, writable: bool, args: &Value) -> Result<Rendered> {
        self.call_guest_roles(
            symbol,
            BTreeSet::from([POLICY, SCAN, DECISIONS]),
            if writable {
                BTreeSet::from([POLICY])
            } else {
                BTreeSet::new()
            },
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
}

#[test]
fn posture_guest_vocab_lifecycle_and_divergence_match_hosted_byte_for_byte() {
    let fx = PostureFixture::new();

    // 1. Empty vocab_list parity.
    assert_eq!(
        fx.call_guest(SYM_VOCAB_LIST, false, &json!({})).unwrap(),
        fx.call_hosted("posture_vocab_list", &json!({})).unwrap()
    );

    // 2. Releasing a never-protected term refuses on both guest and hosted.
    let rel_missing = json!({"term": "secret-word", "channel": "pub-chan"});
    assert!(fx.call_guest(SYM_VOCAB_RELEASE, true, &rel_missing).is_err());
    assert!(fx.call_hosted("posture_vocab_release", &rel_missing).is_err());

    // 3. Protect term with canonicalization + rationale, then idempotent repeat (0 new foundations).
    let add1 = fx
        .call_guest(
            SYM_VOCAB_ADD,
            true,
            &json!({"term": "  AlphaTerm ", "channel": " Pub-Chan ", "why": "internal codename"}),
        )
        .unwrap();
    assert!(add1.text.starts_with(r#"protecting "alphaterm" on channel "pub-chan"  (state "#));
    assert!(add1.text.ends_with(", superseding 0)\n"));

    let before_dup = fx.policy_foundation_count();
    let dup_args = json!({"term": "alphaterm", "channel": "pub-chan"});
    assert_eq!(
        fx.call_guest(SYM_VOCAB_ADD, true, &dup_args).unwrap(),
        fx.call_hosted("posture_vocab_add", &dup_args).unwrap()
    );
    assert_eq!(fx.policy_foundation_count(), before_dup);

    // Protect a second term on another channel.
    fx.call_guest(
        SYM_VOCAB_ADD,
        true,
        &json!({"term": "betaterm", "channel": "other-chan"}),
    )
    .unwrap();

    // 4. Release `alphaterm`, verify idempotent repeat (0 new foundations), check vocab_list parity.
    let rel1 = fx
        .call_guest(
            SYM_VOCAB_RELEASE,
            true,
            &json!({"term": "alphaterm", "channel": "pub-chan", "why": "now public"}),
        )
        .unwrap();
    assert!(rel1.text.starts_with(r#"released "alphaterm" on channel "pub-chan"  (state "#));
    assert!(rel1.text.ends_with(", superseding 1)\n"));

    let before_rel_dup = fx.policy_foundation_count();
    let rel_dup_args = json!({"term": "alphaterm", "channel": "pub-chan"});
    assert_eq!(
        fx.call_guest(SYM_VOCAB_RELEASE, true, &rel_dup_args).unwrap(),
        fx.call_hosted("posture_vocab_release", &rel_dup_args).unwrap()
    );
    assert_eq!(fx.policy_foundation_count(), before_rel_dup);

    assert_eq!(
        fx.call_guest(SYM_VOCAB_LIST, false, &json!({})).unwrap(),
        fx.call_hosted("posture_vocab_list", &json!({})).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_VOCAB_LIST, false, &json!({"channel": "PUB-CHAN"}))
            .unwrap(),
        fx.call_hosted("posture_vocab_list", &json!({"channel": "PUB-CHAN"}))
            .unwrap()
    );

    // 5. Re-protect `alphaterm` (supersedes released head -> superseding 1).
    let readd = fx
        .call_guest(
            SYM_VOCAB_ADD,
            true,
            &json!({"term": "alphaterm", "channel": "pub-chan", "why": "re-protected"}),
        )
        .unwrap();
    assert!(readd.text.ends_with(", superseding 1)\n"));
    assert_eq!(
        fx.call_guest(SYM_VOCAB_LIST, false, &json!({})).unwrap(),
        fx.call_hosted("posture_vocab_list", &json!({})).unwrap()
    );

    // 6. Divergent register heads: inject a second unsuperseded `KIND_TERM` state for `alphaterm`.
    let mut div_frag = Fragment::empty();
    let chan_name = div_frag.put("pub-chan".to_owned());
    let chan_entity = entity! {
        metadata::tag: KIND_CHANNEL,
        posture_attrs::channel_name: chan_name,
    };
    let chan_id = chan_entity.root().unwrap();
    let term_h = div_frag.put("alphaterm".to_owned());
    let why_h = div_frag.put("pre-register concurrent head".to_owned());
    // Role-less legacy protected term state creates a distinct concurrent head.
    div_frag += entity! {
        metadata::tag: KIND_TERM,
        posture_attrs::in_channel: chan_id,
        posture_attrs::term: term_h,
        posture_attrs::why: why_h,
    };
    fx.commit_policy(div_frag);

    let g_div_err = fx
        .call_guest(SYM_VOCAB_LIST, false, &json!({"channel": "pub-chan"}))
        .unwrap_err();
    let h_div_err = fx
        .call_hosted("posture_vocab_list", &json!({"channel": "pub-chan"}))
        .unwrap_err();
    assert!(format!("{g_div_err:#}").contains("1 term register(s) have several heads"));
    assert!(format!("{h_div_err:#}").contains("1 term register(s) have several heads"));

    // One `vocab_release` supersedes BOTH heads (`superseding 2`) and heals the register!
    let heal = fx
        .call_guest(
            SYM_VOCAB_RELEASE,
            true,
            &json!({"term": "alphaterm", "channel": "pub-chan", "why": "reconciled"}),
        )
        .unwrap();
    assert!(heal.text.ends_with(", superseding 2)\n"), "{}", heal.text);
    assert_eq!(
        fx.call_guest(SYM_VOCAB_LIST, false, &json!({"channel": "pub-chan"}))
            .unwrap(),
        fx.call_hosted("posture_vocab_list", &json!({"channel": "pub-chan"}))
            .unwrap()
    );
}

#[test]
fn posture_guest_scans_coverage_list_and_decisions_settlement_match_hosted_byte_for_byte() {
    let fx = PostureFixture::new();

    // 1. Empty scan / coverage / list parity.
    assert_eq!(
        fx.call_guest(SYM_SCANS, false, &json!({})).unwrap(),
        fx.call_hosted("posture_scans", &json!({})).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_COVERAGE, false, &json!({})).unwrap(),
        fx.call_hosted("posture_coverage", &json!({})).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_LIST, false, &json!({})).unwrap(),
        fx.call_hosted("posture_list", &json!({})).unwrap()
    );

    // 2. Run a real hosted `PostureOps::scan` with a text document (email finding) + unsupported binary.
    let report = fx
        .posture_ops
        .scan(
            "unit-corpus",
            &[
                DocumentInput {
                    name: "notes.txt",
                    bytes: b"contact alice@example.com or bob@example.org for details\n",
                },
                DocumentInput {
                    name: "blob.bin",
                    bytes: &[0x00, 0xFF, 0x01, 0x02],
                },
            ],
            false,
        )
        .unwrap();
    let scan1_id = format!("{:x}", report.scan_id.unwrap());

    // 3. Commit a second scan containing:
    //    - an `UNSAFE_ATTRIBUTE_ID` sighting (needs justified `context` in Decisions!)
    //    - a content-located sighting with a `KIND_LEGACY_BRIDGE` to a legacy occurrence ID
    //    - a persisted `KIND_OMISSION`
    let t_later = (
        4_100_000_000_i128 * 1_000_000_000,
        4_100_000_000_i128 * 1_000_000_000,
    )
        .try_to_inline()
        .unwrap();
    let mut scan2_frag = Fragment::empty();
    let target2 = scan2_frag.put("git:repo".to_owned());
    let carrier_hex = scan2_frag.put("deadbeef".to_owned());
    let unsafe_ev = scan2_frag.put("abc1234:src/lib.rs:10".to_owned());
    let unsafe_val = scan2_frag.put(r#""AA" unsafe as pin: GenId;"#.to_owned());
    let unsafe_finding = entity! {
        metadata::tag: KIND_FINDING,
        metadata::tag: modality::UNSAFE_ATTRIBUTE_ID,
        posture_attrs::carrier_kind: CARRIER_GIT_BLOB,
        posture_attrs::carrier: carrier_hex,
        posture_attrs::span_start: 10u64,
        posture_attrs::span_end: 40u64,
    };
    let unsafe_finding_id = unsafe_finding.root().unwrap();
    scan2_frag += unsafe_finding;
    let unsafe_sighting = entity! {
        metadata::tag: KIND_SIGHTING,
        posture_attrs::sighting_of: unsafe_finding_id,
        posture_attrs::evidence: unsafe_ev,
        posture_attrs::value: unsafe_val,
    };
    let unsafe_sighting_id = unsafe_sighting.root().unwrap();
    scan2_frag += unsafe_sighting;

    let bridged_ev = scan2_frag.put("abc1234:src/lib.rs:20".to_owned());
    let bridged_val = scan2_frag.put("legacy-term".to_owned());
    let bridged_finding = entity! {
        metadata::tag: KIND_FINDING,
        metadata::tag: modality::PROTECTED_TERM,
        posture_attrs::carrier_kind: CARRIER_GIT_BLOB,
        posture_attrs::carrier: carrier_hex,
        posture_attrs::span_start: 50u64,
        posture_attrs::span_end: 61u64,
    };
    let bridged_finding_id = bridged_finding.root().unwrap();
    scan2_frag += bridged_finding;
    let bridged_sighting = entity! {
        metadata::tag: KIND_SIGHTING,
        posture_attrs::sighting_of: bridged_finding_id,
        posture_attrs::evidence: bridged_ev,
        posture_attrs::value: bridged_val,
    };
    let bridged_sighting_id = bridged_sighting.root().unwrap();
    scan2_frag += bridged_sighting;

    let legacy_occ_id = genid().id;
    scan2_frag += entity! {
        metadata::tag: KIND_LEGACY_BRIDGE,
        posture_attrs::sighting_of: bridged_finding_id,
        posture_attrs::occurrence: legacy_occ_id,
    };

    let om_path = scan2_frag.put("vendor/big.dat".to_owned());
    let om_detail = scan2_frag.put("skipped over size limit".to_owned());
    let omission = entity! {
        metadata::tag: KIND_OMISSION,
        posture_attrs::path: om_path,
        posture_attrs::detail: om_detail,
    };
    let omission_id = omission.root().unwrap();
    scan2_frag += omission;

    let scan2 = entity! {
        metadata::tag: KIND_SCAN,
        posture_attrs::target: target2,
        metadata::created_at: t_later,
        posture_attrs::checked: modality::PROTECTED_TERM,
        posture_attrs::checked: modality::UNSAFE_ATTRIBUTE_ID,
        posture_attrs::unchecked: modality::SEMANTIC,
        posture_attrs::scan_sighting: unsafe_sighting_id,
        posture_attrs::scan_sighting: bridged_sighting_id,
        posture_attrs::scan_omission: omission_id,
    };
    let scan2_id = format!("{:x}", scan2.root().unwrap());
    scan2_frag += scan2;
    fx.commit_scan(scan2_frag);

    // 4. `posture_scans` and `posture_coverage` parity (default newest + explicit scan1 & scan2).
    assert_eq!(
        fx.call_guest(SYM_SCANS, false, &json!({})).unwrap(),
        fx.call_hosted("posture_scans", &json!({})).unwrap()
    );
    for args in [
        json!({}),
        json!({"scan": scan1_id}),
        json!({"scan": scan2_id}),
    ] {
        assert_eq!(
            fx.call_guest(SYM_COVERAGE, false, &args).unwrap(),
            fx.call_hosted("posture_coverage", &args).unwrap(),
            "posture_coverage mismatch for {args}"
        );
    }

    // 5. `posture_list` before any Decisions clearance.
    for args in [
        json!({}),
        json!({"scan": scan1_id, "examples": 1}),
        json!({"scan": scan2_id, "examples": 0}),
        json!({"include_resolved": true}),
    ] {
        assert_eq!(
            fx.call_guest(SYM_LIST, false, &args).unwrap(),
            fx.call_hosted("posture_list", &args).unwrap(),
            "posture_list mismatch for {args}"
        );
    }

    // 6. Decisions settlement tests:
    //    (a) Clear `legacy_occ_id` via RESULT_BENIGN -> hides `bridged_finding_id` via KIND_LEGACY_BRIDGE!
    let d_bridge = fx
        .decisions_ops
        .propose("Bridge clearance", None, Some(legacy_occ_id))
        .unwrap();
    fx.decisions_ops
        .resolve(
            &format!("{:x}", d_bridge.decision),
            "ordinary benign clearance",
            Some(RESULT_BENIGN),
            true,
        )
        .unwrap();

    //    (b) Clear `unsafe_finding_id` WITHOUT context -> MUST NOT hide `UNSAFE_ATTRIBUTE_ID`!
    let d_unsafe_nocontext = fx
        .decisions_ops
        .propose("No context clearance", None, Some(unsafe_finding_id))
        .unwrap();
    fx.decisions_ops
        .resolve(
            &format!("{:x}", d_unsafe_nocontext.decision),
            "missing justification",
            Some(RESULT_BENIGN),
            true,
        )
        .unwrap();

    assert_eq!(
        fx.call_guest(SYM_LIST, false, &json!({"scan": scan2_id}))
            .unwrap(),
        fx.call_hosted("posture_list", &json!({"scan": scan2_id}))
            .unwrap()
    );
    let after_nocontext = fx
        .call_guest(SYM_LIST, false, &json!({"scan": scan2_id}))
        .unwrap();
    assert!(after_nocontext.text.contains("1 finding(s) hidden"));
    assert!(after_nocontext.text.contains("unsafe-attribute-id"));

    //    (c) Add a second decision for `unsafe_finding_id` WITH nonempty context -> NOW hides it too!
    let d_unsafe_justified = fx
        .decisions_ops
        .propose(
            "Justified pin",
            Some("Mirrors published legacy schema ID"),
            Some(unsafe_finding_id),
        )
        .unwrap();
    fx.decisions_ops
        .resolve(
            &format!("{:x}", d_unsafe_justified.decision),
            "justified legacy pin",
            Some(RESULT_BENIGN),
            true,
        )
        .unwrap();

    let after_both = fx
        .call_guest(SYM_LIST, false, &json!({"scan": scan2_id}))
        .unwrap();
    assert_eq!(
        after_both,
        fx.call_hosted("posture_list", &json!({"scan": scan2_id}))
            .unwrap()
    );
    assert!(after_both.text.contains("2 finding(s) hidden"));
    assert!(after_both.text.contains("no findings for that scan"));
    assert_eq!(
        fx.call_guest(
            SYM_LIST,
            false,
            &json!({"scan": scan2_id, "include_resolved": true})
        )
        .unwrap(),
        fx.call_hosted(
            "posture_list",
            &json!({"scan": scan2_id, "include_resolved": true})
        )
        .unwrap()
    );
}

#[test]
fn posture_guest_partial_cover_strict_vocab_writes_and_invalid_arguments() {
    let fx = PostureFixture::new();

    // Seed one visible term, then raw-commit an unindexed policy foundation.
    fx.call_guest(
        SYM_VOCAB_ADD,
        true,
        &json!({"term": "visible-term", "channel": "pub"}),
    )
    .unwrap();
    let mut raw_pol = Fragment::empty();
    let cname = raw_pol.put("hidden-chan".to_owned());
    raw_pol += entity! {
        metadata::tag: KIND_CHANNEL,
        posture_attrs::channel_name: cname,
    };
    fx.raw_commit_policy(raw_pol);

    // Strict vocab writes REFUSE under partial policy cover with 0 foundations appended!
    let before = fx.policy_foundation_count();
    let add_err = fx
        .call_guest(
            SYM_VOCAB_ADD,
            true,
            &json!({"term": "new-term", "channel": "pub"}),
        )
        .unwrap_err();
    assert!(
        format!("{add_err:#}").contains("cannot read 1 selected foundation"),
        "{add_err:#}"
    );
    let rel_err = fx
        .call_guest(
            SYM_VOCAB_RELEASE,
            true,
            &json!({"term": "visible-term", "channel": "pub"}),
        )
        .unwrap_err();
    assert!(
        format!("{rel_err:#}").contains("cannot read 1 selected foundation"),
        "{rel_err:#}"
    );
    assert_eq!(fx.policy_foundation_count(), before);

    // Tolerant `vocab_list` succeeds over resident state and emits unread-foundation note!
    let vlist = fx.call_guest(SYM_VOCAB_LIST, false, &json!({})).unwrap();
    assert!(vlist.text.contains("visible-term"));
    assert!(vlist.notes.iter().any(|n| n.contains("could not be loaded")));

    // Raw-commit an unindexed scan foundation -> scans/coverage/list stay tolerant with note!
    let mut raw_scan = Fragment::empty();
    let target = raw_scan.put("unindexed-target".to_owned());
    let now_p = faculties::clock::point_now().unwrap();
    raw_scan += entity! {
        metadata::tag: KIND_SCAN,
        posture_attrs::target: target,
        metadata::created_at: now_p,
    };
    fx.raw_commit_scan(raw_scan);

    let scans_partial = fx.call_guest(SYM_SCANS, false, &json!({})).unwrap();
    assert!(scans_partial.text.contains("no scans recorded"));
    assert!(scans_partial
        .notes
        .iter()
        .any(|n| n.contains("could not be loaded")));

    // Invalid arguments & missing roles.
    assert!(fx
        .call_guest(SYM_LIST, false, &json!({"scan": "not-hex"}))
        .is_err());
    assert!(fx
        .call_guest(
            SYM_LIST,
            false,
            &json!({"scan": format!("{:x}", genid().id)})
        )
        .is_err());
    assert!(fx
        .call_guest(SYM_LIST, false, &json!({"examples": -1}))
        .is_err());
    assert!(fx
        .call_guest(SYM_SCANS, false, &json!({"extra": 1}))
        .is_err());
    assert!(fx
        .call_guest(
            SYM_VOCAB_ADD,
            true,
            &json!({"term": "   ", "channel": "pub"})
        )
        .is_err());
    assert!(fx
        .call_guest_roles(SYM_SCANS, BTreeSet::new(), BTreeSet::new(), &json!({}))
        .is_err());
}

#[test]
fn posture_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = PostureFixture::new();

    let rust_tc = RustToolchain::discover().unwrap();
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("posture-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let posture_src_dir = guests_dir.join("posture/src");
    let schemas_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let lib_src = std::fs::read_to_string(posture_src_dir.join("lib.rs"))
        .unwrap()
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/posture.rs"]"#,
            r#"#[path = "posture_schema.rs"]"#,
        )
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/decide.rs"]"#,
            r#"#[path = "decisions_schema.rs"]"#,
        );
    let posture_schema_src = std::fs::read_to_string(schemas_dir.join("posture.rs")).unwrap();
    let decisions_schema_src = std::fs::read_to_string(schemas_dir.join("decide.rs")).unwrap();

    let (h_lib, h_posture, h_decisions) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_posture: Inline<Handle<UTF8String>> = store
                .put(posture_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_decisions: Inline<Handle<UTF8String>> = store
                .put(decisions_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_posture, h_decisions))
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
                path: "posture_schema.rs",
                blob_handle: h_posture,
            },
            RustSourceFile {
                path: "decisions_schema.rs",
                blob_handle: h_decisions,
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
            ("lib.rs", lib_src),
            ("posture_schema.rs", posture_schema_src),
            ("decisions_schema.rs", decisions_schema_src),
        ],
        scratch.path(),
    )
    .expect("compile posture guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    // Exercise all 6 tools on the kit-compiled guest against hosted.
    let added = fx
        .call_guest(
            SYM_VOCAB_ADD,
            true,
            &json!({"term": "kit-term", "channel": "kit-chan", "why": "kit test"}),
        )
        .unwrap();
    assert!(added.text.starts_with(r#"protecting "kit-term""#));
    assert_eq!(
        fx.call_guest(SYM_VOCAB_LIST, false, &json!({})).unwrap(),
        fx.call_hosted("posture_vocab_list", &json!({})).unwrap()
    );
    let released = fx
        .call_guest(
            SYM_VOCAB_RELEASE,
            true,
            &json!({"term": "kit-term", "channel": "kit-chan"}),
        )
        .unwrap();
    assert!(released.text.starts_with(r#"released "kit-term""#));
    assert_eq!(
        fx.call_guest(SYM_SCANS, false, &json!({})).unwrap(),
        fx.call_hosted("posture_scans", &json!({})).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_COVERAGE, false, &json!({})).unwrap(),
        fx.call_hosted("posture_coverage", &json!({})).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_LIST, false, &json!({})).unwrap(),
        fx.call_hosted("posture_list", &json!({})).unwrap()
    );
}
