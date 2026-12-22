//! Knowledge Health faculty (all 6 MCP tools: `knowledge_health`,
//! `knowledge_tag_counts`, `knowledge_quality`, `knowledge_hubs`,
//! `knowledge_risk`, `knowledge_orphans`) as a native Rust guest.
//!
//! Read-only open-world queries over the Knowledge role (`DEFAULT_SCOPE_ID`),
//! preserving fork visibility, legacy + native revisions, supersedes cycles,
//! archived-entry selector resolution, and partial-cover note surfacing.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use erlkonig_guest::{Host, HostTexts};
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::macros::{exists, find, id_hex, pattern};
use triblespace::prelude::{
    attributes,
    blobencodings::UTF8String,
    inlineencodings::{self, Handle},
    Inline,
};

type TextHandle = Inline<Handle<UTF8String>>;

const DEFAULT_SCOPE_ID: Id = id_hex!("5E2E291C8CD660400D807E916EDEAF1D");
const KIND_VERSION_ID: Id = id_hex!("1AA0310347EDFED7874E8BFECC6438CF");
const TAG_ARCHIVED_ID: Id = id_hex!("480CB6A663C709478A26A8B49F366C3F");
const KIND_REVISION: Id = id_hex!("F2442F00FB816AE01EC450AA5FFE806F");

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
        /// Exact mirror of `faculties/src/schemas/wiki.rs` `attrs::content`.
        "6DBBE746B7DD7A4793CA098AB882F553" unsafe as pub content: inlineencodings::Handle<UTF8String>;
        /// Exact mirror of `faculties/src/schemas/wiki.rs` `attrs::title`.
        "78BABEF1792531A2E51A372D96FE5F3E" unsafe as pub title: inlineencodings::Handle<UTF8String>;
        /// Exact mirror of `faculties/src/schemas/archive.rs` `archive::author`.
        "838CC157FFDD37C6AC7CC5A472E43ADB" unsafe as pub author: inlineencodings::GenId;
    }
}

erlkonig_guest::export_faculty! {
    "erlkonig_knowledge_health" => tool_health,
    "erlkonig_knowledge_tag_counts" => tool_tag_counts,
    "erlkonig_knowledge_quality" => tool_quality,
    "erlkonig_knowledge_hubs" => tool_hubs,
    "erlkonig_knowledge_risk" => tool_risk,
    "erlkonig_knowledge_orphans" => tool_orphans,
}

// ── Text & link extraction ──────────────────────────────────────────────────

