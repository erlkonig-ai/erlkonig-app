//! Pure-pile read-only Feed faculty tools (`feed_search`, `feed_show`, `feed_coverage`) as a
//! native Rust guest.
//!
//! Preserves exact open-world TribleSpace patterns, numbered vs external-ID
//! anchor lookup, parent-chain traversal, multi-version & sighting ordering,
//! `hifitime::Epoch` TAI Gregorian display formatting, raw JSON output,
//! coverage interval merging / gap calculation / updates.json outside-range
//! accounting, and tolerant partial-cover reads of hosted `faculties::feed`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anybytes::{Bytes, View};
use erlkonig_guest::{Host, HostTexts};
use triblespace::core::blob::IntoBlob;
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{find, pattern};
use triblespace::prelude::{
    blobencodings::{RawBytes, UTF8String},
    inlineencodings::{Handle, NsTAIInterval, U256BE},
    Inline, IntoInline, TryFromInline,
};

mod archive_schema {
    use triblespace::prelude::blobencodings::UTF8String;
    use triblespace::prelude::inlineencodings::{GenId, Handle};
    use triblespace::prelude::*;

    attributes! {
        /// Generic author relation from `faculties/src/schemas/archive.rs`.
        "838CC157FFDD37C6AC7CC5A472E43ADB" unsafe as pub author: GenId;
        /// Plain text content from `faculties/src/schemas/archive.rs`.
        "ACF09FF3D62B73983A222313FF0C52D2" unsafe as pub content: Handle<UTF8String>;
    }
}

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/feed.rs"]
mod feed_schema;

use archive_schema as archive;
use feed_schema::{
    feed, DEFAULT_SCOPE_ID as FEED_SCOPE_ID, KIND_COVERAGE, KIND_CUTOFF, KIND_DEAD, KIND_DELETED,
    KIND_SIGHTING, KIND_VERSION, SOURCE_HACKER_NEWS,
};

type TextHandle = Inline<Handle<UTF8String>>;
type RawHandle = Inline<Handle<RawBytes>>;
type IntervalValue = Inline<NsTAIInterval>;

const NANOS_PER_SECOND: i128 = 1_000_000_000;
const SECS_PER_DAY: i128 = 86_400;
const UNIX_DAYS_1900_01_01: i128 = -25_567;

erlkonig_guest::export_faculty! {
    "erlkonig_feed_show" => show,
    "erlkonig_feed_coverage" => coverage,
    "erlkonig_feed_search" => search,
}

#[derive(Clone, Copy)]
struct Source {
    id: Id,
    label: &'static str,
}

const HACKER_NEWS: Source = Source {
    id: SOURCE_HACKER_NEWS,
    label: "hn",
};

fn source_by_label(label: &str) -> Result<Source, String> {
    match label {
        "hn" => Ok(HACKER_NEWS),
        other => Err(format!("no feed source {other:?}; this build knows: hn")),
    }
}

fn canonical_number(text: &str) -> Option<u64> {
    let value: u64 = text.parse().ok()?;
    (value.to_string() == text).then_some(value)
}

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

/// Format TAI nanoseconds since 1900-01-01T00:00:00 TAI identically to
/// `hifitime::Epoch::from_tai_duration(Duration::from_total_nanoseconds(tai_ns))`'s
/// `fmt::Display` (`YYYY-MM-DDTHH:MM:SS TAI` or `YYYY-MM-DDTHH:MM:SS.nnnnnnnnn TAI`).
fn format_tai_epoch(tai_ns: i128) -> String {
    let total_secs = tai_ns.div_euclid(NANOS_PER_SECOND);
    let nanos = tai_ns.rem_euclid(NANOS_PER_SECOND) as u32;
    let days_since_1900 = total_secs.div_euclid(SECS_PER_DAY);
    let rem_secs = total_secs.rem_euclid(SECS_PER_DAY) as u32;
    let (year, month, day) = civil_from_unix_days(days_since_1900 + UNIX_DAYS_1900_01_01);
    let hour = rem_secs / 3_600;
    let minute = (rem_secs % 3_600) / 60;
    let second = rem_secs % 60;
    if nanos == 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02} TAI")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{nanos:09} TAI")
    }
}

fn interval_lower(at: IntervalValue) -> Result<i128, String> {
    let (lower, _): (i128, i128) = at
        .try_from_inline()
        .map_err(|_| "bad created_at".to_owned())?;
    Ok(lower)
}

