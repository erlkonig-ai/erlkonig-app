//! Pure-pile Knowledge queries, tags and revision mutations.
//! Typst validation, indexed search and filesystem operations stay hosted.
//!
//! Preserves exact open-world TribleSpace revision-DAG semantics: native +
//! legacy `KIND_VERSION_ID` revisions, fork banners vs `--exact`, supersedes
//! cycles, `KIND_SOURCE_PROVENANCE` original-source citations, backlink tag
//! and relation-type filters, optional Relations writer labels on
//! `knowledge_history` (falling back to hex IDs when `RELATIONS` is absent),
//! `FrontierModel` link audits and legacy-anchor diagnostics, `knowledge_check`
//! observations via `Host::note`, tolerant reads with unread-foundation notes,
//! and strict complete-read writes via `Host::require_complete`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use erlkonig_guest::{Host, HostTexts, NodeAuthor};
use triblespace::core::attestation;
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::macros::{entity, exists, find, id_hex, pattern};
use triblespace::prelude::{
    attributes,
    blobencodings::{RawBytes, UTF8String},
    inlineencodings::{self, Blake3, GenId, Handle, Hash, NsTAIInterval},
    Attribute, ExclusiveId, Fragment, Inline,
};

type TextHandle = Inline<Handle<UTF8String>>;
type ContentHandle = Inline<Handle<RawBytes>>;
type IntervalValue = Inline<NsTAIInterval>;

// Mirror `archive::author` so `#[path = ".../relations.rs"]` compiles cleanly
// without pulling `triblespace_search` into `RustDepKit`.
mod schemas {
    pub mod archive {
        pub mod archive {
            use triblespace::prelude::{attributes, inlineencodings};
            attributes! {
                /// Generic author relation from `faculties/src/schemas/archive.rs`.
                "838CC157FFDD37C6AC7CC5A472E43ADB" unsafe as pub author: inlineencodings::GenId;
            }
        }
    }
}

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/relations.rs"]
mod relations_schema;

const DEFAULT_SCOPE_ID: Id = id_hex!("5E2E291C8CD660400D807E916EDEAF1D");
const FILES_SCOPE_ID: Id = id_hex!("56002AB0A2A7D56753EE20C61900BFB0");
const KIND_FILE: Id = id_hex!("1F9C9DCA69504452F318BA11E81D47D1");
const KIND_DIRECTORY: Id = id_hex!("58CDFCBA4E4B91979766D50FB18777B5");
const KIND_IMPORT: Id = id_hex!("89655D039A90634F09207BFEB5BE65AD");
const KIND_VERSION_ID: Id = id_hex!("1AA0310347EDFED7874E8BFECC6438CF");
const TAG_ARCHIVED_ID: Id = id_hex!("480CB6A663C709478A26A8B49F366C3F");
const KIND_REVISION: Id = id_hex!("F2442F00FB816AE01EC450AA5FFE806F");
const KIND_AUTHORSHIP: Id = id_hex!("46130A9EC858D471273BAB519C6FE01A");
const KIND_SOURCE_PROVENANCE: Id = id_hex!("02B3830DB64357ED4D6A6AA6ABCCF271");

const TAG_SPECS: [(Id, &str); 9] = [
    (KIND_VERSION_ID, "version"),
    (id_hex!("1A7FB717FBFCA81CA3AA7D3D186ACC8F"), "hypothesis"),
    (id_hex!("72CE6B03E39A8AAC37BC0C4015ED54E2"), "critique"),
    (id_hex!("243AE22C5E020F61EBBC8C0481BF05A4"), "finding"),
    (id_hex!("8871C1709EBFCDD2588369003D3964DE"), "paper"),
    (id_hex!("7D58EBA4E1E4A1EF868C3C4A58AEC22E"), "source"),
    (id_hex!("C86BCF906D270403A0A2083BB95B3552"), "concept"),
    (id_hex!("F8172CC4E495817AB52D2920199EF4BD"), "experiment"),
    (TAG_ARCHIVED_ID, "archived"),
];

mod attrs {
    use super::*;
    attributes! {
        /// Anchored author key attribute from `faculties/src/schemas/wiki.rs`.
        "0D7FAA32A1A29A1D77D8498227416D53" as pub author_key: inlineencodings::Handle<triblespace::core::signing::SigningPublicKey>;
        /// Anchored revision relation from `faculties/src/schemas/wiki.rs`.
        "FF2DD2D2E71E8CD4AC45C0667FECAF4A" as pub revision: inlineencodings::GenId;
        /// Exact mirror of `faculties/src/schemas/wiki.rs` `attrs::fragment`.
        "EBFC56D50B748E38A14F5FC768F1B9C1" unsafe as pub fragment: inlineencodings::GenId;
        /// Exact mirror of `faculties/src/schemas/wiki.rs` `attrs::content`.
        "6DBBE746B7DD7A4793CA098AB882F553" unsafe as pub content: inlineencodings::Handle<UTF8String>;
        /// Exact mirror of `faculties/src/schemas/wiki.rs` `attrs::title`.
        "78BABEF1792531A2E51A372D96FE5F3E" unsafe as pub title: inlineencodings::Handle<UTF8String>;
        /// Exact mirror of `faculties/src/schemas/wiki.rs` `attrs::references_file_content`.
        "C61CA2F2A70103FD79E97C2F88B854D8" unsafe as pub references_file_content: inlineencodings::Handle<RawBytes>;
    }
    pub use crate::schemas::archive::archive::author;
}

mod file_attrs {
    use super::*;
    attributes! {
        /// Exact mirror of `faculties/src/schemas/files.rs` `file::content`
        /// used by `knowledge_fix_truncated` to resolve short `files:` prefixes.
        "C1E3A12230595280F22ABEB8733D082C" unsafe as pub content: inlineencodings::Handle<RawBytes>;
    }
}

erlkonig_guest::export_faculty! {
    "erlkonig_knowledge_show" => tool_show,
    "erlkonig_knowledge_list" => tool_list,
    "erlkonig_knowledge_history" => tool_history,
    "erlkonig_knowledge_diff" => tool_diff,
    "erlkonig_knowledge_tag_list" => tool_tag_list,
    "erlkonig_knowledge_tag_mint" => tool_tag_mint,
    "erlkonig_knowledge_links" => tool_links,
    "erlkonig_knowledge_check" => tool_check,
    "erlkonig_knowledge_fix_truncated" => tool_fix_truncated,
    "erlkonig_knowledge_archive" => tool_archive,
    "erlkonig_knowledge_restore" => tool_restore,
    "erlkonig_knowledge_revert" => tool_revert,
    "erlkonig_knowledge_tag_add" => tool_tag_add,
    "erlkonig_knowledge_tag_remove" => tool_tag_remove,
}

// ── Text, hex, and link helpers ─────────────────────────────────────────────

