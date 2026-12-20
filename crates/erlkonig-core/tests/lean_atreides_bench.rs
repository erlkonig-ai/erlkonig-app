//! Zero-JSON native Lean 4 Atreides WCOJ engine over batched Rust `FactArchive`
//! and `LwwQuery` leaves (`b246c8b1`, JP `1583563122919084205` /
//! `1583564299006378048`, Astra `f80a4c17` / `4aa8f3eb` / `46f74600` /
//! `1583564637113159765`).
//!
//! Verifies and measures:
//! 1. Zero `Lean.Data.Json` anywhere in `Atreides.lean` or `AtreidesHost.lean`.
//! 2. `"which goals are doing?"` across 500 goals (~1,500 status events +
//!    maintained `LwwQuery`): Rust native `find!` vs Lean 4 Atreides WCOJ
//!    (normal estimates) vs Lean 4 Atreides WCOJ (inverted/adversarial
//!    estimates) — exact set & multiplicity parity + FFI crossings, bytes, and
//!    wall time!
//! 3. Lagging `LwwQuery` visibility parity (Astra `46f74600`).
//! 4. Fact-referenced blob authorization (Astra `4aa8f3eb`: unreferenced
//!    32-byte hashes from another collection are refused).
//! 5. Single-role staged intrinsic Fragment writes + multi-role refusal +
//!    error rollback (Astra `f80a4c17`).

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::time::Instant;

use anyhow::anyhow;
use ed25519_dalek::SigningKey;
use erlkonig_core::faculty_artifact::{
    ACTION_FACULTY_COMPILE, ACTION_FACULTY_LOAD, LeanExportSpec, LoadedLeanFaculty,
};
use erlkonig_core::init;
use erlkonig_core::lean_faculty::{
    LeanBuildSpec, LeanModuleSource, LeanToolchain, build_input_resource, compile_authorized,
};
use erlkonig_core::paths::Layout;
use faculties::goals::{AddOptions, Goals};
use faculties::mcp::Bytes;
use faculties::schemas::compass::{self, DEFAULT_SCOPE_ID as GOALS_SCOPE, board};
use faculties::storage::{
    AcquiringReader, FactArchive, FacultySnapshot, Storage, acquire_facts_read,
    read_fact_collection,
};
use triblespace::core::blob::IntoBlob;
use triblespace::core::capability::{CapabilityProof, capability_action};
use triblespace::core::collection::lww_register::{LwwIndex, LwwQuery, register_coordinates};
use triblespace::core::collection::succinctarchive_union::{raw_to_rank9, simple_to_succinct};
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::metadata;
use triblespace::core::query::{
    Binding, Constraint, ContainsConstraint, ProposalBuffer, Term, TriblePattern, Variable,
};
use triblespace::core::repo::{BlobStoreGet, BlobStorePut, CapabilityProofStore, StorageFlush};
use triblespace::prelude::*;

const ATREIDES_SRC: &str = include_str!("../lean/Atreides.lean");
const ATREIDES_HOST_SRC: &str = include_str!("../lean/AtreidesHost.lean");

const OP_LEAF_PATTERN_ESTIMATE: u32 = 1;
const OP_LEAF_PATTERN_PROPOSE: u32 = 2;
const OP_LEAF_PATTERN_CONFIRM: u32 = 3;
const OP_LEAF_LWW_ESTIMATE: u32 = 4;
const OP_LEAF_LWW_PROPOSE: u32 = 5;
const OP_LEAF_LWW_CONFIRM: u32 = 6;
const OP_GET_BLOB: u32 = 7;
const OP_PUT_BLOB: u32 = 8;
const OP_STAGE_INTRINSIC: u32 = 9;

#[derive(Default, Debug, Clone)]
struct FfiMetrics {
    crossings: usize,
    req_bytes: usize,
    resp_bytes: usize,
    by_op: BTreeMap<u32, usize>,
}

