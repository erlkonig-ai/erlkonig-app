//! Pure-pile Files faculty tools (`files_list`, `files_show`, `files_tag`,
//! `files_search`, `files_imports`, `files_tree`, `files_resolve`,
//! `files_diff`) as a native Rust guest.
//!
//! Leaves host-filesystem `files_add`, HTTP `files_fetch`, image-transcoding
//! `files_view`, binary-resource `files_get`, and WeMM `files_similar` on
//! built-in Rust.
//!
//! Preserves exact open-world TribleSpace Files semantics byte-for-byte:
//! entity / 64-hex content-hash / prefix / `files:` selectors, multi-valued
//! names / media types / contents / roots / import times, pure-Rust IERS
//! leap-second `TAI -> UTC YYYY-MM-DD` date formatting matching `hifitime`,
//! cycle-safe `files_tree` and `files_diff`, non-fatal missing-tag-blob
//! skipping via `OP_TRY_GET_BLOB`, `files_resolve` `UNRESOLVED:` + summary
//! notes via `Host::note`, tolerant reads, and tolerant idempotent `files_tag`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use erlkonig_guest::{Host, HostTexts};
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::macros::{entity, exists, find, id_hex, pattern};
use triblespace::prelude::{and, or};
use triblespace::prelude::{
    attributes,
    blobencodings::{RawBytes, UTF8String},
    inlineencodings::{self, Blake3, Handle, Hash, NsTAIInterval},
    ExclusiveId, Inline, IntoBlob,
};

type FileHandle = Inline<Handle<RawBytes>>;
type TextHandle = Inline<Handle<UTF8String>>;

const DEFAULT_SCOPE_ID: Id = id_hex!("56002AB0A2A7D56753EE20C61900BFB0");
const KIND_FILE: Id = id_hex!("1F9C9DCA69504452F318BA11E81D47D1");
const KIND_MEDIA_TYPE: Id = id_hex!("C0DA01871FCB60E8D7F0B5AC5CF4F960");
const KIND_DIRECTORY: Id = id_hex!("58CDFCBA4E4B91979766D50FB18777B5");
const KIND_IMPORT: Id = id_hex!("89655D039A90634F09207BFEB5BE65AD");

mod file {
    use super::*;
    attributes! {
        /// Exact mirror of `faculties/src/schemas/files.rs` `file::content`.
        "C1E3A12230595280F22ABEB8733D082C" unsafe as pub content: inlineencodings::Handle<RawBytes>;
        /// Exact mirror of `faculties/src/schemas/files.rs` `file::name`.
        "AA6AB6F5E68F3A9D95681251C2B9DAFA" unsafe as pub name: inlineencodings::Handle<UTF8String>;
        /// Exact mirror of `faculties/src/schemas/files.rs` `file::media_type`.
        "B300DAE46621BF56D11621BAD9C66BA5" unsafe as pub media_type: inlineencodings::GenId;
        /// Exact mirror of `faculties/src/schemas/files.rs` `file::imported_at`.
        "3765160CC1A96BE38302B344718E4C49" unsafe as pub imported_at: inlineencodings::NsTAIInterval;
        /// Anchored `file::tag` from `faculties/src/schemas/files.rs`.
        "CDA941A27F86A7551779CF9524DE1D0F" as pub tag: inlineencodings::Handle<UTF8String>;
        /// Exact mirror of `faculties/src/schemas/files.rs` `file::children`.
        "0AC1D962B6E8170FDD73AE3743E16578" unsafe as pub children: inlineencodings::GenId;
        /// Exact mirror of `faculties/src/schemas/files.rs` `file::root`.
        "7B36A7A304C26C5504EA54F5723FA135" unsafe as pub root: inlineencodings::GenId;
        /// Exact mirror of `faculties/src/schemas/files.rs` `file::source_path`.
        "E4B24BB9F469CEC6FD12926C56514E9F" unsafe as pub source_path: inlineencodings::Handle<UTF8String>;
    }
}

erlkonig_guest::export_faculty! {
    "erlkonig_files_list" => tool_list,
    "erlkonig_files_show" => tool_show,
    "erlkonig_files_tag" => tool_tag,
    "erlkonig_files_search" => tool_search,
    "erlkonig_files_imports" => tool_imports,
    "erlkonig_files_imports_view" => imports_view,
    "erlkonig_files_tree" => tool_tree,
    "erlkonig_files_resolve" => tool_resolve,
    "erlkonig_files_diff" => tool_diff,
}

// ── Pure-Rust TAI -> YYYY-MM-DD matching hifitime::Epoch::from_tai_duration ──

const NANOS_PER_SECOND: i128 = 1_000_000_000;
const SECS_PER_DAY: i128 = 86_400;
const UNIX_DAYS_1900_01_01: i128 = -25_567;

fn civil_from_unix_days(unix_days: i128) -> (i32, u8, u8) {
    let z = unix_days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i128 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year as i32, m as u8, d as u8)
}