fn hex_32(bytes: [u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn read_text(texts: &HostTexts<'_>, handle: TextHandle) -> Result<String, String> {
    let Some(bytes) = texts
        .try_get_raw(handle.raw)
        .map_err(|error| format!("{error:?}"))?
    else {
        return Err(format!(
            "read Knowledge text payload {}",
            hex_32(handle.raw)
        ));
    };
    String::from_utf8(bytes.to_vec()).map_err(|error| {
        format!(
            "read Knowledge text payload {}: invalid UTF-8 ({error})",
            hex_32(handle.raw)
        )
    })
}

fn try_read_text(texts: &HostTexts<'_>, handle: TextHandle) -> Option<String> {
    let bytes = texts.try_get_raw(handle.raw).ok()??;
    String::from_utf8(bytes.to_vec()).ok()
}

fn short(value: &str, chars: usize) -> String {
    value.chars().take(chars).collect()
}

/// Pure-Rust scanner matching `faculties/src/schemas/wiki.rs::extract_link_targets`
/// and `backlink_summaries`:
/// `#link("(?:wiki|knowledge):(?:(?P<kind>[A-Za-z_][A-Za-z0-9_]*):)?(?P<id>[0-9A-Fa-f]{32})")`.
///
/// Returns `(lowercase_hex, optional_lowercase_kind)` for every match in order.
fn scan_links(content: &str) -> Vec<(String, Option<String>)> {
    const NEEDLE: &[u8] = b"#link(\"";
    let bytes = content.as_bytes();
    let mut hits = Vec::new();
    let mut i = 0usize;
    while i + NEEDLE.len() <= bytes.len() {
        if &bytes[i..i + NEEDLE.len()] != NEEDLE {
            i += 1;
            continue;
        }
        let after_open = i + NEEDLE.len();
        let after_scheme = if bytes[after_open..].starts_with(b"wiki:") {
            after_open + b"wiki:".len()
        } else if bytes[after_open..].starts_with(b"knowledge:") {
            after_open + b"knowledge:".len()
        } else {
            i += 1;
            continue;
        };

        // Match optional `[A-Za-z_][A-Za-z0-9_]*:` prefix first (greedy regex semantics),
        // or bare 32-hex directly after scheme.
        let mut matched: Option<(String, Option<String>, usize)> = None;

        // First try direct 32-hex after scheme (a 32-hex followed by `")` has no `:`).
        if after_scheme + 34 <= bytes.len()
            && bytes[after_scheme..after_scheme + 32]
                .iter()
                .all(|b| b.is_ascii_hexdigit())
            && &bytes[after_scheme + 32..after_scheme + 34] == b"\")"
        {
            let hex = std::str::from_utf8(&bytes[after_scheme..after_scheme + 32])
                .expect("ascii hex")
                .to_ascii_lowercase();
            matched = Some((hex, None, after_scheme + 34));
        } else if after_scheme < bytes.len()
            && (bytes[after_scheme].is_ascii_alphabetic() || bytes[after_scheme] == b'_')
        {
            let mut j = after_scheme + 1;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if j < bytes.len()
                && bytes[j] == b':'
                && j + 1 + 34 <= bytes.len()
                && bytes[j + 1..j + 1 + 32]
                    .iter()
                    .all(|b| b.is_ascii_hexdigit())
                && &bytes[j + 1 + 32..j + 1 + 34] == b"\")"
            {
                let kind = std::str::from_utf8(&bytes[after_scheme..j])
                    .expect("ascii kind")
                    .to_ascii_lowercase();
                let hex = std::str::from_utf8(&bytes[j + 1..j + 1 + 32])
                    .expect("ascii hex")
                    .to_ascii_lowercase();
                matched = Some((hex, Some(kind), j + 1 + 34));
            }
        }

        if let Some((hex, kind, end)) = matched {
            hits.push((hex, kind));
            i = end;
        } else {
            i += 1;
        }
    }
    hits
}

fn extract_link_targets_hex(content: &str) -> Vec<String> {
    let mut raw: Vec<String> = scan_links(content)
        .into_iter()
        .map(|(hex, _)| hex)
        .collect();
    raw.sort();
    raw.dedup();
    raw
}

fn extract_link_targets(content: &str) -> Vec<Id> {
    extract_link_targets_hex(content)
        .into_iter()
        .filter_map(|raw| Id::from_hex(&raw))
        .collect()
}

// ── Knowledge revision-DAG model ────────────────────────────────────────────

#[derive(Clone, Debug, Eq, PartialEq)]
struct AuthorshipRecord {
    id: Id,
    author: Option<Id>,
    authored_at: Option<IntervalValue>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RevisionRecord {
    id: Id,
    title: TextHandle,
    content: TextHandle,
    tags: BTreeSet<Id>,
    supersedes: BTreeSet<Id>,
    author: Option<Id>,
    native: bool,
    legacy_created_at: BTreeSet<IntervalValue>,
    authorships: Vec<AuthorshipRecord>,
}

impl RevisionRecord {
    fn authored_at(&self) -> Option<IntervalValue> {
        if self.native {
            self.authorships
                .iter()
                .filter_map(|record| record.authored_at)
                .min_by_key(|value| value.raw)
        } else {
            self.legacy_created_at.last().copied()
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct EntryRecord {
    roots: Vec<Id>,
    members: Vec<Id>,
    frontier: Vec<RevisionRecord>,
}

impl EntryRecord {
    fn label(&self) -> Id {
        *self
            .roots
            .first()
            .or_else(|| self.members.first())
            .expect("an entry has at least one member")
    }
}

fn id_values<P: TriblePattern>(
    facts: &P,
    entity: Id,
    attribute: &Attribute<GenId>,
) -> BTreeSet<Id> {
    find!(value: Id, pattern!(facts, [{ entity @ attribute: ?value }])).collect()
}

fn interval_values<P: TriblePattern>(
    facts: &P,
    entity: Id,
    attribute: &Attribute<NsTAIInterval>,
) -> BTreeSet<IntervalValue> {
    find!(value: IntervalValue, pattern!(facts, [{ entity @ attribute: ?value }])).collect()
}

fn optional_values<T: Copy + Ord>(values: BTreeSet<T>) -> Vec<Option<T>> {
    if values.is_empty() {
        vec![None]
    } else {
        values.into_iter().map(Some).collect()
    }
}

fn revision_ids<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    let native = find!(
        id: Id,
        pattern!(facts, [{
            ?id @ metadata::tag: &KIND_REVISION,
            attrs::title: _?title,
            attrs::content: _?content,
            attrs::author: _?author,
        }])
    );
    let legacy = find!(
        id: Id,
        pattern!(facts, [{
            ?id @ metadata::tag: &KIND_VERSION_ID,
            attrs::title: _?title,
            attrs::content: _?content,
        }])
    );
    native.chain(legacy).collect()
}

fn is_revision<P: TriblePattern>(facts: &P, id: Id) -> bool {
    exists!(
        (),
        pattern!(facts, [{
            id @ metadata::tag: &KIND_REVISION,
            attrs::title: _?title,
            attrs::content: _?content,
            attrs::author: _?author,
        }])
    ) || exists!(
        (),
        pattern!(facts, [{
            id @ metadata::tag: &KIND_VERSION_ID,
            attrs::title: _?title,
            attrs::content: _?content,
        }])
    )
}

fn query_authorships<P: TriblePattern>(facts: &P, revision: Id) -> Vec<AuthorshipRecord> {
    let ids: BTreeSet<Id> = find!(
        id: Id,
        pattern!(facts, [{
            ?id @ metadata::tag: &KIND_AUTHORSHIP,
            attrs::revision: &revision,
        }])
    )
    .collect();
    let mut records = Vec::new();
    for id in ids {
        let authors = optional_values(id_values(facts, id, &attrs::author));
        let times = optional_values(interval_values(facts, id, &metadata::created_at));
        for author in &authors {
            for authored_at in &times {
                records.push(AuthorshipRecord {
                    id,
                    author: *author,
                    authored_at: *authored_at,
                });
            }
        }
    }
    records.sort_by_key(|record| (record.id, record.author, record.authored_at));
    records
}

fn revision_records<P: TriblePattern>(facts: &P, id: Id) -> Vec<RevisionRecord> {
    let title_content: BTreeSet<(TextHandle, TextHandle)> = find!(
        (title: TextHandle, content: TextHandle),
        pattern!(facts, [{ id @ attrs::title: ?title, attrs::content: ?content }])
    )
    .collect();
    if title_content.is_empty() {
        return Vec::new();
    }

    let mut tags = id_values(facts, id, &metadata::tag);
    tags.remove(&KIND_REVISION);
    tags.remove(&KIND_VERSION_ID);
    let supersedes = id_values(facts, id, &metadata::supersedes);
    let authorships = query_authorships(facts, id);
    let legacy_created_at = interval_values(facts, id, &metadata::created_at);
    let authors = id_values(facts, id, &attrs::author);
    let native = exists!(
        (),
        pattern!(facts, [{ id @ metadata::tag: &KIND_REVISION }])
    );
    let legacy = exists!(
        (),
        pattern!(facts, [{ id @ metadata::tag: &KIND_VERSION_ID }])
    );
    let mut records = Vec::new();

    if native {
        for (title, content) in &title_content {
            for author in &authors {
                records.push(RevisionRecord {
                    id,
                    title: *title,
                    content: *content,
                    tags: tags.clone(),
                    supersedes: supersedes.clone(),
                    author: Some(*author),
                    native: true,
                    legacy_created_at: BTreeSet::new(),
                    authorships: authorships.clone(),
                });
            }
        }
    }
    if legacy {
        for (title, content) in &title_content {
            for author in optional_values(authors.clone()) {
                records.push(RevisionRecord {
                    id,
                    title: *title,
                    content: *content,
                    tags: tags.clone(),
                    supersedes: supersedes.clone(),
                    author,
                    native: false,
                    legacy_created_at: legacy_created_at.clone(),
                    authorships: authorships.clone(),
                });
            }
        }
    }
    records
}

fn adjacent_revisions<P: TriblePattern>(facts: &P, revision: Id) -> BTreeSet<Id> {
    let predecessors = find!(
        id: Id,
        pattern!(facts, [{ revision @ metadata::supersedes: ?id }])
    );
    let successors = find!(
        id: Id,
        pattern!(facts, [{ ?id @ metadata::supersedes: &revision }])
    );
    predecessors
        .chain(successors)
        .filter(|id| is_revision(facts, *id))
        .collect()
}

fn entry_members<P: TriblePattern>(facts: &P, seed: Id) -> Option<BTreeSet<Id>> {
    if !is_revision(facts, seed) {
        return None;
    }
    let mut members = BTreeSet::from([seed]);
    let mut pending = vec![seed];
    while let Some(current) = pending.pop() {
        for adjacent in adjacent_revisions(facts, current) {
            if members.insert(adjacent) {
                pending.push(adjacent);
            }
        }
    }
    Some(members)
}

fn is_superseded<P: TriblePattern>(facts: &P, id: Id) -> bool {
    exists!((), pattern!(facts, [{ _?any @ metadata::supersedes: &id }]))
}

fn entry<P: TriblePattern>(facts: &P, seed: Id) -> Option<EntryRecord> {
    let member_set = entry_members(facts, seed)?;
    let roots: Vec<Id> = member_set
        .iter()
        .copied()
        .filter(|id| id_values(facts, *id, &metadata::supersedes).is_disjoint(&member_set))
        .collect();
    let members: Vec<Id> = member_set.into_iter().collect();
    let frontier: Vec<RevisionRecord> = members
        .iter()
        .copied()
        .filter(|id| !is_superseded(facts, *id))
        .flat_map(|id| revision_records(facts, id))
        .collect();
    Some(EntryRecord {
        roots,
        members,
        frontier,
    })
}

fn entries<P: TriblePattern>(facts: &P) -> Vec<EntryRecord> {
    let superseded: BTreeSet<Id> = find!(
        target: Id,
        pattern!(facts, [{ _?any @ metadata::supersedes: ?target }])
    )
    .collect();
    let mut remaining = revision_ids(facts);
    let mut result = Vec::new();
    while let Some(seed) = remaining.pop_first() {
        let Some(member_set) = entry_members(facts, seed) else {
            continue;
        };
        for member in &member_set {
            remaining.remove(member);
        }
        let roots: Vec<Id> = member_set
            .iter()
            .copied()
            .filter(|id| id_values(facts, *id, &metadata::supersedes).is_disjoint(&member_set))
            .collect();
        let members: Vec<Id> = member_set.into_iter().collect();
        let frontier: Vec<RevisionRecord> = members
            .iter()
            .copied()
            .filter(|id| !superseded.contains(id))
            .flat_map(|id| revision_records(facts, id))
            .collect();
        result.push(EntryRecord {
            roots,
            members,
            frontier,
        });
    }
    result.sort_by_key(EntryRecord::label);
    result
}

fn entry_history<P: TriblePattern>(facts: &P, entry: &EntryRecord) -> Vec<RevisionRecord> {
    let members: BTreeSet<Id> = entry.members.iter().copied().collect();
    let mut emitted = BTreeSet::new();
    let mut output = Vec::new();
    while emitted.len() < members.len() {
        let mut ready: Vec<Id> = members
            .iter()
            .copied()
            .filter(|id| !emitted.contains(id))
            .filter(|id| {
                id_values(facts, *id, &metadata::supersedes)
                    .intersection(&members)
                    .all(|predecessor| emitted.contains(predecessor))
            })
            .collect();
        let order = |id: &Id| {
            let authored_at = revision_records(facts, *id)
                .into_iter()
                .filter_map(|record| record.authored_at().map(|value| value.raw))
                .min();
            (authored_at, *id)
        };
        if ready.is_empty() {
            let stuck = members
                .iter()
                .copied()
                .filter(|id| !emitted.contains(id))
                .min_by_key(order)
                .expect("an unemitted member remains");
            ready.push(stuck);
        }
        ready.sort_by_key(order);
        for id in ready {
            emitted.insert(id);
            output.extend(revision_records(facts, id));
        }
    }
    output
}

fn resolve_prefix<P: TriblePattern>(facts: &P, raw: &str) -> Result<Id, String> {
    let clean = raw.trim().to_ascii_lowercase();
    if clean.is_empty() || clean.len() > 32 || !clean.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("invalid Knowledge selector '{raw}'"));
    }
    let candidates = revision_ids(facts);
    let matches: Vec<Id> = candidates
        .into_iter()
        .filter(|id| format!("{id:x}").starts_with(&clean))
        .collect();
    match matches.as_slice() {
        [] => Err(format!("no Knowledge id matches '{raw}'")),
        [only] => Ok(*only),
        many => Err(format!(
            "ambiguous Knowledge id '{raw}' ({} matches)",
            many.len()
        )),
    }
}

fn selector_revisions<P: TriblePattern>(
    facts: &P,
    selector: Id,
    follow_frontier: bool,
) -> Result<Vec<RevisionRecord>, String> {
    let revisions = revision_records(facts, selector);
    if revisions.is_empty() {
        return Err(format!("unknown Knowledge selector {selector:x}"));
    }
    let frontier = if follow_frontier {
        entry(facts, selector)
            .expect("queryable revision belongs to one entry")
            .frontier
    } else {
        Vec::new()
    };
    Ok(if frontier.is_empty() {
        revisions
    } else {
        frontier
    })
}

fn mutation_entry<P: TriblePattern>(facts: &P, raw: &str) -> Result<EntryRecord, String> {
    let selector = resolve_prefix(facts, raw)?;
    entry(facts, selector).ok_or_else(|| format!("unknown Knowledge selector {selector:x}"))
}

// ── Tags ────────────────────────────────────────────────────────────────────

fn intrinsic_tag_id(handle: TextHandle) -> Id {
    entity! { metadata::name: handle }
        .root()
        .expect("intrinsic tag root")
}

fn is_tag_entity<P: TriblePattern>(facts: &P, id: Id, handle: TextHandle) -> bool {
    if TAG_SPECS.iter().any(|(spec_id, _)| *spec_id == id) || id == intrinsic_tag_id(handle) {
        return true;
    }
    if id == KIND_REVISION || id == KIND_VERSION_ID {
        return false;
    }
    exists!(
        (),
        pattern!(facts, [{ _?rev @ metadata::tag: &KIND_REVISION, metadata::tag: id }])
    ) || exists!(
        (),
        pattern!(facts, [{ _?rev @ metadata::tag: &KIND_VERSION_ID, metadata::tag: id }])
    )
}

fn tag_display_name<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    id: Id,
) -> Result<String, String> {
    let mut names = BTreeSet::new();
    for handle in find!(
        handle: TextHandle,
        pattern!(facts, [{ id @ metadata::name: ?handle }])
    ) {
        names.insert(read_text(texts, handle)?);
    }
    Ok(if names.is_empty() {
        TAG_SPECS
            .iter()
            .find_map(|(known, label)| (*known == id).then_some((*label).to_owned()))
            .unwrap_or_else(|| format!("{id:x}"))
    } else {
        names.into_iter().collect::<Vec<_>>().join(" / ")
    })
}

fn format_tags<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    tags: &BTreeSet<Id>,
) -> Result<String, String> {
    let mut names = Vec::new();
    for &tag in tags {
        names.push(tag_display_name(facts, texts, tag)?);
    }
    Ok(if names.is_empty() {
        String::new()
    } else {
        format!(" [{}]", names.join(", "))
    })
}

fn tag_ids_named<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    wanted: &str,
) -> Result<BTreeSet<Id>, String> {
    let wanted = wanted.trim().to_lowercase();
    let mut ids = BTreeSet::new();
    for (id, handle) in find!(
        (id: Id, handle: TextHandle),
        pattern!(facts, [{ ?id @ metadata::name: ?handle }])
    ) {
        if !is_tag_entity(facts, id, handle) {
            continue;
        }
        if read_text(texts, handle)?.to_lowercase() == wanted {
            ids.insert(id);
        }
    }
    Ok(ids)
}

