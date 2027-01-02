//! The host of a native faculty guest, as TribleSpace sources and staged writes.
//!
//! A guest reads through three adapters over the ABI v2 host operations
//! (`erlkonig-core`, `loaded_faculty/host_abi.rs`): [`HostFacts`] is a
//! [`TriblePattern`], [`HostRegister`] answers `has`, and [`HostTexts`] is a
//! [`BlobStoreGet`]. Writes stage into a single role through [`Host::put_blob`],
//! [`Host::put`], [`Host::stage_intrinsic`], [`Host::stage_rooted`], and
//! [`Host::stage_fragment`]; the host checks `write_roles` and collection WRITE
//! admission, and commits atomically only when the guest returns `Ok`. The
//! query engine is TribleSpace's own, so code written against those traits runs
//! unchanged in the host and in a guest.
//!
//! # A failed host call
//!
//! A constraint cannot return an error. An adapter that proposed nothing after
//! a failed call would turn the failure into an answer: "no goals". So [`Host`]
//! keeps the first error and makes no further calls, the adapters finish the
//! query quickly on empty answers, and [`Host::run`] returns that error in
//! place of whatever the code produced from them: text, an error of its own, or
//! a panic.

pub mod abi;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{c_int, c_void};
use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::thread::ThreadId;

use anybytes::Bytes;
use triblespace::core::blob::{Blob, BlobEncoding, IntoBlob, TryFromBlob};
use triblespace::core::id::Id;
use triblespace::core::inline::encodings::genid::GenId;
use triblespace::core::inline::encodings::hash::Handle;
use triblespace::core::inline::encodings::UnknownInline;
use triblespace::core::inline::{Inline, InlineEncoding, RawInline};
use triblespace::core::query::{
    Binding, Candidates, Constraint, ContainsConstraint, Frontier, ProposalBuffer, RawTerm, Term,
    TriblePattern, Variable, VariableId, VariableSet,
};
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::core::trible::Fragment;
use triblespace::prelude::{blobencodings::RawBytes, inlineencodings::NsTAIInterval};

pub type HostOpCb =
    unsafe extern "C" fn(*mut c_void, u32, *const u8, usize, *mut *mut u8, *mut usize) -> c_int;
pub type HostFreeCb = unsafe extern "C" fn(*mut u8);

const OP_PATTERN_ESTIMATE: u32 = 1;
const OP_PATTERN_PROPOSE: u32 = 2;
const OP_PATTERN_CONFIRM: u32 = 3;
const OP_LWW_ESTIMATE: u32 = 4;
const OP_LWW_PROPOSE: u32 = 5;
const OP_LWW_CONFIRM: u32 = 6;
const OP_GET_BLOB: u32 = 7;
const OP_PUT_BLOB: u32 = 8;
const OP_STAGE_INTRINSIC: u32 = 9;
const OP_STAGE_ROOTED: u32 = 10;
const OP_NOW_TAI: u32 = 11;
const OP_FRESH_ID: u32 = 12;
const OP_ROLE_PRESENT: u32 = 13;
const OP_ARG_GET: u32 = 14;
const OP_EMIT_NOTE: u32 = 15;
const OP_PATTERN_SATISFIED: u32 = 16;
const OP_ARG_KEYS: u32 = 17;
const OP_ROLE_COLLECTION: u32 = 18;
const OP_ARG_KEYS_PATH: u32 = 19;
const OP_ARG_GET_PATH: u32 = 20;
const OP_REQUIRE_COMPLETE: u32 = 21;
const OP_TRY_GET_BLOB: u32 = 22;
const OP_DOMAIN_IN_RANGE: u32 = 23;
const OP_ATTR_VALUE_ENTITIES_REV: u32 = 24;
const OP_ARG_LEN_PATH: u32 = 25;
const OP_EMIT_BEFORE_COMMIT: u32 = 26;
const OP_ATTR_VALUE_ENTITIES_FROM: u32 = 27;
const OP_NODE_AUTHOR_KEY: u32 = 28;
const OP_TEXT_SEARCH: u32 = 29;
// First u32 of trible genid 3DC7D014EA89CAE59939B85B0F2332E4.
const OP_VIEW_FILE: u32 = 0x3DC7_D014;

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum TextSearchMode {
    Word = 0,
    Trigram = 1,
    Code = 2,
}

/// Stored coverage only. Report both residuals, even on an empty answer.
/// Trigram hits are candidates with zero score, requiring a substring check.
pub struct TextSearchOutcome {
    pub attached_present: bool,
    /// No usable trigrams: check all eligible bodies, even without an index.
    pub unrestricted: bool,
    pub fact_residual: Vec<RawInline>,
    pub residual_foundations: Vec<RawInline>,
    pub hits: Vec<(RawInline, f32)>,
}

impl TextSearchOutcome {
    pub fn notes(&self, label: &str) -> Vec<String> {
        let mut notes = Vec::new();
        for (name, missing) in [
            (label.to_owned(), &self.fact_residual),
            (
                format!("the {label} search index"),
                &self.residual_foundations,
            ),
        ] {
            if missing.is_empty() {
                continue;
            }
            let count = missing.len();
            let mut note = format!("{count} foundation(s) of {name} could not be loaded, so this answer omits whatever they hold: ");
            use std::fmt::Write;
            for (i, handle) in missing.iter().take(8).enumerate() {
                if i > 0 {
                    note.push_str(", ");
                }
                for byte in handle {
                    write!(note, "{byte:02x}").unwrap();
                }
            }
            if count > 8 {
                write!(note, " (+{} more)", count - 8).unwrap();
            }
            notes.push(note);
        }
        notes
    }
}

/// The calling node's public author identity, matching
/// `faculties::storage::Storage::node_key()?.author()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeAuthor {
    /// Legacy 32-byte Ed25519 verifying key bytes.
    Legacy([u8; 32]),
    /// Keyed 32-byte ML-DSA-44 `SigningPublicKey` blob handle bytes.
    Keyed([u8; 32]),
}

fn decode_node_author(bytes: &[u8]) -> Result<NodeAuthor, String> {
    if bytes.len() != 33 {
        return Err(format!(
            "OP_NODE_AUTHOR_KEY returned {} bytes, expected 33",
            bytes.len()
        ));
    }
    let mut raw = [0u8; 32];
    raw.copy_from_slice(&bytes[1..33]);
    match bytes[0] {
        0 => Ok(NodeAuthor::Legacy(raw)),
        1 => Ok(NodeAuthor::Keyed(raw)),
        other => Err(format!("OP_NODE_AUTHOR_KEY invalid kind byte {other}")),
    }
}

