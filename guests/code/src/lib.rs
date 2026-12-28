//! Pure-pile catalogue, structure, navigation, architecture and history queries.
//! Git operations on a checkout, indexing, candidate resolution and sharing remain hosted.
//!
//! Compiles `faculties/src/schemas/code.rs` directly via `#[path]` (zero
//! mirrored `code::*` pins, zero new `RustDepKit` crates) and preserves exact
//! open-world TribleSpace projections, revision selection (`main`, `ref:*`,
//! `worktree`, `<repo>@<commit prefix>`), provenance footers, near-miss
//! absence verdicts, unresolved-mention spread caveats, non-fatal missing
//! content blobs via `OP_TRY_GET_BLOB`, and byte-for-byte presentation parity
//! with hosted `faculties::code::mcp::Code`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;

use anybytes::View;
use erlkonig_guest::{Host, HostTexts};
use triblespace::core::blob::{Blob, IntoBlob};
use triblespace::core::id::{ufoid, Id};
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::reactive::analysis::{analyze, TerminationVerdict};
use triblespace::core::reactive::schema as r;
use triblespace::core::reactive::{text, Environment, Progress};
use triblespace::core::repo::BlobStoreGet;
use triblespace::core::trible::{Trible, TribleSet};
use triblespace::macros::{exists, find, pattern};
use triblespace::prelude::{
    attributes,
    blobencodings::{self, RawBytes, UTF8String},
    inlineencodings::{self, Handle, LineLocation, NsTAIInterval},
    Inline, IntoInline,
};

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/code.rs"]
pub(crate) mod code_schema;

mod navigate;
use navigate::{code_definition, code_references};

// Module names expected by the shared navigation renderer.
mod schemas {
    pub(crate) use crate::code_schema as code;
}
use navigate::out;