fn is_spec_tag_id(id: Id) -> bool {
    TAG_SPECS.iter().any(|(spec_id, _)| *spec_id == id)
}

fn spec_tag_id(normalized: &str) -> Option<Id> {
    TAG_SPECS
        .iter()
        .find_map(|(spec_id, label)| (*label == normalized).then_some(*spec_id))
}

fn eligible_tag_ids(ids: &BTreeSet<Id>, normalized: &str) -> BTreeSet<Id> {
    let own_spec = spec_tag_id(normalized);
    ids.iter()
        .copied()
        .filter(|&id| !is_spec_tag_id(id) || own_spec == Some(id))
        .collect()
}

fn choose_tag_id(
    existing: Option<&BTreeSet<Id>>,
    normalized: &str,
) -> Result<(Id, Option<Fragment>), String> {
    if normalized.is_empty() {
        return Err("Knowledge tag name must not be empty".to_owned());
    }
    if let Some(spec_id) = spec_tag_id(normalized) {
        if existing.is_some_and(|ids| ids.contains(&spec_id)) {
            return Ok((spec_id, None));
        }
        let (record, _, _) = tag_record(normalized)?;
        return Ok((spec_id, Some(record)));
    }
    if let Some(id) = existing.and_then(|ids| ids.iter().copied().find(|&id| !is_spec_tag_id(id))) {
        return Ok((id, None));
    }
    let (record, id, _) = tag_record(normalized)?;
    Ok((id, Some(record)))
}

