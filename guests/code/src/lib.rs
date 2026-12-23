//! Pure-pile Code catalogue query tools (`code_find`, `code_uses`, `code_show`,
//! `code_dup`, `code_stats`) as a native Rust guest.
//!
//! Leaves host-git `code_ingest`/`code_blame`, WeMM/BM25 `code_index`/
//! `code_search`/`code_candidates`, Discord-coupled `code_share`, Avalanche
//! `code_structure`, and Rust-resolver `code_definition`/`code_references` on
//! built-in Rust.
//!
//! Compiles `faculties/src/schemas/code.rs` directly via `#[path]` (zero
//! mirrored `code::*` pins, zero new `RustDepKit` crates) and preserves exact
//! open-world TribleSpace projections, revision selection (`main`, `ref:*`,
//! `worktree`, `<repo>@<commit prefix>`), provenance footers, near-miss
//! absence verdicts, unresolved-mention spread caveats, non-fatal missing
//! content blobs via `OP_TRY_GET_BLOB`, and byte-for-byte presentation parity
//! with hosted `faculties::code::mcp::Code`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use anybytes::View;
use erlkonig_guest::{Host, HostTexts};
use triblespace::core::blob::{Blob, IntoBlob};
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{find, pattern};
use triblespace::prelude::{
    attributes,
    blobencodings::{RawBytes, UTF8String},
    inlineencodings::{self, Handle, LineLocation, NsTAIInterval},
    Inline, TryFromInline,
};

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/code.rs"]
mod code_schema;

use code_schema::{
    attrs, ItemKind, Visibility, DEFAULT_SCOPE_ID as CODE_SCOPE_ID, EXTRACTOR_RUST_SYN_V2_NAME,
    KIND_ITEM, KIND_REF_MARK, KIND_SCAN,
};

mod file_attr {
    use super::*;
    attributes! {
        /// Exact mirror of `faculties/src/schemas/files.rs` `file::content`
        /// used by `code_show` (`source: true`) to slice stored unit bytes.
        "C1E3A12230595280F22ABEB8733D082C" unsafe as pub content: inlineencodings::Handle<RawBytes>;
    }
}

type TextHandle = Inline<Handle<UTF8String>>;
type BytesHandle = Inline<Handle<RawBytes>>;
type SpanValue = Inline<LineLocation>;
type IntervalValue = Inline<NsTAIInterval>;

erlkonig_guest::export_faculty! {
    "erlkonig_code_find" => code_find,
    "erlkonig_code_uses" => code_uses,
    "erlkonig_code_show" => code_show,
    "erlkonig_code_dup" => code_dup,
    "erlkonig_code_stats" => code_stats,
}

// ---------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------

fn required_string(host: &Host, name: &str) -> Result<String, String> {
    host.string(name)?
        .ok_or_else(|| format!("missing required string argument `{name}`"))
}

fn optional_u64(host: &Host, name: &str, default: u64) -> Result<u64, String> {
    match host.integer(name)? {
        None => Ok(default),
        Some(value) if value >= 0 => Ok(value as u64),
        Some(value) => Err(format!("`{name}` must be a non-negative integer, got {value}")),
    }
}

// ---------------------------------------------------------------------------
// Core helpers & projections (mirroring `faculties/src/code.rs`)
// ---------------------------------------------------------------------------

fn text_handle(text: &str) -> TextHandle {
    let blob: Blob<UTF8String> = text.to_owned().to_blob();
    blob.get_handle()
}

fn span_parts(span: SpanValue) -> (u64, u64, u64, u64) {
    span.try_from_inline()
        .expect("LineLocation decodes infallibly")
}

