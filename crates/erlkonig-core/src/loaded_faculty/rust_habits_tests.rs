//! Pure-pile Habits faculty tools (`habit_add`, `habit_show`, `habit_done`,
//! `habit_pause`, `habit_resume`, `habit_check`) as a native Rust guest
//! (`guests/habits`), verified byte-for-byte against hosted
//! `faculties::habits::mcp::Habits`, including:
//! - literal `script`, no-script, and `script_file_id` (exact 32-hex Files
//!   entity ID and single-file import ID; directory/folder/hash/prefix
//!   refusals; zero `FILES_ROLE` requirement for literal-only calls),
//! - `workspace_dispatch::prepare_host_input` (`ScriptPath::from_arguments`)
//!   boundary for `script_path`,
//! - optional `RELATIONS` role (exact 32-hex persona IDs without Relations;
//!   active and retired Relations label resolution matching `include_retired=true`),
//! - revision supersession, label sharing, superseded-history read vs mutation
//!   refusal, multi-reading definitions, activation forks & reconciliation,
//! - non-evaluating `habit_check` open-world audit parity across all note
//!   classes plus non-poisoning missing-blob handling (`OP_TRY_GET_BLOB`),
//! - partial-cover tolerance, read-only enforcement, invalid-argument refusals,
//!   and compilation via the default `RustDepKit`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::files::operations::Files as FilesOps;
use faculties::habits::{self, mcp as hosted_mcp, DeclaredState};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::relations::{ProfileInput, Relations as RelationsOps};
use faculties::schemas::files::{file as file_attrs, DEFAULT_SCOPE_ID as FILES};
use faculties::schemas::habit::{
    attrs as habit_attrs, DEFAULT_SCOPE_ID as HABIT, KIND_DONE_ID, KIND_HABIT_ID, KIND_STATE_ID,
};
use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS;
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::{RawBytes, SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
use triblespace::prelude::{genid, ExclusiveId, Fragment, Id, Inline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_ADD: &str = "erlkonig_habit_add";
const SYM_SHOW: &str = "erlkonig_habit_show";
const SYM_DONE: &str = "erlkonig_habit_done";
const SYM_PAUSE: &str = "erlkonig_habit_pause";
const SYM_RESUME: &str = "erlkonig_habit_resume";
const SYM_CHECK: &str = "erlkonig_habit_check";

const ALL_SYMBOLS: [&str; 6] = [
    SYM_ADD, SYM_SHOW, SYM_DONE, SYM_PAUSE, SYM_RESUME, SYM_CHECK,
];

/// Build the `erlkonig-habits-guest` cdylib once per test binary.
static HABITS_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-habits-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-habits-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_habits_guest.dylib"
    } else {
        "liberlkonig_habits_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct HabitsFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    habit_source: Collection<SimpleArchive>,
    relations_source: Collection<SimpleArchive>,
    files_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Habits,
    relations: RelationsOps,
    files: FilesOps,
    workspace_id: Id,
    guest: Arc<LoadedFaculty>,
}

impl HabitsFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let (habit_source, relations_source, files_source) = storage
            .with_store(|store, signer, _| {
                let habit_source: Collection<SimpleArchive> = store
                    .collection("habit", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                let relations_source: Collection<SimpleArchive> = store
                    .collection("relations", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                let files_source: Collection<SimpleArchive> = store
                    .collection("files", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok((habit_source, relations_source, files_source))
            })
            .unwrap();

        let scoped = storage.with_collections(BTreeMap::from([
            (HABIT, habit_source.into()),
            (RELATIONS, relations_source.into()),
            (FILES, files_source.into()),
        ]));
        let hosted = hosted_mcp::Habits::with_storage(scoped.clone());
        let relations = RelationsOps::with_storage(scoped.clone());
        let files = FilesOps::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xA9; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &HABITS_IMAGE),
            &HABITS_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: scoped,
            habit_source,
            relations_source,
            files_source,
            hosted,
            relations,
            files,
            workspace_id: genid().id,
            guest,
        }
    }

    fn commit_habit(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.habit_source, fragment)?;
                writer.ensure_downstream(self.habit_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_habit(&self, fragment: Fragment) {
        self.storage
            .with_store(|store, signer, _| {
                store
                    .commit(self.habit_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(())
            })
            .unwrap();
    }

    fn habit_foundation_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot()?;
                let admitted = self.habit_source.admitted(&snap)?;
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
        if read_roles.contains(&HABIT) {
            routes.insert(HABIT, self.habit_source.into());
        }
        if read_roles.contains(&RELATIONS) {
            routes.insert(RELATIONS, self.relations_source.into());
        }
        if read_roles.contains(&FILES) {
            routes.insert(FILES, self.files_source.into());
        }
        let host = ScopedWorkspaceHost {
            workspace_id: self.workspace_id,
            allowed_roles: read_roles,
            allowed_write_roles: if writable {
                BTreeSet::from([HABIT])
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
        self.call_guest_roles(symbol, BTreeSet::from([HABIT, RELATIONS, FILES]), writable, args)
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

fn extract_bracket_id(line: &str) -> String {
    let start = line.find('[').expect("opening bracket") + 1;
    let end = line[start..].find(']').expect("closing bracket") + start;
    line[start..end].to_owned()
}

#[test]
fn habits_guest_add_show_done_pause_resume_check_match_hosted_byte_for_byte() {
    let fx = HabitsFixture::new();

    // 1. Empty habit_check matches hosted byte-for-byte (exact uppercase collection handle).
    assert_eq!(
        fx.call_guest(SYM_CHECK, false, &json!({})).unwrap(),
        fx.call_hosted("habit_check", &json!({})).unwrap()
    );

    // 2. Add two Relations people: one active (with alias) and one retired.
    let active_person = fx
        .relations
        .add(
            ProfileInput {
                label: "Fern".into(),
                aliases: vec!["fernie".into()],
                ..Default::default()
            },
            None,
            &[],
        )
        .unwrap()
        .person;
    let retired_person = fx
        .relations
        .add(
            ProfileInput {
                label: "Moss".into(),
                ..Default::default()
            },
            None,
            &[],
        )
        .unwrap()
        .person;
    fx.relations
        .retire(&format!("{retired_person:x}"))
        .unwrap();

    // 3. Global habit with literal script: guest creates it; repeat matches hosted `already present` with 0 new foundations.
    let script_args = json!({
        "label": "sweep",
        "when": "when @script --due",
        "nudge": "run the sweep check",
        "script": "#!/bin/sh\nexit 0\n"
    });
    let g_add1 = fx.call_guest(SYM_ADD, true, &script_args).unwrap();
    let id1 = extract_bracket_id(&g_add1.text);
    assert!(g_add1.text.starts_with(&format!("added sweep [{id1}] · cooldown 3600s · script ")));
    assert!(g_add1.text.contains("  personas: everyone\n"));

    let foundations_after_add1 = fx.habit_foundation_count();
    let g_dup = fx.call_guest(SYM_ADD, true, &script_args).unwrap();
    let h_dup = fx.call_hosted("habit_add", &script_args).unwrap();
    assert_eq!(g_dup, h_dup);
    assert_eq!(fx.habit_foundation_count(), foundations_after_add1);

    // 4. Sharing label + persona resolution (active alias + retired label + duplicate exact hex ID).
    let share_args = json!({
        "label": "sweep",
        "when": "every 2h",
        "nudge": "check sweep again",
        "personas": ["fernie", format!("{active_person:x}"), "Moss"]
    });
    let g_add2 = fx.call_guest(SYM_ADD, true, &share_args).unwrap();
    let id2 = extract_bracket_id(&g_add2.text);
    assert!(g_add2.text.contains(&format!(
        "  note: 1 other live Habit(s) share this label and remain live: {id1}\n"
    )));
    assert!(g_add2.text.contains("        add `--supersedes <id>` if this revision replaces one.\n"));
    let mut expected_personas = vec![active_person, retired_person];
    expected_personas.sort_unstable();
    assert!(g_add2.text.contains(&format!(
        "  personas: {:x}, {:x}\n",
        expected_personas[0], expected_personas[1]
    )));

    // 5. Supersede both live revisions (one by 8-char prefix, one by exact ID) + an unseen full 32-hex predecessor.
    let unseen_pred = Id::new([0xC7; 16]).unwrap();
    let rev_args = json!({
        "label": "sweep-v2",
        "when": "every 4h",
        "nudge": "consolidated sweep",
        "supersedes": [&id1[..8], id2.clone(), format!("{unseen_pred:x}")]
    });
    let g_add3 = fx.call_guest(SYM_ADD, true, &rev_args).unwrap();
    let id3 = extract_bracket_id(&g_add3.text);
    assert!(g_add3.text.contains(&format!("  supersedes [{id1}]\n")));
    assert!(g_add3.text.contains(&format!("  supersedes [{id2}]\n")));
    assert!(g_add3.text.contains(&format!("  supersedes [{unseen_pred:x}]\n")));

    // 6. `habit_show` parity: live label, superseded revision by exact ID, and old renamed label history.
    for selector in ["sweep-v2", id1.as_str(), id2.as_str(), id3.as_str()] {
        assert_eq!(
            fx.call_guest(SYM_SHOW, false, &json!({"habit": selector})).unwrap(),
            fx.call_hosted("habit_show", &json!({"habit": selector})).unwrap(),
            "habit_show mismatch for {selector}"
        );
    }
    // Old label `sweep` has 2 superseded revisions and 0 live -> ambiguous history error on both.
    assert!(fx.call_guest(SYM_SHOW, false, &json!({"habit": "sweep"})).is_err());
    assert!(fx.call_hosted("habit_show", &json!({"habit": "sweep"})).is_err());

    // Renamed single superseded habit: old label resolves to superseded history on show, refused on done.
    let old_add = fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({"label": "old-name", "when": "every 1h", "nudge": "old"}),
        )
        .unwrap();
    let old_id = extract_bracket_id(&old_add.text);
    fx.call_guest(
        SYM_ADD,
        true,
        &json!({
            "label": "new-name",
            "when": "every 1h",
            "nudge": "new",
            "supersedes": [old_id.clone()]
        }),
    )
    .unwrap();
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"habit": "old-name"})).unwrap(),
        fx.call_hosted("habit_show", &json!({"habit": "old-name"})).unwrap()
    );
    assert!(fx.call_guest(SYM_DONE, true, &json!({"habit": "old-name"})).is_err());

    // 7. `habit_done` via guest: line format matches, completion visible in hosted `habit_check`.
    let g_done = fx.call_guest(SYM_DONE, true, &json!({"habit": "sweep-v2"})).unwrap();
    assert!(g_done.text.starts_with("done sweep-v2 [") && g_done.text.ends_with("]\n"));
    assert_eq!(
        fx.call_guest(SYM_CHECK, false, &json!({})).unwrap(),
        fx.call_hosted("habit_check", &json!({})).unwrap()
    );

    // 8. `habit_pause` / `habit_resume` lifecycle + idempotent no-op + fork reconciliation.
    let before_noop_resume = fx.habit_foundation_count();
    assert_eq!(
        fx.call_guest(SYM_RESUME, true, &json!({"habit": "sweep-v2"})).unwrap(),
        fx.call_hosted("habit_resume", &json!({"habit": "sweep-v2"})).unwrap()
    );
    assert_eq!(fx.habit_foundation_count(), before_noop_resume);

    let g_pause = fx.call_guest(SYM_PAUSE, true, &json!({"habit": "sweep-v2"})).unwrap();
    assert!(g_pause.text.starts_with("paused sweep-v2 [") && g_pause.text.ends_with("]\n"));
    let before_noop_pause = fx.habit_foundation_count();
    assert_eq!(
        fx.call_guest(SYM_PAUSE, true, &json!({"habit": "sweep-v2"})).unwrap(),
        fx.call_hosted("habit_pause", &json!({"habit": "sweep-v2"})).unwrap()
    );
    assert_eq!(fx.habit_foundation_count(), before_noop_pause);

    // Inject a concurrent `Active` state assertion without superseding the `Paused` head -> fork!
    let id3_parsed = Id::from_hex(&id3).unwrap();
    let (fork_frag, _) = habits::state_fragment(
        id3_parsed,
        DeclaredState::Active,
        &[],
        faculties::clock::point_now().unwrap(),
    )
    .unwrap();
    fx.commit_habit(fork_frag);
    // Reconciling via `habit_resume` must emit a new assertion superseding both heads.
    let g_reconcile = fx.call_guest(SYM_RESUME, true, &json!({"habit": "sweep-v2"})).unwrap();
    assert!(g_reconcile.text.starts_with("active sweep-v2 ["));
    // Immediately following `habit_resume` is now `already active`.
    assert_eq!(
        fx.call_guest(SYM_RESUME, true, &json!({"habit": "sweep-v2"})).unwrap(),
        fx.call_hosted("habit_resume", &json!({"habit": "sweep-v2"})).unwrap()
    );

    // 9. Open-world multi-reading definition + full `habit_check` audit parity across all note classes.
    let mut open_frag = Fragment::empty();
    let l_multi = open_frag.put("multi".to_owned());
    let c1 = open_frag.put("every 1h".to_owned());
    let c2 = open_frag.put("not-a-condition".to_owned());
    let n_multi = open_frag.put("multi nudge".to_owned());
    let multi_id = genid().id;
    open_frag += entity! { ExclusiveId::force_ref(&multi_id) @
        metadata::tag: &KIND_HABIT_ID,
        habit_attrs::label: l_multi,
        habit_attrs::condition: c1,
        habit_attrs::condition: c2,
        habit_attrs::nudge: n_multi,
    };
    // Incomplete Habit-tagged entity (no label/condition/nudge).
    let incomplete_id = genid().id;
    open_frag += entity! { ExclusiveId::force_ref(&incomplete_id) @
        metadata::tag: &KIND_HABIT_ID,
    };
    // Script mismatch definition (`@script` without script).
    let bad_script_id = genid().id;
    let l_bad = open_frag.put("missing-script".to_owned());
    let c_bad = open_frag.put("when @script".to_owned());
    let n_bad = open_frag.put("nudge".to_owned());
    open_frag += entity! { ExclusiveId::force_ref(&bad_script_id) @
        metadata::tag: &KIND_HABIT_ID,
        habit_attrs::label: l_bad,
        habit_attrs::condition: c_bad,
        habit_attrs::nudge: n_bad,
    };
    // Waiting completion + waiting state assertion for an unknown definition ID.
    let ghost_habit = genid().id;
    let now_point = faculties::clock::point_now().unwrap();
    let (wait_done, _) = habits::completion_fragment(ghost_habit, now_point).unwrap();
    open_frag += wait_done;
    let ghost_pred = genid().id;
    let (wait_state, _) =
        habits::state_fragment(ghost_habit, DeclaredState::Paused, &[ghost_pred], now_point)
            .unwrap();
    open_frag += wait_state;
    // Untimed (inverted) completion interval.
    let mut inverted_raw = [0u8; 32];
    inverted_raw[0..16].copy_from_slice(&[0xFF; 16]);
    inverted_raw[16..32].copy_from_slice(&[0x00; 16]);
    let inverted = Inline::<NsTAIInterval>::new(inverted_raw);
    let bad_done_id = genid().id;
    open_frag += entity! { ExclusiveId::force_ref(&bad_done_id) @
        metadata::tag: &KIND_DONE_ID,
        habit_attrs::of: &id3_parsed,
        metadata::created_at: inverted,
    };
    // Unknown state word.
    let unknown_state_id = genid().id;
    let bogus_word = open_frag.put("snoozed".to_owned());
    open_frag += entity! { ExclusiveId::force_ref(&unknown_state_id) @
        metadata::tag: &KIND_STATE_ID,
        habit_attrs::of: &id3_parsed,
        habit_attrs::state: bogus_word,
        metadata::created_at: now_point,
    };
    // Predecessor cycle on a separate track.
    let cyc_habit = genid().id;
    let cyc_a = genid().id;
    let cyc_b = genid().id;
    let active_word = open_frag.put("active".to_owned());
    open_frag += entity! { ExclusiveId::force_ref(&cyc_a) @
        metadata::tag: &KIND_STATE_ID,
        habit_attrs::of: &cyc_habit,
        habit_attrs::state: active_word,
        metadata::supersedes: &cyc_b,
        metadata::created_at: now_point,
    };
    open_frag += entity! { ExclusiveId::force_ref(&cyc_b) @
        metadata::tag: &KIND_STATE_ID,
        habit_attrs::of: &cyc_habit,
        habit_attrs::state: active_word,
        metadata::supersedes: &cyc_a,
        metadata::created_at: now_point,
    };
    fx.commit_habit(open_frag);

    // Multi-reading `habit_show` parity (`reading 2 of 2`).
    let g_multi_show = fx.call_guest(SYM_SHOW, false, &json!({"habit": "multi"})).unwrap();
    let h_multi_show = fx.call_hosted("habit_show", &json!({"habit": "multi"})).unwrap();
    assert_eq!(g_multi_show, h_multi_show);
    assert!(g_multi_show.text.contains("reading 2 of 2"));

    // Full `habit_check` parity across all open-world audit notes!
    let g_check = fx.call_guest(SYM_CHECK, false, &json!({})).unwrap();
    let h_check = fx.call_hosted("habit_check", &json!({})).unwrap();
    assert_eq!(g_check, h_check);
    assert!(g_check.notes.iter().any(|n| n.contains("no complete text label")));
    assert!(g_check.notes.iter().any(|n| n.contains("has 2 conditions")));
    assert!(g_check.notes.iter().any(|n| n.contains("does not parse")));
    assert!(g_check.notes.iter().any(|n| n.contains("carries no script")));
    assert!(g_check.notes.iter().any(|n| n.contains("completion(s) name")));
    assert!(g_check.notes.iter().any(|n| n.contains("does not decode as an interval")));
    assert!(g_check.notes.iter().any(|n| n.contains("state this reader does not know")));
    assert!(g_check.notes.iter().any(|n| n.contains("cites predecessor")));
    assert!(g_check.notes.iter().any(|n| n.contains("predecessor cycle")));

    // 10. Non-poisoning missing-blob handling in `habit_check` (`OP_TRY_GET_BLOB`):
    //     commit a Habit definition referencing a script blob handle whose bytes are NOT in the pile.
    let missing_blob_habit = genid().id;
    let fake_script_handle = Inline::<Handle<RawBytes>>::new([0x5A; 32]);
    let mut missing_frag = Fragment::empty();
    let l_m = missing_frag.put("missing-blob".to_owned());
    let c_m = missing_frag.put("when @script".to_owned());
    let n_m = missing_frag.put("nudge".to_owned());
    missing_frag += entity! { ExclusiveId::force_ref(&missing_blob_habit) @
        metadata::tag: &KIND_HABIT_ID,
        habit_attrs::label: l_m,
        habit_attrs::condition: c_m,
        habit_attrs::nudge: n_m,
        habit_attrs::script: fake_script_handle,
    };
    fx.commit_habit(missing_frag);

    let g_check_missing = fx.call_guest(SYM_CHECK, false, &json!({})).unwrap();
    let h_check_missing = fx.call_hosted("habit_check", &json!({})).unwrap();
    assert_eq!(g_check_missing.text, h_check_missing.text);
    assert_eq!(g_check_missing.notes.len(), h_check_missing.notes.len());
    assert!(g_check_missing.notes.iter().any(|n| {
        n.contains(&format!("definition {missing_blob_habit:x} cannot be read here:"))
            && n.contains("script blob")
    }));
}

