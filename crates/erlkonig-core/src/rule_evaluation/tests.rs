//! Model-free controls over synthetic in-memory stores. Rules, readings and
//! inputs are native facts under fresh opaque test ids; no colony rule,
//! reading, pile or model is consulted.

use super::*;
use ed25519_dalek::{SigningKey, VerifyingKey};
use std::time::Instant;
use triblespace::core::collection::{
    AdmissionPolicy, CollectionPolicy, CollectionSnapshotExt, CollectionStoreExt,
};
use triblespace::core::metadata;
use triblespace::core::reactive::{collection::schema as reading, schema as rule};
use triblespace::core::repo::memoryrepo::{MemoryRepo, MemoryRepoSnapshot};
use triblespace::core::trible::Trible;

type Root = Collection<blobencodings::SimpleArchive>;

fn key() -> SigningKey {
    SigningKey::from_bytes(&[0x52; 32])
}

fn store() -> MemoryRepo {
    MemoryRepo::for_host(key().verifying_key())
}

fn root(store: &mut MemoryRepo, name: &str, writer: VerifyingKey) -> Root {
    let read = AdmissionPolicy::direct(key().verifying_key());
    store
        .collection(
            name,
            CollectionPolicy::new(read, AdmissionPolicy::direct(writer)),
        )
        .unwrap()
}

fn link(facts: &mut TribleSet, e: Id, a: Id, v: Id) {
    let v: Inline<inlineencodings::GenId> = v.to_inline();
    facts.insert(&Trible::force(&e, &a, &v));
}

fn clause(facts: &mut TribleSet, revision: Id, relation: Id, s: Id, p: Id, o: Id) {
    let c = *genid();
    link(facts, revision, relation, c);
    link(facts, c, rule::subject.id(), s);
    link(facts, c, rule::predicate.id(), p);
    link(facts, c, rule::object.id(), o);
}

/// `(?x input ?y)` concludes `(?x output ?y)`.
fn annotate(input: Id, output: Id) -> (Id, TribleSet) {
    let (revision, x, y) = (*genid(), *genid(), *genid());
    let mut facts = TribleSet::new();
    link(&mut facts, revision, rule::operation.id(), rule::POSITIVE);
    clause(&mut facts, revision, rule::matches.id(), x, input, y);
    clause(&mut facts, revision, rule::emits.id(), x, output, y);
    (revision, facts)
}

/// `(?a next ?b)` constructs `?c { prev: ?b }` and concludes `(?b next ?c)`:
/// every conclusion is a new premise, so the rule never quiesces.
fn chain(next: Id, prev: Id) -> (Id, TribleSet) {
    let (revision, a, b, c) = (*genid(), *genid(), *genid(), *genid());
    let mut facts = TribleSet::new();
    link(&mut facts, revision, rule::operation.id(), rule::POSITIVE);
    clause(&mut facts, revision, rule::matches.id(), a, next, b);
    clause(&mut facts, revision, rule::core.id(), c, prev, b);
    clause(&mut facts, revision, rule::emits.id(), b, next, c);
    (revision, facts)
}

fn select(revisions: &[Id], supersedes: &[Id]) -> Fragment {
    entity! { _ @
        reading::reading_of: ENVIRONMENT_ANCHOR,
        reading::selects*: revisions.iter().copied(),
        metadata::supersedes*: supersedes.iter().copied(),
    }
}

fn commit(store: &mut MemoryRepo, root: Root, fragment: impl Into<Fragment>) {
    store.commit(root, &key(), fragment.into()).unwrap();
}

fn held(store: &mut MemoryRepo, root: Root) -> TribleSet {
    store
        .snapshot()
        .unwrap()
        .collection(root)
        .unwrap()
        .view()
        .unwrap()
}

fn has(facts: &TribleSet, e: Id, a: Id, v: Id) -> bool {
    let mut probe = TribleSet::new();
    link(&mut probe, e, a, v);
    probe.difference(facts).is_empty()
}

fn evaluators(store: &mut MemoryRepo, roots: &[Root]) -> Evaluators<MemoryRepoSnapshot> {
    let mut evaluators = Evaluators::new(NodeKey::Legacy(key()));
    let routed: Vec<_> = roots.iter().map(|root| root.handle()).collect();
    evaluators.retarget(&store.snapshot().unwrap(), &routed);
    evaluators
}