fn tag_record(name: &str) -> Result<(Fragment, Id, String), String> {
    let normalized = name.trim().to_lowercase();
    if normalized.is_empty() {
        return Err("Knowledge tag name must not be empty".to_owned());
    }
    let mut fragment = Fragment::empty();
    let handle = fragment.put::<UTF8String, _>(normalized.clone());
    if let Some((id, _)) = TAG_SPECS.iter().find(|(_, label)| *label == normalized) {
        fragment += entity! { ExclusiveId::force_ref(id) @ metadata::name: handle };
        Ok((fragment, *id, normalized))
    } else {
        fragment += entity! { metadata::name: handle };
        let id = fragment.root().expect("intrinsic tag root");
        Ok((fragment, id, normalized))
    }
}

// ── Original-source provenance citations ────────────────────────────────────

fn content_with_original_sources<P: TriblePattern>(
    facts: &P,
    revision: Id,
    mut content: String,
) -> String {
    let handles: BTreeSet<ContentHandle> = find!(
        handle: ContentHandle,
        pattern!(facts, [{
            _?source @ metadata::tag: &KIND_SOURCE_PROVENANCE,
            attrs::revision: &revision,
            attrs::references_file_content: ?handle,
        }])
    )
    .collect();
    for handle in handles {
        let citation = format!("#link(\"files:{}\")[Originalquelle]", hex_32(handle.raw));
        if !content.contains(&citation) {
            content.push_str("\n\n");
            content.push_str(&citation);
            content.push('\n');
        }
    }
    content
}

// ── FrontierModel & link classification ─────────────────────────────────────

struct FrontierState {
    revision: Id,
    title: String,
    links: Vec<Id>,
}

struct FrontierEntry {
    label: Id,
    states: Vec<FrontierState>,
    active: bool,
}

