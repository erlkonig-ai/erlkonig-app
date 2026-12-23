//! Pure-pile LinkedIn identity-resolution tools (`linkedin_review`,
//! `linkedin_resolve`) as a native Rust guest (`guests/linkedin`), verified
//! byte-for-byte against hosted `faculties::linkedin::mcp::LinkedIn`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::linkedin::mcp as hosted_mcp;
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::relations::{self as relations_model, ProfileInput};
use faculties::schemas::relations::{DEFAULT_SCOPE_ID as RELATIONS, KIND_PERSON_ID};
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::{SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::{genid, ExclusiveId, Fragment, Id, Inline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_REVIEW: &str = "erlkonig_linkedin_review";
const SYM_RESOLVE: &str = "erlkonig_linkedin_resolve";

const ALL_SYMBOLS: [&str; 2] = [SYM_REVIEW, SYM_RESOLVE];

static LINKEDIN_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-linkedin-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-linkedin-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_linkedin_guest.dylib"
    } else {
        "liberlkonig_linkedin_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct LinkedInFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    relations_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::LinkedIn,
    guest_host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

impl LinkedInFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let relations_source: Collection<SimpleArchive> = storage
            .with_store(|store, signer, _| {
                let r = store
                    .collection("linkedin-relations", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(r)
            })
            .unwrap();

        let scoped =
            storage.with_collections(BTreeMap::from([(RELATIONS, relations_source.into())]));
        let hosted = hosted_mcp::LinkedIn::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xF1; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &LINKEDIN_IMAGE),
            &LINKEDIN_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: scoped.clone(),
            relations_source,
            hosted,
            guest_host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([RELATIONS]),
                allowed_write_roles: BTreeSet::from([RELATIONS]),
                scoped_storage: scoped,
            },
            guest,
        }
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

    fn raw_commit_relations(&self, fragment: Fragment) -> String {
        self.storage
            .with_store(|store, signer, _| {
                let handle = store
                    .commit(self.relations_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(hex::encode(handle.data().raw))
            })
            .unwrap()
    }

    fn relations_foundation_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot().map_err(|e| anyhow!("{e:?}"))?;
                let admitted = self
                    .relations_source
                    .admitted(&snap)
                    .map_err(|e| anyhow!("{e:?}"))?;
                Ok(admitted.len())
            })
            .unwrap()
    }

    fn add_person(&self, input: ProfileInput) -> Id {
        let anchor = genid().id;
        let mut frag = entity! { ExclusiveId::force_ref(&anchor) @ metadata::tag: &KIND_PERSON_ID };
        frag += relations_model::profile_fragment(anchor, input, &[]).unwrap();
        frag += relations_model::lifecycle_fragment(anchor, false, &[]);
        self.commit_relations(frag);
        anchor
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
                other => panic!("unexpected hosted LinkedIn output part: {other:?}"),
            }
            Ok(())
        };
        self.hosted.call(
            tool,
            Bytes::from_source(serde_json::to_vec(args)?),
            &mut Out::new(&mut emit),
        )?;
        Ok(rendered)
    }

    fn call_guest_scoped(
        &self,
        symbol: &str,
        allowed_roles: BTreeSet<Id>,
        allowed_write_roles: BTreeSet<Id>,
        args: &Value,
    ) -> Result<Rendered> {
        let host = ScopedWorkspaceHost {
            workspace_id: self.guest_host.workspace_id,
            allowed_roles,
            allowed_write_roles,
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
                other => panic!("unexpected guest LinkedIn output part: {other:?}"),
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
        self.call_guest_scoped(
            symbol,
            self.guest_host.allowed_roles.clone(),
            self.guest_host.allowed_write_roles.clone(),
            args,
        )
    }

    fn assert_parity(&self, symbol: &str, hosted_tool: &str, args: &Value) -> Rendered {
        let hosted = self
            .call_hosted(hosted_tool, args)
            .unwrap_or_else(|e| panic!("hosted {hosted_tool} failed on {args}: {e:#}"));
        let guest = self
            .call_guest(symbol, args)
            .unwrap_or_else(|e| panic!("guest {symbol} failed on {args}: {e:#}"));
        assert_eq!(
            guest, hosted,
            "parity mismatch for {hosted_tool}({args}):\n--- guest ---\n{}\n--- hosted ---\n{}",
            guest.text, hosted.text
        );
        guest
    }
}

