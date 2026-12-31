//! Relations faculty (all 27 MCP tools) as a native Rust guest (`guests/relations`),
//! verified byte-for-byte against hosted `faculties::relations::mcp::Relations`,
//! including profile/lifecycle/group/identity forks, settled same-person group
//! equivalence, organisations, ties, UTC calendar `when` parity, partial-cover
//! strict-vs-noted semantics (`OP_REQUIRE_COMPLETE`), missing-blob resilience
//! (`OP_TRY_GET_BLOB`), and compilation through the default `RustDepKit`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::relations::{self as host_relations, mcp as hosted_mcp};
use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS;
use faculties::storage::{FactView, Storage};
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::succinctarchive_union::{raw_to_rank9, simple_to_succinct};
use triblespace::core::collection::{
    private_policy, Collection, CollectionSnapshotExt, CollectionStoreExt,
};
use triblespace::core::repo::{SnapshotSource, StorageFlush};
use triblespace::prelude::blobencodings::SimpleArchive;
use triblespace::prelude::{genid, Fragment, Id};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_ADD: &str = "erlkonig_relations_add";
const SYM_SET: &str = "erlkonig_relations_set";
const SYM_RECONCILE: &str = "erlkonig_relations_reconcile";
const SYM_LIST: &str = "erlkonig_relations_list";
const SYM_SHOW: &str = "erlkonig_relations_show";
const SYM_RETIRE: &str = "erlkonig_relations_retire";
const SYM_UNRETIRE: &str = "erlkonig_relations_unretire";
const SYM_GROUP_CREATE: &str = "erlkonig_relations_group_create";
const SYM_GROUP_ADD: &str = "erlkonig_relations_group_add";
const SYM_GROUP_REMOVE: &str = "erlkonig_relations_group_remove";
const SYM_GROUP_RENAME: &str = "erlkonig_relations_group_rename";
const SYM_GROUP_COLONY: &str = "erlkonig_relations_group_colony";
const SYM_GROUP_RECONCILE: &str = "erlkonig_relations_group_reconcile";
const SYM_GROUP_LIST: &str = "erlkonig_relations_group_list";
const SYM_GROUP_SHOW: &str = "erlkonig_relations_group_show";
const SYM_IDENTITY_RESOLVE: &str = "erlkonig_relations_identity_resolve";
const SYM_IDENTITY_LIST: &str = "erlkonig_relations_identity_list";
const SYM_ORG_ADD: &str = "erlkonig_relations_org_add";
const SYM_ORG_SET: &str = "erlkonig_relations_org_set";
const SYM_ORG_LIST: &str = "erlkonig_relations_org_list";
const SYM_ORG_SHOW: &str = "erlkonig_relations_org_show";
const SYM_ORG_RETIRE: &str = "erlkonig_relations_org_retire";
const SYM_ORG_UNRETIRE: &str = "erlkonig_relations_org_unretire";
const SYM_TIE_ADD: &str = "erlkonig_relations_tie_add";
const SYM_TIE_END: &str = "erlkonig_relations_tie_end";
const SYM_TIE_CORRECT: &str = "erlkonig_relations_tie_correct";
const SYM_TIES: &str = "erlkonig_relations_ties";

const ALL_SYMBOLS: &[&str] = &[
    SYM_ADD,
    SYM_SET,
    SYM_RECONCILE,
    SYM_LIST,
    SYM_SHOW,
    SYM_RETIRE,
    SYM_UNRETIRE,
    SYM_GROUP_CREATE,
    SYM_GROUP_ADD,
    SYM_GROUP_REMOVE,
    SYM_GROUP_RENAME,
    SYM_GROUP_COLONY,
    SYM_GROUP_RECONCILE,
    SYM_GROUP_LIST,
    SYM_GROUP_SHOW,
    SYM_IDENTITY_RESOLVE,
    SYM_IDENTITY_LIST,
    SYM_ORG_ADD,
    SYM_ORG_SET,
    SYM_ORG_LIST,
    SYM_ORG_SHOW,
    SYM_ORG_RETIRE,
    SYM_ORG_UNRETIRE,
    SYM_TIE_ADD,
    SYM_TIE_END,
    SYM_TIE_CORRECT,
    SYM_TIES,
];

static RELATIONS_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-relations-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-relations-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_relations_guest.dylib"
    } else {
        "liberlkonig_relations_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct RelationsFixture {
    _dir: tempfile::TempDir,
    pile_path: PathBuf,
    storage: Storage,
    source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Relations,
    host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

impl RelationsFixture {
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
                    .collection("relations", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(source)
            })
            .unwrap();
        let scoped = storage
            .clone()
            .with_collections(BTreeMap::from([(RELATIONS, source.handle())]));
        let hosted = hosted_mcp::Relations::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0x55; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &RELATIONS_IMAGE),
            &RELATIONS_IMAGE,
        )
        .unwrap();
        Self {
            _dir: dir,
            pile_path,
            storage: scoped.clone(),
            source,
            hosted,
            host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([RELATIONS]),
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
                BTreeSet::from([RELATIONS])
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

fn parse_field<'a>(text: &'a str, prefix: &str) -> &'a str {
    text.lines()
        .find_map(|line| line.strip_prefix(prefix))
        .unwrap_or_else(|| panic!("missing prefix {prefix:?} in:\n{text}"))
        .trim()
}