/// One call's host. Valid until the guest entry point that received it returns.
pub struct Host {
    op: HostOpCb,
    free: HostFreeCb,
    ctx: *mut c_void,
    thread: ThreadId,
    failed: Cell<bool>,
    error: RefCell<Option<String>>,
    off_thread: std::sync::atomic::AtomicBool,
}

// SAFETY: `TriblePattern::PatternConstraint` must be `Send + Sync`, but the
// guest contract allows host calls only on the entering thread. Every access
// to the cells and to `ctx` is behind `on_entering_thread`, which refuses any
// other thread; `off_thread` is the only field such a thread touches.
unsafe impl Send for Host {}
unsafe impl Sync for Host {}

impl Host {
    /// # Safety
    /// `op`, `free` and `ctx` are the ones one `_call_host` received, and the
    /// value does not outlive that call.
    pub unsafe fn new(op: HostOpCb, free: HostFreeCb, ctx: *mut c_void) -> Self {
        Self {
            op,
            free,
            ctx,
            thread: std::thread::current().id(),
            failed: Cell::new(false),
            error: RefCell::new(None),
            off_thread: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Run a faculty. A failed host call wins over everything `body` made of it.
    pub fn run(&self, body: impl FnOnce(&Host) -> Result<String, String>) -> Outcome {
        let result = catch_unwind(AssertUnwindSafe(|| body(self)));
        if let Some(error) = self.error.borrow_mut().take() {
            return Outcome::Error(error);
        }
        if self.off_thread.load(std::sync::atomic::Ordering::Acquire) {
            return Outcome::Error(
                "the guest read its host from a thread other than the one that entered it"
                    .to_owned(),
            );
        }
        match result {
            Ok(Ok(text)) => Outcome::Text(text),
            Ok(Err(error)) => Outcome::Error(error),
            Err(_) => Outcome::Panic,
        }
    }

    fn on_entering_thread(&self) -> bool {
        if std::thread::current().id() == self.thread {
            return true;
        }
        self.off_thread
            .store(true, std::sync::atomic::Ordering::Release);
        false
    }

    /// Keep `error` if it is the first, and stop calling the host.
    fn fail(&self, error: String) {
        if !self.failed.replace(true) {
            *self.error.borrow_mut() = Some(error);
        }
    }

    /// The first recorded host failure, for methods that return `Result`.
    fn host_error(&self) -> String {
        self.error
            .borrow()
            .clone()
            .unwrap_or_else(|| "host call failed".to_owned())
    }

    /// One host operation. `None` after any failure, this one included.
    fn call(&self, op: u32, request: &[u8]) -> Option<Vec<u8>> {
        if !self.on_entering_thread() || self.failed.get() {
            return None;
        }
        let mut response: *mut u8 = std::ptr::null_mut();
        let mut len = 0usize;
        // SAFETY: `new`'s contract, on the entering thread, and not reentrant:
        // the host never calls back into the guest.
        let code = unsafe {
            (self.op)(
                self.ctx,
                op,
                request.as_ptr(),
                request.len(),
                &mut response,
                &mut len,
            )
        };
        let bytes = if response.is_null() {
            Vec::new()
        } else {
            // SAFETY: the host returned `len` bytes the guest owns until freed.
            let bytes = unsafe { std::slice::from_raw_parts(response, len) }.to_vec();
            unsafe { (self.free)(response) };
            bytes
        };
        if code == 0 {
            return Some(bytes);
        }
        self.fail(format!(
            "host operation {op} failed ({code}): {}",
            String::from_utf8_lossy(&bytes)
        ));
        None
    }

    /// `decode` the response to `op`; one that does not decode is a failure.
    fn ask<T>(
        &self,
        op: u32,
        request: &[u8],
        decode: impl FnOnce(&mut Reader<'_>) -> Option<T>,
    ) -> Option<T> {
        let response = self.call(op, request)?;
        let mut reader = Reader(&response);
        match decode(&mut reader) {
            Some(value) if reader.0.is_empty() => Some(value),
            _ => {
                self.fail(format!(
                    "host operation {op} answered {} bytes this guest cannot read",
                    response.len()
                ));
                None
            }
        }
    }

    pub fn text_search(
        &self,
        role: Id,
        attribute: Id,
        mode: TextSearchMode,
        query: &str,
    ) -> Result<TextSearchOutcome, String> {
        let mut req = role[..].to_vec();
        req.extend_from_slice(&attribute[..]);
        req.push(mode as u8);
        req.extend_from_slice(query.as_bytes());
        self.ask(OP_TEXT_SEARCH, &req, |r| {
            let attached_present = r.u8()? != 0;
            let unrestricted = r.u8()? != 0;
            let mut residual = || {
                (0..r.count()?)
                    .map(|_| r.value())
                    .collect::<Option<Vec<_>>>()
            };
            let fact_residual = residual()?;
            let residual_foundations = residual()?;
            let mut hits = Vec::new();
            while !r.0.is_empty() {
                hits.push((r.value()?, f32::from_bits(r.u32()?)));
            }
            Some(TextSearchOutcome {
                attached_present,
                unrestricted,
                fact_residual,
                residual_foundations,
                hits,
            })
        })
        .ok_or_else(|| self.host_error())
    }

    /// Join the cover to eligible versions. Confirm literal candidates once
    /// per body before sorting by score and caller-defined tie key.
    pub fn search_versions<T, K: Ord>(
        &self,
        role: Id,
        attribute: Id,
        label: &str,
        versions: impl IntoIterator<Item = (RawInline, T)>,
        order: impl Fn(&T) -> K,
    ) -> Result<Vec<(T, Option<f32>)>, String> {
        let query = self.string("query")?.ok_or("missing query")?;
        if query.trim().is_empty() {
            return Err("query must be non-empty".into());
        }
        let literal = self.flag("literal")?.unwrap_or(false);
        let limit = usize::try_from(self.integer("limit")?.unwrap_or(20))
            .map_err(|_| "limit must be non-negative")?;
        let mode = if literal {
            TextSearchMode::Trigram
        } else {
            TextSearchMode::Word
        };
        let outcome = self.text_search(role, attribute, mode, &query)?;
        let mut notes = outcome.notes(label);
        notes.sort();
        for note in notes {
            self.note(&note);
        }
        let scores: BTreeMap<_, _> = outcome.hits.into_iter().collect();
        let mut eligible = BTreeMap::<_, Vec<_>>::new();
        for (handle, version) in versions {
            if outcome.unrestricted || scores.contains_key(&handle) {
                eligible.entry(handle).or_default().push(version);
            }
        }
        let needle = query.to_lowercase();
        let mut hits = Vec::new();
        for (handle, group) in eligible {
            let score = if literal {
                let bytes = self
                    .texts()
                    .try_get_raw(handle)
                    .map_err(|e| e.to_string())?
                    .ok_or("missing candidate text")?;
                let body = std::str::from_utf8(bytes.as_ref()).map_err(|e| e.to_string())?;
                if !body.to_lowercase().contains(&needle) {
                    continue;
                }
                None
            } else {
                Some(scores[&handle])
            };
            hits.extend(group.into_iter().map(|version| (version, score)));
        }
        hits.sort_by(|(a, x), (b, y)| {
            y.unwrap_or_default()
                .total_cmp(&x.unwrap_or_default())
                .then_with(|| order(a).cmp(&order(b)))
        });
        let total = hits.len();
        if limit > 0 && total > limit {
            hits.truncate(limit);
            let order = if literal { "newest" } else { "top" };
            self.note(&format!(
                "showing {order} {limit} of {total} matching {label} message version(s); pass a larger limit or limit=0 for all"
            ));
        }
        Ok(hits)
    }

    /// The facts of the collection filling `role`.
    pub fn facts(&self, role: Id) -> HostFacts<'_> {
        HostFacts { host: self, role }
    }

    /// The register over `(identity, order)` on the collection filling `role`.
    /// Uses the host's maintained LWW attachment when present, or resolves from
    /// the role's facts directly when unattached.
    pub fn register(&self, role: Id, identity: Id, order: Id) -> HostRegister<'_> {
        HostRegister {
            host: self,
            role,
            identity,
            order,
        }
    }

    /// Blobs that facts this call has read name.
    pub fn texts(&self) -> HostTexts<'_> {
        HostTexts { host: self }
    }