/// Rounds until two in a row do nothing, as the session loop would see them.
fn settle(evaluators: &mut Evaluators<MemoryRepoSnapshot>, store: &mut MemoryRepo) -> Round {
    let mut total = Round::default();
    let mut idle = 0;
    for _ in 0..16 {
        let round = evaluators.poll_at(store, 0);
        idle = if round.firings == 0 && round.publications == 0 {
            idle + 1
        } else {
            0
        };
        total.firings += round.firings;
        total.publications += round.publications;
        if idle == 2 {
            return total;
        }
    }
    panic!("did not settle: {total:?}");
}

#[test]
fn new_input_concludes_and_quiet_input_publishes_nothing() {
    let mut store = store();
    let root = root(&mut store, "rules", key().verifying_key());
    let (input, output) = (*genid(), *genid());
    let (revision, program) = annotate(input, output);
    commit(&mut store, root, program);
    commit(&mut store, root, select(&[revision], &[]));
    let mut evaluators = evaluators(&mut store, &[root]);
    assert_eq!(evaluators.len(), 1);
    assert!(evaluators.skipped().is_empty());

    // A program with nothing to match publishes nothing.
    assert_eq!(settle(&mut evaluators, &mut store).publications, 0);

    let (x, y) = (*genid(), *genid());
    let mut fact = TribleSet::new();
    link(&mut fact, x, input, y);
    commit(&mut store, root, fact);
    let concluded = settle(&mut evaluators, &mut store);
    assert_eq!((concluded.firings, concluded.publications), (1, 1));
    let facts = held(&mut store, root);
    assert!(has(&facts, x, output, y));
    assert_eq!(evaluators.problem(), None);

    // Quiet input: no firing, no commit, the held facts stay exactly as they are.
    for _ in 0..4 {
        let round = evaluators.poll_at(&mut store, 0);
        assert_eq!((round.firings, round.publications), (0, 0));
    }
    assert_eq!(held(&mut store, root), facts);
}

#[test]
fn a_restarted_node_evaluates_input_that_arrived_while_it_was_down() {
    let mut store = store();
    let root = root(&mut store, "rules", key().verifying_key());
    let (input, output) = (*genid(), *genid());
    let (revision, program) = annotate(input, output);
    commit(&mut store, root, program);
    commit(&mut store, root, select(&[revision], &[]));
    let (x1, x2, y) = (*genid(), *genid(), *genid());
    let mut first = TribleSet::new();
    link(&mut first, x1, input, y);
    commit(&mut store, root, first);
    let mut running = evaluators(&mut store, &[root]);
    assert_eq!(settle(&mut running, &mut store).publications, 1);
    drop(running);

    let mut downtime = TribleSet::new();
    link(&mut downtime, x2, input, y);
    commit(&mut store, root, downtime);
    let mut restarted = evaluators(&mut store, &[root]);
    let caught_up = settle(&mut restarted, &mut store);
    // The old firing recurs in memory but its conclusion is already held.
    assert_eq!(caught_up.publications, 1, "{caught_up:?}");
    let facts = held(&mut store, root);
    assert!(has(&facts, x1, output, y) && has(&facts, x2, output, y));
}

#[test]
fn a_new_reading_changes_which_rules_run_and_keeps_old_conclusions() {
    let mut store = store();
    let root = root(&mut store, "rules", key().verifying_key());
    let (input, out_a, out_b) = (*genid(), *genid(), *genid());
    let (a, program_a) = annotate(input, out_a);
    let (b, program_b) = annotate(input, out_b);
    commit(&mut store, root, program_a);
    commit(&mut store, root, program_b);
    let first = select(&[a], &[]);
    let first_id = first.root().unwrap();
    commit(&mut store, root, first);
    let (x1, x2, y) = (*genid(), *genid(), *genid());
    let mut fact = TribleSet::new();
    link(&mut fact, x1, input, y);
    commit(&mut store, root, fact);
    let mut evaluators = evaluators(&mut store, &[root]);
    settle(&mut evaluators, &mut store);
    let facts = held(&mut store, root);
    assert!(has(&facts, x1, out_a, y) && !has(&facts, x1, out_b, y));

    commit(&mut store, root, select(&[b], &[first_id]));
    let mut fact = TribleSet::new();
    link(&mut fact, x2, input, y);
    commit(&mut store, root, fact);
    settle(&mut evaluators, &mut store);
    let facts = held(&mut store, root);
    assert!(has(&facts, x2, out_b, y), "the newly selected rule runs");
    assert!(
        !has(&facts, x2, out_a, y),
        "the deselected rule no longer runs"
    );
    assert!(has(&facts, x1, out_a, y), "its earlier conclusion remains");
    assert!(
        has(&facts, x1, out_b, y),
        "a newly selected rule seeds from all current facts"
    );
}