fn read_text(texts: &HostTexts<'_>, handle: TextHandle) -> Result<String, String> {
    let view: View<str> = texts
        .get(handle)
        .map_err(|error| format!("read Feed text: {error}"))?;
    Ok(view.to_string())
}

fn read_raw(texts: &HostTexts<'_>, handle: RawHandle) -> Result<Vec<u8>, String> {
    let bytes: Bytes = texts
        .get(handle)
        .map_err(|error| format!("read Feed raw payload: {error}"))?;
    Ok(bytes.to_vec())
}

// ---------------------------------------------------------------------------
// Coverage algebra (exact match with `faculties::feed`)
// ---------------------------------------------------------------------------

type Ranges = Vec<(u64, u64)>;

fn merge_intervals(intervals: impl IntoIterator<Item = (u64, u64)>) -> Ranges {
    let mut ranges: Vec<(u64, u64)> = intervals
        .into_iter()
        .filter(|(after, through)| through > after)
        .map(|(after, through)| (after + 1, through))
        .collect();
    ranges.sort_unstable();
    let mut merged: Ranges = Vec::new();
    for (lo, hi) in ranges {
        match merged.last_mut() {
            Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
            _ => merged.push((lo, hi)),
        }
    }
    merged
}

fn gaps(covered: &Ranges, lo: u64, hi: u64) -> Ranges {
    let mut out = Vec::new();
    if hi < lo {
        return out;
    }
    let mut next = lo;
    for &(a, b) in covered {
        if b < next {
            continue;
        }
        if a > hi {
            break;
        }
        if a > next {
            out.push((next, a - 1));
        }
        next = b.saturating_add(1);
        if next > hi || b == u64::MAX {
            return out;
        }
    }
    if next <= hi {
        out.push((next, hi));
    }
    out
}

fn covered_count(covered: &Ranges, lo: u64, hi: u64) -> u64 {
    covered
        .iter()
        .map(|&(a, b)| {
            let a = a.max(lo);
            let b = b.min(hi);
            if b >= a {
                b - a + 1
            } else {
                0
            }
        })
        .sum()
}

fn in_ranges(covered: &Ranges, id: u64) -> bool {
    let at = covered.partition_point(|&(_, hi)| hi < id);
    covered.get(at).is_some_and(|&(lo, _)| lo <= id)
}

// ---------------------------------------------------------------------------
// Feed queries (exact match with `faculties::feed`)
// ---------------------------------------------------------------------------

fn coverage_intervals<P: TriblePattern>(facts: &P, source: Id) -> Result<Vec<(u64, u64)>, String> {
    let mut out = Vec::new();
    for (after, through) in find!(
        (after: Inline<U256BE>, through: Inline<U256BE>),
        pattern!(facts, [{ _?receipt @
            metadata::tag: KIND_COVERAGE,
            feed::covers: source,
            feed::after_exclusive: ?after,
            feed::through_inclusive: ?through,
        }])
    ) {
        let after = u64::try_from_inline(&after)
            .map_err(|_| "coverage end exceeds u64".to_owned())?;
        let through = u64::try_from_inline(&through)
            .map_err(|_| "coverage end exceeds u64".to_owned())?;
        out.push((after, through));
    }
    Ok(out)
}

fn cutoffs<P: TriblePattern>(facts: &P, source: Id) -> Result<Vec<u64>, String> {
    let mut out = Vec::new();
    for max in find!(
        max: Inline<U256BE>,
        pattern!(facts, [{ _?cutoff @
            metadata::tag: KIND_CUTOFF,
            feed::covers: source,
            feed::max_id: ?max,
        }])
    ) {
        out.push(u64::try_from_inline(&max).map_err(|_| "cutoff exceeds u64".to_owned())?);
    }
    out.sort_unstable();
    Ok(out)
}

fn numbers_with_versions<P: TriblePattern>(
    facts: &P,
    source: Id,
) -> Result<BTreeSet<u64>, String> {
    let mut out = BTreeSet::new();
    for number in find!(
        number: Inline<U256BE>,
        pattern!(facts, [
            { _?anchor @ feed::source: source, feed::number: ?number },
            { _?version @ metadata::tag: KIND_VERSION, feed::item: _?anchor },
        ])
    ) {
        out.insert(
            u64::try_from_inline(&number).map_err(|_| "item number exceeds u64".to_owned())?,
        );
    }
    Ok(out)
}

