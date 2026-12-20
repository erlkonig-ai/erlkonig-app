//! A query over [`HostFacts`] answers as the same query over the facts does.
//!
//! The host here is the smallest one that can answer the pattern operations:
//! each is one call on a `TribleSet`'s own constraint, as in the app's
//! dispatcher. The app tests the adapters against that dispatcher itself.

use std::collections::BTreeSet;
use std::ffi::{c_int, c_void};

use erlkonig_guest::{Host, HostFacts, Outcome};
use rand::{rngs::StdRng, Rng, SeedableRng};
use triblespace::core::inline::encodings::UnknownInline;
use triblespace::core::query::{
    Binding, Constraint, Frontier, ProposalBuffer, Term, TriblePattern, Variable,
};
use triblespace::prelude::inlineencodings::GenId;
use triblespace::prelude::*;

fn term<S: InlineEncoding>(request: &[u8], at: usize, variable: usize) -> (Term<S>, [u8; 32]) {
    let raw: [u8; 32] = request[at + 1..at + 33].try_into().unwrap();
    let term = match request[at] {
        0 => Term::Var(Variable::new(variable)),
        _ => Term::Const(Inline::new(raw)),
    };
    (term, raw)
}

fn answer(facts: &TribleSet, op: u32, request: &[u8]) -> Vec<u8> {
    let frontier = Frontier::default();
    let free = || Variable::<GenId>::new(0);
    let solve = |slot: u8, at: usize| {
        let (e, e_raw) = term::<GenId>(request, at, 1);
        let (a, a_raw) = term::<GenId>(request, at + 33, 2);
        let (v, v_raw) = term::<UnknownInline>(request, at + 66, 3);
        match slot {
            0 => (facts.pattern(free(), a, v), e_raw),
            1 => (facts.pattern(e, free(), v), a_raw),
            _ => (
                facts.pattern(e, a, Variable::<UnknownInline>::new(0)),
                v_raw,
            ),
        }
    };
    let rows = || u32::from_le_bytes(request[17..21].try_into().unwrap()) as usize;
    match op {
        1 => {
            let (pattern, _) = solve(request[16], 17);
            let count = pattern.estimate(0, &Binding::default()).unwrap_or(0) as u64;
            count.to_le_bytes().to_vec()
        }
        2 => (0..rows())
            .flat_map(|row| {
                let mut found = ProposalBuffer::new();
                solve(request[16], 21 + row * 99)
                    .0
                    .propose(0, &frontier, &mut found);
                let values: Vec<[u8; 32]> = found.live_values(0).copied().collect();
                let mut out = (values.len() as u32).to_le_bytes().to_vec();
                out.extend(values.into_iter().flatten());
                out
            })
            .collect(),
        3 => (0..rows())
            .map(|row| {
                let (pattern, value) = solve(request[16], 21 + row * 99);
                let mut one = ProposalBuffer::new();
                one.open(0);
                one.push(value);
                pattern.confirm(0, &frontier, &mut one.region(0));
                u8::from(one.count_live(0) > 0)
            })
            .collect(),
        16 => {
            let held = facts
                .pattern(
                    term::<GenId>(request, 16, 0).0,
                    term::<GenId>(request, 49, 1).0,
                    term::<UnknownInline>(request, 82, 2).0,
                )
                .satisfied(&Binding::default());
            vec![u8::from(held)]
        }
        other => panic!("op {other}"),
    }
}

unsafe extern "C" fn op(
    ctx: *mut c_void,
    op: u32,
    request: *const u8,
    len: usize,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> c_int {
    let facts = &*ctx.cast::<TribleSet>();
    let answer = answer(facts, op, std::slice::from_raw_parts(request, len)).into_boxed_slice();
    *out_len = answer.len();
    // The length travels in a header so that `free` can rebuild the box.
    let mut framed = (answer.len() as u64).to_le_bytes().to_vec();
    framed.extend_from_slice(&answer);
    *out = Box::into_raw(framed.into_boxed_slice()).cast::<u8>().add(8);
    0
}

unsafe extern "C" fn free(answer: *mut u8) {
    let start = answer.sub(8);
    let len = u64::from_le_bytes(std::slice::from_raw_parts(start, 8).try_into().unwrap());
    drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
        start,
        8 + len as usize,
    )));
}

/// Run `body` over `facts` as a guest would see them.
fn as_guest<T>(facts: &TribleSet, role: Id, body: impl FnOnce(HostFacts<'_>) -> T) -> T {
    let host = unsafe { Host::new(op, free, std::ptr::from_ref(facts).cast_mut().cast()) };
    let mut result = None;
    let outcome = host.run(|host| {
        result = Some(body(host.facts(role)));
        Ok(String::new())
    });
    assert_eq!(outcome, Outcome::Text(String::new()));
    result.unwrap()
}

/// A dense little graph: few ids, so that loops and shared neighbours happen.
fn graph(seed: u64) -> (TribleSet, Vec<Id>, Vec<Id>) {
    let mut rng = StdRng::seed_from_u64(seed);
    let nodes: Vec<Id> = (0..6).map(|_| genid().id).collect();
    let edges: Vec<Id> = (0..3).map(|_| genid().id).collect();
    let mut facts = TribleSet::new();
    for _ in 0..rng.gen_range(0..40) {
        let to: Inline<GenId> = nodes[rng.gen_range(0..nodes.len())].to_inline();
        facts.insert(&Trible::force(
            &nodes[rng.gen_range(0..nodes.len())],
            &edges[rng.gen_range(0..edges.len())],
            &to,
        ));
    }
    (facts, nodes, edges)
}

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
        let guest = as_guest(&facts, role, |facts| answers(&facts, &nodes, &edges));
        assert_eq!(guest, expected, "seed {seed}");
        loops += expected[4].len();
    }
    assert!(loops > 50, "only {loops} goals were their own parent");
}

/// The engine may move a query to other threads; a guest may not.
#[test]
fn reading_the_host_from_another_thread_is_the_calls_error() {
    let (facts, nodes, edges) = graph(3);
    let host = unsafe { Host::new(op, free, std::ptr::from_ref(&facts).cast_mut().cast()) };
    let outcome = host.run(|host| {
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