#[test]
fn two_workspace_roots_never_see_each_others_facts() {
    let mut store = store();
    let (input, output) = (*genid(), *genid());
    let (revision, program) = annotate(input, output);
    let [one, two] = ["one", "two"].map(|name| {
        let root = root(&mut store, name, key().verifying_key());
        commit(&mut store, root, program.clone());
        commit(&mut store, root, select(&[revision], &[]));
        root
    });
    let mut evaluators = evaluators(&mut store, &[one, two]);
    assert_eq!(evaluators.len(), 2);
    let before = held(&mut store, one);
    let (x, y) = (*genid(), *genid());
    let mut fact = TribleSet::new();
    link(&mut fact, x, input, y);
    commit(&mut store, two, fact);
    assert_eq!(settle(&mut evaluators, &mut store).publications, 1);
    assert!(has(&held(&mut store, two), x, output, y));
    assert_eq!(
        held(&mut store, one),
        before,
        "nothing crossed into the other root"
    );
}

#[test]
fn a_self_producing_rule_stays_within_its_bound_and_keeps_yielding() {
    let mut store = store();
    let root = root(&mut store, "rules", key().verifying_key());
    let (next, prev) = (*genid(), *genid());
    let (revision, program) = chain(next, prev);
    commit(&mut store, root, program);
    commit(&mut store, root, select(&[revision], &[]));
    let mut seed = TribleSet::new();
    link(&mut seed, *genid(), next, *genid());
    commit(&mut store, root, seed);
    let mut evaluators = evaluators(&mut store, &[root]);
    let mut size = held(&mut store, root).len();
    for _ in 0..3 {
        let began = Instant::now();
        let round = evaluators.poll_at(&mut store, 0);
        // One chunk's search may overrun the time bound; never unbounded.
        assert!(
            began.elapsed() < BOUNDS.time + Duration::from_secs(5),
            "{:?}",
            began.elapsed()
        );
        assert!(
            round.firings > 0 && round.firings <= BOUNDS.firings,
            "{round:?}"
        );
        assert!(round.publications > 0);
        let grown = held(&mut store, root).len();
        assert!(grown > size, "each round resumes the unfinished work");
        size = grown;
    }
    assert_eq!(evaluators.problem(), None, "pending work is not a failure");
}

#[test]
fn a_root_this_node_cannot_write_is_left_to_its_writers() {
    let mut store = store();
    let other = SigningKey::from_bytes(&[0x53; 32]).verifying_key();
    let foreign = root(&mut store, "theirs", other);
    let own = root(&mut store, "ours", key().verifying_key());
    let mut evaluators = evaluators(&mut store, &[foreign, own]);
    assert_eq!(evaluators.len(), 1);
    assert_eq!(evaluators.skipped().len(), 1);
    assert!(
        evaluators.skipped()[0].contains("not admitted to write"),
        "{:?}",
        evaluators.skipped()
    );
    // Routing it away drops its evaluator; nothing else is retained.
    evaluators.retarget(&store.snapshot().unwrap(), &[]);
    assert_eq!((evaluators.len(), evaluators.skipped().len()), (0, 0));
}