#[test]
fn relations_guest_person_lifecycle_and_forks_match_hosted() {
    let fx = RelationsFixture::new();

    // Empty collection parity (including limit=0).
    for args in [json!({}), json!({"limit": 0})] {
        assert_eq!(
            fx.call_guest(SYM_LIST, false, &args).unwrap(),
            fx.call_hosted("relations_list", &args).unwrap()
        );
        assert_eq!(
            fx.call_guest(SYM_ORG_LIST, false, &args).unwrap(),
            fx.call_hosted("relations_org_list", &args).unwrap()
        );
    }
    assert_eq!(
        fx.call_guest(SYM_GROUP_LIST, false, &json!({})).unwrap(),
        fx.call_hosted("relations_group_list", &json!({})).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_IDENTITY_LIST, false, &json!({})).unwrap(),
        fx.call_hosted("relations_identity_list", &json!({})).unwrap()
    );

    // Add Ada with explicit ID and every profile field, including verbatim multiline note.
    let ada_id = genid().id;
    let ada_hex = format!("{ada_id:x}");
    let added = fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({
                "label": "Ada",
                "id": ada_hex,
                "sources": ["manual", "summit"],
                "profile": {
                    "aliases": ["Countess", "Lovelace"],
                    "affinities": ["engineer", "zooid"],
                    "first_name": "Augusta",
                    "last_name": "King",
                    "display_name": "Ada Lovelace",
                    "note": "  line 1\nline 2  ",
                    "teams_user_ids": ["teams-ada"],
                    "emails": ["ada@example.test"],
                    "phones": ["+49-421-000"],
                    "company": "Analytical Engines",
                    "position": "Architect",
                    "profile_urls": ["https://example.test/ada"]
                }
            }),
        )
        .unwrap();
    assert_eq!(parse_field(&added.text, "person: "), ada_hex);

    // Parity on show & list across all filters.
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"person": "countess"}))
            .unwrap(),
        fx.call_hosted("relations_show", &json!({"person": "countess"}))
            .unwrap()
    );
    for filter in ["active", "all", "retired"] {
        assert_eq!(
            fx.call_guest(SYM_LIST, false, &json!({"filter": filter, "limit": 10}))
                .unwrap(),
            fx.call_hosted("relations_list", &json!({"filter": filter, "limit": 10}))
                .unwrap()
        );
    }

    // Set: replace array with empty [], clear scalar, preserve untouched fields, add provenance.
    let updated = fx
        .call_guest(
            SYM_SET,
            true,
            &json!({
                "person": "Ada",
                "sources": ["mail"],
                "patch": {
                    "aliases": [],
                    "company": "Engines GmbH",
                    "clear": ["position"]
                }
            }),
        )
        .unwrap();
    assert!(updated.text.contains("profile: "));
    assert!(updated.text.contains(&format!("Added provenance for {ada_hex}.")));
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"person": ada_hex}))
            .unwrap(),
        fx.call_hosted("relations_show", &json!({"person": ada_hex}))
            .unwrap()
    );

    // No-op set and provenance-only set.
    let noop = fx
        .call_guest(SYM_SET, true, &json!({"person": "Ada", "patch": {}}))
        .unwrap();
    assert_eq!(noop.text, format!("No profile change for {ada_hex}.\n"));

    let prov_only = fx
        .call_guest(
            SYM_SET,
            true,
            &json!({"person": "Ada", "sources": ["linkedin"]}),
        )
        .unwrap();
    assert_eq!(prov_only.text, format!("Added provenance for {ada_hex}.\n"));

    // Retire / repeat / unretire / repeat.
    let r1 = fx.call_guest(SYM_RETIRE, true, &json!({"person": "Ada"})).unwrap();
    assert!(r1.text.starts_with(&format!("retired: {ada_hex} (")));
    let r2 = fx.call_guest(SYM_RETIRE, true, &json!({"person": "Ada"})).unwrap();
    assert_eq!(r2.text, format!("{ada_hex} is already retired.\n"));
    for filter in ["active", "all", "retired"] {
        assert_eq!(
            fx.call_guest(SYM_LIST, false, &json!({"filter": filter}))
                .unwrap(),
            fx.call_hosted("relations_list", &json!({"filter": filter}))
                .unwrap()
        );
    }
    let u1 = fx.call_guest(SYM_UNRETIRE, true, &json!({"person": "Ada"})).unwrap();
    assert!(u1.text.starts_with(&format!("active: {ada_hex} (")));
    let u2 = fx.call_guest(SYM_UNRETIRE, true, &json!({"person": "Ada"})).unwrap();
    assert_eq!(u2.text, format!("{ada_hex} is already active.\n"));

    // Create a genuine concurrent profile fork + lifecycle fork on a second person Bob.
    let bob_added = fx
        .call_guest(SYM_ADD, true, &json!({"label": "Bob"}))
        .unwrap();
    let bob_id = Id::from_hex(parse_field(&bob_added.text, "person: ")).unwrap();
    let bob_p0 = Id::from_hex(parse_field(&bob_added.text, "profile: ")).unwrap();
    let bob_l0 = Id::from_hex(parse_field(&bob_added.text, "lifecycle: ")).unwrap();

    let left = host_relations::profile_fragment(
        bob_id,
        host_relations::ProfileInput {
            label: "Bob Left".to_owned(),
            ..Default::default()
        },
        &[bob_p0],
    )
    .unwrap();
    let left_id = left.root().unwrap();
    let right = host_relations::profile_fragment(
        bob_id,
        host_relations::ProfileInput {
            label: "Bob Right".to_owned(),
            ..Default::default()
        },
        &[bob_p0],
    )
    .unwrap();
    fx.raw_commit(left);
    fx.raw_commit(right);
    fx.raw_commit(host_relations::lifecycle_fragment(bob_id, true, &[bob_l0]));
    fx.raw_commit(host_relations::lifecycle_fragment(bob_id, false, &[bob_l0]));
    fx.maintain();

    // Fork-visible list & show match hosted byte-for-byte.
    assert_eq!(
        fx.call_guest(SYM_LIST, false, &json!({"filter": "all"}))
            .unwrap(),
        fx.call_hosted("relations_list", &json!({"filter": "all"}))
            .unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"person": format!("{bob_id:x}")}))
            .unwrap(),
        fx.call_hosted("relations_show", &json!({"person": format!("{bob_id:x}")}))
            .unwrap()
    );

    // Set refuses forked profile; reconcile without base refuses when heads disagree.
    assert!(fx
        .call_guest(
            SYM_SET,
            true,
            &json!({"person": format!("{bob_id:x}"), "patch": {"company": "X"}})
        )
        .is_err());
    assert!(fx
        .call_guest(SYM_RECONCILE, true, &json!({"person": format!("{bob_id:x}")}))
        .is_err());

    // Reconcile with base prefix + patch succeeds, and repeat says already settled.
    let rec = fx
        .call_guest(
            SYM_RECONCILE,
            true,
            &json!({
                "person": format!("{bob_id:x}"),
                "base": &format!("{left_id:x}")[..8],
                "patch": {"company": "Merged Co"}
            }),
        )
        .unwrap();
    assert!(rec.text.starts_with("profile: 2 heads -> "));
    let rec2 = fx
        .call_guest(
            SYM_RECONCILE,
            true,
            &json!({"person": format!("{bob_id:x}")}),
        )
        .unwrap();
    assert!(rec2.text.contains("is already settled."));

    // Retire reconciles Bob's forked lifecycle too.
    let bob_ret = fx
        .call_guest(SYM_RETIRE, true, &json!({"person": format!("{bob_id:x}")}))
        .unwrap();
    assert!(bob_ret.text.starts_with(&format!("retired: {bob_id:x} (")));
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"person": format!("{bob_id:x}")}))
            .unwrap(),
        fx.call_hosted("relations_show", &json!({"person": format!("{bob_id:x}")}))
            .unwrap()
    );
}