/// Convert TAI nanoseconds since 1900-01-01T00:00:00 TAI to `YYYY-MM-DD` in TAI,
/// matching `faculties::files::operations::format_date`, which formats
/// `Epoch::from_tai_duration(dur)` (`TimeScale::TAI`) with `ISO8601_DATE`.
fn format_date(tai_ns: i128) -> String {
    let tai_secs_1900 = tai_ns.div_euclid(NANOS_PER_SECOND);
    let unix_days = tai_secs_1900.div_euclid(SECS_PER_DAY) + UNIX_DAYS_1900_01_01;
    let (year, month, day) = civil_from_unix_days(unix_days);
    format!("{year:04}-{month:02}-{day:02}")
}

// ── Hex, size, and blob helpers ─────────────────────────────────────────────

fn fmt_id(id: Id) -> String {
    format!("{id:x}")
}

fn hex_32(bytes: [u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn content_hash_hex(handle: FileHandle) -> String {
    hex_32(handle.raw)
}

fn human_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;
    if bytes >= GB {
        format!("{:.1} GiB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MiB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KiB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

fn read_bytes_len(texts: &HostTexts<'_>, handle: FileHandle, what: &str) -> Result<u64, String> {
    let raw = texts
        .try_get_raw(handle.raw)
        .map_err(|err| format!("{what}: {err:?}"))?
        .ok_or_else(|| format!("{what}: missing blob {}", hex_32(handle.raw)))?;
    Ok(raw.len() as u64)
}

/// Every decodable UTF-8 text in `handles`, sorted and deduplicated.
/// Missing blobs return `Err(what)`; non-UTF-8 blobs are skipped, matching
/// `faculties::files::operations::texts`.
fn texts_of(
    texts: &HostTexts<'_>,
    handles: impl IntoIterator<Item = TextHandle>,
    what: &'static str,
) -> Result<Vec<String>, String> {
    let mut out = BTreeSet::new();
    for handle in handles {
        let raw = texts
            .try_get_raw(handle.raw)
            .map_err(|err| format!("{what}: {err:?}"))?
            .ok_or_else(|| format!("{what}: missing blob {}", hex_32(handle.raw)))?;
        if let Ok(text) = std::str::from_utf8(raw.as_ref()) {
            out.insert(text.to_owned());
        }
    }
    Ok(out.into_iter().collect())
}

fn or_absent(values: Vec<String>, absent: &str) -> Vec<String> {
    if values.is_empty() {
        vec![absent.to_owned()]
    } else {
        values
    }
}

fn display(values: Vec<String>, absent: &str) -> String {
    or_absent(values, absent).join(" / ")
}

// ── Query helpers ───────────────────────────────────────────────────────────

fn names_of<P: TriblePattern>(
    space: &P,
    texts: &HostTexts<'_>,
    eid: Id,
) -> Result<Vec<String>, String> {
    texts_of(
        texts,
        find!(h: TextHandle, pattern!(space, [{ eid @ file::name: ?h }])),
        "read file name",
    )
}

fn media_types_of<P: TriblePattern>(
    space: &P,
    texts: &HostTexts<'_>,
    eid: Id,
) -> Result<Vec<String>, String> {
    let handles: BTreeSet<TextHandle> = find!(
        name: TextHandle,
        pattern!(space, [
            { eid @ file::media_type: _?media_type },
            { _?media_type @ metadata::tag: &KIND_MEDIA_TYPE, metadata::name: ?name }
        ])
    )
    .collect();
    texts_of(texts, handles, "read file media type")
}

fn source_paths_of<P: TriblePattern>(
    space: &P,
    texts: &HostTexts<'_>,
    eid: Id,
) -> Result<Vec<String>, String> {
    texts_of(
        texts,
        find!(h: TextHandle, pattern!(space, [{ eid @ file::source_path: ?h }])),
        "read import source path",
    )
}

fn names_or_id<P: TriblePattern>(
    space: &P,
    texts: &HostTexts<'_>,
    eid: Id,
) -> Result<Vec<String>, String> {
    Ok(or_absent(names_of(space, texts, eid)?, &fmt_id(eid)))
}

fn contents_of<P: TriblePattern>(space: &P, eid: Id) -> Vec<FileHandle> {
    find!(h: FileHandle, pattern!(space, [{ eid @ file::content: ?h }]))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn sizes_of<P: TriblePattern>(
    space: &P,
    texts: &HostTexts<'_>,
    eid: Id,
    what: &'static str,
) -> Result<Vec<String>, String> {
    contents_of(space, eid)
        .into_iter()
        .map(|h| Ok(human_size(read_bytes_len(texts, h, what)?)))
        .collect()
}

fn is_file<P: TriblePattern>(space: &P, id: Id) -> bool {
    exists!(pattern!(space, [{ id @ metadata::tag: &KIND_FILE }]))
}

fn is_directory<P: TriblePattern>(space: &P, id: Id) -> bool {
    exists!(pattern!(space, [{ id @ metadata::tag: &KIND_DIRECTORY }]))
}

fn is_import<P: TriblePattern>(space: &P, id: Id) -> bool {
    exists!(pattern!(space, [{ id @ metadata::tag: &KIND_IMPORT }]))
}

fn children_of<P: TriblePattern>(space: &P, id: Id) -> Vec<Id> {
    find!(c: Id, pattern!(space, [{ id @ file::children: ?c }])).collect()
}

fn roots_of<P: TriblePattern>(space: &P, id: Id) -> Vec<Id> {
    find!(r: Id, pattern!(space, [{ id @ file::root: ?r }]))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn imported_at_of<P: TriblePattern>(space: &P, eid: Id) -> Vec<i128> {
    find!(
        ts: Inline<NsTAIInterval>,
        pattern!(space, [{ eid @ file::imported_at: ?ts }])
    )
    .filter_map(|ts| {
        let (lower, _): (i128, i128) = ts.try_from_inline().ok()?;
        Some(lower)
    })
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect()
}

/// Every entity whose tags apply to `eid`: `eid` itself, every ancestor
/// directory reachable via `file::children`, and every `KIND_IMPORT` whose
/// `file::root` is any of those entities. Cycle-safe via ephemeral local sets.
fn tag_bearers_of<P: TriblePattern>(space: &P, eid: Id) -> Vec<Id> {
    let mut visited = BTreeSet::new();
    let mut stack = vec![eid];
    while let Some(node) = stack.pop() {
        if !visited.insert(node) {
            continue;
        }
        for (parent,) in find!(
            (parent: Id),
            pattern!(space, [{ ?parent @ file::children: node }])
        ) {
            if !visited.contains(&parent) {
                stack.push(parent);
            }
        }
    }
    let mut bearers = visited.clone();
    for &node in &visited {
        for (imp,) in find!(
            (imp: Id),
            pattern!(space, [{ ?imp @ metadata::tag: &KIND_IMPORT, file::root: node }])
        ) {
            bearers.insert(imp);
        }
    }
    bearers.into_iter().collect()
}

/// Distinct `file::tag` handles carried by any entity in `bearers`.
fn tag_handles_of<P: TriblePattern>(space: &P, bearers: &[Id]) -> Vec<TextHandle> {
    let mut handles = BTreeSet::new();
    for &bearer in bearers {
        for (t,) in find!((t: TextHandle), pattern!(space, [{ bearer @ file::tag: ?t }])) {
            handles.insert(t);
        }
    }
    handles.into_iter().collect()
}

/// Non-fatal tag reader matching `faculties::files::operations::tags_of_bearers`:
/// uses `OP_TRY_GET_BLOB` so missing or non-UTF-8 tag blobs are skipped
/// without poisoning `Host::failed`.
fn tags_of_bearers<P: TriblePattern>(
    space: &P,
    texts: &HostTexts<'_>,
    bearers: &[Id],
    known: &[String],
) -> Vec<String> {
    tag_handles_of(space, bearers)
        .into_iter()
        .filter_map(|t| {
            if let Some(word) = known
                .iter()
                .find(|word| word.as_str().to_owned().to_blob().get_handle() == t)
            {
                return Some(word.clone());
            }
            let raw = texts.try_get_raw(t.raw).ok()??;
            std::str::from_utf8(raw.as_ref()).ok().map(str::to_owned)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The entity's effective tags (direct plus any enclosing directory or import)
/// as sorted, deduplicated text.
fn tags_of<P: TriblePattern>(
    space: &P,
    texts: &HostTexts<'_>,
    eid: Id,
    known: &[String],
) -> Vec<String> {
    let bearers = tag_bearers_of(space, eid);
    tags_of_bearers(space, texts, &bearers, known)
}

// ── Selectors & references ──────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum FileReference {
    Entity(Id),
    Content(FileHandle),
}

impl FileReference {
    fn hex(self) -> String {
        match self {
            Self::Entity(entity) => format!("{entity:x}"),
            Self::Content(content) => content_hash_hex(content),
        }
    }
}

fn normalize_selector(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    let raw = trimmed.strip_prefix("files:").unwrap_or(trimmed);
    let selector = raw.to_ascii_lowercase();
    if selector.is_empty()
        || selector.len() > 64
        || !selector.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(format!(
            "invalid file selector '{selector}': expected 1 to 64 hexadecimal characters, optionally prefixed by 'files:'"
        ));
    }
    Ok(selector)
}

fn unambiguous<T: Copy + Ord>(
    selector: &str,
    matches: BTreeSet<T>,
    kind: &str,
    render: impl Fn(T) -> String,
) -> Result<T, String> {
    match matches.len() {
        0 => Err(format!("no {kind} matches selector '{selector}'")),
        1 => Ok(*matches.first().expect("one selector match")),
        _ => {
            let candidates = matches
                .into_iter()
                .map(render)
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!(
                "{kind} selector '{selector}' is ambiguous; candidates: {candidates}"
            ))
        }
    }
}

#[derive(Default)]
struct SelectorMatches {
    entities: BTreeSet<Id>,
    references: BTreeSet<FileReference>,
}

fn selector_matches<P: TriblePattern>(space: &P, selector: &str) -> SelectorMatches {
    let mut matches = SelectorMatches::default();
    for (entity, content) in find!(
        (entity: Id, content: FileHandle),
        pattern!(space, [{
            ?entity @ metadata::tag: &KIND_FILE,
            file::content: ?content,
        }])
    ) {
        if format!("{entity:x}").starts_with(selector) {
            matches.entities.insert(entity);
            matches.references.insert(FileReference::Entity(entity));
        }
        if content_hash_hex(content).starts_with(selector) {
            matches.entities.insert(entity);
            matches.references.insert(FileReference::Content(content));
        }
    }
    for entity in find!(
        entity: Id,
        pattern!(space, [{ ?entity @ metadata::tag: &KIND_DIRECTORY }])
    )
    .chain(find!(
        entity: Id,
        pattern!(space, [{ ?entity @ metadata::tag: &KIND_IMPORT }])
    )) {
        if format!("{entity:x}").starts_with(selector) {
            matches.entities.insert(entity);
            matches.references.insert(FileReference::Entity(entity));
        }
    }
    matches
}

fn resolve_selector<P: TriblePattern>(space: &P, input: &str) -> Result<Id, String> {
    let selector = normalize_selector(input)?;

    if selector.len() == 32 {
        return Id::from_hex(&selector).ok_or_else(|| format!("invalid entity id '{selector}'"));
    }

    if selector.len() == 64 {
        let hash = Hash::<Blake3>::from_hex(&selector)
            .map_err(|_| format!("invalid content hash '{selector}'"))?;
        let handle: FileHandle = Handle::from_hash(hash);
        let matches: BTreeSet<Id> = find!(
            entity: Id,
            pattern!(space, [{
                ?entity @ metadata::tag: &KIND_FILE,
                file::content: &handle,
            }])
        )
        .collect();
        return unambiguous(&selector, matches, "file entity", |entity| {
            format!("{entity:x}")
        });
    }

    unambiguous(
        &selector,
        selector_matches(space, &selector).entities,
        "file entity",
        |entity| format!("{entity:x}"),
    )
}

fn resolve_reference<P: TriblePattern>(space: &P, input: &str) -> Result<FileReference, String> {
    let selector = normalize_selector(input)?;

    if selector.len() == 32 {
        return Id::from_hex(&selector)
            .map(FileReference::Entity)
            .ok_or_else(|| format!("invalid entity id '{selector}'"));
    }

    if selector.len() == 64 {
        let hash = Hash::<Blake3>::from_hex(&selector)
            .map_err(|_| format!("invalid content hash '{selector}'"))?;
        return Ok(FileReference::Content(Handle::from_hash(hash)));
    }

    unambiguous(
        &selector,
        selector_matches(space, &selector).references,
        "file reference",
        |reference| format!("files:{}", reference.hex()),
    )
}

fn selected_target<P: TriblePattern>(space: &P, id: &str) -> Result<Id, String> {
    let eid = resolve_selector(space, id)?;
    if !is_import(space, eid) {
        return Ok(eid);
    }
    match roots_of(space, eid).as_slice() {
        [] => Err("import has no root".to_owned()),
        [root] => Ok(*root),
        roots => Err(format!(
            "import {} has {} roots; select one: {}",
            fmt_id(eid),
            roots.len(),
            roots
                .iter()
                .map(|root| fmt_id(*root))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

// ── Tree & diff helpers ─────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
fn print_tree<P: TriblePattern>(
    space: &P,
    texts: &HostTexts<'_>,
    id: Id,
    name: &str,
    prefix: &str,
    child_prefix: &str,
    max_depth: Option<usize>,
    branch: &mut Vec<Id>,
    output: &mut String,
) -> Result<(), String> {
    if is_file(space, id) {
        let mime = display(media_types_of(space, texts, id)?, "?");
        let size_str = display(sizes_of(space, texts, id, "read displayed file size")?, "?");
        let _ = writeln!(output, "{prefix}{name}  ({mime}, {size_str})");
    } else if is_directory(space, id) {
        if branch.contains(&id) {
            let _ = writeln!(output, "{prefix}{name}/  (cycle)");
            return Ok(());
        }
        let children = children_of(space, id);
        if max_depth.is_some_and(|d| branch.len() >= d) {
            let _ = writeln!(output, "{prefix}{name}/  ({} children)", children.len());
            return Ok(());
        }
        let _ = writeln!(output, "{prefix}{name}/");
        let mut dirs: Vec<(String, Id)> = Vec::new();
        let mut files: Vec<(String, Id)> = Vec::new();
        for &cid in &children {
            let is_dir = is_directory(space, cid);
            for cname in names_or_id(space, texts, cid)? {
                if is_dir {
                    dirs.push((cname, cid));
                } else {
                    files.push((cname, cid));
                }
            }
        }
        dirs.sort_by(|a, b| a.0.cmp(&b.0));
        files.sort_by(|a, b| a.0.cmp(&b.0));

        let all: Vec<(String, Id)> = dirs.into_iter().chain(files).collect();
        branch.push(id);
        for (i, (cname, cid)) in all.iter().enumerate() {
            let last = i == all.len() - 1;
            let connector = if last { "└── " } else { "├── " };
            let continuation = if last { "    " } else { "│   " };
            print_tree(
                space,
                texts,
                *cid,
                cname,
                &format!("{child_prefix}{connector}"),
                &format!("{child_prefix}{continuation}"),
                max_depth,
                branch,
                output,
            )?;
        }
        branch.pop();
    } else {
        let _ = writeln!(output, "{prefix}{name}  (unknown)");
    }
    Ok(())
}

#[derive(Default)]
struct DiffStats {
    added: usize,
    removed: usize,
    modified: usize,
}

impl DiffStats {
    fn is_empty(&self) -> bool {
        self.added == 0 && self.removed == 0 && self.modified == 0
    }
}

struct Diff<'a, P> {
    space: &'a P,
    texts: &'a HostTexts<'a>,
    stats: DiffStats,
    output: String,
    branch: Vec<Id>,
}

impl<P: TriblePattern> Diff<'_, P> {
    fn tree(
        &mut self,
        left: Id,
        right: Id,
        left_name: &str,
        right_name: &str,
        path: &str,
    ) -> Result<(), String> {
        if left == right {
            return Ok(());
        }

        let left_is_dir = is_directory(self.space, left);
        let right_is_dir = is_directory(self.space, right);

        if !left_is_dir && !right_is_dir {
            let lsize = self.size(left)?;
            let rsize = self.size(right)?;
            let _ = writeln!(self.output, "  ~ {path}{left_name}  ({lsize} → {rsize})");
            self.stats.modified += 1;
            return Ok(());
        }

        if left_is_dir != right_is_dir {
            self.one('-', left, left_name, path)?;
            self.one('+', right, right_name, path)?;
            return Ok(());
        }

        if self.branch.contains(&left) || self.branch.contains(&right) {
            return Ok(());
        }
        let left_children = self.named_children(left)?;
        let right_children = self.named_children(right)?;
        let sub = format!("{path}{left_name}/");

        self.branch.extend([left, right]);
        let mut li = left_children.iter().peekable();
        let mut ri = right_children.iter().peekable();

        loop {
            let order = match (li.peek(), ri.peek()) {
                (None, None) => break,
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some((lname, _)), Some((rname, _))) => lname.cmp(rname),
            };
            match order {
                std::cmp::Ordering::Less => {
                    let (name, ids) = li.next().expect("peeked");
                    for id in ids {
                        self.one('-', *id, name, &sub)?;
                    }
                }
                std::cmp::Ordering::Greater => {
                    let (name, ids) = ri.next().expect("peeked");
                    for id in ids {
                        self.one('+', *id, name, &sub)?;
                    }
                }
                std::cmp::Ordering::Equal => {
                    let (name, lids) = li.next().expect("peeked");
                    let (_, rids) = ri.next().expect("peeked");
                    if lids.len() == 1 && rids.len() == 1 {
                        let lid = *lids.first().expect("one child");
                        let rid = *rids.first().expect("one child");
                        self.tree(lid, rid, name, name, &sub)?;
                    } else {
                        for id in lids.difference(rids) {
                            self.one('-', *id, name, &sub)?;
                        }
                        for id in rids.difference(lids) {
                            self.one('+', *id, name, &sub)?;
                        }
                    }
                }
            }
        }
        self.branch.truncate(self.branch.len() - 2);
        Ok(())
    }

    fn named_children(&self, id: Id) -> Result<BTreeMap<String, BTreeSet<Id>>, String> {
        let mut map: BTreeMap<String, BTreeSet<Id>> = BTreeMap::new();
        for cid in children_of(self.space, id) {
            for name in names_or_id(self.space, self.texts, cid)? {
                map.entry(name).or_default().insert(cid);
            }
        }
        Ok(map)
    }

    fn size(&self, id: Id) -> Result<String, String> {
        Ok(display(
            sizes_of(self.space, self.texts, id, "read compared file size")?,
            "0 B",
        ))
    }

    fn one(&mut self, sign: char, id: Id, name: &str, path: &str) -> Result<(), String> {
        if sign == '+' {
            self.stats.added += 1;
        } else {
            self.stats.removed += 1;
        }
        if is_directory(self.space, id) {
            let _ = writeln!(self.output, "  {sign} {path}{name}/");
            if self.branch.contains(&id) {
                return Ok(());
            }
            let sub = format!("{path}{name}/");
            self.branch.push(id);
            for cid in children_of(self.space, id) {
                for cname in names_or_id(self.space, self.texts, cid)? {
                    self.one(sign, cid, &cname, &sub)?;
                }
            }
            self.branch.pop();
        } else {
            let size = self.size(id)?;
            let _ = writeln!(self.output, "  {sign} {path}{name}  ({size})");
        }
        Ok(())
    }
}

// ── MCP tool entrypoints ────────────────────────────────────────────────────

fn require_string(host: &Host, name: &str) -> Result<String, String> {
    host.string(name)?
        .ok_or_else(|| format!("missing required argument `{name}`"))
}

fn tool_list(host: &Host) -> Result<String, String> {
    host.only_arguments(&["tags", "mime", "limit"])?;
    let limit = usize::try_from(host.integer("limit")?.unwrap_or(100))
        .map_err(|_| "limit must be non-negative")?;
    let mut truncated = false;
    let filter_tags = host.strings("tags")?;
    let filter_mime = host.string("mime")?;

    let space = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();

    let mut entries: Vec<(String, String, String, Vec<String>)> = Vec::new();
    'files: for (eid, h) in find!(
        (eid: Id, h: FileHandle),
        pattern!(&space, [{ ?eid @ metadata::tag: &KIND_FILE, file::content: ?h }])
    ) {
        // Filter by content handle across the file, ancestor directories, and
        // enclosing imports, so a file the filter drops costs no blob fetch.
        let bearers = tag_bearers_of(&space, eid);
        if !filter_tags.iter().all(|ft| {
            bearers
                .iter()
                .any(|&bearer| exists!(pattern!(&space, [{ bearer @ file::tag: ft.as_str() }])))
        }) {
            continue;
        }
        // Once at the row cap with no non-empty MIME filter, every tag-matching
        // file yields at least one row (`or_absent` supplies "?"), so confirm
        // truncation without reading its media-type, name, or tag blobs.
        if limit > 0
            && entries.len() >= limit
            && filter_mime.as_deref().is_none_or(str::is_empty)
        {
            truncated = true;
            break;
        }
        let mimes: Vec<String> = or_absent(media_types_of(&space, &texts, eid)?, "?")
            .into_iter()
            .filter(|mime| {
                filter_mime
                    .as_deref()
                    .is_none_or(|prefix| mime.starts_with(prefix))
            })
            .collect();
        if mimes.is_empty() {
            continue;
        }
        if limit > 0 && entries.len() >= limit {
            truncated = true;
            break;
        }
        let names = or_absent(names_of(&space, &texts, eid)?, "?");
        let tags = tags_of_bearers(&space, &texts, &bearers, &filter_tags);

        let hash = content_hash_hex(h);
        for mime in &mimes {
            for name in &names {
                if limit > 0 && entries.len() >= limit {
                    truncated = true;
                    break 'files;
                }
                entries.push((hash.clone(), name.clone(), mime.clone(), tags.clone()));
            }
        }
    }

    entries.sort_by(|a, b| a.1.cmp(&b.1));

    if entries.is_empty() {
        return Ok("(no files)\n".to_owned());
    }

    let mut output = String::new();
    for (hash, fname, mime, tags) in &entries {
        let tag_str = if tags.is_empty() {
            String::new()
        } else {
            format!("  [{}]", tags.join(", "))
        };
        let _ = writeln!(output, "{hash}  {fname}  {mime}{tag_str}");
    }
    if truncated {
        let _ = writeln!(
            output,
            "(showing first {} matching file row(s); more exist — filter by tags/mime or pass limit=0 for all)",
            entries.len()
        );
    }
    Ok(output)
}

fn tool_show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id"])?;
    let id = require_string(host, "id")?;

    let space = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let eid = resolve_selector(&space, &id)?;
    let mut output = String::new();
    let mut kinds = 0usize;

    if is_file(&space, eid) {
        kinds += 1;
        let contents = contents_of(&space, eid);
        let mut sizes = Vec::with_capacity(contents.len());
        for &h in &contents {
            sizes.push(human_size(read_bytes_len(
                &texts,
                h,
                "read selected file size",
            )?));
        }
        let _ = writeln!(output, "Type:     file");
        for hash in or_absent(contents.iter().map(|h| content_hash_hex(*h)).collect(), "?") {
            let _ = writeln!(output, "Hash:     {hash}");
        }
        let _ = writeln!(output, "Entity:   {}", fmt_id(eid));
        for name in or_absent(names_of(&space, &texts, eid)?, "?") {
            let _ = writeln!(output, "Name:     {name}");
        }
        for mime in or_absent(media_types_of(&space, &texts, eid)?, "?") {
            let _ = writeln!(output, "MIME:     {mime}");
        }
        match sizes.as_slice() {
            [] => {
                let _ = writeln!(output, "Size:     ?");
            }
            [size] => {
                let _ = writeln!(output, "Size:     {size}");
            }
            _ => {
                for (h, size) in contents.iter().zip(&sizes) {
                    let _ = writeln!(output, "Size:     {size}  ({})", content_hash_hex(*h));
                }
            }
        }
    }
    if is_directory(&space, eid) {
        kinds += 1;
        let children = children_of(&space, eid);
        let _ = writeln!(output, "Type:     directory");
        let _ = writeln!(output, "Entity:   {}", fmt_id(eid));
        for name in or_absent(names_of(&space, &texts, eid)?, "?") {
            let _ = writeln!(output, "Name:     {name}");
        }
        let _ = writeln!(output, "Children: {}", children.len());
    }
    if is_import(&space, eid) {
        kinds += 1;
        let sources = source_paths_of(&space, &texts, eid)?;
        let _ = writeln!(output, "Type:     import");
        let _ = writeln!(output, "Entity:   {}", fmt_id(eid));
        for root in roots_of(&space, eid) {
            let _ = writeln!(output, "Root:     {}", fmt_id(root));
        }
        for t in imported_at_of(&space, eid) {
            let _ = writeln!(output, "Imported: {}", format_date(t));
        }
        for s in sources {
            let _ = writeln!(output, "Source:   {s}");
        }
    }
    if kinds == 0 {
        return Err(format!("unknown entity kind for '{id}'"));
    }

    let tags = tags_of(&space, &texts, eid, &[]);
    if !tags.is_empty() {
        let _ = writeln!(output, "Tags:     {}", tags.join(", "));
    }
    Ok(output)
}

fn tool_tag(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "name"])?;
    let id = require_string(host, "id")?;
    let tag_name = require_string(host, "name")?;

    let space = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let eid = resolve_selector(&space, &id)?;

    if exists!(pattern!(&space, [{ eid @ file::tag: tag_name.as_str() }])) {
        return Ok(format!("Tag '{tag_name}' already present.\n"));
    }

    let name = display(names_of(&space, &texts, eid)?, &fmt_id(eid));
    let change = entity! { ExclusiveId::force_ref(&eid) @ file::tag: tag_name.as_str() };
    host.stage_fragment(DEFAULT_SCOPE_ID, &change)?;
    Ok(format!("Tagged {name} with '{tag_name}'\n"))
}

struct SearchHit {
    holder: String,
    content: String,
    name: String,
    media_type: String,
    tags: Vec<String>,
}

fn tool_search(host: &Host) -> Result<String, String> {
    host.only_arguments(&["query"])?;
    let query = require_string(host, "query")?;

    let space = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let needle = query.to_lowercase();

    let mut hits = Vec::new();
    let mut seen = BTreeSet::new();
    for (eid, h) in find!(
        (eid: Id, h: FileHandle),
        pattern!(&space, [{ ?eid @ metadata::tag: &KIND_FILE, file::content: ?h }])
    ) {
        let names = or_absent(names_of(&space, &texts, eid)?, "?");
        let mimes = or_absent(media_types_of(&space, &texts, eid)?, "?");
        let bearers = tag_bearers_of(&space, eid);
        let tags = texts_of(
            &texts,
            tag_handles_of(&space, &bearers),
            "read file search tag",
        )?;
        let tag_match = tags.iter().any(|t| t.to_lowercase().contains(&needle));
        for mime in &mimes {
            for name in &names {
                if (name.to_lowercase().contains(&needle)
                    || mime.to_lowercase().contains(&needle)
                    || tag_match)
                    && seen.insert((eid, h, name.clone(), mime.clone(), tags.clone()))
                {
                    hits.push(SearchHit {
                        holder: fmt_id(eid),
                        content: content_hash_hex(h),
                        name: name.clone(),
                        media_type: mime.clone(),
                        tags: tags.clone(),
                    });
                }
            }
        }
    }
    hits.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then(a.holder.cmp(&b.holder))
            .then(a.content.cmp(&b.content))
            .then(a.media_type.cmp(&b.media_type))
            .then(a.tags.cmp(&b.tags))
    });

    if hits.is_empty() {
        return Ok(format!("No files matching '{query}'\n"));
    }
    let mut output = String::new();
    for hit in hits {
        let tag_str = if hit.tags.is_empty() {
            String::new()
        } else {
            format!("  [{}]", hit.tags.join(", "))
        };
        let _ = writeln!(
            output,
            "{}  {}  {}{}",
            hit.content, hit.name, hit.media_type, tag_str
        );
    }
    Ok(output)
}

fn tool_imports(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    let space = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();

    let mut imports: Vec<(i128, Id, Option<String>, Vec<String>)> = Vec::new();
    for (eid,) in find!(
        (eid: Id),
        pattern!(&space, [{ ?eid @ metadata::tag: &KIND_IMPORT }])
    ) {
        let mut times = imported_at_of(&space, eid);
        if times.is_empty() {
            times.push(0);
        }
        let mut sources: Vec<Option<String>> = source_paths_of(&space, &texts, eid)?
            .into_iter()
            .map(Some)
            .collect();
        if sources.is_empty() {
            sources.push(None);
        }
        let tags = tags_of(&space, &texts, eid, &[]);
        for ts in &times {
            for src in &sources {
                imports.push((*ts, eid, src.clone(), tags.clone()));
            }
        }
    }

    imports.sort_by(|a, b| b.0.cmp(&a.0));

    if imports.is_empty() {
        return Ok("(no imports)\n".to_owned());
    }

    let mut output = String::new();
    for (ts, eid, src, tags) in &imports {
        let date = if *ts > 0 {
            format_date(*ts)
        } else {
            "?".to_owned()
        };
        let src_str = src.as_deref().unwrap_or("?");
        let tag_str = if tags.is_empty() {
            String::new()
        } else {
            format!("  [{}]", tags.join(", "))
        };
        let _ = writeln!(
            output,
            "{}  {date}  {src_str}{tag_str}",
            &fmt_id(*eid)[..12]
        );
    }
    Ok(output)
}

/// Companion of files_imports, not a separate tool. Only the host opens a root.
fn imports_view(host: &Host) -> Result<String, String> {
    use std::cmp::Reverse;

    host.only_arguments(&[])?;
    let space = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    // Same typed readings and tie order as the Files browser. Only keep the
    // newest page for this invocation, before fetching any path text.
    const ROW_LIMIT: usize = 20;
    const LABEL_BYTES: usize = 4096;
    let mut newest = BTreeSet::new();
    for (import, time, path, root) in find!(
        (import: Id, time: Inline<NsTAIInterval>, path: TextHandle, root: Id),
        and!(
            pattern!(&space, [{ ?import @
                metadata::tag: &KIND_IMPORT,
                file::imported_at: ?time,
                file::source_path: ?path,
                file::root: ?root,
            }]),
            // A root whose own facts have not arrived has no OPEN action yet.
            or!(
                pattern!(&space, [{ ?root @ metadata::tag: &KIND_FILE }]),
                pattern!(&space, [{ ?root @ metadata::tag: &KIND_DIRECTORY }]),
            )
        )
    ) {
        let interval: Result<(i128, i128), _> = time.try_from_inline();
        let Ok((start, _)) = interval else { continue };
        newest.insert((Reverse(start), Reverse(import), path.raw, root));
        if newest.len() > ROW_LIMIT {
            newest.pop_last();
        }
    }

    for (Reverse(start), Reverse(import), path, root) in newest {
        let bytes = texts
            .try_get_raw(path)
            .map_err(|e| format!("read import path: {e:?}"))?;
        let path = bytes
            .as_ref()
            .and_then(|b| std::str::from_utf8(b.as_ref()).ok())
            .unwrap_or("(path unavailable)");
        let mut label = format!("{}  ", format_date(start));
        if path.len() > LABEL_BYTES - label.len() {
            let mut end = LABEL_BYTES - label.len() - '…'.len_utf8();
            while !path.is_char_boundary(end) {
                end -= 1;
            }
            label.push_str(&path[..end]);
            label.push('…');
        } else {
            label.push_str(path);
        }
        host.view_file(import, root, &label)?;
    }
    Ok(String::new())
}

fn tool_tree(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "depth"])?;
    let id = require_string(host, "id")?;
    let max_depth = match host.integer("depth")? {
        None => None,
        Some(v) if v < 0 => {
            return Err("argument `depth` must be a non-negative integer".to_owned())
        }
        Some(v) => {
            Some(usize::try_from(v).map_err(|_| "argument `depth` out of range".to_owned())?)
        }
    };

    let space = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let eid = resolve_selector(&space, &id)?;
    let roots = if is_import(&space, eid) {
        let roots = roots_of(&space, eid);
        if roots.is_empty() {
            return Err("import has no root".to_owned());
        }
        roots
    } else {
        vec![eid]
    };

    let mut output = String::new();
    for root in roots {
        let name = display(names_of(&space, &texts, root)?, &fmt_id(root));
        print_tree(
            &space,
            &texts,
            root,
            &name,
            "",
            "",
            max_depth,
            &mut Vec::new(),
            &mut output,
        )?;
    }
    Ok(output)
}