#[test]
fn linkedin_guest_review_and_resolve_match_hosted_byte_for_byte() {
    let fx = LinkedInFixture::new();

    // Empty review matches hosted byte-for-byte.
    let empty = fx.assert_parity(SYM_REVIEW, "linkedin_review", &json!({}));
    assert_eq!(empty.text, "No open review candidates. 🎉\n");

    // Seed three same-label / alias people:
    //  - p1 ("Jane Doe", position, company, two emails, two URLs)
    //  - p2 ("jane doe", alias "J.D.", different company)
    //  - p3 ("Janet", alias "Jane Doe") -> alias collision with p1 and p2!
    let p1 = fx.add_person(ProfileInput {
        label: "Jane Doe".into(),
        position: Some("Engineer".into()),
        company: Some("Acme Corp".into()),
        emails: vec!["z@acme.example".into(), "a@acme.example".into()],
        profile_urls: vec![
            "https://linkedin.com/in/jane-2".into(),
            "https://linkedin.com/in/jane-1".into(),
        ],
        ..Default::default()
    });
    let p2 = fx.add_person(ProfileInput {
        label: "jane doe".into(),
        aliases: vec!["J.D.".into()],
        company: Some("Beta GmbH".into()),
        ..Default::default()
    });
    let p3 = fx.add_person(ProfileInput {
        label: "Janet".into(),
        aliases: vec!["Jane Doe".into()],
        ..Default::default()
    });

    // Review with default limit, limit=1, and limit=0 (must keep total count + `(+3 more; raise limit)`!).
    let rev_all = fx.assert_parity(SYM_REVIEW, "linkedin_review", &json!({}));
    assert!(rev_all.text.contains("3 open review candidate(s):"));
    assert!(rev_all.text.contains("position: Engineer"));
    assert!(rev_all.text.contains("company:  Acme Corp"));

    let rev_one = fx.assert_parity(SYM_REVIEW, "linkedin_review", &json!({"limit": 1}));
    assert!(rev_one.text.contains("(+2 more; raise limit)"));

    let rev_zero = fx.assert_parity(SYM_REVIEW, "linkedin_review", &json!({"limit": 0}));
    assert!(rev_zero.text.contains("3 open review candidate(s):"));
    assert!(rev_zero.text.contains("(+3 more; raise limit)"));

    // Resolve (p2, p1) as same=true via guest (testing reversed order preservation & prefix lookup!).
    let p2_pfx = format!("{p2:x}")[..8].to_owned();
    let p1_pfx = format!("{p1:x}")[..8].to_owned();
    let res1 = fx
        .call_guest(
            SYM_RESOLVE,
            &json!({"first": p2_pfx, "second": p1_pfx, "same": true}),
        )
        .unwrap();
    assert!(res1
        .text
        .starts_with(&format!("Recorded same_as: {p2:x} ↔ {p1:x} (")));

    // Repeat with same=true -> idempotent zero-commit no-op matching hosted byte-for-byte!
    let before_repeat = fx.relations_foundation_count();
    let repeat = fx.assert_parity(
        SYM_RESOLVE,
        "linkedin_resolve",
        &json!({"first": format!("{p1:x}"), "second": format!("{p2:x}"), "same": true}),
    );
    assert!(repeat
        .text
        .starts_with("Identity verdict is already settled at "));
    assert_eq!(fx.relations_foundation_count(), before_repeat);

    // Remaining review candidates drop from 3 to 2 ((p1,p3) and (p2,p3)); matches hosted!
    let rev_after_same = fx.assert_parity(SYM_REVIEW, "linkedin_review", &json!({}));
    assert!(rev_after_same.text.contains("2 open review candidate(s):"));

    // Create a direct mixed fork on (p1, p3) -> MUST still appear in `linkedin_review`,
    // and resolving it supersedes BOTH fork heads!
    fx.commit_relations(relations_model::identity_verdict_fragment(p1, p3, true, &[]).unwrap());
    fx.commit_relations(relations_model::identity_verdict_fragment(p1, p3, false, &[]).unwrap());
    let rev_mixed = fx.assert_parity(SYM_REVIEW, "linkedin_review", &json!({}));
    assert!(rev_mixed.text.contains("1 open review candidate(s):"));

    let res_reconcile = fx
        .call_guest(
            SYM_RESOLVE,
            &json!({"first": format!("{p1:x}"), "second": format!("{p3:x}"), "same": false}),
        )
        .unwrap();
    assert!(res_reconcile
        .text
        .starts_with(&format!("Recorded distinct_from: {p1:x} ↔ {p3:x} (")));

    // Now p1==p2 and p1!=p3 lifts distinctness to (p2, p3) too -> zero open candidates!
    let rev_done = fx.assert_parity(SYM_REVIEW, "linkedin_review", &json!({}));
    assert_eq!(rev_done.text, "No open review candidates. 🎉\n");
}

