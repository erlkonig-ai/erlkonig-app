//! Zero-JSON ABI v2 host-callback dispatcher (`HostBytes`) for
//! [`super::LeanToolHandler`] (`b246c8b1`).
//!
//! Lifecycle per invocation:
//! 1. Acquire `Storage::with_store` ONCE before entering Lean to freeze one
//!    consistent `StoreSnapshot`, per-admitted-role `FactArchive`, and any
//!    resident attached `LwwQuery` registers (discovered domain-agnostically
//!    via `derived::attached_to` + `LwwRegisterBlob::bind`). Release the store
//!    lock BEFORE invoking Lean.
//! 2. Invoke `LoadedLeanFaculty::call_host` with opcodes `1..=16`:
//!    - `1..=6`, `16`: batched `FactArchive` + `LwwQuery` leaf operations
//!    - `7`: fact-projected `OP_GET_BLOB` (only handles returned by admitted
//!      pattern queries or staged via `OP_PUT_BLOB` are authorized)
//!    - `8..=10`: single-role staged `Fragment` writes (`OP_PUT_BLOB`,
//!      `OP_STAGE_INTRINSIC`, `OP_STAGE_ROOTED`) with `allowed_write_roles`
//!      enforcement and immediate 16-byte intrinsic ID return (zero `$alias`)
//!    - `11..=15`: typed host inputs (`OP_NOW_TAI`, `OP_FRESH_ID`,
//!      `OP_ROLE_PRESENT`, `OP_ARG_GET`, `OP_EMIT_NOTE`) decoded once at the
//!      outer MCP wire edge (zero `Lean.Data.Json` inside Lean).
//! 3. Only if Lean returns `Ok(utf8_bytes)`, publish the staged single-role
//!    `Fragment` atomically via `ScopedWorkspaceHost::commit_role_fragment`
//!    (which also runs `ensure_downstream` + `flush`). A Lean error drops
//!    staging. Upkeep and output can still fail after the commit.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, anyhow};
use faculties::mcp::Bytes;
use faculties::out::Out;
use faculties::storage::{FactArchive, FacultyStore, read_fact_collection};
use triblespace::core::collection::derived::attached_to;
use triblespace::core::collection::lww_register::{
    LwwIndex, LwwQuery, LwwRegisterBlob, register_coordinates,
};
use triblespace::core::collection::succinctarchive_union::{raw_to_rank9, simple_to_succinct};
use triblespace::core::collection::{
    Collection, CollectionAttachment, CollectionSnapshotExt, CollectionStoreExt,
};
use triblespace::core::query::{
    Binding, Constraint, ContainsConstraint, Frontier, ProposalBuffer, Term, TriblePattern,
    Variable,
};
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::core::trible::{IntrinsicEntityRow, build_intrinsic_entity};
use triblespace::prelude::*;

use super::ScopedWorkspaceHost;
use crate::lean_faculty::LoadedLeanFaculty;

pub const OP_LEAF_PATTERN_ESTIMATE: u32 = 1;
pub const OP_LEAF_PATTERN_PROPOSE: u32 = 2;
pub const OP_LEAF_PATTERN_CONFIRM: u32 = 3;
pub const OP_LEAF_LWW_ESTIMATE: u32 = 4;
pub const OP_LEAF_LWW_PROPOSE: u32 = 5;
pub const OP_LEAF_LWW_CONFIRM: u32 = 6;
pub const OP_GET_BLOB: u32 = 7;
pub const OP_PUT_BLOB: u32 = 8;
pub const OP_STAGE_INTRINSIC: u32 = 9;
pub const OP_STAGE_ROOTED: u32 = 10;
pub const OP_NOW_TAI: u32 = 11;
pub const OP_FRESH_ID: u32 = 12;
pub const OP_ROLE_PRESENT: u32 = 13;
pub const OP_ARG_GET: u32 = 14;
pub const OP_EMIT_NOTE: u32 = 15;
pub const OP_LEAF_PATTERN_SATISFIED: u32 = 16;
pub const OP_ARG_KEYS: u32 = 17;
pub const OP_ROLE_COLLECTION: u32 = 18;

type StoreSnap = <FacultyStore as SnapshotSource>::Snapshot;

enum RoleFacts {
    Indexed(FactArchive),
    Raw(TribleSet),
}

