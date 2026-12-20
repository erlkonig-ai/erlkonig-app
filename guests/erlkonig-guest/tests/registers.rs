//! A register in one arm of a union: an arm whose state is not current is dead,
//! and nothing of it may come through the other arm's bindings.

mod host;

use std::collections::{BTreeSet, HashSet};

use rand::{rngs::StdRng, Rng, SeedableRng};
use triblespace::core::query::{ContainsConstraint, TriblePattern};
use triblespace::prelude::inlineencodings::GenId;
use triblespace::prelude::*;

type Pairs = BTreeSet<(Id, Id)>;

/// `(e, v)` where `e` is current and `e first v`, or `e second v`.
fn current_first_or_second<'a, P, R>(facts: &'a P, current: R, first: Id, second: Id) -> Pairs
where
    P: TriblePattern,
    R: ContainsConstraint<'a, GenId, Constraint: Send + Sync + 'a> + Copy,
{
    find!(
        (e: Id, v: Id),
        or!(
            and!(current.has(e), facts.pattern::<GenId>(e, first.to_inline(), v)),
            facts.pattern::<GenId>(e, second.to_inline(), v)
        )
    )
    .collect()
}

#[test]
fn a_state_that_is_not_current_keeps_its_arm_dead() {
    let role = genid().id;
    let mut dead = 0;
    for seed in 0..200 {
        let mut rng = StdRng::seed_from_u64(seed);
        let (facts, nodes, edges) = host::graph(seed);
        let current: HashSet<Id> = nodes
            .iter()
            .copied()
            .filter(|_| rng.gen_bool(0.5))
            .collect();
        // By hand, with no query: what the union means.
        let mut expected = Pairs::new();
        for fact in facts.iter() {
            let Ok(v) = fact.v::<GenId>().try_from_inline::<Id>() else {
                continue;
            };
            let first = *fact.a() == edges[0];
            dead += usize::from(first && !current.contains(fact.e()));
            if *fact.a() == edges[1] || (first && current.contains(fact.e())) {
                expected.insert((*fact.e(), v));
            }
        }
        let guest = host::as_guest(&facts, &current, |host| {
            let facts = host.facts(role);
            current_first_or_second(
                &facts,
                host.register(role, edges[2], edges[2]),
                edges[0],
                edges[1],
            )
        });
        assert_eq!(guest, expected, "guest, seed {seed}");
    }
    assert!(dead > 100, "only {dead} states were not current");
}
