//! Pure-pile Alarm faculty tools (`alarm_show`, `alarm_ack`, `alarm_resolve`,
//! `alarm_note`) as a native Rust guest (`guests/alarm`), verified byte-for-byte
//! against hosted `faculties::alarm::mcp::Alarm`, including real and `TEST`
//! alarms, steps (`delivered`, `FAILED`, both, unknown), `ack` (`cli` &
//! `relayed` with evidence), `resolve` (normal & `false_alarm`), `note`,
//! monotone `(it was already closed)` receipts, missing/non-UTF-8 blob
//! resilience (`OP_TRY_GET_BLOB`), tolerant partial-cover reads/writes with
//! unread-foundation notes, and compilation via the default `RustDepKit`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::alarm::{
    self, mcp as hosted_mcp, Ack, Note, Outcome, Raise, Resolve, Step, SECOND,
};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::relations::{self, ProfileInput};
use faculties::schemas::alarm::{
    alarm as alarm_attrs, CLASS_DATA_LOSS, CLASS_HUNG_HOST, DEFAULT_SCOPE_ID as ALARM,
    KIND_STEP, RUNG_COLONY, RUNG_DISCORD_MENTION, RUNG_MAC_NOTIFY, RUNG_MAC_SOUND, VIA_RELAYED,
};
use faculties::schemas::quota::quota as quota_attrs;
use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS;
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::blob::Blob;
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::{RawBytes, SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::{genid, Fragment, Id, Inline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_SHOW: &str = "erlkonig_alarm_show";
const SYM_ACK: &str = "erlkonig_alarm_ack";
const SYM_RESOLVE: &str = "erlkonig_alarm_resolve";
const SYM_NOTE: &str = "erlkonig_alarm_note";

const ALL_SYMBOLS: [&str; 4] = [SYM_SHOW, SYM_ACK, SYM_RESOLVE, SYM_NOTE];

/// Build the `erlkonig-alarm-guest` cdylib once per test binary.
static ALARM_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-alarm-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-alarm-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_alarm_guest.dylib"
    } else {
        "liberlkonig_alarm_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct AlarmFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    alarm_source: Collection<SimpleArchive>,
    relations_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Alarm,
    host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

impl AlarmFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let (alarm_source, relations_source) = storage
            .with_store(|store, signer, _| {
                let alarm_source: Collection<SimpleArchive> = store
                    .collection("alarm", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                let relations_source: Collection<SimpleArchive> = store
                    .collection("relations", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok((alarm_source, relations_source))
            })
            .unwrap();
        let scoped = storage.with_collections(BTreeMap::from([
            (ALARM, alarm_source.into()),
            (RELATIONS, relations_source.into()),
        ]));
        let hosted = hosted_mcp::Alarm::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xA7; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &ALARM_IMAGE),
            &ALARM_IMAGE,
        )
        .unwrap();
        Self {
            _dir: dir,
            storage: scoped.clone(),
            alarm_source,
            relations_source,
            hosted,
            host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([ALARM, RELATIONS]),
                allowed_write_roles: BTreeSet::new(),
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

    fn commit_alarm(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.alarm_source, fragment)?;
                writer.ensure_downstream(self.alarm_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_alarm(&self, fragment: Fragment) -> String {
        self.storage
            .with_store(|store, signer, _| {
                let handle = store
                    .commit(self.alarm_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(hex::encode(handle.data().raw))
            })
            .unwrap()
    }

    fn add_person(&self, label: &str, aliases: &[&str]) -> (Id, Id) {
        let id = genid().id;
        let (fragment, _, lifecycle_id) = relations::person_fragment(
            id,
            ProfileInput {
                label: label.to_owned(),
                aliases: aliases.iter().map(|s| (*s).to_owned()).collect(),
                ..ProfileInput::default()
            },
        )
        .unwrap();
        self.commit_relations(fragment);
        (id, lifecycle_id)
    }

    fn retire_person(&self, person: Id, lifecycle_head: Id) {
        let fragment = relations::lifecycle_fragment(person, true, &[lifecycle_head]);
        self.commit_relations(fragment);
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
        let bytes = Bytes::from(serde_json::to_vec(args)?);
        self.hosted.call(tool, bytes, &mut Out::new(&mut emit))?;
        Ok(rendered)
    }

    fn call_guest(&self, symbol: &str, writable: bool, args: &Value) -> Result<Rendered> {
        let host = ScopedWorkspaceHost {
            workspace_id: self.host.workspace_id,
            allowed_roles: self.host.allowed_roles.clone(),
            allowed_write_roles: if writable {
                BTreeSet::from([ALARM])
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

    fn alarm_foundations_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot()?;
                let admitted = self.alarm_source.admitted(&snap)?;
                Ok(admitted.len())
            })
            .unwrap()
    }
}

#[test]
fn alarm_guest_show_matches_hosted_across_real_test_steps_events_and_missing_blobs() {
    let fx = AlarmFixture::new();
    let (ada, _) = fx.add_person("ada", &["Ada"]);
    let (alan, _) = fx.add_person("alan", &["Alan"]);
    let (grace, _) = fx.add_person("grace", &["Grace"]);

    // 2026-12-22 19:00:00Z = unix 1797966000 -> TAI = 1797966037s.
    let t0 = 1_797_966_037i128 * SECOND;

    // 1. Real alarm with incident, delivered + failed + both + unknown steps, and
    //    note + relayed ack + false-alarm resolve.
    let (raise_frag, real_alarm) = alarm::raise_fragment(&Raise {
        raiser: ada,
        for_person: alan,
        class: CLASS_DATA_LOSS,
        host: "node-a".to_owned(),
        raised_at: t0,
        what: "pile tail truncated".to_owned(),
        decays: "hourly snapshot rotates in 40m".to_owned(),
        evidence: "sha256 mismatch at offset 1024".to_owned(),
        incident: Some("inc-2026-1222".to_owned()),
        test: false,
    })
    .unwrap();
    fx.commit_alarm(raise_frag);

    let (s0, _) = alarm::step_fragment(&Step {
        alarm: real_alarm,
        rung: RUNG_COLONY,
        host: "node-a".to_owned(),
        started: t0 + 2 * SECOND,
        finished: t0 + 3 * SECOND,
        outcome: Outcome::Delivered,
        discord_message: None,
        discord_message_id: None,
        say_request: None,
    })
    .unwrap();
    fx.commit_alarm(s0);

    let (s1, _) = alarm::step_fragment(&Step {
        alarm: real_alarm,
        rung: RUNG_MAC_NOTIFY,
        host: "node-c".to_owned(),
        started: t0 + 65 * SECOND,
        finished: t0 + 67 * SECOND,
        outcome: Outcome::Failed("ssh timeout".to_owned()),
        discord_message: None,
        discord_message_id: None,
        say_request: None,
    })
    .unwrap();
    fx.commit_alarm(s1);

    // Step with neither outcome tag ("outcome unknown").
    let unknown_step = entity! {
        metadata::tag: &KIND_STEP,
        alarm_attrs::of: real_alarm,
        alarm_attrs::rung: RUNG_MAC_SOUND,
        metadata::started_at: alarm::point_at(t0 + 130 * SECOND).unwrap(),
    };
    fx.commit_alarm(unknown_step);

    // Check OPEN alarm_show parity (by 8-hex prefix).
    let prefix = format!("{real_alarm:x}")[..8].to_owned();
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"id": prefix})).unwrap(),
        fx.call_hosted("alarm_show", &json!({"id": prefix})).unwrap()
    );

    // Add note, relayed ack, and false-alarm resolve; verify closed parity.
    let (n1, _) = alarm::note_fragment(&Note {
        alarm: real_alarm,
        by: grace,
        at: t0 + 140 * SECOND,
        text: "snapshot pinned on node-b".to_owned(),
    })
    .unwrap();
    fx.commit_alarm(n1);

    let (a1, _) = alarm::ack_fragment(&Ack {
        alarm: real_alarm,
        by: grace,
        via: VIA_RELAYED,
        at: t0 + 180 * SECOND,
        discord_message: None,
        note: Some("Alan said 'got it' in #general".to_owned()),
    })
    .unwrap();
    fx.commit_alarm(a1);

    let (r1, _) = alarm::resolve_fragment(&Resolve {
        alarm: real_alarm,
        by: ada,
        at: t0 + 240 * SECOND,
        reason: "scratch copy, not live pile".to_owned(),
        false_alarm: true,
    })
    .unwrap();
    fx.commit_alarm(r1);

    let guest_real = fx
        .call_guest(SYM_SHOW, false, &json!({"id": format!("{real_alarm:x}")}))
        .unwrap();
    let hosted_real = fx
        .call_hosted("alarm_show", &json!({"id": format!("{real_alarm:x}")}))
        .unwrap();
    assert_eq!(guest_real, hosted_real);
    assert!(guest_real.text.contains("closed"));
    assert!(guest_real.text.contains("step t+2s colony delivered on node-a"));
    assert!(guest_real
        .text
        .contains("step t+65s mac-notify FAILED on node-c: ssh timeout"));
    assert!(guest_real
        .text
        .contains("step t+130s mac-sound outcome unknown"));
    assert!(guest_real
        .text
        .contains("ack by grace via relayed: Alan said 'got it' in #general"));
    assert!(guest_real
        .text
        .contains("false-alarm resolve by ada: scratch copy, not live pile"));

    // 2. TEST alarm with a missing/unreadable text blob (`(text not here yet)`)
    //    and a non-UTF-8 blob on host.
    let (test_frag, test_alarm) = alarm::raise_fragment(&Raise {
        raiser: ada,
        for_person: alan,
        class: CLASS_HUNG_HOST,
        host: "node-b".to_owned(),
        raised_at: t0 + 600 * SECOND,
        what: "drill".to_owned(),
        decays: "none".to_owned(),
        evidence: "test".to_owned(),
        incident: None,
        test: true,
    })
    .unwrap();
    fx.commit_alarm(test_frag);

    let bad_utf8: Blob<RawBytes> = Blob::new(Bytes::from_source(vec![0xffu8, 0xfeu8, 0x80u8]));
    let bad_utf8_handle: Inline<Handle<UTF8String>> = Inline::new(bad_utf8.get_handle().raw);
    let missing_handle: Inline<Handle<UTF8String>> = Inline::new([0x44u8; 32]);
    let mut extra = Fragment::empty();
    extra += entity! {
        triblespace::prelude::ExclusiveId::force_ref(&test_alarm) @
            quota_attrs::host: bad_utf8_handle,
            alarm_attrs::incident: missing_handle,
    };
    fx.storage
        .with_store(|store, _, _| {
            let _: Inline<Handle<RawBytes>> = store.put(bad_utf8).map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok(())
        })
        .unwrap();
    fx.commit_alarm(extra);

    let guest_test = fx
        .call_guest(SYM_SHOW, false, &json!({"id": format!("{test_alarm:x}")}))
        .unwrap();
    let hosted_test = fx
        .call_hosted("alarm_show", &json!({"id": format!("{test_alarm:x}")}))
        .unwrap();
    assert_eq!(guest_test, hosted_test);
    assert!(guest_test.text.contains("TEST OPEN"));
    assert!(guest_test.text.contains("(text not here yet)"));
}

