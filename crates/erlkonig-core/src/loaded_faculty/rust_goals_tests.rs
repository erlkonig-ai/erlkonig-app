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
const SYMBOL_ADD: &str = "erlkonig_goals_add";
const SYMBOL_MOVE: &str = "erlkonig_goals_move";
const SYMBOL_TAG: &str = "erlkonig_goals_tag";

/// The guest image, built once by cargo from this checkout.
static IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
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
        add(&goals, "The last goal", "todo", None, &[]);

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
        "doing",
        None,
        &["urgent", "work"],
    );
    note(goals, parent, "one");
    note(goals, parent, "two");
    let child = add(goals, "Child", "doing", Some(parent), &["work"]);
    note(goals, child, "only");
    add(goals, "Grandchild", "doing", Some(child), &[]);
    add(
        goals,
        "Hidden child of a shown parent",
        "done",
        Some(parent),
        &["urgent"],
    );
    add(goals, "Own column", "review", None, &["urgent"]);
    let low = add(goals, "Low", "todo", None, &["backlog"]);
    let high = add(goals, "High", "todo", None, &["urgent"]);
    let middle = add(goals, "Middle", "todo", None, &[]);
    let hex = |id: Id| format!("{id:x}");
    goals.prioritize(&hex(high), &hex(middle), None).unwrap();
    goals.prioritize(&hex(middle), &hex(low), None).unwrap();
    goals.move_goal(&hex(low), "doing", None).unwrap();
    goals.move_goal(&hex(low), "todo", None).unwrap();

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
    for op in [1, 2, 3, 4, 5, 7, 14, 15, 17] {
        assert!(kinds.contains(&op), "op {op} is never asked: {kinds:?}");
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
    let seeded_id = add(&fixture.goals, "Seeded goal", "todo", None, &["alpha"]);
    let seeded_hex = format!("{seeded_id:x}");
    let seeded_prefix = &seeded_hex[..10];
    let before = fixture.hosted(&json!({"all": true}));

    // 1. Read-only host (empty allowed_write_roles): every write tool refuses
    //    and leaves the board completely unchanged.
    for (symbol, args) in [
        (SYMBOL_ADD, json!({"title": "Blocked write"})),
        (SYMBOL_MOVE, json!({"id": seeded_prefix, "status": "doing"})),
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
                "status": "todo",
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
    assert!(shown.contains("Status: todo"), "{shown}");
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
                "status": "todo"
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

    // 4. goals_move via prefix: updates maintained LWW status register immediately.
    let moved = fixture
        .guest_call(
            SYMBOL_MOVE,
            true,
            &json!({"id": &goal_hex[..10], "status": " DOING "}),
        )
        .unwrap();
    assert_eq!(moved.text, format!("Moved goal {goal_hex} to doing\n"));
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
            json!({"id": goal_hex, "status": "done", "persona": "ada"}),
            "persona attribution is not yet supported",
        ),
        (
            SYMBOL_ADD,
            json!({"title": "Tell @ada about this"}),
            "@mentions are not yet supported",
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
    let goal_id = add(&fixture.goals, "Rollback target", "todo", None, &["keep"]);
    let goal_prefix = format!("{goal_id:x}")[..10].to_owned();

    // Check move (OP_STAGE_INTRINSIC + OP_STAGE_ROOTED + OP_PUT_BLOB + OP_NOW_TAI)
    // and tag (stage_fragment -> OP_PUT_BLOB + OP_STAGE_ROOTED).
    for (symbol, args, required_ops) in [
        (
            SYMBOL_MOVE,
            json!({"id": goal_prefix, "status": "doing"}),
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
            "todo",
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

/// What a call costs, by operation. Run by hand:
/// `cargo test -p erlkonig-core --release --lib the_cost -- --ignored --nocapture`
#[test]
#[ignore = "a measurement"]
fn the_cost_of_a_board_by_operation() {
    let goals: usize = std::env::var("GOALS").map_or(700, |n| n.parse().unwrap());
    let board = Fixture::new(|store, _| {
        let mut parent = None;
        for n in 0..goals {
            let status = ["todo", "todo", "todo", "doing", "done"][n % 5];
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
