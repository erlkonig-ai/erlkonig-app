//! Zero-JSON ABI v2 host-callback dispatcher (`HostBytes`) for
//! [`super::FacultyToolHandler`] (`b246c8b1`).
//!
//! Lifecycle per invocation:
//! 1. Acquire `Storage::with_store` ONCE before entering the guest to freeze one
//!    consistent `StoreSnapshot`, per-admitted-role `FactArchive`, and any
//!    resident attached `LwwQuery` registers (discovered domain-agnostically
//!    via `derived::attached_to` + `LwwRegisterBlob::bind`). Release the store
//!    lock BEFORE invoking the guest.
//! 2. Invoke `LoadedFaculty::call_host` with opcodes `1..=16`:
//!    - `1..=6`, `16`: batched `FactArchive` + `LwwQuery` leaf operations
//!    - `7`: fact-projected `OP_GET_BLOB` (only handles returned by admitted
//!      pattern queries or staged via `OP_PUT_BLOB` are authorized)
//!    - `8..=10`: single-role staged `Fragment` writes (`OP_PUT_BLOB`,
//!      `OP_STAGE_INTRINSIC`, `OP_STAGE_ROOTED`) with `allowed_write_roles`
//!      enforcement and immediate 16-byte intrinsic ID return (zero `$alias`)
//!    - `11..=15`: typed host inputs (`OP_NOW_TAI`, `OP_FRESH_ID`,
//!      `OP_ROLE_PRESENT`, `OP_ARG_GET`, `OP_EMIT_NOTE`) decoded once at the
//!      outer MCP wire edge.
//! 3. Only if the guest returns `Ok(utf8_bytes)`, publish the staged single-role
//!    `Fragment` atomically via `ScopedWorkspaceHost::commit_role_fragment`
//!    (which also runs `ensure_downstream` + `flush`). A guest error drops
//!    staging. Upkeep and output can still fail after the commit.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, anyhow};
use faculties::mcp::Bytes;
use faculties::out::Out;
use faculties::storage::{
    FactArchive, FacultyStore, IncompleteAttachedRead, stored_facts_read, unread_foundations_note,
    with_unread_notes,
};
use triblespace::core::collection::derived::attached_to;
use triblespace::core::collection::lww_register::{LwwIndex, LwwQuery, LwwRegisterBlob};
use triblespace::core::collection::{
    Collection, CollectionAttachment, CollectionSnapshotExt, Support,
};
use triblespace::core::query::{
    Binding, Constraint, ContainsConstraint, Frontier, ProposalBuffer, Term, TriblePattern,
    Variable,
};
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::core::trible::{IntrinsicEntityRow, build_intrinsic_entity};
use triblespace::prelude::*;

use super::ScopedWorkspaceHost;
use crate::faculty_artifact::LoadedFaculty;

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
pub const OP_ARG_KEYS_PATH: u32 = 19;
pub const OP_ARG_GET_PATH: u32 = 20;
pub const OP_REQUIRE_COMPLETE: u32 = 21;
pub const OP_TRY_GET_BLOB: u32 = 22;
pub const OP_DOMAIN_IN_RANGE: u32 = 23;
pub const OP_ATTR_VALUE_ENTITIES_REV: u32 = 24;
pub const OP_ARG_LEN_PATH: u32 = 25;
pub const OP_EMIT_BEFORE_COMMIT: u32 = 26;
pub const OP_ATTR_VALUE_ENTITIES_FROM: u32 = 27;
pub const OP_NODE_AUTHOR_KEY: u32 = 28;
pub const OP_TEXT_SEARCH: u32 = 29;

fn encode_node_author(author: faculties::storage::Author) -> [u8; 33] {
    let mut out = [0u8; 33];
    match author {
        faculties::storage::Author::Legacy(key) => {
            out[0] = 0;
            out[1..33].copy_from_slice(key.as_bytes());
        }
        faculties::storage::Author::Keyed(handle) => {
            out[0] = 1;
            out[1..33].copy_from_slice(&handle.raw);
        }
    }
    out
}

type StoreSnap = <FacultyStore as SnapshotSource>::Snapshot;

struct FrozenRoleView {
    source: Collection<blobencodings::SimpleArchive>,
    facts: FactArchive,
    unread: Support<blobencodings::SimpleArchive>,
    lww_registers: BTreeMap<(Id, Id), FrozenRegister>,
}

// Older Body writers attached a register over every tag and timestamp. A
// perfectly ordinary multi-tag record conflicts under that interpretation.
// Only a consumer of that exact register should compute its winners or see
// its conflict. All queries still observe the same frozen index.
struct FrozenRegister {
    index: LwwIndex,
    winners: std::cell::OnceCell<Result<LwwQuery, String>>,
}

impl FrozenRoleView {
    fn register(&self, id: Id, order: Id) -> Result<Option<&LwwQuery>, String> {
        self.lww_registers
            .get(&(id, order))
            .map(|register| {
                register
                    .winners
                    .get_or_init(|| register.index.query().map_err(|e| e.to_string()))
                    .as_ref()
                    .map_err(Clone::clone)
            })
            .transpose()
    }
}

struct FrozenHostInvocation {
    snapshot: StoreSnap,
    roles: BTreeMap<Id, FrozenRoleView>,
}

impl FrozenHostInvocation {
    // Request: admitted role, attribute, tokenizer byte, remaining UTF-8 query.
    // Response: present, unrestricted, two u64-counted lists of 32-byte
    // residuals (facts then index), then (handle, f32) pairs to EOF. LE.
    // A hit is not a blob grant. Guests still join against projected facts.
    fn text_search(&self, role: Id, req: &[u8]) -> Result<Vec<u8>> {
        use triblespace::core::collection::descriptor::attachment_handle_to_read;
        use triblespace::prelude::{blobencodings::UTF8String, inlineencodings::Handle};
        use triblespace_search::portable_bm25::{PortableBM25Blob, PortableBM25View};
        use triblespace_search::text_bm25::{Bm25Tokenizer, TextAttributeToBm25};
        use triblespace_search::tokens::{
            NgramHash, WordHash, code_tokens, hash_tokens, ngram_tokens,
        };

        let view = self
            .roles
            .get(&role)
            .ok_or_else(|| anyhow!("role {role:x} not admitted"))?;
        let attribute = read_id16(req, 16).map_err(anyhow::Error::msg)?;
        let tokenizer = match req.get(32) {
            Some(0) => Bm25Tokenizer::Word,
            Some(1) => Bm25Tokenizer::Trigram,
            Some(2) => Bm25Tokenizer::Code,
            _ => return Err(anyhow!("invalid text search tokenizer")),
        };
        let query = std::str::from_utf8(&req[33..])?;
        let handle = attachment_handle_to_read(
            view.source.handle(),
            &TextAttributeToBm25 {
                attribute,
                tokenizer,
            },
        );
        let mut out = vec![0, 0];
        let append = |out: &mut Vec<u8>, support: &Support<blobencodings::SimpleArchive>| {
            out.extend_from_slice(&(support.len() as u64).to_le_bytes());
            for member in support.members() {
                out.extend_from_slice(&member.raw);
            }
        };
        append(&mut out, &view.unread);
        let grams = (tokenizer == Bm25Tokenizer::Trigram).then(|| ngram_tokens(query, 3));
        let target = match Collection::<PortableBM25Blob>::open(&self.snapshot, handle) {
            Ok(target) => target,
            Err(error) if is_missing_blob(&error) => {
                append(&mut out, &view.source.admitted(&self.snapshot)?);
                out[1] = u8::from(grams.is_some_and(|terms| terms.is_empty()));
                return Ok(out);
            }
            Err(error) => return Err(error.into()),
        };
        let attached = self.snapshot.attached(target)?;
        out[0] = 1;
        append(&mut out, attached.residual());
        if let Some(grams) = grams {
            let index = attached.view::<PortableBM25View<Handle<UTF8String>, NgramHash>>()?;
            if let Some(found) = index.query()?.docs_with_all(&grams)? {
                for doc in found {
                    out.extend_from_slice(&doc.raw);
                    out.extend_from_slice(&0f32.to_le_bytes());
                }
            } else {
                out[1] = 1;
            }
        } else {
            let index = attached.view::<PortableBM25View<Handle<UTF8String>, WordHash>>()?;
            let terms = if tokenizer == Bm25Tokenizer::Code {
                code_tokens(query)
            } else {
                hash_tokens(query)
            };
            for (doc, score) in index.query()?.query_multi(&terms)? {
                out.extend_from_slice(&doc.raw);
                out.extend_from_slice(&score.to_le_bytes());
            }
        }
        Ok(out)
    }
}

