//! A query over [`HostFacts`](erlkonig_guest::HostFacts) answers as the same
//! query over the facts does.

mod host;

use std::collections::{BTreeSet, HashSet};

use erlkonig_guest::Outcome;
use host::{as_guest, graph, Store};
use triblespace::core::query::TriblePattern;
use triblespace::prelude::inlineencodings::GenId;
use triblespace::prelude::*;

type Triples = BTreeSet<(Id, Id, Id)>;

/// Every shape of pattern the engine can ask for, joined or alone.
fn answers<P: TriblePattern>(facts: &P, nodes: &[Id], edges: &[Id]) -> Vec<Triples> {
    let node = |n: usize| -> Inline<GenId> { nodes[n].to_inline() };
    let edge = |n: usize| -> Inline<GenId> { edges[n].to_inline() };
    vec![
        find!((e: Id, a: Id, v: Id), facts.pattern::<GenId>(e, a, v)).collect(),
        find!((e: Id, v: Id), facts.pattern::<GenId>(e, edge(0), v))
            .map(|(e, v)| (e, edges[0], v))
            .collect(),
        find!((a: Id, v: Id), facts.pattern::<GenId>(node(1), a, v))
            .map(|(a, v)| (nodes[1], a, v))
            .collect(),
        find!((e: Id, a: Id), facts.pattern::<GenId>(e, a, node(2)))
            .map(|(e, a)| (e, a, nodes[2]))
            .collect(),
        // One variable in two positions: a goal that is its own parent.
        find!((x: Id, a: Id), facts.pattern::<GenId>(x, a, x))
            .map(|(x, a)| (x, a, x))
            .collect(),
        find!(x: Id, facts.pattern::<GenId>(x, edge(1), x))
            .map(|x| (x, edges[1], x))
            .collect(),
        // Two steps, and a triangle that closes on itself.
        find!(
            (x: Id, y: Id, z: Id),
            and!(facts.pattern::<GenId>(x, edge(0), y), facts.pattern::<GenId>(y, edge(1), z))
        )
        .collect(),
        find!(
            (x: Id, y: Id, z: Id),
            and!(
                facts.pattern::<GenId>(x, edge(0), y),
                facts.pattern::<GenId>(y, edge(0), z),
                facts.pattern::<GenId>(z, edge(0), x)
            )
        )
        .collect(),
        // Either way round: a union asks its members whether they still hold.
        find!(
            (x: Id, y: Id),
            or!(
                and!(facts.pattern::<GenId>(x, edge(0), y), facts.pattern::<GenId>(x, edge(1), y)),
                and!(facts.pattern::<GenId>(y, edge(2), x), facts.pattern::<GenId>(x, edge(2), y))
            )
        )
        .map(|(x, y)| (x, y, y))
        .collect(),
        // Nothing left to solve: the board's tag filter.
        nodes
            .iter()
            .enumerate()
            .filter(|&(n, _)| exists!(facts.pattern::<GenId>(node(0), edge(0), node(n))))
            .map(|(_, &v)| (nodes[0], edges[0], v))
            .collect(),
    ]
}

#[test]
fn every_pattern_answers_as_the_facts_do() {
    let role = genid().id;
    let mut loops = 0;
    for seed in 0..200 {
        let (facts, nodes, edges) = graph(seed);
        let expected = answers(&facts, &nodes, &edges);
        let guest = as_guest(&facts, &HashSet::new(), |host| {
            answers(&host.facts(role), &nodes, &edges)
        });
        assert_eq!(guest, expected, "seed {seed}");
        loops += expected[4].len();
    }
    assert!(loops > 50, "only {loops} goals were their own parent");
}

/// The engine may move a query to other threads; a guest may not.
#[test]
fn reading_the_host_from_another_thread_is_the_calls_error() {
    let (facts, nodes, edges) = graph(3);
    let current = HashSet::new();
    let store = Store {
        facts: &facts,
        current: &current,
    };
    let outcome = host::host(&store).run(|host| {
        let view = host.facts(genid().id);
        std::thread::scope(|scope| {
            scope
                .spawn(|| answers(&view, &nodes, &edges))
                .join()
                .unwrap();
        });
        Ok("No goals yet.".to_owned())
    });
    let Outcome::Error(error) = outcome else {
        panic!("{outcome:?}");
    };
    assert!(error.contains("thread"), "{error}");
}
