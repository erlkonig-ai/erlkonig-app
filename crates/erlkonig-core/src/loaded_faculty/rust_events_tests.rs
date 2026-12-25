//! Pure-pile Events (Planner) faculty tools (`events_add`, `events_show`,
//! `events_note`, `events_cancel`, `events_resolve`) as a native Rust guest
//! (`guests/events`), verified byte-for-byte against hosted
//! `faculties::events::mcp::Events`, including:
//! - date-only (`all day`), `YYYY-MM-DDTHH:MM` (+1h default), RFC 3339 with
//!   explicit timezone offsets, point intervals, and leap-second day bounds,
//! - optional fields (`rrule`, `location`, `status`, `transp`, multiline
//!   `description`, initial `note`), literal `@file`/`@-` note text,
//! - lineage-wide note aggregation and lineage-wide monotone cancellation
//!   across multiple versions sharing `(uid, recurrence_id)`,
//! - idempotent `events_cancel` no-op (zero extra foundations),
//! - tolerant partial-cover reads/writes, read-only pin enforcement,
//!   argument validation refusals, and default `RustDepKit` compilation
//!   with zero mirrored `unsafe as` pins.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::events::{
    self, mcp as hosted_mcp, EventDraft, STATUS_CONFIRMED, TRANSP_OPAQUE,
};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::schemas::planner::DEFAULT_SCOPE_ID as PLANNER;
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::repo::StorageFlush;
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

const SYM_ADD: &str = "erlkonig_events_add";
const SYM_SHOW: &str = "erlkonig_events_show";
const SYM_NOTE: &str = "erlkonig_events_note";
const SYM_CANCEL: &str = "erlkonig_events_cancel";
const SYM_RESOLVE: &str = "erlkonig_events_resolve";

const ALL_SYMBOLS: [&str; 5] = [SYM_ADD, SYM_SHOW, SYM_NOTE, SYM_CANCEL, SYM_RESOLVE];

/// Build the `erlkonig-events-guest` cdylib once per test binary.
static EVENTS_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-events-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-events-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_events_guest.dylib"
    } else {
        "liberlkonig_events_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct EventsFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    planner_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Events,
    workspace_id: Id,
    guest: Arc<LoadedFaculty>,
}