    /// Offer an OPEN row to the Files view. The host checks both IDs together
    /// and keeps at most 20 rows, each with a label of up to 4096 UTF-8 bytes.
    /// No row is published until the companion returns an empty success.
    pub fn view_file(&self, import: Id, root: Id, label: &str) -> Result<(), String> {
        let request = [&import[..], &root[..], label.as_bytes()].concat();
        self.call(OP_VIEW_FILE, &request)
            .map(|_| ())
            .ok_or_else(|| self.host_error())
    }

    /// Say something beside the result.
    pub fn note(&self, note: &str) {
        self.call(OP_EMIT_NOTE, note.as_bytes());
    }

    /// The host's TAI point clock frozen for this invocation.
    /// Queue a text chunk to be emitted into `Out` before committing staged
    /// role fragments, so a rejected `Out` (for example, response-budget
    /// overflow on a cursor-advancing replay) leaves every staged role
    /// uncommitted while the returned `Ok(status)` text still emits after commit.
    pub fn emit_before_commit(&self, text: &str) -> Result<(), String> {
        self.call(OP_EMIT_BEFORE_COMMIT, text.as_bytes())
            .map(|_| ())
            .ok_or_else(|| self.host_error())
    }

    /// Return the calling node's public author identity (`Legacy` Ed25519
    /// 32-byte verifying key or `Keyed` ML-DSA-44 32-byte `SigningPublicKey`
    /// blob handle), matching `faculties::storage::Storage::node_key()?.author()`.
    pub fn node_author(&self) -> Result<NodeAuthor, String> {
        let bytes = self
            .call(OP_NODE_AUTHOR_KEY, &[])
            .ok_or_else(|| self.host_error())?;
        decode_node_author(&bytes)
    }

    pub fn now_tai(&self) -> Result<Inline<NsTAIInterval>, String> {
        self.ask(OP_NOW_TAI, &[], |reader| reader.value().map(Inline::new))
            .ok_or_else(|| self.host_error())
    }

    /// One fresh non-zero entity ID minted by the host.
    pub fn fresh_id(&self) -> Result<Id, String> {
        self.ask(OP_FRESH_ID, &[], |reader| reader.id())
            .ok_or_else(|| self.host_error())
    }

    /// Whether `role` is present in this invocation's admitted host view.
    pub fn role_present(&self, role: Id) -> Result<bool, String> {
        self.ask(OP_ROLE_PRESENT, &role[..], |reader| Some(reader.u8()? != 0))
            .ok_or_else(|| self.host_error())
    }

    /// The 32-byte collection descriptor handle filling `role` in this
    /// invocation's admitted host view, or `None` if `role` is not admitted.
    pub fn role_collection(&self, role: Id) -> Result<Option<[u8; 32]>, String> {
        self.ask(OP_ROLE_COLLECTION, &role[..], |reader| {
            if reader.0.is_empty() {
                Some(None)
            } else {
                reader.value().map(Some)
            }
        })
        .ok_or_else(|| self.host_error())
    }

    /// Refuse the call unless `role` is admitted and has zero unread foundations.
    pub fn require_complete(&self, role: Id) -> Result<(), String> {
        self.ask(OP_REQUIRE_COMPLETE, &role[..], |_| Some(()))
            .ok_or_else(|| self.host_error())
    }

    /// Stage raw blob bytes for this invocation and return their 32-byte handle.
    pub fn put_blob(&self, bytes: &[u8]) -> Result<RawInline, String> {
        self.ask(OP_PUT_BLOB, bytes, |reader| reader.value())
            .ok_or_else(|| self.host_error())
    }

    /// Stage one typed blob for this invocation and return its typed handle.
    pub fn put<S, T>(&self, item: T) -> Result<Inline<Handle<S>>, String>
    where
        S: BlobEncoding,
        T: IntoBlob<S>,
        Handle<S>: InlineEncoding,
    {
        let blob = item.to_blob();
        let expected: Inline<Handle<S>> = blob.get_handle();
        let returned = self.put_blob(blob.bytes.as_ref())?;
        if returned != expected.raw {
            let error =
                "host OP_PUT_BLOB returned a handle that does not match its bytes".to_owned();
            self.fail(error.clone());
            return Err(error);
        }
        Ok(expected)
    }

    /// Stage one intrinsic entity in `role` and return its host-derived ID.
    ///
    /// The host enforces `write_roles` and single-destination-role staging, and
    /// commits atomically only if the guest returns `Ok`.
    pub fn stage_intrinsic(&self, role: Id, rows: &[(Id, RawInline)]) -> Result<Id, String> {
        let count = u32::try_from(rows.len())
            .map_err(|_| format!("too many rows ({}) for OP_STAGE_INTRINSIC", rows.len()))?;
        let mut request = Vec::with_capacity(20 + rows.len() * 48);
        request.extend_from_slice(&role[..]);
        request.extend_from_slice(&count.to_le_bytes());
        for (attr, val) in rows {
            request.extend_from_slice(&attr[..]);
            request.extend_from_slice(val);
        }
        self.ask(OP_STAGE_INTRINSIC, &request, |reader| reader.id())
            .ok_or_else(|| self.host_error())
    }