fn interval_lower(interval: IntervalValue) -> i128 {
    let bounds: std::result::Result<(i128, i128), _> = interval.try_from_inline();
    bounds.map(|(lower, _)| lower).unwrap_or(0)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ScanRow {
    id: Id,
    repo: TextHandle,
    commit: TextHandle,
    observed_at: IntervalValue,
}

fn projected_scans<P: TriblePattern + ?Sized>(facts: &P) -> Vec<ScanRow> {
    find!(
        (id: Id, repo: TextHandle, commit: TextHandle, observed_at: IntervalValue),
        pattern!(facts, [{ ?id @
            metadata::tag: &KIND_SCAN,
            attrs::repo: ?repo,
            attrs::commit: ?commit,
            metadata::created_at: ?observed_at,
        }])
    )
    .map(|(id, repo, commit, observed_at)| ScanRow {
        id,
        repo,
        commit,
        observed_at,
    })
    .collect()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RefMarkRow {
    scan: Id,
    ref_name: TextHandle,
    at: IntervalValue,
}

fn projected_ref_marks<P: TriblePattern + ?Sized>(facts: &P) -> Vec<RefMarkRow> {
    find!(
        (mark: Id, scan: Id, ref_name: TextHandle, at: IntervalValue),
        pattern!(facts, [{ ?mark @
            metadata::tag: &KIND_REF_MARK,
            attrs::scan: ?scan,
            attrs::ref_name: ?ref_name,
            metadata::created_at: ?at,
        }])
    )
    .map(|(_mark, scan, ref_name, at)| RefMarkRow { scan, ref_name, at })
    .collect()
}

fn scan_extractor_names<P: TriblePattern + ?Sized>(facts: &P, scan: Id) -> Vec<TextHandle> {
    find!(
        name: TextHandle,
        pattern!(facts, [
            { scan @ attrs::extractor: _?law },
            { _?law @ metadata::name: ?name },
        ])
    )
    .collect()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Located {
    item: Id,
    placement: Id,
    unit: Id,
    range: SpanValue,
}

fn definitions_in_scan<P: TriblePattern + ?Sized>(
    facts: &P,
    scan: Id,
    name: TextHandle,
) -> Vec<Located> {
    find!(
        (item: Id, placement: Id, unit: Id, range: SpanValue),
        pattern!(facts, [
            { scan @ attrs::holds: ?unit },
            { ?item @ metadata::name: name },
            { ?placement @
                attrs::unit: ?unit,
                attrs::item: ?item,
                attrs::source_range: ?range },
        ])
    )
    .map(|(item, placement, unit, range)| Located {
        item,
        placement,
        unit,
        range,
    })
    .collect()
}

fn usages_in_scan<P: TriblePattern + ?Sized>(
    facts: &P,
    scan: Id,
    identifier: TextHandle,
) -> Vec<Located> {
    find!(
        (item: Id, placement: Id, unit: Id, range: SpanValue),
        pattern!(facts, [
            { scan @ attrs::holds: ?unit },
            { ?item @ attrs::mentions: identifier },
            { ?placement @
                attrs::unit: ?unit,
                attrs::item: ?item,
                attrs::source_range: ?range },
        ])
    )
    .map(|(item, placement, unit, range)| Located {
        item,
        placement,
        unit,
        range,
    })
    .collect()
}

fn items_of_kind_mentioning_in_scan<P: TriblePattern + ?Sized>(
    facts: &P,
    scan: Id,
    kind: &str,
    identifier: TextHandle,
) -> Vec<Located> {
    find!(
        (item: Id, placement: Id, unit: Id, range: SpanValue),
        pattern!(facts, [
            { scan @ attrs::holds: ?unit },
            { ?item @ attrs::kind: kind, attrs::mentions: identifier },
            { ?placement @
                attrs::unit: ?unit,
                attrs::item: ?item,
                attrs::source_range: ?range },
        ])
    )
    .map(|(item, placement, unit, range)| Located {
        item,
        placement,
        unit,
        range,
    })
    .collect()
}

fn placements_of_item<P: TriblePattern + ?Sized>(facts: &P, scan: Id, item: Id) -> Vec<Located> {
    find!(
        (placement: Id, unit: Id, range: SpanValue),
        pattern!(facts, [
            { scan @ attrs::holds: ?unit },
            { ?placement @
                attrs::unit: ?unit,
                attrs::item: item,
                attrs::source_range: ?range },
        ])
    )
    .map(|(placement, unit, range)| Located {
        item,
        placement,
        unit,
        range,
    })
    .collect()
}

fn placement_count_in_scan<P: TriblePattern + ?Sized>(facts: &P, scan: Id) -> usize {
    find!(
        (placement: Id, unit: Id),
        pattern!(facts, [
            { scan @ attrs::holds: ?unit },
            { ?placement @ attrs::unit: ?unit },
        ])
    )
    .count()
}

fn units_in_scan<P: TriblePattern + ?Sized>(facts: &P, scan: Id) -> Vec<Id> {
    find!(unit: Id, pattern!(facts, [{ scan @ attrs::holds: ?unit }])).collect()
}

fn unit_location<P: TriblePattern + ?Sized>(facts: &P, unit: Id) -> Vec<(TextHandle, TextHandle)> {
    find!(
        (repo: TextHandle, path: TextHandle),
        pattern!(facts, [{ unit @ attrs::repo: ?repo, attrs::path: ?path }])
    )
    .collect()
}

fn unit_content<P: TriblePattern + ?Sized>(facts: &P, unit: Id) -> Vec<BytesHandle> {
    find!(
        content: BytesHandle,
        pattern!(facts, [{ unit @ file_attr::content: ?content }])
    )
    .collect()
}

fn import_root_frequency<P: TriblePattern + ?Sized>(facts: &P, root: TextHandle) -> usize {
    find!(
        unit: Id,
        pattern!(facts, [{ ?unit @ attrs::import_root: root }])
    )
    .count()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ItemRow {
    kind: ItemKind,
    visibility: Visibility,
}

fn item_row<P: TriblePattern + ?Sized>(facts: &P, item: Id) -> Vec<ItemRow> {
    find!(
        (kind: TextHandle, visibility: TextHandle),
        pattern!(facts, [{ item @ attrs::kind: ?kind, attrs::visibility: ?visibility }])
    )
    .filter_map(|(kind, visibility)| {
        Some(ItemRow {
            kind: ItemKind::from_text(kind)?,
            visibility: Visibility::from_text(visibility)?,
        })
    })
    .collect()
}

fn item_names<P: TriblePattern + ?Sized>(facts: &P, item: Id) -> Vec<TextHandle> {
    find!(
        name: TextHandle,
        pattern!(facts, [{ item @ metadata::name: ?name }])
    )
    .collect()
}

fn item_doc<P: TriblePattern + ?Sized>(facts: &P, item: Id) -> Vec<TextHandle> {
    find!(doc: TextHandle, pattern!(facts, [{ item @ attrs::doc: ?doc }])).collect()
}

fn item_signature<P: TriblePattern + ?Sized>(facts: &P, item: Id) -> Vec<TextHandle> {
    find!(
        signature: TextHandle,
        pattern!(facts, [{ item @ attrs::signature: ?signature }])
    )
    .collect()
}

fn parse_failures_in_scan<P: TriblePattern + ?Sized>(
    facts: &P,
    scan: Id,
) -> Vec<(Id, TextHandle)> {
    find!(
        (unit: Id, error: TextHandle),
        pattern!(facts, [
            { scan @ attrs::holds: ?unit },
            { ?unit @ attrs::parse_error: ?error },
        ])
    )
    .collect()
}

fn duplicate_placements_between_scans<P: TriblePattern + ?Sized>(
    facts: &P,
    left_scan: Id,
    right_scan: Id,
) -> Vec<(Id, Id, Id, Id, Id)> {
    find!(
        (item: Id, left: Id, right: Id, left_unit: Id, right_unit: Id),
        pattern!(facts, [
            { left_scan @ attrs::holds: ?left_unit },
            { right_scan @ attrs::holds: ?right_unit },
            { ?left @ attrs::unit: ?left_unit, attrs::item: ?item },
            { ?right @ attrs::unit: ?right_unit, attrs::item: ?item },
        ])
    )
    .collect()
}

fn items_of_kind_in_scan<P: TriblePattern + ?Sized>(
    facts: &P,
    scan: Id,
    kind: &str,
) -> Vec<Located> {
    find!(
        (item: Id, placement: Id, unit: Id, range: SpanValue),
        pattern!(facts, [
            { scan @ attrs::holds: ?unit },
            { ?item @ attrs::kind: kind },
            { ?placement @
                attrs::unit: ?unit,
                attrs::item: ?item,
                attrs::source_range: ?range },
        ])
    )
    .map(|(item, placement, unit, range)| Located {
        item,
        placement,
        unit,
        range,
    })
    .collect()
}

fn all_item_ids<P: TriblePattern + ?Sized>(facts: &P) -> Vec<Id> {
    find!(item: Id, pattern!(facts, [{ ?item @ metadata::tag: &KIND_ITEM }])).collect()
}

// ---------------------------------------------------------------------------
// Text cache & model types
// ---------------------------------------------------------------------------

struct Texts<'a> {
    reader: HostTexts<'a>,
    seen: HashMap<[u8; 32], String>,
}

impl<'a> Texts<'a> {
    fn new(reader: HostTexts<'a>) -> Self {
        Self {
            reader,
            seen: HashMap::new(),
        }
    }

    fn get(&mut self, handle: TextHandle) -> Result<String, String> {
        if let Some(text) = self.seen.get(&handle.raw) {
            return Ok(text.clone());
        }
        let value: View<str> = self
            .reader
            .get(handle)
            .map_err(|e| format!("read catalogued text from the pile: {e}"))?;
        let text = value.to_string();
        self.seen.insert(handle.raw, text.clone());
        Ok(text)
    }

    fn first(&mut self, handles: Vec<TextHandle>) -> Result<Option<String>, String> {
        let mut texts: Vec<String> = Vec::new();
        for handle in handles {
            texts.push(self.get(handle)?);
        }
        texts.sort();
        Ok(texts.into_iter().next())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ScanSummary {
    id: Id,
    repo: String,
    commit: String,
    observed_at: i128,
    chosen_as: Option<String>,
}

impl ScanSummary {
    fn label(&self) -> String {
        let commit = if self.commit.starts_with("worktree:") {
            "worktree".to_owned()
        } else {
            self.commit.chars().take(8).collect()
        };
        format!("{}@{}", self.repo, commit)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Provenance {
    scans: Vec<ScanSummary>,
    units: usize,
    placements: usize,
    extractor: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Hit {
    item: Id,
    unit: Id,
    repo: String,
    path: String,
    line: u64,
    end_line: u64,
    kind: Option<String>,
    name: Option<String>,
    signature: Option<String>,
    doc: Option<String>,
}

impl Hit {
    fn location(&self) -> String {
        format!("{}/{}:{}", self.repo, self.path, self.line)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum Revision {
    #[default]
    Latest,
    Worktree,
    Selector(String),
}

impl Revision {
    fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            None | Some("") => Self::Latest,
            Some("worktree") => Self::Worktree,
            Some(selector) => Self::Selector(selector.to_owned()),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Filter {
    kind: Option<String>,
    repo: Option<String>,
    revision: Revision,
}

// ---------------------------------------------------------------------------
// Selection & query assembly
// ---------------------------------------------------------------------------

fn select_scans<P: TriblePattern + ?Sized>(
    facts: &P,
    texts: &mut Texts<'_>,
    filter: &Filter,
) -> Result<Vec<ScanSummary>, String> {
    let mut by_id: BTreeMap<Id, ScanSummary> = BTreeMap::new();
    for row in projected_scans(facts) {
        let observed_at = interval_lower(row.observed_at);
        if let Some(known) = by_id.get_mut(&row.id) {
            known.observed_at = known.observed_at.max(observed_at);
            continue;
        }
        by_id.insert(
            row.id,
            ScanSummary {
                id: row.id,
                repo: texts.get(row.repo)?,
                commit: texts.get(row.commit)?,
                observed_at,
                chosen_as: None,
            },
        );
    }

    let mut stamped: BTreeMap<(String, Id), i128> = BTreeMap::new();
    for row in projected_ref_marks(facts) {
        if !by_id.contains_key(&row.scan) {
            continue;
        }
        let at = interval_lower(row.at);
        stamped
            .entry((texts.get(row.ref_name)?, row.scan))
            .and_modify(|latest| *latest = (*latest).max(at))
            .or_insert(at);
    }

    let mut all: Vec<ScanSummary> = by_id.into_values().collect();
    if let Some(repo) = &filter.repo {
        all.retain(|scan| &scan.repo == repo);
    }

    let mut selected = match &filter.revision {
        Revision::Latest => {
            let marked = newest_for_ref(&all, &stamped, "main");
            let mut chosen: BTreeMap<String, ScanSummary> = BTreeMap::new();
            for scan in marked {
                chosen.insert(
                    scan.repo.clone(),
                    ScanSummary {
                        chosen_as: Some("main".to_owned()),
                        ..scan
                    },
                );
            }
            let mut newest: BTreeMap<String, ScanSummary> = BTreeMap::new();
            for scan in all {
                if chosen.contains_key(&scan.repo) {
                    continue;
                }
                newest
                    .entry(scan.repo.clone())
                    .and_modify(|current| {
                        if scan.observed_at > current.observed_at {
                            *current = scan.clone();
                        }
                    })
                    .or_insert(scan);
            }
            for (repo, scan) in newest {
                chosen.insert(
                    repo,
                    ScanSummary {
                        chosen_as: Some(
                            "newest observed; no scan of this repository is marked main".to_owned(),
                        ),
                        ..scan
                    },
                );
            }
            chosen.into_values().collect::<Vec<_>>()
        }
        Revision::Worktree => all
            .into_iter()
            .filter(|scan| scan.commit.starts_with("worktree:"))
            .collect(),
        Revision::Selector(selector) => {
            let (repo, revision) = match selector.split_once('@') {
                Some((repo, revision)) => (Some(repo), revision),
                None => (None, selector.as_str()),
            };
            let all = all
                .into_iter()
                .filter(|scan| repo.is_none_or(|repo| scan.repo == repo));
            if let Some(name) = revision.strip_prefix("ref:") {
                let all: Vec<ScanSummary> = all.collect();
                newest_for_ref(&all, &stamped, name)
                    .into_iter()
                    .map(|scan| ScanSummary {
                        chosen_as: Some(format!("ref:{name}")),
                        ..scan
                    })
                    .collect()
            } else {
                all.filter(|scan| {
                    if revision == "worktree" {
                        scan.commit.starts_with("worktree:")
                    } else {
                        scan.commit.starts_with(revision)
                    }
                })
                .collect()
            }
        }
    };
    selected.sort_by(|left, right| left.repo.cmp(&right.repo));
    Ok(selected)
}

fn newest_for_ref(
    scans: &[ScanSummary],
    stamped: &BTreeMap<(String, Id), i128>,
    name: &str,
) -> Vec<ScanSummary> {
    let mut newest: BTreeMap<&str, (i128, &ScanSummary)> = BTreeMap::new();
    for scan in scans {
        let Some(&at) = stamped.get(&(name.to_owned(), scan.id)) else {
            continue;
        };
        newest
            .entry(scan.repo.as_str())
            .and_modify(|current| {
                if at > current.0 || (at == current.0 && scan.id < current.1.id) {
                    *current = (at, scan);
                }
            })
            .or_insert((at, scan));
    }
    newest.into_values().map(|(_, scan)| scan.clone()).collect()
}

fn scan_extractor_label<P: TriblePattern + ?Sized>(
    facts: &P,
    texts: &mut Texts<'_>,
    scans: &[ScanSummary],
) -> Result<String, String> {
    let mut names = BTreeSet::new();
    for scan in scans {
        for handle in scan_extractor_names(facts, scan.id) {
            names.insert(texts.get(handle)?);
        }
    }
    if names.is_empty() {
        Ok(EXTRACTOR_RUST_SYN_V2_NAME.to_owned())
    } else {
        Ok(names.into_iter().collect::<Vec<_>>().join(", "))
    }
}

fn build_provenance<P: TriblePattern + ?Sized>(
    facts: &P,
    texts: &mut Texts<'_>,
    scans: &[ScanSummary],
) -> Result<Provenance, String> {
    let mut units = 0;
    let mut placements = 0;
    for scan in scans {
        units += units_in_scan(facts, scan.id).len();
        placements += placement_count_in_scan(facts, scan.id);
    }
    let extractor = scan_extractor_label(facts, texts, scans)?;
    Ok(Provenance {
        scans: scans.to_vec(),
        units,
        placements,
        extractor,
    })
}

fn build_hit<P: TriblePattern + ?Sized>(
    facts: &P,
    texts: &mut Texts<'_>,
    scan: &ScanSummary,
    located: Located,
) -> Result<Hit, String> {
    let (repo, path) = match unit_location(facts, located.unit).into_iter().next() {
        Some((repo, path)) => (texts.get(repo)?, texts.get(path)?),
        None => (scan.repo.clone(), "?".to_owned()),
    };
    let row = item_row(facts, located.item).into_iter().next();
    let (line, _, end_line, _) = span_parts(located.range);
    Ok(Hit {
        item: located.item,
        unit: located.unit,
        repo,
        path,
        line,
        end_line,
        kind: row.map(|row| row.kind.name().to_owned()),
        name: texts.first(item_names(facts, located.item))?,
        signature: texts.first(item_signature(facts, located.item))?,
        doc: texts.first(item_doc(facts, located.item))?,
    })
}

fn keeps(hit: &Hit, filter: &Filter) -> bool {
    if let Some(kind) = &filter.kind {
        if hit.kind.as_deref() != Some(kind.as_str()) {
            return false;
        }
    }
    if let Some(repo) = &filter.repo {
        if &hit.repo != repo {
            return false;
        }
    }
    true
}

fn sort_hits(hits: &mut [Hit]) {
    hits.sort_by(|left, right| {
        left.repo
            .cmp(&right.repo)
            .then(left.path.cmp(&right.path))
            .then(left.line.cmp(&right.line))
    });
}

fn spread_caveat(hits: &[Hit]) -> Option<String> {
    if hits.len() < 60 {
        return None;
    }
    let units: BTreeSet<(&str, &str)> = hits
        .iter()
        .map(|hit| (hit.repo.as_str(), hit.path.as_str()))
        .collect();
    let repos: BTreeSet<&str> = hits.iter().map(|hit| hit.repo.as_str()).collect();
    Some(format!(
        "{} item(s) across {} file(s) across {} repo(s). `mentions` is UNRESOLVED: \
these are declarations that spell this identifier, not resolved references to one \
definition, so a common name returns a list this catalogue cannot narrow.",
        hits.len(),
        units.len(),
        repos.len(),
    ))
}

fn near_miss_candidates(name: &str) -> Vec<String> {
    let mut candidates: BTreeSet<String> = BTreeSet::new();

    let camel = split_camel(name);
    for window in 1..camel.len() {
        candidates.insert(camel[..window].concat());
        candidates.insert(camel[window..].concat());
    }
    for word in &camel {
        candidates.insert((*word).to_owned());
    }

    let snake: Vec<&str> = name.split('_').filter(|part| !part.is_empty()).collect();
    for window in 1..snake.len() {
        candidates.insert(snake[..window].join("_"));
        candidates.insert(snake[window..].join("_"));
    }
    for word in &snake {
        candidates.insert((*word).to_owned());
    }

    candidates.remove(name);
    candidates.retain(|candidate| candidate.len() >= 3);
    candidates.into_iter().collect()
}

fn split_camel(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for character in name.chars() {
        if character.is_uppercase() && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        current.push(character);
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn resolve_id_prefix(input: &str, candidates: impl IntoIterator<Item = Id>) -> Result<Id, String> {
    let trimmed = input.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err("empty id".to_owned());
    }
    if trimmed.len() == 32 {
        return Id::from_hex(&trimmed).ok_or_else(|| format!("invalid id '{trimmed}'"));
    }
    let mut matches: HashSet<Id> = HashSet::new();
    for id in candidates {
        if format!("{id:x}").starts_with(&trimmed) {
            matches.insert(id);
        }
    }
    match matches.len() {
        0 => Err(format!("no id starts with '{trimmed}'")),
        1 => Ok(matches.into_iter().next().unwrap()),
        n => Err(format!(
            "{n} matches for prefix '{trimmed}'; provide a longer prefix"
        )),
    }
}

fn resolve_item<P: TriblePattern + ?Sized>(
    facts: &P,
    texts: &mut Texts<'_>,
    scans: &[ScanSummary],
    selector: &str,
    filter: &Filter,
) -> Result<Id, String> {
    let trimmed = selector.trim();
    if trimmed
        .chars()
        .all(|character| character.is_ascii_hexdigit())
        && trimmed.len() >= 4
    {
        if let Ok(id) = resolve_id_prefix(trimmed, all_item_ids(facts)) {
            return Ok(id);
        }
    }
    let handle = text_handle(trimmed);
    for scan in scans {
        for located in definitions_in_scan(facts, scan.id, handle) {
            if filter.kind.is_none() || keeps(&build_hit(facts, texts, scan, located)?, filter) {
                return Ok(located.item);
            }
        }
    }
    Err(format!("no catalogued item matches {selector:?}"))
}

fn item_source<P: TriblePattern + ?Sized>(
    facts: &P,
    reader: HostTexts<'_>,
    hit: &Hit,
) -> Result<Option<String>, String> {
    for handle in unit_content(facts, hit.unit) {
        let Some(bytes) = reader
            .try_get_raw(handle.raw)
            .map_err(|e| format!("read catalogued unit bytes from the pile: {e}"))?
        else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let start = hit.line.saturating_sub(1) as usize;
        let end = (hit.end_line as usize).min(text.lines().count());
        if start >= end {
            continue;
        }
        return Ok(Some(
            text.lines()
                .skip(start)
                .take(end - start)
                .collect::<Vec<_>>()
                .join("\n"),
        ));
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Rendering (byte-for-byte parity with `faculties/src/code/render.rs`)
// ---------------------------------------------------------------------------

fn grouped(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(character);
    }
    out
}

fn first_line(text: &str, limit: usize) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() <= limit {
        return line.to_owned();
    }
    let cut = line
        .char_indices()
        .nth(limit)
        .map(|(at, _)| at)
        .unwrap_or(line.len());
    format!("{}…", &line[..cut])
}

fn write_provenance(provenance: &Provenance, out: &mut String) {
    if provenance.scans.is_empty() {
        writeln!(
            out,
            "searched NOTHING: this pile holds no Code scan. Run `code ingest <dir>...` first."
        )
        .unwrap();
        return;
    }
    writeln!(
        out,
        "searched {} placement(s) over {} unit(s)",
        grouped(provenance.placements),
        grouped(provenance.units),
    )
    .unwrap();
    let labels: Vec<String> = provenance
        .scans
        .iter()
        .map(|scan| match &scan.chosen_as {
            Some(why) => format!("{} ({why})", scan.label()),
            None => scan.label(),
        })
        .collect();
    writeln!(out, "  {}", labels.join(" · ")).unwrap();
    writeln!(out, "  extractor {}", provenance.extractor).unwrap();
}

fn write_hit_line(hit: &Hit, indent: &str, out: &mut String) {
    let kind = hit.kind.as_deref().unwrap_or("?");
    let name = hit.name.as_deref().unwrap_or("—");
    writeln!(out, "{indent}{:<7} {:<32} {}", kind, name, hit.location()).unwrap();
    if let Some(signature) = &hit.signature {
        writeln!(out, "{indent}        {}", first_line(signature, 140)).unwrap();
    }
    if let Some(doc) = &hit.doc {
        writeln!(out, "{indent}        \"{}\"", first_line(doc, 120)).unwrap();
    }
}

// ---------------------------------------------------------------------------
// Exported tool implementations
// ---------------------------------------------------------------------------

fn code_find(host: &Host) -> Result<String, String> {
    host.only_arguments(&["name", "kind", "repo", "at"])?;
    let name = required_string(host, "name")?;
    let filter = Filter {
        kind: host.string("kind")?,
        repo: host.string("repo")?,
        revision: Revision::parse(host.string("at")?.as_deref()),
    };
    if !host.role_present(CODE_SCOPE_ID)? {
        return Err("workspace collection role code is unconfigured".to_owned());
    }
    let facts = host.facts(CODE_SCOPE_ID);
    let mut texts = Texts::new(host.texts());
    let scans = select_scans(&facts, &mut texts, &filter)?;
    let provenance = build_provenance(&facts, &mut texts, &scans)?;

    let handle = text_handle(&name);
    let mut hits = Vec::new();
    for scan in &scans {
        for located in definitions_in_scan(&facts, scan.id, handle) {
            hits.push(build_hit(&facts, &mut texts, scan, located)?);
        }
    }
    hits.retain(|hit| keeps(hit, &filter));
    sort_hits(&mut hits);
    hits.dedup_by(|left, right| left.item == right.item && left.location() == right.location());

    let mut near = Vec::new();
    if hits.is_empty() {
        for candidate in near_miss_candidates(&name) {
            let candidate_handle = text_handle(&candidate);
            for scan in &scans {
                for located in definitions_in_scan(&facts, scan.id, candidate_handle) {
                    near.push(build_hit(&facts, &mut texts, scan, located)?);
                }
            }
        }
        near.retain(|hit| keeps(hit, &filter));
        sort_hits(&mut near);
        near.dedup_by(|left, right| left.location() == right.location());
        near.truncate(8);
    }

    let mut out = String::new();
    if hits.is_empty() {
        writeln!(out, "{name} — ABSENT").unwrap();
        writeln!(
            out,
            "  no declaration named `{name}` in {} unit(s) at {} scanned revision(s)",
            grouped(provenance.units),
            provenance.scans.len(),
        )
        .unwrap();
        if !near.is_empty() {
            writeln!(out, "  nearby (NOT answers; name-similar declarations):").unwrap();
            for hit in &near {
                write_hit_line(hit, "    ", &mut out);
            }
        }
        writeln!(out, "  `code blame {name}` searches history for a removal.").unwrap();
    } else {
        writeln!(out, "{name} — {} declaration(s)", grouped(hits.len())).unwrap();
        for hit in &hits {
            write_hit_line(hit, "  ", &mut out);
        }
    }
    out.push('\n');
    write_provenance(&provenance, &mut out);
    Ok(out)
}

fn code_uses(host: &Host) -> Result<String, String> {
    host.only_arguments(&["identifier", "imports", "kind", "repo", "at"])?;
    let identifier = required_string(host, "identifier")?;
    let imports = host.flag("imports")?.unwrap_or(false);
    let filter = Filter {
        kind: host.string("kind")?,
        repo: host.string("repo")?,
        revision: Revision::parse(host.string("at")?.as_deref()),
    };
    if !host.role_present(CODE_SCOPE_ID)? {
        return Err("workspace collection role code is unconfigured".to_owned());
    }
    let facts = host.facts(CODE_SCOPE_ID);
    let mut texts = Texts::new(host.texts());
    let scans = select_scans(&facts, &mut texts, &filter)?;
    let provenance = build_provenance(&facts, &mut texts, &scans)?;

    let mut out = String::new();
    if imports {
        let count = import_root_frequency(&facts, text_handle(&identifier));
        writeln!(
            out,
            "{identifier} — first segment of a `use` path in {count} unit(s)"
        )
        .unwrap();
        out.push('\n');
        write_provenance(&provenance, &mut out);
        return Ok(out);
    }

    let handle = text_handle(&identifier);
    let mut hits = Vec::new();
    for scan in &scans {
        let located = match filter.kind.as_deref() {
            Some(kind) => items_of_kind_mentioning_in_scan(&facts, scan.id, kind, handle),
            None => usages_in_scan(&facts, scan.id, handle),
        };
        for located in located {
            hits.push(build_hit(&facts, &mut texts, scan, located)?);
        }
    }
    hits.retain(|hit| keeps(hit, &filter));
    sort_hits(&mut hits);
    hits.dedup_by(|left, right| left.location() == right.location());

    if hits.is_empty() {
        writeln!(out, "{identifier} — NOT NAMED ANYWHERE").unwrap();
        writeln!(
            out,
            "  no catalogued declaration syntactically names `{identifier}` in {} unit(s)",
            grouped(provenance.units),
        )
        .unwrap();
    } else {
        writeln!(out, "{identifier} — named by {} declaration(s)", grouped(hits.len())).unwrap();
        if let Some(caveat) = spread_caveat(&hits) {
            writeln!(out, "  {caveat}").unwrap();
            out.push('\n');
        }
        for hit in hits.iter().take(200) {
            write_hit_line(hit, "  ", &mut out);
        }
        if hits.len() > 200 {
            writeln!(out, "  … and {} more", grouped(hits.len() - 200)).unwrap();
        }
    }
    out.push('\n');
    write_provenance(&provenance, &mut out);
    Ok(out)
}

fn code_show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["selector", "source", "kind", "repo", "at"])?;
    let selector = required_string(host, "selector")?;
    let with_source = host.flag("source")?.unwrap_or(false);
    let filter = Filter {
        kind: host.string("kind")?,
        repo: host.string("repo")?,
        revision: Revision::parse(host.string("at")?.as_deref()),
    };
    if !host.role_present(CODE_SCOPE_ID)? {
        return Err("workspace collection role code is unconfigured".to_owned());
    }
    let facts = host.facts(CODE_SCOPE_ID);
    let mut texts = Texts::new(host.texts());
    let scans = select_scans(&facts, &mut texts, &filter)?;
    let provenance = build_provenance(&facts, &mut texts, &scans)?;

    let item = resolve_item(&facts, &mut texts, &scans, &selector, &filter)?;
    let mut places = Vec::new();
    for scan in &scans {
        for located in placements_of_item(&facts, scan.id, item) {
            places.push(build_hit(&facts, &mut texts, scan, located)?);
        }
    }
    places.retain(|place| keeps(place, &filter));
    sort_hits(&mut places);
    places.dedup_by(|left, right| left.location() == right.location());

    let head = places
        .first()
        .cloned()
        .ok_or_else(|| format!("item {item:x} has no placement in the selected revisions"))?;

    let source = if with_source {
        item_source(&facts, host.texts(), &head)?
    } else {
        None
    };

    let mut out = String::new();
    writeln!(out, "item {:x}", head.item).unwrap();
    write_hit_line(&head, "  ", &mut out);
    if places.len() > 1 {
        writeln!(
            out,
            "  placed in {} location(s) — byte-identical code is ONE item:",
            places.len()
        )
        .unwrap();
        for place in &places {
            writeln!(out, "    {}", place.location()).unwrap();
        }
    }
    if let Some(source) = &source {
        out.push('\n');
        for line in source.lines() {
            writeln!(out, "  {line}").unwrap();
        }
    }
    out.push('\n');
    write_provenance(&provenance, &mut out);
    Ok(out)
}

struct DuplicateGroup {
    name: Option<String>,
    kind: Option<String>,
    lines: u64,
    places: Vec<Hit>,
}

fn code_dup(host: &Host) -> Result<String, String> {
    host.only_arguments(&["min_lines", "cross_repo", "repo", "at"])?;
    let min_lines = optional_u64(host, "min_lines", 8)?;
    let cross_repo = host.flag("cross_repo")?.unwrap_or(false);
    let filter = Filter {
        kind: None,
        repo: host.string("repo")?,
        revision: Revision::parse(host.string("at")?.as_deref()),
    };
    if !host.role_present(CODE_SCOPE_ID)? {
        return Err("workspace collection role code is unconfigured".to_owned());
    }
    let facts = host.facts(CODE_SCOPE_ID);
    let mut texts = Texts::new(host.texts());
    let scans = select_scans(&facts, &mut texts, &filter)?;
    let provenance = build_provenance(&facts, &mut texts, &scans)?;

    let mut pairs: BTreeSet<(Id, Id, Id)> = BTreeSet::new();
    for (index, left_scan) in scans.iter().enumerate() {
        for right_scan in &scans[index..] {
            for (item, left, right, _, _) in
                duplicate_placements_between_scans(&facts, left_scan.id, right_scan.id)
            {
                if left == right {
                    continue;
                }
                let (low, high) = if left < right {
                    (left, right)
                } else {
                    (right, left)
                };
                pairs.insert((item, low, high));
            }
        }
    }

    let mut by_item: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
    for (item, left, right) in pairs {
        let entry = by_item.entry(item).or_default();
        entry.insert(left);
        entry.insert(right);
    }

    let mut groups = Vec::new();
    for (item, placements) in by_item {
        let mut places = Vec::new();
        for scan in &scans {
            for located in placements_of_item(&facts, scan.id, item) {
                if placements.contains(&located.placement) {
                    places.push(build_hit(&facts, &mut texts, scan, located)?);
                }
            }
        }
        sort_hits(&mut places);
        places.dedup_by(|left, right| left.location() == right.location());
        if places.len() < 2 {
            continue;
        }
        let lines = places
            .iter()
            .map(|place| place.end_line.saturating_sub(place.line) + 1)
            .max()
            .unwrap_or(1);
        if lines < min_lines {
            continue;
        }
        if cross_repo {
            let repos: BTreeSet<&str> = places.iter().map(|place| place.repo.as_str()).collect();
            if repos.len() < 2 {
                continue;
            }
        }
        groups.push(DuplicateGroup {
            name: places.first().and_then(|place| place.name.clone()),
            kind: places.first().and_then(|place| place.kind.clone()),
            lines,
            places,
        });
    }
    groups.sort_by(|left, right| {
        right
            .places
            .len()
            .cmp(&left.places.len())
            .then(right.lines.cmp(&left.lines))
            .then(left.name.cmp(&right.name))
    });

    let mut out = String::new();
    if groups.is_empty() {
        writeln!(
            out,
            "no item is placed in more than one location at these revisions"
        )
        .unwrap();
    }
    for group in &groups {
        writeln!(
            out,
            "{} {} — {} placement(s), {} line(s)",
            group.kind.as_deref().unwrap_or("?"),
            group.name.as_deref().unwrap_or("—"),
            group.places.len(),
            group.lines,
        )
        .unwrap();
        for place in &group.places {
            writeln!(out, "    {}", place.location()).unwrap();
        }
    }
    out.push('\n');
    writeln!(
        out,
        "these are EXACT duplicates: one item, several placements. Exact means the normalized \
token stream, and under rust-syn-v1 that stream carries `///` doc comments — so two identical \
bodies are two items when only one of them is documented, and this count is a FLOOR. \
Near-duplicates are out of scope: an exact match is what content addressing can see, and nothing \
here approximates."
    )
    .unwrap();
    write_provenance(&provenance, &mut out);
    Ok(out)
}

fn code_stats(host: &Host) -> Result<String, String> {
    host.only_arguments(&["repo", "at"])?;
    let filter = Filter {
        kind: None,
        repo: host.string("repo")?,
        revision: Revision::parse(host.string("at")?.as_deref()),
    };
    if !host.role_present(CODE_SCOPE_ID)? {
        return Err("workspace collection role code is unconfigured".to_owned());
    }
    let facts = host.facts(CODE_SCOPE_ID);
    let mut texts = Texts::new(host.texts());
    let scans = select_scans(&facts, &mut texts, &filter)?;

    let mut out = String::new();
    let mut total_units = 0;
    let mut total_placements = 0;
    for scan in &scans {
        let units = units_in_scan(&facts, scan.id).len();
        let placements = placement_count_in_scan(&facts, scan.id);
        total_units += units;
        total_placements += placements;
        let parse_failures = parse_failures_in_scan(&facts, scan.id).len();
        let mut kinds = Vec::new();
        for kind in [
            ItemKind::Fn,
            ItemKind::Struct,
            ItemKind::Enum,
            ItemKind::Trait,
            ItemKind::Impl,
            ItemKind::Mod,
            ItemKind::Use,
            ItemKind::Const,
            ItemKind::Static,
            ItemKind::Type,
            ItemKind::Macro,
        ] {
            let count = items_of_kind_in_scan(&facts, scan.id, kind.name()).len();
            if count > 0 {
                kinds.push((kind.name().to_owned(), count));
            }
        }
        kinds.sort_by(|left, right| right.1.cmp(&left.1));
        writeln!(
            out,
            "{}: {} unit(s), {} placement(s), {} parse failure(s)",
            scan.label(),
            grouped(units),
            grouped(placements),
            grouped(parse_failures),
        )
        .unwrap();
        if !kinds.is_empty() {
            let line: Vec<String> = kinds
                .iter()
                .map(|(kind, count)| format!("{kind} {}", grouped(*count)))
                .collect();
            writeln!(out, "  {}", line.join(" · ")).unwrap();
        }
    }
    let extractor = scan_extractor_label(&facts, &mut texts, &scans)?;
    let provenance = Provenance {
        scans,
        units: total_units,
        placements: total_placements,
        extractor,
    };
    out.push('\n');
    write_provenance(&provenance, &mut out);
    Ok(out)
}