#[test]
fn habits_guest_script_file_id_and_optional_role_boundaries() {
    let fx = HabitsFixture::new();

    // 1. Literal-only and no-script `habit_add` (and exact 32-hex persona ID) MUST succeed
    //    when ONLY the Habit role is present (neither Files nor Relations configured).
    let only_habit = BTreeSet::from([HABIT]);
    let direct_persona = genid().id;
    let literal_res = fx
        .call_guest_roles(
            SYM_ADD,
            only_habit.clone(),
            true,
            &json!({
                "label": "literal-only",
                "when": "when @script --check",
                "nudge": "run literal",
                "script": "#!/bin/sh\necho ok\n",
                "personas": [format!("{direct_persona:x}")]
            }),
        )
        .unwrap();
    assert!(literal_res.text.starts_with("added literal-only ["));
    assert!(literal_res
        .text
        .contains(&format!("  personas: {direct_persona:x}\n")));

    let no_script_res = fx
        .call_guest_roles(
            SYM_ADD,
            only_habit.clone(),
            true,
            &json!({
                "label": "cadence-only",
                "when": "every 30m",
                "nudge": "breathe"
            }),
        )
        .unwrap();
    assert!(no_script_res.text.starts_with("added cadence-only ["));

    // Non-hex persona label without Relations role -> refused (`unconfigured`), 0 commits.
    let before = fx.habit_foundation_count();
    let err = fx
        .call_guest_roles(
            SYM_ADD,
            only_habit.clone(),
            true,
            &json!({
                "label": "needs-rel",
                "when": "every 1h",
                "nudge": "hi",
                "personas": ["Fern"]
            }),
        )
        .unwrap_err();
    assert!(format!("{err:#}").contains("unconfigured"), "{err:#}");
    assert_eq!(fx.habit_foundation_count(), before);

    // 2. Import a single file AND a directory tree into Files so we have:
    //    - exact 32-hex single-file entity ID
    //    - exact 32-hex single-file import ID
    //    - exact 32-hex folder import ID
    //    - exact 32-hex directory entity ID
    //    - exact 64-hex content hash
    let tmp = tempfile::tempdir().unwrap();
    let script_path = tmp.path().join("check.sh");
    let script_bytes = b"#!/bin/sh\n# carried from files\nexit 0\n";
    std::fs::write(&script_path, script_bytes).unwrap();
    let mut single_report = String::new();
    fx.files
        .add_path(
            &script_path,
            None,
            &[],
            false,
            &mut Out::new(&mut |part| {
                if let Part::Text { text } = part {
                    single_report.push_str(&text);
                }
                Ok(())
            }),
        )
        .unwrap();
    let single_import_id = single_report
        .lines()
        .find_map(|l| l.strip_prefix("Import: "))
        .unwrap()
        .trim()
        .to_owned();
    let single_file_id = fx
        .files
        .add_bytes(
            Bytes::from(script_bytes.to_vec()),
            "check_direct.sh",
            "text/x-shellscript",
            &[],
        )
        .unwrap();
    let single_file_hex = format!("{single_file_id:x}");

    let folder = tmp.path().join("scripts_dir");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("a.sh"), b"#!/bin/sh\nexit 0\n").unwrap();
    let mut folder_report = String::new();
    fx.files
        .add_path(
            &folder,
            None,
            &[],
            false,
            &mut Out::new(&mut |part| {
                if let Part::Text { text } = part {
                    folder_report.push_str(&text);
                }
                Ok(())
            }),
        )
        .unwrap();
    let folder_import_id = folder_report
        .lines()
        .find_map(|l| l.strip_prefix("Import: "))
        .unwrap()
        .trim()
        .to_owned();
    let folder_import_parsed = Id::from_hex(&folder_import_id).unwrap();
    let folder_root_id = fx
        .storage
        .with_store(|store, _, _| {
            let snap = store.snapshot()?;
            let (facts, _) = faculties::storage::stored_facts_read(&snap, fx.files_source)?;
            let root = triblespace::macros::find!(
                r: Id,
                triblespace::macros::pattern!(&facts, [{ folder_import_parsed @ file_attrs::root: ?r }])
            )
            .next()
            .expect("folder import root directory entity");
            Ok(format!("{root:x}"))
        })
        .unwrap();

    // `script_file_id` without Files role -> refused (`unconfigured`), 0 commits.
    let before = fx.habit_foundation_count();
    let err = fx
        .call_guest_roles(
            SYM_ADD,
            only_habit,
            true,
            &json!({
                "label": "no-files-role",
                "when": "when @script",
                "nudge": "run",
                "script_file_id": single_file_hex.clone()
            }),
        )
        .unwrap_err();
    assert!(format!("{err:#}").contains("unconfigured"), "{err:#}");
    assert_eq!(fx.habit_foundation_count(), before);

    // `script_file_id` with exact Files entity ID -> succeeds and matches hosted `habit_show` + duplicate `habit_add`!
    let by_entity_args = json!({
        "label": "from-file-entity",
        "when": "when @script --entity",
        "nudge": "run entity script",
        "script_file_id": single_file_hex.clone()
    });
    let g_entity = fx
        .call_guest_roles(SYM_ADD, BTreeSet::from([HABIT, FILES]), true, &by_entity_args)
        .unwrap();
    assert!(g_entity.text.starts_with("added from-file-entity ["));
    // Hosted duplicate check proves exact same content-derived ID & script bytes!
    assert_eq!(
        fx.call_guest_roles(SYM_ADD, BTreeSet::from([HABIT, FILES]), true, &by_entity_args)
            .unwrap(),
        fx.call_hosted("habit_add", &by_entity_args).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"habit": "from-file-entity"}))
            .unwrap(),
        fx.call_hosted("habit_show", &json!({"habit": "from-file-entity"}))
            .unwrap()
    );

    // `script_file_id` with exact single-file import ID -> follows `file::root`, matches hosted!
    let by_import_args = json!({
        "label": "from-file-import",
        "when": "when @script --import",
        "nudge": "run import script",
        "script_file_id": single_import_id.clone()
    });
    let g_import = fx
        .call_guest_roles(SYM_ADD, BTreeSet::from([HABIT, FILES]), true, &by_import_args)
        .unwrap();
    assert!(g_import.text.starts_with("added from-file-import ["));
    assert_eq!(
        fx.call_guest_roles(SYM_ADD, BTreeSet::from([HABIT, FILES]), true, &by_import_args)
            .unwrap(),
        fx.call_hosted("habit_add", &by_import_args).unwrap()
    );

    // Directory entity ID and folder import ID -> refused with `NotAFile` wording, 0 commits.
    let before = fx.habit_foundation_count();
    for bad_id in [&folder_import_id, &folder_root_id] {
        let args = json!({
            "label": "bad-dir",
            "when": "when @script",
            "nudge": "nope",
            "script_file_id": bad_id
        });
        let g_err = fx.call_guest(SYM_ADD, true, &args).unwrap_err();
        let h_err = fx.call_hosted("habit_add", &args).unwrap_err();
        assert!(
            format!("{g_err:#}").contains("is a directory or folder import, not one file"),
            "guest err: {g_err:#}"
        );
        assert!(
            format!("{h_err:#}").contains("is a directory or folder import, not one file"),
            "hosted err: {h_err:#}"
        );
    }
    assert_eq!(fx.habit_foundation_count(), before);

    // 64-hex content hash and short prefix -> refused (never reaches unnamed blobs).
    let content_hash = habits::script_digest(script_bytes);
    assert_eq!(content_hash.len(), 64);
    for bad_id in [content_hash.as_str(), &single_file_hex[..16], "not-hex"] {
        let args = json!({
            "label": "bad-id",
            "when": "when @script",
            "nudge": "nope",
            "script_file_id": bad_id
        });
        let g_err = fx.call_guest(SYM_ADD, true, &args).unwrap_err();
        let h_err = fx.call_hosted("habit_add", &args).unwrap_err();
        assert!(
            format!("{g_err:#}").contains("exact 32-character Files entity or single-file import id"),
            "guest err: {g_err:#}"
        );
        assert!(
            format!("{h_err:#}").contains("exact 32-character Files entity or single-file import id"),
            "hosted err: {h_err:#}"
        );
    }
    assert_eq!(fx.habit_foundation_count(), before);

    // `script_path` boundary:
    // - `ScriptPath::from_arguments` returns `None` for literal / `script_file_id` (guest takes them)
    // - returns `Some` for absolute `script_path` (`workspace_dispatch::prepare_host_input` takes it)
    // - rejects conflicting sources on both `ScriptPath::from_arguments` and direct guest invocation.
    assert!(hosted_mcp::ScriptPath::from_arguments(Bytes::from(
        serde_json::to_vec(&by_entity_args).unwrap()
    ))
    .unwrap()
    .is_none());
    let path_only_args = json!({
        "label": "via-path",
        "when": "when @script",
        "nudge": "run path",
        "script_path": script_path.to_str().unwrap()
    });
    assert!(hosted_mcp::ScriptPath::from_arguments(Bytes::from(
        serde_json::to_vec(&path_only_args).unwrap()
    ))
    .unwrap()
    .is_some());
    // Direct guest invocation with `script_path` refuses honestly with 0 commits.
    let g_path_err = fx.call_guest(SYM_ADD, true, &path_only_args).unwrap_err();
    assert!(format!("{g_path_err:#}").contains("host file input"), "{g_path_err:#}");
    let conflict_args = json!({
        "label": "conflict",
        "when": "when @script",
        "nudge": "nope",
        "script": "#!/bin/sh\n",
        "script_file_id": single_file_hex
    });
    assert!(
        format!("{:#}", fx.call_guest(SYM_ADD, true, &conflict_args).unwrap_err())
            .contains("supply exactly one of script or script_file_id or script_path")
    );
    assert!(
        format!("{:#}", fx.call_hosted("habit_add", &conflict_args).unwrap_err())
            .contains("supply exactly one of script or script_file_id or script_path")
    );
    assert_eq!(fx.habit_foundation_count(), before);
}

