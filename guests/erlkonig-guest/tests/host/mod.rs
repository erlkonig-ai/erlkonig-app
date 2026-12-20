//! The smallest host that can answer a guest's queries: each operation is one
//! call on a `TribleSet`'s own constraint, or on a set of current states, as in
//! the app's dispatcher.
#![allow(dead_code)]

use std::collections::HashSet;
use std::ffi::{c_int, c_void};

use erlkonig_guest::{Host, Outcome};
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

/// What the host holds: facts, and the states its one register calls current.
pub struct Store<'a> {
    pub facts: &'a TribleSet,
    pub current: &'a HashSet<Id>,
}

fn answer(store: &Store<'_>, op: u32, request: &[u8]) -> Vec<u8> {
    let Store { facts, current } = store;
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
        4 => (current.len() as u64).to_le_bytes().to_vec(),
        5 => {
            let mut out = (current.len() as u32).to_le_bytes().to_vec();
            for state in *current {
                let state: Inline<GenId> = state.to_inline();
                out.extend_from_slice(&state.raw);
            }
            out
        }
        6 => request[52..]
            .chunks_exact(32)
            .map(|state| {
                let state = Inline::<GenId>::new(state.try_into().unwrap());
                let held = state
                    .try_from_inline::<Id>()
                    .is_ok_and(|id| current.contains(&id));
                u8::from(held)
            })
            .collect(),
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
    let store = &*ctx.cast::<Store<'_>>();
    let answer = answer(store, op, std::slice::from_raw_parts(request, len)).into_boxed_slice();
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

/// The host itself, for a test that ends the call its own way.
pub fn host(store: &Store<'_>) -> Host {
    unsafe { Host::new(op, free, std::ptr::from_ref(store).cast_mut().cast()) }
}

/// Run `body` as a guest of a host holding `facts` and `current`.
pub fn as_guest<T>(facts: &TribleSet, current: &HashSet<Id>, body: impl FnOnce(&Host) -> T) -> T {
    let store = Store { facts, current };
    let mut result = None;
    let outcome = host(&store).run(|host| {
        result = Some(body(host));
        Ok(String::new())
    });
    assert_eq!(outcome, Outcome::Text(String::new()));
    result.unwrap()
}

/// A dense little graph: few ids, so that loops and shared neighbours happen.
pub fn graph(seed: u64) -> (TribleSet, Vec<Id>, Vec<Id>) {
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