fn hex_32(bytes: [u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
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

/// Pure-Rust scanner matching `faculties/src/schemas/wiki.rs::extract_link_targets`:
/// `#link("(?:wiki|knowledge):(?:[a-zA-Z_][a-zA-Z0-9_]*:)?([0-9a-fA-F]{32})")`.
fn extract_link_targets(content: &str) -> Vec<Id> {
    const NEEDLE: &[u8] = b"#link(\"";
    let bytes = content.as_bytes();
    let mut raw_hits: Vec<String> = Vec::new();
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

        // Optional `[a-zA-Z_][a-zA-Z0-9_]*:` relation prefix before the 32 hex chars.
        let mut candidates = [after_scheme, usize::MAX];
        if after_scheme < bytes.len()
            && (bytes[after_scheme].is_ascii_alphabetic() || bytes[after_scheme] == b'_')
        {
            let mut j = after_scheme + 1;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b':' {
                candidates[1] = j + 1;
            }
        }

        let mut matched_end = None;
        for start in candidates {
            if start == usize::MAX || start + 34 > bytes.len() {
                continue;
            }
            let hex_slice = &bytes[start..start + 32];
            if hex_slice.iter().all(|b| b.is_ascii_hexdigit())
                && &bytes[start + 32..start + 34] == b"\")"
            {
                let hex = std::str::from_utf8(hex_slice)
                    .expect("ascii hex")
                    .to_ascii_lowercase();
                raw_hits.push(hex);
                matched_end = Some(start + 34);
                break;
            }
        }
        i = matched_end.unwrap_or(i + 1);
    }
    raw_hits.sort();
    raw_hits.dedup();
    raw_hits
        .into_iter()
        .filter_map(|raw| Id::from_hex(&raw))
        .collect()
}

// ── Frontier model ──────────────────────────────────────────────────────────

struct RevisionRecord {
    id: Id,
    title: TextHandle,
    content: TextHandle,
    tags: BTreeSet<Id>,
}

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

struct FrontierState {
    revision: Id,
    title: String,
    tags: BTreeSet<String>,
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

#[derive(Clone, Debug, Eq, PartialEq)]
enum LinkResolution {
    Missing,
    Unique(usize),
    Ambiguous(Vec<usize>),
}

struct FrontierModel {
    entries: Vec<FrontierEntry>,
    selectors: BTreeMap<Id, BTreeSet<usize>>,
}

fn id_values<P: TriblePattern>(
    facts: &P,
    entity: Id,
    attribute: &triblespace::prelude::Attribute<inlineencodings::GenId>,
) -> BTreeSet<Id> {
    find!(value: Id, pattern!(facts, [{ entity @ attribute: ?value }])).collect()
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
            for _ in &authors {
                records.push(RevisionRecord {
                    id,
                    title: *title,
                    content: *content,
                    tags: tags.clone(),
                });
            }
        }
    }
    if legacy {
        let author_count = authors.len().max(1);
        for (title, content) in &title_content {
            for _ in 0..author_count {
                records.push(RevisionRecord {
                    id,
                    title: *title,
                    content: *content,
                    tags: tags.clone(),
                });
            }
        }
    }
    records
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

impl FrontierModel {
    fn load(host: &Host) -> Result<Self, String> {
        let facts = host.facts(DEFAULT_SCOPE_ID);
        let texts = host.texts();
        let records = entries(&facts);
        let mut out_entries = Vec::with_capacity(records.len());
        let mut selectors: BTreeMap<Id, BTreeSet<usize>> = BTreeMap::new();
        let mut tag_name_cache: BTreeMap<Id, String> = BTreeMap::new();

        for (index, entry) in records.iter().enumerate() {
            let label = entry.label();
            let mut states = Vec::with_capacity(entry.frontier.len());
            for revision in &entry.frontier {
                let title = read_text(&texts, revision.title)?;
                let content = read_text(&texts, revision.content)?;
                let mut tags = BTreeSet::new();
                for &tag in &revision.tags {
                    let name = if let Some(cached) = tag_name_cache.get(&tag) {
                        cached.clone()
                    } else {
                        let resolved = tag_display_name(&facts, &texts, tag)?;
                        tag_name_cache.insert(tag, resolved.clone());
                        resolved
                    };
                    tags.insert(name);
                }
                let links = extract_link_targets(&content);
                states.push(FrontierState {
                    revision: revision.id,
                    title,
                    tags,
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

        Ok(Self {
            entries: out_entries,
            selectors,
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

    fn active_entries(&self) -> impl Iterator<Item = &FrontierEntry> {
        self.entries.iter().filter(|entry| entry.active)
    }

    fn active_count(&self) -> usize {
        self.active_entries().count()
    }

    fn state_count(&self) -> usize {
        self.active_entries().map(|entry| entry.states.len()).sum()
    }
}

// ── Reports & rendering ─────────────────────────────────────────────────────

fn short(value: &str, chars: usize) -> String {
    value.chars().take(chars).collect()
}

fn fraction(numerator: usize, denominator: usize) -> f64 {
    if denominator == 0 {
        0.0
    } else {
        100.0 * numerator as f64 / denominator as f64
    }
}

fn parse_top(host: &Host, default: usize) -> Result<usize, String> {
    host.only_arguments(&["top"])?;
    match host.integer("top")? {
        None => Ok(default),
        Some(value) => usize::try_from(value)
            .map_err(|_| format!("argument `top` must be >= 0, got {value}")),
    }
}

fn tool_health(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    let model = FrontierModel::load(host)?;
    let (mut total, mut unique, mut ambiguous, mut missing) = (0usize, 0usize, 0usize, 0usize);
    for state in model.active_entries().flat_map(|entry| &entry.states) {
        for &target in &state.links {
            total += 1;
            match model.resolve(target) {
                LinkResolution::Unique(_) => unique += 1,
                LinkResolution::Ambiguous(_) => ambiguous += 1,
                LinkResolution::Missing => missing += 1,
            }
        }
    }
    let entries_count = model.active_count();
    let states_count = model.state_count();
    let forks = model
        .active_entries()
        .filter(|entry| entry.states.len() > 1)
        .count();
    let unanimous_orphans = model
        .active_entries()
        .filter(|entry| entry.states.iter().all(|state| state.links.is_empty()))
        .count();
    let mixed_orphans = model
        .active_entries()
        .filter(|entry| {
            entry.states.iter().any(|state| state.links.is_empty())
                && entry.states.iter().any(|state| !state.links.is_empty())
        })
        .count();

    let mut out = String::new();
    let _ = writeln!(out, "=== KNOWLEDGE HEALTH: Research Health ===\n");
    let _ = writeln!(out, "Logical entries:       {entries_count}");
    let _ = writeln!(out, "Current states:        {states_count}");
    let _ = writeln!(out, "Forked entries:        {forks}");
    let _ = writeln!(out, "Outgoing references:   {total}");
    let _ = writeln!(out, "  resolved uniquely:   {unique}");
    let _ = writeln!(out, "  ambiguous selector:  {ambiguous}");
    let _ = writeln!(out, "  unresolved selector: {missing}");
    let _ = writeln!(
        out,
        "Unanimous orphans:     {unanimous_orphans} ({:.0}% of entries)",
        fraction(unanimous_orphans, entries_count)
    );
    let _ = writeln!(out, "Mixed orphan forks:    {mixed_orphans}");
    Ok(out)
}

fn tool_tag_counts(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    let model = FrontierModel::load(host)?;
    let mut counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for entry in model.active_entries() {
        let mut entry_tags = BTreeSet::new();
        for state in &entry.states {
            for tag in &state.tags {
                counts.entry(tag.clone()).or_default().0 += 1;
                entry_tags.insert(tag.clone());
            }
        }
        for tag in entry_tags {
            counts.entry(tag).or_default().1 += 1;
        }
    }
    let mut rows: Vec<_> = counts.into_iter().collect();
    rows.sort_by(|left, right| right.1 .1.cmp(&left.1 .1).then_with(|| left.0.cmp(&right.0)));

    let mut out = String::new();
    let _ = writeln!(out, "=== KNOWLEDGE HEALTH: Current Tag Evidence ===\n");
    let _ = writeln!(out, "{:<27} {:>8} {:>8}", "tag", "states", "entries");
    for (tag, (states, entries_count)) in rows {
        let _ = writeln!(out, "{:<27} {:>8} {:>8}", tag, states, entries_count);
    }
    Ok(out)
}

fn tool_quality(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    let model = FrontierModel::load(host)?;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "=== KNOWLEDGE HEALTH: Published / Refuted Frontier States ===\n"
    );
    let mut any = false;
    for entry in model.active_entries() {
        let fork = entry.states.len() > 1;
        for state in &entry.states {
            let statuses: Vec<_> = ["published", "refuted"]
                .into_iter()
                .filter(|tag| state.tags.contains(*tag))
                .collect();
            if !statuses.is_empty() {
                any = true;
                let _ = writeln!(
                    out,
                    "[{}] {} — revision {:x}{}",
                    statuses.join(", "),
                    short(&state.title, 65),
                    state.revision,
                    if fork { " [fork]" } else { "" }
                );
            }
        }
    }
    if !any {
        let _ = writeln!(
            out,
            "No current frontier state is tagged published or refuted."
        );
    }
    Ok(out)
}

fn tool_hubs(host: &Host) -> Result<String, String> {
    let top = parse_top(host, 15)?;
    let model = FrontierModel::load(host)?;
    let mut incoming = vec![0usize; model.entries.len()];
    let mut ambiguous = 0usize;
    let mut missing = 0usize;
    for state in model.active_entries().flat_map(|entry| &entry.states) {
        for &target in &state.links {
            match model.resolve(target) {
                LinkResolution::Unique(entry) => incoming[entry] += 1,
                LinkResolution::Ambiguous(_) => ambiguous += 1,
                LinkResolution::Missing => missing += 1,
            }
        }
    }
    let mut rows: Vec<_> = incoming.into_iter().enumerate().collect();
    rows.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));

    let mut out = String::new();
    let _ = writeln!(out, "=== KNOWLEDGE HEALTH: Knowledge Hubs ===\n");
    for (index, count) in rows
        .into_iter()
        .filter(|(index, count)| model.entries[*index].active && *count > 0)
        .take(top)
    {
        let row = &model.entries[index];
        let _ = writeln!(
            out,
            "{:>4} <- {} [knowledge:{:x}]",
            count,
            short(&row.title(), 65),
            row.label
        );
    }
    let _ = writeln!(out, "\nExcluded ambiguous references: {ambiguous}");
    let _ = writeln!(out, "Excluded unresolved references: {missing}");
    Ok(out)
}

fn tool_risk(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    let model = FrontierModel::load(host)?;
    let flagged: BTreeSet<usize> = model
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            entry.active
                && entry.states.iter().any(|state| {
                    state.tags.contains("refuted") || state.tags.contains("audit-warning")
                })
        })
        .map(|(index, _)| index)
        .collect();

    let mut out = String::new();
    let _ = writeln!(out, "=== KNOWLEDGE HEALTH: Risk Scan ===\n");
    if flagged.is_empty() {
        let _ = writeln!(
            out,
            "No current entry frontier contains refuted or audit-warning evidence."
        );
        return Ok(out);
    }
    for (index, row) in model
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.active)
    {
        if flagged.contains(&index) {
            continue;
        }
        let mut unique = BTreeSet::new();
        let mut ambiguous: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
        for state in &row.states {
            for &target in &state.links {
                match model.resolve(target) {
                    LinkResolution::Unique(target_idx) if flagged.contains(&target_idx) => {
                        unique.insert(target_idx);
                    }
                    LinkResolution::Ambiguous(candidates)
                        if candidates
                            .iter()
                            .any(|candidate| flagged.contains(candidate)) =>
                    {
                        ambiguous.insert(
                            target,
                            candidates
                                .into_iter()
                                .map(|candidate| model.entries[candidate].label)
                                .collect(),
                        );
                    }
                    _ => {}
                }
            }
        }
        let mut references: BTreeSet<String> = BTreeSet::new();
        for idx in unique {
            let target = &model.entries[idx];
            references.insert(format!(
                "knowledge:{:x} {}",
                target.label,
                short(&target.title(), 45)
            ));
        }
        for (selector, candidates) in ambiguous {
            let list = candidates
                .iter()
                .map(|id| format!("knowledge:{id:x}"))
                .collect::<Vec<_>>()
                .join(", ");
            references.insert(format!(
                "ambiguous selector knowledge:{selector:x}; candidates: {list}"
            ));
        }
        if !references.is_empty() {
            let _ = writeln!(out, "{} [knowledge:{:x}]", short(&row.title(), 65), row.label);
            for reference in references {
                let _ = writeln!(out, "  cites -> {reference}");
            }
        }
    }
    Ok(out)
}

fn tool_orphans(host: &Host) -> Result<String, String> {
    let top = parse_top(host, 20)?;
    let model = FrontierModel::load(host)?;
    let mut rows: Vec<(String, Id, String, bool)> = model
        .active_entries()
        .filter(|entry| entry.states.iter().all(|state| state.links.is_empty()))
        .map(|entry| {
            let title = entry.title();
            (title.to_lowercase(), entry.label, title, entry.states.len() > 1)
        })
        .collect();
    rows.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let total = rows.len();
    rows.truncate(top);

    let mut out = String::new();
    let _ = writeln!(out, "=== KNOWLEDGE HEALTH: Unanimous Orphan Entries ===\n");
    let _ = writeln!(
        out,
        "{total} / {} entries have no outgoing link in any current state\n",
        model.active_count()
    );
    for (_, id, title, fork) in rows {
        let _ = writeln!(
            out,
            "{} [knowledge:{id:x}]{}",
            short(&title, 65),
            if fork { " [fork]" } else { "" }
        );
    }
    Ok(out)
}