    /// Stage facts rooted at `entity` in `role`.
    ///
    /// The host enforces `write_roles` and single-destination-role staging, and
    /// commits atomically only if the guest returns `Ok`.
    pub fn stage_rooted(
        &self,
        role: Id,
        entity: Id,
        rows: &[(Id, RawInline)],
    ) -> Result<(), String> {
        let count = u32::try_from(rows.len())
            .map_err(|_| format!("too many rows ({}) for OP_STAGE_ROOTED", rows.len()))?;
        let mut request = Vec::with_capacity(36 + rows.len() * 48);
        request.extend_from_slice(&role[..]);
        request.extend_from_slice(&entity[..]);
        request.extend_from_slice(&count.to_le_bytes());
        for (attr, val) in rows {
            request.extend_from_slice(&attr[..]);
            request.extend_from_slice(val);
        }
        self.ask(OP_STAGE_ROOTED, &request, |_| Some(()))
            .ok_or_else(|| self.host_error())
    }

    /// Stage a complete TribleSpace [`Fragment`] into `role`.
    ///
    /// An empty fact set is a genuine no-op (no write ops are sent). Otherwise,
    /// every blob in `fragment.blobs()` referenced by `fragment.facts()` is
    /// staged via `OP_PUT_BLOB` before each entity's facts are staged via
    /// `OP_STAGE_ROOTED` in deterministic entity-ID order.
    pub fn stage_fragment(&self, role: Id, fragment: &Fragment) -> Result<(), String> {
        if fragment.facts().is_empty() {
            return Ok(());
        }
        let mut by_entity: BTreeMap<Id, Vec<(Id, RawInline)>> = BTreeMap::new();
        let mut handles: BTreeSet<RawInline> = BTreeSet::new();
        for trible in fragment.facts() {
            let entity = *trible.e();
            let attr = *trible.a();
            let val = trible.v::<UnknownInline>().raw;
            by_entity.entry(entity).or_default().push((attr, val));
            handles.insert(val);
        }
        if !fragment.blobs().is_empty() {
            let Ok(blobs) = fragment.blobs().clone().snapshot();
            for raw in handles {
                let handle = Inline::<Handle<RawBytes>>::new(raw);
                if let Ok(bytes) = BlobStoreGet::get::<Bytes, RawBytes>(&blobs, handle) {
                    let returned = self.put_blob(bytes.as_ref())?;
                    if returned != raw {
                        let error =
                            "host OP_PUT_BLOB returned a handle that does not match its bytes"
                                .to_owned();
                        self.fail(error.clone());
                        return Err(error);
                    }
                }
            }
        }
        for (entity, rows) in by_entity {
            self.stage_rooted(role, entity, &rows)?;
        }
        Ok(())
    }

    /// Refuse an argument this faculty does not take.
    pub fn only_arguments(&self, known: &[&str]) -> Result<(), String> {
        self.checked_argument_names(known).map(drop)
    }