#[test]
fn switched_evaluator_cannot_borrow_its_retained_keys_write_grant() {
    use faculties::storage::KeyedNode;
    use triblespace::core::signing::Signer;

    let mut store = store();
    let retained = key().verifying_key();
    let legacy = root(&mut store, "historical", retained);
    assert_eq!(evaluators(&mut store, &[legacy]).len(), 1);
    let active = Signer::ml_dsa_44_from_seed(&[0x53; 32]).unwrap();
    let node = KeyedNode::new(active, Some(retained)).unwrap();
    let mut switched = Evaluators::<MemoryRepoSnapshot>::new(NodeKey::Keyed(node));
    switched.retarget(&store.snapshot().unwrap(), &[legacy.handle()]);
    assert_eq!(switched.len(), 0);
    assert_eq!(switched.skipped().len(), 1);
    assert!(switched.skipped()[0].contains("not admitted to write"));
}

#[test]
fn a_forked_reading_runs_nothing_and_says_so() {
    let mut store = store();
    let root = root(&mut store, "rules", key().verifying_key());
    let (input, output) = (*genid(), *genid());
    let (a, program_a) = annotate(input, output);
    let (b, program_b) = annotate(input, output);
    commit(&mut store, root, program_a);
    commit(&mut store, root, program_b);
    commit(&mut store, root, select(&[a], &[]));
    commit(&mut store, root, select(&[b], &[]));
    let (x, y) = (*genid(), *genid());
    let mut fact = TribleSet::new();
    link(&mut fact, x, input, y);
    commit(&mut store, root, fact);
    let mut evaluators = evaluators(&mut store, &[root]);
    assert_eq!(settle(&mut evaluators, &mut store).publications, 0);
    assert!(!has(&held(&mut store, root), x, output, y));
    let problem = evaluators.problem().unwrap();
    assert!(
        problem.contains("unresolved") && problem.contains("Fork"),
        "{problem}"
    );
}

#[test]
fn two_routed_clocks_wake_in_order_without_more_input() {
    use triblespace::core::reactive::text;
    let mut store = store();
    let roots = ["late", "early"].map(|name| root(&mut store, name, key().verifying_key()));
    for (root, due) in roots.into_iter().zip([900_000_000_i128, 200_000_000]) {
        let [r, m, c, e, item, source, output, when, subject] = std::array::from_fn(|_| *genid());
        let src = format!(r#"
            rule id"{r:x}" {{
                operation POSITIVE;
                matches id"{m:x}" (id"{item:x}" id"{source:x}" id"{when:x}");
                constraint id"{c:x}" CLOCK_ELAPSED(id"{when:x}", id"{when:x}");
                emits id"{e:x}" (id"{item:x}" id"{output:x}" id"{when:x}");
            }}"#);
        let mut program = text::parse(src.into_bytes().into()).unwrap() + select(&[r], &[]);
        let point: Inline<inlineencodings::NsTAIInterval> = (due, due).try_to_inline().unwrap();
        program.facts_mut().insert(&Trible::force(&subject, &source, &point));
        commit(&mut store, root, program);
    }
    let mut drivers = evaluators(&mut store, &roots);
    assert_eq!(drivers.poll_at(&mut store, 0).firings, 0);
    assert_eq!(drivers.wait_after(0, Duration::ZERO), Duration::from_millis(200));
    assert_eq!(drivers.wait_after(0, Duration::from_millis(75)), Duration::from_millis(125));
    assert_eq!(drivers.wait_after(0, Duration::from_millis(300)), Duration::ZERO);
    assert_eq!(drivers.poll_at(&mut store, 199_999_999).firings, 0);
    assert_eq!(drivers.wait_after(199_999_999, Duration::ZERO), Duration::from_nanos(1));
    assert_eq!(drivers.poll_at(&mut store, 200_000_000).publications, 1);
    assert_eq!(drivers.wait_after(200_000_000, Duration::ZERO), Duration::from_millis(700));
    let mut reopened = evaluators(&mut store, &roots);
    assert_eq!(reopened.poll_at(&mut store, 500_000_000).publications, 0);
    assert_eq!(reopened.wait_after(500_000_000, Duration::ZERO), Duration::from_millis(400));
    assert_eq!(reopened.poll_at(&mut store, 900_000_000).publications, 1);
    assert_eq!(reopened.wait_after(900_000_000, Duration::ZERO), Duration::from_secs(1));
    assert_eq!(reopened.poll_at(&mut store, 900_000_001).publications, 0);
    assert_eq!(reopened.problem(), None);
}