struct FrozenRoleView {
    facts: FactArchive,
    lww_registers: BTreeMap<(Id, Id), LwwQuery>,
    referenced_blobs: BTreeSet<[u8; 32]>,
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<usize, String> {
    let bytes: [u8; 4] = buf
        .get(off..off + 4)
        .ok_or_else(|| format!("truncated u32 at {off}"))?
        .try_into()
        .unwrap();
    Ok(u32::from_le_bytes(bytes) as usize)
}

fn read_id16(buf: &[u8], off: usize) -> Result<Id, String> {
    let bytes: [u8; 16] = buf
        .get(off..off + 16)
        .ok_or_else(|| format!("truncated id16 at {off}"))?
        .try_into()
        .unwrap();
    Id::new(bytes).ok_or_else(|| "zero id16 in host op".to_owned())
}

fn read_opt_val32(buf: &[u8], off: usize) -> Result<Option<[u8; 32]>, String> {
    let flag = *buf
        .get(off)
        .ok_or_else(|| format!("truncated opt flag at {off}"))?;
    let val: [u8; 32] = buf
        .get(off + 1..off + 33)
        .ok_or_else(|| format!("truncated val32 at {off}"))?
        .try_into()
        .unwrap();
    Ok((flag != 0).then_some(val))
}

fn term_for_genid(
    bound: Option<[u8; 32]>,
    var_idx: usize,
) -> Result<Term<inlineencodings::GenId>, String> {
    match bound {
        Some(raw) => Ok(Term::Const(Inline::<inlineencodings::GenId>::new(raw))),
        None => Ok(Term::Var(Variable::<inlineencodings::GenId>::new(var_idx))),
    }
}

fn term_for_r256(bound: Option<[u8; 32]>, var_idx: usize) -> Term<inlineencodings::R256> {
    match bound {
        Some(raw) => Term::Const(Inline::<inlineencodings::R256>::new(raw)),
        None => Term::Var(Variable::<inlineencodings::R256>::new(var_idx)),
    }
}

/// Execute one binary host-op against frozen admitted role views + snapshot +
/// single-role staged Fragment buffer. Zero JSON anywhere.
fn dispatch_host_op<R: BlobStoreGet>(
    op: u32,
    req: &[u8],
    roles: &BTreeMap<Id, FrozenRoleView>,
    allowed_write_roles: &BTreeSet<Id>,
    snapshot: &R,
    staged_write_role: &mut Option<Id>,
    staged_fragment: &mut Fragment,
    metrics: &mut FfiMetrics,
) -> Result<Vec<u8>, String> {
    metrics.crossings += 1;
    metrics.req_bytes += req.len();
    *metrics.by_op.entry(op).or_default() += 1;

    let resp = match op {
        OP_LEAF_PATTERN_ESTIMATE => {
            if req.len() != 16 + 1 + 3 * 33 {
                return Err(format!("bad estimate len {}", req.len()));
            }
            let role = read_id16(req, 0)?;
            let slot = req[16];
            let e_opt = read_opt_val32(req, 17)?;
            let a_opt = read_opt_val32(req, 50)?;
            let v_opt = read_opt_val32(req, 83)?;
            let view = roles
                .get(&role)
                .ok_or_else(|| format!("role {role:x} not admitted"))?;
            let (e_t, a_t, v_t) = match slot {
                0 => (
                    Term::Var(Variable::<inlineencodings::GenId>::new(0)),
                    term_for_genid(a_opt, 1)?,
                    term_for_r256(v_opt, 2),
                ),
                1 => (
                    term_for_genid(e_opt, 1)?,
                    Term::Var(Variable::<inlineencodings::GenId>::new(0)),
                    term_for_r256(v_opt, 2),
                ),
                2 => (
                    term_for_genid(e_opt, 1)?,
                    term_for_genid(a_opt, 2)?,
                    Term::Var(Variable::<inlineencodings::R256>::new(0)),
                ),
                _ => return Err(format!("bad slot {slot}")),
            };
            let c = view.facts.pattern(e_t, a_t, v_t);
            let est = c.estimate(0, &Binding::default()).unwrap_or(0) as u64;
            est.to_le_bytes().to_vec()
        }
        OP_LEAF_PATTERN_PROPOSE => {
            if req.len() < 16 + 1 + 4 {
                return Err("truncated propose".into());
            }
            let role = read_id16(req, 0)?;
            let slot = req[16];
            let k = read_u32_le(req, 17)?;
            let view = roles
                .get(&role)
                .ok_or_else(|| format!("role {role:x} not admitted"))?;
            let mut off = 21;
            let mut out = Vec::new();
            let frontier = triblespace::core::query::Frontier::default();
            for _ in 0..k {
                let e_opt = read_opt_val32(req, off)?;
                let a_opt = read_opt_val32(req, off + 33)?;
                let v_opt = read_opt_val32(req, off + 66)?;
                off += 99;
                let (e_t, a_t, v_t) = match slot {
                    0 => (
                        Term::Var(Variable::<inlineencodings::GenId>::new(0)),
                        term_for_genid(a_opt, 1)?,
                        term_for_r256(v_opt, 2),
                    ),
                    1 => (
                        term_for_genid(e_opt, 1)?,
                        Term::Var(Variable::<inlineencodings::GenId>::new(0)),
                        term_for_r256(v_opt, 2),
                    ),
                    2 => (
                        term_for_genid(e_opt, 1)?,
                        term_for_genid(a_opt, 2)?,
                        Term::Var(Variable::<inlineencodings::R256>::new(0)),
                    ),
                    _ => return Err(format!("bad slot {slot}")),
                };
                let c = view.facts.pattern(e_t, a_t, v_t);
                let mut buf = ProposalBuffer::new();
                c.propose(0, &frontier, &mut buf);
                let vals: Vec<[u8; 32]> = buf.live_values(0).copied().collect();
                out.extend_from_slice(&(vals.len() as u32).to_le_bytes());
                for raw in vals {
                    out.extend_from_slice(&raw);
                }
            }
            out
        }
        OP_LEAF_PATTERN_CONFIRM => {
            if req.len() < 16 + 1 + 4 {
                return Err("truncated confirm".into());
            }
            let role = read_id16(req, 0)?;
            let slot = req[16];
            let n = read_u32_le(req, 17)?;
            let view = roles
                .get(&role)
                .ok_or_else(|| format!("role {role:x} not admitted"))?;
            let mut off = 21;
            let mut out = Vec::with_capacity(n);
            let frontier = triblespace::core::query::Frontier::default();
            for _ in 0..n {
                let e_opt = read_opt_val32(req, off)?;
                let a_opt = read_opt_val32(req, off + 33)?;
                let v_opt = read_opt_val32(req, off + 66)?;
                off += 99;
                let (cand, e_t, a_t, v_t) = match slot {
                    0 => (
                        e_opt.ok_or("confirm slot 0 unbound")?,
                        Term::Var(Variable::<inlineencodings::GenId>::new(0)),
                        term_for_genid(a_opt, 1)?,
                        term_for_r256(v_opt, 2),
                    ),
                    1 => (
                        a_opt.ok_or("confirm slot 1 unbound")?,
                        term_for_genid(e_opt, 1)?,
                        Term::Var(Variable::<inlineencodings::GenId>::new(0)),
                        term_for_r256(v_opt, 2),
                    ),
                    2 => (
                        v_opt.ok_or("confirm slot 2 unbound")?,
                        term_for_genid(e_opt, 1)?,
                        term_for_genid(a_opt, 2)?,
                        Term::Var(Variable::<inlineencodings::R256>::new(0)),
                    ),
                    _ => return Err(format!("bad slot {slot}")),
                };
                let c = view.facts.pattern(e_t, a_t, v_t);
                let mut buf = ProposalBuffer::new();
                buf.open(0);
                buf.push(cand);
                {
                    let mut cands = buf.region(0);
                    c.confirm(0, &frontier, &mut cands);
                }
                out.push(if buf.count_live(0) > 0 { 1 } else { 0 });
            }
            out
        }
        OP_LEAF_LWW_ESTIMATE => {
            if req.len() != 48 {
                return Err("bad lww estimate len".into());
            }
            let role = read_id16(req, 0)?;
            let id_attr = read_id16(req, 16)?;
            let ord_attr = read_id16(req, 32)?;
            let view = roles
                .get(&role)
                .ok_or_else(|| format!("role {role:x} not admitted"))?;
            let lww = view
                .lww_registers
                .get(&(id_attr, ord_attr))
                .ok_or_else(|| {
                    format!("no LWW register ({id_attr:x}, {ord_attr:x}) on {role:x}")
                })?;
            let c = lww.has(Variable::<inlineencodings::GenId>::new(0));
            let est = c.estimate(0, &Binding::default()).unwrap_or(0) as u64;
            est.to_le_bytes().to_vec()
        }
        OP_LEAF_LWW_PROPOSE => {
            if req.len() != 48 {
                return Err("bad lww propose len".into());
            }
            let role = read_id16(req, 0)?;
            let id_attr = read_id16(req, 16)?;
            let ord_attr = read_id16(req, 32)?;
            let view = roles
                .get(&role)
                .ok_or_else(|| format!("role {role:x} not admitted"))?;
            let lww = view
                .lww_registers
                .get(&(id_attr, ord_attr))
                .ok_or_else(|| {
                    format!("no LWW register ({id_attr:x}, {ord_attr:x}) on {role:x}")
                })?;
            let c = lww.has(Variable::<inlineencodings::GenId>::new(0));
            let mut buf = ProposalBuffer::new();
            c.propose(0, &triblespace::core::query::Frontier::default(), &mut buf);
            let vals: Vec<[u8; 32]> = buf.live_values(0).copied().collect();
            let mut out = Vec::with_capacity(4 + vals.len() * 32);
            out.extend_from_slice(&(vals.len() as u32).to_le_bytes());
            for raw in vals {
                out.extend_from_slice(&raw);
            }
            out
        }
        OP_LEAF_LWW_CONFIRM => {
            if req.len() < 52 {
                return Err("truncated lww confirm".into());
            }
            let role = read_id16(req, 0)?;
            let id_attr = read_id16(req, 16)?;
            let ord_attr = read_id16(req, 32)?;
            let n = read_u32_le(req, 48)?;
            if req.len() != 52 + n * 32 {
                return Err("bad lww confirm len".into());
            }
            let view = roles
                .get(&role)
                .ok_or_else(|| format!("role {role:x} not admitted"))?;
            let lww = view
                .lww_registers
                .get(&(id_attr, ord_attr))
                .ok_or_else(|| {
                    format!("no LWW register ({id_attr:x}, {ord_attr:x}) on {role:x}")
                })?;
            let c = lww.has(Variable::<inlineencodings::GenId>::new(0));
            let mut buf = ProposalBuffer::new();
            buf.open(0);
            for i in 0..n {
                let raw: [u8; 32] = req[52 + i * 32..52 + (i + 1) * 32].try_into().unwrap();
                buf.push(raw);
            }
            {
                let mut cands = buf.region(0);
                c.confirm(
                    0,
                    &triblespace::core::query::Frontier::default(),
                    &mut cands,
                );
            }
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                out.push(if buf.is_live(i) { 1 } else { 0 });
            }
            out
        }
        OP_GET_BLOB => {
            if req.len() != 32 {
                return Err("OP_GET_BLOB requires 32-byte handle".into());
            }
            let raw: [u8; 32] = req.try_into().unwrap();
            // Astra 4aa8f3eb: authorize ONLY handles actually present in an
            // admitted role's frozen fact view (never arbitrary caller constants!).
            let authorized = roles.values().any(|v| v.referenced_blobs.contains(&raw));
            if !authorized {
                return Err(format!(
                    "blob {} is not referenced by any admitted role view",
                    hex::encode(raw)
                ));
            }
            let handle = Inline::<inlineencodings::Handle<blobencodings::RawBytes>>::new(raw);
            let bytes: Bytes = snapshot
                .get(handle)
                .map_err(|e| format!("read blob {}: {e:?}", hex::encode(raw)))?;
            bytes.to_vec()
        }
        OP_PUT_BLOB => {
            let handle = staged_fragment.put::<blobencodings::RawBytes, _>(req.to_vec());
            handle.raw.to_vec()
        }
        OP_STAGE_INTRINSIC => {
            if req.len() < 20 {
                return Err("truncated stage_intrinsic".into());
            }
            let role = read_id16(req, 0)?;
            if !allowed_write_roles.contains(&role) {
                return Err(format!("write role {role:x} not authorized"));
            }
            // Astra f80a4c17: reject >1 distinct destination role until true
            // multi-collection atomic publication exists!
            if let Some(prev) = *staged_write_role
                && prev != role
            {
                return Err(format!(
                    "cannot commit to multiple destination roles ({prev:x} and {role:x}) in one invocation"
                ));
            }
            *staged_write_role = Some(role);
            let nrows = read_u32_le(req, 16)?;
            if req.len() != 20 + nrows * 48 {
                return Err("bad stage_intrinsic rows len".into());
            }
            let mut rows = Vec::with_capacity(nrows);
            for i in 0..nrows {
                let base = 20 + i * 48;
                let attr = read_id16(req, base)?;
                let val: [u8; 32] = req[base + 16..base + 48].try_into().unwrap();
                rows.push(triblespace::core::trible::IntrinsicEntityRow::new(
                    attr, val,
                ));
            }
            let (derived_id, facts) = triblespace::core::trible::build_intrinsic_entity(rows);
            *staged_fragment += Fragment::rooted(derived_id, facts);
            let bytes: &[u8] = derived_id.as_ref();
            bytes.to_vec()
        }
        other => return Err(format!("unknown host op {other}")),
    };