    /// Keep the keys when a default applies to omission but not an explicit null.
    pub fn checked_argument_names(&self, known: &[&str]) -> Result<Vec<String>, String> {
        let names = self
            .ask(OP_ARG_KEYS, &[], |reader| {
                let count = reader.u32()?;
                (0..count)
                    .map(|_| reader.string())
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or_else(|| self.host_error())?;
        match names.iter().find(|name| !known.contains(&name.as_str())) {
            Some(name) => Err(format!("unknown argument `{name}`")),
            None => Ok(names),
        }
    }

    pub fn flag(&self, name: &str) -> Result<Option<bool>, String> {
        self.argument(name, |tag, reader| match tag {
            0 => Some(None),
            1 => Some(Some(reader.u8()? != 0)),
            _ => None,
        })
    }

    pub fn string(&self, name: &str) -> Result<Option<String>, String> {
        self.argument(name, |tag, reader| match tag {
            0 => Some(None),
            2 => String::from_utf8(reader.rest().to_vec()).ok().map(Some),
            _ => None,
        })
    }

    pub fn integer(&self, name: &str) -> Result<Option<i64>, String> {
        self.argument(name, |tag, reader| match tag {
            0 => Some(None),
            4 => reader.i64().map(Some),
            _ => None,
        })
    }

    pub fn number(&self, name: &str) -> Result<Option<f64>, String> {
        self.argument(name, |tag, reader| match tag {
            0 => Some(None),
            4 => reader.i64().map(|v| Some(v as f64)),
            5 => reader.f64().map(Some),
            _ => None,
        })
    }

    pub fn strings(&self, name: &str) -> Result<Vec<String>, String> {
        self.argument(name, |tag, reader| match tag {
            0 => Some(Vec::new()),
            3 => {
                let count = reader.u32()?;
                (0..count).map(|_| reader.string()).collect()
            }
            _ => None,
        })
    }

    /// Refuse unknown keys on a nested JSON object argument at `path`.
    /// Returns `Ok(false)` when the object is absent or `null`, `Ok(true)` when
    /// present with only known keys, or `Err` when the value at `path` is not
    /// an object or contains an unexpected key.
    pub fn only_arguments_at(&self, path: &[&str], known: &[&str]) -> Result<bool, String> {
        let req = encode_arg_path(path)?;
        let keys = self
            .ask(OP_ARG_KEYS_PATH, &req, |reader| match reader.u8()? {
                0 => Some(None),
                1 => {
                    let count = reader.u32()?;
                    (0..count)
                        .map(|_| reader.string())
                        .collect::<Option<Vec<_>>>()
                        .map(Some)
                }
                _ => None,
            })
            .ok_or_else(|| self.host_error())?;
        let Some(names) = keys else {
            return Ok(false);
        };
        let prefix = path.join(".");
        match names.iter().find(|name| !known.contains(&name.as_str())) {
            Some(name) => Err(format!("unknown argument `{prefix}.{name}`")),
            None => Ok(true),
        }
    }

    pub fn flag_at(&self, path: &[&str]) -> Result<Option<bool>, String> {
        self.argument_at(path, |tag, reader| match tag {
            0 => Some(None),
            1 => Some(Some(reader.u8()? != 0)),
            _ => None,
        })
    }

    pub fn string_at(&self, path: &[&str]) -> Result<Option<String>, String> {
        self.argument_at(path, |tag, reader| match tag {
            0 => Some(None),
            2 => String::from_utf8(reader.rest().to_vec()).ok().map(Some),
            _ => None,
        })
    }

    pub fn integer_at(&self, path: &[&str]) -> Result<Option<i64>, String> {
        self.argument_at(path, |tag, reader| match tag {
            0 => Some(None),
            4 => reader.i64().map(Some),
            _ => None,
        })
    }

    pub fn number_at(&self, path: &[&str]) -> Result<Option<f64>, String> {
        self.argument_at(path, |tag, reader| match tag {
            0 => Some(None),
            4 => reader.i64().map(|v| Some(v as f64)),
            5 => reader.f64().map(Some),
            _ => None,
        })
    }

    /// Decode an optional string-array argument at `path`, distinguishing
    /// absent/`null` (`Ok(None)`) from a present array (`Ok(Some(vec))`,
    /// including `Ok(Some(vec![]))`).
    pub fn optional_strings_at(&self, path: &[&str]) -> Result<Option<Vec<String>>, String> {
        self.argument_at(path, |tag, reader| match tag {
            0 => Some(None),
            3 => {
                let count = reader.u32()?;
                (0..count)
                    .map(|_| reader.string())
                    .collect::<Option<Vec<_>>>()
                    .map(Some)
            }
            _ => None,
        })
    }

    pub fn strings_at(&self, path: &[&str]) -> Result<Vec<String>, String> {
        Ok(self.optional_strings_at(path)?.unwrap_or_default())
    }

    /// Length of a top-level JSON array argument: `Ok(None)` when absent or
    /// `null`, `Ok(Some(len))` when a JSON array, or `Err` when present and not
    /// an array. Individual elements can then be inspected with decimal index
    /// segments in `only_arguments_at` and `*_at` (e.g. `&["rules", "0", "crate"]`).
    pub fn array_len(&self, name: &str) -> Result<Option<usize>, String> {
        self.array_len_at(&[name])
    }

    /// Length of a nested JSON array argument at `path`: `Ok(None)` when absent
    /// or `null`, `Ok(Some(len))` when a JSON array, or `Err` when present and
    /// not an array.
    pub fn array_len_at(&self, path: &[&str]) -> Result<Option<usize>, String> {
        let req = encode_arg_path(path)?;
        self.ask(OP_ARG_LEN_PATH, &req, |reader| match reader.u8()? {
            0 => Some(None),
            1 => Some(Some(reader.u32()? as usize)),
            _ => None,
        })
        .ok_or_else(|| self.host_error())
    }

    fn argument_at<T>(
        &self,
        path: &[&str],
        decode: impl FnOnce(u8, &mut Reader<'_>) -> Option<T>,
    ) -> Result<T, String> {
        let req = encode_arg_path(path)?;
        let Some(response) = self.call(OP_ARG_GET_PATH, &req) else {
            return Err(self.host_error());
        };
        let mut reader = Reader(&response);
        let label = path.join(".");
        reader
            .u8()
            .and_then(|tag| decode(tag, &mut reader))
            .filter(|_| reader.0.is_empty())
            .ok_or_else(|| format!("argument `{label}` has the wrong type"))
    }

    /// A value of the wrong type is the caller's mistake, not a host failure.
    fn argument<T>(
        &self,
        name: &str,
        decode: impl FnOnce(u8, &mut Reader<'_>) -> Option<T>,
    ) -> Result<T, String> {
        let Some(response) = self.call(OP_ARG_GET, name.as_bytes()) else {
            return Err(self.host_error());
        };
        let mut reader = Reader(&response);
        reader
            .u8()
            .and_then(|tag| decode(tag, &mut reader))
            .filter(|_| reader.0.is_empty())
            .ok_or_else(|| format!("argument `{name}` has the wrong type"))
    }
}

/// How a call ended.
#[derive(Debug, Eq, PartialEq)]
pub enum Outcome {
    Text(String),
    Error(String),
    Panic,
}

/// The unread rest of a host response.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn f64(&mut self) -> Option<f64> {
        Some(f64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn count(&mut self) -> Option<usize> {
        let count = u64::from_le_bytes(self.take(8)?.try_into().ok()?);
        Some(usize::try_from(count).unwrap_or(usize::MAX))
    }
    fn id(&mut self) -> Option<Id> {
        let raw: [u8; 16] = self.take(16)?.try_into().ok()?;
        Id::new(raw)
    }
    fn value(&mut self) -> Option<RawInline> {
        self.take(32)?.try_into().ok()
    }
    fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.0)
    }
    fn string(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        String::from_utf8(self.take(len)?.to_vec()).ok()
    }
}

/// One entity, attribute and value position each, bound or not.
type Row = [Option<RawInline>; 3];

fn put_row(request: &mut Vec<u8>, row: &Row) {
    for value in row {
        request.push(u8::from(value.is_some()));
        request.extend_from_slice(&value.unwrap_or_default());
    }
}

/// The facts of one role's collection.
#[derive(Clone, Copy)]
pub struct HostFacts<'h> {
    host: &'h Host,
    role: Id,
}

impl<'h> HostFacts<'h> {
    /// Proposing range constraint over this role's domain values in `[min, max]`
    /// (inclusive), backed by `FactArchive::domain_in_range` via
    /// `OP_DOMAIN_IN_RANGE`. Unlike confirmation-only `value_range`, this
    /// proposes only values inside `[min, max]` across the host ABI.
    pub fn domain_in_range<V: InlineEncoding>(
        &self,
        variable: Variable<V>,
        min: Inline<V>,
        max: Inline<V>,
    ) -> HostDomainRange<'h> {
        let mut request = Vec::with_capacity(80);
        request.extend_from_slice(&self.role[..]);
        request.extend_from_slice(&min.raw);
        request.extend_from_slice(&max.raw);
        let values = self
            .host
            .ask(OP_DOMAIN_IN_RANGE, &request, |reader| {
                let count = reader.u32()?;
                (0..count).map(|_| reader.value()).collect()
            })
            .unwrap_or_default();
        HostDomainRange {
            variable: variable.index,
            values,
            _host: std::marker::PhantomData,
        }
    }