impl FrontierEntry {
    fn title(&self) -> String {
        let titles: BTreeSet<&str> = self
            .states
            .iter()
            .map(|state| state.title.as_str())
            .collect();
        if titles.len() == 1 {
            titles.first().expect("one title").to_string()
        } else {
            format!(
                "FORK: {}",
                titles.into_iter().collect::<Vec<_>>().join(" | ")
            )
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OtherKind {
    Tag,
    Author,
    Authorship,
}

impl OtherKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Tag => "tag",
            Self::Author => "author",
            Self::Authorship => "authorship",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum LinkResolution {
    Missing,
    Unique(usize),
    Ambiguous(Vec<usize>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum LinkClass {
    Live(usize),
    Ambiguous(Vec<usize>),
    Retired(usize),
    Legacy { entries: Vec<usize>, retired: bool },
    Unwritten(Option<OtherKind>),
}

struct LinkReference {
    source: Id,
    source_title: String,
    target: Id,
    class: LinkClass,
}

#[derive(Default)]
struct LinkAudit {
    states: usize,
    total: usize,
    live: usize,
    ambiguous: Vec<LinkReference>,
    retired: Vec<LinkReference>,
    legacy: Vec<LinkReference>,
    unwritten: Vec<LinkReference>,
    incoming: Vec<usize>,
}

impl LinkAudit {
    fn breakage(&self) -> usize {
        self.retired.len()
    }
}

struct FrontierModel {
    entries: Vec<FrontierEntry>,
    selectors: BTreeMap<Id, BTreeSet<usize>>,
    anchors: BTreeMap<Id, BTreeSet<usize>>,
    kinds: BTreeMap<Id, OtherKind>,
}

impl FrontierModel {
    fn load<P: TriblePattern>(facts: &P, texts: &HostTexts<'_>) -> Result<Self, String> {
        let records = entries(facts);
        let mut out_entries = Vec::with_capacity(records.len());
        let mut selectors: BTreeMap<Id, BTreeSet<usize>> = BTreeMap::new();

        for (index, entry) in records.iter().enumerate() {
            let label = entry.label();
            let mut states = Vec::with_capacity(entry.frontier.len());
            for revision in &entry.frontier {
                let title = read_text(texts, revision.title)?;
                let content = read_text(texts, revision.content)?;
                let links = extract_link_targets(&content);
                states.push(FrontierState {
                    revision: revision.id,
                    title,
                    links,
                });
            }
            for &revision in &entry.members {
                selectors.entry(revision).or_default().insert(index);
            }
            let active = entry
                .frontier
                .iter()
                .any(|revision| !revision.tags.contains(&TAG_ARCHIVED_ID));
            out_entries.push(FrontierEntry {
                label,
                states,
                active,
            });
        }

        let mut anchors: BTreeMap<Id, BTreeSet<usize>> = BTreeMap::new();
        for (anchor, revision) in find!(
            (anchor: Id, revision: Id),
            pattern!(facts, [{ ?revision @ attrs::fragment: ?anchor }])
        ) {
            if let Some(entries) = selectors.get(&revision) {
                anchors
                    .entry(anchor)
                    .or_default()
                    .extend(entries.iter().copied());
            }
        }

        let mut kinds = BTreeMap::new();
        for (id, _) in TAG_SPECS {
            kinds.insert(id, OtherKind::Tag);
        }
        for (id, handle) in find!(
            (id: Id, handle: TextHandle),
            pattern!(facts, [{ ?id @ metadata::name: ?handle }])
        ) {
            if is_tag_entity(facts, id, handle) {
                kinds.insert(id, OtherKind::Tag);
            }
        }
        for id in find!(
            id: Id,
            pattern!(facts, [{ ?id @ attestation::signed_by: _?key }])
        ) {
            kinds.insert(id, OtherKind::Author);
        }
        for id in find!(
            id: Id,
            pattern!(facts, [{ ?id @ attrs::author_key: _?key }])
        ) {
            kinds.insert(id, OtherKind::Author);
        }
        for id in find!(
            id: Id,
            pattern!(facts, [{ ?id @ metadata::tag: &KIND_AUTHORSHIP }])
        ) {
            kinds.insert(id, OtherKind::Authorship);
        }

        Ok(Self {
            entries: out_entries,
            selectors,
            anchors,
            kinds,
        })
    }

    fn resolve(&self, target: Id) -> LinkResolution {
        match self.selectors.get(&target) {
            None => LinkResolution::Missing,
            Some(entries) if entries.len() == 1 => {
                LinkResolution::Unique(*entries.first().expect("one entry"))
            }
            Some(entries) => LinkResolution::Ambiguous(entries.iter().copied().collect()),
        }
    }

    fn classify(&self, target: Id) -> LinkClass {
        match self.resolve(target) {
            LinkResolution::Unique(index) => {
                if self.entries[index].active {
                    LinkClass::Live(index)
                } else {
                    LinkClass::Retired(index)
                }
            }
            LinkResolution::Ambiguous(candidates) => LinkClass::Ambiguous(candidates),
            LinkResolution::Missing => match self.anchors.get(&target) {
                Some(entries) => LinkClass::Legacy {
                    entries: entries.iter().copied().collect(),
                    retired: !entries.iter().any(|index| self.entries[*index].active),
                },
                None => LinkClass::Unwritten(self.kinds.get(&target).copied()),
            },
        }
    }

    fn active_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.active).count()
    }

    fn anchor_count(&self) -> usize {
        self.anchors.len()
    }

    fn audit(&self) -> LinkAudit {
        let mut audit = LinkAudit {
            incoming: vec![0; self.entries.len()],
            ..LinkAudit::default()
        };
        for (index, entry) in self.entries.iter().enumerate().filter(|(_, e)| e.active) {
            for state in &entry.states {
                audit.states += 1;
                for &target in &state.links {
                    audit.total += 1;
                    let class = self.classify(target);
                    let reference = LinkReference {
                        source: state.revision,
                        source_title: state.title.clone(),
                        target,
                        class: class.clone(),
                    };
                    match class {
                        LinkClass::Live(target_entry) => {
                            audit.live += 1;
                            if target_entry != index {
                                audit.incoming[target_entry] += 1;
                            }
                        }
                        LinkClass::Ambiguous(_) => audit.ambiguous.push(reference),
                        LinkClass::Retired(_) => audit.retired.push(reference),
                        LinkClass::Legacy { .. } => audit.legacy.push(reference),
                        LinkClass::Unwritten(_) => audit.unwritten.push(reference),
                    }
                }
            }
        }
        audit
    }

    fn unreferenced(&self, audit: &LinkAudit) -> Vec<usize> {
        self.entries
            .iter()
            .enumerate()
            .filter(|(index, entry)| entry.active && audit.incoming[*index] == 0)
            .map(|(index, _)| index)
            .collect()
    }
}

// ── Optional Relations label lookup for `knowledge_history` ─────────────────

mod relations {
    use super::*;
    use crate::relations_schema::{
        group, profile, DEFAULT_SCOPE_ID as RELATIONS_SCOPE_ID, KIND_GROUP_SNAPSHOT,
        KIND_ORGANISATION, KIND_ORGANISATION_PROFILE, KIND_PERSON_ID, KIND_PERSON_PROFILE,
    };

    pub const SCOPE_ID: Id = RELATIONS_SCOPE_ID;

    fn unique_head(ids: BTreeSet<Id>, superseded: BTreeSet<Id>) -> Option<Id> {
        let mut heads = ids.into_iter().filter(|id| !superseded.contains(id));
        let first = heads.next()?;
        if heads.next().is_some() {
            None
        } else {
            Some(first)
        }
    }

    fn unique_profile_label<P: TriblePattern>(
        texts: &HostTexts<'_>,
        facts: &P,
        anchor: Id,
        profile_tag: Id,
    ) -> Option<String> {
        let ids: BTreeSet<Id> = find!(
            id: Id,
            pattern!(facts, [{ ?id @
                metadata::tag: profile_tag,
                profile::of: anchor,
                metadata::name: _?label,
            }])
        )
        .collect();
        let superseded: BTreeSet<Id> = find!(
            predecessor: Id,
            pattern!(facts, [{ _?id @
                metadata::tag: profile_tag,
                profile::of: anchor,
                metadata::name: _?label,
                metadata::supersedes: ?predecessor,
            }])
        )
        .collect();
        let head = unique_head(ids, superseded)?;
        let labels: BTreeSet<TextHandle> = find!(
            label: TextHandle,
            pattern!(facts, [{ head @ metadata::name: ?label }])
        )
        .collect();
        if labels.len() != 1 {
            return None;
        }
        let handle = labels.into_iter().next()?;
        try_read_text(texts, handle)
    }

    fn unique_group_label<P: TriblePattern>(
        texts: &HostTexts<'_>,
        facts: &P,
        anchor: Id,
    ) -> Option<String> {
        let ids: BTreeSet<Id> = find!(
            id: Id,
            pattern!(facts, [{ ?id @
                metadata::tag: &KIND_GROUP_SNAPSHOT,
                group::snapshot_of: anchor,
                metadata::name: _?name,
            }])
        )
        .collect();
        let superseded: BTreeSet<Id> = find!(
            predecessor: Id,
            pattern!(facts, [{ _?id @
                metadata::tag: &KIND_GROUP_SNAPSHOT,
                group::snapshot_of: anchor,
                metadata::name: _?name,
                metadata::supersedes: ?predecessor,
            }])
        )
        .collect();
        let head = unique_head(ids, superseded)?;
        let names: BTreeSet<TextHandle> = find!(
            name: TextHandle,
            pattern!(facts, [{ head @ metadata::name: ?name }])
        )
        .collect();
        if names.len() != 1 {
            return None;
        }
        let handle = names.into_iter().next()?;
        try_read_text(texts, handle)
    }

    /// Mirrors `faculties::relations::entry_label`: check Person, then Org,
    /// then Group, falling back to lowercase hex ID.
    pub fn entry_label<P: TriblePattern>(texts: &HostTexts<'_>, facts: &P, anchor: Id) -> String {
        let tags: BTreeSet<Id> =
            find!(tag: Id, pattern!(facts, [{ anchor @ metadata::tag: ?tag }])).collect();
        for (anchor_tag, profile_tag) in [
            (KIND_PERSON_ID, KIND_PERSON_PROFILE),
            (KIND_ORGANISATION, KIND_ORGANISATION_PROFILE),
        ] {
            if tags.contains(&anchor_tag) {
                if let Some(label) = unique_profile_label(texts, facts, anchor, profile_tag) {
                    return label;
                }
            }
        }
        if let Some(name) = unique_group_label(texts, facts, anchor) {
            return name;
        }
        format!("{anchor:x}")
    }
}

// ── Rendering helpers ───────────────────────────────────────────────────────

fn render_revision<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    revision: &RevisionRecord,
) -> Result<String, String> {
    let mut report = String::new();
    let title = read_text(texts, revision.title)?;
    let _ = writeln!(report, "# {title}");
    let _ = writeln!(report, "revision: {:x}", revision.id);
    if !revision.supersedes.is_empty() {
        let _ = writeln!(
            report,
            "supersedes: {}",
            revision
                .supersedes
                .iter()
                .map(|id| format!("{id:x}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let tags = format_tags(facts, texts, &revision.tags)?;
    if !tags.is_empty() {
        let _ = writeln!(report, "tags:{tags}");
    }
    report.push('\n');
    let content = read_text(texts, revision.content)?;
    report.push_str(&content_with_original_sources(facts, revision.id, content));
    Ok(report)
}

fn unified_diff(old: &str, new: &str) -> Vec<String> {
    let old: Vec<&str> = old.lines().collect();
    let new: Vec<&str> = new.lines().collect();
    let mut out = Vec::new();
    let count = old.len().max(new.len());
    for index in 0..count {
        match (old.get(index), new.get(index)) {
            (Some(left), Some(right)) if left == right => out.push(format!(" {left}")),
            (Some(left), Some(right)) => {
                out.push(format!("-{left}"));
                out.push(format!("+{right}"));
            }
            (Some(left), None) => out.push(format!("-{left}")),
            (None, Some(right)) => out.push(format!("+{right}")),
            (None, None) => {}
        }
    }
    out
}

fn revision_writers(revision: &RevisionRecord) -> BTreeSet<Id> {
    revision
        .authorships
        .iter()
        .filter_map(|record| record.author)
        .filter(|author| Some(*author) != revision.author)
        .collect()
}

fn describe_target(model: &FrontierModel, reference: &LinkReference) -> String {
    let entry_desc = |index: usize| {
        let entry = &model.entries[index];
        format!(
            "{} [knowledge:{:x}]",
            short(&entry.title(), 55),
            entry.label
        )
    };
    match &reference.class {
        LinkClass::Live(index) | LinkClass::Retired(index) => entry_desc(*index),
        LinkClass::Ambiguous(candidates) => candidates
            .iter()
            .map(|index| entry_desc(*index))
            .collect::<Vec<_>>()
            .join(" | "),
        LinkClass::Legacy { entries, retired } => format!(
            "{}{}",
            entries
                .iter()
                .map(|index| entry_desc(*index))
                .collect::<Vec<_>>()
                .join(" | "),
            if *retired { " (archived)" } else { "" }
        ),
        LinkClass::Unwritten(Some(kind)) => format!("names a {}, not a page", kind.label()),
        LinkClass::Unwritten(None) => "nothing, at any revision".to_owned(),
    }
}

fn write_class(
    out: &mut String,
    model: &FrontierModel,
    heading: &str,
    rows: &[LinkReference],
    top: usize,
) {
    if rows.is_empty() {
        return;
    }
    let _ = writeln!(out, "\n--- {heading} ({}) ---", rows.len());
    for reference in rows.iter().take(top) {
        let _ = writeln!(
            out,
            "{} [knowledge:{:x}]",
            short(&reference.source_title, 60),
            reference.source
        );
        let _ = writeln!(
            out,
            "  -> knowledge:{:x}  {}",
            reference.target,
            describe_target(model, reference)
        );
    }
    if rows.len() > top {
        let _ = writeln!(out, "  … {} more", rows.len() - top);
    }
}

fn explain_selector<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    raw: &str,
    error: String,
) -> String {
    let Some(target) = Id::from_hex(raw.trim()) else {
        return error;
    };
    let Ok(model) = FrontierModel::load(facts, texts) else {
        return error;
    };
    let entry_desc = |index: usize| {
        let entry = &model.entries[index];
        format!(
            "{} [knowledge:{:x}]",
            short(&entry.title(), 55),
            entry.label
        )
    };
    let diagnosis = match model.classify(target) {
        LinkClass::Legacy { entries, retired } => format!(
            "it is a LEGACY FRAGMENT ANCHOR for {}{}. Anchors stopped being \
             selectors on 2026-08-18 -- an id names a revision or it names \
             nothing -- so cite a revision of that entry instead.",
            entries
                .iter()
                .map(|index| entry_desc(*index))
                .collect::<Vec<_>>()
                .join(" | "),
            if retired { " (archived)" } else { "" }
        ),
        LinkClass::Unwritten(Some(kind)) => format!(
            "it names a {}, not a page. Nothing in Knowledge is addressable by it.",
            kind.label()
        ),
        LinkClass::Unwritten(None) => {
            "no fragment has ever had it, at any revision. If it came from another \
             pile, it is that pile's id and does not travel."
                .to_owned()
        }
        LinkClass::Live(index) | LinkClass::Retired(index) => {
            format!("it resolves to {}", entry_desc(index))
        }
        LinkClass::Ambiguous(candidates) => format!(
            "it names several disconnected entries: {}",
            candidates
                .iter()
                .map(|index| entry_desc(*index))
                .collect::<Vec<_>>()
                .join(" | ")
        ),
    };
    format!("{diagnosis}: {error}")
}

// ── MCP tool entrypoints ────────────────────────────────────────────────────

fn require_string(host: &Host, name: &str) -> Result<String, String> {
    host.string(name)?
        .ok_or_else(|| format!("missing required argument `{name}`"))
}

fn tool_show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "exact"])?;
    let raw = require_string(host, "id")?;
    let exact = host.flag("exact")?.unwrap_or(false);

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let selector = resolve_prefix(&facts, &raw)?;
    let revisions = selector_revisions(&facts, selector, !exact)?;

    let mut report = String::new();
    if revisions.len() > 1 {
        let _ = writeln!(
            report,
            "fork: {} current revisions ({}); all shown, --exact pins one",
            revisions.len(),
            revisions
                .iter()
                .map(|revision| format!("{:x}", revision.id))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    for (index, revision) in revisions.iter().enumerate() {
        if index > 0 {
            report.push_str("\n---\n\n");
        }
        report.push_str(&render_revision(&facts, &texts, revision)?);
    }
    Ok(report)
}

#[derive(Default)]
struct BacklinkSummary {
    tags: BTreeSet<Id>,
    types: BTreeSet<String>,
}

fn tool_list(host: &Host) -> Result<String, String> {
    host.only_arguments(&[
        "tags",
        "with_backlink_tag",
        "without_backlink_tag",
        "with_backlink_type",
        "without_backlink_type",
        "all",
    ])?;
    let tag_names = host.strings("tags")?;
    let with_backlink_tag = host.strings("with_backlink_tag")?;
    let without_backlink_tag = host.strings("without_backlink_tag")?;
    let with_backlink_type = host.strings("with_backlink_type")?;
    let without_backlink_type = host.strings("without_backlink_type")?;
    let all = host.flag("all")?.unwrap_or(false);

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();

    let wanted: Vec<BTreeSet<Id>> = tag_names
        .iter()
        .map(|name| tag_ids_named(&facts, &texts, name))
        .collect::<Result<_, _>>()?;
    let with_backlink_tags: Vec<BTreeSet<Id>> = with_backlink_tag
        .iter()
        .map(|name| tag_ids_named(&facts, &texts, name))
        .collect::<Result<_, _>>()?;
    let without_backlink_tags: Vec<BTreeSet<Id>> = without_backlink_tag
        .iter()
        .map(|name| tag_ids_named(&facts, &texts, name))
        .collect::<Result<_, _>>()?;

    for (name, ids) in tag_names
        .iter()
        .zip(&wanted)
        .chain(with_backlink_tag.iter().zip(&with_backlink_tags))
        .chain(without_backlink_tag.iter().zip(&without_backlink_tags))
    {
        if ids.is_empty() {
            return Err(format!("unknown tag '{}'", name.trim()));
        }
    }

    let with_backlink_types: Vec<String> = with_backlink_type
        .iter()
        .map(|kind| kind.to_ascii_lowercase())
        .collect();
    let without_backlink_types: Vec<String> = without_backlink_type
        .iter()
        .map(|kind| kind.to_ascii_lowercase())
        .collect();

    let has_backlink_filter = !with_backlink_tags.is_empty()
        || !without_backlink_tags.is_empty()
        || !with_backlink_types.is_empty()
        || !without_backlink_types.is_empty();

    let backlink_summaries = if has_backlink_filter {
        let mut summaries = BTreeMap::<Id, BacklinkSummary>::new();
        for id in revision_ids(&facts) {
            for source in revision_records(&facts, id) {
                let content = read_text(&texts, source.content)?;
                for (hex, kind) in scan_links(&content) {
                    if let Some(target) = Id::from_hex(&hex) {
                        let summary = summaries.entry(target).or_default();
                        summary.tags.extend(source.tags.iter().copied());
                        if let Some(kind) = kind {
                            summary.types.insert(kind);
                        }
                    }
                }
            }
        }
        Some(summaries)
    } else {
        None
    };

    let mut all_entries = entries(&facts);
    if !all {
        all_entries.retain(|entry| {
            !entry
                .frontier
                .iter()
                .all(|revision| revision.tags.contains(&TAG_ARCHIVED_ID))
        });
    }

    let mut report = String::new();
    for entry in all_entries {
        if !wanted.is_empty()
            && !entry
                .frontier
                .iter()
                .any(|head| wanted.iter().all(|ids| !head.tags.is_disjoint(ids)))
        {
            continue;
        }
        if let Some(backlink_summaries) = &backlink_summaries {
            let mut incoming_tags = BTreeSet::new();
            let mut incoming_types = BTreeSet::new();
            for target in &entry.members {
                if let Some(summary) = backlink_summaries.get(target) {
                    incoming_tags.extend(summary.tags.iter().copied());
                    incoming_types.extend(summary.types.iter().cloned());
                }
            }
            if !with_backlink_tags
                .iter()
                .all(|ids| !incoming_tags.is_disjoint(ids))
                || without_backlink_tags
                    .iter()
                    .any(|ids| !incoming_tags.is_disjoint(ids))
                || !with_backlink_types
                    .iter()
                    .all(|kind| incoming_types.contains(kind))
                || without_backlink_types
                    .iter()
                    .any(|kind| incoming_types.contains(kind))
            {
                continue;
            }
        }
        let _ = writeln!(
            report,
            "{:x}{}",
            entry.label(),
            if entry.frontier.len() > 1 {
                "  [fork]"
            } else {
                ""
            }
        );
        for head in &entry.frontier {
            let _ = writeln!(
                report,
                "  {:x}  {}{}",
                head.id,
                read_text(&texts, head.title)?,
                format_tags(&facts, &texts, &head.tags)?
            );
        }
    }
    Ok(report)
}

fn tool_history(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id"])?;
    let raw = require_string(host, "id")?;

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let entry = mutation_entry(&facts, &raw)?;

    let history = entry_history(&facts, &entry);
    let mut rows = Vec::with_capacity(history.len());
    let mut any_writers = false;
    for (index, revision) in history.iter().enumerate() {
        let line = format!(
            "v{}  {:x}  {}  parents=[{}]",
            index + 1,
            revision.id,
            read_text(&texts, revision.title)?,
            revision
                .supersedes
                .iter()
                .map(|id| format!("{id:x}"))
                .collect::<Vec<_>>()
                .join(","),
        );
        let writers = revision_writers(revision);
        if !writers.is_empty() {
            any_writers = true;
        }
        let head = entry.frontier.iter().any(|head| head.id == revision.id);
        rows.push((line, writers, head));
    }

    let rel_facts = if any_writers && host.role_present(relations::SCOPE_ID)? {
        Some(host.facts(relations::SCOPE_ID))
    } else {
        None
    };

    let mut report = String::new();
    let _ = writeln!(report, "# History: {:x}", entry.label());
    for (line, writers, head) in rows {
        let labels: Vec<String> = writers
            .iter()
            .map(|writer| match &rel_facts {
                Some(rel) => relations::entry_label(&texts, rel, *writer),
                None => format!("{writer:x}"),
            })
            .collect();
        let by = if labels.is_empty() {
            String::new()
        } else {
            format!("  by={}", labels.join(","))
        };
        let _ = writeln!(report, "{line}{by}{}", if head { "  [head]" } else { "" });
    }
    Ok(report)
}

fn tool_diff(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "from", "to"])?;
    let raw = require_string(host, "id")?;
    let from = match host.integer("from")? {
        None => None,
        Some(v) if v <= 0 => return Err("revision positions are one-based".to_owned()),
        Some(v) => Some(usize::try_from(v).map_err(|_| "--from is out of range".to_owned())?),
    };
    let to = match host.integer("to")? {
        None => None,
        Some(v) if v <= 0 => return Err("revision positions are one-based".to_owned()),
        Some(v) => Some(usize::try_from(v).map_err(|_| "--to is out of range".to_owned())?),
    };

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let entry = mutation_entry(&facts, &raw)?;
    let rows = entry_history(&facts, &entry);
    if rows.len() < 2 {
        return Err(format!("entry has only {} revision(s)", rows.len()));
    }
    let left = from.unwrap_or(rows.len() - 1).saturating_sub(1);
    let right = to.unwrap_or(rows.len()).saturating_sub(1);
    let Some(old) = rows.get(left) else {
        return Err("--from is out of range".to_owned());
    };
    let Some(new) = rows.get(right) else {
        return Err("--to is out of range".to_owned());
    };

    let mut report = String::new();
    let _ = writeln!(report, "--- {} {}", old.id, read_text(&texts, old.title)?);
    let _ = writeln!(report, "+++ {} {}", new.id, read_text(&texts, new.title)?);
    for line in unified_diff(
        &read_text(&texts, old.content)?,
        &read_text(&texts, new.content)?,
    ) {
        let _ = writeln!(report, "{line}");
    }
    Ok(report)
}

fn tool_tag_list(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();

    let mut counts = BTreeMap::<Id, usize>::new();
    for id in revision_ids(&facts) {
        for revision in revision_records(&facts, id) {
            for tag in &revision.tags {
                *counts.entry(*tag).or_insert(0usize) += 1;
            }
        }
    }

    let mut rows = Vec::new();
    for (id, handle) in find!(
        (id: Id, handle: TextHandle),
        pattern!(&facts, [{ ?id @ metadata::name: ?handle }])
    ) {
        if !is_tag_entity(&facts, id, handle) {
            continue;
        }
        rows.push((
            read_text(&texts, handle)?,
            id,
            counts.get(&id).copied().unwrap_or(0),
        ));
    }
    rows.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));