fn freeze_invocation(host: &ScopedWorkspaceHost) -> Result<FrozenHostInvocation> {
    host.scoped_storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let mut opened: Vec<(Id, Collection<blobencodings::SimpleArchive>)> = Vec::new();
        for &role in host.allowed_roles() {
            let collection = host.scoped_storage.open_collection_read_as(
                writer.store(),
                role,
                &node,
                runtime,
            )?;
            opened.push((role, collection));
        }

        let snapshot = writer
            .store()
            .snapshot()
            .context("freeze snapshot for HostBytes faculty invocation")?;

        let mut roles = BTreeMap::new();
        for (role, source) in opened {
            let (facts, unread) = stored_facts_read(&snapshot, source)
                .context("read stored Rank9 fact cover for HostBytes faculty")?;

            let mut lww_registers = BTreeMap::new();
            if let Ok(parent_facts) = BlobStoreGet::get::<TribleSet, _>(&snapshot, source.handle())
            {
                let parent_frag = Fragment::from(parent_facts);
                for att in attached_to(&snapshot, source.handle())
                    .map_err(|error| anyhow!("list attached collections: {error}"))?
                {
                    let Ok(target_facts) = BlobStoreGet::get::<TribleSet, _>(&snapshot, att.handle)
                    else {
                        continue;
                    };
                    let target_frag = Fragment::from(target_facts);
                    let Ok((identity_attr, orders_attr)) =
                        LwwRegisterBlob::bind(&parent_frag, &target_frag)
                    else {
                        continue;
                    };
                    let Ok(col) = Collection::<LwwRegisterBlob>::open(&snapshot, att.handle) else {
                        continue;
                    };
                    if !unread.is_empty() {
                        continue;
                    }
                    let attached_snap = snapshot
                        .attached(col)
                        .context("read attached LWW register for HostBytes faculty")?;
                    if !attached_snap.residual().is_empty() {
                        continue;
                    }
                    let index = attached_snap
                        .view::<LwwIndex>()
                        .context("decode attached LWW index for HostBytes faculty")?;
                    lww_registers.insert(
                        (identity_attr, orders_attr),
                        FrozenRegister {
                            index,
                            winners: Default::default(),
                        },
                    );
                }
            }

            roles.insert(
                role,
                FrozenRoleView {
                    source,
                    facts,
                    unread,
                    lww_registers,
                },
            );
        }

        Ok(FrozenHostInvocation { snapshot, roles })
    })
}

fn is_missing_blob(mut error: &(dyn std::error::Error + 'static)) -> bool {
    loop {
        if error.is::<triblespace::core::repo::MissingBlob>() {
            return true;
        }
        match error.source() {
            Some(next) => error = next,
            None => return false,
        }
    }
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

fn decode_arg_path(req: &[u8]) -> Result<Vec<&str>, String> {
    if req.len() < 4 {
        return Err("arg path frame truncated".to_owned());
    }
    let count = u32::from_le_bytes(req[0..4].try_into().unwrap()) as usize;
    let mut off = 4usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if off + 4 > req.len() {
            return Err("arg path segment length truncated".to_owned());
        }
        let len = u32::from_le_bytes(req[off..off + 4].try_into().unwrap()) as usize;
        off += 4;
        if off + len > req.len() {
            return Err("arg path segment bytes truncated".to_owned());
        }
        let seg = std::str::from_utf8(&req[off..off + len])
            .map_err(|_| "arg path segment must be valid UTF-8".to_owned())?;
        off += len;
        out.push(seg);
    }
    if off != req.len() {
        return Err("arg path frame has trailing bytes".to_owned());
    }
    Ok(out)
}

fn walk_arg_value<'a>(
    root: &'a serde_json::Map<String, serde_json::Value>,
    segments: &[&str],
) -> Result<Option<&'a serde_json::Value>, String> {
    let Some((&first, rest)) = segments.split_first() else {
        return Ok(None);
    };
    let mut current = match root.get(first) {
        None | Some(serde_json::Value::Null) => return Ok(None),
        Some(value) => value,
    };
    for &seg in rest {
        match current {
            serde_json::Value::Object(map) => match map.get(seg) {
                None | Some(serde_json::Value::Null) => return Ok(None),
                Some(value) => current = value,
            },
            serde_json::Value::Array(items) => {
                let idx = seg.parse::<usize>().map_err(|_| {
                    format!("argument index '{seg}' must be a non-negative integer")
                })?;
                match items.get(idx) {
                    None | Some(serde_json::Value::Null) => return Ok(None),
                    Some(value) => current = value,
                }
            }
            _ => return Err(format!("argument '{seg}' cannot traverse non-container value")),
        }
    }
    Ok(Some(current))
}

fn walk_arg_object<'a>(
    root: &'a serde_json::Map<String, serde_json::Value>,
    segments: &[&str],
) -> Result<Option<&'a serde_json::Map<String, serde_json::Value>>, String> {
    if segments.is_empty() {
        return Ok(Some(root));
    }
    match walk_arg_value(root, segments)? {
        None => Ok(None),
        Some(serde_json::Value::Object(map)) => Ok(Some(map)),
        Some(_) => Err(format!(
            "argument '{}' must be an object",
            segments.last().copied().unwrap_or("")
        )),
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
            if let Some(v) = n.as_i64() {
                let mut out = Vec::with_capacity(9);
                out.push(4u8);
                out.extend_from_slice(&v.to_le_bytes());
                Ok(out)
            } else if let Some(v) = n.as_f64() {
                let mut out = Vec::with_capacity(9);
                out.push(5u8);
                out.extend_from_slice(&v.to_le_bytes());
                Ok(out)
            } else {
                Err(format!("unsupported MCP number arg: {n}"))
            }
        }
        Some(other) => Err(format!("unsupported MCP argument type: {other}")),
    }
}

