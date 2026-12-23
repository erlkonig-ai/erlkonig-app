//! Proves `HostFacts::domain_in_range` (`OP_DOMAIN_IN_RANGE = 23`) is a genuine
//! proposing constraint across the host ABI: with 120+ irrelevant entities outside
//! the prefix bounds, the query planner proposes strictly via `OP_DOMAIN_IN_RANGE`
//! (`pattern_propose_calls == 0`) and only matching IDs cross the ABI.

use std::collections::BTreeSet;
use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicUsize, Ordering};

use erlkonig_guest::Host;
use triblespace::core::id::{Id, RawId};
use triblespace::core::inline::encodings::UnknownInline;
use triblespace::core::inline::Encodes;
use triblespace::core::metadata;
use triblespace::macros::{entity, find, id_hex, pattern};
use triblespace::prelude::inlineencodings::GenId;
use triblespace::prelude::{and, ExclusiveId, Inline, TribleSet};

const OP_PATTERN_ESTIMATE: u32 = 1;
const OP_PATTERN_PROPOSE: u32 = 2;
const OP_PATTERN_CONFIRM: u32 = 3;
const OP_PATTERN_SATISFIED: u32 = 16;
const OP_DOMAIN_IN_RANGE: u32 = 23;

const KIND_ITEM: Id = id_hex!("77F0123456789ABCDE0123456789ABCD");

struct CountingHost {
    facts: TribleSet,
    pattern_propose_calls: AtomicUsize,
    domain_range_calls: AtomicUsize,
    domain_range_values: AtomicUsize,
}

unsafe extern "C" fn free_buf(ptr: *mut u8) {
    if ptr.is_null() {
        return;
    }
    let header = ptr.sub(8) as *mut usize;
    let cap = *header;
    drop(Vec::from_raw_parts(ptr.sub(8), cap, cap));
}

fn alloc_out(bytes: &[u8], out_ptr: *mut *mut u8, out_len: *mut usize) -> c_int {
    let total = 8 + bytes.len();
    let mut vec = Vec::with_capacity(total);
    vec.extend_from_slice(&total.to_le_bytes());
    vec.extend_from_slice(bytes);
    let mut boxed = vec.into_boxed_slice();
    let raw = boxed.as_mut_ptr();
    std::mem::forget(boxed);
    unsafe {
        *out_ptr = raw.add(8);
        *out_len = bytes.len();
    }
    0
}