    let mut out = String::new();
    for (name, id, count) in rows {
        let _ = writeln!(out, "{id:x}  {name}  ({count})");
    }
    Ok(out)
}

fn tool_tag_mint(host: &Host) -> Result<String, String> {
    host.only_arguments(&["name"])?;
    let name = require_string(host, "name")?;
    host.require_complete(DEFAULT_SCOPE_ID)?;

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let normalized = name.trim().to_lowercase();
    let existing = tag_ids_named(&facts, &texts, &normalized)?;
    let (id, record) = choose_tag_id(Some(&existing), &normalized)?;
    if let Some(fragment) = record {
        host.stage_fragment(DEFAULT_SCOPE_ID, &fragment)?;
    }
    Ok(format!("{id:x}  {normalized}\n"))
}

fn tool_links(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "top", "strict"])?;
    let id = host.string("id")?;
    let top = match host.integer("top")? {
        None => 15usize,
        Some(v) if v < 0 => return Err("argument `top` must be a non-negative integer".to_owned()),
        Some(v) => usize::try_from(v).map_err(|_| "argument `top` out of range".to_owned())?,
    };
    let strict = host.flag("strict")?.unwrap_or(false);

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();

    if let Some(raw) = id {
        let entry = match mutation_entry(&facts, &raw) {
            Ok(entry) => entry,
            Err(error) => return Err(explain_selector(&facts, &texts, &raw, error)),
        };
        let mut outgoing = BTreeSet::new();
        for head in &entry.frontier {
            let content = read_text(&texts, head.content)?;
            outgoing.extend(extract_link_targets(&content));
        }
        let target_ids: BTreeSet<Id> = entry.members.iter().copied().collect();
        let mut incoming = Vec::new();
        for rev_id in revision_ids(&facts) {
            for source in revision_records(&facts, rev_id) {
                let content = read_text(&texts, source.content)?;
                if extract_link_targets(&content)
                    .iter()
                    .any(|target| target_ids.contains(target))
                {
                    incoming.push(source.id);
                }
            }
        }
        incoming.sort_unstable();
        incoming.dedup();

        let mut out = String::new();
        let _ = writeln!(out, "outgoing:");
        for target in outgoing {
            let _ = writeln!(out, "  {target:x}");
        }
        let _ = writeln!(out, "incoming:");
        for source in incoming {
            let _ = writeln!(out, "  {source:x}");
        }
        return Ok(out);
    }

    let model = FrontierModel::load(&facts, &texts)?;
    let audit = model.audit();
    let unreferenced = model.unreferenced(&audit);

    let mut out = String::new();
    let _ = writeln!(out, "=== KNOWLEDGE: Frontier Link Audit ===\n");
    let _ = writeln!(
        out,
        "Live entries:          {} ({} current states)",
        model.active_count(),
        audit.states
    );
    let _ = writeln!(out, "Outgoing citations:    {}", audit.total);
    let _ = writeln!(out, "  resolve live:        {}", audit.live);
    let _ = writeln!(
        out,
        "  ambiguous selector:  {}  (a fork is evidence, not breakage)",
        audit.ambiguous.len()
    );
    let _ = writeln!(
        out,
        "  archived target:     {}  <- BROKEN: the frontier dropped it",
        audit.retired.len()
    );
    let _ = writeln!(
        out,
        "  legacy anchor only:  {}  <- migration signal, still reachable",
        audit.legacy.len()
    );
    let _ = writeln!(
        out,
        "  never written:       {}  <- forward references, a TODO list",
        audit.unwritten.len()
    );
    let _ = writeln!(
        out,
        "Legacy anchors indexed: {}  (a zero above means none is CITED, not\n\
         \x20                        that none exists)",
        model.anchor_count()
    );

    write_class(&mut out, &model, "ARCHIVED TARGETS", &audit.retired, top);
    write_class(&mut out, &model, "LEGACY ANCHORS", &audit.legacy, top);
    write_class(&mut out, &model, "NEVER WRITTEN", &audit.unwritten, top);
    write_class(
        &mut out,
        &model,
        "AMBIGUOUS SELECTORS",
        &audit.ambiguous,
        top,
    );

    let _ = writeln!(
        out,
        "\n--- UNREFERENCED LIVE ENTRIES ({} of {}) ---",
        unreferenced.len(),
        model.active_count()
    );
    for &index in unreferenced.iter().take(top) {
        let entry = &model.entries[index];
        let _ = writeln!(
            out,
            "{} [knowledge:{:x}]",
            short(&entry.title(), 60),
            entry.label
        );
    }
    if unreferenced.len() > top {
        let _ = writeln!(out, "  … {} more", unreferenced.len() - top);
    }

    if strict && audit.breakage() > 0 {
        return Err(format!(
            "{} frontier citation(s) point into an archived entry",
            audit.breakage()
        ));
    }
    Ok(out)
}