#[test]
fn alarm_guest_writes_ack_resolve_note_and_already_closed_match_hosted() {
    let fx = AlarmFixture::new();
    let (ada, _) = fx.add_person("ada", &["Ada"]);
    let (alan, _) = fx.add_person("alan", &["Alan"]);
    let (grace, _) = fx.add_person("grace", &["Grace"]);

    let t0 = 1_797_966_037i128 * SECOND;
    let (raise_frag, alarm_id) = alarm::raise_fragment(&Raise {
        raiser: ada,
        for_person: alan,
        class: CLASS_HUNG_HOST,
        host: "node-a".to_owned(),
        raised_at: t0,
        what: "sync wedged".to_owned(),
        decays: "15m".to_owned(),
        evidence: "journal stalled".to_owned(),
        incident: None,
        test: false,
    })
    .unwrap();
    fx.commit_alarm(raise_frag);

    let prefix = format!("{alarm_id:x}")[..8].to_owned();

    // 1. Guest note on OPEN alarm (using alias "Grace").
    let note_out = fx
        .call_guest(
            SYM_NOTE,
            true,
            &json!({"id": prefix, "from": "Grace", "text": "checking host now"}),
        )
        .unwrap();
    assert!(note_out.text.starts_with("note "));
    assert!(note_out
        .text
        .contains(&format!("recorded on alarm {prefix}")));
    assert!(!note_out.text.contains("(it was already closed)"));

    // 2. Guest relayed ack closes the alarm (was open -> no already-closed suffix).
    let ack_out = fx
        .call_guest(
            SYM_ACK,
            true,
            &json!({
                "id": prefix,
                "from": "Ada",
                "via": "relayed",
                "evidence": "Alan acknowledged in #general"
            }),
        )
        .unwrap();
    assert!(ack_out.text.starts_with("ack "));
    assert!(ack_out
        .text
        .contains(&format!("recorded on alarm {prefix}")));
    assert!(!ack_out.text.contains("(it was already closed)"));

    // 3. Guest resolve on now-closed alarm carries "(it was already closed)".
    let resolve_out = fx
        .call_guest(
            SYM_RESOLVE,
            true,
            &json!({
                "id": prefix,
                "from": "ada",
                "reason": "restarted owner cleanly",
                "false_alarm": false
            }),
        )
        .unwrap();
    assert!(resolve_out.text.starts_with("resolve "));
    assert!(resolve_out
        .text
        .contains(&format!("recorded on alarm {prefix} (it was already closed)")));

    // 4. Guest note after close also carries "(it was already closed)".
    let note2_out = fx
        .call_guest(
            SYM_NOTE,
            true,
            &json!({"id": prefix, "from": "Alan", "text": "all good"}),
        )
        .unwrap();
    assert!(note2_out.text.starts_with("note "));
    assert!(note2_out
        .text
        .contains(&format!("recorded on alarm {prefix} (it was already closed)")));

    // 5. Cross-compat: hosted alarm_show matches guest alarm_show byte-for-byte
    //    after all four guest writes!
    let guest_show = fx
        .call_guest(SYM_SHOW, false, &json!({"id": prefix}))
        .unwrap();
    let hosted_show = fx
        .call_hosted("alarm_show", &json!({"id": prefix}))
        .unwrap();
    assert_eq!(guest_show, hosted_show);
    assert!(hosted_show.text.contains("checking host now"));
    assert!(hosted_show
        .text
        .contains("ack by ada via relayed: Alan acknowledged in #general"));
    assert!(hosted_show
        .text
        .contains("resolve by ada: restarted owner cleanly"));
    assert!(hosted_show.text.contains("note by alan: all good"));

    // Also verify default `via` = "cli" works.
    let cli_ack = fx
        .call_guest(
            SYM_ACK,
            true,
            &json!({"id": prefix, "from": "Alan"}),
        )
        .unwrap();
    assert!(cli_ack.text.contains("(it was already closed)"));
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"id": prefix}))
            .unwrap(),
        fx.call_hosted("alarm_show", &json!({"id": prefix}))
            .unwrap()
    );
    let _ = grace;
}

