//! Decisions tools (`decisions_propose`, `decisions_factor`, `decisions_resolve`,
//! `decisions_reconcile`, `decisions_list`, `decisions_show`, `decisions_resolve_id`)
//! as a native Rust guest — all 7 Decisions MCP tools.
//!
//! Reads use the same open-world TribleSpace patterns and fork-visible resolution
//! DAG semantics as hosted `faculties::decisions`. Writes that depend on observing
//! every admitted foundation (`decisions_factor`, `decisions_resolve`,
//! `decisions_reconcile`) explicitly enforce completeness via
//! `Host::require_complete` before staging, while `decisions_propose` and reads
//! operate over what is resident and surface unread-foundation notes.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;

use anybytes::View;
use erlkonig_guest::Host;
use triblespace::core::id::Id;
use triblespace::core::inline::RawInline;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{exists, find, pattern};
use triblespace::prelude::{and, or};
use triblespace::prelude::{
    blobencodings::UTF8String,
    inlineencodings::{self, Handle, NsTAIInterval},
    Inline, IntoInline,
};

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/decide.rs"]
mod decide;

use decide::{
    decide as decide_attr, factor as factor_attr, resolution as resolution_attr, result_name,
    result_tag, DEFAULT_SCOPE_ID, KIND_CON, KIND_DECISION, KIND_DECISION_GENESIS, KIND_PRO,
    KIND_RESOLUTION_SNAPSHOT, RESULT_TAGS,
};

type TextHandle = Inline<Handle<UTF8String>>;
type IntervalValue = Inline<NsTAIInterval>;

