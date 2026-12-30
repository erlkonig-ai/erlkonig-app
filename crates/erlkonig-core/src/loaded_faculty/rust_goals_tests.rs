//! `goals_list` as a native guest (`guests/goals`), against the hosted tool.
//!
//! Both compile `faculties/src/goals/read.rs`. What can differ is how the guest
//! reaches its facts, so everything here goes through the real host dispatcher
//! and a real image.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, LazyLock};

use faculties::goals::{AddOptions, Board, Goals, ListOptions, NoteOptions};
use faculties::out::{Out, Part};
use faculties::schemas::compass::{
    DEFAULT_SCOPE_ID as GOALS, KIND_GOAL_ID, KIND_PRIORITY_ID, board,
};
use faculties::storage::Storage;
use serde_json::{Value, json};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;

use super::*;
use crate::faculty_artifact::{LoadedFaculty, artifact_resource, host_op_probe};

const SYMBOL: &str = "erlkonig_goals_list";
const SYMBOL_RESOLVE: &str = "erlkonig_goals_resolve";
const SYMBOL_PRIORITIES: &str = "erlkonig_goals_priorities";
const SYMBOL_SHOW: &str = "erlkonig_goals_show";
const SYMBOL_ADD: &str = "erlkonig_goals_add";
const SYMBOL_MOVE: &str = "erlkonig_goals_move";
const SYMBOL_TAG: &str = "erlkonig_goals_tag";
const SYMBOL_NOTE: &str = "erlkonig_goals_note";
const SYMBOL_PRIORITIZE: &str = "erlkonig_goals_prioritize";
const SYMBOL_DEPRIORITIZE: &str = "erlkonig_goals_deprioritize";
const SYMBOL_PAIR: &str = "erlkonig_goals_priority_pair";