#[test]
fn relations_guest_groups_colonies_and_identity_match_hosted() {
    let fx = RelationsFixture::new();
    let a = parse_field(
        &fx.call_guest(SYM_ADD, true, &json!({"label": "Alice"}))
            .unwrap()
            .text,
        "person: ",
    )
    .to_owned();
    let b = parse_field(
        &fx.call_guest(SYM_ADD, true, &json!({"label": "Alice Alt"}))
            .unwrap()
            .text,
        "person: ",
    )
    .to_owned();
    let c = parse_field(
        &fx.call_guest(SYM_ADD, true, &json!({"label": "Charlie"}))
            .unwrap()
            .text,
        "person: ",
    )
    .to_owned();
    let a_id = Id::from_hex(&a).unwrap();
    let b_id = Id::from_hex(&b).unwrap();
    let c_id = Id::from_hex(&c).unwrap();

    // Group create + duplicate refusal.
    let g = fx
        .call_guest(SYM_GROUP_CREATE, true, &json!({"name": "crew"}))
        .unwrap();
    let g_id = Id::from_hex(parse_field(&g.text, "group: ")).unwrap();
    assert!(fx
        .call_guest(SYM_GROUP_CREATE, true, &json!({"name": "CREW"}))
        .is_err());

    // Colony mark + repeat no-op.
    assert_eq!(
        fx.call_guest(SYM_GROUP_COLONY, true, &json!({"group": "crew"}))
            .unwrap()
            .text,
        format!("Group {g_id:x} is now a colony.\n")
    );
    assert_eq!(
        fx.call_guest(SYM_GROUP_COLONY, true, &json!({"group": "crew"}))
            .unwrap()
            .text,
        format!("Group {g_id:x} is already a colony.\n")
    );

    // Identity resolve: same-as, repeat settled.
    let id1 = fx
        .call_guest(
            SYM_IDENTITY_RESOLVE,
            true,
            &json!({"first": "Alice", "second": "Alice Alt", "same": true}),
        )
        .unwrap();
    assert!(id1.text.contains("same-as"));
    let id1_rep = fx
        .call_guest(
            SYM_IDENTITY_RESOLVE,
            true,
            &json!({"first": "Alice", "second": "Alice Alt", "same": true}),
        )
        .unwrap();
    assert!(id1_rep.text.contains("already settled"));

    // Group add/remove respect settled same-person equivalence.
    let ga1 = fx
        .call_guest(SYM_GROUP_ADD, true, &json!({"group": "crew", "person": "Alice"}))
        .unwrap();
    assert!(ga1.text.starts_with("snapshot: "));
    let ga2 = fx
        .call_guest(
            SYM_GROUP_ADD,
            true,
            &json!({"group": "crew", "person": "Alice Alt"}),
        )
        .unwrap();
    assert_eq!(ga2.text, format!("{b} is already represented in the group.\n"));

    let gr1 = fx
        .call_guest(
            SYM_GROUP_REMOVE,
            true,
            &json!({"group": "crew", "person": "Alice Alt"}),
        )
        .unwrap();
    assert!(gr1.text.starts_with("snapshot: "));
    let gr2 = fx
        .call_guest(
            SYM_GROUP_REMOVE,
            true,
            &json!({"group": "crew", "person": "Alice"}),
        )
        .unwrap();
    assert_eq!(gr2.text, format!("{a} is not represented in the group.\n"));

    // Group rename + no-op rename.
    let rn1 = fx
        .call_guest(SYM_GROUP_RENAME, true, &json!({"group": "crew", "name": "guild"}))
        .unwrap();
    assert!(rn1.text.starts_with("snapshot: "));
    let rn2 = fx
        .call_guest(SYM_GROUP_RENAME, true, &json!({"group": "guild", "name": "guild"}))
        .unwrap();
    assert_eq!(rn2.text, "Group is already named guild.\n");

    // Single-head group_reconcile parity.
    assert!(fx
        .call_guest(
            SYM_GROUP_RECONCILE,
            true,
            &json!({"group": "guild", "name": "other"})
        )
        .is_err());
    assert!(fx
        .call_guest(SYM_GROUP_RECONCILE, true, &json!({"group": "guild"}))
        .unwrap()
        .text
        .starts_with("Group is already settled at "));

    // Create a concurrent group fork with disjoint members and differing names.
    let snap_now = Id::from_hex(parse_field(
        &fx.call_guest(SYM_GROUP_SHOW, false, &json!({"group": "guild"}))
            .unwrap()
            .text,
        "snapshot: ",
    ))
    .unwrap();
    fx.raw_commit(
        host_relations::group_snapshot_fragment(g_id, "left-name", &[a_id], &[snap_now]).unwrap(),
    );
    fx.raw_commit(
        host_relations::group_snapshot_fragment(g_id, "right-name", &[c_id], &[snap_now]).unwrap(),
    );
    fx.maintain();

    assert_eq!(
        fx.call_guest(SYM_GROUP_LIST, false, &json!({})).unwrap(),
        fx.call_hosted("relations_group_list", &json!({})).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_GROUP_SHOW, false, &json!({"group": format!("{g_id:x}")}))
            .unwrap(),
        fx.call_hosted("relations_group_show", &json!({"group": format!("{g_id:x}")}))
            .unwrap()
    );

    // Group reconcile refuses without name when names disagree, succeeds with explicit name uniting {a, c}.
    assert!(fx
        .call_guest(SYM_GROUP_RECONCILE, true, &json!({"group": format!("{g_id:x}")}))
        .is_err());
    let greq = fx
        .call_guest(
            SYM_GROUP_RECONCILE,
            true,
            &json!({"group": format!("{g_id:x}"), "name": "guild"}),
        )
        .unwrap();
    assert!(greq.text.starts_with("group: 2 heads -> "));
    let shown = fx
        .call_guest(SYM_GROUP_SHOW, false, &json!({"group": "guild"}))
        .unwrap();
    assert_eq!(
        shown,
        fx.call_hosted("relations_group_show", &json!({"group": "guild"}))
            .unwrap()
    );
    assert!(shown.text.contains(&a) && shown.text.contains(&c));

    // Concurrent identity verdict fork on (b, c): list matches hosted, resolve collapses both heads.
    fx.raw_commit(host_relations::identity_verdict_fragment(b_id, c_id, true, &[]).unwrap());
    fx.raw_commit(host_relations::identity_verdict_fragment(b_id, c_id, false, &[]).unwrap());
    fx.maintain();
    assert_eq!(
        fx.call_guest(SYM_IDENTITY_LIST, false, &json!({})).unwrap(),
        fx.call_hosted("relations_identity_list", &json!({})).unwrap()
    );
    let resolved = fx
        .call_guest(
            SYM_IDENTITY_RESOLVE,
            true,
            &json!({"first": b, "second": c, "same": false}),
        )
        .unwrap();
    assert!(resolved.text.contains("distinct-from"));
    assert_eq!(
        fx.call_guest(SYM_IDENTITY_LIST, false, &json!({})).unwrap(),
        fx.call_hosted("relations_identity_list", &json!({})).unwrap()
    );
}