#[test]
fn habits_guest_partial_cover_readonly_and_invalid_arguments() {
    let fx = HabitsFixture::new();

    // Seed one visible habit, then append one unindexed raw foundation.
    let g_vis = fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({"label": "visible", "when": "every 1h", "nudge": "seen"}),
        )
        .unwrap();
    let vis_id = extract_bracket_id(&g_vis.text);
    let (hidden_frag, hidden_id) =
        habits::habit_fragment("hidden", "every 2h", "unindexed", None, &[], &[]).unwrap();
    fx.raw_commit_habit(hidden_frag);

    // Tolerant reads and writes succeed over resident state and surface unread-foundation note.
    let show_vis = fx.call_guest(SYM_SHOW, false, &json!({"habit": "visible"})).unwrap();
    assert!(show_vis.text.contains("label:       visible"));
    assert!(show_vis.notes.iter().any(|n| n.contains("could not be loaded")));

    let check_partial = fx.call_guest(SYM_CHECK, false, &json!({})).unwrap();
    assert!(check_partial.text.contains("1 definitions (1 live"));
    assert!(check_partial.notes.iter().any(|n| n.contains("could not be loaded")));

    // Missing selector on unindexed habit attaches unread-foundation note to the error.
    let miss_err = fx
        .call_guest(SYM_SHOW, false, &json!({"habit": format!("{hidden_id:x}")}))
        .unwrap_err();
    assert!(format!("{miss_err:#}").contains("could not be loaded"), "{miss_err:#}");

    // Read-only pin refuses writes with zero commits while reads and idempotent no-ops succeed.
    let before = fx.habit_foundation_count();
    assert!(fx
        .call_guest(
            SYM_ADD,
            false,
            &json!({"label": "ro-blocked", "when": "every 1h", "nudge": "no"})
        )
        .is_err());
    assert!(fx.call_guest(SYM_DONE, false, &json!({"habit": "visible"})).is_err());
    assert!(fx.call_guest(SYM_PAUSE, false, &json!({"habit": "visible"})).is_err());
    assert_eq!(fx.habit_foundation_count(), before);
    // Idempotent no-op `habit_resume` (already active) and duplicate `habit_add` stage nothing!
    assert!(fx
        .call_guest(SYM_RESUME, false, &json!({"habit": "visible"}))
        .unwrap()
        .text
        .contains("visible already active"));
    assert!(fx
        .call_guest(
            SYM_ADD,
            false,
            &json!({"label": "visible", "when": "every 1h", "nudge": "seen"})
        )
        .unwrap()
        .text
        .contains(&format!("Habit already present [{vis_id}]")));
    assert_eq!(fx.habit_foundation_count(), before);

    // Invalid arguments & unknown keys & script mismatch & superseded-history mutation refusal.
    assert!(fx
        .call_guest(SYM_CHECK, false, &json!({"extra": true}))
        .is_err());
    assert!(fx
        .call_guest(SYM_SHOW, false, &json!({"habit": "visible", "extra": 1}))
        .is_err());
    assert!(fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({"label": "bad", "when": "when @script", "nudge": "missing script"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({"label": "bad", "when": "every 1h", "nudge": "unused script", "script": "x"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_ADD,
            true,
            &json!({"label": "bad", "when": "when @script", "nudge": "empty script", "script": ""})
        )
        .is_err());

    // Supersede `visible`, then verify `done`/`pause`/`resume` refuse the superseded ID.
    fx.call_guest(
        SYM_ADD,
        true,
        &json!({
            "label": "visible-v2",
            "when": "every 3h",
            "nudge": "next",
            "supersedes": [vis_id.clone()]
        }),
    )
    .unwrap();
    for sym in [SYM_DONE, SYM_PAUSE, SYM_RESUME] {
        let err = fx.call_guest(sym, true, &json!({"habit": vis_id.clone()})).unwrap_err();
        assert!(format!("{err:#}").contains("superseded history"), "{sym}: {err:#}");
    }
}

#[test]
fn habits_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = HabitsFixture::new();

    let rust_tc = RustToolchain::discover().unwrap();
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("habits-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let habits_src_dir = guests_dir.join("habits/src");
    let schemas_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let lib_src = std::fs::read_to_string(habits_src_dir.join("lib.rs"))
        .unwrap()
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/habit.rs"]"#,
            r#"#[path = "habit_schema.rs"]"#,
        )
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/relations.rs"]"#,
            r#"#[path = "relations_schema.rs"]"#,
        );
    let habit_schema_src = std::fs::read_to_string(schemas_dir.join("habit.rs")).unwrap();
    let relations_schema_src = std::fs::read_to_string(schemas_dir.join("relations.rs")).unwrap();

    let (h_lib, h_habit, h_relations) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_habit: Inline<Handle<UTF8String>> = store
                .put(habit_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_relations: Inline<Handle<UTF8String>> = store
                .put(relations_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_habit, h_relations))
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
                path: "habit_schema.rs",
                blob_handle: h_habit,
            },
            RustSourceFile {
                path: "relations_schema.rs",
                blob_handle: h_relations,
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
            ("habit_schema.rs", habit_schema_src),
            ("relations_schema.rs", relations_schema_src),
        ],
        scratch.path(),
    )
    .expect("compile habits guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    let file_id = fx
        .files
        .add_bytes(
            Bytes::from(b"#!/bin/sh\nexit 0\n".to_vec()),
            "kit_check.sh",
            "text/x-shellscript",
            &[],
        )
        .unwrap();
    let args = json!({
        "label": "kit-habit",
        "when": "when @script --kit",
        "nudge": "verify kit",
        "script_file_id": format!("{file_id:x}")
    });
    let added = fx.call_guest(SYM_ADD, true, &args).unwrap();
    assert!(added.text.starts_with("added kit-habit ["));
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"habit": "kit-habit"})).unwrap(),
        fx.call_hosted("habit_show", &json!({"habit": "kit-habit"})).unwrap()
    );
    assert!(fx
        .call_guest(SYM_DONE, true, &json!({"habit": "kit-habit"}))
        .unwrap()
        .text
        .starts_with("done kit-habit ["));
    assert!(fx
        .call_guest(SYM_PAUSE, true, &json!({"habit": "kit-habit"}))
        .unwrap()
        .text
        .starts_with("paused kit-habit ["));
    assert!(fx
        .call_guest(SYM_RESUME, true, &json!({"habit": "kit-habit"}))
        .unwrap()
        .text
        .starts_with("active kit-habit ["));
    assert_eq!(
        fx.call_guest(SYM_CHECK, false, &json!({})).unwrap(),
        fx.call_hosted("habit_check", &json!({})).unwrap()
    );
}