/// The guest image, built once by cargo from this checkout.
pub(crate) static IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-goals-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_goals_guest.dylib"
    } else {
        "liberlkonig_goals_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

struct Fixture {
    _dir: tempfile::TempDir,
    goals: Goals,
    host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

impl Fixture {
    fn new(fill: impl FnOnce(&Goals, &dyn Fn(Fragment))) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let storage = Storage::shared_local(layout.default_pile(), Some(layout.default_key()));
        let source: Collection<blobencodings::SimpleArchive> = storage
            .with_store(|store, signer, _| {
                let source = store
                    .collection("goals", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(source)
            })
            .unwrap();
        let scoped = storage
            .clone()
            .with_collections(BTreeMap::from([(GOALS, source.handle())]));
        let goals = Goals::with_storage(scoped.clone());
        fill(&goals, &|facts| {
            storage
                .with_store(|store, signer, _| {
                    store
                        .commit(source, signer, facts.clone())
                        .map_err(|e| anyhow!("{e:?}"))?;
                    Ok(())
                })
                .unwrap()
        });
        // An ordinary write brings the maintained views up to date with the
        // facts committed by hand above.
        add(&goals, "The last goal", "curious", None, &[]);

        let inputs = CapabilityResource::new([7; 32]);
        let guest =
            LoadedFaculty::load_verified_bytes(inputs, artifact_resource(inputs, &IMAGE), &IMAGE)
                .unwrap();
        Self {
            _dir: dir,
            goals,
            host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([GOALS]),
                allowed_write_roles: BTreeSet::new(),
                scoped_storage: scoped,
            },
            guest,
        }
    }

    fn hosted(&self, args: &Value) -> Board {
        let strings = |name: &str| -> Vec<String> {
            args.get(name)
                .map(|v| serde_json::from_value(v.clone()).unwrap())
                .unwrap_or_default()
        };
        self.goals
            .board(ListOptions {
                statuses: &strings("statuses"),
                tags: &strings("tags"),
                all: args["all"].as_bool().unwrap_or(false),
            })
            .unwrap()
    }

    fn guest(&self, args: &Value) -> Result<Board> {
        self.guest_call(SYMBOL, false, args)
    }

    fn guest_call(&self, symbol: &str, writable: bool, args: &Value) -> Result<Board> {
        let host = ScopedWorkspaceHost {
            workspace_id: self.host.workspace_id,
            allowed_roles: self.host.allowed_roles.clone(),
            allowed_write_roles: if writable {
                BTreeSet::from([GOALS])
            } else {
                BTreeSet::new()
            },
            scoped_storage: self.host.scoped_storage.clone(),
        };
        let mut board = Board {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut emit = |part| {
            match part {
                Part::Text { text } => board.text.push_str(&text),
                Part::Note { text } => board.notes.push(text),
                _ => panic!("the board is text and notes"),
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
        Ok(board)
    }
}

fn add(goals: &Goals, title: &str, status: &str, parent: Option<Id>, tags: &[&str]) -> Id {
    let parent = parent.map(|id| format!("{id:x}"));
    let tags: Vec<String> = tags.iter().map(|&tag| tag.to_owned()).collect();
    goals
        .add(
            title,
            AddOptions {
                status,
                parent: parent.as_deref(),
                tags: &tags,
                note: None,
                persona: None,
            },
        )
        .unwrap()
        .goal
}

fn note(goals: &Goals, goal: Id, text: &str) {
    goals
        .note(
            &format!("{goal:x}"),
            text,
            NoteOptions {
                tags: &["a-note-tag".to_owned()],
                references: &[],
                supersedes: &[],
                persona: None,
            },
        )
        .unwrap();
}

/// What ordinary writers make, and what only a merge or a foreign writer can.
fn awkward(goals: &Goals, commit: &dyn Fn(Fragment)) {
    let parent = add(
        goals,
        "Parent — Überschrift",
        "committed",
        None,
        &["urgent", "work"],
    );
    note(goals, parent, "one");
    note(goals, parent, "two");
    let child = add(goals, "Child", "committed", Some(parent), &["work"]);
    note(goals, child, "only");
    add(goals, "Grandchild", "committed", Some(child), &[]);
    add(
        goals,
        "Hidden child of a shown parent",
        "achieved",
        Some(parent),
        &["urgent"],
    );
    add(goals, "Own column", "review", None, &["urgent"]);
    let low = add(goals, "Low", "curious", None, &["backlog"]);
    let high = add(goals, "High", "curious", None, &["urgent"]);
    let middle = add(goals, "Middle", "curious", None, &[]);
    let hex = |id: Id| format!("{id:x}");
    goals.prioritize(&hex(high), &hex(middle), None).unwrap();
    goals.prioritize(&hex(middle), &hex(low), None).unwrap();
    goals.move_goal(&hex(low), "committed", None).unwrap();
    goals.move_goal(&hex(low), "maintenance", None).unwrap();
    // A blocker note on a committed goal, standing.
    goals
        .note(
            &hex(child),
            "waits on review",
            NoteOptions {
                tags: &["blocked".to_owned()],
                ..Default::default()
            },
        )
        .unwrap();

    // Two titles, two parents.
    let mut facts = entity! { ExclusiveId::force_ref(&child) @
        board::title: "A second title",
        board::parent: &high,
    };
    // Two goals that are each other's parent, one of them its own as well.
    let (one, two) = (genid().id, genid().id);
    facts += entity! { ExclusiveId::force_ref(&one) @
        metadata::tag: &KIND_GOAL_ID, board::title: "Ring one",
        board::parent: &two,
    };
    facts += entity! { ExclusiveId::force_ref(&one) @ board::parent: &one };
    facts += entity! { ExclusiveId::force_ref(&two) @
        metadata::tag: &KIND_GOAL_ID, board::title: "Ring two",
        board::parent: &one,
    };
    // A goal with no title, status or time at all.
    let bare = genid().id;
    facts += entity! { ExclusiveId::force_ref(&bare) @ metadata::tag: &KIND_GOAL_ID };
    // A priority snapshot of two goals that ranks over itself.
    let now = faculties::clock::point_now().unwrap();
    let snapshot = genid().id;
    facts += entity! { ExclusiveId::force_ref(&snapshot) @
        metadata::tag: &KIND_PRIORITY_ID,
        board::priority_of: &one,
        board::over: &snapshot,
        metadata::created_at: now,
    };
    facts += entity! { ExclusiveId::force_ref(&snapshot) @ board::priority_of: &two };
    // Goals recorded under the words before the lanes, as older writers left
    // them: they read in their lanes, legacy blocked in its own column.
    for (title, word) in [
        ("Old todo", "todo"),
        ("Old doing", "doing"),
        ("Old done", "done"),
        ("Old cancelled", "cancelled"),
        ("Old blocked", "blocked"),
    ] {
        let goal = genid().id;
        facts += entity! { ExclusiveId::force_ref(&goal) @
            metadata::tag: &KIND_GOAL_ID, board::title: title, board::tag: "urgent",
            metadata::created_at: now,
        };
        facts += faculties::goals::legacy_status_fragment(goal, word, None, now).unwrap();
    }
    commit(facts);
}

const CASES: &[&str] = &[
    "{}",
    r#"{"all":true}"#,
    r#"{"all":false,"tags":null}"#,
    r#"{"statuses":["doing"]}"#,
    r#"{"statuses":[" DONE ","review"]}"#,
    r#"{"tags":["urgent"]}"#,
    r#"{"tags":["urgent","backlog"],"all":true}"#,
    r#"{"tags":["a-note-tag"]}"#,
    r#"{"statuses":["todo"],"tags":["urgent"]}"#,
    r#"{"statuses":["nobody-uses-this"]}"#,
    r#"{"statuses":["committed"],"all":true}"#,
    r#"{"statuses":["blocked"]}"#,
    r#"{"statuses":["cancelled","maintenance"]}"#,
];

#[test]
fn the_guest_prints_the_hosted_board_byte_for_byte() {
    let board = Fixture::new(awkward);
    for case in CASES {
        let mut args: Value = serde_json::from_str(case).unwrap();
        let guest = board.guest(&args).unwrap();
        args.as_object_mut().unwrap().retain(|_, v| !v.is_null());
        let hosted = board.hosted(&args);
        assert_eq!(guest.text, hosted.text, "{case}");
        assert_eq!(guest.notes, hosted.notes, "{case}");
    }
    // The comparison would be worth little on a board with none of it.
    let full = board.hosted(&json!({"all": true}));
    for part in [
        "A second title / Child",
        "Ring two",
        "== REVIEW (1) ==",
        "(2 notes)",
        "== BLOCKED (LEGACY STATUS) (1) ==",
        "== ABANDONED (1) ==",
        "[blocked]",
    ] {
        assert!(full.text.contains(part), "{part}\n{}", full.text);
    }
    assert!(full.notes.len() >= 2, "{:?}", full.notes);
}

#[test]
fn an_empty_board_says_so() {
    let board = Fixture::new(|_, _| ());
    let args = json!({"statuses": ["done"]});
    assert_eq!(board.guest(&args).unwrap().text, "No goals yet.\n");
}

/// Whichever host operation fails, the call fails with that failure, prints
/// nothing, and asks for nothing more.
#[test]
fn every_failed_host_operation_is_the_calls_error() {
    let board = Fixture::new(awkward);
    let args = json!({"tags": ["urgent"], "all": true});
    let ops = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&ops);
    host_op_probe::during(
        move |op| {
            seen.borrow_mut().push(op);
            Ok(())
        },
        || board.guest(&args),
    )
    .unwrap();
    let ops = ops.take();
    let kinds: BTreeSet<u32> = ops.iter().copied().collect();
    // Bulk `goals/read.rs` (`faculties 7a0e838c`) scans `(goal, tag)` once via
    // ops 1..=3 instead of probing per-goal constants via op 16 (which is still
    // tested directly in `guests/erlkonig-guest/tests/same_answers.rs`).
    // Status heads come from the facts, so the LWW register ops (4..=6) are
    // never asked by Goals.
    for op in [1, 2, 3, 7, 14, 15, 17] {
        assert!(kinds.contains(&op), "op {op} is never asked: {kinds:?}");
    }
    for op in [4, 5, 6] {
        assert!(!kinds.contains(&op), "Goals asked LWW op {op}: {kinds:?}");
    }

    for fail in 0..ops.len() {
        let asked = Rc::new(Cell::new(0usize));
        let count = Rc::clone(&asked);
        let result = host_op_probe::during(
            move |_| {
                let n = count.replace(count.get() + 1);
                if n == fail {
                    Err(format!("planted failure {fail}"))
                } else {
                    Ok(())
                }
            },
            || board.guest(&args),
        );
        let error = match result {
            Err(error) => format!("{error:#}"),
            Ok(board) => panic!("failure {fail} (op {}) printed:\n{}", ops[fail], board.text),
        };
        assert!(
            error.contains(&format!("planted failure {fail}")),
            "failure {fail} (op {}) was reported as: {error}",
            ops[fail]
        );
        assert_eq!(
            asked.get(),
            fail + 1,
            "the guest went on asking after {fail}"
        );
    }
}

#[test]
fn an_argument_the_tool_does_not_take_is_refused() {
    let board = Fixture::new(|_, _| ());
    for (args, says) in [
        (json!({"everything": true}), "unknown argument `everything`"),
        (json!({"all": "yes"}), "argument `all` has the wrong type"),
        (
            json!({"statuses": "doing"}),
            "argument `statuses` has the wrong type",
        ),
    ] {
        let error = format!("{:#}", board.guest(&args).err().expect("refused"));
        assert!(error.contains(says), "{error}");
    }
}

#[test]
fn rust_guest_write_ops_enforce_write_roles_and_match_hosted_read_after_write() {
    let fixture = Fixture::new(|_, _| ());
    let seeded_id = add(&fixture.goals, "Seeded goal", "curious", None, &["alpha"]);
    let seeded_hex = format!("{seeded_id:x}");
    let seeded_prefix = &seeded_hex[..10];
    let before = fixture.hosted(&json!({"all": true}));

    // 1. Read-only host (empty allowed_write_roles): every write tool refuses
    //    and leaves the board completely unchanged.
    for (symbol, args) in [
        (SYMBOL_ADD, json!({"title": "Blocked write"})),
        (SYMBOL_MOVE, json!({"id": seeded_prefix, "status": "committed"})),
        (SYMBOL_TAG, json!({"id": seeded_prefix, "tags": ["beta"]})),
    ] {
        let err = format!(
            "{:#}",
            fixture
                .guest_call(symbol, false, &args)
                .err()
                .expect("write must be refused without allowed_write_roles")
        );
        assert!(err.contains("undeclared write_role"), "{symbol}: {err}");
    }
    assert_eq!(fixture.hosted(&json!({"all": true})).text, before.text);

    // 2. Writable host: goals_add (with tags + note + reference) -> read-after-write parity.
    let added = fixture
        .guest_call(
            SYMBOL_ADD,
            true,
            &json!({
                "title": "Guest-authored goal",
                "status": "curious",
                "tags": ["write", "rust", "write"],
                "note": "Check [design](wiki:abcd1234) carefully"
            }),
        )
        .unwrap();
    let lines: Vec<&str> = added.text.lines().collect();
    assert_eq!(lines.len(), 2, "{}", added.text);
    let goal_hex = lines[0]
        .strip_prefix("Added goal ")
        .expect("Added goal line");
    assert_eq!(goal_hex.len(), 32, "{goal_hex}");
    let note_prefix = lines[1]
        .strip_prefix("Added note ")
        .and_then(|s| s.strip_suffix(&format!(" to goal {goal_hex}")))
        .expect("Added note line");
    assert_eq!(note_prefix.len(), 32, "{note_prefix}");

    let hosted_after_add = fixture.hosted(&json!({"all": true}));
    let guest_after_add = fixture.guest(&json!({"all": true})).unwrap();
    assert_eq!(guest_after_add.text, hosted_after_add.text);
    assert!(hosted_after_add.text.contains("Guest-authored goal"));
    let shown = fixture.goals.show(goal_hex).unwrap().text;
    assert!(shown.contains("Title: Guest-authored goal"), "{shown}");
    assert!(shown.contains("Status: curious"), "{shown}");
    assert!(shown.contains("Tags: rust, write"), "{shown}");
    assert!(
        shown.contains("Check [design](wiki:abcd1234) carefully"),
        "{shown}"
    );
    assert!(shown.contains("wiki:abcd1234"), "{shown}");

    // 3. goals_add with a parent prefix and an email address (not an @mention).
    let child_added = fixture
        .guest_call(
            SYMBOL_ADD,
            true,
            &json!({
                "title": "Child contacting ada@example.org",
                "parent": &goal_hex[..10],
                "status": "curious"
            }),
        )
        .unwrap();
    assert!(
        child_added.text.starts_with("Added goal "),
        "{}",
        child_added.text
    );
    assert_eq!(
        fixture.guest(&json!({"all": true})).unwrap().text,
        fixture.hosted(&json!({"all": true})).text
    );

    // 4. goals_move via prefix: the new status head is readable immediately.
    let moved = fixture
        .guest_call(
            SYMBOL_MOVE,
            true,
            &json!({"id": &goal_hex[..10], "status": " COMMITTED "}),
        )
        .unwrap();
    assert_eq!(moved.text, format!("Moved goal {goal_hex} to committed\n"));
    let hosted_doing = fixture.hosted(&json!({"statuses": ["doing"]}));
    let guest_doing = fixture.guest(&json!({"statuses": ["doing"]})).unwrap();
    assert_eq!(guest_doing.text, hosted_doing.text);
    assert!(
        hosted_doing.text.contains("Guest-authored goal"),
        "{}",
        hosted_doing.text
    );

    // 5. goals_tag with one new tag + one already-held tag -> exact render::tagged output.
    let tagged = fixture
        .guest_call(
            SYMBOL_TAG,
            true,
            &json!({"id": &goal_hex[..10], "tags": ["urgent", "rust"]}),
        )
        .unwrap();
    assert_eq!(
        tagged.text,
        format!("Tagged goal {goal_hex}: urgent\nGoal {goal_hex} already has: rust\n")
    );
    assert_eq!(
        fixture.guest(&json!({"tags": ["urgent"]})).unwrap().text,
        fixture.hosted(&json!({"tags": ["urgent"]})).text
    );

    // 6. goals_tag when all requested tags are already held -> genuine no-op (zero write ops).
    let ops = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&ops);
    let noop = host_op_probe::during(
        move |op| {
            seen.borrow_mut().push(op);
            Ok(())
        },
        || {
            fixture.guest_call(
                SYMBOL_TAG,
                true,
                &json!({"id": goal_hex, "tags": ["urgent", "rust"]}),
            )
        },
    )
    .unwrap();
    assert_eq!(
        noop.text,
        format!("Goal {goal_hex} already has: rust, urgent\n")
    );
    let noop_ops = ops.take();
    assert!(
        !noop_ops.iter().any(|op| matches!(op, 8 | 9 | 10)),
        "all-held goals_tag must issue zero write ops, saw {noop_ops:?}"
    );

    // 7. Refusal cases must issue zero write ops and leave the board unchanged.
    let missing_hex = format!("{:x}", genid().id);
    let board_before_refusals = fixture.hosted(&json!({"all": true})).text;
    for (symbol, args, expected) in [
        (
            SYMBOL_TAG,
            json!({"id": missing_hex, "tags": ["x"]}),
            "tags are added to existing goals only",
        ),
        (
            SYMBOL_TAG,
            json!({"id": goal_hex, "tags": []}),
            "at least one tag is required",
        ),
        (
            SYMBOL_MOVE,
            json!({"id": goal_hex, "status": "achieved", "persona": "ada"}),
            "Relations role is required",
        ),
        (
            SYMBOL_ADD,
            json!({"title": "Tell @ada about this"}),
            "Relations role is required",
        ),
    ] {
        let ops = Rc::new(RefCell::new(Vec::new()));
        let seen = Rc::clone(&ops);
        let err = format!(
            "{:#}",
            host_op_probe::during(
                move |op| {
                    seen.borrow_mut().push(op);
                    Ok(())
                },
                || fixture.guest_call(symbol, true, &args),
            )
            .err()
            .expect("must refuse")
        );
        assert!(err.contains(expected), "{symbol}: {err}");
        let used = ops.take();
        assert!(
            !used.iter().any(|op| matches!(op, 8 | 9 | 10)),
            "{symbol} refusal must issue zero write ops, saw {used:?}"
        );
    }
    assert_eq!(
        fixture.hosted(&json!({"all": true})).text,
        board_before_refusals
    );
}

#[test]
fn every_failed_host_operation_in_write_tools_rolls_back_cleanly() {
    let fixture = Fixture::new(|_, _| ());
    let goal_id = add(&fixture.goals, "Rollback target", "curious", None, &["keep"]);
    let goal_prefix = format!("{goal_id:x}")[..10].to_owned();

    // Check move (OP_STAGE_INTRINSIC + OP_STAGE_ROOTED + OP_PUT_BLOB + OP_NOW_TAI)
    // and tag (stage_fragment -> OP_PUT_BLOB + OP_STAGE_ROOTED).
    for (symbol, args, required_ops) in [
        (
            SYMBOL_MOVE,
            json!({"id": goal_prefix, "status": "committed"}),
            &[1u32, 2, 8, 9, 10, 11, 14, 17][..],
        ),
        (
            SYMBOL_TAG,
            json!({"id": goal_prefix, "tags": ["added-tag"]}),
            &[1u32, 2, 8, 10, 14, 17][..],
        ),
    ] {
        // Measure the exact op sequence on a fresh fixture first.
        let probe_fixture = Fixture::new(|_, _| ());
        let probe_id = add(
            &probe_fixture.goals,
            "Probe target",
            "curious",
            None,
            &["keep"],
        );
        let mut probe_args = args.clone();
        probe_args["id"] = json!(format!("{probe_id:x}")[..10]);
        let ops = Rc::new(RefCell::new(Vec::new()));
        let seen = Rc::clone(&ops);
        host_op_probe::during(
            move |op| {
                seen.borrow_mut().push(op);
                Ok(())
            },
            || probe_fixture.guest_call(symbol, true, &probe_args),
        )
        .unwrap();
        let ops = ops.take();
        let kinds: BTreeSet<u32> = ops.iter().copied().collect();
        for &op in required_ops {
            assert!(
                kinds.contains(&op),
                "{symbol}: expected op {op}, got {kinds:?}"
            );
        }

        let before = fixture.hosted(&json!({"all": true})).text;
        for fail in 0..ops.len() {
            let asked = Rc::new(Cell::new(0usize));
            let count = Rc::clone(&asked);
            let result = host_op_probe::during(
                move |_| {
                    let n = count.replace(count.get() + 1);
                    if n == fail {
                        Err(format!("planted write failure {fail}"))
                    } else {
                        Ok(())
                    }
                },
                || fixture.guest_call(symbol, true, &args),
            );
            let err = match result {
                Err(error) => format!("{error:#}"),
                Ok(out) => panic!(
                    "{symbol} failure {fail} (op {}) succeeded:\n{}",
                    ops[fail], out.text
                ),
            };
            assert!(
                err.contains(&format!("planted write failure {fail}")),
                "{symbol} failure {fail} (op {}) reported: {err}",
                ops[fail]
            );
            assert_eq!(
                asked.get(),
                fail + 1,
                "{symbol} kept asking after failure {fail}"
            );
            assert_eq!(
                fixture.hosted(&json!({"all": true})).text,
                before,
                "{symbol} failure {fail} (op {}) leaked partial writes!",
                ops[fail]
            );
        }
    }
}

#[test]
fn rust_guest_resolve_priorities_and_show_match_hosted_byte_for_byte() {
    let fixture = Fixture::new(|goals, commit| {
        awkward(goals, commit);
        // Add a note with supersedes, references, tags, and multiline text so
        // `goals_show` covers every rendered section.
        let g = add(
            goals,
            "Show coverage goal",
            "committed",
            None,
            &["show-tag", "alpha"],
        );
        let first = goals
            .note(
                &format!("{g:x}"),
                "Line one\nLine two with [doc](wiki:1234abcd)",
                NoteOptions {
                    tags: &["n1".to_owned()],
                    references: &["files:aaaa1111".to_owned()],
                    supersedes: &[],
                    persona: None,
                },
            )
            .unwrap();
        goals
            .note(
                &format!("{g:x}"),
                "",
                NoteOptions {
                    tags: &[],
                    references: &[],
                    supersedes: &[format!("{:x}", first.note)],
                    persona: None,
                },
            )
            .unwrap();
    });

    // 1. `goals_priorities`: exact text + notes parity across all filter cases.
    for case in CASES {
        let mut args: Value = serde_json::from_str(case).unwrap();
        let guest = fixture.guest_call(SYMBOL_PRIORITIES, false, &args).unwrap();
        args.as_object_mut().unwrap().retain(|_, v| !v.is_null());
        let strings = |name: &str| -> Vec<String> {
            args.get(name)
                .map(|v| serde_json::from_value(v.clone()).unwrap())
                .unwrap_or_default()
        };
        let hosted = fixture
            .goals
            .priorities(ListOptions {
                statuses: &strings("statuses"),
                tags: &strings("tags"),
                all: args["all"].as_bool().unwrap_or(false),
            })
            .unwrap();
        assert_eq!(guest.text, hosted.text, "priorities text {case}");
        assert_eq!(guest.notes, hosted.notes, "priorities notes {case}");
    }

    // 2. `goals_resolve` & `goals_show`: exact byte-for-byte parity on every goal.
    let all_facts = fixture.host.read_role_facts(GOALS).unwrap();
    let goal_ids: Vec<Id> = find!(
        g: Id,
        pattern!(&all_facts, [{ ?g @ metadata::tag: &KIND_GOAL_ID }])
    )
    .collect();
    assert!(goal_ids.len() >= 10, "expected rich fixture goals");

    for goal_id in &goal_ids {
        let full = format!("{goal_id:x}");
        let prefix = &full[..10];
        let guest_resolved = fixture
            .guest_call(SYMBOL_RESOLVE, false, &json!({"prefix": prefix}))
            .unwrap();
        let hosted_resolved = fixture.goals.resolve(prefix).unwrap();
        assert_eq!(guest_resolved.text, format!("{hosted_resolved:x}\n"));

        let guest_shown = fixture
            .guest_call(SYMBOL_SHOW, false, &json!({"id": prefix}))
            .unwrap();
        let hosted_shown = fixture.goals.show(prefix).unwrap();
        assert_eq!(guest_shown.text, hosted_shown.text, "show {full}");
        assert_eq!(guest_shown.notes, hosted_shown.notes, "show notes {full}");
    }

    // Missing / empty prefix errors on `goals_resolve`.
    assert!(
        fixture
            .guest_call(SYMBOL_RESOLVE, false, &json!({"prefix": "deadbeef00"}))
            .is_err()
    );
    assert!(
        fixture
            .guest_call(SYMBOL_RESOLVE, false, &json!({"prefix": "  "}))
            .is_err()
    );
}

#[test]
fn rust_guest_goals_note_with_person_and_group_mentions_matches_hosted_parity() {
    use faculties::relations::{ProfileInput, Relations};
    use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS;

    let dir = tempfile::tempdir().unwrap();
    let layout = crate::paths::Layout::new(dir.path().join("data"));
    std::fs::create_dir_all(&layout.dir).unwrap();
    crate::init::prepare(&layout.bootstrap()).unwrap();
    let storage = Storage::shared_local(layout.default_pile(), Some(layout.default_key()));
    let (goals_col, rel_col) = storage
        .with_store(|store, signer, _| {
            let g = store
                .collection("goals", private_policy(signer.verifying_key()))
                .map_err(|e| anyhow!("{e:?}"))?;
            let r = store
                .collection("relations", private_policy(signer.verifying_key()))
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((g, r))
        })
        .unwrap();
    let scoped = storage.clone().with_collections(BTreeMap::from([
        (GOALS, goals_col.handle()),
        (RELATIONS, rel_col.handle()),
    ]));
    let goals = Goals::with_storage(scoped.clone());
    let relations = Relations::with_storage(scoped.clone());

    let profile = |label: &str, aliases: &[&str]| ProfileInput {
        label: label.to_owned(),
        aliases: aliases.iter().map(|s| (*s).to_owned()).collect(),
        affinities: Vec::new(),
        first_name: None,
        last_name: None,
        display_name: None,
        note: None,
        teams_user_ids: Vec::new(),
        emails: Vec::new(),
        phones: Vec::new(),
        company: None,
        position: None,
        profile_urls: Vec::new(),
    };
    let ada_id = relations
        .add(profile("ada", &["lovelace"]), None, &[])
        .unwrap()
        .value
        .person;
    let grace_id = relations
        .add(profile("grace", &[]), None, &[])
        .unwrap()
        .value
        .person;
    let ghost_id = relations
        .add(profile("ghost", &[]), None, &[])
        .unwrap()
        .value
        .person;
    relations.retire(&format!("{ghost_id:x}")).unwrap();
    let group_id = relations.group_create("team-core").unwrap().group;
    relations
        .group_add("team-core", &format!("{ada_id:x}"))
        .unwrap();
    relations
        .group_add("team-core", &format!("{grace_id:x}"))
        .unwrap();

    let guest_goal = add(&goals, "Guest mention target", "curious", None, &[]);
    let hosted_goal = add(&goals, "Hosted mention target", "curious", None, &[]);
    let prior_note = goals
        .note(
            &format!("{guest_goal:x}"),
            "Original note",
            NoteOptions::default(),
        )
        .unwrap()
        .note;
    let prior_hosted_note = goals
        .note(
            &format!("{hosted_goal:x}"),
            "Original note",
            NoteOptions::default(),
        )
        .unwrap()
        .note;

    let inputs = CapabilityResource::new([9; 32]);
    let guest =
        LoadedFaculty::load_verified_bytes(inputs, artifact_resource(inputs, &IMAGE), &IMAGE)
            .unwrap();
    let make_host = |writable: bool| ScopedWorkspaceHost {
        workspace_id: genid().id,
        allowed_roles: BTreeSet::from([GOALS, RELATIONS]),
        allowed_write_roles: if writable {
            BTreeSet::from([GOALS])
        } else {
            BTreeSet::new()
        },
        scoped_storage: scoped.clone(),
    };
    let invoke = |symbol: &str, writable: bool, args: &Value| -> Result<Board> {
        let host = make_host(writable);
        let mut board = Board {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut emit = |part| {
            match part {
                Part::Text { text } => board.text.push_str(&text),
                Part::Note { text } => board.notes.push(text),
                _ => panic!("expected text/note"),
            }
            Ok(())
        };
        host_abi::invoke_host_bytes(
            &guest,
            symbol,
            &host,
            args.as_object().unwrap(),
            &mut Out::new(&mut emit),
        )?;
        Ok(board)
    };

    // 1. Read-only host refuses `goals_note` cleanly.
    let ro_err = format!(
        "{:#}",
        invoke(
            SYMBOL_NOTE,
            false,
            &json!({"id": format!("{guest_goal:x}"), "note": "Blocked"})
        )
        .err()
        .expect("read-only must refuse goals_note")
    );
    assert!(ro_err.contains("undeclared write_role"), "{ro_err}");

    // 2. Call guest `goals_note` and hosted `Goals::note` with the exact same
    //    person alias mention, group mention, retired mention, unknown mention,
    //    email, tags, references, supersedes, and persona attribution!
    let note_body = "Coordinate with @lovelace and @team-core, skip @ghost and @nobody and dev@example.org; see [spec](wiki:deadbeef)";
    let guest_goal_hex = format!("{guest_goal:x}");
    let guest_receipt = invoke(
        SYMBOL_NOTE,
        true,
        &json!({
            "id": &guest_goal_hex[..10],
            "note": note_body,
            "tags": ["sync", "review"],
            "references": ["files:12345678"],
            "supersedes": [format!("{prior_note:x}")],
            "persona": "grace"
        }),
    )
    .unwrap();
    let guest_note_hex = guest_receipt
        .text
        .trim()
        .strip_prefix("Added note ")
        .and_then(|s| s.strip_suffix(&format!(" to goal {guest_goal_hex}")))
        .unwrap_or_else(|| panic!("unexpected note receipt: {}", guest_receipt.text));
    let guest_note_id = Id::from_hex(guest_note_hex).unwrap();

    let hosted_added = goals
        .note(
            &format!("{hosted_goal:x}"),
            note_body,
            NoteOptions {
                tags: &["sync".to_owned(), "review".to_owned()],
                references: &["files:12345678".to_owned()],
                supersedes: &[format!("{prior_hosted_note:x}")],
                persona: Some("grace"),
            },
        )
        .unwrap();

    // 3. Verify exact `board::mention` and `board::by` fact parity!
    let facts = make_host(false).read_role_facts(GOALS).unwrap();
    let mentions_of = |entity: Id| -> BTreeSet<Id> {
        find!(m: Id, pattern!(&facts, [{ entity @ board::mention: ?m }])).collect()
    };
    let actors_of = |entity: Id| -> BTreeSet<Id> {
        find!(b: Id, pattern!(&facts, [{ entity @ board::by: ?b }])).collect()
    };
    let expected_mentions = BTreeSet::from([ada_id, group_id]);
    assert_eq!(mentions_of(hosted_added.note), expected_mentions);
    assert_eq!(
        mentions_of(guest_note_id),
        expected_mentions,
        "guest @mentions must match hosted person + group resolution exactly"
    );
    assert_eq!(actors_of(hosted_added.note), BTreeSet::from([grace_id]));
    assert_eq!(actors_of(guest_note_id), BTreeSet::from([grace_id]));

    // 4. `goals_show` parity (guest vs hosted) on the guest-noted goal.
    let guest_show = invoke(SYMBOL_SHOW, false, &json!({"id": guest_goal_hex})).unwrap();
    let hosted_show = goals.show(&guest_goal_hex).unwrap();
    assert_eq!(guest_show.text, hosted_show.text);
    assert!(
        guest_show.text.contains(&format!("by {grace_id:x}")),
        "{}",
        guest_show.text
    );
    assert!(guest_show.text.contains("tags: #review #sync"));
    assert!(
        guest_show
            .text
            .contains("refs: files:12345678, wiki:deadbeef")
    );
    assert!(
        guest_show
            .text
            .contains(&format!("supersedes: {prior_note:x}"))
    );

    // 5. Verify `goals_add` (with @ada in title, @team-core in note, persona grace)
    //    and `goals_move` (with persona ada) also resolve Relations cleanly.
    let add_out = invoke(
        SYMBOL_ADD,
        true,
        &json!({
            "title": "Follow up with @ada",
            "status": "curious",
            "note": "Notify @team-core",
            "persona": "grace"
        }),
    )
    .unwrap();
    let add_lines: Vec<&str> = add_out.text.lines().collect();
    let new_goal_hex = add_lines[0].strip_prefix("Added goal ").unwrap();
    let new_goal_id = Id::from_hex(new_goal_hex).unwrap();
    let new_note_hex = add_lines[1]
        .strip_prefix("Added note ")
        .and_then(|s| s.strip_suffix(&format!(" to goal {new_goal_hex}")))
        .unwrap();
    let new_note_id = Id::from_hex(new_note_hex).unwrap();
    invoke(
        SYMBOL_MOVE,
        true,
        &json!({"id": new_goal_hex, "status": "committed", "persona": "ada"}),
    )
    .unwrap();
    let facts_after = make_host(false).read_role_facts(GOALS).unwrap();
    let goal_mentions: BTreeSet<Id> =
        find!(m: Id, pattern!(&facts_after, [{ new_goal_id @ board::mention: ?m }])).collect();
    let note_mentions: BTreeSet<Id> =
        find!(m: Id, pattern!(&facts_after, [{ new_note_id @ board::mention: ?m }])).collect();
    assert_eq!(goal_mentions, BTreeSet::from([ada_id]));
    assert_eq!(note_mentions, BTreeSet::from([group_id]));
    let shown_new = goals.show(new_goal_hex).unwrap().text;
    assert!(
        shown_new.contains(&format!("curious by {grace_id:x}")),
        "{shown_new}"
    );
    assert!(
        shown_new.contains(&format!("committed by {ada_id:x}")),
        "{shown_new}"
    );

    // 6. Negative validation cases on `goals_note` (retired persona, bad supersedes, empty ref).
    for (args, expected) in [
        (
            json!({"id": guest_goal_hex, "note": "x", "persona": "ghost"}),
            "retired",
        ),
        (
            json!({"id": guest_goal_hex, "note": "x", "supersedes": ["short"]}),
            "full 32-char note id",
        ),
        (
            json!({"id": guest_goal_hex, "note": "x", "supersedes": [format!("{:x}", genid().id)]}),
            "not an existing note",
        ),
        (
            json!({"id": guest_goal_hex, "note": "x", "references": ["   "]}),
            "reference must not be empty",
        ),
    ] {
        let err = format!(
            "{:#}",
            invoke(SYMBOL_NOTE, true, &args).err().expect("must refuse")
        );
        assert!(err.contains(expected), "{err}");
    }
}

#[test]
fn rust_guest_priority_writes_require_complete_inputs_and_handle_merged_cycles() {
    use faculties::relations::{ProfileInput, Relations};
    use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS;

    let dir = tempfile::tempdir().unwrap();
    let layout = crate::paths::Layout::new(dir.path().join("data"));
    std::fs::create_dir_all(&layout.dir).unwrap();
    crate::init::prepare(&layout.bootstrap()).unwrap();
    let storage = Storage::shared_local(layout.default_pile(), Some(layout.default_key()));
    let (goals_col, rel_col) = storage
        .with_store(|store, signer, _| {
            let g = store
                .collection("goals", private_policy(signer.verifying_key()))
                .map_err(|e| anyhow!("{e:?}"))?;
            let r = store
                .collection("relations", private_policy(signer.verifying_key()))
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((g, r))
        })
        .unwrap();
    let scoped = storage.clone().with_collections(BTreeMap::from([
        (GOALS, goals_col.handle()),
        (RELATIONS, rel_col.handle()),
    ]));
    let goals = Goals::with_storage(scoped.clone());
    let relations = Relations::with_storage(scoped.clone());
    let ada_id = relations
        .add(
            ProfileInput {
                label: "ada".to_owned(),
                aliases: Vec::new(),
                affinities: Vec::new(),
                first_name: None,
                last_name: None,
                display_name: None,
                note: None,
                teams_user_ids: Vec::new(),
                emails: Vec::new(),
                phones: Vec::new(),
                company: None,
                position: None,
                profile_urls: Vec::new(),
            },
            None,
            &[],
        )
        .unwrap()
        .value
        .person;

    let parent = add(&goals, "Parent", "curious", None, &[]);
    let child = add(&goals, "Child", "curious", Some(parent), &[]);
    let high = add(&goals, "High", "curious", None, &[]);
    let mid = add(&goals, "Mid", "curious", None, &[]);
    let low = add(&goals, "Low", "curious", None, &[]);
    let cyc_a = add(&goals, "Cycle A", "curious", None, &[]);
    let cyc_b = add(&goals, "Cycle B", "curious", None, &[]);
    let hex = |id: Id| format!("{id:x}");

    let inputs = CapabilityResource::new([11; 32]);
    let guest =
        LoadedFaculty::load_verified_bytes(inputs, artifact_resource(inputs, &IMAGE), &IMAGE)
            .unwrap();
    let make_host = |writable: bool| ScopedWorkspaceHost {
        workspace_id: genid().id,
        allowed_roles: BTreeSet::from([GOALS, RELATIONS]),
        allowed_write_roles: if writable {
            BTreeSet::from([GOALS])
        } else {
            BTreeSet::new()
        },
        scoped_storage: scoped.clone(),
    };
    let invoke = |symbol: &str, writable: bool, args: &Value| -> Result<Board> {
        let host = make_host(writable);
        let mut board = Board {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut emit = |part| {
            match part {
                Part::Text { text } => board.text.push_str(&text),
                Part::Note { text } => board.notes.push(text),
                _ => panic!("expected text/note"),
            }
            Ok(())
        };
        host_abi::invoke_host_bytes(
            &guest,
            symbol,
            &host,
            args.as_object().unwrap(),
            &mut Out::new(&mut emit),
        )?;
        Ok(board)
    };
    let assert_all_readers_match = |label: &str, ids: &[Id]| {
        let guest_list = invoke(SYMBOL, false, &json!({"all": true})).unwrap();
        let hosted_list = goals
            .board(ListOptions {
                statuses: &[],
                tags: &[],
                all: true,
            })
            .unwrap();
        assert_eq!(guest_list.text, hosted_list.text, "{label}: list text");
        assert_eq!(guest_list.notes, hosted_list.notes, "{label}: list notes");

        let guest_pri = invoke(SYMBOL_PRIORITIES, false, &json!({"all": true})).unwrap();
        let hosted_pri = goals
            .priorities(ListOptions {
                statuses: &[],
                tags: &[],
                all: true,
            })
            .unwrap();
        assert_eq!(guest_pri.text, hosted_pri.text, "{label}: priorities text");
        assert_eq!(
            guest_pri.notes, hosted_pri.notes,
            "{label}: priorities notes"
        );

        for &id in ids {
            let h = hex(id);
            let guest_show = invoke(SYMBOL_SHOW, false, &json!({"id": h})).unwrap();
            let hosted_show = goals.show(&h).unwrap();
            assert_eq!(guest_show.text, hosted_show.text, "{label}: show {h}");
        }
    };

    // 1. Read-only host refuses both prioritize and deprioritize.
    for (sym, args) in [
        (
            SYMBOL_PRIORITIZE,
            json!({"higher": hex(high), "over": hex(mid)}),
        ),
        (
            SYMBOL_DEPRIORITIZE,
            json!({"higher": hex(high), "over": hex(mid)}),
        ),
    ] {
        let err = format!(
            "{:#}",
            invoke(sym, false, &args)
                .err()
                .expect("read-only must refuse")
        );
        // deprioritize checks active edge before staging; prioritize refuses at staging.
        assert!(
            err.contains("undeclared write_role")
                || err.contains("no active priority relationship"),
            "{sym}: {err}"
        );
    }

    // 2. Prioritize chain high > mid > low with persona attribution.
    assert_eq!(
        invoke(
            SYMBOL_PRIORITIZE,
            true,
            &json!({"higher": &hex(high)[..10], "over": &hex(mid)[..10], "persona": "ada"})
        )
        .unwrap()
        .text,
        "High > Mid\n"
    );
    assert_eq!(
        invoke(
            SYMBOL_PRIORITIZE,
            true,
            &json!({"higher": &hex(mid)[..10], "over": &hex(low)[..10]})
        )
        .unwrap()
        .text,
        "Mid > Low\n"
    );
    assert_all_readers_match("after chain", &[high, mid, low]);

    // Verify `board::by` attribution landed on `high`'s priority snapshot.
    let facts = make_host(false).read_role_facts(GOALS).unwrap();
    let high_by: BTreeSet<Id> = find!(
        by: Id,
        pattern!(&facts, [{ _?snap @
            metadata::tag: &KIND_PRIORITY_ID,
            board::priority_of: &high,
            board::by: ?by,
        }])
    )
    .collect();
    assert_eq!(high_by, BTreeSet::from([ada_id]));

    // 3. Writer refusals match hosted exactly: self, cycle, parent-over-child.
    for (args, expected) in [
        (
            json!({"higher": hex(high), "over": hex(high)}),
            "cannot prioritize a goal over itself",
        ),
        (
            json!({"higher": hex(low), "over": hex(high)}),
            "would create a priority cycle",
        ),
        (
            json!({"higher": hex(parent), "over": hex(child)}),
            "children are implicitly prioritized over their parents",
        ),
    ] {
        let guest_err = format!(
            "{:#}",
            invoke(SYMBOL_PRIORITIZE, true, &args)
                .err()
                .expect("guest must refuse")
        );
        let hosted_err = format!(
            "{:#}",
            goals
                .prioritize(
                    args["higher"].as_str().unwrap(),
                    args["over"].as_str().unwrap(),
                    None
                )
                .err()
                .expect("hosted must refuse")
        );
        assert!(guest_err.contains(expected), "guest: {guest_err}");
        assert!(hosted_err.contains(expected), "hosted: {hosted_err}");
    }

    // 4. Direct flip (`low > mid` while `mid > low`) is allowed via causal override!
    assert_eq!(
        invoke(
            SYMBOL_PRIORITIZE,
            true,
            &json!({"higher": hex(low), "over": hex(mid)})
        )
        .unwrap()
        .text,
        "Low > Mid\n"
    );
    assert_all_readers_match("after flip", &[high, mid, low]);

    // 5. Deprioritize removes active edge; repeating it fails cleanly.
    assert_eq!(
        invoke(
            SYMBOL_DEPRIORITIZE,
            true,
            &json!({"higher": &hex(high)[..10], "over": &hex(mid)[..10], "persona": "ada"})
        )
        .unwrap()
        .text,
        "Removed: High > Mid\n"
    );
    assert_all_readers_match("after deprioritize", &[high, mid, low]);
    let repeat_err = format!(
        "{:#}",
        invoke(
            SYMBOL_DEPRIORITIZE,
            true,
            &json!({"higher": hex(high), "over": hex(mid)})
        )
        .err()
        .expect("repeat deprioritize must fail")
    );
    assert!(
        repeat_err.contains("no active priority relationship between these goals"),
        "{repeat_err}"
    );

    // 6. Merged priority cycle written directly (as concurrent replica sync
    //    produces): two peers concurrently rank `cyc_a` over `cyc_b`'s bottom
    //    snapshot and `cyc_b` over `cyc_a`'s bottom snapshot. Readers (`list`,
    //    `priorities`, `show`) MUST cope and match hosted byte-for-byte!
    storage
        .with_store(|store, signer, runtime| {
            let t0 = faculties::clock::point_now()?;
            let (b_a, snap_a0) = faculties::goals::priority_snapshot_fragment(cyc_a, [], t0);
            let (b_b, snap_b0) = faculties::goals::priority_snapshot_fragment(cyc_b, [], t0);
            std::thread::sleep(std::time::Duration::from_millis(1));
            let t1 = faculties::clock::point_now()?;
            let (over_ab, _) = faculties::goals::priority_snapshot_fragment(cyc_a, [snap_b0], t1);
            let (over_ba, _) = faculties::goals::priority_snapshot_fragment(cyc_b, [snap_a0], t1);
            let mut frag = faculties::goals::kind_catalog_fragment();
            frag += b_a;
            frag += b_b;
            frag += over_ab;
            frag += over_ba;
            store
                .commit(goals_col, signer, frag)
                .map_err(|e| anyhow!("{e:?}"))?;
            runtime.block_on(faculties::storage::ensure_downstream(
                store, goals_col, signer,
            ))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok(())
        })
        .unwrap();

    assert_all_readers_match("with merged cycle", &[cyc_a, cyc_b]);
    let pri_with_cycle = invoke(SYMBOL_PRIORITIES, false, &json!({"all": true})).unwrap();
    assert!(
        pri_with_cycle.text.contains("Cycle A") && pri_with_cycle.text.contains("Cycle B"),
        "{}",
        pri_with_cycle.text
    );
    assert!(
        pri_with_cycle.notes.iter().any(|n| n.contains("cycle")),
        "expected cycle diagnostic note, got {:?}",
        pri_with_cycle.notes
    );

    // Deprioritizing one side of the merged cycle resolves it cleanly.
    assert_eq!(
        invoke(
            SYMBOL_DEPRIORITIZE,
            true,
            &json!({"higher": hex(cyc_a), "over": hex(cyc_b)})
        )
        .unwrap()
        .text,
        "Removed: Cycle A > Cycle B\n"
    );
    assert_all_readers_match("after breaking merged cycle", &[cyc_a, cyc_b]);

    // A priority change replaces what it read. Leave one foundation outside
    // the stored index, first in Relations alone and then in Goals.
    let leave_unindexed = |source: Collection<blobencodings::SimpleArchive>, label: &str| {
        storage
            .with_store(|store, signer, _| {
                let fragment = entity! { metadata::name: label.to_owned() };
                let commit = store
                    .commit(source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(hex::encode(commit.data().raw))
            })
            .unwrap()
    };
    let assert_refused = |missing: &str, persona: Option<&str>| {
        let pile_len = || std::fs::metadata(layout.default_pile()).unwrap().len();
        let before = pile_len();
        for (symbol, higher) in [(SYMBOL_PRIORITIZE, high), (SYMBOL_DEPRIORITIZE, low)] {
            let mut args = json!({"higher": hex(higher), "over": hex(mid)});
            if let Some(person) = persona {
                args["persona"] = json!(person);
            }
            let err = invoke(symbol, true, &args)
                .err()
                .expect("incomplete priority input");
            assert!(format!("{err:#}").contains(missing), "{symbol}: {err:#}");
        }
        assert_eq!(pile_len(), before);
    };

    // A host predating op 21 cannot confirm completeness. Never retry
    // the write as a permissive one.
    let pair = json!({"higher": hex(high), "over": hex(mid)});
    let unsupported = host_op_probe::during(
        |op| {
            if op == host_abi::OP_REQUIRE_COMPLETE {
                Err(format!("unknown ABI v2 host op {op}"))
            } else {
                Ok(())
            }
        },
        || invoke(SYMBOL_PRIORITIZE, true, &pair),
    )
    .err()
    .expect("an older host must refuse");
    assert!(format!("{unsupported:#}").contains("unknown ABI v2 host op 21"));

    let unread_person = leave_unindexed(rel_col, "Pending relation");
    assert_refused(&unread_person, Some("ada"));

    // Without attribution neither change consults Relations.
    invoke(SYMBOL_PRIORITIZE, true, &pair).unwrap();
    invoke(SYMBOL_DEPRIORITIZE, true, &pair).unwrap();

    let unread_goal = leave_unindexed(goals_col, "Pending goal");
    assert_refused(&unread_goal, None);
    let list = invoke(SYMBOL_PRIORITIES, false, &json!({"all": true})).unwrap();
    assert!(list.notes.iter().any(|note| note.contains(&unread_goal)));
}

/// What a call costs, by operation. Run by hand:
/// `cargo test -p erlkonig-core --release --lib the_cost -- --ignored --nocapture`
#[test]
#[ignore = "a measurement"]
fn the_cost_of_a_board_by_operation() {
    let goals: usize = std::env::var("GOALS").map_or(700, |n| n.parse().unwrap());
    let board = Fixture::new(|store, _| {
        let mut parent = None;
        for n in 0..goals {
            let status = ["curious", "curious", "curious", "committed", "achieved"][n % 5];
            let goal = add(
                store,
                &format!("Goal {n}"),
                status,
                parent,
                &["tag", "other"],
            );
            note(store, goal, &format!("note {n}"));
            parent = (n % 7 == 0).then_some(goal);
        }
    });
    let args = json!({});
    let start = std::time::Instant::now();
    let hosted = board.hosted(&args);
    let hosted_time = start.elapsed();
    let counts = Rc::new(RefCell::new(BTreeMap::<u32, usize>::new()));
    let seen = Rc::clone(&counts);
    let start = std::time::Instant::now();
    let guest = host_op_probe::during(
        move |op| {
            *seen.borrow_mut().entry(op).or_default() += 1;
            Ok(())
        },
        || board.guest(&args).unwrap(),
    );
    let guest_time = start.elapsed();
    assert_eq!(guest.text, hosted.text);
    let counts = counts.take();
    println!(
        "{goals} goals: hosted {hosted_time:?}, guest {guest_time:?}, {} calls, by op {counts:?}, image {} bytes",
        counts.values().sum::<usize>(),
        IMAGE.len()
    );
}

// --- goals_priority_pair -------------------------------------------------

impl Fixture {
    /// The hosted MCP tool over the same scoped storage, rendered like the
    /// guest's output: text and notes.
    fn hosted_mcp(&self, tool: &str, args: &Value) -> Result<Board> {
        use faculties::mcp::{Bytes, Faculty};
        let faculty = faculties::goals::mcp::Goals::with_storage(self.host.scoped_storage.clone());
        let mut board = Board {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut emit = |part| {
            match part {
                Part::Text { text } => board.text.push_str(&text),
                Part::Note { text } => board.notes.push(text),
                other => panic!("unexpected part: {other:?}"),
            }
            Ok(())
        };
        faculty.call(
            tool,
            Bytes::from(serde_json::to_vec(args)?),
            &mut Out::new(&mut emit),
        )?;
        Ok(board)
    }

    /// One seeded pair through the guest, the hosted MCP tool and the hosted
    /// operation, which must agree byte for byte.
    fn pair(&self, args: &Value) -> Board {
        let guest = self.guest_call(SYMBOL_PAIR, false, args).unwrap();
        let mcp = self.hosted_mcp("goals_priority_pair", args).unwrap();
        let skip: Vec<[String; 2]> = args
            .get("skip")
            .map(|v| serde_json::from_value(v.clone()).unwrap())
            .unwrap_or_default();
        let hosted = self
            .goals
            .priority_pair(args["seed"].as_u64().unwrap(), &skip)
            .unwrap();
        assert_eq!(guest.text, hosted.text, "pair text {args}");
        assert_eq!(guest.notes, hosted.notes, "pair notes {args}");
        assert_eq!(mcp.text, hosted.text, "hosted MCP text {args}");
        assert_eq!(mcp.notes, hosted.notes, "hosted MCP notes {args}");
        guest
    }
}

/// The two goal ids an offer names, in display order.
fn offered(board: &Board) -> Vec<String> {
    board
        .text
        .lines()
        .map(|line| line[1..33].to_owned())
        .collect()
}

fn hex(id: Id) -> String {
    format!("{id:x}")
}

#[test]
fn rust_guest_priority_pair_matches_hosted_byte_for_byte() {
    let ids = RefCell::new(BTreeMap::<&str, Id>::new());
    let fixture = Fixture::new(|goals, commit| {
        let mut named = ids.borrow_mut();
        // Three or more tied, unranked goals in one layer.
        named.insert("tie1", add(goals, "Tie one", "curious", None, &[]));
        named.insert("tie2", add(goals, "Tie two", "committed", None, &[]));
        // Left in the status before the lanes, as an old writer wrote it:
        // still open, in its own word.
        let now = faculties::clock::point_now().unwrap();
        let (mut old, tie3) = faculties::goals::goal_fragment(
            "Tie three",
            vec!["x".to_owned()],
            None,
            now,
        )
        .unwrap();
        old += faculties::goals::legacy_status_fragment(tie3, "blocked", None, now).unwrap();
        commit(old);
        named.insert("tie3", tie3);
        // No status event at all: open.
        let bare = genid().id;
        commit(entity! { ExclusiveId::force_ref(&bare) @
            metadata::tag: &KIND_GOAL_ID,
            board::title: "No status yet",
        });
        named.insert("bare", bare);
        // Never playable: unclear, recheck, done, a non-open status, no title.
        let unclear = add(goals, "Unclear", "curious", None, &[]);
        goals.mark_unclear(&hex(unclear), None).unwrap();
        named.insert("unclear", unclear);
        let recheck = add(goals, "Recheck", "curious", None, &[]);
        goals.mark_recheck(&hex(recheck), None).unwrap();
        named.insert("recheck", recheck);
        named.insert("done", add(goals, "Finished", "achieved", None, &[]));
        named.insert("review", add(goals, "Under review", "review", None, &[]));
        let untitled = genid().id;
        commit(entity! { ExclusiveId::force_ref(&untitled) @ metadata::tag: &KIND_GOAL_ID });
        named.insert("untitled", untitled);
        // A recheck answered by a superseding note is playable again.
        let answered = add(goals, "Answered recheck", "curious", None, &[]);
        let flag = goals.mark_recheck(&hex(answered), None).unwrap();
        goals
            .note(
                &hex(answered),
                "Still relevant.",
                NoteOptions {
                    tags: &[],
                    references: &[],
                    supersedes: &[hex(flag.note)],
                    persona: None,
                },
            )
            .unwrap();
        named.insert("answered", answered);
        // Ordered through a finished middle goal: top > middle > bottom.
        let top = add(goals, "Path top", "curious", None, &[]);
        let middle = add(goals, "Path middle", "curious", None, &[]);
        let bottom = add(goals, "Path bottom", "curious", None, &[]);
        goals.prioritize(&hex(top), &hex(middle), None).unwrap();
        goals.prioritize(&hex(middle), &hex(bottom), None).unwrap();
        goals.move_goal(&hex(middle), "achieved", None).unwrap();
        named.extend([("top", top), ("middle", middle), ("bottom", bottom)]);
        // A transitive explicit chain, all open.
        let first = add(goals, "Chain first", "curious", None, &[]);
        let second = add(goals, "Chain second", "committed", None, &[]);
        let third = add(goals, "Chain third", "curious", None, &[]);
        goals.prioritize(&hex(first), &hex(second), None).unwrap();
        goals.prioritize(&hex(second), &hex(third), None).unwrap();
        named.extend([("first", first), ("second", second), ("third", third)]);
        // Child before parent, both open, grandchild below.
        let parent = add(goals, "Parent", "curious", None, &[]);
        let child = add(goals, "Child", "curious", Some(parent), &[]);
        let grandchild = add(goals, "Grandchild", "curious", Some(child), &[]);
        named.extend([
            ("parent", parent),
            ("child", child),
            ("grandchild", grandchild),
        ]);
    });
    let ids = ids.into_inner();
    let name_of: BTreeMap<String, &str> = ids.iter().map(|(name, id)| (hex(*id), *name)).collect();
    let never = ["unclear", "recheck", "done", "review", "untitled", "middle"];
    let comparable = [
        ("top", "bottom"),
        ("first", "second"),
        ("second", "third"),
        ("first", "third"),
        ("parent", "child"),
        ("child", "grandchild"),
        ("parent", "grandchild"),
    ];

    let mut pairs = BTreeSet::new();
    let mut orders = BTreeSet::new();
    let mut seen_goals = BTreeSet::new();
    for seed in (0..48u64).chain([u64::from(u32::MAX), i64::MAX as u64]) {
        let board = fixture.pair(&json!({"seed": seed}));
        assert_eq!(board.text.lines().count(), 2, "{}", board.text);
        // Repeatable for the same board and seed.
        assert_eq!(fixture.pair(&json!({"seed": seed})).text, board.text);
        let pair = offered(&board);
        let names: Vec<&str> = pair
            .iter()
            .map(|id| name_of.get(id).copied().unwrap_or("last"))
            .collect();
        for name in &names {
            assert!(!never.contains(name), "{name} offered:\n{}", board.text);
        }
        for (a, b) in comparable {
            assert!(
                !(names.contains(&a) && names.contains(&b)),
                "comparable {a}/{b} offered"
            );
        }
        seen_goals.extend(names.iter().map(|name| name.to_string()));
        orders.insert(names.clone());
        let mut sorted = names.clone();
        sorted.sort();
        pairs.insert(sorted);
        for line in board.text.lines() {
            assert!(
                ["(curious) ", "(committed) ", "(blocked (legacy status)) "]
                    .iter()
                    .any(|status| line[35..].starts_with(status)),
                "{line}"
            );
        }
    }
    // The seeds exercised the tie-break and both display orders.
    assert!(pairs.len() >= 3, "{pairs:?}");
    assert!(
        orders
            .iter()
            .any(|order| orders.contains(&vec![order[1], order[0]])),
        "{orders:?}"
    );
    for name in ["tie1", "tie2", "tie3", "bare", "answered"] {
        // Unranked goals win the score; every one of them is reachable by seed.
        assert!(
            seen_goals.contains(name),
            "{name} never offered: {seen_goals:?}"
        );
    }
    let bare_line = format!("[{}] (curious) No status yet", hex(ids["bare"]));
    let blocked_line = format!("[{}] (blocked (legacy status)) Tie three", hex(ids["tie3"]));
    let mut lines = BTreeSet::new();
    for seed in 0..48u64 {
        lines.extend(
            fixture
                .pair(&json!({"seed": seed}))
                .text
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        );
    }
    assert!(
        lines.contains(&bare_line) && lines.contains(&blocked_line),
        "{lines:?}"
    );

    // A skip is the same pair whichever way round it is written, and holds
    // only for that call.
    for seed in [3u64, 11, 29] {
        let board = fixture.pair(&json!({"seed": seed}));
        let [a, b] = <[String; 2]>::try_from(offered(&board)).unwrap();
        let forward = fixture.pair(&json!({"seed": seed, "skip": [[a, b]]}));
        let reversed = fixture.pair(&json!({"seed": seed, "skip": [[b, a]]}));
        let upper = fixture.pair(&json!({"seed": seed, "skip": [[a.to_uppercase(), b]]}));
        assert_eq!(forward, reversed);
        assert_eq!(forward, upper);
        let mut again = offered(&forward);
        again.sort();
        let mut skipped = vec![a.clone(), b.clone()];
        skipped.sort();
        assert_ne!(again, skipped);
        assert_eq!(fixture.pair(&json!({"seed": seed})), board);
        // Skipping a pair of unknown ids changes nothing.
        let unknown =
            fixture.pair(&json!({"seed": seed, "skip": [[hex(genid().id), hex(genid().id)]]}));
        assert_eq!(unknown, board);
    }

    // Unseeded calls agree in shape, not necessarily in choice.
    for args in [json!({}), json!({"seed": null})] {
        let guest = fixture.guest_call(SYMBOL_PAIR, false, &args).unwrap();
        let hosted = fixture.hosted_mcp("goals_priority_pair", &args).unwrap();
        assert_eq!(guest.text.lines().count(), 2, "{}", guest.text);
        assert_eq!(hosted.text.lines().count(), 2, "{}", hosted.text);
    }
}

#[test]
fn rust_guest_priority_pair_refuses_what_the_hosted_tool_refuses() {
    let fixture = Fixture::new(|goals, _| {
        add(goals, "One", "curious", None, &[]);
        add(goals, "Two", "curious", None, &[]);
    });
    let a = "0123456789abcdef0123456789abcdef";
    let b = "fedcba9876543210fedcba9876543210";
    for args in [
        json!({"extra": true}),
        json!({"seed": 7, "skipped": []}),
        json!({"seed": -1}),
        json!({"seed": 1.5}),
        json!({"seed": "7"}),
        json!({"seed": true}),
        json!({"skip": null}),
        json!({"skip": "x"}),
        json!({"skip": [a, b]}),
        json!({"skip": [["only one"]]}),
        json!({"skip": [[a]]}),
        json!({"skip": [[a, b, a]]}),
        json!({"skip": [[a, 1]]}),
        json!({"skip": [null]}),
        json!({"skip": [{"a": a}]}),
        json!({"skip": [[a, "not hex at all, but 32 chars...."]]}),
        json!({"skip": [[a, &b[..31]]]}),
        json!({"skip": [[a, format!("{b}0")]]}),
    ] {
        let guest = fixture.guest_call(SYMBOL_PAIR, false, &args);
        let hosted = fixture.hosted_mcp("goals_priority_pair", &args);
        assert!(guest.is_err(), "guest accepted {args}: {guest:?}");
        assert!(hosted.is_err(), "hosted accepted {args}: {hosted:?}");
    }
    let bad_id = json!({"seed": 1, "skip": [[a, "zz23456789abcdef0123456789abcdef"]]});
    let guest = format!(
        "{:#}",
        fixture.guest_call(SYMBOL_PAIR, false, &bad_id).unwrap_err()
    );
    let hosted = format!(
        "{:#}",
        fixture
            .hosted_mcp("goals_priority_pair", &bad_id)
            .unwrap_err()
    );
    let says = "expected a full goal id in skip";
    assert!(
        guest.contains(says) && hosted.contains(says),
        "{guest}\n{hosted}"
    );
    let unknown = format!(
        "{:#}",
        fixture
            .guest_call(SYMBOL_PAIR, false, &json!({"x": 1}))
            .unwrap_err()
    );
    assert!(unknown.contains("unknown argument `x`"), "{unknown}");
    // Empty and repeated skips are fine.
    fixture.pair(&json!({"seed": 5, "skip": []}));
    fixture.pair(&json!({"seed": 5, "skip": [[a, b], [b, a]]}));
}

/// `top > middle > bottom` with the middle out of play: the path still
/// orders top over bottom. With a third playable goal and both its pairs
/// skipped (written reversed), nothing is left.
fn exhausted_through(remove_middle: impl FnOnce(&Goals, Id)) {
    let ids = RefCell::new(Vec::new());
    let fixture = Fixture::new(|goals, _| {
        let top = add(goals, "Top", "curious", None, &[]);
        let middle = add(goals, "Middle", "committed", None, &[]);
        let bottom = add(goals, "Bottom", "maintenance", None, &[]);
        goals.prioritize(&hex(top), &hex(middle), None).unwrap();
        goals.prioritize(&hex(middle), &hex(bottom), None).unwrap();
        ids.borrow_mut().extend([top, middle, bottom]);
    });
    let [top, middle, bottom] = <[Id; 3]>::try_from(ids.into_inner()).unwrap();
    remove_middle(&fixture.goals, middle);
    let mut ordered = vec![hex(top), hex(bottom)];
    ordered.sort();
    let mut others = BTreeSet::new();
    for seed in 0..16u64 {
        let board = fixture.pair(&json!({"seed": seed}));
        let mut pair = offered(&board);
        assert!(!pair.contains(&hex(middle)), "{}", board.text);
        pair.sort();
        assert_ne!(pair, ordered, "path through the middle ignored");
        others.extend(pair.into_iter().filter(|id| !ordered.contains(id)));
    }
    // "The last goal" the fixture always adds is the third playable goal.
    let [other] = <[String; 1]>::try_from(others.into_iter().collect::<Vec<_>>()).unwrap();
    let args = json!({"seed": 9, "skip": [[other, hex(top)], [hex(bottom), other]]});
    assert_eq!(
        fixture.pair(&args).text,
        "No unskipped incomparable pair among 3 playable goals in this view.\n"
    );
}

#[test]
fn rust_guest_priority_pair_follows_paths_through_goals_out_of_play() {
    exhausted_through(|goals, middle| {
        goals.move_goal(&hex(middle), "achieved", None).unwrap();
    });
    exhausted_through(|goals, middle| {
        goals.mark_recheck(&hex(middle), None).unwrap();
    });
}

#[test]
fn rust_guest_priority_pair_on_a_board_with_one_goal() {
    let fixture = Fixture::new(|_, _| ());
    for seed in [0u64, 1, 7] {
        assert_eq!(
            fixture.pair(&json!({"seed": seed})).text,
            "No unskipped incomparable pair among 1 playable goals in this view.\n"
        );
    }
}

#[test]
fn rust_guest_priority_pair_needs_no_builtin_on_legacy_or_switched_keys() -> Result<()> {
    check_pair_dispatch(false)?;
    check_pair_dispatch(true)
}

fn check_pair_dispatch(keyed: bool) -> Result<()> {
    use crate::config::NodeBinding;
    use crate::node_store::NodeStore;
    use crate::workspace::Workspace;
    use crate::workspace_dispatch::WorkspaceDispatch;
    use faculties::mcp::{Bytes, Faculty};
    use triblespace::core::{signing::SCHEME_ML_DSA_44, signing_key_file};

    let dir = tempfile::tempdir()?;
    let layout = crate::paths::Layout::new(dir.path().join("data"));
    std::fs::create_dir_all(&layout.dir)?;
    let signer = crate::init::prepare(&layout.bootstrap()).map_err(anyhow::Error::msg)?;
    let binding = NodeBinding {
        pile: layout.default_pile(),
        key: layout.default_key(),
        signer: signer.verifying_key().to_bytes(),
    };
    let storage = Storage::shared_local(binding.pile.clone(), Some(binding.key.clone()));
    if keyed {
        std::fs::rename(
            &binding.key,
            binding
                .key
                .with_file_name(signing_key_file::switch::RETIRED_NAME),
        )?;
        signing_key_file::init_typed(&binding.key, SCHEME_ML_DSA_44)?;
    }
    let mut node = NodeStore::open_node(&binding.pile, &binding.key)?;
    let faculty = node.writer.private_collection(&mut node.pile, "faculty")?;
    let goals_collection = node.writer.private_collection(&mut node.pile, "goals")?;
    let mut ws = Workspace::new("Priority pair");
    ws.routes = BTreeMap::from([
        (FACULTY_SCOPE_ID, faculty.handle()),
        (GOALS, goals_collection.handle()),
    ]);
    let view = node.config()?;
    let id = node.put_workspace(&view, &ws)?;
    node.close()?;

    let goals = Goals::with_storage(storage.clone().with_collections(ws.routes.clone()));
    for (title, status) in [
        ("Keyed one", "curious"),
        ("Keyed two", "committed"),
        ("Keyed three", "maintenance"),
        ("Keyed four", "curious"),
        ("Keyed done", "achieved"),
    ] {
        add(&goals, title, status, None, &[]);
    }
    let one = add(&goals, "Keyed top", "curious", None, &[]);
    let two = add(&goals, "Keyed bottom", "curious", None, &[]);
    goals.prioritize(&hex(one), &hex(two), None)?;
    let unclear = add(&goals, "Keyed unclear", "curious", None, &[]);
    goals.mark_unclear(&hex(unclear), None)?;

    let dispatch = || {
        let node = binding.clone();
        WorkspaceDispatch::with_shared_storage(binding.clone(), storage.clone(), move || {
            let mut store = NodeStore::open_node(&node.pile, &node.key)?;
            let view = store.config()?;
            store.close()?;
            Ok(view)
        })
    };
    let native = dispatch()?;
    let loaded = dispatch()?
        .with_excluded_builtin_tools(["goals_priority_pair"])
        .with_loaded_faculty_runtime(Arc::new(
            WorkspaceFacultyRuntime::with_host_trusted_collections([faculty.handle()]),
        ));
    let name = "goals_priority_pair";
    let call = |dispatch: &WorkspaceDispatch, args: &Value| -> Result<Board> {
        let mut board = Board {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut emit = |part| {
            match part {
                Part::Text { text } => board.text.push_str(&text),
                Part::Note { text } => board.notes.push(text),
                other => panic!("unexpected Goals output part: {other:?}"),
            }
            Ok(())
        };
        let mut args = args.clone();
        args["workspace"] = json!(format!("{id:X}"));
        dispatch.call(
            name,
            Bytes::from_source(serde_json::to_vec(&args)?),
            &mut Out::new(&mut emit),
        )?;
        Ok(board)
    };
    let cases: Vec<Value> = (0..12u64)
        .map(|seed| json!({"seed": seed}))
        .chain([
            json!({"seed": 4, "skip": [[hex(one), hex(two)]]}),
            json!({"seed": 4, "skip": [[hex(two), hex(one)]]}),
        ])
        .collect();
    let expected: Vec<Board> = cases
        .iter()
        .map(|args| call(&native, args))
        .collect::<Result<_>>()?;
    assert!(expected.iter().all(|board| board.text.lines().count() == 2));
    assert!(
        call(&loaded, &cases[0])
            .unwrap_err()
            .to_string()
            .contains("not enabled")
    );
    let schemas = guest_manifest::builtin_tool_schemas()?;
    let tool = &schemas[name];
    let input = CapabilityResource::new([0xE5; 32]);
    publish_tool_revision(
        &storage,
        faculty,
        name,
        &tool.description,
        &tool.input_schema,
        &[GOALS],
        SYMBOL_PAIR,
        None,
        Some(&ArtifactPublish {
            bytes: &IMAGE,
            build_input_digest: &hex::encode(input.as_bytes()),
            artifact_digest: &hex::encode(artifact_resource(input, &IMAGE).as_bytes()),
            target: crate::HOST_TARGET,
            toolchain: None,
        }),
        &[],
    )?;
    for (args, expected) in cases.iter().zip(&expected) {
        assert_eq!(&call(&loaded, args)?, expected, "{keyed} {args}");
    }
    for bad in [
        json!({"seed": -1}),
        json!({"skip": [["x"]]}),
        json!({"extra": 1}),
    ] {
        assert!(call(&native, &bad).is_err(), "native accepted {bad}");
        assert!(call(&loaded, &bad).is_err(), "guest accepted {bad}");
    }
    Ok(())
}

#[test]
fn priority_pair_raw_json_signed_seed_boundary_matches() {
    let fixture = Fixture::new(|goals, _| {
        add(goals, "One", "curious", None, &[]);
        add(goals, "Two", "curious", None, &[]);
    });
    let maximum: Value = serde_json::from_str(r#"{"seed":9223372036854775807}"#).unwrap();
    assert_eq!(maximum["seed"].as_i64(), Some(i64::MAX));
    fixture.pair(&maximum);
    let overflow: Value = serde_json::from_str(r#"{"seed":9223372036854775808}"#).unwrap();
    assert_eq!(overflow["seed"].as_u64(), Some(i64::MAX as u64 + 1));
    assert!(fixture.hosted_mcp("goals_priority_pair", &overflow).is_err());
    assert!(fixture.guest_call(SYMBOL_PAIR, false, &overflow).is_err());
}