fn tool_check(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();

    let model = FrontierModel::load(&facts, &texts)?;
    let all_entries = entries(&facts);
    let mut diagnostics = String::new();
    let mut issues = 0usize;
    let mut legacy = 0usize;
    let mut unwritten = 0usize;
    let mut archived = 0usize;
    let mut stateless = 0usize;
    let mut several = BTreeSet::new();

    for entry in &all_entries {
        if entry.frontier.is_empty() {
            stateless += 1;
        }
        let mut heads = BTreeSet::new();
        for head in &entry.frontier {
            if !heads.insert(head.id) {
                several.insert(head.id);
            }
        }
        let live = entry
            .frontier
            .iter()
            .any(|head| !head.tags.contains(&TAG_ARCHIVED_ID));
        if !live {
            archived += 1;
        }
        for head in &entry.frontier {
            let content = read_text(&texts, head.content)?;
            for raw in extract_link_targets_hex(&content)
                .into_iter()
                .filter(|_| live)
            {
                let id = Id::from_hex(&raw).expect("extractor returns full ids");
                match model.classify(id) {
                    LinkClass::Live(_) | LinkClass::Ambiguous(_) => {}
                    LinkClass::Retired(target) => {
                        let _ = writeln!(
                            diagnostics,
                            "BROKEN_LINK  {:x}  knowledge:{raw}  -> archived entry knowledge:{:x}",
                            head.id, model.entries[target].label
                        );
                        issues += 1;
                    }
                    LinkClass::Legacy { .. } => {
                        let _ =
                            writeln!(diagnostics, "LEGACY_LINK  {:x}  knowledge:{raw}", head.id);
                        legacy += 1;
                    }
                    LinkClass::Unwritten(_) => unwritten += 1,
                }
            }
        }
    }

    let total = all_entries.len();
    let mut out = diagnostics;
    let _ = writeln!(
        out,
        "Checked {} live entries ({archived} archived, links not scanned), \
         {issues} issues ({legacy} legacy anchor, {unwritten} unwritten target)",
        total - archived
    );
    if issues == 0 {
        let _ = writeln!(out, "All clear!");
    }

    if stateless > 0 {
        host.note(&format!(
            "{stateless} entries have no current state: every member is superseded \
             (a supersedes cycle, or a claim from outside the Knowledge); knowledge history \
             reads them"
        ));
    }
    if !several.is_empty() {
        host.note(&format!(
            "{} current revisions carry several titles, contents or authors; \
             knowledge show prints each reading",
            several.len()
        ));
    }
    Ok(out)
}

// ── Truncated-reference resolution (`knowledge_fix_truncated`) ──────────────

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum FileReference {
    Entity(Id),
    Content(ContentHandle),
}

impl FileReference {
    fn hex(self) -> String {
        match self {
            Self::Entity(entity) => format!("{entity:x}"),
            Self::Content(content) => hex_32(content.raw),
        }
    }
}