/// Resolve current LWW register winners directly from a frozen `FactArchive`
/// when no maintained `LwwRegisterBlob` attachment exists yet on the source
/// collection (for example, a freshly created workspace before hosted tools or
/// maintenance have attached one, or a read-only peer collection).
///
/// Mirrors `LwwIndex::query()`'s contract: only states with both a valid
/// `GenId` under `id_attr` and an order value under `ord_attr` participate;
/// distinct identities or order keys on a complete state return an error;
/// per-register winners maximize `(raw_order_key, state_id)`.
fn resolve_lww_from_facts(
    facts: &FactArchive,
    id_attr: Id,
    ord_attr: Id,
) -> Result<BTreeSet<[u8; 32]>, String> {
    let id_attr_inline: Inline<inlineencodings::GenId> = id_attr.to_inline();
    let ord_attr_inline: Inline<inlineencodings::GenId> = ord_attr.to_inline();
    let id_attr_term = Term::Const(id_attr_inline);
    let ord_attr_term = Term::Const(ord_attr_inline);
    let mut coords: BTreeMap<Id, (Id, [u8; 32])> = BTreeMap::new();
    for (state, register, key) in find!(
        (state: Id, register: Id, key: Inline<inlineencodings::R256>),
        and!(
            facts.pattern(state, id_attr_term, register),
            facts.pattern(state, ord_attr_term, key),
        )
    ) {
        match coords.get(&state) {
            Some(&(prev_reg, prev_key)) => {
                if prev_reg != register {
                    return Err(format!(
                        "state {:X} asserts distinct LWW register identities",
                        state
                    ));
                }
                if prev_key != key.raw {
                    return Err(format!(
                        "state {:X} asserts distinct LWW order values",
                        state
                    ));
                }
            }
            None => {
                coords.insert(state, (register, key.raw));
            }
        }
    }
    let mut winners: BTreeMap<Id, ([u8; 32], [u8; 16])> = BTreeMap::new();
    for (state, (register, key)) in coords {
        let state_raw: [u8; 16] = state.into();
        let candidate = (key, state_raw);
        match winners.get(&register) {
            Some(&existing) if existing >= candidate => {}
            _ => {
                winners.insert(register, candidate);
            }
        }
    }
    Ok(winners
        .into_values()
        .map(|(_, state_raw)| {
            let id = Id::new(state_raw).expect("non-nil state id");
            let inline: Inline<inlineencodings::GenId> = id.to_inline();
            inline.raw
        })
        .collect())
}