#[test]
fn relations_guest_orgs_ties_and_calendar_when_match_hosted() {
    let fx = RelationsFixture::new();
    fx.call_guest(SYM_ADD, true, &json!({"label": "Ada"})).unwrap();
    let bab_out = fx
        .call_guest(
            SYM_ORG_ADD,
            true,
            &json!({
                "label": "Bremer Aufbau-Bank",
                "sources": ["https://bab.test"],
                "profile": {
                    "aliases": ["BAB"],
                    "display_name": "BAB",
                    "note": "Foerderbank",
                    "urls": ["https://www.bab-bremen.de"],
                    "emails": ["info@bab.test"],
                    "phones": ["+49-421-9600"]
                }
            }),
        )
        .unwrap();
    assert!(bab_out.text.starts_with("organisation: "));
    // Duplicate org label/alias refused.
    assert!(fx
        .call_guest(SYM_ORG_ADD, true, &json!({"label": "bab"}))
        .is_err());

    // Org set (clear urls, update note), org_show, show, org_list, org_retire/unretire.
    let oset = fx
        .call_guest(
            SYM_ORG_SET,
            true,
            &json!({
                "organisation": "BAB",
                "patch": {"note": "Updated note", "clear": ["urls"]}
            }),
        )
        .unwrap();
    assert!(oset.text.starts_with("profile: "));
    assert_eq!(
        fx.call_guest(SYM_ORG_SHOW, false, &json!({"organisation": "BAB"}))
            .unwrap(),
        fx.call_hosted("relations_org_show", &json!({"organisation": "BAB"}))
            .unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"person": "BAB"})).unwrap(),
        fx.call_hosted("relations_show", &json!({"person": "BAB"})).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_ORG_LIST, false, &json!({})).unwrap(),
        fx.call_hosted("relations_org_list", &json!({})).unwrap()
    );
    fx.call_guest(SYM_ORG_RETIRE, true, &json!({"organisation": "BAB"}))
        .unwrap();
    assert_eq!(
        fx.call_guest(SYM_ORG_LIST, false, &json!({"filter": "retired"}))
            .unwrap(),
        fx.call_hosted("relations_org_list", &json!({"filter": "retired"}))
            .unwrap()
    );
    fx.call_guest(SYM_ORG_UNRETIRE, true, &json!({"organisation": "BAB"}))
        .unwrap();

    // Ties: no ties yet -> "No ties.\n"
    assert_eq!(
        fx.call_guest(SYM_TIES, false, &json!({"entry": "Ada"})).unwrap(),
        fx.call_hosted("relations_ties", &json!({"entry": "Ada"})).unwrap()
    );

    // Exhaustive calendar `when` parity across leap-second days, leap years, pre-1972, instants, ranges.
    let dates = [
        ("1969", "1972-01-01"),
        ("2015-06-30", "2016-12-31"),
        ("2019", "2024-02"),
        ("2024-02-29", "2026-12-22T18:30Z"),
        ("2026-12-22T18:30:45Z", "2026-12-22T19:00:05Z"),
        ("2019..2024-06", "2025-01-01T09:00Z..2025-01-01T17:30:15Z"),
    ];
    for (idx, (since, until)) in dates.iter().enumerate() {
        let added = fx
            .call_guest(
                SYM_TIE_ADD,
                true,
                &json!({
                    "subject": "Ada",
                    "relation": format!("rel-{idx}"),
                    "object": "BAB",
                    "role": format!("role-{idx}"),
                    "since": since,
                    "until": until,
                    "sources": [format!("src-{idx}")],
                    "persona": "Ada"
                }),
            )
            .unwrap();
        let tie_id = Id::from_hex(parse_field(&added.text, "tie: ")).unwrap();
        let expected_since = host_relations::parse_when(since).unwrap();
        let expected_until = host_relations::parse_when(until).unwrap();
        fx.storage
            .with_store(|store, _, _| {
                let succinct = store.attach(fx.source, simple_to_succinct())?;
                let rank9 = store.attach(fx.source, raw_to_rank9(succinct))?;
                let snap = store.snapshot()?;
                let obs = snap.attached(rank9)?;
                let facts = obs.facts()?;
                assert_eq!(
                    host_relations::started_at(&facts, tie_id),
                    vec![expected_since],
                    "since mismatch for {since}"
                );
                assert_eq!(
                    host_relations::finished_at(&facts, tie_id),
                    vec![expected_until],
                    "until mismatch for {until}"
                );
                Ok(())
            })
            .unwrap();
    }

    // Repeat tie converges on same ID with "(claim already recorded; annotations added)", and tie_end works by prefix.
    let first_tie = fx
        .call_guest(
            SYM_TIE_ADD,
            true,
            &json!({
                "subject": "Ada",
                "relation": "works at",
                "object": "BAB",
                "role": "Architect",
                "sources": ["https://a.test"],
                "persona": "Ada"
            }),
        )
        .unwrap();
    let tie_hex = parse_field(&first_tie.text, "tie: ").to_owned();
    assert!(!first_tie.text.contains("claim already recorded"));

    let second_tie = fx
        .call_guest(
            SYM_TIE_ADD,
            true,
            &json!({
                "subject": "Ada",
                "relation": "works at",
                "object": "BAB",
                "role": "Architect",
                "sources": ["https://b.test"]
            }),
        )
        .unwrap();
    assert_eq!(parse_field(&second_tie.text, "tie: "), tie_hex);
    assert!(second_tie
        .text
        .contains("(claim already recorded; annotations added)"));

    let ended = fx
        .call_guest(
            SYM_TIE_END,
            true,
            &json!({
                "tie": &tie_hex[..10],
                "until": "2024-06-30",
                "sources": ["note: ended"],
                "persona": "Ada"
            }),
        )
        .unwrap();
    assert_eq!(ended.text, format!("tie: {tie_hex} until 2024-06-30\n"));

    // Both ends of `ties` and `show` match hosted byte-for-byte.
    for selector in ["Ada", "BAB"] {
        assert_eq!(
            fx.call_guest(SYM_TIES, false, &json!({"entry": selector}))
                .unwrap(),
            fx.call_hosted("relations_ties", &json!({"entry": selector}))
                .unwrap()
        );
        assert_eq!(
            fx.call_guest(SYM_SHOW, false, &json!({"person": selector}))
                .unwrap(),
            fx.call_hosted("relations_show", &json!({"person": selector}))
                .unwrap()
        );
    }
}