unsafe extern "C" fn dispatch(
    ctx: *mut c_void,
    op: u32,
    req_ptr: *const u8,
    req_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> c_int {
    let host = &*(ctx as *const CountingHost);
    let req = std::slice::from_raw_parts(req_ptr, req_len);
    match op {
        OP_PATTERN_ESTIMATE => {
            // 16-byte role + 1-byte slot + 3*33-byte row.
            let n = host.facts.len() as u64;
            alloc_out(&n.to_le_bytes(), out_ptr, out_len)
        }
        OP_PATTERN_PROPOSE => {
            host.pattern_propose_calls.fetch_add(1, Ordering::SeqCst);
            let slot = req[16];
            let count = u32::from_le_bytes(req[17..21].try_into().unwrap()) as usize;
            let mut resp = Vec::new();
            for _ in 0..count {
                let mut vals: BTreeSet<[u8; 32]> = BTreeSet::new();
                for t in host.facts.iter() {
                    match slot {
                        0 => {
                            vals.insert(GenId::encode(t.e()).raw);
                        }
                        1 => {
                            vals.insert(GenId::encode(t.a()).raw);
                        }
                        _ => {
                            vals.insert(t.v::<UnknownInline>().raw);
                        }
                    }
                }
                resp.extend_from_slice(&(vals.len() as u32).to_le_bytes());
                for v in vals {
                    resp.extend_from_slice(&v);
                }
            }
            alloc_out(&resp, out_ptr, out_len)
        }
        OP_PATTERN_CONFIRM => {
            let count = u32::from_le_bytes(req[17..21].try_into().unwrap()) as usize;
            let mut off = 21;
            let mut resp = Vec::with_capacity(count);
            for _ in 0..count {
                let e = (req[off] != 0).then(|| -> [u8; 32] { req[off + 1..off + 33].try_into().unwrap() });
                let a = (req[off + 33] != 0).then(|| -> [u8; 32] { req[off + 34..off + 66].try_into().unwrap() });
                let v = (req[off + 66] != 0).then(|| -> [u8; 32] { req[off + 67..off + 99].try_into().unwrap() });
                off += 99;
                let matched = host.facts.iter().any(|t| {
                    e.is_none_or(|want| GenId::encode(t.e()).raw == want)
                        && a.is_none_or(|want| GenId::encode(t.a()).raw == want)
                        && v.is_none_or(|want| t.v::<UnknownInline>().raw == want)
                });
                resp.push(u8::from(matched));
            }
            alloc_out(&resp, out_ptr, out_len)
        }
        OP_PATTERN_SATISFIED => {
            let e = (req[16] != 0).then(|| -> [u8; 32] { req[17..49].try_into().unwrap() });
            let a = (req[49] != 0).then(|| -> [u8; 32] { req[50..82].try_into().unwrap() });
            let v = (req[82] != 0).then(|| -> [u8; 32] { req[83..115].try_into().unwrap() });
            let matched = host.facts.iter().any(|t| {
                e.is_none_or(|want| GenId::encode(t.e()).raw == want)
                    && a.is_none_or(|want| GenId::encode(t.a()).raw == want)
                    && v.is_none_or(|want| t.v::<UnknownInline>().raw == want)
            });
            alloc_out(&[u8::from(matched)], out_ptr, out_len)
        }
        OP_DOMAIN_IN_RANGE => {
            host.domain_range_calls.fetch_add(1, Ordering::SeqCst);
            let min: [u8; 32] = req[16..48].try_into().unwrap();
            let max: [u8; 32] = req[48..80].try_into().unwrap();
            let mut vals: BTreeSet<[u8; 32]> = BTreeSet::new();
            if min <= max {
                for t in host.facts.iter() {
                    for raw in [
                        GenId::encode(t.e()).raw,
                        GenId::encode(t.a()).raw,
                        t.v::<UnknownInline>().raw,
                    ] {
                        if raw >= min && raw <= max {
                            vals.insert(raw);
                        }
                    }
                }
            }
            host.domain_range_values.fetch_add(vals.len(), Ordering::SeqCst);
            let mut resp = Vec::with_capacity(4 + vals.len() * 32);
            resp.extend_from_slice(&(vals.len() as u32).to_le_bytes());
            for v in vals {
                resp.extend_from_slice(&v);
            }
            alloc_out(&resp, out_ptr, out_len)
        }
        other => panic!("unexpected op {other}"),
    }
}

fn prefix_bounds(prefix: &str) -> (Inline<GenId>, Inline<GenId>) {
    let pad = |filled: String| -> RawId {
        u128::from_str_radix(&filled, 16)
            .unwrap()
            .to_be_bytes()
    };
    let min = pad(format!("{prefix:0<32}"));
    let max = pad(format!("{prefix:F<32}"));
    (GenId::encode(min), GenId::encode(max))
}

#[test]
fn domain_in_range_proposes_only_bounded_candidates_across_abi() {
    let mut facts = TribleSet::new();
    // Odd-length prefix "A5F" endpoints (lower padded with 0, upper padded with F),
    // plus a third ID matching "A5F" only in V (as metadata::tag value).
    let target_lo = id_hex!("A5F00000000000000000000000000000");
    let target_hi = id_hex!("A5FFFFFFFFFFFFFFFFFFFFFFFFFFFFFF");
    let target_v_only = id_hex!("A5F77777777777777777777777777777");
    let v_holder = id_hex!("66000000000000000000000000000001");
    let target_zero = id_hex!("0000123456789ABCDEF0123456789ABC");
    facts += entity! { ExclusiveId::force_ref(&target_lo) @ metadata::tag: &KIND_ITEM };
    facts += entity! { ExclusiveId::force_ref(&target_hi) @ metadata::tag: &KIND_ITEM };
    facts += entity! { ExclusiveId::force_ref(&v_holder) @ metadata::tag: &target_v_only };
    facts += entity! { ExclusiveId::force_ref(&target_zero) @ metadata::tag: &KIND_ITEM };
    // Seed 120 unrelated IDs outside both prefixes (`55..` range).
    for i in 1u16..=120 {
        let mut raw = [0x55u8; 16];
        raw[14..16].copy_from_slice(&i.to_be_bytes());
        let id = Id::new(raw).unwrap();
        facts += entity! { ExclusiveId::force_ref(&id) @ metadata::tag: &KIND_ITEM };
    }

    let role = id_hex!("11111111111111111111111111111111");
    let state = CountingHost {
        facts,
        pattern_propose_calls: AtomicUsize::new(0),
        domain_range_calls: AtomicUsize::new(0),
        domain_range_values: AtomicUsize::new(0),
    };
    let host = unsafe { Host::new(dispatch, free_buf, (&state as *const CountingHost) as *mut c_void) };
    let hf = host.facts(role);

    // 1. Odd-nibble prefix ("A5F") proposes all 3 domain values (lo, hi, v_only)
    // once without ever calling OP_PATTERN_PROPOSE, and pattern confirms only lo + hi.
    let (min_odd, max_odd) = prefix_bounds("A5F");
    let got_odd: BTreeSet<Id> = find!(
        id: Id,
        and!(
            pattern!(&hf, [{ ?id @ metadata::tag: &KIND_ITEM }]),
            hf.domain_in_range(id, min_odd, max_odd),
        )
    )
    .collect();
    assert_eq!(got_odd, BTreeSet::from([target_lo, target_hi]));
    assert_eq!(
        state.pattern_propose_calls.load(Ordering::SeqCst),
        0,
        "OP_PATTERN_PROPOSE must not fire when domain_in_range proposes"
    );
    assert_eq!(state.domain_range_values.load(Ordering::SeqCst), 3);

    // 2. Zero lower-bound prefix ("0000") finds only `target_zero` with 1 candidate across ABI!
    let (min_zero, max_zero) = prefix_bounds("0000");
    let got_zero: Vec<Id> = find!(
        id: Id,
        and!(
            pattern!(&hf, [{ ?id @ metadata::tag: &KIND_ITEM }]),
            hf.domain_in_range(id, min_zero, max_zero),
        )
    )
    .collect();
    assert_eq!(got_zero, vec![target_zero]);
    assert_eq!(state.pattern_propose_calls.load(Ordering::SeqCst), 0);
    assert_eq!(state.domain_range_values.load(Ordering::SeqCst), 4);

    // 3. Inverted range (min > max) returns empty with 0 proposals.
    let got_empty: Vec<Id> = find!(
        id: Id,
        and!(
            pattern!(&hf, [{ ?id @ metadata::tag: &KIND_ITEM }]),
            hf.domain_in_range(id, max_odd, min_odd),
        )
    )
    .collect();
    assert!(got_empty.is_empty());
    assert_eq!(state.pattern_propose_calls.load(Ordering::SeqCst), 0);
}