fn tool_resolve(host: &Host) -> Result<String, String> {
    host.only_arguments(&["selectors"])?;
    let selectors = host
        .optional_strings_at(&["selectors"])?
        .ok_or_else(|| "missing required argument `selectors`".to_owned())?;

    let space = host.facts(DEFAULT_SCOPE_ID);
    let mut output = String::new();
    let mut resolved = 0usize;
    for selector in &selectors {
        match resolve_reference(&space, selector) {
            Ok(reference) => {
                let _ = writeln!(output, "{selector}\tfiles:{}", reference.hex());
                resolved += 1;
            }
            Err(error) => host.note(&format!("UNRESOLVED: {selector} — {error}")),
        }
    }
    if resolved != selectors.len() {
        host.note(&format!(
            "{resolved} resolved, {} unresolved",
            selectors.len() - resolved
        ));
    }
    Ok(output)
}

fn tool_diff(host: &Host) -> Result<String, String> {
    host.only_arguments(&["left", "right"])?;
    let left_id = require_string(host, "left")?;
    let right_id = require_string(host, "right")?;

    let space = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let left = selected_target(&space, &left_id)?;
    let right = selected_target(&space, &right_id)?;

    if left == right {
        return Ok("Identical (same entity).\n".to_owned());
    }

    let mut diff = Diff {
        space: &space,
        texts: &texts,
        stats: DiffStats::default(),
        output: String::new(),
        branch: Vec::new(),
    };
    let left_name = display(names_of(&space, &texts, left)?, "?");
    let right_name = display(names_of(&space, &texts, right)?, "?");
    diff.tree(left, right, &left_name, &right_name, "")?;
    let Diff {
        stats, mut output, ..
    } = diff;

    if stats.is_empty() {
        let _ = writeln!(output, "No differences.");
    } else {
        let _ = writeln!(
            output,
            "\n{} added, {} removed, {} modified",
            stats.added, stats.removed, stats.modified,
        );
    }
    Ok(output)
}