impl RoleFacts {
    fn estimate(
        &self,
        e: Term<inlineencodings::GenId>,
        a: Term<inlineencodings::GenId>,
        v: Term<inlineencodings::R256>,
    ) -> u64 {
        match self {
            Self::Indexed(f) => f
                .pattern(e, a, v)
                .estimate(0, &Binding::default())
                .unwrap_or(0) as u64,
            Self::Raw(f) => f
                .pattern(e, a, v)
                .estimate(0, &Binding::default())
                .unwrap_or(0) as u64,
        }
    }

    fn propose(
        &self,
        e: Term<inlineencodings::GenId>,
        a: Term<inlineencodings::GenId>,
        v: Term<inlineencodings::R256>,
        frontier: &Frontier<'_>,
        buf: &mut ProposalBuffer,
    ) {
        match self {
            Self::Indexed(f) => f.pattern(e, a, v).propose(0, frontier, buf),
            Self::Raw(f) => f.pattern(e, a, v).propose(0, frontier, buf),
        }
    }

    fn confirm(
        &self,
        e: Term<inlineencodings::GenId>,
        a: Term<inlineencodings::GenId>,
        v: Term<inlineencodings::R256>,
        frontier: &Frontier<'_>,
        buf: &mut ProposalBuffer,
    ) {
        let mut cands = buf.region(0);
        match self {
            Self::Indexed(f) => f.pattern(e, a, v).confirm(0, frontier, &mut cands),
            Self::Raw(f) => f.pattern(e, a, v).confirm(0, frontier, &mut cands),
        }
    }

    fn satisfied(
        &self,
        e: Term<inlineencodings::GenId>,
        a: Term<inlineencodings::GenId>,
        v: Term<inlineencodings::R256>,
    ) -> bool {
        match self {
            Self::Indexed(f) => f.pattern(e, a, v).satisfied(&Binding::default()),
            Self::Raw(f) => f.pattern(e, a, v).satisfied(&Binding::default()),
        }
    }
}

struct FrozenRoleView {
    collection_handle: [u8; 32],
    facts: RoleFacts,
    lww_registers: BTreeMap<(Id, Id), LwwQuery>,
}

struct FrozenHostInvocation {
    snapshot: StoreSnap,
    roles: BTreeMap<Id, FrozenRoleView>,
}