    /// Iterate one fixed attribute in descending `(value, entity)` order over
    /// this role's frozen `FactArchive`, backed by `OP_ATTR_VALUE_ENTITIES_REV`
    /// in keyset-paginated chunks so newest-first queries stay O(limit).
    pub fn iter_attribute_value_entities_rev(
        &self,
        attribute: Id,
    ) -> HostRevAttrValueEntities<'h> {
        HostRevAttrValueEntities {
            host: self.host,
            role: self.role,
            attribute,
            buffer: Vec::new(),
            pos: 0,
            last: None,
            page_size: 64,
            done: false,
        }
    }

    /// Iterate one fixed attribute in ascending `(value, entity)` order starting
    /// at the first value `>= from`, backed by `OP_ATTR_VALUE_ENTITIES_FROM`
    /// in keyset-paginated chunks so forward timeline reads seek in O(log n)
    /// per shard and stay O(limit).
    pub fn iter_attribute_value_entities_from(
        &self,
        attribute: Id,
        from: RawInline,
    ) -> HostFwdAttrValueEntities<'h> {
        HostFwdAttrValueEntities {
            host: self.host,
            role: self.role,
            attribute,
            from,
            buffer: Vec::new(),
            pos: 0,
            last: None,
            page_size: 64,
            done: false,
        }
    }
}

/// Lazy ascending `(value, entity)` iterator from `from` over one attribute of
/// a role's `FactArchive`, fetched in geometrically growing keyset pages.
pub struct HostFwdAttrValueEntities<'h> {
    host: &'h Host,
    role: Id,
    attribute: Id,
    from: RawInline,
    buffer: Vec<(RawInline, Id)>,
    pos: usize,
    last: Option<(RawInline, Id)>,
    page_size: u32,
    done: bool,
}

impl<'h> HostFwdAttrValueEntities<'h> {
    fn refill(&mut self) {
        if self.done {
            return;
        }
        let seek_from = self.last.map_or(self.from, |(val, _)| val);
        let mut request = Vec::with_capacity(if self.last.is_some() { 117 } else { 69 });
        request.extend_from_slice(&self.role[..]);
        request.extend_from_slice(&self.attribute[..]);
        request.extend_from_slice(&seek_from);
        request.extend_from_slice(&self.page_size.to_le_bytes());
        match self.last {
            None => request.push(0),
            Some((val, ent)) => {
                request.push(1);
                request.extend_from_slice(&val);
                request.extend_from_slice(&ent[..]);
            }
        }
        let rows = self
            .host
            .ask(OP_ATTR_VALUE_ENTITIES_FROM, &request, |reader| {
                let count = reader.u32()? as usize;
                let mut out = Vec::with_capacity(count);
                for _ in 0..count {
                    let val = reader.value()?;
                    let ent = reader.id()?;
                    out.push((val, ent));
                }
                Some(out)
            })
            .unwrap_or_default();
        if rows.len() < self.page_size as usize {
            self.done = true;
        }
        if let Some(&tail) = rows.last() {
            self.last = Some(tail);
        }
        self.buffer = rows;
        self.pos = 0;
        self.page_size = self.page_size.saturating_mul(2).min(1024);
    }
}

impl Iterator for HostFwdAttrValueEntities<'_> {
    type Item = (RawInline, Id);

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.buffer.len() {
            if self.done {
                return None;
            }
            self.refill();
            if self.pos >= self.buffer.len() {
                return None;
            }
        }
        let item = self.buffer[self.pos];
        self.pos += 1;
        Some(item)
    }
}

/// Lazy reverse-order `(value, entity)` iterator over one attribute of a
/// role's `FactArchive`, fetched in geometrically growing keyset pages.
pub struct HostRevAttrValueEntities<'h> {
    host: &'h Host,
    role: Id,
    attribute: Id,
    buffer: Vec<(RawInline, Id)>,
    pos: usize,
    last: Option<(RawInline, Id)>,
    page_size: u32,
    done: bool,
}

impl<'h> HostRevAttrValueEntities<'h> {
    fn refill(&mut self) {
        if self.done {
            return;
        }
        let mut request = Vec::with_capacity(if self.last.is_some() { 85 } else { 37 });
        request.extend_from_slice(&self.role[..]);
        request.extend_from_slice(&self.attribute[..]);
        request.extend_from_slice(&self.page_size.to_le_bytes());
        match self.last {
            None => request.push(0),
            Some((val, ent)) => {
                request.push(1);
                request.extend_from_slice(&val);
                request.extend_from_slice(&ent[..]);
            }
        }
        let rows = self
            .host
            .ask(OP_ATTR_VALUE_ENTITIES_REV, &request, |reader| {
                let count = reader.u32()? as usize;
                let mut out = Vec::with_capacity(count);
                for _ in 0..count {
                    let val = reader.value()?;
                    let ent = reader.id()?;
                    out.push((val, ent));
                }
                Some(out)
            })
            .unwrap_or_default();
        if rows.len() < self.page_size as usize {
            self.done = true;
        }
        if let Some(&tail) = rows.last() {
            self.last = Some(tail);
        }
        self.buffer = rows;
        self.pos = 0;
        self.page_size = self.page_size.saturating_mul(2).min(1024);
    }
}

impl Iterator for HostRevAttrValueEntities<'_> {
    type Item = (RawInline, Id);

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.buffer.len() {
            if self.done {
                return None;
            }
            self.refill();
            if self.pos >= self.buffer.len() {
                return None;
            }
        }
        let item = self.buffer[self.pos];
        self.pos += 1;
        Some(item)
    }
}

/// A proposing range constraint over domain values returned by `OP_DOMAIN_IN_RANGE`.
pub struct HostDomainRange<'h> {
    variable: VariableId,
    values: Vec<RawInline>,
    _host: std::marker::PhantomData<&'h Host>,
}

impl<'h> Constraint<'h> for HostDomainRange<'h> {
    fn variables(&self) -> VariableSet {
        VariableSet::new_singleton(self.variable)
    }

    fn estimate(&self, variable: VariableId, _binding: &Binding) -> Option<usize> {
        (variable == self.variable).then_some(self.values.len())
    }

    fn propose(
        &self,
        variable: VariableId,
        frontier: &Frontier<'_>,
        proposals: &mut ProposalBuffer,
    ) {
        if variable != self.variable || frontier.is_empty() {
            return;
        }
        for parent in 0..frontier.len() {
            proposals.open(parent as u32);
            proposals.extend_from_slice(&self.values);
        }
    }

    fn confirm(&self, variable: VariableId, _frontier: &Frontier<'_>, cands: &mut Candidates<'_>) {
        if variable != self.variable {
            return;
        }
        for i in 0..cands.len() {
            if cands.is_live(i) && self.values.binary_search(&cands.values()[i]).is_err() {
                cands.kill(i);
            }
        }
    }

    fn satisfied(&self, binding: &Binding) -> bool {
        binding
            .get(self.variable)
            .is_none_or(|value| self.values.binary_search(value).is_ok())
    }
}