fn anchors_of<P: TriblePattern>(facts: &P, source: Id, id: &str) -> BTreeSet<Id> {
    match canonical_number(id) {
        Some(number) => {
            let number: Inline<U256BE> = number.to_inline();
            find!(
                anchor: Id,
                pattern!(facts, [{ ?anchor @
                    feed::source: source,
                    feed::number: number,
                }])
            )
            .collect()
        }
        None => {
            let external: TextHandle = id.to_owned().to_blob().get_handle();
            find!(
                anchor: Id,
                pattern!(facts, [{ ?anchor @
                    feed::source: source,
                    feed::external_id: external,
                }])
            )
            .collect()
        }
    }
}

fn versions_of<P: TriblePattern>(facts: &P, anchor: Id) -> BTreeSet<Id> {
    find!(
        version: Id,
        pattern!(facts, [{ ?version @
            metadata::tag: KIND_VERSION,
            feed::item: anchor,
        }])
    )
    .collect()
}

fn parents_of<P: TriblePattern>(facts: &P, version: Id) -> BTreeSet<Id> {
    find!(parent: Id, pattern!(facts, [{ version @ feed::parent: ?parent }])).collect()
}

fn children_of<P: TriblePattern>(facts: &P, anchor: Id) -> BTreeSet<Id> {
    find!(
        child: Id,
        pattern!(facts, [{ _?version @
            metadata::tag: KIND_VERSION,
            feed::parent: anchor,
            feed::item: ?child,
        }])
    )
    .collect()
}

fn ids_of<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    anchor: Id,
) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for number in find!(n: Inline<U256BE>, pattern!(facts, [{ anchor @ feed::number: ?n }])) {
        let number =
            u64::try_from_inline(&number).map_err(|_| "item number exceeds u64".to_owned())?;
        out.push(number.to_string());
    }
    for external in find!(t: TextHandle, pattern!(facts, [{ anchor @ feed::external_id: ?t }])) {
        out.push(read_text(texts, external)?);
    }
    Ok(out)
}

fn sightings_of<P: TriblePattern>(facts: &P, version: Id) -> Vec<(Id, IntervalValue)> {
    find!(
        (sighting: Id, at: IntervalValue),
        pattern!(facts, [{ ?sighting @
            metadata::tag: KIND_SIGHTING,
            feed::version: version,
            feed::observed_at: ?at,
        }])
    )
    .collect()
}

fn sighting_score<P: TriblePattern>(facts: &P, sighting: Id) -> Option<u64> {
    find!(score: Inline<U256BE>, pattern!(facts, [{ sighting @ feed::score: ?score }]))
        .filter_map(|score| u64::try_from_inline(&score).ok())
        .next()
}

fn summary<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    anchor: Id,
) -> Result<String, String> {
    let label = ids_of(facts, texts, anchor)?.join("/");
    let Some(version) = versions_of(facts, anchor).into_iter().next() else {
        return Ok(format!("{label} (not fetched)"));
    };
    let mut parts = vec![label];
    for t in find!(t: TextHandle, pattern!(facts, [{ version @ feed::item_type: ?t }])) {
        parts.push(read_text(texts, t)?);
    }
    for user in find!(u: Id, pattern!(facts, [{ version @ archive::author: ?u }])) {
        for handle in find!(h: TextHandle, pattern!(facts, [{ user @ feed::user_handle: ?h }])) {
            parts.push(format!("by {}", read_text(texts, handle)?));
        }
    }
    let mut line = parts.join(" ");
    let title = find!(t: TextHandle, pattern!(facts, [{ version @ feed::title: ?t }])).next();
    let content =
        find!(t: TextHandle, pattern!(facts, [{ version @ archive::content: ?t }])).next();
    if let Some(text) = title.or(content) {
        let text = read_text(texts, text)?;
        let first: String = text
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(100)
            .collect();
        line.push_str(": ");
        line.push_str(&first);
    }
    Ok(line)
}