fn normalize_file_selector(input: &str) -> Result<String, String> {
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

fn resolve_file_reference<P: TriblePattern>(space: &P, input: &str) -> Result<FileReference, String> {
    let selector = normalize_file_selector(input)?;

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

    let mut references = BTreeSet::new();
    for (entity, content) in find!(
        (entity: Id, content: ContentHandle),
        pattern!(space, [{
            ?entity @ metadata::tag: &KIND_FILE,
            file_attrs::content: ?content,
        }])
    ) {
        if format!("{entity:x}").starts_with(&selector) {
            references.insert(FileReference::Entity(entity));
        }
        if hex_32(content.raw).starts_with(&selector) {
            references.insert(FileReference::Content(content));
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
        if format!("{entity:x}").starts_with(&selector) {
            references.insert(FileReference::Entity(entity));
        }
    }

    match references.len() {
        0 => Err(format!("no file reference matches selector '{selector}'")),
        1 => Ok(*references.first().expect("one selector match")),
        _ => {
            let candidates = references
                .into_iter()
                .map(|reference| format!("files:{}", reference.hex()))
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!(
                "file reference selector '{selector}' is ambiguous; candidates: {candidates}"
            ))
        }
    }
}

fn split_typed(rest: &str) -> (String, &str) {
    if let Some((kind, hex)) = rest.split_once(':') {
        if !kind.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return (format!("{kind}:"), hex);
        }
    }
    (String::new(), rest)
}

enum ReferenceLineResolution {
    AlreadyFull,
    Expanded(String),
}

fn resolve_reference_line<KP: TriblePattern, FP: TriblePattern>(
    line: &str,
    knowledge: &KP,
    files: &FP,
) -> Result<ReferenceLineResolution, String> {
    let (scheme, rest) = line
        .split_once(':')
        .ok_or_else(|| "no scheme:selector format".to_owned())?;
    let expanded = match scheme {
        "wiki" | "knowledge" => {
            let (kind, hex) = split_typed(rest);
            format!("{kind}{:x}", resolve_prefix(knowledge, hex)?)
        }
        "files" => {
            if rest.contains(':') {
                return Err("files references do not have typed targets".to_owned());
            }
            let clean = rest.trim().to_ascii_lowercase();
            resolve_file_reference(files, &clean)?.hex()
        }
        _ => return Err(format!("unknown reference scheme '{scheme}'")),
    };
    let canonical = format!("{scheme}:{expanded}");
    if canonical == line {
        Ok(ReferenceLineResolution::AlreadyFull)
    } else {
        Ok(ReferenceLineResolution::Expanded(canonical))
    }
}

fn tool_fix_truncated(host: &Host) -> Result<String, String> {
    host.only_arguments(&["input"])?;
    let input = require_string(host, "input")?;
    if !host.role_present(DEFAULT_SCOPE_ID)? {
        return Err("workspace collection role Knowledge is unconfigured".to_owned());
    }
    if !host.role_present(FILES_SCOPE_ID)? {
        return Err("workspace collection role Files is unconfigured".to_owned());
    }
    host.require_complete(DEFAULT_SCOPE_ID)?;
    host.require_complete(FILES_SCOPE_ID)?;

    let knowledge = host.facts(DEFAULT_SCOPE_ID);
    let files = host.facts(FILES_SCOPE_ID);
    let mut out = String::new();
    for line in input.lines().map(str::trim).filter(|line| !line.is_empty()) {
        match resolve_reference_line(line, &knowledge, &files) {
            Ok(ReferenceLineResolution::AlreadyFull) => {}
            Ok(ReferenceLineResolution::Expanded(value)) => {
                writeln!(out, "{line}	{value}").unwrap();
            }
            Err(error) => {
                writeln!(out, "FAILED: {line} — {error}").unwrap();
            }
        }
    }
    Ok(out)
}

// A successor joins every observed head. Its timestamp belongs to the
// authorship observation, so independent writes of the same revision converge.
fn publish_successor(
    host: &Host,
    entry: &EntryRecord,
    source: &RevisionRecord,
    mut tags: BTreeSet<Id>,
    mut fragment: Fragment,
) -> Result<String, String> {
    let texts = host.texts();
    let title = read_text(&texts, source.title)?;
    let content = read_text(&texts, source.content)?;
    if title.trim().is_empty() {
        return Err("Knowledge title must not be empty".into());
    }
    for reserved in [KIND_VERSION_ID, KIND_REVISION, KIND_AUTHORSHIP] {
        if tags.contains(&reserved) {
            return Err(format!(
                "Knowledge user tags cannot use reserved record kind {reserved:x}"
            ));
        }
    }
    let author_record = match host.node_author()? {
        NodeAuthor::Legacy(raw) => {
            let key = Inline::<inlineencodings::ED25519PublicKey>::new(raw);
            entity! { attestation::signed_by: key }
        }
        NodeAuthor::Keyed(raw) => {
            let key = Inline::<Handle<triblespace::core::signing::SigningPublicKey>>::new(raw);
            entity! { attrs::author_key: key }
        }
    };
    let author = author_record.root().expect("intrinsic Knowledge author");
    fragment += author_record;
    let title: TextHandle = fragment.put(title);
    let content: TextHandle = fragment.put(content);
    let parents: BTreeSet<_> = entry.frontier.iter().map(|head| head.id).collect();
    tags.insert(KIND_REVISION);
    let record = entity! {
        attrs::author: author,
        attrs::title: title,
        attrs::content: content,
        metadata::tag*: tags.iter(),
        metadata::supersedes*: parents.iter(),
    };
    let revision = record.root().expect("intrinsic Knowledge revision");
    let now = host.now_tai()?;
    fragment += record;
    fragment += entity! {
        attrs::revision: revision,
        attrs::author: author,
        metadata::created_at: now,
        metadata::tag: KIND_AUTHORSHIP,
    };
    host.stage_fragment(DEFAULT_SCOPE_ID, &fragment)?;
    Ok(format!("revision {revision:x}\n"))
}

fn tool_revert(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "to"])?;
    let raw = require_string(host, "id")?;
    let to = host.integer("to")?.ok_or("missing required argument `to`")?;
    if to <= 0 {
        return Err("Invalid tool arguments: revision positions are one-based".into());
    }
    host.require_complete(DEFAULT_SCOPE_ID)?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let entry = mutation_entry(&facts, &raw)?;
    let rows = entry_history(&facts, &entry);
    let chosen = usize::try_from(to - 1)
        .ok()
        .and_then(|index| rows.get(index))
        .ok_or("revision index out of range")?;
    publish_successor(host, &entry, chosen, chosen.tags.clone(), Fragment::empty())
}

fn tool_archive(host: &Host) -> Result<String, String> {
    mutate_tags(host, Some("archived"), true)
}

fn tool_restore(host: &Host) -> Result<String, String> {
    mutate_tags(host, Some("archived"), false)
}

fn tool_tag_add(host: &Host) -> Result<String, String> {
    mutate_tags(host, None, true)
}

fn tool_tag_remove(host: &Host) -> Result<String, String> {
    mutate_tags(host, None, false)
}

fn mutate_tags(host: &Host, fixed: Option<&str>, add: bool) -> Result<String, String> {
    host.only_arguments(if fixed.is_some() { &["id"] } else { &["id", "name"] })?;
    let raw = require_string(host, "id")?;
    let name = match fixed {
        Some(name) => name.to_owned(),
        None => require_string(host, "name")?.trim().to_lowercase(),
    };
    if name.is_empty() {
        return Err("tag name cannot be empty".into());
    }
    host.require_complete(DEFAULT_SCOPE_ID)?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let entry = mutation_entry(&facts, &raw)?;
    let head = entry.frontier.first().ok_or("entry has no current revision")?;
    let conflict = |field: &str| {
        format!("entry frontier disagrees on {field}; supply a complete resolution explicitly")
    };
    if entry.frontier.iter().any(|other| other.tags != head.tags) {
        return Err(conflict("tags"));
    }
    let existing = tag_ids_named(&facts, &host.texts(), &name)?;
    let eligible = eligible_tag_ids(&existing, &name);
    let spec_id = spec_tag_id(&name);
    let mut fragment = Fragment::empty();
    let mut tags = head.tags.clone();
    if add {
        let already_tagged = match spec_id {
            Some(spec) => tags.contains(&spec),
            None => !tags.is_disjoint(&eligible),
        };
        if !already_tagged {
            let (tag_id, record) = choose_tag_id(Some(&eligible), &name)?;
            if let Some(record) = record {
                fragment += record;
            }
            tags.insert(tag_id);
        }
    } else {
        let mut ids = eligible;
        if let Some(spec) = spec_id {
            if tags.contains(&spec) {
                ids.insert(spec);
            }
        }
        if ids.is_empty() {
            return Err(format!("unknown tag '{name}'"));
        }
        tags.retain(|id| !ids.contains(id));
    }
    // A no-op needs no decision about divergent text.
    if tags == head.tags {
        let state = if add { "tagged" } else { "untagged" };
        return Ok(format!("already {state} #{name}\n"));
    }
    if entry.frontier.iter().any(|other| other.title != head.title) {
        return Err(conflict("title"));
    }
    if entry.frontier.iter().any(|other| other.content != head.content) {
        return Err(conflict("content"));
    }
    publish_successor(host, &entry, head, tags, fragment)
}