impl EventsFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let planner_source = storage
            .with_store(|store, signer, _| {
                let planner_source: Collection<SimpleArchive> = store
                    .collection("events", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(planner_source)
            })
            .unwrap();

        let scoped = storage.with_collections(BTreeMap::from([(PLANNER, planner_source.into())]));
        let hosted = hosted_mcp::Events::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xAB; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &EVENTS_IMAGE),
            &EVENTS_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: scoped,
            planner_source,
            hosted,
            workspace_id: genid().id,
            guest,
        }
    }

    fn commit_events(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.planner_source, fragment)?;
                writer.ensure_downstream(self.planner_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_events(&self, fragment: Fragment) {
        self.storage
            .with_store(|store, signer, _| {
                store
                    .commit(self.planner_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(())
            })
            .unwrap();
    }

    fn planner_foundation_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot()?;
                let admitted = self.planner_source.admitted(&snap)?;
                Ok(admitted.len())
            })
            .unwrap()
    }

    fn call_guest_roles(
        &self,
        symbol: &str,
        read_roles: BTreeSet<Id>,
        writable: bool,
        args: &Value,
    ) -> Result<Rendered> {
        let mut routes = BTreeMap::new();
        if read_roles.contains(&PLANNER) {
            routes.insert(PLANNER, self.planner_source.into());
        }
        let host = ScopedWorkspaceHost {
            workspace_id: self.workspace_id,
            allowed_roles: read_roles,
            allowed_write_roles: if writable {
                BTreeSet::from([PLANNER])
            } else {
                BTreeSet::new()
            },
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
        self.call_guest_roles(symbol, BTreeSet::from([PLANNER]), writable, args)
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

fn extract_added_id(text: &str) -> String {
    text.trim()
        .strip_prefix("Added event ")
        .expect("Added event <id>")
        .to_owned()
}

#[test]
fn events_guest_add_show_note_cancel_resolve_match_hosted_byte_for_byte() {
    let fx = EventsFixture::new();

    // 1. Add date-only all-day event via guest.
    let add_allday = fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({
                "summary": "Christmas Day",
                "from": "2026-12-25"
            }),
        )
        .unwrap();
    let id_allday = extract_added_id(&add_allday.text);
    assert_eq!(id_allday.len(), 32);

    // 2. Add full-featured event with local datetime (+1h default), rrule, location,
    //    tentative status, transparent transp, multiline description, and initial note.
    let add_full = fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({
                "summary": "Weekly Sync",
                "from": "2026-12-23T14:30",
                "rrule": "FREQ=WEEKLY;BYDAY=WE",
                "location": "Room 4",
                "status": "tentative",
                "transp": "transparent",
                "description": "Agenda line 1\nAgenda line 2",
                "note": "Bring notes",
                "tags": ["#Bremen", "Work", "bremen"]
            }),
        )
        .unwrap();
    let id_full = extract_added_id(&add_full.text);

    // 3. Add point-interval event with RFC 3339 timezone offset (+01:00 -> UTC).
    let add_point = fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({
                "summary": "Exact Instant",
                "from": "2026-12-23T15:00:00+01:00",
                "to": "2026-12-23T15:00:00+01:00"
            }),
        )
        .unwrap();
    let id_point = extract_added_id(&add_point.text);

    // 4. Add event crossing the 2016-12-31 leap-second transition.
    let add_leap = fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({
                "summary": "Leap Eve",
                "from": "2016-12-31T23:59:59Z",
                "to": "2017-01-01T00:05:00Z",
                "status": "cancelled"
            }),
        )
        .unwrap();
    let id_leap = extract_added_id(&add_leap.text);

    // 5. `events_resolve` (8-char prefix & exact 32-hex) matches hosted byte-for-byte.
    for id in [&id_allday, &id_full, &id_point, &id_leap] {
        for sel in [&id[..8], id.as_str()] {
            assert_eq!(
                fx.call_guest(SYM_RESOLVE, false, &json!({"prefix": sel}))
                    .unwrap(),
                fx.call_hosted("events_resolve", &json!({"prefix": sel}))
                    .unwrap()
            );
        }
    }

    // 6. `events_note` with literal `@file` text, then `events_show` parity across all events.
    let noted = fx
        .call_guest(
            SYM_NOTE,
            true,
            &json!({"id": &id_full[..8], "text": "@file and @- stay literal"}),
        )
        .unwrap();
    assert_eq!(noted.text, format!("Added note to event {id_full}\n"));

    for id in [&id_allday, &id_full, &id_point, &id_leap] {
        let g = fx.call_guest(SYM_SHOW, false, &json!({"id": id})).unwrap();
        let h = fx.call_hosted("events_show", &json!({"id": id})).unwrap();
        assert_eq!(g, h, "events_show mismatch for {id}");
    }
    let show_allday = fx
        .call_guest(SYM_SHOW, false, &json!({"id": id_allday}))
        .unwrap();
    assert!(show_allday.text.contains("2026-12-25 (all day)"));
    let show_point = fx
        .call_guest(SYM_SHOW, false, &json!({"id": id_point}))
        .unwrap();
    assert!(show_point.text.contains("2026-12-23 14:00 UTC"));
    let show_full = fx
        .call_guest(SYM_SHOW, false, &json!({"id": id_full}))
        .unwrap();
    assert!(show_full.text.contains("2026-12-23 14:30 → 2026-12-23 15:30 UTC"));
    assert!(show_full.text.contains("@file and @- stay literal"));

    // 7. `events_cancel`: status=cancelled is already cancelled (0 new foundations).
    let before = fx.planner_foundation_count();
    assert_eq!(
        fx.call_guest(SYM_CANCEL, true, &json!({"id": id_leap})).unwrap(),
        fx.call_hosted("events_cancel", &json!({"id": id_leap})).unwrap()
    );
    assert_eq!(fx.planner_foundation_count(), before);

    // First cancel on confirmed event writes cancellation; second cancel is idempotent no-op.
    let c1 = fx
        .call_guest(SYM_CANCEL, true, &json!({"id": &id_point[..8]}))
        .unwrap();
    assert_eq!(c1.text, format!("Cancelled event {id_point}\n"));
    let before_noop = fx.planner_foundation_count();
    assert_eq!(
        fx.call_guest(SYM_CANCEL, true, &json!({"id": id_point}))
            .unwrap(),
        fx.call_hosted("events_cancel", &json!({"id": id_point}))
            .unwrap()
    );
    assert_eq!(fx.planner_foundation_count(), before_noop);
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"id": id_point})).unwrap(),
        fx.call_hosted("events_show", &json!({"id": id_point})).unwrap()
    );

    // 8. Lineage-wide notes and lineage-wide cancellation across two versions sharing `(uid, recurrence_id)`.
    let make_window = |s: i64, e: i64| {
        (
            hifitime::Epoch::from_unix_seconds(s as f64),
            hifitime::Epoch::from_unix_seconds(e as f64),
        )
            .try_to_inline()
            .unwrap()
    };
    let d1 = EventDraft {
        uid: "shared-lineage@example.org".into(),
        summary: "Dentist v1".into(),
        description: None,
        time: make_window(1_796_221_800, 1_796_225_400),
        rrule: None,
        rdates: BTreeSet::new(),
        exdates: BTreeSet::new(),
        location: None,
        status: STATUS_CONFIRMED.into(),
        transp: TRANSP_OPAQUE.into(),
        attendees: BTreeSet::new(),
        organizer: None,
        sequence: None,
        tzid: None,
        recurrence_id: None,
        last_modified: None,
        tags: BTreeSet::new(),
    };
    let mut d2 = d1.clone();
    d2.summary = "Dentist v2".into();
    let f1 = events::event_fragment(&d1).unwrap();
    let v1_id = format!("{:x}", f1.root().unwrap());
    let f2 = events::event_fragment(&d2).unwrap();
    let v2_id = format!("{:x}", f2.root().unwrap());
    fx.commit_events(f1);
    fx.commit_events(f2);

    // Note and cancel on v1 -> v2 must show v1's note AND `status: CANCELLED`,
    // and cancelling v2 must be an idempotent no-op!
    fx.call_guest(
        SYM_NOTE,
        true,
        &json!({"id": v1_id, "text": "Note attached to v1"}),
    )
    .unwrap();
    fx.call_guest(SYM_CANCEL, true, &json!({"id": v1_id})).unwrap();

    let show_v2 = fx.call_guest(SYM_SHOW, false, &json!({"id": v2_id})).unwrap();
    assert_eq!(
        show_v2,
        fx.call_hosted("events_show", &json!({"id": v2_id})).unwrap()
    );
    assert!(show_v2.text.contains("status:   CANCELLED"));
    assert!(show_v2.text.contains("Note attached to v1"));

    let before_v2 = fx.planner_foundation_count();
    assert_eq!(
        fx.call_guest(SYM_CANCEL, true, &json!({"id": v2_id})).unwrap(),
        fx.call_hosted("events_cancel", &json!({"id": v2_id})).unwrap()
    );
    assert_eq!(fx.planner_foundation_count(), before_v2);
}