    metrics.resp_bytes += resp.len();
    Ok(resp)
}

fn compile_and_load_atreides(
    storage: &Storage,
    signer: &SigningKey,
    dir: &std::path::Path,
) -> std::sync::Arc<LoadedLeanFaculty> {
    assert!(
        !ATREIDES_SRC
            .lines()
            .chain(ATREIDES_HOST_SRC.lines())
            .any(|l| l.trim_start().starts_with("import ") && l.contains("Json")),
        "zero-JSON invariant: Atreides modules must never import Lean.Data.Json"
    );
    let tc = LeanToolchain::discover().expect("Lean 4 toolchain required");
    let trust = vec![signer.verifying_key()];
    let one = NonZeroUsize::new(1).unwrap();
    let pub_key = signer.verifying_key();

    let (h_at, h_host) = storage
        .with_store(|store, _, _| {
            let ha: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
                store.put(ATREIDES_SRC.to_owned()).unwrap();
            let hh: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
                store.put(ATREIDES_HOST_SRC.to_owned()).unwrap();
            store.flush().unwrap();
            Ok((ha, hh))
        })
        .unwrap();

    let spec = LeanBuildSpec {
        entry_module: "AtreidesHost",
        modules: vec![
            LeanModuleSource {
                module_name: "Atreides",
                blob_handle: h_at,
            },
            LeanModuleSource {
                module_name: "AtreidesHost",
                blob_handle: h_host,
            },
        ],
        exports: vec![
            LeanExportSpec::host_bytes("erlkonig_atreides_doing_goals"),
            LeanExportSpec::host_bytes("erlkonig_atreides_blob_probe"),
            LeanExportSpec::host_bytes("erlkonig_atreides_write_probe"),
        ],
    };
    let build_inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();
    storage
        .with_store(|store, _, _| {
            let cap_c = IntoBlob::<blobencodings::SimpleArchive>::to_blob(
                entity! { capability_action: ACTION_FACULTY_COMPILE }
                    .facts()
                    .clone(),
            );
            let cap_c_h = store.put(cap_c).unwrap();
            store
                .insert_proof(CapabilityProof::new(build_inputs, signer, cap_c_h, pub_key))
                .unwrap();
            store.flush().unwrap();
            Ok(())
        })
        .unwrap();

    let build_dir = dir.join("lean-build-atreides");
    let compiled = storage
        .with_store(|store, _, _| {
            let snap = store.snapshot()?;
            compile_authorized(&snap, &tc, &trust, pub_key, one, &spec, &build_dir)
                .map_err(|e| anyhow!("compile Atreides: {e}"))
        })
        .unwrap();
    std::fs::remove_dir_all(&build_dir).unwrap();

    let loaded = storage
        .with_store(|store, _, _| {
            let cap_l = IntoBlob::<blobencodings::SimpleArchive>::to_blob(
                entity! { capability_action: ACTION_FACULTY_LOAD }
                    .facts()
                    .clone(),
            );
            let cap_l_h = store.put(cap_l).unwrap();
            store
                .insert_proof(CapabilityProof::new(
                    compiled.artifact_resource,
                    signer,
                    cap_l_h,
                    pub_key,
                ))
                .unwrap();
            store.flush().unwrap();
            let snap = store.snapshot()?;
            LoadedLeanFaculty::load_authorized(
                &snap,
                &trust,
                pub_key,
                one,
                compiled.build_inputs,
                &compiled.bytes,
            )
            .map_err(|e| anyhow!("load Atreides: {e}"))
        })
        .unwrap();
    loaded
}