fn render_version<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    version: Id,
    out: &mut String,
) -> Result<(), String> {
    for at in find!(at: IntervalValue, pattern!(facts, [{ version @ metadata::created_at: ?at }])) {
        let lower = interval_lower(at)?;
        writeln!(out, "  created {}", format_tai_epoch(lower)).unwrap();
    }
    for (name, tag) in [("deleted", KIND_DELETED), ("dead", KIND_DEAD)] {
        if find!((), pattern!(facts, [{ version @ metadata::tag: tag }]))
            .next()
            .is_some()
        {
            writeln!(out, "  {name}").unwrap();
        }
    }
    for t in find!(t: TextHandle, pattern!(facts, [{ version @ feed::title: ?t }])) {
        writeln!(out, "  title {}", read_text(texts, t)?).unwrap();
    }
    for t in find!(t: TextHandle, pattern!(facts, [{ version @ feed::url: ?t }])) {
        writeln!(out, "  url {}", read_text(texts, t)?).unwrap();
    }
    for t in find!(t: TextHandle, pattern!(facts, [{ version @ archive::content: ?t }])) {
        writeln!(out, "  text:").unwrap();
        for line in read_text(texts, t)?.lines() {
            writeln!(out, "    {line}").unwrap();
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// MCP tool entrypoints
// ---------------------------------------------------------------------------

fn show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "source", "raw"])?;
    let id = host
        .string("id")?
        .ok_or_else(|| "missing required argument `id`".to_owned())?;
    let id = id.trim();
    if id.is_empty() {
        return Err("feed item id is empty".to_owned());
    }
    let source_label = host.string("source")?.unwrap_or_else(|| "hn".to_owned());
    let source = source_by_label(&source_label)?;
    let raw = host.flag("raw")?.unwrap_or(false);

    if !host.role_present(FEED_SCOPE_ID)? {
        return Err("workspace collection role feed is unconfigured".to_owned());
    }
    let facts = host.facts(FEED_SCOPE_ID);
    let texts = host.texts();

    let anchors = anchors_of(&facts, source.id, id);
    let mut out = String::new();
    if anchors.is_empty() {
        writeln!(out, "{} {id}: not in the pile", source.label).unwrap();
        return Ok(out);
    }
    for anchor in anchors {
        let mut chain = Vec::new();
        let mut seen = BTreeSet::new();
        let mut frontier = vec![anchor];
        while let Some(next) = frontier.pop() {
            if !seen.insert(next) {
                continue;
            }
            for version in versions_of(&facts, next) {
                for parent in parents_of(&facts, version) {
                    if !seen.contains(&parent) {
                        chain.push(parent);
                        frontier.push(parent);
                    }
                }
            }
        }
        for parent in chain.iter().rev() {
            writeln!(out, "^ {}", summary(&facts, &texts, *parent)?).unwrap();
        }
        writeln!(out, "= {}", summary(&facts, &texts, anchor)?).unwrap();
        for version in versions_of(&facts, anchor) {
            writeln!(out, "  version {version:X}").unwrap();
            render_version(&facts, &texts, version, &mut out)?;
            let mut sightings = sightings_of(&facts, version);
            let mut keyed = Vec::with_capacity(sightings.len());
            for (sighting, at) in sightings.drain(..) {
                let key = interval_lower(at).map_err(|_| "valid TAI interval".to_owned())?;
                keyed.push((sighting, key));
            }
            keyed.sort_by_key(|(_, key)| *key);
            writeln!(out, "  sightings {}", keyed.len()).unwrap();
            if let Some((sighting, _)) = keyed.last() {
                if let Some(score) = sighting_score(&facts, *sighting) {
                    writeln!(out, "  score {score}").unwrap();
                }
                if raw {
                    for handle in find!(
                        h: RawHandle,
                        pattern!(&facts, [{ *sighting @ feed::raw_json: ?h }])
                    ) {
                        let bytes = read_raw(&texts, handle)?;
                        writeln!(out, "{}", String::from_utf8_lossy(&bytes)).unwrap();
                    }
                }
            }
        }
        let children = children_of(&facts, anchor);
        writeln!(out, "  replies in the pile: {}", children.len()).unwrap();
        for child in children {
            writeln!(out, "v {}", summary(&facts, &texts, child)?).unwrap();
        }
    }
    Ok(out)
}