impl TriblePattern for HostFacts<'_> {
    type PatternConstraint<'a>
        = HostPattern<'a>
    where
        Self: 'a;

    fn pattern<'a, V: InlineEncoding>(
        &'a self,
        e: impl Into<Term<GenId>>,
        a: impl Into<Term<GenId>>,
        v: impl Into<Term<V>>,
    ) -> HostPattern<'a> {
        HostPattern {
            host: self.host,
            role: self.role,
            terms: [e.into().erase(), a.into().erase(), v.into().erase()],
        }
    }
}

/// `{ e @ a: v }` over a [`HostFacts`].
pub struct HostPattern<'a> {
    host: &'a Host,
    role: Id,
    terms: [RawTerm; 3],
}

impl HostPattern<'_> {
    /// The position the host solves for `variable`: the first that names it.
    fn slot(&self, variable: VariableId) -> Option<usize> {
        self.terms.iter().position(|term| term.is_var(variable))
    }

    /// Whether `variable` stands in more than one position. The host solves one
    /// at a time, so its proposals then still have to be confirmed.
    fn repeats(&self, variable: VariableId) -> bool {
        self.terms
            .iter()
            .filter(|term| term.is_var(variable))
            .count()
            > 1
    }

    fn row(&self, binding: &Binding) -> Row {
        self.terms
            .each_ref()
            .map(|term| term.position_value(binding).copied())
    }

    /// `row` with every position naming `variable` holding `value`.
    fn with(&self, mut row: Row, variable: VariableId, value: RawInline) -> Row {
        for (position, term) in row.iter_mut().zip(&self.terms) {
            if term.is_var(variable) {
                *position = Some(value);
            }
        }
        row
    }

    fn request(&self, slot: usize, rows: &[Row]) -> Vec<u8> {
        let mut request = Vec::with_capacity(21 + rows.len() * 99);
        request.extend_from_slice(&self.role[..]);
        request.push(slot as u8);
        request.extend_from_slice(&(rows.len() as u32).to_le_bytes());
        for row in rows {
            put_row(&mut request, row);
        }
        request
    }

    /// Which of these rows the facts hold. None of them, after a failure.
    fn held(&self, slot: usize, rows: &[Row]) -> Vec<bool> {
        if rows.is_empty() {
            return Vec::new();
        }
        self.host
            .ask(OP_PATTERN_CONFIRM, &self.request(slot, rows), |reader| {
                let verdicts = reader.take(rows.len())?;
                Some(verdicts.iter().map(|&verdict| verdict != 0).collect())
            })
            .unwrap_or_else(|| vec![false; rows.len()])
    }
}

impl<'a> Constraint<'a> for HostPattern<'a> {
    fn variables(&self) -> VariableSet {
        let mut variables = VariableSet::new_empty();
        for term in &self.terms {
            term.add_to(&mut variables);
        }
        variables
    }

    /// `Some` for every variable of the pattern, failed or not: the engine reads
    /// which constraints apply off one row of a batch.
    fn estimate(&self, variable: VariableId, binding: &Binding) -> Option<usize> {
        let slot = self.slot(variable)?;
        let mut request = Vec::with_capacity(116);
        request.extend_from_slice(&self.role[..]);
        request.push(slot as u8);
        put_row(&mut request, &self.row(binding));
        Some(
            self.host
                .ask(OP_PATTERN_ESTIMATE, &request, |reader| reader.count())
                .unwrap_or(0),
        )
    }

    fn propose(
        &self,
        variable: VariableId,
        frontier: &Frontier<'_>,
        proposals: &mut ProposalBuffer,
    ) {
        let Some(slot) = self.slot(variable) else {
            return;
        };
        if frontier.is_empty() {
            return;
        }
        let rows: Vec<Row> = frontier.rows().map(|binding| self.row(&binding)).collect();
        let found = self
            .host
            .ask(OP_PATTERN_PROPOSE, &self.request(slot, &rows), |reader| {
                rows.iter()
                    .map(|_| {
                        let count = reader.u32()?;
                        (0..count).map(|_| reader.value()).collect()
                    })
                    .collect::<Option<Vec<Vec<RawInline>>>>()
            })
            .unwrap_or_default();
        for (parent, (row, mut values)) in rows.iter().zip(found).enumerate() {
            if self.repeats(variable) {
                let filled: Vec<Row> = values
                    .iter()
                    .map(|value| self.with(*row, variable, *value))
                    .collect();
                let mut held = self.held(slot, &filled).into_iter();
                values.retain(|_| held.next().unwrap_or(false));
            }
            proposals.open(parent as u32);
            proposals.extend_from_slice(&values);
        }
    }

    fn confirm(&self, variable: VariableId, frontier: &Frontier<'_>, cands: &mut Candidates<'_>) {
        let Some(slot) = self.slot(variable) else {
            return;
        };
        let live: Vec<usize> = (0..cands.len()).filter(|&i| cands.is_live(i)).collect();
        let rows: Vec<Row> = live
            .iter()
            .map(|&i| {
                let row = self.row(&frontier.row(cands.parent(i) as usize));
                self.with(row, variable, cands.values()[i])
            })
            .collect();
        for (i, held) in live.into_iter().zip(self.held(slot, &rows)) {
            if !held {
                cands.kill(i);
            }
        }
    }

    /// Only a fully bound pattern can be shown to fail.
    fn satisfied(&self, binding: &Binding) -> bool {
        let row = self.row(binding);
        if row.iter().any(Option::is_none) {
            return true;
        }
        let mut request = Vec::with_capacity(115);
        request.extend_from_slice(&self.role[..]);
        put_row(&mut request, &row);
        self.host
            .ask(OP_PATTERN_SATISFIED, &request, |reader| reader.u8())
            .is_some_and(|held| held != 0)
    }
}

/// The current states of one maintained register.
#[derive(Clone, Copy)]
pub struct HostRegister<'h> {
    host: &'h Host,
    role: Id,
    identity: Id,
    order: Id,
}

impl<'h> ContainsConstraint<'h, GenId> for HostRegister<'h> {
    type Constraint = HostCurrent<'h>;

    fn has(self, variable: Variable<GenId>) -> HostCurrent<'h> {
        HostCurrent {
            register: self,
            variable: variable.index,
        }
    }
}

/// Membership of one variable in a [`HostRegister`].
pub struct HostCurrent<'h> {
    register: HostRegister<'h>,
    variable: VariableId,
}