fn freeze_goals_view(
    store: &mut faculties::storage::FacultyStore,
    signer: &SigningKey,
    runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    goals_col: Collection<blobencodings::SimpleArchive>,
    maintain_lww: bool,
) -> (FacultySnapshot, FrozenRoleView) {
    let lww_idx = store
        .attach(
            goals_col,
            register_coordinates(board::status_of.id(), metadata::created_at.id()),
        )
        .unwrap();
    let succ = store.attach(goals_col, simple_to_succinct()).unwrap();
    let rank9 = store.attach(goals_col, raw_to_rank9(succ)).unwrap();
    runtime.block_on(async {
        store.maintain_attached(succ, signer).await.unwrap();
        store.maintain_attached(rank9, signer).await.unwrap();
        if maintain_lww {
            store.maintain_attached(lww_idx, signer).await.unwrap();
        }
    });
    store.flush().unwrap();
    let snap = store.snapshot().unwrap();
    let (facts_set, _) = read_fact_collection(goals_col, &snap).unwrap();
    let referenced_blobs: BTreeSet<[u8; 32]> = facts_set
        .iter()
        .map(|t| t.v::<inlineencodings::R256>().raw)
        .collect();
    let reader = AcquiringReader::new(store.snapshot().unwrap(), runtime.clone());
    let (facts, _) = acquire_facts_read(&reader, rank9).unwrap().into_parts();
    let lww_query = reader
        .attached_acquiring(lww_idx)
        .unwrap()
        .view::<LwwIndex>()
        .unwrap()
        .query()
        .unwrap();
    let mut lww_registers = BTreeMap::new();
    lww_registers.insert(
        (board::status_of.id(), metadata::created_at.id()),
        lww_query,
    );
    (
        snap,
        FrozenRoleView {
            facts,
            lww_registers,
            referenced_blobs,
        },
    )
}