#[test]
fn events_guest_partial_cover_readonly_and_invalid_arguments() {
    let fx = EventsFixture::new();

    // Seed one visible event + one unindexed raw event foundation.
    let add_vis = fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({"summary": "Visible", "from": "2026-12-24T10:00"}),
        )
        .unwrap();
    let vis_id = extract_added_id(&add_vis.text);

    let hidden_frag = events::event_fragment(&EventDraft {
        uid: "hidden@example.org".into(),
        summary: "Hidden".into(),
        description: None,
        time: (
            hifitime::Epoch::from_unix_seconds(1_796_221_800.0),
            hifitime::Epoch::from_unix_seconds(1_796_225_400.0),
        )
            .try_to_inline()
            .unwrap(),
        rrule: None,
        rdates: BTreeSet::new(),
        exdates: BTreeSet::new(),
        location: None,
        status: STATUS_CONFIRMED.into(),
        transp: TRANSP_OPAQUE.into(),
        attendees: BTreeSet::new(),
        organizer: None,
        sequence: None,
        tzid: None,
        recurrence_id: None,
        last_modified: None,
        tags: BTreeSet::new(),
    })
    .unwrap();
    let hidden_id = format!("{:x}", hidden_frag.root().unwrap());
    fx.raw_commit_events(hidden_frag);

    // Partial-cover tolerant reads succeed on visible event and surface unread-foundation note.
    let show_vis = fx
        .call_guest(SYM_SHOW, false, &json!({"id": vis_id}))
        .unwrap();
    assert!(show_vis.text.contains("Visible"));
    assert!(show_vis.notes.iter().any(|n| n.contains("could not be loaded")));

    // Missing selector on unindexed event attaches unread-foundation note to the error.
    let miss_err = fx
        .call_guest(SYM_RESOLVE, false, &json!({"prefix": &hidden_id[..8]}))
        .unwrap_err();
    assert!(
        format!("{miss_err:#}").contains("could not be loaded"),
        "{miss_err:#}"
    );

    // Read-only pin refuses writes with 0 commits while reads succeed.
    let before = fx.planner_foundation_count();
    assert!(fx
        .call_guest(
            SYM_ADD,
            false,
            &json!({"summary": "RO", "from": "2026-12-25"})
        )
        .is_err());
    assert!(fx
        .call_guest(SYM_NOTE, false, &json!({"id": vis_id, "text": "nope"}))
        .is_err());
    assert!(fx
        .call_guest(SYM_CANCEL, false, &json!({"id": vis_id}))
        .is_err());
    assert_eq!(fx.planner_foundation_count(), before);

    // Cancel once (writable), then confirm read-only idempotent `events_cancel` succeeds!
    fx.call_guest(SYM_CANCEL, true, &json!({"id": vis_id}))
        .unwrap();
    let after_cancel = fx.planner_foundation_count();
    assert!(fx
        .call_guest(SYM_CANCEL, false, &json!({"id": vis_id}))
        .unwrap()
        .text
        .contains("is already cancelled"));
    assert_eq!(fx.planner_foundation_count(), after_cancel);

    // Invalid arguments & missing role refusals.
    assert!(fx
        .call_guest_roles(SYM_SHOW, BTreeSet::new(), false, &json!({"id": vis_id}))
        .is_err());
    assert!(fx.call_guest(SYM_SHOW, false, &json!({"id": "not-hex!"})).is_err());
    assert!(fx
        .call_guest(SYM_RESOLVE, false, &json!({"prefix": ""}))
        .is_err());
    assert!(fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({"summary": "Bad date", "from": "2026-02-30"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({"summary": "Backwards", "from": "2026-12-25T12:00", "to": "2026-12-25T11:00"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({"summary": "Bad status", "from": "2026-12-25", "status": "CONFIRMED"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({"summary": "Bad transp", "from": "2026-12-25", "transp": "SOLID"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({"summary": "a\0b", "from": "2026-12-25"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({"summary": "Extra", "from": "2026-12-25", "unknown": 1})
        )
        .is_err());
}

#[test]
fn events_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = EventsFixture::new();

    let rust_tc = RustToolchain::discover().unwrap();
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("events-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let events_src_dir = guests_dir.join("events/src");
    let schemas_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let lib_src = std::fs::read_to_string(events_src_dir.join("lib.rs"))
        .unwrap()
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/planner.rs"]"#,
            r#"#[path = "planner_schema.rs"]"#,
        );
    let planner_schema_src = std::fs::read_to_string(schemas_dir.join("planner.rs")).unwrap();

    let (h_lib, h_planner) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_planner: Inline<Handle<UTF8String>> = store
                .put(planner_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_planner))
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
                path: "planner_schema.rs",
                blob_handle: h_planner,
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
        &[("lib.rs", lib_src), ("planner_schema.rs", planner_schema_src)],
        scratch.path(),
    )
    .expect("compile events guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    let added = fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({
                "summary": "Kit Verified Event",
                "from": "2026-12-26T09:00",
                "to": "2026-12-26T10:30",
                "location": "Bremen",
                "note": "Initial kit note"
            }),
        )
        .unwrap();
    let id = extract_added_id(&added.text);
    assert_eq!(
        fx.call_guest(SYM_RESOLVE, false, &json!({"prefix": &id[..8]}))
            .unwrap(),
        fx.call_hosted("events_resolve", &json!({"prefix": &id[..8]}))
            .unwrap()
    );
    fx.call_guest(
        SYM_NOTE,
        true,
        &json!({"id": &id[..8], "text": "Follow-up kit note"}),
    )
    .unwrap();
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"id": id})).unwrap(),
        fx.call_hosted("events_show", &json!({"id": id})).unwrap()
    );
    let cancelled = fx.call_guest(SYM_CANCEL, true, &json!({"id": id})).unwrap();
    assert_eq!(cancelled.text, format!("Cancelled event {id}\n"));
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"id": id})).unwrap(),
        fx.call_hosted("events_show", &json!({"id": id})).unwrap()
    );
}