impl HostCurrent<'_> {
    fn request(&self) -> Vec<u8> {
        let HostRegister {
            role,
            identity,
            order,
            ..
        } = self.register;
        [&role[..], &identity[..], &order[..]].concat()
    }

    /// Which of `states` are current. None of them, after a failure.
    fn current(&self, states: &[RawInline]) -> Vec<bool> {
        let mut request = self.request();
        request.extend_from_slice(&(states.len() as u32).to_le_bytes());
        request.extend_from_slice(states.as_flattened());
        self.register
            .host
            .ask(OP_LWW_CONFIRM, &request, |reader| {
                let verdicts = reader.take(states.len())?;
                Some(verdicts.iter().map(|&verdict| verdict != 0).collect())
            })
            .unwrap_or_else(|| vec![false; states.len()])
    }
}

impl<'h> Constraint<'h> for HostCurrent<'h> {
    fn variables(&self) -> VariableSet {
        VariableSet::new_singleton(self.variable)
    }

    fn estimate(&self, variable: VariableId, _binding: &Binding) -> Option<usize> {
        (variable == self.variable).then(|| {
            self.register
                .host
                .ask(OP_LWW_ESTIMATE, &self.request(), |reader| reader.count())
                .unwrap_or(0)
        })
    }

    fn propose(
        &self,
        variable: VariableId,
        frontier: &Frontier<'_>,
        proposals: &mut ProposalBuffer,
    ) {
        if variable != self.variable || frontier.is_empty() {
            return;
        }
        let current: Vec<RawInline> = self
            .register
            .host
            .ask(OP_LWW_PROPOSE, &self.request(), |reader| {
                let count = reader.u32()?;
                (0..count).map(|_| reader.value()).collect()
            })
            .unwrap_or_default();
        for parent in 0..frontier.len() {
            proposals.open(parent as u32);
            proposals.extend_from_slice(&current);
        }
    }

    fn confirm(&self, variable: VariableId, _frontier: &Frontier<'_>, cands: &mut Candidates<'_>) {
        if variable != self.variable {
            return;
        }
        let live: Vec<usize> = (0..cands.len()).filter(|&i| cands.is_live(i)).collect();
        if live.is_empty() {
            return;
        }
        let states: Vec<RawInline> = live.iter().map(|&i| cands.values()[i]).collect();
        for (i, current) in live.into_iter().zip(self.current(&states)) {
            if !current {
                cands.kill(i);
            }
        }
    }

    /// A union keeps an arm open for a row only if this says so: a state that
    /// is bound and not current closes it.
    fn satisfied(&self, binding: &Binding) -> bool {
        binding
            .get(self.variable)
            .is_none_or(|state| self.current(&[*state]) == [true])
    }
}

/// Blobs named by facts the call has read.
#[derive(Clone, Copy)]
pub struct HostTexts<'h> {
    host: &'h Host,
}

impl HostTexts<'_> {
    /// Read raw bytes for one projected blob handle if resident, returning
    /// `Ok(None)` when the host confirms the blob is absent without poisoning
    /// this invocation. Present empty blobs return `Ok(Some(Bytes::empty()))`.
    /// Unprojected handles and storage faults still fail the invocation.
    pub fn try_get_raw(
        &self,
        raw: RawInline,
    ) -> Result<Option<Bytes>, HostBlobError<std::convert::Infallible>> {
        let response = self
            .host
            .call(OP_TRY_GET_BLOB, &raw)
            .ok_or(HostBlobError::Host)?;
        match response.split_first() {
            Some((&0, &[])) => Ok(None),
            Some((&1, rest)) => Ok(Some(Bytes::from_source(rest.to_vec()))),
            _ => {
                self.host.fail(format!(
                    "host operation {OP_TRY_GET_BLOB} answered {} bytes this guest cannot read",
                    response.len()
                ));
                Err(HostBlobError::Host)
            }
        }
    }
}

/// Why a blob could not be read.
#[derive(Debug)]
pub enum HostBlobError<E> {
    /// The host refused; [`Host::run`] reports why.
    Host,
    /// The bytes are not of the type asked for.
    Decode(E),
}

impl<E: fmt::Display> fmt::Display for HostBlobError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host => write!(f, "the host could not read a blob"),
            Self::Decode(error) => write!(f, "decode a blob: {error}"),
        }
    }
}

impl<E: std::error::Error> std::error::Error for HostBlobError<E> {}

impl BlobStoreGet for HostTexts<'_> {
    type GetError<E: std::error::Error + Send + Sync + 'static> = HostBlobError<E>;

    fn get<T, S>(
        &self,
        handle: Inline<Handle<S>>,
    ) -> Result<T, HostBlobError<<T as TryFromBlob<S>>::Error>>
    where
        S: BlobEncoding + 'static,
        T: TryFromBlob<S>,
        Handle<S>: InlineEncoding,
    {
        let bytes = self
            .host
            .call(OP_GET_BLOB, &handle.raw)
            .ok_or(HostBlobError::Host)?;
        // The host hands out only bytes its store has checked against the handle.
        Blob::<S>::with_handle(Bytes::from_source(bytes), handle)
            .try_from_blob()
            .map_err(HostBlobError::Decode)
    }
}

fn encode_arg_path(path: &[&str]) -> Result<Vec<u8>, String> {
    let count = u32::try_from(path.len())
        .map_err(|_| format!("argument path too long ({})", path.len()))?;
    let mut out = Vec::with_capacity(4 + path.iter().map(|s| 4 + s.len()).sum::<usize>());
    out.extend_from_slice(&count.to_le_bytes());
    for seg in path {
        let len = u32::try_from(seg.len())
            .map_err(|_| format!("argument path segment too long ({})", seg.len()))?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(seg.as_bytes());
    }
    Ok(out)
}

#[cfg(test)]
mod node_author_tests {
    use super::{NodeAuthor, decode_node_author};

    #[test]
    fn decode_node_author_handles_legacy_keyed_and_errors() {
        let mut buf = [0u8; 33];
        buf[0] = 0;
        buf[1..33].copy_from_slice(&[0x11u8; 32]);
        assert_eq!(decode_node_author(&buf).unwrap(), NodeAuthor::Legacy([0x11u8; 32]));

        buf[0] = 1;
        buf[1..33].copy_from_slice(&[0x22u8; 32]);
        assert_eq!(decode_node_author(&buf).unwrap(), NodeAuthor::Keyed([0x22u8; 32]));

        buf[0] = 2;
        assert!(decode_node_author(&buf).is_err());
        assert!(decode_node_author(&[0u8; 32]).is_err());
    }
}