#[test]
fn alarm_guest_refuses_invalid_args_retired_person_and_read_only_pin() {
    let fx = AlarmFixture::new();
    let (ada, _) = fx.add_person("ada", &["Ada"]);
    let (alan, _) = fx.add_person("alan", &[]);
    let (ghost, ghost_lc) = fx.add_person("ghost", &[]);
    fx.retire_person(ghost, ghost_lc);

    let t0 = 1_797_966_037i128 * SECOND;
    let (raise_frag, alarm_id) = alarm::raise_fragment(&Raise {
        raiser: ada,
        for_person: alan,
        class: CLASS_DATA_LOSS,
        host: "node-a".to_owned(),
        raised_at: t0,
        what: "test".to_owned(),
        decays: "10m".to_owned(),
        evidence: "ev".to_owned(),
        incident: None,
        test: true,
    })
    .unwrap();
    fx.commit_alarm(raise_frag);
    let hex_id = format!("{alarm_id:x}");
    let before = fx.alarm_foundations_count();

    // Unknown field rejected on all 4 tools.
    assert!(fx
        .call_guest(SYM_SHOW, false, &json!({"id": hex_id, "extra": 1}))
        .is_err());
    assert!(fx
        .call_guest(SYM_ACK, true, &json!({"id": hex_id, "from": "Ada", "extra": 1}))
        .is_err());
    assert!(fx
        .call_guest(
            SYM_RESOLVE,
            true,
            &json!({"id": hex_id, "from": "Ada", "reason": "ok", "extra": 1})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_NOTE,
            true,
            &json!({"id": hex_id, "from": "Ada", "text": "ok", "extra": 1})
        )
        .is_err());

    // Empty from, invalid via, relayed without evidence, empty reason/text, retired from, missing alarm.
    assert!(fx
        .call_guest(SYM_ACK, true, &json!({"id": hex_id, "from": "   "}))
        .is_err());
    assert!(fx
        .call_guest(
            SYM_ACK,
            true,
            &json!({"id": hex_id, "from": "Ada", "via": "pigeon"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_ACK,
            true,
            &json!({"id": hex_id, "from": "Ada", "via": "relayed"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_ACK,
            true,
            &json!({"id": hex_id, "from": "Ada", "via": "relayed", "evidence": "  "})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_RESOLVE,
            true,
            &json!({"id": hex_id, "from": "Ada", "reason": "   "})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_NOTE,
            true,
            &json!({"id": hex_id, "from": "Ada", "text": "   "})
        )
        .is_err());
    assert!(fx
        .call_guest(SYM_ACK, true, &json!({"id": hex_id, "from": "ghost"}))
        .is_err());
    assert!(fx
        .call_guest(SYM_SHOW, false, &json!({"id": "deadbeef"}))
        .is_err());

    // Read-only pin refuses writes without committing anything.
    assert!(fx
        .call_guest(SYM_NOTE, false, &json!({"id": hex_id, "from": "Ada", "text": "nope"}))
        .is_err());
    assert!(fx
        .call_guest(SYM_ACK, false, &json!({"id": hex_id, "from": "Ada"}))
        .is_err());
    assert!(fx
        .call_guest(
            SYM_RESOLVE,
            false,
            &json!({"id": hex_id, "from": "Ada", "reason": "nope"})
        )
        .is_err());

    assert_eq!(fx.alarm_foundations_count(), before);
}

#[test]
fn alarm_guest_partial_cover_stays_tolerant_and_surfaces_unread_notes() {
    let fx = AlarmFixture::new();
    let (ada, _) = fx.add_person("ada", &["Ada"]);
    let (alan, _) = fx.add_person("alan", &[]);
    let t0 = 1_797_966_037i128 * SECOND;

    let (f1, visible_alarm) = alarm::raise_fragment(&Raise {
        raiser: ada,
        for_person: alan,
        class: CLASS_DATA_LOSS,
        host: "node-a".to_owned(),
        raised_at: t0,
        what: "visible alarm".to_owned(),
        decays: "1h".to_owned(),
        evidence: "e1".to_owned(),
        incident: None,
        test: false,
    })
    .unwrap();
    fx.commit_alarm(f1);

    // Commit a second alarm without updating Rank9 -> partial cover.
    let (f2, hidden_alarm) = alarm::raise_fragment(&Raise {
        raiser: ada,
        for_person: alan,
        class: CLASS_HUNG_HOST,
        host: "node-b".to_owned(),
        raised_at: t0 + 10 * SECOND,
        what: "hidden alarm".to_owned(),
        decays: "1h".to_owned(),
        evidence: "e2".to_owned(),
        incident: None,
        test: false,
    })
    .unwrap();
    let unread_handle = fx.raw_commit_alarm(f2);

    // Missing alarm error surfaces the unread foundation handle.
    let missing_err = fx
        .call_guest(SYM_SHOW, false, &json!({"id": format!("{hidden_alarm:x}")}))
        .unwrap_err();
    assert!(
        format!("{missing_err:#}").contains(&unread_handle),
        "expected unread handle {unread_handle} in error: {missing_err:#}"
    );

    // Visible alarm show succeeds and notes the unread foundation.
    let shown = fx
        .call_guest(SYM_SHOW, false, &json!({"id": format!("{visible_alarm:x}")}))
        .unwrap();
    assert!(shown.text.contains("visible alarm"));
    assert!(
        shown.notes.iter().any(|n| n.contains(&unread_handle)),
        "expected unread handle {unread_handle} in notes: {:?}",
        shown.notes
    );

    // Tolerant monotone writes (`note`, `ack`, `resolve`) succeed on the visible
    // alarm even while `unread_handle` is not yet indexed, and surface the note.
    let acked = fx
        .call_guest(
            SYM_ACK,
            true,
            &json!({"id": format!("{visible_alarm:x}"), "from": "alan"}),
        )
        .unwrap();
    assert!(acked.text.starts_with("ack "));
    assert!(
        acked.notes.iter().any(|n| n.contains(&unread_handle)),
        "expected unread handle {unread_handle} in ack notes: {:?}",
        acked.notes
    );
}

#[test]
fn alarm_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = AlarmFixture::new();
    let (ada, _) = fx.add_person("ada", &["Ada"]);
    let (alan, _) = fx.add_person("alan", &[]);

    let rust_tc = RustToolchain::discover().unwrap();
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("alarm-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let alarm_src_dir = guests_dir.join("alarm/src");
    let schemas_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let lib_src = std::fs::read_to_string(alarm_src_dir.join("lib.rs"))
        .unwrap()
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/alarm.rs"]"#,
            r#"#[path = "alarm_schema.rs"]"#,
        )
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/message.rs"]"#,
            r#"#[path = "message_schema.rs"]"#,
        )
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/quota.rs"]"#,
            r#"#[path = "quota_schema.rs"]"#,
        )
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/relations.rs"]"#,
            r#"#[path = "relations_schema.rs"]"#,
        );
    let alarm_schema_src = std::fs::read_to_string(schemas_dir.join("alarm.rs")).unwrap();
    let message_schema_src = std::fs::read_to_string(schemas_dir.join("message.rs")).unwrap();
    let quota_schema_src = std::fs::read_to_string(schemas_dir.join("quota.rs")).unwrap();
    let relations_schema_src = std::fs::read_to_string(schemas_dir.join("relations.rs")).unwrap();

    let (h_lib, h_alarm, h_msg, h_quota, h_rel) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_alarm: Inline<Handle<UTF8String>> = store
                .put(alarm_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_msg: Inline<Handle<UTF8String>> = store
                .put(message_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_quota: Inline<Handle<UTF8String>> = store
                .put(quota_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_rel: Inline<Handle<UTF8String>> = store
                .put(relations_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_alarm, h_msg, h_quota, h_rel))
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
                path: "alarm_schema.rs",
                blob_handle: h_alarm,
            },
            RustSourceFile {
                path: "message_schema.rs",
                blob_handle: h_msg,
            },
            RustSourceFile {
                path: "quota_schema.rs",
                blob_handle: h_quota,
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
            ("alarm_schema.rs", alarm_schema_src),
            ("message_schema.rs", message_schema_src),
            ("quota_schema.rs", quota_schema_src),
            ("relations_schema.rs", relations_schema_src),
        ],
        scratch.path(),
    )
    .expect("compile alarm guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    let t0 = 1_797_966_037i128 * SECOND;
    let (raise_frag, alarm_id) = alarm::raise_fragment(&Raise {
        raiser: ada,
        for_person: alan,
        class: CLASS_DATA_LOSS,
        host: "node-a".to_owned(),
        raised_at: t0,
        what: "kit compile check".to_owned(),
        decays: "30m".to_owned(),
        evidence: "verified".to_owned(),
        incident: None,
        test: true,
    })
    .unwrap();
    fx.commit_alarm(raise_frag);

    let (step_frag, _) = alarm::step_fragment(&Step {
        alarm: alarm_id,
        rung: RUNG_DISCORD_MENTION,
        host: "node-a".to_owned(),
        started: t0 + 5 * SECOND,
        finished: t0 + 6 * SECOND,
        outcome: Outcome::Delivered,
        discord_message: None,
        discord_message_id: None,
        say_request: None,
    })
    .unwrap();
    fx.commit_alarm(step_frag);

    let hex_id = format!("{alarm_id:x}");
    fx.call_guest(
        SYM_NOTE,
        true,
        &json!({"id": hex_id, "from": "Ada", "text": "compiled from kit"}),
    )
    .unwrap();
    fx.call_guest(SYM_ACK, true, &json!({"id": hex_id, "from": "alan"}))
        .unwrap();
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"id": hex_id}))
            .unwrap(),
        fx.call_hosted("alarm_show", &json!({"id": hex_id}))
            .unwrap()
    );
}