#[test]
fn linkedin_guest_partial_cover_refusals_and_read_only_pin() {
    let fx = LinkedInFixture::new();
    let p1 = fx.add_person(ProfileInput {
        label: "Same Name".into(),
        ..Default::default()
    });
    let p2 = fx.add_person(ProfileInput {
        label: "Same Name".into(),
        ..Default::default()
    });

    // Read-only invocation refuses `linkedin_resolve` with zero writes.
    let before = fx.relations_foundation_count();
    assert!(fx
        .call_guest_scoped(
            SYM_RESOLVE,
            BTreeSet::from([RELATIONS]),
            BTreeSet::new(),
            &json!({"first": format!("{p1:x}"), "second": format!("{p2:x}"), "same": true}),
        )
        .is_err());
    assert_eq!(fx.relations_foundation_count(), before);

    // Invalid arguments: non-hex id, same person twice, unknown id, negative limit, unknown arg, missing role.
    assert!(fx.call_guest(SYM_REVIEW, &json!({"limit": -1})).is_err());
    assert!(fx.call_guest(SYM_REVIEW, &json!({"extra": 1})).is_err());
    assert!(fx
        .call_guest(
            SYM_RESOLVE,
            &json!({"first": "not-hex!", "second": format!("{p2:x}"), "same": true}),
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_RESOLVE,
            &json!({"first": format!("{p1:x}"), "second": format!("{p1:x}"), "same": true}),
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_RESOLVE,
            &json!({"first": "deadbeef", "second": format!("{p2:x}"), "same": true}),
        )
        .is_err());
    assert!(fx
        .call_guest_scoped(SYM_REVIEW, BTreeSet::new(), BTreeSet::new(), &json!({}))
        .is_err());

    // Partial cover: raw-commit an un-maintained foundation to Relations.
    // `linkedin_review` stays tolerant and surfaces unread notes;
    // strict `linkedin_resolve` refuses!
    let mut extra = Fragment::empty();
    let extra_name = extra.put("unmaintained-relations".to_owned());
    extra += entity! { metadata::name: extra_name };
    let unread_hash = fx.raw_commit_relations(extra);
    let prefix = &unread_hash[..12];

    let rev = fx.call_guest(SYM_REVIEW, &json!({})).unwrap();
    assert!(
        rev.notes.iter().any(|n| n.contains(prefix)),
        "expected unread note containing {prefix}, got {:?}",
        rev.notes
    );
    assert!(
        fx.call_guest(
            SYM_RESOLVE,
            &json!({"first": format!("{p1:x}"), "second": format!("{p2:x}"), "same": true}),
        )
        .is_err(),
        "strict linkedin_resolve must refuse partial Relations cover"
    );
}

#[test]
fn linkedin_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = LinkedInFixture::new();
    let p1 = fx.add_person(ProfileInput {
        label: "Kit Person".into(),
        ..Default::default()
    });
    let p2 = fx.add_person(ProfileInput {
        label: "Kit Person".into(),
        ..Default::default()
    });

    let rust_tc = RustToolchain::discover().unwrap();
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("linkedin-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let linkedin_src_dir = guests_dir.join("linkedin/src");
    let schemas_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let lib_src = std::fs::read_to_string(linkedin_src_dir.join("lib.rs"))
        .unwrap()
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/relations.rs"]"#,
            r#"#[path = "relations_schema.rs"]"#,
        );
    let relations_schema_src = std::fs::read_to_string(schemas_dir.join("relations.rs")).unwrap();

    let (h_lib, h_rel) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_rel: Inline<Handle<UTF8String>> = store
                .put(relations_schema_src.clone())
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
        &[
            ("lib.rs", lib_src),
            ("relations_schema.rs", relations_schema_src),
        ],
        scratch.path(),
    )
    .expect("compile linkedin guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    let rev = fx.call_guest(SYM_REVIEW, &json!({})).unwrap();
    assert!(rev.text.contains("1 open review candidate(s):"));
    let res = fx
        .call_guest(
            SYM_RESOLVE,
            &json!({"first": format!("{p1:x}"), "second": format!("{p2:x}"), "same": false}),
        )
        .unwrap();
    assert!(res
        .text
        .starts_with(&format!("Recorded distinct_from: {p1:x} ↔ {p2:x} (")));
}