fn freeze_invocation(host: &ScopedWorkspaceHost) -> Result<FrozenHostInvocation> {
    host.scoped_storage.with_store(|store, signer, runtime| {
        let mut opened: Vec<(Id, Collection<blobencodings::SimpleArchive>)> = Vec::new();
        for &role in host.allowed_roles() {
            let collection = host.scoped_storage.open_collection_read(
                store,
                role,
                signer.verifying_key(),
                runtime,
            )?;
            opened.push((role, collection));
        }

        let mut rank9_handles = BTreeMap::new();
        let mut lww_handles: BTreeMap<Id, Vec<(Id, Id, Collection<LwwRegisterBlob>)>> =
            BTreeMap::new();
        {
            let pre_snap = store
                .snapshot()
                .context("inspect resident attachments for HostBytes Lean faculty")?;
            for &(role, collection) in &opened {
                if let Ok(succinct) = store.attach(collection, simple_to_succinct())
                    && let Ok(rank9) = store.attach(collection, raw_to_rank9(succinct))
                {
                    rank9_handles.insert(role, rank9);
                }
                if let Ok(parent_facts) =
                    BlobStoreGet::get::<TribleSet, _>(&pre_snap, collection.handle())
                {
                    let parent_frag = Fragment::from(parent_facts);
                    if let Ok(attachments) = attached_to(&pre_snap, collection.handle()) {
                        let mut role_lwws = Vec::new();
                        for att in attachments {
                            let Ok(target_facts) =
                                BlobStoreGet::get::<TribleSet, _>(&pre_snap, att.handle)
                            else {
                                continue;
                            };
                            let target_frag = Fragment::from(target_facts);
                            let Ok((identity_attr, orders_attr)) =
                                LwwRegisterBlob::bind(&parent_frag, &target_frag)
                            else {
                                continue;
                            };
                            if let Ok(col) = store.attach(
                                collection,
                                register_coordinates(identity_attr, orders_attr),
                            ) {
                                role_lwws.push((identity_attr, orders_attr, col));
                            }
                        }
                        if !role_lwws.is_empty() {
                            lww_handles.insert(role, role_lwws);
                        }
                    }
                }
            }
        }

        let snapshot = store
            .snapshot()
            .context("freeze snapshot for HostBytes Lean faculty invocation")?;

        let mut roles = BTreeMap::new();
        for (role, source) in opened {
            let facts: RoleFacts = match rank9_handles.get(&role).copied().and_then(|r9| {
                let attached = snapshot.attached(r9).ok()?;
                if attached.cover().is_empty() && !attached.residual().is_empty() {
                    return None;
                }
                faculties::storage::attached_facts(&attached).ok()
            }) {
                Some(archive) => RoleFacts::Indexed(archive),
                None => {
                    let (raw_facts, _support) = read_fact_collection(source, &snapshot)?;
                    RoleFacts::Raw(raw_facts)
                }
            };

            let mut lww_registers = BTreeMap::new();
            if let Some(targets) = lww_handles.get(&role) {
                for &(identity_attr, orders_attr, col) in targets {
                    if let Ok(attached_snap) = snapshot.attached(col)
                        && let Ok(index) = attached_snap.view::<LwwIndex>()
                        && let Ok(query) = index.query()
                    {
                        lww_registers.insert((identity_attr, orders_attr), query);
                    }
                }
            }

            roles.insert(
                role,
                FrozenRoleView {
                    collection_handle: source.handle().raw,
                    facts,
                    lww_registers,
                },
            );
        }

        Ok(FrozenHostInvocation { snapshot, roles })
    })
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

fn encode_mcp_arg(val: Option<&serde_json::Value>) -> Result<Vec<u8>, String> {
    match val {
        None | Some(serde_json::Value::Null) => Ok(vec![0u8]),
        Some(serde_json::Value::Bool(b)) => Ok(vec![1u8, u8::from(*b)]),
        Some(serde_json::Value::String(s)) => {
            let mut out = Vec::with_capacity(1 + s.len());
            out.push(2u8);
            out.extend_from_slice(s.as_bytes());
            Ok(out)
        }
        Some(serde_json::Value::Array(items)) => {
            let mut out = Vec::new();
            out.push(3u8);
            out.extend_from_slice(&(items.len() as u32).to_le_bytes());
            for item in items {
                let s = item
                    .as_str()
                    .ok_or_else(|| format!("expected string array item in MCP arg, got {item}"))?;
                out.extend_from_slice(&(s.len() as u32).to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            Ok(out)
        }
        Some(serde_json::Value::Number(n)) => {
            let v = n
                .as_i64()
                .ok_or_else(|| format!("unsupported non-integer MCP number arg: {n}"))?;
            let mut out = Vec::with_capacity(9);
            out.push(4u8);
            out.extend_from_slice(&v.to_le_bytes());
            Ok(out)
        }
        Some(other) => Err(format!("unsupported MCP argument type: {other}")),
    }
}

/// Invoke one ABI v2 (`HostBytes`) Lean tool against a frozen admitted view of
/// the calling workspace. Zero JSON crosses into Lean.
pub(super) fn invoke_host_bytes(
    loaded: &LoadedLeanFaculty,
    entry_symbol: &str,
    host: &ScopedWorkspaceHost,
    args_map: &serde_json::Map<String, serde_json::Value>,
    out: &mut Out<'_>,
) -> Result<()> {
    // 1. Freeze one consistent snapshot + FactArchive + LwwQuery set and release
    //    `Storage::with_store` BEFORE invoking Lean (Astra 63f39647).
    let frozen = freeze_invocation(host)?;
    let now_tai =
        faculties::clock::point_now().context("read TAI clock for HostBytes Lean faculty")?;

    let mut projected_blobs: BTreeSet<[u8; 32]> = BTreeSet::new();
    let mut staged_write_role: Option<Id> = None;
    let mut staged_fragment = Fragment::empty();
    let mut notes: Vec<String> = Vec::new();

    // Pass workspace ID (16 bytes) as the invocation input payload.
    let workspace_input: [u8; 16] = host.workspace_id().into();

    let output_bytes = loaded
        .call_host(entry_symbol, &workspace_input, |op, req| match op {
            OP_LEAF_PATTERN_ESTIMATE => {
                if req.len() != 16 + 1 + 3 * 33 {
                    return Err(format!("bad estimate len {}", req.len()));
                }
                let role = read_id16(req, 0)?;
                let slot = req[16];
                let e_opt = read_opt_val32(req, 17)?;
                let a_opt = read_opt_val32(req, 50)?;
                let v_opt = read_opt_val32(req, 83)?;
                let view = frozen
                    .roles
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
                let est = view.facts.estimate(e_t, a_t, v_t);
                Ok(est.to_le_bytes().to_vec())
            }
            OP_LEAF_PATTERN_PROPOSE => {
                if req.len() < 16 + 1 + 4 {
                    return Err("truncated propose".into());
                }
                let role = read_id16(req, 0)?;
                let slot = req[16];
                let k = read_u32_le(req, 17)?;
                let view = frozen
                    .roles
                    .get(&role)
                    .ok_or_else(|| format!("role {role:x} not admitted"))?;
                let mut off = 21;
                let mut resp = Vec::new();
                let frontier = Frontier::default();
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
                    let mut buf = ProposalBuffer::new();
                    view.facts.propose(e_t, a_t, v_t, &frontier, &mut buf);
                    let vals: Vec<[u8; 32]> = buf.live_values(0).copied().collect();
                    resp.extend_from_slice(&(vals.len() as u32).to_le_bytes());
                    for raw in vals {
                        if slot == 2 {
                            projected_blobs.insert(raw);
                        }
                        resp.extend_from_slice(&raw);
                    }
                }
                Ok(resp)
            }
            OP_LEAF_PATTERN_CONFIRM => {
                if req.len() < 16 + 1 + 4 {
                    return Err("truncated confirm".into());
                }
                let role = read_id16(req, 0)?;
                let slot = req[16];
                let n = read_u32_le(req, 17)?;
                let view = frozen
                    .roles
                    .get(&role)
                    .ok_or_else(|| format!("role {role:x} not admitted"))?;
                let mut off = 21;
                let mut resp = Vec::with_capacity(n);
                let frontier = Frontier::default();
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
                    let mut buf = ProposalBuffer::new();
                    buf.open(0);
                    buf.push(cand);
                    view.facts.confirm(e_t, a_t, v_t, &frontier, &mut buf);
                    let live = buf.count_live(0) > 0;
                    if live && slot == 2 {
                        projected_blobs.insert(cand);
                    }
                    resp.push(u8::from(live));
                }
                Ok(resp)
            }
            OP_LEAF_PATTERN_SATISFIED => {
                if req.len() != 16 + 3 * 33 {
                    return Err(format!("bad satisfied len {}", req.len()));
                }
                let role = read_id16(req, 0)?;
                let e_opt = read_opt_val32(req, 16)?;
                let a_opt = read_opt_val32(req, 49)?;
                let v_opt = read_opt_val32(req, 82)?;
                let view = frozen
                    .roles
                    .get(&role)
                    .ok_or_else(|| format!("role {role:x} not admitted"))?;
                let ok = view.facts.satisfied(
                    term_for_genid(e_opt, 0)?,
                    term_for_genid(a_opt, 1)?,
                    term_for_r256(v_opt, 2),
                );
                if ok && let Some(v_raw) = v_opt {
                    projected_blobs.insert(v_raw);
                }
                Ok(vec![u8::from(ok)])
            }
            OP_LEAF_LWW_ESTIMATE => {
                if req.len() != 48 {
                    return Err("bad lww estimate len".into());
                }
                let role = read_id16(req, 0)?;
                let id_attr = read_id16(req, 16)?;
                let ord_attr = read_id16(req, 32)?;
                let view = frozen
                    .roles
                    .get(&role)
                    .ok_or_else(|| format!("role {role:x} not admitted"))?;
                let est = match view.lww_registers.get(&(id_attr, ord_attr)) {
                    Some(lww) => {
                        let c = lww.has(Variable::<inlineencodings::GenId>::new(0));
                        c.estimate(0, &Binding::default()).unwrap_or(0) as u64
                    }
                    None => 0u64,
                };
                Ok(est.to_le_bytes().to_vec())
            }
            OP_LEAF_LWW_PROPOSE => {
                if req.len() != 48 {
                    return Err("bad lww propose len".into());
                }
                let role = read_id16(req, 0)?;
                let id_attr = read_id16(req, 16)?;
                let ord_attr = read_id16(req, 32)?;
                let view = frozen
                    .roles
                    .get(&role)
                    .ok_or_else(|| format!("role {role:x} not admitted"))?;
                let Some(lww) = view.lww_registers.get(&(id_attr, ord_attr)) else {
                    return Ok(0u32.to_le_bytes().to_vec());
                };
                let c = lww.has(Variable::<inlineencodings::GenId>::new(0));
                let mut buf = ProposalBuffer::new();
                c.propose(0, &Frontier::default(), &mut buf);
                let vals: Vec<[u8; 32]> = buf.live_values(0).copied().collect();
                let mut resp = Vec::with_capacity(4 + vals.len() * 32);
                resp.extend_from_slice(&(vals.len() as u32).to_le_bytes());
                for raw in vals {
                    resp.extend_from_slice(&raw);
                }
                Ok(resp)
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
                let view = frozen
                    .roles
                    .get(&role)
                    .ok_or_else(|| format!("role {role:x} not admitted"))?;
                let Some(lww) = view.lww_registers.get(&(id_attr, ord_attr)) else {
                    return Ok(vec![0u8; n]);
                };
                let c = lww.has(Variable::<inlineencodings::GenId>::new(0));
                let mut buf = ProposalBuffer::new();
                buf.open(0);
                for i in 0..n {
                    let raw: [u8; 32] = req[52 + i * 32..52 + (i + 1) * 32].try_into().unwrap();
                    buf.push(raw);
                }
                {
                    let mut cands = buf.region(0);
                    c.confirm(0, &Frontier::default(), &mut cands);
                }
                let mut resp = Vec::with_capacity(n);
                for i in 0..n {
                    resp.push(u8::from(buf.is_live(i)));
                }
                Ok(resp)
            }
            OP_GET_BLOB => {
                if req.len() != 32 {
                    return Err("OP_GET_BLOB requires 32-byte handle".into());
                }
                let raw: [u8; 32] = req.try_into().unwrap();
                let handle = Inline::<inlineencodings::Handle<blobencodings::RawBytes>>::new(raw);
                // RawBytes decoding is infallible. A miss in this invocation's
                // fragment may only fall through to a fact-projected handle.
                if !staged_fragment.blobs().is_empty() {
                    let staged = staged_fragment.blobs_mut().snapshot().unwrap();
                    if let Ok(bytes) = BlobStoreGet::get::<Bytes, _>(&staged, handle) {
                        return Ok(bytes.to_vec());
                    }
                }
                if !projected_blobs.contains(&raw) {
                    return Err(format!(
                        "blob {} was not projected from any admitted role view",
                        hex::encode(raw)
                    ));
                }
                let bytes: Bytes = BlobStoreGet::get(&frozen.snapshot, handle)
                    .map_err(|e| format!("read blob {}: {e:?}", hex::encode(raw)))?;
                Ok(bytes.to_vec())
            }
            OP_PUT_BLOB => {
                let handle = staged_fragment.put::<blobencodings::RawBytes, _>(req.to_vec());
                Ok(handle.raw.to_vec())
            }
            OP_STAGE_INTRINSIC => {
                if req.len() < 20 {
                    return Err("truncated OP_STAGE_INTRINSIC".into());
                }
                let role = read_id16(req, 0)?;
                if !host.allowed_write_roles().contains(&role) {
                    return Err(format!(
                        "loaded faculty attempted to write undeclared write_role {:X} in workspace {:X}",
                        role,
                        host.workspace_id()
                    ));
                }
                if let Some(prev) = staged_write_role
                    && prev != role
                {
                    return Err(format!(
                        "cannot commit to multiple destination roles ({prev:x} and {role:x}) in one invocation"
                    ));
                }
                let count = read_u32_le(req, 16)?;
                if req.len() != 20 + count * 48 {
                    return Err(format!("bad OP_STAGE_INTRINSIC len {}", req.len()));
                }
                let mut rows = Vec::with_capacity(count);
                for i in 0..count {
                    let off = 20 + i * 48;
                    let attr = read_id16(req, off)?;
                    let val: [u8; 32] = req[off + 16..off + 48].try_into().unwrap();
                    rows.push(IntrinsicEntityRow::new(attr, val));
                }
                let (derived_id, entity_facts) = build_intrinsic_entity(rows);
                staged_fragment += Fragment::rooted(derived_id, entity_facts);
                staged_write_role = Some(role);
                let id_bytes: [u8; 16] = derived_id.into();
                Ok(id_bytes.to_vec())
            }
            OP_STAGE_ROOTED => {
                if req.len() < 36 {
                    return Err("truncated OP_STAGE_ROOTED".into());
                }
                let role = read_id16(req, 0)?;
                if !host.allowed_write_roles().contains(&role) {
                    return Err(format!(
                        "loaded faculty attempted to write undeclared write_role {:X} in workspace {:X}",
                        role,
                        host.workspace_id()
                    ));
                }
                if let Some(prev) = staged_write_role
                    && prev != role
                {
                    return Err(format!(
                        "cannot commit to multiple destination roles ({prev:x} and {role:x}) in one invocation"
                    ));
                }
                let entity_id = read_id16(req, 16)?;
                let count = read_u32_le(req, 32)?;
                if req.len() != 36 + count * 48 {
                    return Err(format!("bad OP_STAGE_ROOTED len {}", req.len()));
                }
                let mut entity_facts = TribleSet::new();
                for i in 0..count {
                    let off = 36 + i * 48;
                    let attr = read_id16(req, off)?;
                    let val: [u8; 32] = req[off + 16..off + 48].try_into().unwrap();
                    let inline = Inline::<inlineencodings::R256>::new(val);
                    entity_facts.insert(&Trible::force(&entity_id, &attr, &inline));
                }
                staged_fragment += Fragment::rooted(entity_id, entity_facts);
                staged_write_role = Some(role);
                Ok(Vec::new())
            }
            OP_NOW_TAI => Ok(now_tai.raw.to_vec()),
            OP_FRESH_ID => {
                let id_bytes: [u8; 16] = genid().id.into();
                Ok(id_bytes.to_vec())
            }
            OP_ROLE_PRESENT => {
                if req.len() != 16 {
                    return Err("OP_ROLE_PRESENT requires 16-byte role".into());
                }
                let role = read_id16(req, 0)?;
                Ok(vec![u8::from(frozen.roles.contains_key(&role))])
            }
            OP_ARG_GET => {
                let key = std::str::from_utf8(req)
                    .map_err(|_| "OP_ARG_GET key must be valid UTF-8".to_owned())?;
                encode_mcp_arg(args_map.get(key))
            }
            OP_EMIT_NOTE => {
                let note = std::str::from_utf8(req)
                    .map_err(|_| "OP_EMIT_NOTE payload must be valid UTF-8".to_owned())?;
                notes.push(note.to_owned());
                Ok(Vec::new())
            }
            OP_ARG_KEYS => {
                let mut out = Vec::new();
                out.extend_from_slice(&(args_map.len() as u32).to_le_bytes());
                for k in args_map.keys() {
                    out.extend_from_slice(&(k.len() as u32).to_le_bytes());
                    out.extend_from_slice(k.as_bytes());
                }
                Ok(out)
            }
            OP_ROLE_COLLECTION => {
                if req.len() != 16 {
                    return Err("OP_ROLE_COLLECTION requires 16-byte role".into());
                }
                let role = read_id16(req, 0)?;
                match frozen.roles.get(&role) {
                    Some(view) => Ok(view.collection_handle.to_vec()),
                    None => Ok(Vec::new()),
                }
            }
            other => Err(format!("unknown ABI v2 host op {other}")),
        })
        .map_err(|error| anyhow!("{error}"))?;

    let rendered = String::from_utf8(output_bytes)
        .context("HostBytes Lean faculty returned non-UTF-8 output")?;

    // 3. Publish staged writes atomically ONLY after Lean returns Ok.
    if let Some(role) = staged_write_role {
        host.commit_role_fragment(role, staged_fragment)?;
    }
    if !notes.is_empty() {
        out.notes(&notes)?;
    }
    if !rendered.is_empty() {
        out.text(rendered)?;
    }
    Ok(())
}