/// Invoke one ABI v2 (`HostBytes`) guest tool against a frozen admitted view of
/// the calling workspace. Zero JSON crosses into the guest.
pub(super) fn invoke_host_bytes(
    loaded: &LoadedFaculty,
    entry_symbol: &str,
    host: &ScopedWorkspaceHost,
    args_map: &serde_json::Map<String, serde_json::Value>,
    out: &mut Out<'_>,
) -> Result<()> {
    // 1. Freeze one consistent snapshot + FactArchive + LwwIndex set and release
    //    `Storage::with_store` BEFORE invoking the guest (Astra 63f39647).
    let frozen = freeze_invocation(host)?;
    let now_tai =
        faculties::clock::point_now().context("read TAI clock for HostBytes faculty")?;

    let mut projected_blobs: BTreeSet<[u8; 32]> = BTreeSet::new();
    let mut search_roles = BTreeSet::new();
    let mut queried_roles: BTreeSet<Id> = BTreeSet::new();
    let mut fallback_lww: BTreeMap<(Id, Id, Id), BTreeSet<[u8; 32]>> = BTreeMap::new();
    let mut staged_blobs = Fragment::empty();
    let mut staged_writes: Vec<(Id, Fragment)> = Vec::new();
    let mut pre_commit_outputs: Vec<String> = Vec::new();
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
                queried_roles.insert(role);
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
                let est = view
                    .facts
                    .pattern(e_t, a_t, v_t)
                    .estimate(0, &Binding::default())
                    .unwrap_or(0) as u64;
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
                queried_roles.insert(role);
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
                    view.facts
                        .pattern(e_t, a_t, v_t)
                        .propose(0, &frontier, &mut buf);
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
                queried_roles.insert(role);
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
                    let mut cands = buf.region(0);
                    view.facts
                        .pattern(e_t, a_t, v_t)
                        .confirm(0, &frontier, &mut cands);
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
                queried_roles.insert(role);
                let ok = view
                    .facts
                    .pattern(
                        term_for_genid(e_opt, 0)?,
                        term_for_genid(a_opt, 1)?,
                        term_for_r256(v_opt, 2),
                    )
                    .satisfied(&Binding::default());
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
                queried_roles.insert(role);
                let est = match view.register(id_attr, ord_attr)? {
                    Some(lww) => {
                        let c = lww.has(Variable::<inlineencodings::GenId>::new(0));
                        c.estimate(0, &Binding::default()).unwrap_or(0) as u64
                    }
                    None => {
                        let key = (role, id_attr, ord_attr);
                        if !fallback_lww.contains_key(&key) {
                            let resolved =
                                resolve_lww_from_facts(&view.facts, id_attr, ord_attr)?;
                            fallback_lww.insert(key, resolved);
                        }
                        fallback_lww[&key].len() as u64
                    }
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
                queried_roles.insert(role);
                let vals: Vec<[u8; 32]> = match view.register(id_attr, ord_attr)? {
                    Some(lww) => {
                        let c = lww.has(Variable::<inlineencodings::GenId>::new(0));
                        let mut buf = ProposalBuffer::new();
                        c.propose(0, &Frontier::default(), &mut buf);
                        buf.live_values(0).copied().collect()
                    }
                    None => {
                        let key = (role, id_attr, ord_attr);
                        if !fallback_lww.contains_key(&key) {
                            let resolved =
                                resolve_lww_from_facts(&view.facts, id_attr, ord_attr)?;
                            fallback_lww.insert(key, resolved);
                        }
                        fallback_lww[&key].iter().copied().collect()
                    }
                };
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
                queried_roles.insert(role);
                let mut resp = Vec::with_capacity(n);
                match view.register(id_attr, ord_attr)? {
                    Some(lww) => {
                        let c = lww.has(Variable::<inlineencodings::GenId>::new(0));
                        let mut buf = ProposalBuffer::new();
                        buf.open(0);
                        for i in 0..n {
                            let raw: [u8; 32] =
                                req[52 + i * 32..52 + (i + 1) * 32].try_into().unwrap();
                            buf.push(raw);
                        }
                        {
                            let mut cands = buf.region(0);
                            c.confirm(0, &Frontier::default(), &mut cands);
                        }
                        for i in 0..n {
                            resp.push(u8::from(buf.is_live(i)));
                        }
                    }
                    None => {
                        let key = (role, id_attr, ord_attr);
                        if !fallback_lww.contains_key(&key) {
                            let resolved =
                                resolve_lww_from_facts(&view.facts, id_attr, ord_attr)?;
                            fallback_lww.insert(key, resolved);
                        }
                        let winners = &fallback_lww[&key];
                        for i in 0..n {
                            let raw: [u8; 32] =
                                req[52 + i * 32..52 + (i + 1) * 32].try_into().unwrap();
                            resp.push(u8::from(winners.contains(&raw)));
                        }
                    }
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
                if !staged_blobs.blobs().is_empty() {
                    let staged = staged_blobs.blobs_mut().snapshot().unwrap();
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
                let handle = staged_blobs.put::<blobencodings::RawBytes, _>(req.to_vec());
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
                stage_role_fragment(&mut staged_writes, role, Fragment::rooted(derived_id, entity_facts));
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
                stage_role_fragment(&mut staged_writes, role, Fragment::rooted(entity_id, entity_facts));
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
            OP_TEXT_SEARCH => {
                let role = read_id16(req, 0)?;
                queried_roles.insert(role);
                let result = frozen.text_search(role, req).map_err(|e| format!("{e:#}"))?;
                search_roles.insert(role);
                Ok(result)
            }
            OP_ROLE_COLLECTION => {
                if req.len() != 16 {
                    return Err("OP_ROLE_COLLECTION requires 16-byte role".into());
                }
                let role = read_id16(req, 0)?;
                match frozen.roles.get(&role) {
                    Some(view) => Ok(view.source.handle().raw.to_vec()),
                    None => Ok(Vec::new()),
                }
            }
            OP_ARG_KEYS_PATH => {
                let segments = decode_arg_path(req)?;
                match walk_arg_object(args_map, &segments)? {
                    None => Ok(vec![0u8]),
                    Some(map) => {
                        let mut out = Vec::new();
                        out.push(1u8);
                        out.extend_from_slice(&(map.len() as u32).to_le_bytes());
                        for k in map.keys() {
                            out.extend_from_slice(&(k.len() as u32).to_le_bytes());
                            out.extend_from_slice(k.as_bytes());
                        }
                        Ok(out)
                    }
                }
            }
            OP_ARG_GET_PATH => {
                let segments = decode_arg_path(req)?;
                if segments.is_empty() {
                    return Err("OP_ARG_GET_PATH requires at least one path segment".to_owned());
                }
                encode_mcp_arg(walk_arg_value(args_map, &segments)?)
            }
            OP_ARG_LEN_PATH => {
                let segments = decode_arg_path(req)?;
                if segments.is_empty() {
                    return Err("OP_ARG_LEN_PATH requires at least one path segment".to_owned());
                }
                match walk_arg_value(args_map, &segments)? {
                    None => Ok(vec![0u8]),
                    Some(serde_json::Value::Array(items)) => {
                        let mut out = Vec::with_capacity(5);
                        out.push(1u8);
                        out.extend_from_slice(&(items.len() as u32).to_le_bytes());
                        Ok(out)
                    }
                    Some(_) => Err(format!(
                        "argument '{}' must be an array",
                        segments.last().copied().unwrap_or("")
                    )),
                }
            }
            OP_REQUIRE_COMPLETE => {
                if req.len() != 16 {
                    return Err("OP_REQUIRE_COMPLETE requires 16-byte role".into());
                }
                let role = read_id16(req, 0)?;
                let view = frozen
                    .roles
                    .get(&role)
                    .ok_or_else(|| format!("role {role:x} not admitted"))?;
                if !view.unread.is_empty() {
                    return Err(IncompleteAttachedRead {
                        unread: view.unread.clone(),
                    }
                    .to_string());
                }
                Ok(Vec::new())
            }
            OP_TRY_GET_BLOB => {
                if req.len() != 32 {
                    return Err("OP_TRY_GET_BLOB requires 32-byte handle".into());
                }
                let raw: [u8; 32] = req.try_into().unwrap();
                let handle = Inline::<inlineencodings::Handle<blobencodings::RawBytes>>::new(raw);
                if !staged_blobs.blobs().is_empty() {
                    let staged = staged_blobs.blobs_mut().snapshot().unwrap();
                    if let Ok(bytes) = BlobStoreGet::get::<Bytes, _>(&staged, handle) {
                        let mut out = Vec::with_capacity(1 + bytes.len());
                        out.push(1u8);
                        out.extend_from_slice(&bytes);
                        return Ok(out);
                    }
                }
                if !projected_blobs.contains(&raw) {
                    return Err(format!(
                        "blob {} was not projected from any admitted role view",
                        hex::encode(raw)
                    ));
                }
                match BlobStoreGet::get::<Bytes, _>(&frozen.snapshot, handle) {
                    Ok(bytes) => {
                        let mut out = Vec::with_capacity(1 + bytes.len());
                        out.push(1u8);
                        out.extend_from_slice(&bytes);
                        Ok(out)
                    }
                    Err(error) if is_missing_blob(&error) => Ok(vec![0u8]),
                    Err(error) => Err(format!("read blob {}: {error:?}", hex::encode(raw))),
                }
            }
            OP_DOMAIN_IN_RANGE => {
                if req.len() != 80 {
                    return Err(
                        "OP_DOMAIN_IN_RANGE requires 16-byte role + 32-byte min + 32-byte max"
                            .into(),
                    );
                }
                let role = read_id16(req, 0)?;
                let min: [u8; 32] = req[16..48].try_into().unwrap();
                let max: [u8; 32] = req[48..80].try_into().unwrap();
                let view = frozen
                    .roles
                    .get(&role)
                    .ok_or_else(|| format!("role {role:x} not admitted"))?;
                queried_roles.insert(role);
                let mut vals: Vec<[u8; 32]> = Vec::new();
                if min <= max {
                    let var = Variable::<inlineencodings::R256>::new(0);
                    let frontier = Frontier::default();
                    let mut buf = ProposalBuffer::new();
                    view.facts
                        .domain_in_range(
                            var,
                            Inline::<inlineencodings::R256>::new(min),
                            Inline::<inlineencodings::R256>::new(max),
                        )
                        .propose(0, &frontier, &mut buf);
                    vals.extend(buf.live_values(0).copied());
                    vals.sort_unstable();
                    vals.dedup();
                }
                // Domain proposals span E/A/V and never widen `projected_blobs`:
                // blob authorization remains strictly V-projected via pattern ops.
                let mut resp = Vec::with_capacity(4 + vals.len() * 32);
                resp.extend_from_slice(&(vals.len() as u32).to_le_bytes());
                for raw in vals {
                    resp.extend_from_slice(&raw);
                }
                Ok(resp)
            }
            OP_ATTR_VALUE_ENTITIES_REV => {
                if req.len() != 37 && req.len() != 85 {
                    return Err(
                        "OP_ATTR_VALUE_ENTITIES_REV requires 37 bytes (unbounded) or 85 bytes (with cursor)"
                            .into(),
                    );
                }
                let role = read_id16(req, 0)?;
                let attribute = read_id16(req, 16)?;
                let limit = (u32::from_le_bytes(req[32..36].try_into().unwrap()) as usize)
                    .min(16_384);
                let before = match req[36] {
                    0 => {
                        if req.len() != 37 {
                            return Err("OP_ATTR_VALUE_ENTITIES_REV has_before=0 requires 37 bytes".into());
                        }
                        None
                    }
                    1 => {
                        if req.len() != 85 {
                            return Err("OP_ATTR_VALUE_ENTITIES_REV has_before=1 requires 85 bytes".into());
                        }
                        let mut val = [0u8; 32];
                        val.copy_from_slice(&req[37..69]);
                        let ent = read_id16(req, 69)?;
                        Some((val, ent))
                    }
                    other => {
                        return Err(format!(
                            "OP_ATTR_VALUE_ENTITIES_REV invalid has_before byte {other}"
                        ));
                    }
                };
                let view = frozen
                    .roles
                    .get(&role)
                    .ok_or_else(|| format!("role {role:x} not admitted"))?;
                queried_roles.insert(role);
                let mut rows: Vec<([u8; 32], Id)> = Vec::new();
                if limit > 0 {
                    for (raw_val, ent) in view.facts.iter_attribute_value_entities_rev(&attribute) {
                        if let Some((bv, be)) = before
                            && (raw_val, ent) >= (bv, be)
                        {
                            continue;
                        }
                        projected_blobs.insert(raw_val);
                        rows.push((raw_val, ent));
                        if rows.len() >= limit {
                            break;
                        }
                    }
                }
                let mut resp = Vec::with_capacity(4 + rows.len() * 48);
                resp.extend_from_slice(&(rows.len() as u32).to_le_bytes());
                for (raw_val, ent) in rows {
                    resp.extend_from_slice(&raw_val);
                    resp.extend_from_slice(&ent[..]);
                }
                Ok(resp)
            }
            OP_EMIT_BEFORE_COMMIT => {
                let text = std::str::from_utf8(req)
                    .map_err(|_| "OP_EMIT_BEFORE_COMMIT payload must be UTF-8".to_owned())?;
                if !text.is_empty() {
                    pre_commit_outputs.push(text.to_owned());
                }
                Ok(Vec::new())
            }
            OP_ATTR_VALUE_ENTITIES_FROM => {
                if req.len() != 69 && req.len() != 117 {
                    return Err(
                        "OP_ATTR_VALUE_ENTITIES_FROM requires 69 bytes (unbounded) or 117 bytes (with cursor)"
                            .into(),
                    );
                }
                let role = read_id16(req, 0)?;
                let attribute = read_id16(req, 16)?;
                let mut from = [0u8; 32];
                from.copy_from_slice(&req[32..64]);
                let limit = (u32::from_le_bytes(req[64..68].try_into().unwrap()) as usize)
                    .min(16_384);
                let after = match req[68] {
                    0 => {
                        if req.len() != 69 {
                            return Err("OP_ATTR_VALUE_ENTITIES_FROM has_after=0 requires 69 bytes".into());
                        }
                        None
                    }
                    1 => {
                        if req.len() != 117 {
                            return Err("OP_ATTR_VALUE_ENTITIES_FROM has_after=1 requires 117 bytes".into());
                        }
                        let mut val = [0u8; 32];
                        val.copy_from_slice(&req[69..101]);
                        let ent = read_id16(req, 101)?;
                        Some((val, ent))
                    }
                    other => {
                        return Err(format!(
                            "OP_ATTR_VALUE_ENTITIES_FROM invalid has_after byte {other}"
                        ));
                    }
                };
                let view = frozen
                    .roles
                    .get(&role)
                    .ok_or_else(|| format!("role {role:x} not admitted"))?;
                queried_roles.insert(role);
                let mut rows: Vec<([u8; 32], Id)> = Vec::new();
                if limit > 0 {
                    for (raw_val, ent) in view
                        .facts
                        .iter_attribute_value_entities_from(&attribute, &from)
                    {
                        if let Some((av, ae)) = after
                            && (raw_val, ent) <= (av, ae)
                        {
                            continue;
                        }
                        projected_blobs.insert(raw_val);
                        rows.push((raw_val, ent));
                        if rows.len() >= limit {
                            break;
                        }
                    }
                }
                let mut resp = Vec::with_capacity(4 + rows.len() * 48);
                resp.extend_from_slice(&(rows.len() as u32).to_le_bytes());
                for (raw_val, ent) in rows {
                    resp.extend_from_slice(&raw_val);
                    resp.extend_from_slice(&ent[..]);
                }
                Ok(resp)
            }
            OP_NODE_AUTHOR_KEY => {
                if !req.is_empty() {
                    return Err("OP_NODE_AUTHOR_KEY takes no payload".into());
                }
                let author = host.node_author().map_err(|e| format!("{e:#}"))?;
                Ok(encode_node_author(author).to_vec())
            }
            other => Err(format!("unknown ABI v2 host op {other}")),
        });

    let unread_notes_for = |roles: &BTreeSet<Id>| -> Vec<String> {
        let mut out_notes = Vec::new();
        for &role in roles {
            if let Some(view) = frozen.roles.get(&role)
                && let Some(note) = unread_foundations_note(&format!("role {role:X}"), &view.unread)
            {
                out_notes.push(note);
            }
        }
        out_notes
    };

    let output_bytes = match output_bytes {
        Ok(bytes) => bytes,
        Err(error) => {
            let unread = unread_notes_for(&queried_roles);
            return Err(with_unread_notes(anyhow!("{error}"), &unread));
        }
    };

    let rendered = String::from_utf8(output_bytes)
        .context("HostBytes faculty returned non-UTF-8 output")?;

    // Surface unread-foundation lag notes strictly for roles queried or written by this call.
    // Search readers receive both residuals explicitly and render them
    // together in their own output format. Errors and writes keep host notes.
    let mut observed_roles = queried_roles;
    observed_roles.retain(|role| !search_roles.contains(role));
    for (role, _) in &staged_writes {
        observed_roles.insert(*role);
    }
    notes.extend(unread_notes_for(&observed_roles));

    // 3. Publish staged writes in exact first-staged role order (attaching only
    //    the staged blobs referenced by each role's facts). Guests that opt into
    //    `OP_EMIT_BEFORE_COMMIT` (such as cursor-advancing replays) emit output
    //    first so a rejected `Out` (e.g. response budget exceeded) leaves every
    //    staged role uncommitted.
    if !pre_commit_outputs.is_empty() {
        if !notes.is_empty() {
            out.notes(&notes)?;
        }
        for chunk in pre_commit_outputs {
            out.text(chunk)?;
        }
        for (role, fragment) in finalize_staged_writes(staged_writes, &mut staged_blobs) {
            host.commit_role_fragment(role, fragment)?;
        }
        if !rendered.is_empty() {
            out.text(rendered)?;
        }
    } else {
        for (role, fragment) in finalize_staged_writes(staged_writes, &mut staged_blobs) {
            host.commit_role_fragment(role, fragment)?;
        }
        if !notes.is_empty() {
            out.notes(&notes)?;
        }
        if !rendered.is_empty() {
            out.text(rendered)?;
        }
    }
    Ok(())
}

fn stage_role_fragment(staged_writes: &mut Vec<(Id, Fragment)>, role: Id, addition: Fragment) {
    if let Some((_, existing)) = staged_writes.iter_mut().find(|(r, _)| *r == role) {
        *existing += addition;
    } else {
        staged_writes.push((role, addition));
    }
}

fn finalize_staged_writes(
    staged_writes: Vec<(Id, Fragment)>,
    staged_blobs: &mut Fragment,
) -> Vec<(Id, Fragment)> {
    if staged_blobs.blobs().is_empty() || staged_writes.is_empty() {
        return staged_writes;
    }
    let blobs_snap = staged_blobs.blobs_mut().snapshot().unwrap();
    staged_writes
        .into_iter()
        .map(|(role, mut fragment)| {
            let mut referenced = BTreeSet::new();
            for trible in fragment.facts().iter() {
                referenced.insert(trible.v::<inlineencodings::R256>().raw);
            }
            for raw in referenced {
                let handle =
                    Inline::<inlineencodings::Handle<blobencodings::RawBytes>>::new(raw);
                if let Ok(bytes) = BlobStoreGet::get::<Bytes, _>(&blobs_snap, handle) {
                    fragment.put::<blobencodings::RawBytes, _>(bytes);
                }
            }
            (role, fragment)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use faculties::storage::Storage;
    use triblespace::core::blob::encodings::succinctarchive::{
        Rank9AcceleratedSuccinctArchiveBlob, SuccinctArchiveBlob,
    };
    use triblespace::core::budget::{Budget, Progress};
    use triblespace::core::collection::succinctarchive_union::{raw_to_rank9, simple_to_succinct};
    use triblespace::core::collection::{CanonicalAttachment, CollectionStoreExt, private_policy};
    use triblespace::core::repo::StorageFlush;

    use super::*;

    #[test]
    fn text_search_is_scoped_and_never_maintains_the_snapshot() -> Result<()> {
        use triblespace::core::collection::descriptor::attachment_handle_to_read;
        use triblespace::core::repo::BlobStoreMeta;
        use triblespace_search::text_bm25::{Bm25Tokenizer, TextAttributeToBm25};

        let dir = tempfile::tempdir()?;
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir)?;
        crate::init::prepare(&layout.bootstrap()).map_err(anyhow::Error::msg)?;
        let storage = Storage::shared_local(layout.default_pile(), Some(layout.default_key()));
        let role = genid().id;
        let attribute = triblespace::core::metadata::description.id();
        let mapping = TextAttributeToBm25 {
            attribute,
            tokenizer: Bm25Tokenizer::Word,
        };
        let (source, foundation) = storage.with_store(|store, signer, _| {
            let source = store.collection("texts", private_policy(signer.verifying_key()))?;
            let row = entity! { triblespace::core::metadata::description: "orchid" };
            let commit = store.commit(source, signer, row)?;
            Ok((source, commit.data().raw))
        })?;
        let host = ScopedWorkspaceHost {
            workspace_id: genid().id,
            allowed_roles: BTreeSet::from([role]),
            allowed_write_roles: BTreeSet::new(),
            scoped_storage: storage
                .clone()
                .with_collections(BTreeMap::from([(role, source.handle())])),
        };
        let before = freeze_invocation(&host)?;
        let mut req = role[..].to_vec();
        req.extend_from_slice(&attribute[..]);
        assert!(before.text_search(role, &req).is_err());
        req.extend_from_slice(b"\0orchid");
        assert!(before.text_search(genid().id, &req).is_err());
        let absent = before.text_search(role, &req)?;
        assert_eq!(&absent[..2], &[0, 0]);
        assert_eq!(&absent[10..42], &foundation);
        assert_eq!(&absent[50..], &foundation);
        let handle = attachment_handle_to_read(source.handle(), &mapping);
        storage.with_store(|store, signer, runtime| {
            assert!(store.snapshot()?.metadata(handle)?.is_none());
            let target = store.attach(source, mapping)?;
            runtime.block_on(store.ensure_attached(target, signer))?;
            Ok(())
        })?;
        assert_eq!(before.text_search(role, &req)?, absent);
        let indexed = freeze_invocation(&host)?.text_search(role, &req)?;
        assert_eq!(&indexed[..2], &[1, 0]);
        assert_eq!(&indexed[10..42], &foundation);
        assert_eq!(&indexed[42..50], &0u64.to_le_bytes());
        assert_eq!(indexed.len(), 50 + 36);

        // A Word descriptor cannot answer a Code query on the same attribute.
        let code = |query: &str| {
            let mut request = req[..32].to_vec();
            request.push(2);
            request.extend_from_slice(query.as_bytes());
            request
        };
        let word_only = freeze_invocation(&host)?;
        assert_eq!(word_only.text_search(role, &code("orchid"))?, absent);
        let late = storage.with_store(|store, signer, runtime| {
            let target = store.attach(
                source,
                TextAttributeToBm25 {
                    attribute,
                    tokenizer: Bm25Tokenizer::Code,
                },
            )?;
            runtime.block_on(store.ensure_attached(target, signer))?;
            let row = entity! { triblespace::core::metadata::description: "late" };
            Ok(store.commit(source, signer, row)?.data().raw)
        })?;
        let lagging = freeze_invocation(&host)?;
        let empty = lagging.text_search(role, &code("+++"))?;
        assert_eq!(&empty[..2], &[1, 0]); // present, never unrestricted
        assert_eq!(&empty[2..10], &2u64.to_le_bytes());
        assert_eq!(&empty[74..82], &1u64.to_le_bytes());
        assert_eq!(&empty[82..], &late);
        assert_eq!(lagging.text_search(role, &code("late"))?, empty);
        let hit = lagging.text_search(role, &code("orchid"))?;
        assert_eq!(&hit[..empty.len()], &empty);
        assert_eq!(hit.len(), empty.len() + 36);
        for spelling in ["rareOrchid", "rare_orchid"] {
            assert_eq!(lagging.text_search(role, &code(spelling))?, hit);
        }
        Ok(())
    }

    #[test]
    fn freeze_invocation_visibility_is_monotonic_across_zero_partial_and_full_rank9_cover() {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        let _signer = crate::init::prepare(&layout.bootstrap()).unwrap();

        let storage = Storage::shared_local(layout.default_pile(), Some(layout.default_key()));
        let role = genid().id;
        let col = storage
            .with_store(|store, signer, _| {
                let col = store
                    .collection(
                        "monotonic-visibility",
                        private_policy(signer.verifying_key()),
                    )
                    .map_err(|e| anyhow!("{e:?}"))?;
                store
                    .commit(
                        col,
                        signer,
                        entity! { triblespace::core::metadata::description: "row-one" },
                    )
                    .map_err(|e| anyhow!("{e:?}"))?;
                store
                    .commit(
                        col,
                        signer,
                        entity! { triblespace::core::metadata::description: "row-two" },
                    )
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(col)
            })
            .unwrap();

        let mut routes = BTreeMap::new();
        routes.insert(role, col.handle());
        let host = ScopedWorkspaceHost {
            workspace_id: genid().id,
            allowed_roles: BTreeSet::from([role]),
            allowed_write_roles: BTreeSet::new(),
            scoped_storage: storage.clone().with_collections(routes),
        };

        let count_visible = || -> (usize, usize) {
            let frozen = freeze_invocation(&host).unwrap();
            let view = &frozen.roles[&role];
            let desc_inline: Inline<inlineencodings::GenId> =
                triblespace::core::metadata::description.id().to_inline();
            let a = Term::Const(desc_inline);
            let mut buf = ProposalBuffer::new();
            view.facts
                .pattern(
                    Term::Var(Variable::<inlineencodings::GenId>::new(0)),
                    a,
                    Term::Var(Variable::<inlineencodings::R256>::new(1)),
                )
                .propose(0, &Frontier::default(), &mut buf);
            (buf.live_values(0).count(), view.unread.len())
        };

        // 0/2: no stored Rank9 index yet -> 0 visible facts, 2 unread foundations (and freeze_invocation attaches nothing).
        assert_eq!(count_visible(), (0, 2));

        // Attach Succinct + Rank9 and advance exactly 1/2 foundation.
        let (succinct, rank9) = storage
            .with_store(|store, signer, runtime| {
                let succinct = store
                    .attach(col, simple_to_succinct())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let rank9 = store
                    .attach(col, raw_to_rank9(succinct))
                    .map_err(|e| anyhow!("{e:?}"))?;
                let zero = Budget::Time(Duration::ZERO);
                let (_, s_prog) = runtime
                    .block_on(store.ensure_attached_limited_with::<CanonicalAttachment<SuccinctArchiveBlob>>(
                        succinct, signer, zero,
                    ))
                    .map_err(|e| anyhow!("{e:?}"))?;
                assert_eq!(s_prog, Progress::Partial);
                let (_, r_prog) = runtime
                    .block_on(store.ensure_attached_limited_with::<CanonicalAttachment<Rank9AcceleratedSuccinctArchiveBlob>>(
                        rank9, signer, zero,
                    ))
                    .map_err(|e| anyhow!("{e:?}"))?;
                // Rank9 sees only the 1/2 Succinct attachment built so far, so its step completes
                // at 1/2 source coverage.
                assert_eq!(r_prog, Progress::Complete);
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok((succinct, rank9))
            })
            .unwrap();
        assert_eq!(count_visible(), (1, 1));

        // Advance the remaining 2/2 foundation -> 2 visible facts (monotonic 0 -> 1 -> 2).
        storage
            .with_store(|store, signer, runtime| {
                let zero = Budget::Time(Duration::ZERO);
                let (_, s_prog) = runtime
                    .block_on(store.ensure_attached_limited_with::<CanonicalAttachment<SuccinctArchiveBlob>>(
                        succinct, signer, zero,
                    ))
                    .map_err(|e| anyhow!("{e:?}"))?;
                assert_eq!(s_prog, Progress::Complete);
                let (_, r_prog) = runtime
                    .block_on(store.ensure_attached_limited_with::<CanonicalAttachment<Rank9AcceleratedSuccinctArchiveBlob>>(
                        rank9, signer, zero,
                    ))
                    .map_err(|e| anyhow!("{e:?}"))?;
                assert_eq!(r_prog, Progress::Complete);
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(())
            })
            .unwrap();
        assert_eq!(count_visible(), (2, 0));
    }

    #[test]
    fn resolve_lww_from_facts_matches_attached_lww_index_and_handles_ties_and_conflicts() {
        use triblespace::core::blob::encodings::succinctarchive::SuccinctArchive;

        let id_attr = genid().id;
        let ord_attr = genid().id;
        let reg_a = genid().id;
        let reg_b = genid().id;
        let s1 = Id::new([1; 16]).unwrap();
        let s2 = Id::new([2; 16]).unwrap();
        let s3 = Id::new([3; 16]).unwrap();
        let s4 = Id::new([4; 16]).unwrap();
        let incomplete = Id::new([5; 16]).unwrap();

        let mut set = TribleSet::new();
        let insert_id = |set: &mut TribleSet, e: Id, a: Id, v: Id| {
            let inline: Inline<inlineencodings::GenId> = v.to_inline();
            set.insert(&Trible::force(&e, &a, &inline));
        };
        let insert_key = |set: &mut TribleSet, e: Id, a: Id, k: [u8; 32]| {
            set.insert(&Trible::force(
                &e,
                &a,
                &Inline::<inlineencodings::R256>::new(k),
            ));
        };
        // reg_a: s1 (key 1) loses to s2 (key 2).
        insert_id(&mut set, s1, id_attr, reg_a);
        insert_key(&mut set, s1, ord_attr, [1; 32]);
        insert_id(&mut set, s2, id_attr, reg_a);
        insert_key(&mut set, s2, ord_attr, [2; 32]);
        // reg_b: s3 and s4 tie on key 5; greater state id (s4) wins.
        insert_id(&mut set, s3, id_attr, reg_b);
        insert_key(&mut set, s3, ord_attr, [5; 32]);
        insert_id(&mut set, s4, id_attr, reg_b);
        insert_key(&mut set, s4, ord_attr, [5; 32]);
        // Incomplete state (missing order key) is ignored.
        insert_id(&mut set, incomplete, id_attr, reg_a);

        let facts = FactArchive::new(vec![SuccinctArchive::from(&set)]);
        let winners = resolve_lww_from_facts(&facts, id_attr, ord_attr).unwrap();
        let expected: BTreeSet<[u8; 32]> = [s2, s4]
            .into_iter()
            .map(|id| {
                let inline: Inline<inlineencodings::GenId> = id.to_inline();
                inline.raw
            })
            .collect();
        assert_eq!(winners, expected);

        // Conflicting order value on a complete state returns an error.
        insert_key(&mut set, s2, ord_attr, [9; 32]);
        let bad_facts = FactArchive::new(vec![SuccinctArchive::from(&set)]);
        let err = resolve_lww_from_facts(&bad_facts, id_attr, ord_attr).unwrap_err();
        assert!(err.contains("distinct LWW order values"), "{err}");
    }

    #[test]
    fn freeze_invocation_skips_stale_attached_lww_register_for_facts_fallback() -> Result<()> {
        use triblespace::core::metadata;
        use triblespace::prelude::{IntoInline, TryToInline};
        let dir = tempfile::tempdir()?;
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir)?;
        crate::init::prepare(&layout.bootstrap()).map_err(|e| anyhow!("{e}"))?;
        let storage = faculties::storage::Storage::shared_local(
            layout.default_pile(),
            Some(layout.default_key()),
        );
        let role = triblespace::prelude::genid().id;
        let reg_id = triblespace::prelude::genid().id;
        let ep1 = hifitime::Epoch::from_tai_seconds(4_000_000_000.0);
        let p1: Inline<inlineencodings::NsTAIInterval> = (ep1, ep1).try_to_inline().unwrap();
        let frag1 = triblespace::macros::entity! {
            metadata::tag: &reg_id,
            metadata::created_at: p1,
        };
        let old_winner = frag1.root().unwrap();

        let (source, lww_col, succinct, rank9) = storage.with_store(|store, signer, runtime| {
            let source: Collection<blobencodings::SimpleArchive> = store
                .collection("lww-stale-test", private_policy(signer.verifying_key()))
                .map_err(|e| anyhow!("{e:?}"))?;
            store
                .commit(source, signer, frag1)
                .map_err(|e| anyhow!("{e:?}"))?;
            let (succinct, rank9) = faculties::storage::attach_fact_indexes(store, source)?;
            let lww_col = store
                .attach(
                    source,
                    triblespace::core::collection::lww_register::register_coordinates(
                        metadata::tag.id(),
                        metadata::created_at.id(),
                    ),
                )
                .map_err(|e| anyhow!("{e:?}"))?;
            runtime.block_on(faculties::storage::seed_attached(store, succinct, signer))?;
            runtime.block_on(faculties::storage::seed_attached(store, rank9, signer))?;
            runtime.block_on(faculties::storage::seed_attached(store, lww_col, signer))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((source, lww_col, succinct, rank9))
        })?;
        let scoped = storage
            .clone()
            .with_collections(BTreeMap::from([(role, source.into())]));
        let host = ScopedWorkspaceHost {
            workspace_id: triblespace::prelude::genid().id,
            allowed_roles: BTreeSet::from([role]),
            allowed_write_roles: BTreeSet::new(),
            scoped_storage: scoped.clone(),
        };

        // 1. Positive control: when LWW register covers source completely, it IS cached.
        let frozen_fresh = freeze_invocation(&host)?;
        let view_fresh = frozen_fresh.roles.get(&role).expect("role frozen");
        assert!(view_fresh.unread.is_empty());
        let cached = view_fresh
            .register(metadata::tag.id(), metadata::created_at.id())
            .map_err(|e| anyhow!("{e}"))?
            .expect("fresh register");
        assert_eq!(cached.winner(reg_id), Some(old_winner));

        // 2. Commit a newer winner and advance ONLY Succinct + Rank9 (NOT lww_col),
        //    so lww_col stays registered in attached_to() with 1 unread foundation.
        let ep2 = hifitime::Epoch::from_tai_seconds(4_000_000_010.0);
        let p2: Inline<inlineencodings::NsTAIInterval> = (ep2, ep2).try_to_inline().unwrap();
        let frag2 = triblespace::macros::entity! {
            metadata::tag: &reg_id,
            metadata::created_at: p2,
        };
        let new_winner = frag2.root().unwrap();
        storage.with_store(|store, signer, runtime| {
            store
                .commit(source, signer, frag2)
                .map_err(|e| anyhow!("{e:?}"))?;
            runtime
                .block_on(store.maintain_attached(succinct, signer))
                .map_err(|e| anyhow!("{e:?}"))?;
            runtime
                .block_on(store.maintain_attached(rank9, signer))
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok(())
        })?;

        // 3. Non-vacuous check: lww_col is still discovered in attached_to() with residual == 1,
        //    yet freeze_invocation refuses to cache it and facts fallback recovers new_winner!
        let frozen_stale = freeze_invocation(&host)?;
        assert!(
            attached_to(&frozen_stale.snapshot, source.handle())?
                .iter()
                .any(|att| att.handle == lww_col.handle()),
            "witness: lww_col must still be discovered by attached_to()"
        );
        assert_eq!(
            frozen_stale.snapshot.attached(lww_col)?.residual().len(),
            1,
            "witness: lww_col must lag by exactly 1 foundation"
        );
        let view_stale = frozen_stale.roles.get(&role).expect("role frozen");
        assert!(
            view_stale.unread.is_empty(),
            "Rank9 covers both foundations"
        );
        assert!(
            !view_stale
                .lww_registers
                .contains_key(&(metadata::tag.id(), metadata::created_at.id())),
            "stale attached LWW register must not be cached in FrozenRoleView"
        );
        let fallback = resolve_lww_from_facts(
            &view_stale.facts,
            metadata::tag.id(),
            metadata::created_at.id(),
        )
        .map_err(|e| anyhow!("{e}"))?;
        let new_inline: Inline<inlineencodings::GenId> = new_winner.to_inline();
        let old_inline: Inline<inlineencodings::GenId> = old_winner.to_inline();
        assert!(
            fallback.contains(&new_inline.raw),
            "fallback must return newer winner"
        );
        assert!(
            !fallback.contains(&old_inline.raw),
            "fallback must not return superseded winner"
        );

        // A complete, conflicting legacy register must fail only when requested.
        let conflict = triblespace::macros::entity! {
            metadata::tag*: [reg_id, *triblespace::prelude::genid()],
            metadata::created_at: p2,
        };
        scoped.with_authored(|writer, _| {
            writer.commit(source, conflict)?;
            writer.ensure_downstream(source)?;
            Ok(())
        })?;
        let frozen = freeze_invocation(&host)?;
        let view = &frozen.roles[&role];
        assert!(view.unread.is_empty());
        let err = view
            .register(metadata::tag.id(), metadata::created_at.id())
            .unwrap_err();
        assert!(err.contains("distinct LWW register identities"), "{err}");
        Ok(())
    }
    #[test]
    fn walk_arg_value_and_object_traverse_arrays_of_objects() {
        let json_val = serde_json::json!({
            "rules": [
                {"crate": "serde_json", "allow": ["src/import"], "transitive": false},
                null,
                "not-an-object"
            ],
            "scalar": 42
        });
        let root = json_val.as_object().unwrap();

        // Array itself is reachable via walk_arg_value and rejected by walk_arg_object.
        let arr = walk_arg_value(root, &["rules"]).unwrap().unwrap();
        assert_eq!(arr.as_array().unwrap().len(), 3);
        assert!(walk_arg_object(root, &["rules"]).is_err());

        // Element 0 is an object whose nested fields decode cleanly.
        let obj0 = walk_arg_object(root, &["rules", "0"]).unwrap().unwrap();
        assert_eq!(obj0.len(), 3);
        assert_eq!(
            walk_arg_value(root, &["rules", "0", "crate"]).unwrap().unwrap().as_str(),
            Some("serde_json")
        );
        assert_eq!(
            walk_arg_value(root, &["rules", "0", "transitive"]).unwrap().unwrap().as_bool(),
            Some(false)
        );
        assert_eq!(
            walk_arg_value(root, &["rules", "0", "allow", "0"]).unwrap().unwrap().as_str(),
            Some("src/import")
        );

        // Element 1 is null -> None; out-of-bounds -> None.
        assert!(walk_arg_object(root, &["rules", "1"]).unwrap().is_none());
        assert!(walk_arg_value(root, &["rules", "9"]).unwrap().is_none());

        // Element 2 is string -> walk_arg_object errors; bad index -> errors; scalar traversal -> errors.
        assert!(walk_arg_object(root, &["rules", "2"]).is_err());
        assert!(walk_arg_value(root, &["rules", "abc"]).is_err());
        assert!(walk_arg_value(root, &["scalar", "0"]).is_err());
    }
    #[test]
    fn ordered_multi_role_staging_preserves_order_and_isolates_blobs_per_role() {
        let role_journal = genid().id;
        let role_comb = genid().id;

        let mut staged_blobs = Fragment::empty();
        let h_journal = staged_blobs.put::<blobencodings::RawBytes, _>(b"journal-text".to_vec());
        let h_comb = staged_blobs.put::<blobencodings::RawBytes, _>(b"comb-cursor".to_vec());
        let _h_unused = staged_blobs.put::<blobencodings::RawBytes, _>(b"orphan-blob".to_vec());

        let e_j = genid().id;
        let e_c = genid().id;
        let attr = triblespace::core::metadata::description.id();

        let mut j_facts = TribleSet::new();
        j_facts.insert(&Trible::force(
            &e_j,
            &attr,
            &Inline::<inlineencodings::R256>::new(h_journal.raw),
        ));
        let mut c_facts = TribleSet::new();
        c_facts.insert(&Trible::force(
            &e_c,
            &attr,
            &Inline::<inlineencodings::R256>::new(h_comb.raw),
        ));

        let mut writes = Vec::new();
        stage_role_fragment(&mut writes, role_journal, Fragment::rooted(e_j, j_facts));
        stage_role_fragment(&mut writes, role_comb, Fragment::rooted(e_c, c_facts));
        // Staging a second fragment on the first role keeps first-staged role order.
        let e_j2 = genid().id;
        let mut j_facts2 = TribleSet::new();
        j_facts2.insert(&Trible::force(
            &e_j2,
            &attr,
            &Inline::<inlineencodings::R256>::new(h_journal.raw),
        ));
        stage_role_fragment(&mut writes, role_journal, Fragment::rooted(e_j2, j_facts2));

        let mut finalized = finalize_staged_writes(writes, &mut staged_blobs);
        assert_eq!(finalized.len(), 2);
        assert_eq!(finalized[0].0, role_journal);
        assert_eq!(finalized[1].0, role_comb);

        let j_snap = finalized[0].1.blobs_mut().snapshot().unwrap();
        assert!(BlobStoreGet::get::<Bytes, _>(&j_snap, h_journal).is_ok());
        assert!(BlobStoreGet::get::<Bytes, _>(&j_snap, h_comb).is_err());
        assert!(BlobStoreGet::get::<Bytes, _>(&j_snap, _h_unused).is_err());

        let c_snap = finalized[1].1.blobs_mut().snapshot().unwrap();
        assert!(BlobStoreGet::get::<Bytes, _>(&c_snap, h_comb).is_ok());
        assert!(BlobStoreGet::get::<Bytes, _>(&c_snap, h_journal).is_err());
        assert!(BlobStoreGet::get::<Bytes, _>(&c_snap, _h_unused).is_err());
    }

    #[test]
    fn encode_node_author_distinguishes_legacy_and_keyed_identities() {
        let vk = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]).verifying_key();
        let legacy = encode_node_author(faculties::storage::Author::Legacy(vk));
        assert_eq!(legacy[0], 0);
        assert_eq!(&legacy[1..33], vk.as_bytes());

        let principal = triblespace::core::capability::keyed::Principal::new([0xABu8; 32]);
        let keyed = encode_node_author(faculties::storage::Author::Keyed(principal));
        assert_eq!(keyed[0], 1);
        assert_eq!(&keyed[1..33], &[0xABu8; 32]);
    }
}