fn parse_doing_pairs(bytes: &[u8]) -> Vec<(Id, Id)> {
    assert_eq!(bytes.len() % 32, 0);
    let mut pairs = Vec::with_capacity(bytes.len() / 32);
    for chunk in bytes.chunks_exact(32) {
        let g = Id::new(chunk[0..16].try_into().unwrap()).unwrap();
        let ev = Id::new(chunk[16..32].try_into().unwrap()).unwrap();
        pairs.push((g, ev));
    }
    pairs
}

#[test]
fn native_lean_atreides_wcoj_matches_rust_and_measures_crossings() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().join("data"));
    std::fs::create_dir_all(&layout.dir).unwrap();
    let signer = init::prepare(&layout.bootstrap()).unwrap();
    let storage = Storage::shared_with_daemon(
        layout.default_pile(),
        Some(layout.default_key()),
        Some(signer.verifying_key()),
    );

    let loaded = compile_and_load_atreides(&storage, &signer, dir.path());

    // Create Goals collection + one unrelated secret collection (for blob-probe test)
    let (goals_col, secret_col, secret_blob_handle) = storage
        .with_store(|store, signer, _| {
            let g = store
                .collection(
                    "goals-atreides-bench",
                    private_policy(signer.verifying_key()),
                )
                .unwrap();
            let s = store
                .collection(
                    "unrelated-secret-col",
                    private_policy(signer.verifying_key()),
                )
                .unwrap();
            let mut frag = Fragment::empty();
            let sh = frag.put::<blobencodings::UTF8String, _>("TOP-SECRET-UNADMITTED".to_owned());
            store.commit(s, signer, frag).unwrap();
            store.flush().unwrap();
            Ok((g, s, sh))
        })
        .unwrap();

    // Seed 500 goals with 1..4 status transitions each (~950 status events) in ONE
    // fast batch Fragment commit so seeding takes milliseconds instead of 950 fsyncs.
    let mut routes = BTreeMap::new();
    routes.insert(GOALS_SCOPE, goals_col.handle());
    let goals_storage = storage.clone().with_collections(routes);
    let goals_ops = Goals::with_storage(goals_storage.clone());

    let mut all_goal_ids = Vec::with_capacity(500);
    storage
        .with_store(|store, signer, _| {
            let base_ns: i128 = faculties::clock::tai_nanoseconds_now().unwrap();
            let mut frag = Fragment::empty();
            let mut tick: i128 = 0;
            let mut next_ts = || {
                tick += 1_000_000;
                let t = base_ns + tick;
                let v: Inline<inlineencodings::NsTAIInterval> = (t, t).try_to_inline().unwrap();
                v
            };
            for i in 0..500usize {
                let status = match i % 5 {
                    0 => "doing",
                    1 => "blocked",
                    2 => "done",
                    _ => "todo",
                };
                let t0 = next_ts();
                let g_frag = entity! { _ @
                    metadata::tag: &compass::KIND_GOAL_ID,
                    board::title: format!("Goal #{i:03}"),
                    metadata::created_at: t0,
                };
                let gid = g_frag.root().unwrap();
                all_goal_ids.push(gid);
                frag += g_frag;
                frag += entity! { _ @
                    metadata::tag: &compass::KIND_STATUS_ID,
                    board::status_of: &gid,
                    board::status: "todo",
                    metadata::created_at: t0,
                };
                if status != "todo" {
                    let t1 = next_ts();
                    frag += entity! { _ @
                        metadata::tag: &compass::KIND_STATUS_ID,
                        board::status_of: &gid,
                        board::status: status,
                        metadata::created_at: t1,
                    };
                }
                if i % 4 == 0 && status == "doing" {
                    // Add extra transitions doing -> blocked -> doing so LWW must filter superseded events
                    let t2 = next_ts();
                    frag += entity! { _ @
                        metadata::tag: &compass::KIND_STATUS_ID,
                        board::status_of: &gid,
                        board::status: "blocked",
                        metadata::created_at: t2,
                    };
                    let t3 = next_ts();
                    frag += entity! { _ @
                        metadata::tag: &compass::KIND_STATUS_ID,
                        board::status_of: &gid,
                        board::status: "doing",
                        metadata::created_at: t3,
                    };
                }
            }
            store.commit(goals_col, signer, frag).unwrap();
            store.flush().unwrap();
            Ok(())
        })
        .unwrap();

    let doing_handle: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        "doing".to_owned().to_blob().get_handle();

    // =========================================================================
    // Test 1: "which goals are doing?" — Rust vs Lean (normal) vs Lean (inverted)
    // =========================================================================
    storage
        .with_store(|store, signer, runtime| {
            let (snap, view) = freeze_goals_view(store, signer, runtime, goals_col, true);
            let lww = view
                .lww_registers
                .get(&(board::status_of.id(), metadata::created_at.id()))
                .unwrap();

            // Arm 1: Native Rust `find!` + `lww.has(ev)`
            let t0 = Instant::now();
            let mut rust_pairs: Vec<(Id, Id)> = find!(
                (g: Id, ev: Id),
                and!(
                    lww.has(ev),
                    pattern!(&view.facts, [{ ?ev @
                        board::status_of: ?g,
                        board::status: doing_handle,
                    }])
                )
            )
            .collect();
            let rust_elapsed = t0.elapsed();
            rust_pairs.sort();
            assert_eq!(rust_pairs.len(), 100, "expected 100 doing goals out of 500");

            let mut roles = BTreeMap::new();
            roles.insert(GOALS_SCOPE, view);
            let no_writes = BTreeSet::new();

            // Arm 2: Native Lean 4 Atreides WCOJ + batched Rust leaves (normal estimates)
            let mut input_normal = Vec::with_capacity(49);
            input_normal.push(0u8);
            input_normal.extend_from_slice(GOALS_SCOPE.as_ref());
            input_normal.extend_from_slice(&doing_handle.raw);

            let mut metrics_normal = FfiMetrics::default();
            let mut staged_role = None;
            let mut staged_frag = Fragment::empty();
            let t1 = Instant::now();
            let raw_normal = loaded
                .call_host("erlkonig_atreides_doing_goals", &input_normal, |op, req| {
                    dispatch_host_op(
                        op,
                        req,
                        &roles,
                        &no_writes,
                        &snap,
                        &mut staged_role,
                        &mut staged_frag,
                        &mut metrics_normal,
                    )
                })
                .unwrap();
            let lean_normal_elapsed = t1.elapsed();
            let mut lean_normal_pairs = parse_doing_pairs(&raw_normal);
            lean_normal_pairs.sort();
            assert_eq!(
                lean_normal_pairs, rust_pairs,
                "Lean Atreides WCOJ (normal) must match Rust find! exact set + multiplicity"
            );

            // Arm 3: Native Lean 4 Atreides WCOJ with INVERTED estimates (adversarial plan!)
            let mut input_inv = input_normal.clone();
            input_inv[0] = 1u8;
            let mut metrics_inv = FfiMetrics::default();
            let mut staged_role2 = None;
            let mut staged_frag2 = Fragment::empty();
            let t2 = Instant::now();
            let raw_inv = loaded
                .call_host("erlkonig_atreides_doing_goals", &input_inv, |op, req| {
                    dispatch_host_op(
                        op,
                        req,
                        &roles,
                        &no_writes,
                        &snap,
                        &mut staged_role2,
                        &mut staged_frag2,
                        &mut metrics_inv,
                    )
                })
                .unwrap();
            let lean_inv_elapsed = t2.elapsed();
            let mut lean_inv_pairs = parse_doing_pairs(&raw_inv);
            lean_inv_pairs.sort();
            assert_eq!(
                lean_inv_pairs, rust_pairs,
                "Lean Atreides WCOJ (INVERTED estimates) must produce exact same set + multiplicity!"
            );

            println!(
                "=== ATREIDES BENCHMARK: 'which goals are doing?' (500 goals, 100 doing) ===\n\
                 Arm 1 (Rust find! + LwwQuery):          {:>8.3} ms | results={}\n\
                 Arm 2 (Lean Atreides, normal est):      {:>8.3} ms | results={} | crossings={} | req={}B | resp={}B | ops={:?}\n\
                 Arm 3 (Lean Atreides, INVERTED est):    {:>8.3} ms | results={} | crossings={} | req={}B | resp={}B | ops={:?}",
                rust_elapsed.as_secs_f64() * 1000.0,
                rust_pairs.len(),
                lean_normal_elapsed.as_secs_f64() * 1000.0,
                lean_normal_pairs.len(),
                metrics_normal.crossings,
                metrics_normal.req_bytes,
                metrics_normal.resp_bytes,
                metrics_normal.by_op,
                lean_inv_elapsed.as_secs_f64() * 1000.0,
                lean_inv_pairs.len(),
                metrics_inv.crossings,
                metrics_inv.req_bytes,
                metrics_inv.resp_bytes,
                metrics_inv.by_op,
            );

            // =================================================================
            // Test 3 (Astra 4aa8f3eb): Unreferenced blob hash refused, referenced blob succeeds!
            // =================================================================
            let mut m_probe = FfiMetrics::default();
            let err = loaded
                .call_host(
                    "erlkonig_atreides_blob_probe",
                    &secret_blob_handle.raw,
                    |op, req| {
                        dispatch_host_op(
                            op,
                            req,
                            &roles,
                            &no_writes,
                            &snap,
                            &mut staged_role,
                            &mut staged_frag,
                            &mut m_probe,
                        )
                    },
                )
                .expect_err("unreferenced secret blob hash from another collection must be refused");
            assert!(
                err.to_string().contains("not referenced by any admitted role view"),
                "unexpected blob refusal error: {err}"
            );

            // Reading a blob actually referenced in `goals_col` (`"doing"`) SUCCEEDS!
            let doing_bytes = loaded
                .call_host(
                    "erlkonig_atreides_blob_probe",
                    &doing_handle.raw,
                    |op, req| {
                        dispatch_host_op(
                            op,
                            req,
                            &roles,
                            &no_writes,
                            &snap,
                            &mut staged_role,
                            &mut staged_frag,
                            &mut m_probe,
                        )
                    },
                )
                .unwrap();
            assert_eq!(doing_bytes, b"doing");

            // =================================================================
            // Test 4 (Astra f80a4c17): Single-role staged intrinsic write + multi-role refusal + rollback!
            // =================================================================
            let other_role = Id::from_hex("11111111111111111111111111111111").unwrap();
            let both_writes = BTreeSet::from([GOALS_SCOPE, other_role]);

            // Mode 1: attempting to stage writes to TWO distinct roles fails cleanly!
            let mut w_in_multi = Vec::new();
            w_in_multi.push(1u8);
            w_in_multi.extend_from_slice(GOALS_SCOPE.as_ref());
            w_in_multi.extend_from_slice(other_role.as_ref());
            w_in_multi.extend_from_slice(board::title.id().as_ref());
            w_in_multi.extend_from_slice(b"multi-role-attempt");
            let mut sr = None;
            let mut sf = Fragment::empty();
            let multi_err = loaded
                .call_host("erlkonig_atreides_write_probe", &w_in_multi, |op, req| {
                    dispatch_host_op(
                        op,
                        req,
                        &roles,
                        &both_writes,
                        &snap,
                        &mut sr,
                        &mut sf,
                        &mut m_probe,
                    )
                })
                .expect_err("staging writes to two distinct roles must be refused");
            assert!(
                multi_err
                    .to_string()
                    .contains("cannot commit to multiple destination roles"),
                "unexpected multi-role err: {multi_err}"
            );

            // Mode 2: staging then throwing error drops fragment (zero bytes committed)
            let mut w_in_abort = w_in_multi.clone();
            w_in_abort[0] = 2u8;
            let mut sr_abort = None;
            let mut sf_abort = Fragment::empty();
            let abort_err = loaded
                .call_host("erlkonig_atreides_write_probe", &w_in_abort, |op, req| {
                    dispatch_host_op(
                        op,
                        req,
                        &roles,
                        &both_writes,
                        &snap,
                        &mut sr_abort,
                        &mut sf_abort,
                        &mut m_probe,
                    )
                })
                .expect_err("mode 2 must return error");
            assert!(abort_err.to_string().contains("intentional rollback"));

            // Mode 0: single-role staged intrinsic write returns exact derived 16-byte Id!
            let mut w_in_ok = w_in_multi.clone();
            w_in_ok[0] = 0u8;
            let mut sr_ok = None;
            let mut sf_ok = Fragment::empty();
            let id_bytes = loaded
                .call_host("erlkonig_atreides_write_probe", &w_in_ok, |op, req| {
                    dispatch_host_op(
                        op,
                        req,
                        &roles,
                        &both_writes,
                        &snap,
                        &mut sr_ok,
                        &mut sf_ok,
                        &mut m_probe,
                    )
                })
                .unwrap();
            assert_eq!(id_bytes.len(), 16);
            assert_eq!(sr_ok, Some(GOALS_SCOPE));
            let derived = Id::new(id_bytes.try_into().unwrap()).unwrap();
            let expected_frag = entity! { _ @ board::title: "multi-role-attempt" };
            assert_eq!(
                derived,
                expected_frag.root().unwrap(),
                "staged intrinsic entity must return exact derived 16-byte Id immediately"
            );

            let _ = (secret_col, all_goal_ids);
            Ok(())
        })
        .unwrap();

    // =========================================================================
    // Test 2 (Astra 46f74600): Lagging LwwQuery visibility matches Rust EXACTLY!
    // =========================================================================
    let g_lag = goals_ops
        .add("Lag visibility goal", AddOptions::default())
        .unwrap();
    // Move goal to `doing` directly via raw commit WITHOUT maintaining LwwIndex!
    storage
        .with_store(|store, signer, runtime| {
            let now = faculties::clock::point_now().unwrap();
            let frag = entity! { _ @
                metadata::tag: &compass::KIND_STATUS_ID,
                board::status_of: &g_lag.goal,
                board::status: "doing",
                metadata::created_at: now,
            };
            store.commit(goals_col, signer, frag).unwrap();
            store.flush().unwrap();

            // Freeze WITHOUT maintaining LwwIndex -> LWW lags behind raw facts!
            let (snap_lag, view_lag) = freeze_goals_view(store, signer, runtime, goals_col, false);
            let lww_lag = view_lag
                .lww_registers
                .get(&(board::status_of.id(), metadata::created_at.id()))
                .unwrap();
            let rust_lag: BTreeSet<Id> = find!(
                (g: Id, ev: Id),
                and!(
                    lww_lag.has(ev),
                    pattern!(&view_lag.facts, [{ ?ev @
                        board::status_of: ?g,
                        board::status: doing_handle,
                    }])
                )
            )
            .map(|(g, _)| g)
            .collect();
            assert!(
                !rust_lag.contains(&g_lag.goal),
                "lagging Rust LwwQuery must NOT see unmaintained doing event yet"
            );

            let mut roles_lag = BTreeMap::new();
            roles_lag.insert(GOALS_SCOPE, view_lag);
            let mut input = Vec::with_capacity(49);
            input.push(0u8);
            input.extend_from_slice(GOALS_SCOPE.as_ref());
            input.extend_from_slice(&doing_handle.raw);
            let mut m = FfiMetrics::default();
            let mut sr = None;
            let mut sf = Fragment::empty();
            let lean_lag_raw = loaded
                .call_host("erlkonig_atreides_doing_goals", &input, |op, req| {
                    dispatch_host_op(
                        op,
                        req,
                        &roles_lag,
                        &BTreeSet::new(),
                        &snap_lag,
                        &mut sr,
                        &mut sf,
                        &mut m,
                    )
                })
                .unwrap();
            let lean_lag: BTreeSet<Id> = parse_doing_pairs(&lean_lag_raw)
                .into_iter()
                .map(|(g, _)| g)
                .collect();
            assert_eq!(
                lean_lag, rust_lag,
                "BEFORE upkeep: Lean Atreides must match lagging Rust LwwQuery visibility exactly!"
            );

            // Now maintain LwwIndex -> BOTH Rust and Lean immediately see `g_lag`!
            let (snap_fresh, view_fresh) =
                freeze_goals_view(store, signer, runtime, goals_col, true);
            let mut roles_fresh = BTreeMap::new();
            roles_fresh.insert(GOALS_SCOPE, view_fresh);
            let lean_fresh_raw = loaded
                .call_host("erlkonig_atreides_doing_goals", &input, |op, req| {
                    dispatch_host_op(
                        op,
                        req,
                        &roles_fresh,
                        &BTreeSet::new(),
                        &snap_fresh,
                        &mut sr,
                        &mut sf,
                        &mut m,
                    )
                })
                .unwrap();
            let lean_fresh: BTreeSet<Id> = parse_doing_pairs(&lean_fresh_raw)
                .into_iter()
                .map(|(g, _)| g)
                .collect();
            assert!(
                lean_fresh.contains(&g_lag.goal),
                "AFTER upkeep: Lean Atreides must see g_lag as doing!"
            );
            assert_eq!(lean_fresh.len(), 101);
            Ok(())
        })
        .unwrap();
}