erlkonig_guest::export_faculty! {
    "erlkonig_decisions_propose" => propose,
    "erlkonig_decisions_factor" => factor,
    "erlkonig_decisions_resolve" => resolve,
    "erlkonig_decisions_reconcile" => reconcile,
    "erlkonig_decisions_list" => list,
    "erlkonig_decisions_show" => show,
    "erlkonig_decisions_resolve_id" => resolve_id,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FactorSide {
    Pro,
    Con,
}

impl FactorSide {
    const fn kind(self) -> Id {
        match self {
            Self::Pro => KIND_PRO,
            Self::Con => KIND_CON,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Pro => "pro",
            Self::Con => "con",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct DecisionGenesis {
    id: Id,
    decision: Id,
    title: TextHandle,
    context: Option<TextHandle>,
    about: Option<Id>,
    created_at: IntervalValue,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FactorRecord {
    id: Id,
    occurrence: Id,
    decision: Id,
    side: FactorSide,
    text: TextHandle,
    created_at: IntervalValue,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ResolutionSnapshot {
    id: Id,
    decision: Id,
    outcome: TextHandle,
    result: Option<Id>,
    forced: bool,
    evidence: Vec<Id>,
    predecessors: Vec<Id>,
    finished_at: IntervalValue,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Resolution {
    Missing,
    Unique(ResolutionSnapshot),
    Agreed(Vec<ResolutionSnapshot>),
    Forked(Vec<ResolutionSnapshot>),
    Invalid(String),
}

struct DecisionRow {
    id: Id,
    genesis: DecisionGenesis,
    pros: usize,
    cons: usize,
    resolution: Resolution,
}

struct FactorDetail {
    record: FactorRecord,
    text: String,
}

struct ResolutionText {
    head: Id,
    outcome: String,
}

struct DecisionDetail {
    id: Id,
    genesis: DecisionGenesis,
    title: String,
    context: Option<String>,
    factors: Vec<FactorDetail>,
    resolution: Resolution,
    outcomes: Vec<ResolutionText>,
}

// ---------------------------------------------------------------------------
// Tool entrypoints
// ---------------------------------------------------------------------------

fn id_raw(id: Id) -> RawInline {
    let v: Inline<inlineencodings::GenId> = id.to_inline();
    v.raw
}

fn propose(host: &Host) -> Result<String, String> {
    host.only_arguments(&["title", "context", "about"])?;
    let raw_title = host
        .string("title")?
        .ok_or_else(|| "missing required argument `title`".to_owned())?;
    let title = canonical_required(&raw_title, "decision title")?;
    let context = host
        .string("context")?
        .map(|raw| canonical_required(&raw, "decision context"))
        .transpose()?;
    let about = host
        .string("about")?
        .map(|raw| {
            Id::from_hex(raw.trim()).ok_or_else(|| format!("invalid about ID '{raw}'"))
        })
        .transpose()?;

    let decision = host.fresh_id()?;
    let now = host.now_tai()?;
    point_interval(now, "decision creation time")?;

    let title_handle = host.put::<UTF8String, _>(title)?;
    let context_handle = context
        .map(|value| host.put::<UTF8String, _>(value))
        .transpose()?;

    host.stage_rooted(
        DEFAULT_SCOPE_ID,
        decision,
        &[(metadata::tag.id(), id_raw(KIND_DECISION))],
    )?;

    let mut genesis_rows: Vec<(Id, RawInline)> = vec![
        (metadata::tag.id(), id_raw(KIND_DECISION_GENESIS)),
        (decide_attr::of.id(), id_raw(decision)),
        (metadata::name.id(), title_handle.raw),
        (metadata::created_at.id(), now.raw),
    ];
    if let Some(context_handle) = context_handle {
        genesis_rows.push((metadata::description.id(), context_handle.raw));
    }
    if let Some(about_id) = about {
        genesis_rows.push((decide_attr::about.id(), id_raw(about_id)));
    }
    host.stage_intrinsic(DEFAULT_SCOPE_ID, &genesis_rows)?;

    Ok(format!("Proposed decision {decision:x}\n"))
}

fn factor(host: &Host) -> Result<String, String> {
    host.only_arguments(&["decision", "text", "side"])?;
    let decision_arg = host
        .string("decision")?
        .ok_or_else(|| "missing required argument `decision`".to_owned())?;
    validate_selector(&decision_arg)?;
    let raw_text = host
        .string("text")?
        .ok_or_else(|| "missing required argument `text`".to_owned())?;
    let text = canonical_required(&raw_text, "factor text")?;
    let raw_side = host
        .string("side")?
        .ok_or_else(|| "missing required argument `side`".to_owned())?;
    let side = match raw_side.as_str() {
        "pro" => FactorSide::Pro,
        "con" => FactorSide::Con,
        _ => {
            return Err(format!(
                "invalid factor side '{raw_side}'; expected 'pro' or 'con'"
            ))
        }
    };

    host.require_complete(DEFAULT_SCOPE_ID)?;

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let decision = resolve_decision(&facts, &decision_arg)?;
    ensure_missing(&resolution(&facts, decision), "add a factor", decision)?;

    let occurrence = host.fresh_id()?;
    let now = host.now_tai()?;
    point_interval(now, "factor creation time")?;
    let text_handle = host.put::<UTF8String, _>(text)?;

    let rows: Vec<(Id, RawInline)> = vec![
        (metadata::tag.id(), id_raw(side.kind())),
        (factor_attr::occurrence.id(), id_raw(occurrence)),
        (factor_attr::about_decision.id(), id_raw(decision)),
        (metadata::name.id(), text_handle.raw),
        (metadata::created_at.id(), now.raw),
    ];
    let factor_id = host.stage_intrinsic(DEFAULT_SCOPE_ID, &rows)?;

    Ok(format!(
        "Added {} factor {factor_id:x} to {decision:x}\n",
        side.label()
    ))
}

fn resolve(host: &Host) -> Result<String, String> {
    finish_resolution(host, false)
}

fn reconcile(host: &Host) -> Result<String, String> {
    finish_resolution(host, true)
}

fn finish_resolution(host: &Host, is_reconcile: bool) -> Result<String, String> {
    host.only_arguments(&["decision", "outcome", "result", "force"])?;
    let decision_arg = host
        .string("decision")?
        .ok_or_else(|| "missing required argument `decision`".to_owned())?;
    validate_selector(&decision_arg)?;
    let raw_outcome = host
        .string("outcome")?
        .ok_or_else(|| "missing required argument `outcome`".to_owned())?;
    let outcome = canonical_required(&raw_outcome, "resolution outcome")?;
    let result = host
        .string("result")?
        .map(|raw| parse_result_id(&raw))
        .transpose()?;
    let forced = host.flag("force")?.unwrap_or(false);

    host.require_complete(DEFAULT_SCOPE_ID)?;

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let decision = resolve_decision(&facts, &decision_arg)?;
    let state = resolution(&facts, decision);
    let predecessors = if is_reconcile {
        sorted_ids(reconciliation_heads(state, decision)?)
    } else {
        ensure_missing(&state, "resolve it again", decision)?;
        Vec::new()
    };
    let evidence = sorted_ids(collect_evidence(&facts, decision, forced)?);

    let now = host.now_tai()?;
    point_interval(now, "resolution finish time")?;
    let outcome_handle = host.put::<UTF8String, _>(outcome)?;

    let forced_inline: Inline<inlineencodings::Boolean> = forced.to_inline();
    let mut rows: Vec<(Id, RawInline)> = vec![
        (metadata::tag.id(), id_raw(KIND_RESOLUTION_SNAPSHOT)),
        (resolution_attr::of.id(), id_raw(decision)),
        (decide_attr::outcome.id(), outcome_handle.raw),
        (resolution_attr::forced.id(), forced_inline.raw),
        (metadata::finished_at.id(), now.raw),
    ];
    if let Some(result_id) = result {
        rows.push((resolution_attr::result.id(), id_raw(result_id)));
    }
    for factor_id in &evidence {
        rows.push((resolution_attr::evidence.id(), id_raw(*factor_id)));
    }
    for pred_id in &predecessors {
        rows.push((metadata::supersedes.id(), id_raw(*pred_id)));
    }
    let head = host.stage_intrinsic(DEFAULT_SCOPE_ID, &rows)?;

    let mut out = String::new();
    if is_reconcile {
        let _ = writeln!(
            out,
            "Reconciled {} resolution heads for {decision:x} at {head:x}",
            predecessors.len()
        );
    } else {
        let _ = writeln!(out, "Resolved decision {decision:x} at {head:x}");
    }
    match result {
        Some(res_id) => {
            let _ = writeln!(out, "Result: {}", fmt_result(res_id));
        }
        None => {
            let _ = writeln!(out, "Result: none — no gate will read this outcome");
        }
    }
    if forced {
        let _ = writeln!(
            out,
            "{}",
            if is_reconcile {
                "Reconciliation is explicitly forced"
            } else {
                "Resolution is explicitly forced"
            }
        );
    }
    Ok(out)
}

fn list(host: &Host) -> Result<String, String> {
    host.only_arguments(&["all", "forced"])?;
    let all = host.flag("all")?.unwrap_or(false);
    let forced = host.flag("forced")?.unwrap_or(false);

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let reader = host.texts();

    let rows: Vec<DecisionRow> = collect_decisions(&facts)?
        .into_iter()
        .filter(|row| {
            if forced {
                common_snapshot(&row.resolution).is_some_and(|snapshot| snapshot.forced)
            } else if all {
                true
            } else {
                matches!(
                    row.resolution,
                    Resolution::Missing | Resolution::Forked(_) | Resolution::Invalid(_)
                )
            }
        })
        .collect();

    if rows.is_empty() {
        return Ok("(no decisions)\n".to_owned());
    }

    let mut out = String::new();
    for row in rows {
        let title = read_text(&reader, row.genesis.title)?;
        let outcome = common_snapshot(&row.resolution)
            .map(|snapshot| read_text(&reader, snapshot.outcome))
            .transpose()?;
        let mut line = format!(
            "  {} [{}] +{}/-{} {}",
            &fmt_id(row.id)[..8],
            list_status(&row.resolution),
            row.pros,
            row.cons,
            title
        );
        if let Some(snapshot) = common_snapshot(&row.resolution) {
            if let Some(result) = snapshot.result {
                let _ = write!(
                    line,
                    "  → [{}]",
                    result_name(result)
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{result:x}"))
                );
            } else {
                line.push_str("  →");
            }
            if let Some(outcome) = &outcome {
                let _ = write!(
                    line,
                    " {}",
                    truncate(outcome.lines().next().unwrap_or(""), 60)
                );
            }
        }
        let _ = writeln!(out, "{line}");
    }
    Ok(out)
}

fn show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["decision"])?;
    let decision_arg = host
        .string("decision")?
        .ok_or_else(|| "missing required argument `decision`".to_owned())?;
    validate_selector(&decision_arg)?;

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let reader = host.texts();

    let id = resolve_decision(&facts, &decision_arg)?;
    let genesis = genesis_for_decision(&facts, id)?
        .ok_or_else(|| format!("decision {id:x} has no genesis"))?;
    let title = read_text(&reader, genesis.title)?;
    let context = genesis
        .context
        .map(|handle| read_text(&reader, handle))
        .transpose()?;
    let factors = factors_for_decision(&facts, id)?
        .into_iter()
        .map(|record| {
            Ok(FactorDetail {
                text: read_text(&reader, record.text)?,
                record,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let res = resolution(&facts, id);
    let snapshots: &[ResolutionSnapshot] = match &res {
        Resolution::Unique(snapshot) => std::slice::from_ref(snapshot),
        Resolution::Agreed(snapshots) | Resolution::Forked(snapshots) => snapshots,
        Resolution::Missing | Resolution::Invalid(_) => &[],
    };
    let outcomes = snapshots
        .iter()
        .map(|snapshot| {
            Ok(ResolutionText {
                head: snapshot.id,
                outcome: read_text(&reader, snapshot.outcome)?,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;

    let detail = DecisionDetail {
        id,
        genesis,
        title,
        context,
        factors,
        resolution: res,
        outcomes,
    };
    render_show(&detail)
}

fn resolve_id(host: &Host) -> Result<String, String> {
    host.only_arguments(&["prefix"])?;
    let prefix = host
        .string("prefix")?
        .ok_or_else(|| "missing required argument `prefix`".to_owned())?;
    validate_selector(&prefix)?;

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let id = resolve_decision(&facts, &prefix)?;
    Ok(format!("{id:x}\n"))
}

// ---------------------------------------------------------------------------
// Domain queries & fork-visible resolution DAG (matching faculties/src/decisions.rs)
// ---------------------------------------------------------------------------

fn sorted_ids(values: impl IntoIterator<Item = Id>) -> Vec<Id> {
    let mut values: Vec<Id> = values.into_iter().collect();
    values.sort_unstable();
    values.dedup();
    values
}

fn canonical_required(value: &str, field: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} is empty"));
    }
    if trimmed.bytes().any(|byte| byte == 0) {
        return Err(format!("{field} contains a NUL byte"));
    }
    Ok(trimmed.to_owned())
}

fn validate_selector(value: &str) -> Result<(), String> {
    let value = value.trim();
    if value.is_empty() || value.len() > 32 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(
            "decision selector must be a nonempty hexadecimal ID or prefix, at most 32 characters"
                .to_owned(),
        );
    }
    Ok(())
}

fn parse_result_id(raw: &str) -> Result<Id, String> {
    let raw = raw.trim();
    result_tag(raw)
        .or_else(|| Id::from_hex(raw))
        .ok_or_else(|| {
            format!(
                "unknown result '{raw}'; expected a 32-character id or one of: {}",
                RESULT_TAGS
                    .iter()
                    .map(|(label, _)| *label)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
}

fn point_interval(value: IntervalValue, field: &str) -> Result<(), String> {
    let (lower, upper): (i128, i128) = value
        .try_from_inline()
        .map_err(|error| format!("decode {field}: {error:?}"))?;
    if lower != upper {
        return Err(format!("{field} must be a point interval"));
    }
    Ok(())
}

fn interval_key(interval: IntervalValue) -> i128 {
    let (lower, _): (i128, i128) = interval
        .try_from_inline()
        .expect("validated point interval");
    lower
}

fn decision_anchors<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: &KIND_DECISION }])).collect()
}

fn resolve_decision<P: TriblePattern>(facts: &P, input: &str) -> Result<Id, String> {
    let trimmed = input.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err("empty id".to_owned());
    }
    if trimmed.len() == 32 {
        return Id::from_hex(&trimmed).ok_or_else(|| format!("invalid id '{trimmed}'"));
    }
    let mut matches: HashSet<Id> = HashSet::new();
    for id in decision_anchors(facts) {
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

fn decision_genesis<P: TriblePattern>(facts: &P, id: Id) -> Result<DecisionGenesis, String> {
    let (decision, title, created_at) = find!(
        (decision: Id, title: TextHandle, created_at: IntervalValue),
        pattern!(facts, [{ id @
            metadata::tag: &KIND_DECISION_GENESIS,
            decide_attr::of: ?decision,
            metadata::name: ?title,
            metadata::created_at: ?created_at,
        }])
    )
    .min()
    .ok_or_else(|| format!("Decisions entity {id:x} has no decodable genesis projection"))?;
    Ok(DecisionGenesis {
        id,
        decision,
        title,
        context: find!(
            value: TextHandle,
            pattern!(facts, [{ id @ metadata::description: ?value }])
        )
        .min(),
        about: find!(value: Id, pattern!(facts, [{ id @ decide_attr::about: ?value }])).min(),
        created_at,
    })
}

fn genesis_for_decision<P: TriblePattern>(
    facts: &P,
    decision_id: Id,
) -> Result<Option<DecisionGenesis>, String> {
    find!(
        id: Id,
        pattern!(facts, [{ ?id @
            metadata::tag: &KIND_DECISION_GENESIS,
            decide_attr::of: &decision_id,
            metadata::name: _?title,
            metadata::created_at: _?created_at,
        }])
    )
    .min()
    .map(|id| decision_genesis(facts, id))
    .transpose()
}

fn factor_record<P: TriblePattern>(facts: &P, id: Id) -> Result<FactorRecord, String> {
    let pro = find!(
        (occurrence: Id, decision: Id, text: TextHandle, created_at: IntervalValue),
        pattern!(facts, [{ id @
            metadata::tag: &KIND_PRO,
            factor_attr::occurrence: ?occurrence,
            factor_attr::about_decision: ?decision,
            metadata::name: ?text,
            metadata::created_at: ?created_at,
        }])
    )
    .map(|(occurrence, decision, text, created_at)| {
        (FactorSide::Pro, occurrence, decision, text, created_at)
    });
    let con = find!(
        (occurrence: Id, decision: Id, text: TextHandle, created_at: IntervalValue),
        pattern!(facts, [{ id @
            metadata::tag: &KIND_CON,
            factor_attr::occurrence: ?occurrence,
            factor_attr::about_decision: ?decision,
            metadata::name: ?text,
            metadata::created_at: ?created_at,
        }])
    )
    .map(|(occurrence, decision, text, created_at)| {
        (FactorSide::Con, occurrence, decision, text, created_at)
    });
    let (side, occurrence, decision, text, created_at) = pro
        .chain(con)
        .min_by(|left, right| {
            left.0
                .kind()
                .cmp(&right.0.kind())
                .then_with(|| left.1.cmp(&right.1))
                .then_with(|| left.2.cmp(&right.2))
                .then_with(|| left.3.cmp(&right.3))
                .then_with(|| left.4.cmp(&right.4))
        })
        .ok_or_else(|| format!("Decisions entity {id:x} has no decodable factor projection"))?;
    Ok(FactorRecord {
        id,
        occurrence,
        decision,
        side,
        text,
        created_at,
    })
}

fn factors_for_decision<P: TriblePattern>(
    facts: &P,
    decision_id: Id,
) -> Result<Vec<FactorRecord>, String> {
    let ids: BTreeSet<Id> = find!(
        id: Id,
        and!(
            or!(
                pattern!(facts, [{ ?id @ metadata::tag: &KIND_PRO }]),
                pattern!(facts, [{ ?id @ metadata::tag: &KIND_CON }]),
            ),
            pattern!(facts, [{ ?id @
                factor_attr::occurrence: _?occurrence,
                factor_attr::about_decision: &decision_id,
                metadata::name: _?text,
                metadata::created_at: _?created_at,
            }]),
        )
    )
    .collect();
    let mut records = ids
        .into_iter()
        .map(|id| factor_record(facts, id))
        .filter_map(|record| match record {
            Ok(record) if record.decision == decision_id => Some(Ok(record)),
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        })
        .collect::<Result<Vec<_>, String>>()?;
    records.sort_by_key(|record| record.id);
    Ok(records)
}

fn resolution_snapshot<P: TriblePattern>(
    facts: &P,
    id: Id,
) -> Result<ResolutionSnapshot, String> {
    let (decision, outcome, forced, finished_at) = find!(
        (decision: Id, outcome: TextHandle, forced: bool, finished_at: IntervalValue),
        pattern!(facts, [{ id @
            metadata::tag: &KIND_RESOLUTION_SNAPSHOT,
            resolution_attr::of: ?decision,
            decide_attr::outcome: ?outcome,
            resolution_attr::forced: ?forced,
            metadata::finished_at: ?finished_at,
        }])
    )
    .min()
    .ok_or_else(|| format!("Decisions entity {id:x} has no decodable resolution projection"))?;
    Ok(ResolutionSnapshot {
        id,
        decision,
        outcome,
        result: find!(
            value: Id,
            pattern!(facts, [{ id @ resolution_attr::result: ?value }])
        )
        .min(),
        forced,
        evidence: sorted_ids(find!(
            value: Id,
            pattern!(facts, [{ id @ resolution_attr::evidence: ?value }])
        )),
        predecessors: sorted_ids(find!(
            value: Id,
            pattern!(facts, [{ id @ metadata::supersedes: ?value }])
        )),
        finished_at,
    })
}

fn validate_factor_semantics<P: TriblePattern>(
    facts: &P,
    id: Id,
) -> Result<FactorRecord, String> {
    let record = factor_record(facts, id)?;
    if !exists!(pattern!(facts, [{
        record.decision @ metadata::tag: &KIND_DECISION
    }])) {
        return Err(format!(
            "factor {id:x} names undeclared decision {:x}",
            record.decision
        ));
    }
    point_interval(record.created_at, "factor creation time")?;
    Ok(record)
}

fn validate_resolution_snapshot_semantics<P: TriblePattern>(
    facts: &P,
    id: Id,
) -> Result<ResolutionSnapshot, String> {
    let snapshot = resolution_snapshot(facts, id)?;
    if !exists!(pattern!(facts, [{
        snapshot.decision @ metadata::tag: &KIND_DECISION
    }])) {
        return Err(format!(
            "resolution {id:x} names undeclared decision {:x}",
            snapshot.decision
        ));
    }
    point_interval(snapshot.finished_at, "resolution finish time")?;

    let mut has_pro = false;
    let mut has_con = false;
    for evidence in &snapshot.evidence {
        let factor = validate_factor_semantics(facts, *evidence)
            .map_err(|err| format!("validate evidence {evidence:x} for resolution {id:x}: {err}"))?;
        if factor.decision != snapshot.decision {
            return Err(format!(
                "resolution {id:x} cites evidence from another decision"
            ));
        }
        match factor.side {
            FactorSide::Pro => has_pro = true,
            FactorSide::Con => has_con = true,
        }
    }
    if !snapshot.forced && (!has_pro || !has_con) {
        return Err(format!(
            "non-forced resolution {id:x} must cite at least one pro and one con factor"
        ));
    }
    Ok(snapshot)
}

fn dag_heads(nodes: &BTreeMap<Id, Vec<Id>>, label: &str) -> Result<Vec<Id>, String> {
    if nodes.is_empty() {
        return Ok(Vec::new());
    }
    for (&node, predecessors) in nodes {
        for predecessor in predecessors {
            if !nodes.contains_key(predecessor) {
                return Err(format!(
                    "{label} {node:x} cites missing or wrong-track predecessor {predecessor:x}"
                ));
            }
        }
    }

    fn visit(
        node: Id,
        nodes: &BTreeMap<Id, Vec<Id>>,
        visiting: &mut BTreeSet<Id>,
        visited: &mut BTreeSet<Id>,
        label: &str,
    ) -> Result<(), String> {
        if visited.contains(&node) {
            return Ok(());
        }
        if !visiting.insert(node) {
            return Err(format!(
                "{label} predecessor graph contains a cycle at {node:x}"
            ));
        }
        for predecessor in &nodes[&node] {
            visit(*predecessor, nodes, visiting, visited, label)?;
        }
        visiting.remove(&node);
        visited.insert(node);
        Ok(())
    }

    let mut visiting = BTreeSet::new();
    let mut visited = BTreeSet::new();
    for &node in nodes.keys() {
        visit(node, nodes, &mut visiting, &mut visited, label)?;
    }
    let superseded: BTreeSet<Id> = nodes
        .values()
        .flat_map(|predecessors| predecessors.iter().copied())
        .collect();
    Ok(nodes
        .keys()
        .filter(|id| !superseded.contains(*id))
        .copied()
        .collect())
}

fn resolution_result<P: TriblePattern>(
    facts: &P,
    decision_id: Id,
) -> Result<Resolution, String> {
    let ids: BTreeSet<Id> = find!(
        id: Id,
        pattern!(facts, [{ ?id @
            metadata::tag: &KIND_RESOLUTION_SNAPSHOT,
            resolution_attr::of: &decision_id,
            decide_attr::outcome: _?outcome,
            resolution_attr::forced: _?forced,
            metadata::finished_at: _?finished_at,
        }])
    )
    .collect();
    if ids.is_empty() {
        return Ok(Resolution::Missing);
    }
    let mut snapshots = BTreeMap::new();
    let mut graph = BTreeMap::new();
    for id in ids {
        let snapshot = validate_resolution_snapshot_semantics(facts, id)?;
        graph.insert(id, snapshot.predecessors.clone());
        snapshots.insert(id, snapshot);
    }
    let heads = dag_heads(
        &graph,
        &format!("resolution track for decision {decision_id:x}"),
    )?;
    match heads.as_slice() {
        [] => Err(format!(
            "resolution track for decision {decision_id:x} has no head"
        )),
        [id] => Ok(Resolution::Unique(snapshots.remove(id).unwrap())),
        _ => {
            let heads: Vec<_> = heads
                .into_iter()
                .map(|id| snapshots.remove(&id).unwrap())
                .collect();
            let first = (&heads[0].outcome, &heads[0].result, heads[0].forced);
            if heads
                .iter()
                .all(|snapshot| (&snapshot.outcome, &snapshot.result, snapshot.forced) == first)
            {
                Ok(Resolution::Agreed(heads))
            } else {
                Ok(Resolution::Forked(heads))
            }
        }
    }
}

fn resolution<P: TriblePattern>(facts: &P, decision_id: Id) -> Resolution {
    resolution_result(facts, decision_id).unwrap_or_else(Resolution::Invalid)
}

fn ensure_missing(state: &Resolution, action: &str, decision: Id) -> Result<(), String> {
    match state {
        Resolution::Missing => Ok(()),
        Resolution::Unique(snapshot) => Err(format!(
            "decision {decision:x} is already resolved at head {:x}; cannot {action}",
            snapshot.id
        )),
        Resolution::Agreed(snapshots) => Err(format!(
            "decision {decision:x} is already resolved by {} agreeing heads; cannot {action}",
            snapshots.len()
        )),
        Resolution::Forked(snapshots) => Err(format!(
            "decision {decision:x} has {} divergent resolution heads; use `decisions reconcile`",
            snapshots.len()
        )),
        Resolution::Invalid(reason) => Err(format!(
            "decision {decision:x} resolution is invalid: {reason}"
        )),
    }
}

fn reconciliation_heads(state: Resolution, decision: Id) -> Result<Vec<Id>, String> {
    match state {
        Resolution::Forked(snapshots) => {
            Ok(snapshots.into_iter().map(|snapshot| snapshot.id).collect())
        }
        Resolution::Missing => Err(format!(
            "decision {decision:x} is unresolved; use `decisions resolve`"
        )),
        Resolution::Unique(snapshot) => Err(format!(
            "decision {decision:x} has one closed resolution head {:x}; there is no fork to reconcile",
            snapshot.id
        )),
        Resolution::Agreed(snapshots) => Err(format!(
            "decision {decision:x} is already semantically resolved by {} agreeing heads",
            snapshots.len()
        )),
        Resolution::Invalid(reason) => Err(format!(
            "decision {decision:x} resolution is invalid: {reason}"
        )),
    }
}

fn collect_evidence<P: TriblePattern>(
    facts: &P,
    decision: Id,
    forced: bool,
) -> Result<Vec<Id>, String> {
    let factors = factors_for_decision(facts, decision)?;
    let pros = factors
        .iter()
        .filter(|factor| factor.side == FactorSide::Pro)
        .count();
    let cons = factors
        .iter()
        .filter(|factor| factor.side == FactorSide::Con)
        .count();
    if !forced && (pros == 0 || cons == 0) {
        return Err(format!(
            "cannot resolve without force: exact evidence needs at least one pro and one con (have {pros} pro, {cons} con)"
        ));
    }
    Ok(factors.into_iter().map(|factor| factor.id).collect())
}

fn collect_decisions<P: TriblePattern>(facts: &P) -> Result<Vec<DecisionRow>, String> {
    let mut rows = Vec::new();
    for id in decision_anchors(facts) {
        let genesis = genesis_for_decision(facts, id)?
            .ok_or_else(|| format!("decision {id:x} has no genesis"))?;
        let factors = factors_for_decision(facts, id)?;
        rows.push(DecisionRow {
            id,
            genesis,
            pros: factors
                .iter()
                .filter(|factor| factor.side == FactorSide::Pro)
                .count(),
            cons: factors
                .iter()
                .filter(|factor| factor.side == FactorSide::Con)
                .count(),
            resolution: resolution(facts, id),
        });
    }
    rows.sort_by_key(|row| std::cmp::Reverse((interval_key(row.genesis.created_at), row.id)));
    Ok(rows)
}

fn common_snapshot(resolution: &Resolution) -> Option<&ResolutionSnapshot> {
    match resolution {
        Resolution::Unique(snapshot) => Some(snapshot),
        Resolution::Agreed(snapshots) => snapshots.first(),
        Resolution::Missing | Resolution::Forked(_) | Resolution::Invalid(_) => None,
    }
}

fn read_text(reader: &impl BlobStoreGet, handle: TextHandle) -> Result<String, String> {
    let view: View<str> = reader.get(handle).map_err(|error| {
        format!(
            "read Decisions text payload {}: {error:?}",
            hex_encode(&handle.raw)
        )
    })?;
    Ok(view.to_string())
}

// ---------------------------------------------------------------------------
// Presentation (matching faculties/src/decisions/presentation.rs byte-for-byte)
// ---------------------------------------------------------------------------

fn fmt_id(id: Id) -> String {
    format!("{id:x}")
}

fn fmt_result(id: Id) -> String {
    match result_name(id) {
        Some(name) => format!("{name} ({id:x})"),
        None => format!("{id:x}"),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn format_interval(interval: IntervalValue) -> String {
    let (lower, _): (i128, i128) = interval
        .try_from_inline()
        .expect("validated point interval");
    format_tai_nanos(lower)
}

/// Format TAI nanoseconds since 1900-01-01T00:00:00 TAI identically to `hifitime::Epoch` Display.
fn format_tai_nanos(nanos: i128) -> String {
    const NS_PER_DAY: i128 = 86_400_000_000_000;
    const NS_PER_SEC: i128 = 1_000_000_000;
    let days_since_1900 = nanos.div_euclid(NS_PER_DAY);
    let rem_ns = nanos.rem_euclid(NS_PER_DAY);
    let unix_days = days_since_1900 - 25_567;
    let (year, month, day) = civil_from_unix_days(unix_days);
    let secs = (rem_ns / NS_PER_SEC) as u32;
    let sub_ns = (rem_ns % NS_PER_SEC) as u32;
    let hour = secs / 3600;
    let minute = (secs % 3600) / 60;
    let second = secs % 60;
    if sub_ns == 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02} TAI")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{sub_ns:09} TAI")
    }
}

fn civil_from_unix_days(z0: i128) -> (i128, u32, u32) {
    let z = z0 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i128 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

fn truncate(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        value.to_owned()
    } else {
        format!(
            "{}…",
            value
                .chars()
                .take(max.saturating_sub(1))
                .collect::<String>()
        )
    }
}

fn list_status(resolution: &Resolution) -> String {
    match resolution {
        Resolution::Missing => "open".to_owned(),
        Resolution::Unique(snapshot) if snapshot.forced => "resolved [forced]".to_owned(),
        Resolution::Unique(_) => "resolved".to_owned(),
        Resolution::Agreed(snapshots) if snapshots[0].forced => {
            format!("resolved [forced agreement: {} heads]", snapshots.len())
        }
        Resolution::Agreed(snapshots) => {
            format!("resolved [agreement: {} heads]", snapshots.len())
        }
        Resolution::Forked(snapshots) => format!("FORKED: {} divergent heads", snapshots.len()),
        Resolution::Invalid(reason) => format!("INVALID: {reason}"),
    }
}

fn render_show(report: &DecisionDetail) -> Result<String, String> {
    let mut out = String::new();
    let _ = writeln!(out, "decision {:x}", report.id);
    let _ = writeln!(out, "  title: {}", report.title);
    let _ = writeln!(out, "  created: {}", format_interval(report.genesis.created_at));
    if let Some(context) = &report.context {
        let _ = writeln!(out, "  context:");
        for line in context.lines() {
            let _ = writeln!(out, "    {line}");
        }
    }
    if let Some(about) = report.genesis.about {
        let _ = writeln!(out, "  about: {about:x}");
    }
    for (side, name) in [(FactorSide::Pro, "pros"), (FactorSide::Con, "cons")] {
        let factors: Vec<&FactorDetail> = report
            .factors
            .iter()
            .filter(|factor| factor.record.side == side)
            .collect();
        let _ = writeln!(out, "  {name} ({}):", factors.len());
        for factor in factors {
            let sign = match factor.record.side {
                FactorSide::Pro => '+',
                FactorSide::Con => '-',
            };
            let _ = writeln!(
                out,
                "    {sign} [{}] {} ({})",
                fmt_id(factor.record.id),
                factor.text,
                format_interval(factor.record.created_at)
            );
        }
    }
    match &report.resolution {
        Resolution::Missing => {
            let _ = writeln!(out, "  resolution: MISSING (open)");
        }
        Resolution::Unique(head) => {
            let _ = writeln!(out, "  resolution: UNIQUE");
            render_snapshot(report, head, &mut out)?;
        }
        Resolution::Agreed(heads) => {
            let _ = writeln!(
                out,
                "  resolution: AGREED ({} concurrent heads; all remain join obligations)",
                heads.len()
            );
            for head in heads {
                render_snapshot(report, head, &mut out)?;
            }
        }
        Resolution::Forked(heads) => {
            let _ = writeln!(
                out,
                "  resolution: FORKED ({} divergent heads; no outcome selected)",
                heads.len()
            );
            for head in heads {
                render_snapshot(report, head, &mut out)?;
            }
        }
        Resolution::Invalid(reason) => {
            let _ = writeln!(out, "  resolution: INVALID ({reason})");
        }
    }
    Ok(out)
}

fn render_snapshot(
    report: &DecisionDetail,
    snapshot: &ResolutionSnapshot,
    out: &mut String,
) -> Result<(), String> {
    let outcome = report
        .outcomes
        .iter()
        .find(|outcome| outcome.head == snapshot.id)
        .ok_or_else(|| format!("resolution head {:x} has no prepared outcome", snapshot.id))?;
    let _ = writeln!(out, "    head {}", fmt_id(snapshot.id));
    let _ = writeln!(
        out,
        "      result: {}",
        snapshot
            .result
            .map(fmt_result)
            .unwrap_or_else(|| "(none - prose only, no gate reads it)".to_owned())
    );
    let _ = writeln!(out, "      forced: {}", snapshot.forced);
    let _ = writeln!(
        out,
        "      finished: {}",
        format_interval(snapshot.finished_at)
    );
    let _ = writeln!(
        out,
        "      evidence: {}",
        if snapshot.evidence.is_empty() {
            "(none)".to_owned()
        } else {
            snapshot
                .evidence
                .iter()
                .map(|id| fmt_id(*id))
                .collect::<Vec<_>>()
                .join(", ")
        }
    );
    if !snapshot.predecessors.is_empty() {
        let _ = writeln!(
            out,
            "      supersedes: {}",
            snapshot
                .predecessors
                .iter()
                .map(|id| fmt_id(*id))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let _ = writeln!(out, "      outcome:");
    for line in outcome.outcome.lines() {
        let _ = writeln!(out, "        {line}");
    }
    Ok(())
}