#[test]
fn relations_guest_partial_cover_strict_vs_noted_and_missing_blobs() {
    let fx = RelationsFixture::new();
    fx.call_guest(SYM_ADD, true, &json!({"label": "Ada"})).unwrap();
    fx.call_guest(SYM_ADD, true, &json!({"label": "Bob"})).unwrap();
    fx.call_guest(SYM_ORG_ADD, true, &json!({"label": "BAB"}))
        .unwrap();
    let grp_out = fx
        .call_guest(SYM_GROUP_CREATE, true, &json!({"name": "crew"}))
        .unwrap();
    let grp_id = Id::from_hex(parse_field(&grp_out.text, "group: ")).unwrap();
    let tie_out = fx
        .call_guest(
            SYM_TIE_ADD,
            true,
            &json!({"subject": "Ada", "relation": "works at", "object": "BAB"}),
        )
        .unwrap();
    let tie_hex = parse_field(&tie_out.text, "tie: ").to_owned();

    // Commit a raw un-indexed foundation WITHOUT running maintenance.
    let (away_frag, _, _) = host_relations::person_fragment(
        genid().id,
        host_relations::ProfileInput {
            label: "Away".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let away_hex = fx.raw_commit(away_frag);
    let has_away = |notes: &[String]| notes.iter().any(|n| n.contains(&away_hex));

    // Permissive reads succeed and surface the unread foundation handle.
    assert!(has_away(&fx.call_guest(SYM_LIST, false, &json!({})).unwrap().notes));
    assert!(has_away(
        &fx.call_guest(SYM_SHOW, false, &json!({"person": "Ada"}))
            .unwrap()
            .notes
    ));
    assert!(has_away(
        &fx.call_guest(SYM_ORG_LIST, false, &json!({})).unwrap().notes
    ));
    assert!(has_away(
        &fx.call_guest(SYM_ORG_SHOW, false, &json!({"organisation": "BAB"}))
            .unwrap()
            .notes
    ));
    assert!(has_away(
        &fx.call_guest(SYM_GROUP_LIST, false, &json!({})).unwrap().notes
    ));
    assert!(has_away(
        &fx.call_guest(SYM_GROUP_SHOW, false, &json!({"group": "crew"}))
            .unwrap()
            .notes
    ));
    assert!(has_away(
        &fx.call_guest(SYM_IDENTITY_LIST, false, &json!({}))
            .unwrap()
            .notes
    ));
    assert!(has_away(
        &fx.call_guest(SYM_TIES, false, &json!({"entry": "Ada"}))
            .unwrap()
            .notes
    ));

    // Missing lookup attaches unread foundation handle to the error.
    let miss_err = fx
        .call_guest(SYM_SHOW, false, &json!({"person": "Away"}))
        .unwrap_err();
    assert!(format!("{miss_err:#}").contains(&away_hex), "{miss_err:#}");

    // Every strict write refuses via OP_REQUIRE_COMPLETE with 0 foundations and 0 pile bytes appended!
    let before_foundations = fx.foundation_count();
    let before_bytes = fx.pile_len();
    let strict_calls: &[(&str, Value)] = &[
        (SYM_TIE_CORRECT, json!({"tie":tie_hex,"since":"withdraw"})),
        (SYM_SET, json!({"person": "Ada", "patch": {"company": "X"}})),
        (SYM_RECONCILE, json!({"person": "Ada"})),
        (SYM_RETIRE, json!({"person": "Ada"})),
        (SYM_UNRETIRE, json!({"person": "Ada"})),
        (SYM_ORG_ADD, json!({"label": "NewOrg"})),
        (SYM_ORG_SET, json!({"organisation": "BAB", "patch": {"note": "X"}})),
        (SYM_ORG_RETIRE, json!({"organisation": "BAB"})),
        (SYM_ORG_UNRETIRE, json!({"organisation": "BAB"})),
        (SYM_GROUP_CREATE, json!({"name": "other"})),
        (SYM_GROUP_ADD, json!({"group": "crew", "person": "Ada"})),
        (SYM_GROUP_REMOVE, json!({"group": "crew", "person": "Ada"})),
        (SYM_GROUP_RENAME, json!({"group": "crew", "name": "crew2"})),
        (SYM_GROUP_COLONY, json!({"group": "crew"})),
        (SYM_GROUP_RECONCILE, json!({"group": "crew"})),
        (
            SYM_IDENTITY_RESOLVE,
            json!({"first": "Ada", "second": "Bob", "same": true}),
        ),
    ];
    for (sym, args) in strict_calls {
        let err = fx.call_guest(sym, true, args).unwrap_err();
        assert!(
            format!("{err:#}").contains(&away_hex),
            "{sym} should refuse incomplete cover naming {away_hex}, got: {err:#}"
        );
    }
    assert_eq!(fx.foundation_count(), before_foundations);
    assert_eq!(fx.pile_len(), before_bytes);

    // Pure appends (`add`, `tie_add`, `tie_end`) succeed on partial cover and surface the unread handle.
    let carol_out = fx
        .call_guest(SYM_ADD, true, &json!({"label": "Carol"}))
        .unwrap();
    assert!(has_away(&carol_out.notes), "{:?}", carol_out.notes);

    let (away2_frag, _, _) = host_relations::person_fragment(
        genid().id,
        host_relations::ProfileInput {
            label: "Away2".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let away2_hex = fx.raw_commit(away2_frag);
    let tie2_out = fx
        .call_guest(
            SYM_TIE_ADD,
            true,
            &json!({"subject": "Bob", "relation": "knows", "object": "Carol"}),
        )
        .unwrap();
    assert!(
        tie2_out.notes.iter().any(|n| n.contains(&away2_hex)),
        "{:?}",
        tie2_out.notes
    );

    let (away3_frag, _, _) = host_relations::person_fragment(
        genid().id,
        host_relations::ProfileInput {
            label: "Away3".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let away3_hex = fx.raw_commit(away3_frag);
    let end_out = fx
        .call_guest(
            SYM_TIE_END,
            true,
            &json!({"tie": tie_hex, "until": "2026-01-01"}),
        )
        .unwrap();
    assert!(
        end_out.notes.iter().any(|n| n.contains(&away3_hex)),
        "{:?}",
        end_out.notes
    );

    // Missing-blob resilience: commit a member whose label blob is withheld;
    // group_show renders `<unsettled profile>` without poisoning Host::failed!
    let ghost_id = genid().id;
    let (ghost_frag, _, _) = host_relations::person_fragment(
        ghost_id,
        host_relations::ProfileInput {
            label: "Ghost".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let (ghost_facts, _dropped_blobs) = ghost_frag.into_facts_and_blobs();
    fx.raw_commit(ghost_facts.into());
    fx.maintain();
    let grp_snap = Id::from_hex(parse_field(
        &fx.call_guest(SYM_GROUP_SHOW, false, &json!({"group": "crew"}))
            .unwrap()
            .text,
        "snapshot: ",
    ))
    .unwrap();
    fx.raw_commit(
        host_relations::group_snapshot_fragment(grp_id, "crew", &[ghost_id], &[grp_snap]).unwrap(),
    );
    fx.maintain();

    let gshow = fx
        .call_guest(SYM_GROUP_SHOW, false, &json!({"group": "crew"}))
        .unwrap();
    assert!(
        gshow
            .text
            .contains(&format!("member: {ghost_id:x} <unsettled profile>")),
        "{}",
        gshow.text
    );
}

#[test]
fn relations_guest_read_only_and_invalid_arguments() {
    let fx = RelationsFixture::new();
    let before = fx.pile_len();
    assert!(fx
        .call_guest(SYM_ADD, false, &json!({"label": "ReadOnly"}))
        .is_err());
    assert_eq!(fx.pile_len(), before);

    assert!(fx
        .call_guest(SYM_ADD, true, &json!({"label": "Ada", "bogus": 1}))
        .is_err());
    assert!(fx
        .call_guest(SYM_ADD, true, &json!({"label": "Ada", "profile": {"bogus": "x"}}))
        .is_err());
    assert!(fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({"label": "Ada", "profile": "not-an-object"})
        )
        .is_err());
    assert!(fx
        .call_guest(SYM_ADD, true, &json!({"label": "Ada", "id": "not-hex"}))
        .is_err());
    assert!(fx
        .call_guest(SYM_LIST, false, &json!({"limit": -1}))
        .is_err());
    assert!(fx
        .call_guest(SYM_LIST, false, &json!({"filter": "bogus"}))
        .is_err());

    fx.call_guest(SYM_ADD, true, &json!({"label": "Ada"})).unwrap();
    assert!(fx
        .call_guest(
            SYM_SET,
            true,
            &json!({
                "person": "Ada",
                "patch": {"company": "X", "clear": ["company"]}
            })
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_SET,
            true,
            &json!({
                "person": "Ada",
                "patch": {"clear": ["not_a_field"]}
            })
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_TIE_ADD,
            true,
            &json!({"subject": "Ada", "relation": "knows", "object": "Ada"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_TIE_ADD,
            true,
            &json!({"subject": "Ada", "relation": "knows", "object": "Ada", "since": "2025..2020"})
        )
        .is_err());
}

#[test]
fn relations_guest_corrections_merge_and_match_hosted() {
    use faculties::schemas::relations::validity::Bound;
    let fx = RelationsFixture::new();
    for label in ["Fern", "Ash"] {
        fx.call_guest(SYM_ADD, true, &json!({"label": label}))
            .unwrap();
    }
    let added = fx
        .call_guest(
            SYM_TIE_ADD,
            true,
            &json!({
                "subject":"Fern","relation":"knows","object":"Ash","since":"2024","until":"2025"
            }),
        )
        .unwrap();
    let tie = parse_field(&added.text, "tie: ");
    let id = Id::from_hex(tie).unwrap();
    let read = || {
        for (symbol, tool, args) in [
            (SYM_SHOW, "relations_show", json!({"person":"Fern"})),
            (SYM_TIES, "relations_ties", json!({"entry":"Ash"})),
        ] {
            assert_eq!(
                fx.call_guest(symbol, false, &args).unwrap(),
                fx.call_hosted(tool, &args).unwrap()
            );
        }
        fx.call_guest(SYM_TIES, false, &json!({"entry":"Ash"}))
            .unwrap()
            .text
    };
    assert!(read().contains("since: 2024"));
    // Build an independent correction before the guest withdraws the same date.
    let concurrent = fx
        .storage
        .with_store(|store, _, _| {
            let succinct = store.attach(fx.source, simple_to_succinct())?;
            let rank9 = store.attach(fx.source, raw_to_rank9(succinct))?;
            let snap = store.snapshot()?;
            let obs = snap.attached(rank9)?;
            let facts = obs.facts()?;
            Bound::Since.correct(&facts, id, "2022", host_relations::parse_when)
        })
        .unwrap();
    let args = json!({"tie":&tie[..10],"since":"withdraw","sources":["card"],"persona":"Ash"});
    assert!(fx.call_guest(SYM_TIE_CORRECT, false, &args).is_err());
    let receipt = fx.call_guest(SYM_TIE_CORRECT, true, &args).unwrap();
    let text = read();
    assert!(
        !text.contains("since:")
            && text.contains("until: 2025")
            && text.contains("source: card")
            && text.contains("by: Ash"),
        "{text}"
    );
    fx.raw_commit(concurrent);
    fx.maintain();
    let text = read();
    assert!(
        text.contains("since conflict: 2 heads")
            && text.contains("withdrawn")
            && text.contains("2022"),
        "{text}"
    );
    let settled = fx
        .call_hosted(
            "relations_tie_correct",
            &json!({"tie":tie,"since":"2020-02","until":"withdraw"}),
        )
        .unwrap();
    assert_eq!(receipt, settled);
    let text = read();
    assert!(
        text.contains("since: 2020-02") && !text.contains("until:") && !text.contains("conflict"),
        "{text}"
    );
    fx.call_guest(SYM_TIE_END, true, &json!({"tie":tie,"until":"2025"}))
        .unwrap();
    assert!(read().contains("until: 2025"));
    fx.call_guest(
        SYM_TIE_CORRECT,
        true,
        &json!({"tie":tie,"since":"restore","until":"2026"}),
    )
    .unwrap();
    let text = read();
    assert!(
        text.contains("since: 2024")
            && text.contains("until: 2026")
            && !text.contains("until: 2025"),
        "{text}"
    );
    for args in [
        json!({"tie":tie}),
        json!({"tie":tie,"since":"withdraw","until":"bad"}),
    ] {
        assert!(fx.call_guest(SYM_TIE_CORRECT, true, &args).is_err());
        assert!(fx.call_hosted("relations_tie_correct", &args).is_err());
    }
    assert_eq!(read(), text);
}

#[test]
fn relations_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let rust_tc = RustToolchain::discover().expect("Rust toolchain must be installed");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let guests_dir = manifest_dir.join("../../guests");
    let kit_target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("relations-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &kit_target,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let raw_lib = std::fs::read_to_string(guests_dir.join("relations/src/lib.rs")).unwrap();
    let lib_src = raw_lib.replace(
        r#"#[path = "../../../../faculties/src/schemas/relations.rs"]"#,
        r#"#[path = "relations_schema.rs"]"#,
    );
    assert_ne!(lib_src, raw_lib, "guest lib.rs #[path] line moved");
    let time_src = std::fs::read_to_string(guests_dir.join("relations/src/time.rs")).unwrap();
    let schema_src =
        std::fs::read_to_string(manifest_dir.join("../../../faculties/src/schemas/relations.rs"))
            .unwrap();

    let mut fx = RelationsFixture::new();
    let (h_lib, h_time, h_schema) = fx
        .storage
        .with_store(|store, _signer, _runtime| {
            let h_lib: triblespace::prelude::Inline<
                triblespace::prelude::inlineencodings::Handle<
                    triblespace::prelude::blobencodings::UTF8String,
                >,
            > = store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_time: triblespace::prelude::Inline<
                triblespace::prelude::inlineencodings::Handle<
                    triblespace::prelude::blobencodings::UTF8String,
                >,
            > = store.put(time_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_schema: triblespace::prelude::Inline<
                triblespace::prelude::inlineencodings::Handle<
                    triblespace::prelude::blobencodings::UTF8String,
                >,
            > = store
                .put(schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_time, h_schema))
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
                path: "time.rs",
                blob_handle: h_time,
            },
            RustSourceFile {
                path: "relations_schema.rs",
                blob_handle: h_schema,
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
            ("time.rs", time_src),
            ("relations_schema.rs", schema_src),
        ],
        scratch.path(),
    )
    .expect("compile relations guest via default erlkonig-guest RustDepKit");

    let loaded =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();
    fx.guest = loaded;

    fx.call_guest(SYM_ADD, true, &json!({"label": "Ada"})).unwrap();
    fx.call_guest(
        SYM_ORG_ADD,
        true,
        &json!({"label": "Bremer Aufbau-Bank", "profile": {"aliases": ["BAB"]}}),
    )
    .unwrap();
    let added = fx
        .call_guest(
            SYM_TIE_ADD,
            true,
            &json!({
                "subject": "Ada",
                "relation": "works at",
                "object": "BAB",
                "since": "2021-03",
                "persona": "Ada"
            }),
        )
        .unwrap();
    let tie = parse_field(&added.text, "tie: ");
    fx.call_guest(
        SYM_TIE_CORRECT,
        true,
        &json!({"tie":tie,"since":"withdraw"}),
    )
    .unwrap();
    assert!(!fx
        .call_guest(SYM_TIES, false, &json!({"entry":"BAB"}))
        .unwrap()
        .text
        .contains("since:"));
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"person": "BAB"}))
            .unwrap(),
        fx.call_hosted("relations_show", &json!({"person": "BAB"}))
            .unwrap()
    );
}

#[test]
fn relations_guest_list_truncation_and_zero_limit_match_hosted() {
    let fx = RelationsFixture::new();
    for label in ["Ada", "Bea", "Cid"] {
        fx.call_guest(SYM_ADD, true, &json!({"label": label}))
            .unwrap();
    }
    fx.call_guest(SYM_RETIRE, true, &json!({"person": "Cid"}))
        .unwrap();
    for label in ["Alpha GmbH", "Beta AG", "Gamma eV"] {
        fx.call_guest(SYM_ORG_ADD, true, &json!({"label": label}))
            .unwrap();
    }
    fx.call_guest(SYM_ORG_RETIRE, true, &json!({"organisation": "Gamma eV"}))
        .unwrap();

    for (sym, hosted, noun) in [
        (SYM_LIST, "relations_list", "people"),
        (SYM_ORG_LIST, "relations_org_list", "organisations"),
    ] {
        for args in [
            json!({"limit": 1}),
            json!({"limit": 2}),
            json!({"limit": 0}),
            json!({"filter": "all", "limit": 2}),
            json!({"filter": "all", "limit": 3}),
            json!({"filter": "all", "limit": 0}),
            json!({"filter": "retired", "limit": 0}),
            json!({"filter": "retired", "limit": 1}),
        ] {
            let guest_out = fx.call_guest(sym, false, &args).unwrap();
            let hosted_out = fx.call_hosted(hosted, &args).unwrap();
            assert_eq!(guest_out, hosted_out, "{hosted} {args}");
        }
        let capped_active = fx.call_guest(sym, false, &json!({"limit": 1})).unwrap();
        assert!(
            capped_active
                .text
                .ends_with(&format!("(showing 1 of 2 matching {noun}; pass limit=0 for all)\n")),
            "{}",
            capped_active.text
        );
        let capped_all = fx
            .call_guest(sym, false, &json!({"filter": "all", "limit": 2}))
            .unwrap();
        assert!(
            capped_all
                .text
                .ends_with(&format!("(showing 2 of 3 matching {noun}; pass limit=0 for all)\n")),
            "{}",
            capped_all.text
        );
        let unlimited = fx
            .call_guest(sym, false, &json!({"filter": "all", "limit": 0}))
            .unwrap();
        assert_eq!(unlimited.text.lines().count(), 3, "{}", unlimited.text);
        assert!(!unlimited.text.contains("(showing "), "{}", unlimited.text);
    }
}