use code_schema::{
    attrs, ItemKind, Visibility, DEFAULT_SCOPE_ID as CODE_SCOPE_ID, EXTRACTOR_RUST_SYN_V2,
    EXTRACTOR_RUST_SYN_V2_NAME, KIND_BINDING, KIND_DECLARATION, KIND_ITEM, KIND_OCCURRENCE,
    KIND_PLACEMENT, KIND_REF_MARK, KIND_RESOLUTION, KIND_SCAN, RESOLVER_RUST_NAV_V1,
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
    "erlkonig_code_structure" => code_structure,
    "erlkonig_code_definition" => code_definition,
    "erlkonig_code_references" => code_references,
    "erlkonig_code_arch" => code_arch,
    "erlkonig_code_history" => code_history,
    "erlkonig_code_search" => code_search,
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

fn resolver_covered<P: TriblePattern + ?Sized>(facts: &P, scan: Id, resolver: Id) -> bool {
    find!(
        mark: Id,
        pattern!(facts, [{ ?mark @
            metadata::tag: &KIND_RESOLUTION,
            attrs::scan: scan,
            attrs::resolver: resolver,
        }])
    )
    .next()
    .is_some()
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

    fn try_get(&mut self, handle: TextHandle) -> Option<String> {
        if let Some(text) = self.seen.get(&handle.raw) {
            return Some(text.clone());
        }
        let bytes = self.reader.try_get_raw(handle.raw).ok()??;
        let text = std::str::from_utf8(&bytes).ok()?.to_owned();
        self.seen.insert(handle.raw, text.clone());
        Some(text)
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

// ---------------------------------------------------------------------------
// Upward Avalanche structure compiler (mirroring `faculties/src/code/upward.rs`)
// ---------------------------------------------------------------------------

mod upward_attrs {
    use super::*;

    attributes! {
        /// Scopes a scan to one upward-compilation run (`?scan @selected ?scope`).
        "7D532D316CFA7C958127F6061822C48D" as pub selected: inlineencodings::GenId;
        /// Target type name requested for containment analysis (`?scope @target_type ?type_text`).
        "A6A84A5D973F0F1C01DB8547D6C47E08" as pub target_type:
            inlineencodings::Handle<blobencodings::UTF8String>;
        /// A unit belonging to the selected scan (`?unit @unit_in_scope ?scope`).
        "89C5B11DF04831D589D1E47B84337E67" as pub unit_in_scope: inlineencodings::GenId;
        /// Geometric bridge: innermost placement enclosing an occurrence (`?pl @encloses_occ ?occ`).
        "4B6C3639874575C703C528D320399D06" as pub encloses_occ: inlineencodings::GenId;
        /// Geometric bridge: placement defining a declaration (`?pl @defines_decl ?decl`).
        "849EFB422322269A074A19CD7D9F91B6" as pub defines_decl: inlineencodings::GenId;
        /// Snapshot-verified binding validity in a specific scan (`?bind @binding_valid_in ?scan`).
        "06F98FD67E0548B99C5356B16B4D0C24" as pub binding_valid_in: inlineencodings::GenId;
        /// Resolved structural type edge (`?src_item @structural_type_edge ?dst_item`).
        "3766A79E831DB7B70FC220DF7C962169" as pub structural_type_edge: inlineencodings::GenId;
        /// Direct target type in a `struct`/`enum`/`union` field (`?item @holds_target_direct ?type_text`).
        "ADE8723D139E8B03AEF0C8CA0772DA73" as pub holds_target_direct:
            inlineencodings::Handle<blobencodings::UTF8String>;
        /// Direct target type on a `type` alias RHS (`?item @aliases_target_direct ?type_text`).
        "B209A3B7736A5C9A5BBB88C57973739A" as pub aliases_target_direct:
            inlineencodings::Handle<blobencodings::UTF8String>;
        /// Transitive target type containment through fields and/or type aliases (`?item @holds_target ?type_text`).
        "832C711135FA54EE8145CA34EB634E3E" as pub holds_target:
            inlineencodings::Handle<blobencodings::UTF8String>;
        /// UML composition edge (`?src_item @uml_composes ?dst_item`, field of struct/enum/union -> type).
        "A8545D8F224EB423F2220E2D5F266070" as pub uml_composes: inlineencodings::GenId;
        /// General non-field UML dependency (`?src_item @uml_uses ?dst_item`, e.g. impl/fn referencing a type).
        "E8B91F48F114E182BDF61E42BA572A97" as pub uml_uses: inlineencodings::GenId;
        /// Staged intermediate: placement in selected scan (`?pl @pl_in_scope ?scope`).
        "11538BB3E49F112F3D457B53573F11E5" as pub pl_in_scope: inlineencodings::GenId;
        /// Staged intermediate: resolved type occurrence -> declaration (`?occ @resolved_binds ?decl`).
        "EF7E04E17B30ECA1E318FF1B7D11E293" as pub resolved_binds: inlineencodings::GenId;
        /// Staged intermediate: declaration -> item in selected scan (`?decl @decl_item ?dst`).
        "6D7B236E7A93B2AD086ECDE433D655F5" as pub decl_item: inlineencodings::GenId;
        /// Staged intermediate: item -> referenced item (`?src @item_type_ref ?dst`).
        "9F46BB07137D43DCBB14EA5C0E75E103" as pub item_type_ref: inlineencodings::GenId;
    }
}

const UPWARD_BOUNDARY: &str = "syntactic rust-syn-v2 + rust-nav-v1 only; forgets macro expansion, cfg, trait/method dispatch, and cross-crate definitions; retained vs ephemeral lifetime stays a human/review judgement";

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct ContainmentHit {
    path: String,
    item: String,
    kind: String,
    target_type: String,
    witness: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct UmlEdge {
    src_path: String,
    src_name: String,
    src_kind: String,
    dst_path: String,
    dst_name: String,
    dst_kind: String,
}

struct CompiledScan {
    derived: TribleSet,
    verdict: TerminationVerdict,
    strata: usize,
    total_firings: usize,
    total_units: usize,
    v2_units: usize,
    nav_covered: bool,
}

fn contains_span(outer: (u64, u64, u64, u64), inner: (u64, u64, u64, u64)) -> bool {
    (outer.0, outer.1) <= (inner.0, inner.1) && (inner.2, inner.3) <= (outer.2, outer.3)
}

fn span_size(span: (u64, u64, u64, u64)) -> (u64, u64) {
    (
        span.2.saturating_sub(span.0),
        if span.2 == span.0 {
            span.3.saturating_sub(span.1)
        } else {
            u64::MAX
        },
    )
}

fn insert_edge(out: &mut TribleSet, s: Id, a: Id, o: Id) {
    let v: Inline<inlineencodings::GenId> = o.to_inline();
    out.insert(&Trible::force(&s, &a, &v));
}

fn insert_text_edge(out: &mut TribleSet, s: Id, a: Id, o: TextHandle) {
    out.insert(&Trible::force(&s, &a, &o));
}

fn project_scan_inputs<P: TriblePattern + ?Sized>(
    facts: &P,
    scan: Id,
) -> (TribleSet, usize, usize, bool) {
    let mut out = TribleSet::new();

    let units: BTreeSet<Id> =
        find!(u: Id, pattern!(facts, [{ scan @ attrs::holds: ?u }])).collect();
    let total_units = units.len();
    let mut v2_units = 0usize;

    let nav_covered = resolver_covered(facts, scan, RESOLVER_RUST_NAV_V1);

    let mut scan_paths: BTreeSet<TextHandle> = BTreeSet::new();
    let mut all_declared: BTreeSet<Id> = BTreeSet::new();
    let mut placements_by_unit: HashMap<Id, Vec<(Id, (u64, u64, u64, u64))>> = HashMap::new();
    let mut items_in_scan: BTreeSet<Id> = BTreeSet::new();

    for &unit in &units {
        insert_edge(&mut out, scan, attrs::holds.id(), unit);
        for (ext,) in find!((ext: Id), pattern!(facts, [{ unit @ attrs::extractor: ?ext }])) {
            insert_edge(&mut out, unit, attrs::extractor.id(), ext);
            if ext == EXTRACTOR_RUST_SYN_V2 {
                v2_units += 1;
            }
        }
        for (path_h,) in
            find!((path_h: TextHandle), pattern!(facts, [{ unit @ attrs::path: ?path_h }]))
        {
            scan_paths.insert(path_h);
        }
        for (nf,) in find!((nf: Id), pattern!(facts, [{ unit @ attrs::declares: ?nf }])) {
            all_declared.insert(nf);
        }

        let mut pls = Vec::new();
        for (pl, it, range) in find!(
            (pl: Id, it: Id, range: SpanValue),
            pattern!(facts, [{ ?pl @
                metadata::tag: &KIND_PLACEMENT,
                attrs::unit: unit,
                attrs::item: ?it,
                attrs::source_range: ?range,
            }])
        ) {
            insert_edge(&mut out, pl, attrs::unit.id(), unit);
            insert_edge(&mut out, pl, attrs::item.id(), it);
            items_in_scan.insert(it);
            pls.push((pl, span_parts(range)));
        }
        placements_by_unit.insert(unit, pls);
    }

    for &it in &items_in_scan {
        for (k,) in find!((k: TextHandle), pattern!(facts, [{ it @ attrs::kind: ?k }])) {
            insert_text_edge(&mut out, it, attrs::kind.id(), k);
        }
        for (ft,) in
            find!((ft: TextHandle), pattern!(facts, [{ it @ attrs::field_type: ?ft }]))
        {
            insert_text_edge(&mut out, it, attrs::field_type.id(), ft);
        }
        for (at,) in
            find!((at: TextHandle), pattern!(facts, [{ it @ attrs::alias_type: ?at }]))
        {
            insert_text_edge(&mut out, it, attrs::alias_type.id(), at);
        }
    }

    let role_def = text_handle("definition");
    let role_type = text_handle("type");
    let mut seen_decls: BTreeSet<Id> = BTreeSet::new();

    for (&unit, pls) in &placements_by_unit {
        for (occ, range, role) in find!(
            (occ: Id, range: SpanValue, role: TextHandle),
            pattern!(facts, [{ ?occ @
                metadata::tag: &KIND_OCCURRENCE,
                attrs::unit: unit,
                attrs::source_range: ?range,
                attrs::role: ?role,
            }])
        ) {
            if role != role_def && role != role_type {
                continue;
            }
            insert_text_edge(&mut out, occ, attrs::role.id(), role);
            let occ_span = span_parts(range);
            let enclosing_pl = pls
                .iter()
                .filter(|(_, pspan)| contains_span(*pspan, occ_span))
                .min_by_key(|(_, pspan)| span_size(*pspan))
                .map(|(pl, _)| *pl);

            if let Some(pl) = enclosing_pl {
                insert_edge(&mut out, pl, upward_attrs::encloses_occ.id(), occ);
                for (decl,) in
                    find!((decl: Id), pattern!(facts, [{ occ @ attrs::binds: ?decl }]))
                {
                    insert_edge(&mut out, occ, attrs::binds.id(), decl);
                    seen_decls.insert(decl);
                    if role == role_def {
                        insert_edge(&mut out, pl, upward_attrs::defines_decl.id(), decl);
                    }
                }
            }

            for (bind,) in find!(
                (bind: Id),
                pattern!(facts, [{ ?bind @ metadata::tag: &KIND_BINDING, attrs::occurrence: occ }])
            ) {
                let relies_ok =
                    find!(nf: Id, pattern!(facts, [{ bind @ attrs::relies: ?nf }]))
                        .all(|nf| all_declared.contains(&nf));
                let present_ok = find!(
                    p: TextHandle,
                    pattern!(facts, [{ bind @ attrs::present: ?p }])
                )
                .all(|p| scan_paths.contains(&p));
                let absent_ok = find!(
                    p: TextHandle,
                    pattern!(facts, [{ bind @ attrs::absent: ?p }])
                )
                .all(|p| !scan_paths.contains(&p));
                if relies_ok && present_ok && absent_ok {
                    insert_edge(&mut out, bind, upward_attrs::binding_valid_in.id(), scan);
                    insert_edge(&mut out, bind, attrs::occurrence.id(), occ);
                    for (decl,) in
                        find!((decl: Id), pattern!(facts, [{ bind @ attrs::binds: ?decl }]))
                    {
                        insert_edge(&mut out, bind, attrs::binds.id(), decl);
                        seen_decls.insert(decl);
                        if role == role_def {
                            if let Some(pl) = enclosing_pl {
                                insert_edge(&mut out, pl, upward_attrs::defines_decl.id(), decl);
                            }
                        }
                    }
                }
            }
        }
    }

    for &decl in &seen_decls {
        if exists!(
            (),
            pattern!(facts, [{ decl @ metadata::tag: &KIND_DECLARATION }])
        ) {
            insert_edge(&mut out, decl, metadata::tag.id(), KIND_DECLARATION);
        }
    }

    (out, total_units, v2_units, nav_covered)
}

fn parse_upward_rules() -> (TribleSet, Vec<Id>) {
    let mut aliases: Vec<(&str, Id)> = vec![
        ("holds", attrs::holds.id()),
        ("extractor", attrs::extractor.id()),
        ("unit", attrs::unit.id()),
        ("item", attrs::item.id()),
        ("kind", attrs::kind.id()),
        ("field_type", attrs::field_type.id()),
        ("alias_type", attrs::alias_type.id()),
        ("role", attrs::role.id()),
        ("binds", attrs::binds.id()),
        ("occurrence", attrs::occurrence.id()),
        ("tag", metadata::tag.id()),
        ("selected", upward_attrs::selected.id()),
        ("target_type", upward_attrs::target_type.id()),
        ("unit_in_scope", upward_attrs::unit_in_scope.id()),
        ("pl_in_scope", upward_attrs::pl_in_scope.id()),
        ("encloses_occ", upward_attrs::encloses_occ.id()),
        ("defines_decl", upward_attrs::defines_decl.id()),
        ("binding_valid_in", upward_attrs::binding_valid_in.id()),
        ("resolved_binds", upward_attrs::resolved_binds.id()),
        ("decl_item", upward_attrs::decl_item.id()),
        ("item_type_ref", upward_attrs::item_type_ref.id()),
        ("structural_type_edge", upward_attrs::structural_type_edge.id()),
        ("holds_target_direct", upward_attrs::holds_target_direct.id()),
        ("aliases_target_direct", upward_attrs::aliases_target_direct.id()),
        ("holds_target", upward_attrs::holds_target.id()),
        ("uml_composes", upward_attrs::uml_composes.id()),
        ("uml_uses", upward_attrs::uml_uses.id()),
    ];
    for var_name in [
        "scan",
        "scope",
        "u",
        "pl",
        "it",
        "k_field",
        "k_type",
        "k_use",
        "target",
        "v2",
        "rt",
        "kind_decl",
        "src",
        "dst",
        "occ",
        "decl",
        "bind",
        "outer",
        "inner",
    ] {
        aliases.push((var_name, *ufoid()));
    }

    let mut rule_src = String::new();
    let mut emit_rule = |literals: &[&str], matches: &[&str], emits: &[&str]| {
        let rid = *ufoid();
        rule_src.push_str(&format!("rule id\"{rid:x}\" {{\n  operation POSITIVE;\n"));
        for lit in literals {
            rule_src.push_str(&format!("  literal {lit};\n"));
        }
        for m in matches {
            let cid = *ufoid();
            rule_src.push_str(&format!("  matches id\"{cid:x}\" {m};\n"));
        }
        for e in emits {
            let cid = *ufoid();
            rule_src.push_str(&format!("  emits id\"{cid:x}\" {e};\n"));
        }
        rule_src.push_str("}\n");
    };

    let v2_lit = format!("?v2 genid(id\"{:x}\")", EXTRACTOR_RUST_SYN_V2);
    let kind_decl_lit = format!("?kind_decl genid(id\"{:x}\")", KIND_DECLARATION);

    emit_rule(
        &[&v2_lit],
        &[
            "(?scan @selected ?scope)",
            "(?scan @holds ?u)",
            "(?u @extractor ?v2)",
        ],
        &["(?u @unit_in_scope ?scope)"],
    );

    emit_rule(
        &[],
        &["(?u @unit_in_scope ?scope)", "(?pl @unit ?u)"],
        &["(?pl @pl_in_scope ?scope)"],
    );

    emit_rule(
        &["?rt utf8(\"type\")"],
        &[
            "(?pl @pl_in_scope ?scope)",
            "(?pl @encloses_occ ?occ)",
            "(?occ @role ?rt)",
            "(?occ @binds ?decl)",
        ],
        &["(?occ @resolved_binds ?decl)"],
    );
    emit_rule(
        &["?rt utf8(\"type\")"],
        &[
            "(?scan @selected ?scope)",
            "(?bind @binding_valid_in ?scan)",
            "(?bind @occurrence ?occ)",
            "(?occ @role ?rt)",
            "(?bind @binds ?decl)",
        ],
        &["(?occ @resolved_binds ?decl)"],
    );

    emit_rule(
        &[&kind_decl_lit],
        &[
            "(?pl @pl_in_scope ?scope)",
            "(?pl @defines_decl ?decl)",
            "(?decl @tag ?kind_decl)",
            "(?pl @item ?dst)",
        ],
        &["(?decl @decl_item ?dst)"],
    );

    emit_rule(
        &[],
        &[
            "(?pl @pl_in_scope ?scope)",
            "(?pl @item ?src)",
            "(?pl @encloses_occ ?occ)",
            "(?occ @resolved_binds ?decl)",
            "(?decl @decl_item ?dst)",
        ],
        &["(?src @item_type_ref ?dst)"],
    );

    emit_rule(
        &[
            "?k_field utf8(\"struct\")",
            "?k_field utf8(\"enum\")",
            "?k_field utf8(\"union\")",
        ],
        &["(?src @item_type_ref ?dst)", "(?src @kind ?k_field)"],
        &[
            "(?src @structural_type_edge ?dst)",
            "(?src @uml_composes ?dst)",
        ],
    );
    emit_rule(
        &["?k_type utf8(\"type\")"],
        &["(?src @item_type_ref ?dst)", "(?src @kind ?k_type)"],
        &["(?src @structural_type_edge ?dst)"],
    );
    emit_rule(
        &["?k_use utf8(\"fn\")", "?k_use utf8(\"impl\")"],
        &["(?src @item_type_ref ?dst)", "(?src @kind ?k_use)"],
        &["(?src @uml_uses ?dst)"],
    );

    emit_rule(
        &[
            "?k_field utf8(\"struct\")",
            "?k_field utf8(\"enum\")",
            "?k_field utf8(\"union\")",
        ],
        &[
            "(?pl @pl_in_scope ?scope)",
            "(?scope @target_type ?target)",
            "(?pl @item ?it)",
            "(?it @kind ?k_field)",
            "(?it @field_type ?target)",
        ],
        &["(?it @holds_target_direct ?target)"],
    );

    emit_rule(
        &["?k_type utf8(\"type\")"],
        &[
            "(?pl @pl_in_scope ?scope)",
            "(?scope @target_type ?target)",
            "(?pl @item ?it)",
            "(?it @kind ?k_type)",
            "(?it @alias_type ?target)",
        ],
        &["(?it @aliases_target_direct ?target)"],
    );

    emit_rule(
        &[],
        &["(?it @holds_target_direct ?target)"],
        &["(?it @holds_target ?target)"],
    );
    emit_rule(
        &[],
        &["(?it @aliases_target_direct ?target)"],
        &["(?it @holds_target ?target)"],
    );
    emit_rule(
        &[],
        &[
            "(?outer @structural_type_edge ?inner)",
            "(?inner @holds_target ?target)",
        ],
        &["(?outer @holds_target ?target)"],
    );

    let mut header = String::new();
    for (name, id) in &aliases {
        header.push_str(&format!("alias {name} = id\"{id:x}\";\n"));
    }
    let source = format!("{header}{rule_src}");
    let fragment = text::parse(source.into_bytes().into()).expect("parse static upward rules");
    let (_, facts, _, _) = fragment.into_parts();
    let revisions: Vec<Id> = find!(
        rev: Id,
        pattern!(&facts, [{ ?rev @ r::operation: r::POSITIVE }])
    )
    .collect();
    (facts, revisions)
}

fn compile_scan<P: TriblePattern + ?Sized>(
    facts: &P,
    scan: Id,
    target_types: &[String],
) -> Result<CompiledScan, String> {
    let (scan_inputs, total_units, v2_units, nav_covered) = project_scan_inputs(facts, scan);
    let (rule_facts, rule_revs) = parse_upward_rules();
    let report = analyze(&rule_facts, rule_revs.iter().copied())
        .map_err(|err| format!("static analysis of upward rules failed: {err:?}"))?;
    let verdict = report.termination.clone();

    let scope = *ufoid();
    let mut scope_facts = TribleSet::new();
    insert_edge(&mut scope_facts, scan, upward_attrs::selected.id(), scope);
    for target in target_types {
        if !target.is_empty() {
            insert_text_edge(
                &mut scope_facts,
                scope,
                upward_attrs::target_type.id(),
                text_handle(target),
            );
        }
    }

    let mut env = Environment::new();
    env.extend(&scan_inputs);
    env.extend(&rule_facts);
    env.extend(&scope_facts);

    env.select(rule_revs.iter().copied());
    let advance = env
        .advance(10_000_000)
        .map_err(|err| format!("upward compiler failed: {err:?}"))?;
    if advance.progress != Progress::Quiescent {
        return Err("upward compiler did not reach quiescence within firing budget".to_owned());
    }
    let total_firings = advance.firings.len();

    Ok(CompiledScan {
        derived: env.facts().clone(),
        verdict,
        strata: report.strata.len(),
        total_firings,
        total_units,
        v2_units,
        nav_covered,
    })
}

fn one_scan<P: TriblePattern + ?Sized>(
    facts: &P,
    texts: &mut Texts<'_>,
    filter: &Filter,
) -> Result<ScanSummary, String> {
    let mut scans = select_scans(facts, texts, filter)?;
    match scans.len() {
        1 => Ok(scans.remove(0)),
        0 => Err("no catalogued revision matches; `code stats` lists what is catalogued".to_owned()),
        _ => Err(format!(
            "{} revisions match ({}); name one with --repo and --at <repo>@<commit prefix>|worktree|ref:<name>",
            scans.len(),
            scans
                .iter()
                .map(ScanSummary::label)
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn matches_prefix(path: &str, prefix: Option<&str>) -> bool {
    match prefix {
        Some(p) if !p.is_empty() => path.starts_with(p),
        _ => true,
    }
}

fn describe_items<P: TriblePattern + ?Sized>(
    facts: &P,
    texts: &mut Texts<'_>,
    scan: Id,
    items: &BTreeSet<Id>,
) -> BTreeMap<Id, (String, String, String)> {
    let mut out = BTreeMap::new();
    if items.is_empty() {
        return out;
    }
    let units: BTreeSet<Id> =
        find!(u: Id, pattern!(facts, [{ scan @ attrs::holds: ?u }])).collect();
    let mut unit_paths: HashMap<Id, String> = HashMap::new();
    for &u in &units {
        if let Some((path_h,)) =
            find!((path_h: TextHandle), pattern!(facts, [{ u @ attrs::path: ?path_h }])).next()
        {
            unit_paths.insert(u, texts.try_get(path_h).unwrap_or_else(|| "?".to_owned()));
        }
    }
    for &it in items {
        let name = find!(
            h: TextHandle,
            pattern!(facts, [{ it @ metadata::name: ?h }])
        )
        .next()
        .and_then(|h| texts.try_get(h))
        .unwrap_or_else(|| "<anon>".to_owned());
        let kind = find!(
            h: TextHandle,
            pattern!(facts, [{ it @ attrs::kind: ?h }])
        )
        .next()
        .and_then(|h| texts.try_get(h))
        .unwrap_or_else(|| "?".to_owned());
        let path = find!(
            u: Id,
            pattern!(facts, [{ _?pl @ metadata::tag: &KIND_PLACEMENT, attrs::item: it, attrs::unit: ?u }])
        )
        .filter_map(|u| unit_paths.get(&u).cloned())
        .min()
        .unwrap_or_else(|| "?".to_owned());
        out.insert(it, (path, name, kind));
    }
    out
}

fn mermaid_node_id(path: &str, name: &str) -> String {
    let mut out = String::from("n_");
    for ch in path.chars().chain("::".chars()).chain(name.chars()) {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out
}

fn shortest_witness(
    start: Id,
    target: TextHandle,
    adj: &HashMap<Id, Vec<Id>>,
    direct_fields: &BTreeSet<(Id, TextHandle)>,
    direct_aliases: &BTreeSet<(Id, TextHandle)>,
    info: &BTreeMap<Id, (String, String, String)>,
) -> Vec<String> {
    let mut visited: BTreeSet<Id> = BTreeSet::new();
    let mut parent: HashMap<Id, Id> = HashMap::new();
    let mut queue: VecDeque<Id> = VecDeque::new();
    visited.insert(start);
    queue.push_back(start);

    let mut found = None;
    'bfs: while let Some(node) = queue.pop_front() {
        let Some(neighbors) = adj.get(&node) else {
            continue;
        };
        for &next in neighbors {
            if !visited.insert(next) {
                continue;
            }
            parent.insert(next, node);
            if direct_fields.contains(&(next, target)) || direct_aliases.contains(&(next, target)) {
                found = Some(next);
                break 'bfs;
            }
            queue.push_back(next);
        }
    }

    let Some(mut cur) = found else {
        return Vec::new();
    };
    let mut chain_ids = Vec::new();
    while cur != start {
        chain_ids.push(cur);
        cur = parent[&cur];
    }
    chain_ids.reverse();

    let mut prev_path = info.get(&start).map(|(p, _, _)| p.as_str()).unwrap_or("");
    let mut labels = Vec::with_capacity(chain_ids.len());
    for id in chain_ids {
        if let Some((path, name, _)) = info.get(&id) {
            if path.as_str() == prev_path {
                labels.push(name.clone());
            } else {
                labels.push(format!("{path}::{name}"));
                prev_path = path.as_str();
            }
        }
    }
    labels
}

fn code_structure(host: &Host) -> Result<String, String> {
    host.only_arguments(&["holds", "path_prefix", "uml", "limit", "repo", "at"])?;
    let raw_holds = host.strings("holds")?;
    let path_prefix = host.string("path_prefix")?;
    let include_uml = host.flag("uml")?.unwrap_or(false);
    let uml_limit = optional_u64(host, "limit", 200)? as usize;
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
    let scan = one_scan(&facts, &mut texts, &filter)?;

    let holds: Vec<String> = raw_holds
        .iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let compiled = compile_scan(&facts, scan.id, &holds)?;
    if !holds.is_empty() && compiled.v2_units == 0 {
        return Err(format!(
            "scan {} has 0/{} rust-syn-v2 units; re-ingest with `code ingest` before running structural `--holds` containment",
            scan.label(),
            compiled.total_units
        ));
    }

    let target_text_by_handle: HashMap<TextHandle, String> = holds
        .iter()
        .map(|t| (text_handle(t), t.clone()))
        .collect();

    let raw_direct_fields: Vec<(Id, TextHandle)> = find!(
        (it: Id, t: TextHandle),
        pattern!(&compiled.derived, [{ ?it @ upward_attrs::holds_target_direct: ?t }])
    )
    .collect();
    let raw_direct_aliases: Vec<(Id, TextHandle)> = find!(
        (it: Id, t: TextHandle),
        pattern!(&compiled.derived, [{ ?it @ upward_attrs::aliases_target_direct: ?t }])
    )
    .collect();
    let raw_all_holds: Vec<(Id, TextHandle)> = find!(
        (it: Id, t: TextHandle),
        pattern!(&compiled.derived, [{ ?it @ upward_attrs::holds_target: ?t }])
    )
    .collect();
    let raw_structural_edges: Vec<(Id, Id)> = find!(
        (src: Id, dst: Id),
        pattern!(&compiled.derived, [{ ?src @ upward_attrs::structural_type_edge: ?dst }])
    )
    .collect();
    let raw_composes: Vec<(Id, Id)> = find!(
        (src: Id, dst: Id),
        pattern!(&compiled.derived, [{ ?src @ upward_attrs::uml_composes: ?dst }])
    )
    .collect();
    let raw_uses: Vec<(Id, Id)> = find!(
        (src: Id, dst: Id),
        pattern!(&compiled.derived, [{ ?src @ upward_attrs::uml_uses: ?dst }])
    )
    .collect();

    let mut raw_lexical: Vec<(Id, TextHandle)> = Vec::new();
    if !holds.is_empty() {
        let kind_handles = [
            text_handle("struct"),
            text_handle("enum"),
            text_handle("union"),
            text_handle("type"),
        ];
        let units_in_scan: Vec<Id> =
            find!(u: Id, pattern!(&facts, [{ scan.id @ attrs::holds: ?u }])).collect();
        let mut scan_items: BTreeSet<Id> = BTreeSet::new();
        for u in units_in_scan {
            for it in find!(
                it: Id,
                pattern!(&facts, [{ _?pl @ metadata::tag: &KIND_PLACEMENT, attrs::unit: u, attrs::item: ?it }])
            ) {
                scan_items.insert(it);
            }
        }
        for &target_h in target_text_by_handle.keys() {
            for &kh in &kind_handles {
                for it in find!(
                    it: Id,
                    pattern!(&facts, [{ ?it @ metadata::tag: &KIND_ITEM, attrs::kind: kh, attrs::mentions: target_h }])
                ) {
                    if scan_items.contains(&it) {
                        raw_lexical.push((it, target_h));
                    }
                }
            }
        }
    }

    let mut needed_items: BTreeSet<Id> = BTreeSet::new();
    for &(it, _) in raw_direct_fields
        .iter()
        .chain(&raw_direct_aliases)
        .chain(&raw_all_holds)
        .chain(&raw_lexical)
    {
        needed_items.insert(it);
    }
    if include_uml {
        for &(s, d) in raw_composes.iter().chain(&raw_uses) {
            needed_items.insert(s);
            needed_items.insert(d);
        }
    }
    let info = describe_items(&facts, &mut texts, scan.id, &needed_items);
    let prefix = path_prefix.as_deref();

    let direct_field_set: BTreeSet<(Id, TextHandle)> = raw_direct_fields.iter().copied().collect();
    let direct_alias_set: BTreeSet<(Id, TextHandle)> = raw_direct_aliases.iter().copied().collect();
    let structural_set: BTreeSet<(Id, TextHandle)> = raw_all_holds.iter().copied().collect();

    let mut structural_adj: HashMap<Id, Vec<Id>> = HashMap::new();
    for &(src, dst) in &raw_structural_edges {
        structural_adj.entry(src).or_default().push(dst);
    }
    for neighbors in structural_adj.values_mut() {
        neighbors.sort_by(|a, b| {
            let ka = info
                .get(a)
                .map(|(p, n, _)| (p.as_str(), n.as_str()))
                .unwrap_or(("", ""));
            let kb = info
                .get(b)
                .map(|(p, n, _)| (p.as_str(), n.as_str()))
                .unwrap_or(("", ""));
            ka.cmp(&kb).then_with(|| a.cmp(b))
        });
        neighbors.dedup();
    }

    let to_hit = |(it, th): (Id, TextHandle), witness: Vec<String>| -> Option<ContainmentHit> {
        let (path, item, kind) = info.get(&it)?;
        if !matches_prefix(path, prefix) {
            return None;
        }
        let target_type = target_text_by_handle
            .get(&th)
            .cloned()
            .unwrap_or_else(|| "?".to_owned());
        Some(ContainmentHit {
            path: path.clone(),
            item: item.clone(),
            kind: kind.clone(),
            target_type,
            witness,
        })
    };

    let mut direct_fields: Vec<ContainmentHit> = direct_field_set
        .iter()
        .copied()
        .filter_map(|pair| to_hit(pair, Vec::new()))
        .collect();
    direct_fields.sort();
    direct_fields.dedup();

    let mut direct_aliases: Vec<ContainmentHit> = direct_alias_set
        .iter()
        .copied()
        .filter_map(|pair| to_hit(pair, Vec::new()))
        .collect();
    direct_aliases.sort();
    direct_aliases.dedup();

    let mut transitive_only: Vec<ContainmentHit> = structural_set
        .iter()
        .copied()
        .filter(|pair| !direct_field_set.contains(pair) && !direct_alias_set.contains(pair))
        .filter_map(|pair| {
            let witness = shortest_witness(
                pair.0,
                pair.1,
                &structural_adj,
                &direct_field_set,
                &direct_alias_set,
                &info,
            );
            to_hit(pair, witness)
        })
        .collect();
    transitive_only.sort();
    transitive_only.dedup();

    let mut lexical_only_eliminated: Vec<(String, String, String)> = raw_lexical
        .into_iter()
        .filter(|pair| !structural_set.contains(pair))
        .filter_map(|(it, th)| {
            let (path, item, _) = info.get(&it)?;
            if !matches_prefix(path, prefix) {
                return None;
            }
            let target_type = target_text_by_handle
                .get(&th)
                .cloned()
                .unwrap_or_else(|| "?".to_owned());
            Some((path.clone(), item.clone(), target_type))
        })
        .collect();
    lexical_only_eliminated.sort();
    lexical_only_eliminated.dedup();

    let (total_uml_composes, uml_composes, total_uml_uses, uml_uses) = if include_uml {
        let to_edge = |(s, d): (Id, Id)| -> Option<UmlEdge> {
            let (sp, sn, sk) = info.get(&s)?;
            let (dp, dn, dk) = info.get(&d)?;
            if !matches_prefix(sp, prefix) && !matches_prefix(dp, prefix) {
                return None;
            }
            Some(UmlEdge {
                src_path: sp.clone(),
                src_name: sn.clone(),
                src_kind: sk.clone(),
                dst_path: dp.clone(),
                dst_name: dn.clone(),
                dst_kind: dk.clone(),
            })
        };
        let mut composes: Vec<UmlEdge> = raw_composes.into_iter().filter_map(&to_edge).collect();
        composes.sort();
        composes.dedup();
        let total_c = composes.len();
        if uml_limit > 0 && composes.len() > uml_limit {
            composes.truncate(uml_limit);
        }

        let mut uses: Vec<UmlEdge> = raw_uses.into_iter().filter_map(&to_edge).collect();
        uses.sort();
        uses.dedup();
        let total_u = uses.len();
        if uml_limit > 0 && uses.len() > uml_limit {
            uses.truncate(uml_limit);
        }
        (total_c, composes, total_u, uses)
    } else {
        (raw_composes.len(), Vec::new(), raw_uses.len(), Vec::new())
    };

    let verdict_summary = match &compiled.verdict {
        TerminationVerdict::WeaklyAcyclic {
            max_construct_rank, ..
        } => format!("weakly-acyclic (rank {max_construct_rank})"),
        TerminationVerdict::PotentialAvalanche { .. } => "potential-avalanche".to_owned(),
        TerminationVerdict::DynamicProgram { .. } => "dynamic-program".to_owned(),
    };

    let mut out = String::new();
    writeln!(
        out,
        "structure {} ({}/{} rust-syn-v2 units · rust-nav-v1 {} · Avalanche {} strata / {} firings · {})",
        scan.label(),
        compiled.v2_units,
        compiled.total_units,
        if compiled.nav_covered { "covered" } else { "absent" },
        compiled.strata,
        compiled.total_firings,
        verdict_summary,
    )
    .unwrap();
    if let Some(prefix) = &path_prefix {
        writeln!(out, "  path filter: {prefix}").unwrap();
    }
    if compiled.v2_units < compiled.total_units {
        writeln!(
            out,
            "  warning: only {}/{} units carry rust-syn-v2; remaining units lack field_type/alias_type facts",
            compiled.v2_units, compiled.total_units
        )
        .unwrap();
    }
    if !compiled.nav_covered {
        writeln!(
            out,
            "  note: scan lacks rust-nav-v1 coverage mark; transitive and UML edges are unavailable"
        )
        .unwrap();
    }

    if !holds.is_empty() {
        writeln!(out, "  targets: {}", holds.join(", ")).unwrap();
        writeln!(
            out,
            "  direct field_type: {} · direct alias_type: {} · transitive-only: {} · lexical-only eliminated: {}",
            direct_fields.len(),
            direct_aliases.len(),
            transitive_only.len(),
            lexical_only_eliminated.len(),
        )
        .unwrap();
        if !direct_fields.is_empty() {
            writeln!(out, "direct field_type:").unwrap();
            for h in &direct_fields {
                writeln!(
                    out,
                    "  {} :: {} ({}) -> {}",
                    h.path, h.item, h.kind, h.target_type
                )
                .unwrap();
            }
        }
        if !direct_aliases.is_empty() {
            writeln!(out, "direct alias_type:").unwrap();
            for h in &direct_aliases {
                writeln!(
                    out,
                    "  {} :: {} ({}) -> {}",
                    h.path, h.item, h.kind, h.target_type
                )
                .unwrap();
            }
        }
        if !transitive_only.is_empty() {
            writeln!(out, "transitive-only:").unwrap();
            for h in &transitive_only {
                if h.witness.is_empty() {
                    writeln!(
                        out,
                        "  {} :: {} ({}) -> {}",
                        h.path, h.item, h.kind, h.target_type
                    )
                    .unwrap();
                } else {
                    writeln!(
                        out,
                        "  {} :: {} ({}) -> {}  [via {}]",
                        h.path,
                        h.item,
                        h.kind,
                        h.target_type,
                        h.witness.join(" -> ")
                    )
                    .unwrap();
                }
            }
        }
        if !lexical_only_eliminated.is_empty() {
            writeln!(out, "lexical-only mentions eliminated:").unwrap();
            for (path, item, target) in &lexical_only_eliminated {
                writeln!(out, "  {path} :: {item} (mentions {target})").unwrap();
            }
        }
    }

    writeln!(
        out,
        "uml edges: {} composes (*--) · {} uses (..>)",
        total_uml_composes, total_uml_uses
    )
    .unwrap();

    if include_uml {
        if uml_composes.len() < total_uml_composes || uml_uses.len() < total_uml_uses {
            writeln!(
                out,
                "  showing {}/{} composes and {}/{} uses (narrow with --path or raise --limit)",
                uml_composes.len(),
                total_uml_composes,
                uml_uses.len(),
                total_uml_uses,
            )
            .unwrap();
        }
        writeln!(out, "```mermaid").unwrap();
        writeln!(out, "classDiagram").unwrap();
        let mut nodes: BTreeMap<String, String> = BTreeMap::new();
        for e in uml_composes.iter().chain(&uml_uses) {
            nodes
                .entry(mermaid_node_id(&e.src_path, &e.src_name))
                .or_insert_with(|| format!("{} :: {}", e.src_path, e.src_name));
            nodes
                .entry(mermaid_node_id(&e.dst_path, &e.dst_name))
                .or_insert_with(|| format!("{} :: {}", e.dst_path, e.dst_name));
        }
        for (id, label) in &nodes {
            writeln!(out, "  class {id}[\"{label}\"]").unwrap();
        }
        for e in &uml_composes {
            writeln!(
                out,
                "  {} *-- {}",
                mermaid_node_id(&e.src_path, &e.src_name),
                mermaid_node_id(&e.dst_path, &e.dst_name),
            )
            .unwrap();
        }
        for e in &uml_uses {
            writeln!(
                out,
                "  {} ..> {}",
                mermaid_node_id(&e.src_path, &e.src_name),
                mermaid_node_id(&e.dst_path, &e.dst_name),
            )
            .unwrap();
        }
        writeln!(out, "```").unwrap();
    }

    writeln!(out, "boundary: {UPWARD_BOUNDARY}").unwrap();
    Ok(out)
}

fn revision_filter(host: &Host, at: Option<&str>) -> Result<Filter, String> {
    if !host.role_present(CODE_SCOPE_ID)? {
        return Err("workspace collection role code is unconfigured".into());
    }
    Ok(Filter {
        repo: host.string("repo")?,
        revision: Revision::parse(at),
        kind: None,
    })
}

fn code_history(host: &Host) -> Result<String, String> {
    host.only_arguments(&["name", "repo", "at"])?;
    let name = required_string(host, "name")?;
    let at = required_string(host, "at")?;
    let filter = revision_filter(host, Some(&at))?;
    host.require_complete(CODE_SCOPE_ID)?;
    history::trace(host, &name, &filter).map_err(|e| e.to_string())
}

// Adapt only the reader from code/operations/history.rs. The same file
// contains the checkout walker and writer, neither available to this guest.
mod history {
    use super::*;
    use crate::operations::{select_scans, Texts};
    use anyhow::{bail, Result};
    use erlkonig_guest::HostFacts;
    use triblespace::prelude::entity;

    pub(super) fn trace(host: &Host, name: &str, filter: &Filter) -> Result<String> {
        let facts = host.facts(CODE_SCOPE_ID);
        let mut texts = Texts::new(host.texts());
        let scans = select_scans(&facts, &mut texts, filter)?;
        let [tip] = scans.as_slice() else {
            bail!("history needs one revision, selected {}", scans.len());
        };
        let roots: Vec<_> = find!(
            tree: Id, pattern!(&facts, [{ ?tree @ attrs::git_scan: tip.id }])
        )
        .collect();
        let [root] = roots.as_slice() else {
            bail!(
                "expected one imported Git tree at {}, found {}. Use code_git_import",
                tip.label(),
                roots.len()
            );
        };
        let mut out = format!(
            "Rust name {name:?}. Inferred by unique file/name/kind. No rename, scope or binding tracking.\n\
             p1, p2, ... compare bodies in Git parent order. A gap means no match. \
             A possible copy or move uses the sole candidate version.\n"
        );
        let name = text_handle(name);
        let mut stack = vec![(*root, None)];
        let mut visiting = BTreeSet::new();
        let mut done = HashMap::new();
        while let Some((tree, expanded)) = stack.pop() {
            if done.contains_key(&tree) {
                continue;
            }
            let Some(parents) = expanded else {
                let parents = parents_of(&facts, tree)?;
                if !visiting.insert(tree) {
                    bail!("cycle in Git tree observations at {tree:x}");
                }
                stack.push((tree, Some(parents.clone())));
                stack.extend(parents.into_iter().rev().map(|id| (id, None)));
                continue;
            };
            visiting.remove(&tree);
            let mut current = matches_in(&facts, &mut texts, tree, name)?;
            let prior: Vec<&Matches> = parents.iter().map(|parent| &done[parent]).collect();
            writeln!(
                out,
                "commit {} parents [{}] skipped={} parse_errors={} matches={}",
                current.oid,
                prior
                    .iter()
                    .map(|p| p.oid.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
                current.skipped,
                current.errors,
                current.rows.len()
            )?;
            for i in 0..current.rows.len() {
                let version = infer(&current, i, &prior, &mut out)?;
                current.rows[i].version = version;
            }
            done.insert(tree, current);
        }
        writeln!(
            out,
            "{}@{}: {} reachable Git commits (parents first), rust-syn-v2",
            tip.repo,
            tip.commit,
            done.len()
        )?;
        Ok(out)
    }

    fn parents_of(facts: &HostFacts<'_>, tree: Id) -> Result<Vec<Id>> {
        let mut links: Vec<_> = find!(
            (position: u64, parent: Id),
            pattern!(facts, [
                { tree @ attrs::parent_link: _?link },
                { _?link @ attrs::parent_position: ?position, attrs::git_parent: ?parent },
            ])
        )
        .collect();
        links.sort();
        let count =
            find!(link: Id, pattern!(facts, [{ tree @ attrs::parent_link: ?link }])).count();
        if links.len() != count
            || links
                .iter()
                .enumerate()
                .any(|(i, (pos, _))| *pos != i as u64)
        {
            bail!("missing or ambiguous Git parent link at {tree:x}");
        }
        Ok(links.into_iter().map(|(_, parent)| parent).collect())
    }

    // Scratch results for this name alone. An ambiguous row has no version.
    struct Matches {
        oid: String,
        skipped: u64,
        errors: usize,
        rows: Vec<Declaration>,
    }

    struct Declaration {
        path: String,
        kind: String,
        line: u64,
        item: Id,
        placement: Id,
        version: Option<Id>,
    }

    fn matches_in(
        facts: &HostFacts<'_>,
        texts: &mut Texts<'_>,
        tree: Id,
        name: TextHandle,
    ) -> Result<Matches> {
        let commits: Vec<_> = find!(
            (oid: TextHandle, skipped: u64),
            pattern!(facts, [
                { tree @ attrs::git_scan: _?scan, attrs::skipped_files: ?skipped },
                { _?scan @ attrs::commit: ?oid },
            ])
        )
        .collect();
        let [(oid, skipped)] = commits.as_slice() else {
            bail!("missing or ambiguous Git observation {tree:x}");
        };
        let mut rows = Vec::new();
        for (path, kind, range, item, placement) in find!(
            (path: TextHandle, kind: TextHandle, range: SpanValue, item: Id, placement: Id),
            pattern!(facts, [
                { tree @ attrs::holds: _?unit },
                { _?unit @ attrs::path: ?path, attrs::language: "rust" },
                { ?placement @ attrs::unit: _?unit, attrs::item: ?item, attrs::source_range: ?range },
                { ?item @ metadata::name: name, attrs::kind: ?kind },
            ])
        ) {
            rows.push(Declaration {
                path: texts.get(path)?,
                kind: texts.get(kind)?,
                line: span_parts(range).0,
                item,
                placement,
                version: None,
            });
        }
        rows.sort_by(|a, b| (&a.path, a.line, a.placement).cmp(&(&b.path, b.line, b.placement)));
        Ok(Matches {
            oid: texts.get(*oid)?,
            skipped: *skipped,
            errors: parse_failures_in_scan(facts, tree).len(),
            rows,
        })
    }

    fn infer(
        current: &Matches,
        i: usize,
        prior: &[&Matches],
        out: &mut String,
    ) -> Result<Option<Id>> {
        let row = &current.rows[i];
        let same_slot = |other: &&Declaration| row.path == other.path && row.kind == other.kind;
        write!(
            out,
            "  {:?}:{} {} placement={:x} body={:x}",
            row.path, row.line, row.kind, row.placement, row.item
        )?;
        if current.rows.iter().filter(same_slot).count() != 1 {
            writeln!(out, " ambiguous current slot, version unknown")?;
            return Ok(None);
        }
        let mut predecessors = BTreeSet::new();
        let mut unchanged = true;
        let mut ambiguous = false;
        for (index, parent) in prior.iter().enumerate() {
            write!(out, " p{}=", index + 1)?;
            let mut matches = parent.rows.iter().filter(same_slot);
            match (matches.next(), matches.next()) {
                (Some(old), None) if old.version.is_some() => {
                    let version = old.version.unwrap();
                    predecessors.insert(version);
                    let equal = old.item == row.item;
                    unchanged &= equal;
                    write!(
                        out,
                        "{}({version:x})",
                        if equal { "same" } else { "different" }
                    )?;
                }
                (None, _) => {
                    let candidates: BTreeSet<_> = parent
                        .rows
                        .iter()
                        .filter(|other| other.item == row.item)
                        .map(|other| other.version)
                        .collect();
                    match (candidates.len(), candidates.first()) {
                        (0, _) => write!(out, "gap")?,
                        (1, Some(Some(version))) => {
                            write!(out, "possible-copy-or-move({version:x})")?;
                            predecessors.insert(*version);
                        }
                        _ => {
                            write!(out, "ambiguous-copy")?;
                            ambiguous = true;
                        }
                    }
                }
                _ => {
                    write!(out, "ambiguous-parent")?;
                    ambiguous = true;
                }
            }
        }
        if ambiguous {
            writeln!(out, " version unknown")?;
            return Ok(None);
        }
        // A merge joining distinct versions records both, even when its text
        // matches one side. A sole unchanged version simply continues.
        let version = if unchanged && predecessors.len() == 1 {
            write!(out, " inherited")?;
            *predecessors.first().unwrap()
        } else {
            write!(
                out,
                " predecessors=[{}]",
                predecessors
                    .iter()
                    .map(|id| format!("{id:x}"))
                    .collect::<Vec<_>>()
                    .join(",")
            )?;
            entity! {
                attrs::version_body: &row.item,
                attrs::predecessor*: predecessors.iter(),
            }
            .root()
            .expect("one version")
        };
        writeln!(out, " version={version:x}")?;
        Ok(Some(version))
    }
}

// Compile the hosted evaluator, including its Avalanche vocabulary and Lean
// renderer, unchanged. Its storage interface below borrows this invocation's
// frozen Code view and the same text cache used by the other guest queries.
#[path = "../../../../faculties/src/code/arch.rs"]
mod arch;

mod code {
    pub(super) use crate::{SpanValue, TextHandle};
}

mod storage {
    pub(super) use erlkonig_guest::HostFacts as FactArchive;
}

mod operations {
    use anyhow::Result;
    use erlkonig_guest::{Host, HostFacts, HostTexts};

    pub(super) use crate::{Filter, ScanSummary};
    use crate::{TextHandle, CODE_SCOPE_ID};

    // The shared evaluator implements its method on Code. Borrow the
    // invocation as that receiver without owning or copying a Host.
    pub(super) type Code = dyn Observe;
    pub(super) trait Observe {
        fn observe(&self) -> Result<Observed<'_>>;
    }

    impl Observe for Host {
        fn observe(&self) -> Result<Observed<'_>> {
            Ok(Observed(self))
        }
    }

    impl Code {
        pub(super) fn with_operation<T>(&self, body: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
            body(self)
        }
    }

    pub(super) struct Observed<'a>(&'a Host);

    impl Observed<'_> {
        pub(super) fn snapshot(&self) -> HostTexts<'_> {
            self.0.texts()
        }
    }

    pub(super) fn read_facts<'a>(view: &Observed<'a>) -> Result<(HostFacts<'a>, ())> {
        Ok((view.0.facts(CODE_SCOPE_ID), ()))
    }

    // The host attaches unread-foundation notes for every queried role.
    pub(super) fn read_notes(_: &(), _: &[()]) -> Vec<String> {
        Vec::new()
    }

    pub(super) struct Texts<'a>(crate::Texts<'a>);

    impl<'a> Texts<'a> {
        pub(super) fn new(reader: HostTexts<'a>) -> Self {
            Self(crate::Texts::new(reader))
        }

        pub(super) fn get(&mut self, handle: TextHandle) -> Result<String> {
            self.0.get(handle).map_err(anyhow::Error::msg)
        }
    }

    pub(super) fn select_scans(
        facts: &HostFacts<'_>,
        texts: &mut Texts<'_>,
        filter: &Filter,
    ) -> Result<Vec<ScanSummary>> {
        crate::select_scans(facts, &mut texts.0, filter).map_err(anyhow::Error::msg)
    }
}

fn code_arch(host: &Host) -> Result<String, String> {
    // Typed ABI reads conflate null with absence. Only permit a key with
    // a non-nullable default when its typed value was actually supplied.
    let lean_certificate = host.flag("lean_certificate")?;
    let mut keys = vec!["rules", "repo", "at"];
    if lean_certificate.is_some() {
        keys.push("lean_certificate");
    }
    host.only_arguments(&keys)?;
    let count = host
        .array_len("rules")?
        .ok_or("missing required array argument 'rules'")?;
    let mut rules = Vec::with_capacity(count);
    for i in 0..count {
        let idx = i.to_string();
        let allow = host.optional_strings_at(&["rules", &idx, "allow"])?;
        let roles = host.optional_strings_at(&["rules", &idx, "roles"])?;
        let transitive = host.flag_at(&["rules", &idx, "transitive"])?;
        let mut keys = vec!["crate", "symbol_prefix"];
        if allow.is_some() {
            keys.push("allow");
        }
        if roles.is_some() {
            keys.push("roles");
        }
        if transitive.is_some() {
            keys.push("transitive");
        }
        host.only_arguments_at(&["rules", &idx], &keys)?;
        rules.push(arch::ArchRule {
            crate_name: host
                .string_at(&["rules", &idx, "crate"])?
                .ok_or_else(|| format!("missing crate in rule #{i}"))?,
            symbol_prefix: host.string_at(&["rules", &idx, "symbol_prefix"])?,
            allow: allow.unwrap_or_default(),
            roles: roles.unwrap_or_default(),
            transitive: transitive.unwrap_or(true),
        });
    }
    let request = arch::ArchRequest {
        filter: revision_filter(host, host.string("at")?.as_deref())?,
        rules,
        lean_certificate: lean_certificate.unwrap_or(false),
    };
    let code: &operations::Code = host;
    let report = code.arch(&request).map_err(|e| e.to_string())?;
    let mut out = out::Out {
        host,
        text: String::new(),
    };
    arch::render_arch(&report, &mut out).map_err(|e| e.to_string())?;
    Ok(out.text)
}

// The two Code indexes score text handles. Only a holder of that exact
// attribute gets its score, even if the other index contains the same text.
fn search_scores<P: TriblePattern + ?Sized>(
    host: &Host,
    facts: &P,
    query: &str,
    tier: &str,
    notes: &mut Vec<String>,
) -> Result<BTreeMap<Id, [f32; 2]>, String> {
    let mut scores = BTreeMap::<Id, [f32; 2]>::new();
    for (field, (name, attr, weight)) in [
        ("docs", &attrs::doc, 1.0),
        ("text", &attrs::source_tokens, 0.5),
    ]
    .into_iter()
    .enumerate()
    {
        if tier != "both" && tier != name {
            continue;
        }
        let mut cover = host.text_search(
            CODE_SCOPE_ID,
            attr.id(),
            erlkonig_guest::TextSearchMode::Code,
            query,
        )?;
        // operations::read_notes reports facts once, then only indexes
        // missing something beyond those facts, in docs/text order.
        let unread: HashSet<_> = cover.fact_residual.iter().collect();
        if cover
            .residual_foundations
            .iter()
            .all(|h| unread.contains(h))
        {
            cover.residual_foundations.clear();
        }
        if field == 1 && tier == "both" {
            cover.fact_residual.clear();
        }
        notes.extend(cover.notes("Code"));
        // Add in handle order within each field, matching native f32 sums.
        let hits: BTreeMap<_, _> = cover.hits.into_iter().collect();
        for (raw, score) in hits {
            let text = TextHandle::new(raw);
            for entity in find!(entity: Id, pattern!(facts, [{ ?entity @ attr: text }])) {
                scores.entry(entity).or_default()[field] += score * weight;
            }
        }
    }
    notes.dedup();
    Ok(scores)
}

fn distinguishing_imports<P: TriblePattern + ?Sized>(
    facts: &P,
    texts: &mut Texts<'_>,
    repo: &str,
    path: &str,
) -> Vec<String> {
    const UBIQUITOUS: &[&str] = &["std", "crate", "super", "self", "core", "alloc"];
    const DISTINGUISHING: usize = 3;
    let mut roots = BTreeSet::new();
    for handle in find!(
        root: TextHandle,
        pattern!(facts, [{ _?unit @
            attrs::repo: text_handle(repo),
            attrs::path: text_handle(path),
            attrs::import_root: ?root }])
    ) {
        if let Some(text) = texts.try_get(handle) {
            if !UBIQUITOUS.contains(&text.as_str()) {
                roots.insert((import_root_frequency(facts, handle), text));
            }
        }
    }
    roots
        .into_iter()
        .take(DISTINGUISHING)
        .map(|(_, s)| s)
        .collect()
}

#[derive(Default)]
struct SearchGroup {
    score: f32,
    members: Vec<Hit>,
}

fn code_search(host: &Host) -> Result<String, String> {
    let names = host.checked_argument_names(&["query", "top", "in", "kind", "repo", "at"])?;
    let query = required_string(host, "query")?;
    let top = match host.integer("top")? {
        None if !names.iter().any(|key| key == "top") => 8,
        Some(n) if n >= 0 => n as usize,
        _ => return Err("`top` must be a non-negative integer".into()),
    };
    let tier = host.string("in")?;
    let tier = match tier.as_deref() {
        None if !names.iter().any(|key| key == "in") => "both",
        Some(name) => name,
        None => return Err("`in` must be a string".into()),
    };
    if !matches!(tier, "docs" | "text" | "both") {
        return Err("Code search tier must be one of: docs, text, both".into());
    }
    let mut filter = revision_filter(host, host.string("at")?.as_deref())?;
    filter.kind = host.string("kind")?;
    let facts = host.facts(CODE_SCOPE_ID);
    let mut notes = Vec::new();
    let scores = search_scores(host, &facts, &query, tier, &mut notes)?;
    let mut texts = Texts::new(host.texts());
    let scans = select_scans(&facts, &mut texts, &filter)?;
    let provenance = build_provenance(&facts, &mut texts, &scans)?;
    if scores.is_empty() {
        // Native render::search returns before printing provenance or its notes.
        return Ok(
            "no lexical cover answered this query. If the catalogue holds facts, its BM25 \
cover is behind them: run `code index`.\n"
                .into(),
        );
    }

    let mut ranked: Vec<_> = scores
        .into_iter()
        .map(|(id, [doc, tokens])| (id, doc + tokens))
        .collect();
    ranked.sort_by(|(a, x), (b, y)| y.total_cmp(x).then(a.cmp(b)));
    ranked.truncate(top.saturating_mul(12).max(60));

    let mut groups = BTreeMap::<(String, String), SearchGroup>::new();
    for (entity, score) in ranked {
        let mut placed = false;
        for scan in &scans {
            for located in placements_of_item(&facts, scan.id, entity) {
                let hit = build_hit(&facts, &mut texts, scan, located)?;
                if keeps(&hit, &filter) {
                    let group = groups
                        .entry((hit.repo.clone(), hit.path.clone()))
                        .or_default();
                    group.score += score;
                    group.members.push(hit);
                    placed = true;
                }
            }
        }
        // Unit prose contributes directly to a file, without a declaration.
        if !placed {
            for (repo, path) in unit_location(&facts, entity) {
                let repo = texts.get(repo)?;
                let path = texts.get(path)?;
                if filter.repo.as_deref().is_none_or(|wanted| wanted == repo) {
                    groups.entry((repo, path)).or_default().score += score;
                }
            }
        }
    }
    let mut ordered: Vec<_> = groups.into_iter().collect();
    ordered.sort_by(|(_, a), (_, b)| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    ordered.truncate(top);
    let mut out = String::new();
    if ordered.is_empty() {
        writeln!(out, "{query} — no lexical hits").unwrap();
    }
    let mut first = Vec::new();
    for (rank, ((repo, path), mut group)) in ordered.into_iter().enumerate() {
        writeln!(out, "{}. {repo}/{path:<50} {:.4}", rank + 1, group.score).unwrap();
        let roots = distinguishing_imports(&facts, &mut texts, &repo, &path);
        if !roots.is_empty() {
            writeln!(out, "   distinguishing imports: {}", roots.join(" · ")).unwrap();
        }
        if rank == 0 {
            first = roots;
        } else if !first.is_empty() {
            let shared = roots.iter().filter(|root| first.contains(root)).count();
            writeln!(
                out,
                "   shares {shared}/{} distinguishing imports with #1",
                first.len()
            )
            .unwrap();
        }
        group
            .members
            .sort_by_key(|hit| (hit.doc.is_none(), hit.line));
        group
            .members
            .dedup_by(|a, b| a.line == b.line && a.name == b.name);
        group.members.truncate(4);
        for member in group.members {
            let kind = member.kind.as_deref().unwrap_or("?");
            let name = member.name.as_deref().unwrap_or("—");
            let prose = member
                .doc
                .as_deref()
                .map(|doc| format!("  \"{}\"", first_line(doc, 90)))
                .unwrap_or_default();
            writeln!(out, "   {kind:<7} {name:<30} :{:<6}{prose}", member.line).unwrap();
        }
    }
    out.push_str(
        "\nranking is lexical. It answers \"what do we have that is about this\"; it CANNOT \
answer \"is this absent\" — use `code find` for that.\n",
    );
    for note in notes {
        host.note(&note);
    }
    write_provenance(&provenance, &mut out);
    Ok(out)
}