fn coverage(host: &Host) -> Result<String, String> {
    host.only_arguments(&["source", "from", "to", "gaps"])?;
    let source_label = host.string("source")?.unwrap_or_else(|| "hn".to_owned());
    let source = source_by_label(&source_label)?;

    let from_i64 = host.integer("from")?.unwrap_or(1);
    if from_i64 < 1 {
        return Err("coverage needs 1 <= from <= to".to_owned());
    }
    let from = from_i64 as u64;

    let to = match host.integer("to")? {
        Some(v) if v < 1 || (v as u64) < from => {
            return Err("coverage needs 1 <= from <= to".to_owned());
        }
        Some(v) => Some(v as u64),
        None => None,
    };

    let gaps_i64 = host.integer("gaps")?.unwrap_or(10);
    if gaps_i64 < 0 {
        return Err("argument `gaps` must be non-negative".to_owned());
    }
    let max_gaps = gaps_i64 as usize;

    if !host.role_present(FEED_SCOPE_ID)? {
        return Err("workspace collection role feed is unconfigured".to_owned());
    }
    let facts = host.facts(FEED_SCOPE_ID);

    let covered = merge_intervals(coverage_intervals(&facts, source.id)?);
    let latest = cutoffs(&facts, source.id)?.last().copied();
    let (to, whence) = match (to, latest) {
        (Some(to), _) => (to, "--to"),
        (None, Some(latest)) => (latest, "the newest cutoff"),
        (None, None) => (
            covered.last().map(|r| r.1).unwrap_or(from),
            "the highest answered id",
        ),
    };
    if to < from {
        return Err(format!(
            "coverage --from {from} is above --to {to} ({whence})"
        ));
    }
    let answered = covered_count(&covered, from, to);
    let (mut with_items, mut outside) = (0u64, 0u64);
    for number in numbers_with_versions(&facts, source.id)?.range(from..=to) {
        if in_ranges(&covered, *number) {
            with_items += 1;
        } else {
            outside += 1;
        }
    }
    let total = to - from + 1;
    let holes = gaps(&covered, from, to);

    let mut out = String::new();
    writeln!(
        out,
        "{} ids {from}..={to} (newest cutoff {}): {total} ids, answered {answered} \
(items {with_items}, nulls {}), unanswered {} in {} ranges",
        source.label,
        latest
            .map(|l| l.to_string())
            .unwrap_or_else(|| "none".to_owned()),
        answered - with_items,
        total - answered,
        holes.len(),
    )
    .unwrap();
    if outside > 0 {
        writeln!(
            out,
            "  {outside} items seen only through updates.json, outside every answered range"
        )
        .unwrap();
    }
    for (a, b) in holes.iter().take(max_gaps) {
        writeln!(out, "  unanswered {a}..={b}").unwrap();
    }
    Ok(out)
}

fn search(host: &Host) -> Result<String, String> {
    use erlkonig_guest::TextSearchMode;
    host.only_arguments(&["query", "top"])?;
    let query = host.string("query")?.ok_or("missing query")?;
    if query.trim().is_empty() {
        return Err("feed search query is empty".into());
    }
    let top = usize::try_from(host.integer("top")?.unwrap_or(20))
        .map_err(|_| "top must be non-negative")?
        .max(1);
    let mut out = String::new();
    let mut texts = BTreeMap::<TextHandle, f32>::new();
    for (attr, weight) in [(feed::title.id(), 1.0), (archive::content.id(), 0.5)] {
        let mut result = host.text_search(FEED_SCOPE_ID, attr, TextSearchMode::Word, &query)?;
        // Feed prints the shared fact warning once, then one per lagging index.
        if attr != feed::title.id() {
            result.fact_residual.clear();
        }
        for note in result.notes("Feed") {
            writeln!(out, "note: {note}").unwrap();
        }
        for (handle, score) in result.hits {
            *texts.entry(Inline::new(handle)).or_default() += score * weight;
        }
    }
    if texts.is_empty() {
        writeln!(
            out,
            "note: no lexical cover answered: if the collection holds items, run `feed index`"
        )
        .unwrap();
    }
    let facts = host.facts(FEED_SCOPE_ID);
    let mut scores = BTreeMap::<Id, f32>::new();
    for (text, score) in texts {
        // Count a version once even if its title and body are identical.
        let mut versions: BTreeSet<_> = find!(v: Id, pattern!(&facts, [{ ?v @
            metadata::tag: KIND_VERSION, feed::title: text,
        }]))
        .collect();
        versions.extend(find!(v: Id, pattern!(&facts, [{ ?v @
            metadata::tag: KIND_VERSION, archive::content: text,
        }])));
        for version in versions {
            for id in find!(id: Id, pattern!(&facts, [{ version @ feed::item: ?id }])) {
                *scores.entry(id).or_default() += score;
            }
        }
    }
    let mut ranked: Vec<_> = scores.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    if ranked.is_empty() {
        writeln!(out, "no items match {query:?}").unwrap();
    }
    for (id, score) in ranked.into_iter().take(top) {
        writeln!(out, "{score:7.3}  {}", summary(&facts, &host.texts(), id)?).unwrap();
    }
    Ok(out)
}
