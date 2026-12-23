//! Pure-pile Posture faculty tools (`posture_list`, `posture_coverage`,
//! `posture_scans`, `posture_vocab_list`, `posture_vocab_add`,
//! `posture_vocab_release`) as a native Rust guest.
//!
//! Leaves host-git `posture_git`, file/container parser `posture_scan`, and
//! local-model `posture_exemplar`/`posture_semantic` on built-in Rust.
//!
//! Compiles `faculties/src/schemas/posture.rs` and
//! `faculties/src/schemas/decide.rs` directly via `#[path]` (zero mirrored
//! `unsafe as` pins, zero new `RustDepKit` crates) and preserves exact
//! open-world scan/sighting/legacy-finding/legacy-bridge projections, Decisions
//! benign-clearance semantics (both `RESULT_BENIGN` and legacy exact `"benign"`,
//! plus nonempty proposal context requirement for `UNSAFE_ATTRIBUTE_ID` and
//! fork/dispute fail-closed visibility), strict complete-read enforcement on
//! `posture_vocab_add`/`posture_vocab_release`, tolerant reads on
//! `posture_list`/`posture_coverage`/`posture_scans`/`posture_vocab_list`, and
//! byte-for-byte presentation parity with hosted `faculties::posture::mcp::Posture`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anybytes::View;
use erlkonig_guest::{Host, HostTexts};
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{entity, exists, find, pattern};
use triblespace::prelude::{
    blobencodings::UTF8String,
    inlineencodings::{Handle, NsTAIInterval},
    ExclusiveId, Fragment, Inline, TryFromInline,
};

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/posture.rs"]
mod posture_schema;

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/decide.rs"]
mod decisions_schema;

use decisions_schema::{
    decide as decide_attr, factor as factor_attr, resolution as resolution_attr,
    DEFAULT_SCOPE_ID as DECISIONS_SCOPE_ID, KIND_CON, KIND_DECISION, KIND_DECISION_GENESIS,
    KIND_PRO, KIND_RESOLUTION_SNAPSHOT, RESULT_BENIGN,
};
use posture_schema::{
    modality, posture, DEFAULT_POLICY_SCOPE_ID as POLICY_SCOPE_ID,
    DEFAULT_SCAN_SCOPE_ID as SCAN_SCOPE_ID, DOC_UNSUPPORTED, EXEMPLAR_PROTECTED, KIND_CHANNEL,
    KIND_DOCUMENT, KIND_FINDING, KIND_LEGACY_BRIDGE, KIND_OMISSION, KIND_POLICY_REVISION,
    KIND_SCAN, KIND_SIGHTING, KIND_TERM, OUTCOME_EXAMINED, OUTCOME_PARSE_FAILED, TERM_RELEASED,
};

type TextHandle = Inline<Handle<UTF8String>>;
type IntervalValue = Inline<NsTAIInterval>;

const LEGACY_BENIGN_OUTCOME: &str = "benign";

erlkonig_guest::export_faculty! {
    "erlkonig_posture_list" => list,
    "erlkonig_posture_coverage" => coverage,
    "erlkonig_posture_scans" => scans,
    "erlkonig_posture_vocab_list" => vocab_list,
    "erlkonig_posture_vocab_add" => vocab_add,
    "erlkonig_posture_vocab_release" => vocab_release,
}

fn sorted_ids(values: impl IntoIterator<Item = Id>) -> Vec<Id> {
    let mut values: Vec<Id> = values.into_iter().collect();
    values.sort_unstable();
    values.dedup();
    values
}

fn read_text(texts: &HostTexts<'_>, handle: TextHandle, what: &str) -> Result<String, String> {
    let view: View<str> = texts
        .get(handle)
        .map_err(|error| format!("read {what}: {error}"))?;
    Ok(view.to_string())
}

fn interval_key(interval: IntervalValue) -> Result<i128, String> {
    let (lower, _): (i128, i128) = interval
        .try_from_inline()
        .map_err(|error| format!("decode Posture timestamp interval: {error:?}"))?;
    Ok(lower)
}

fn point_interval(interval: IntervalValue, field: &str) -> Result<(), String> {
    let (lower, upper): (i128, i128) = interval
        .try_from_inline()
        .map_err(|error| format!("decode {field}: {error:?}"))?;
    if lower != upper {
        return Err(format!("{field} must be a point interval"));
    }
    Ok(())
}

fn canonical_channel(raw: &str) -> Result<String, String> {
    let channel = raw.trim().to_lowercase();
    if channel.is_empty() {
        return Err("channel name cannot be empty".to_owned());
    }
    Ok(channel)
}

fn canonical_term(raw: &str) -> Result<String, String> {
    let term = raw.trim().to_lowercase();
    if term.is_empty() {
        return Err("protected term cannot be empty".to_owned());
    }
    Ok(term)
}

fn parse_scan_id(raw: Option<&str>) -> Result<Option<Id>, String> {
    raw.map(|value| {
        Id::from_hex(value.trim()).ok_or_else(|| format!("invalid scan id '{value}'"))
    })
    .transpose()
}

fn required_string(host: &Host, name: &str) -> Result<String, String> {
    host.string(name)?
        .ok_or_else(|| format!("missing required argument `{name}`"))
}

// ---------------------------------------------------------------------------
// Decisions settlement reader (exact match with `faculties::decisions` + `posture`)
// ---------------------------------------------------------------------------

mod decisions {
    use super::{
        decide_attr, factor_attr, point_interval, read_text, resolution_attr, sorted_ids,
        IntervalValue, TextHandle, KIND_CON, KIND_DECISION, KIND_DECISION_GENESIS, KIND_PRO,
        KIND_RESOLUTION_SNAPSHOT,
    };
    use erlkonig_guest::HostTexts;
    use std::collections::{BTreeMap, BTreeSet};
    use triblespace::core::id::Id;
    use triblespace::core::metadata;
    use triblespace::core::query::TriblePattern;
    use triblespace::macros::{exists, find, pattern};

    #[derive(Clone, Copy, Eq, PartialEq)]
    enum FactorSide {
        Pro,
        Con,
    }

    impl FactorSide {
        fn kind(self) -> Id {
            match self {
                Self::Pro => KIND_PRO,
                Self::Con => KIND_CON,
            }
        }
    }

    pub struct DecisionGenesis {
        pub context: Option<TextHandle>,
        pub about: Option<Id>,
    }

    struct FactorRecord {
        decision: Id,
        side: FactorSide,
        created_at: IntervalValue,
    }

    pub struct ResolutionSnapshot {
        pub decision: Id,
        pub outcome: TextHandle,
        pub result: Option<Id>,
        pub forced: bool,
        pub evidence: Vec<Id>,
        pub predecessors: Vec<Id>,
        pub finished_at: IntervalValue,
    }

    pub enum Resolution {
        Missing,
        Unique(ResolutionSnapshot),
        Agreed(Vec<ResolutionSnapshot>),
        Forked,
        Invalid(String),
    }

    pub fn decision_anchors<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
        find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: &KIND_DECISION }])).collect()
    }

    fn decision_genesis<P: TriblePattern>(facts: &P, id: Id) -> Result<DecisionGenesis, String> {
        let (_decision, _title, _created_at) = find!(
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
            context: find!(
                value: TextHandle,
                pattern!(facts, [{ id @ metadata::description: ?value }])
            )
            .min(),
            about: find!(value: Id, pattern!(facts, [{ id @ decide_attr::about: ?value }])).min(),
        })
    }

    pub fn genesis_for_decision<P: TriblePattern>(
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
        let (side, _occ, decision, _text, created_at) = pro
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
            decision,
            side,
            created_at,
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
            let factor = validate_factor_semantics(facts, *evidence).map_err(|err| {
                format!("validate evidence {evidence:x} for resolution {id:x}: {err}")
            })?;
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
                    Ok(Resolution::Forked)
                }
            }
        }
    }

    pub fn resolution<P: TriblePattern>(facts: &P, decision_id: Id) -> Resolution {
        resolution_result(facts, decision_id).unwrap_or_else(Resolution::Invalid)
    }

    pub fn read_decision_text(texts: &HostTexts<'_>, handle: TextHandle) -> Result<String, String> {
        read_text(texts, handle, "Decisions text")
    }
}

// ---------------------------------------------------------------------------
// Posture domain queries & term registers
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FindingDecisionState {
    benign: bool,
    justified_benign: bool,
    disputed: bool,
}

struct Settled {
    ordinary: BTreeSet<Id>,
    justified: BTreeSet<Id>,
    disputed: BTreeSet<Id>,
    bridges: BTreeMap<Id, BTreeSet<Id>>,
}

impl Settled {
    fn hides(&self, modality_id: Id, finding: Id) -> bool {
        let settled = if modality_id == modality::UNSAFE_ATTRIBUTE_ID {
            &self.justified
        } else {
            &self.ordinary
        };
        let expanded: BTreeSet<Id> = std::iter::once(finding)
            .chain(
                self.bridges
                    .get(&finding)
                    .into_iter()
                    .flat_map(|legacy| legacy.iter().copied()),
            )
            .collect();
        !expanded.iter().any(|id| self.disputed.contains(id))
            && expanded.iter().any(|id| settled.contains(id))
    }
}

fn legacy_bridges<P: TriblePattern>(facts: &P) -> BTreeMap<Id, BTreeSet<Id>> {
    let mut bridges = BTreeMap::<Id, BTreeSet<Id>>::new();
    for (finding, legacy) in find!(
        (finding: Id, legacy: Id),
        pattern!(facts, [{
            _?bridge @
            metadata::tag: (&KIND_LEGACY_BRIDGE),
            posture::sighting_of: ?finding,
            posture::occurrence: ?legacy
        }])
    ) {
        bridges.entry(finding).or_default().insert(legacy);
    }
    bridges
}

fn settled_findings<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    bridges: BTreeMap<Id, BTreeSet<Id>>,
) -> Result<Settled, String> {
    let mut states = BTreeMap::<Id, FindingDecisionState>::new();
    for decision in decisions::decision_anchors(facts) {
        let genesis = decisions::genesis_for_decision(facts, decision)?
            .ok_or_else(|| format!("Decisions decision {decision:x} has no genesis"))?;
        let Some(about) = genesis.about else {
            continue;
        };
        let state = states.entry(about).or_default();
        let snapshot = match decisions::resolution(facts, decision) {
            decisions::Resolution::Missing => continue,
            decisions::Resolution::Unique(snapshot) => snapshot,
            decisions::Resolution::Agreed(snapshots) => snapshots
                .into_iter()
                .next()
                .ok_or_else(|| format!("Decisions decision {decision:x} has empty agreement"))?,
            decisions::Resolution::Forked => {
                state.disputed = true;
                continue;
            }
            decisions::Resolution::Invalid(error) => {
                return Err(format!("Decisions decision {decision:x} is invalid: {error}"));
            }
        };
        let benign = match snapshot.result {
            Some(result) => result == RESULT_BENIGN,
            None => decisions::read_decision_text(texts, snapshot.outcome)? == LEGACY_BENIGN_OUTCOME,
        };
        if benign {
            state.benign = true;
            if let Some(context) = genesis.context {
                if !decisions::read_decision_text(texts, context)?.trim().is_empty() {
                    state.justified_benign = true;
                }
            }
        } else {
            state.disputed = true;
        }
    }
    let ordinary = states
        .iter()
        .filter_map(|(finding, state)| (state.benign && !state.disputed).then_some(*finding))
        .collect();
    let disputed = states
        .iter()
        .filter_map(|(finding, state)| state.disputed.then_some(*finding))
        .collect();
    let justified = states
        .into_iter()
        .filter_map(|(finding, state)| {
            (state.justified_benign && !state.disputed).then_some(finding)
        })
        .collect();
    Ok(Settled {
        ordinary,
        justified,
        disputed,
        bridges,
    })
}

fn all_scan_ids<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    find!(
        scan: Id,
        pattern!(facts, [{ ?scan @ metadata::tag: (&KIND_SCAN) }])
    )
    .collect()
}

fn select_scan<P: TriblePattern>(facts: &P, requested: Option<&str>) -> Result<Option<Id>, String> {
    if let Some(scan) = parse_scan_id(requested)? {
        if !exists!(pattern!(facts, [{ (scan) @ metadata::tag: (&KIND_SCAN) }])) {
            return Err(format!(
                "scan {scan:x} is not present in the authorized scan collection"
            ));
        }
        return Ok(Some(scan));
    }
    let mut newest: Option<i128> = None;
    let mut tied = BTreeSet::new();
    for (scan, created_at) in find!(
        (scan: Id, created_at: IntervalValue),
        pattern!(facts, [{
            ?scan @ metadata::tag: (&KIND_SCAN), metadata::created_at: ?created_at
        }])
    ) {
        let key = interval_key(created_at)?;
        if newest.is_none_or(|current| key > current) {
            newest = Some(key);
            tied.clear();
        }
        if newest == Some(key) {
            tied.insert(scan);
        }
    }
    if tied.len() > 1 {
        return Err(format!(
            "{} scans share the newest timestamp; pass an explicit scan id",
            tied.len()
        ));
    }
    Ok(tied.into_iter().next())
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct TermState {
    id: Id,
    protected: bool,
    why: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct TermRegister {
    term: String,
    heads: Vec<TermState>,
}

impl TermRegister {
    fn protected(&self) -> bool {
        self.heads.iter().any(|head| head.protected)
    }

    fn divergent(&self) -> bool {
        self.heads.len() > 1
    }

    fn why(&self) -> String {
        let protected = self.protected();
        self.heads
            .iter()
            .filter(|head| head.protected == protected)
            .flat_map(|head| head.why.iter().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join("; ")
    }
}

fn dominated_entities<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    find!(
        target: Id,
        pattern!(facts, [{ _?source @ metadata::supersedes: ?target }])
    )
    .collect()
}

fn retired_by_policy<P: TriblePattern>(
    facts: &P,
    dominated: &BTreeSet<Id>,
    channel: Id,
) -> BTreeSet<Id> {
    let mut ever = BTreeSet::new();
    let mut current = BTreeSet::new();
    for (revision, member) in find!(
        (revision: Id, member: Id),
        pattern!(facts, [{
            ?revision @
            metadata::tag: (&KIND_POLICY_REVISION),
            posture::in_channel: (channel),
            posture::policy_member: ?member
        }])
    ) {
        ever.insert(member);
        if !dominated.contains(&revision) {
            current.insert(member);
        }
    }
    ever.difference(&current).copied().collect()
}

fn term_registers<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    channel: Id,
) -> Result<Vec<TermRegister>, String> {
    let dominated = dominated_entities(facts);
    let retired = retired_by_policy(facts, &dominated, channel);
    let mut registers: BTreeMap<String, Vec<TermState>> = BTreeMap::new();
    for (state, text) in find!(
        (state: Id, text: TextHandle),
        pattern!(facts, [{
            ?state @
            metadata::tag: (&KIND_TERM),
            posture::in_channel: (channel),
            posture::term: ?text
        }])
    ) {
        if dominated.contains(&state) || retired.contains(&state) {
            continue;
        }
        let roles: BTreeSet<Id> = find!(
            role: Id,
            pattern!(facts, [{ (state) @ posture::role: ?role }])
        )
        .collect();
        let protected = if roles.is_empty() || roles.contains(&EXEMPLAR_PROTECTED) {
            true
        } else if roles.contains(&TERM_RELEASED) {
            false
        } else {
            continue;
        };
        let mut why = find!(
            value: TextHandle,
            pattern!(facts, [{ (state) @ posture::why: ?value }])
        )
        .map(|handle| read_text(texts, handle, "term rationale"))
        .collect::<Result<Vec<_>, _>>()?;
        why.sort();
        why.dedup();
        registers
            .entry(read_text(texts, text, "term text")?)
            .or_default()
            .push(TermState {
                id: state,
                protected,
                why,
            });
    }
    Ok(registers
        .into_iter()
        .map(|(term, mut heads)| {
            heads.sort();
            heads.dedup();
            TermRegister { term, heads }
        })
        .collect())
}

fn append_channel(fragment: &mut Fragment, name: &str) -> Id {
    let name_h: TextHandle = fragment.put(name.to_owned());
    let channel = entity! {
        metadata::tag: KIND_CHANNEL,
        posture::channel_name: name_h,
    };
    let id = channel.root().expect("intrinsic channel has one root");
    *fragment += channel;
    id
}

fn channel_by_name<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    wanted: &str,
) -> Result<Option<Id>, String> {
    let mut matches = Vec::new();
    for (channel, name) in find!(
        (channel: Id, name: TextHandle),
        pattern!(facts, [{
            ?channel @ metadata::tag: (&KIND_CHANNEL), posture::channel_name: ?name
        }])
    ) {
        if read_text(texts, name, "channel name")? == wanted {
            matches.push(channel);
        }
    }
    matches.sort_unstable();
    matches.dedup();
    Ok(matches.into_iter().min())
}

fn term_state_fragment(
    channel: Id,
    term: &str,
    protected: bool,
    why: Option<&str>,
    heads: &[Id],
) -> (Fragment, Id) {
    let mut fragment = Fragment::empty();
    let term_handle: TextHandle = fragment.put(term.to_owned());
    let role = if protected {
        EXEMPLAR_PROTECTED
    } else {
        TERM_RELEASED
    };
    let state = entity! {
        metadata::tag: KIND_TERM,
        posture::in_channel: channel,
        posture::term: term_handle,
        posture::role: role,
        metadata::supersedes*: heads.to_vec(),
    };
    let id = state.root().expect("intrinsic term state has one root");
    fragment += state;
    if let Some(why) = why {
        let why_h: TextHandle = fragment.put(why.to_owned());
        fragment += entity! { ExclusiveId::force_ref(&id) @ posture::why: why_h };
    }
    (fragment, id)
}

// ---------------------------------------------------------------------------
// MCP tool entrypoints
// ---------------------------------------------------------------------------

fn list(host: &Host) -> Result<String, String> {
    host.only_arguments(&["scan", "examples", "include_resolved"])?;
    let scan_arg = host.string("scan")?;
    let want = parse_scan_id(scan_arg.as_deref())?;
    let examples_i64 = host.integer("examples")?.unwrap_or(3);
    if examples_i64 < 0 {
        return Err("argument `examples` must be non-negative".to_owned());
    }
    let examples = examples_i64 as usize;
    let include_resolved = host.flag("include_resolved")?.unwrap_or(false);

    if !host.role_present(SCAN_SCOPE_ID)? {
        return Err("workspace collection role posture_scans is unconfigured".to_owned());
    }
    if !host.role_present(DECISIONS_SCOPE_ID)? {
        return Err("workspace collection role decisions is unconfigured".to_owned());
    }
    let scan_facts = host.facts(SCAN_SCOPE_ID);
    let decide_facts = host.facts(DECISIONS_SCOPE_ID);
    let texts = host.texts();

    if let Some(scan) = want {
        if !all_scan_ids(&scan_facts).contains(&scan) {
            return Err(format!(
                "scan {scan:x} is not present in the authorized scan collection"
            ));
        }
    }
    let settled = settled_findings(&texts, &decide_facts, legacy_bridges(&scan_facts))?;

    let mut all_rows: Vec<(Id, Id, Id, TextHandle, TextHandle)> = find!(
        (scan: Id, finding: Id, evidence: TextHandle, value: TextHandle),
        pattern!(&scan_facts, [{
            ?scan @ posture::scan_sighting: _?sighting,
        }, {
            _?sighting @
            metadata::tag: (&KIND_SIGHTING),
            posture::sighting_of: ?finding,
            posture::evidence: ?evidence,
            posture::value: ?value
        }])
    )
    .map(|(scan, finding, evidence, value)| (scan, finding, finding, evidence, value))
    .collect();
    all_rows.extend(
        find!(
            (scan: Id, finding: Id, occurrence: Id, locator: TextHandle, value: TextHandle),
            pattern!(&scan_facts, [{
                ?scan @ posture::scan_finding: ?finding,
            }, {
                ?finding @
                metadata::tag: (&KIND_FINDING),
                posture::occurrence: ?occurrence,
                posture::locator: ?locator,
                posture::value: ?value
            }])
        )
        .map(|(scan, finding, occurrence, locator, value)| {
            (scan, occurrence, finding, locator, value)
        }),
    );

    let all_rows: Vec<(Id, Id, TextHandle, TextHandle, Id)> = all_rows
        .into_iter()
        .filter(|(scan, _, _, _, _)| want.is_none_or(|wanted| *scan == wanted))
        .map(|(scan, id, tagged, evidence, value)| {
            let modality_id = find!(
                tag: Id,
                pattern!(&scan_facts, [{ (tagged) @ metadata::tag: ?tag }])
            )
            .find(|tag| modality::is_known(*tag))
            .expect("a finding carries one known modality");
            (scan, id, evidence, value, modality_id)
        })
        .collect();

    let hidden = all_rows
        .iter()
        .filter(|(_, finding, _, _, modality_id)| settled.hides(*modality_id, *finding))
        .count();
    let rows: Vec<_> = all_rows
        .into_iter()
        .filter(|(_, finding, _, _, modality_id)| {
            include_resolved || !settled.hides(*modality_id, *finding)
        })
        .collect();

    let mut groups: BTreeMap<&str, Vec<(Id, TextHandle, TextHandle)>> = BTreeMap::new();
    for (_, finding, evidence, value, modality_id) in &rows {
        groups
            .entry(modality::name(*modality_id))
            .or_default()
            .push((*finding, *evidence, *value));
    }

    let mut out = String::new();
    if hidden > 0 && !include_resolved {
        writeln!(
            out,
            "{hidden} finding(s) hidden by a resolved Decisions decision with result \"benign\" — pass --all to include them"
        )
        .unwrap();
    }
    if groups.is_empty() {
        writeln!(
            out,
            "no findings{}",
            if want.is_some() { " for that scan" } else { "" }
        )
        .unwrap();
        writeln!(
            out,
            "(this is NOT a clean bill of health — see posture coverage)"
        )
        .unwrap();
    }
    for (name, items) in &groups {
        writeln!(out, "{name}  ({})", items.len()).unwrap();
        let shown = items.len().min(examples);
        for (id, evidence_h, value_h) in items.iter().take(examples) {
            let evidence = read_text(&texts, *evidence_h, "finding evidence")?;
            let value = read_text(&texts, *value_h, "finding value")?;
            let value: String = value.replace('\n', " ").chars().take(90).collect();
            writeln!(out, "  {id:x}  {evidence}  {value}").unwrap();
        }
        if items.len() > shown {
            writeln!(out, "  … {} more", items.len() - shown).unwrap();
        }
    }
    Ok(out)
}

fn coverage(host: &Host) -> Result<String, String> {
    host.only_arguments(&["scan"])?;
    let scan_arg = host.string("scan")?;
    let _ = parse_scan_id(scan_arg.as_deref())?;
    if !host.role_present(SCAN_SCOPE_ID)? {
        return Err("workspace collection role posture_scans is unconfigured".to_owned());
    }
    let scan_facts = host.facts(SCAN_SCOPE_ID);
    let texts = host.texts();
    let Some(scan) = select_scan(&scan_facts, scan_arg.as_deref())? else {
        return Ok("no scans recorded\n".to_owned());
    };
    let target_h = find!(
        value: TextHandle,
        pattern!(&scan_facts, [{ scan @ posture::target: ?value }])
    )
    .min()
    .ok_or_else(|| format!("scan {scan:x} carries no readable target"))?;
    let target = read_text(&texts, target_h, "scan target")?;
    let checked: BTreeSet<Id> = find!(
        modality_id: Id,
        pattern!(&scan_facts, [{ scan @ posture::checked: ?modality_id }])
    )
    .collect();
    let unchecked: BTreeSet<Id> = find!(
        modality_id: Id,
        pattern!(&scan_facts, [{ scan @ posture::unchecked: ?modality_id }])
    )
    .collect();
    let mut outcomes = BTreeMap::<Id, usize>::new();
    for outcome in find!(
        outcome: Id,
        pattern!(&scan_facts, [{
            scan @ posture::scan_document: _?document
        }, {
            _?document @ metadata::tag: KIND_DOCUMENT, posture::outcome: ?outcome
        }])
    ) {
        *outcomes.entry(outcome).or_default() += 1;
    }
    let omissions: Vec<(String, String)> = find!(
        (path: TextHandle, detail: TextHandle),
        pattern!(&scan_facts, [{
            scan @ posture::scan_omission: _?omission
        }, {
            _?omission @ metadata::tag: KIND_OMISSION, posture::path: ?path, posture::detail: ?detail
        }])
    )
    .map(|(path_h, detail_h)| {
        Ok((
            read_text(&texts, path_h, "omission path")?,
            read_text(&texts, detail_h, "omission detail")?,
        ))
    })
    .collect::<Result<Vec<_>, String>>()?;

    let mut out = String::new();
    writeln!(out, "scan {scan:x} over {target}\n").unwrap();
    writeln!(out, "checked:").unwrap();
    for id in &checked {
        writeln!(out, "  + {}", modality::name(*id)).unwrap();
    }
    writeln!(
        out,
        "\nNOT checked — silence here is not evidence of absence:"
    )
    .unwrap();
    for id in &unchecked {
        writeln!(out, "  - {}", modality::name(*id)).unwrap();
    }
    writeln!(
        out,
        "\nfiles: {} examined, {} unsupported, {} parse-failed",
        outcomes.get(&OUTCOME_EXAMINED).copied().unwrap_or(0),
        outcomes.get(&DOC_UNSUPPORTED).copied().unwrap_or(0),
        outcomes.get(&OUTCOME_PARSE_FAILED).copied().unwrap_or(0),
    )
    .unwrap();
    if !omissions.is_empty() {
        writeln!(out, "\npersisted traversal omissions:").unwrap();
        for (path, detail) in &omissions {
            writeln!(out, "  - {path} ({detail})").unwrap();
        }
    }
    Ok(out)
}

fn scans(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    if !host.role_present(SCAN_SCOPE_ID)? {
        return Err("workspace collection role posture_scans is unconfigured".to_owned());
    }
    let scan_facts = host.facts(SCAN_SCOPE_ID);
    let texts = host.texts();
    let mut rows = Vec::new();
    for (scan, target_h, created_at) in find!(
        (scan: Id, target: TextHandle, created_at: IntervalValue),
        pattern!(&scan_facts, [{
            ?scan @
            metadata::tag: (&KIND_SCAN),
            posture::target: ?target,
            metadata::created_at: ?created_at
        }])
    ) {
        let findings = find!(
            sighting: Id,
            pattern!(&scan_facts, [{
                (scan) @ posture::scan_sighting: ?sighting,
            }, {
                ?sighting @ metadata::tag: (&KIND_SIGHTING)
            }])
        )
        .count()
            + find!(
                finding: Id,
                pattern!(&scan_facts, [{
                    (scan) @ posture::scan_finding: ?finding,
                }, {
                    ?finding @ metadata::tag: (&KIND_FINDING)
                }])
            )
            .count();
        rows.push((
            interval_key(created_at)?,
            scan,
            findings,
            read_text(&texts, target_h, "scan target")?,
        ));
    }
    rows.sort_by(|left, right| right.cmp(left));

    let mut out = String::new();
    if rows.is_empty() {
        writeln!(out, "no scans recorded").unwrap();
    }
    for (_, id, findings, target) in &rows {
        writeln!(out, "{id:x}  {findings:>5} findings  {target}").unwrap();
    }
    Ok(out)
}

fn vocab_list(host: &Host) -> Result<String, String> {
    host.only_arguments(&["channel"])?;
    let channel_arg = host.string("channel")?;
    let wanted = channel_arg
        .as_deref()
        .map(canonical_channel)
        .transpose()?;
    if !host.role_present(POLICY_SCOPE_ID)? {
        return Err("workspace collection role posture_policy is unconfigured".to_owned());
    }
    let policy_facts = host.facts(POLICY_SCOPE_ID);
    let texts = host.texts();

    let mut channels = Vec::new();
    for (id, handle) in find!(
        (channel: Id, name: TextHandle),
        pattern!(&policy_facts, [{
            ?channel @ metadata::tag: (&KIND_CHANNEL), posture::channel_name: ?name
        }])
    ) {
        let expected = entity! {
            metadata::tag: KIND_CHANNEL,
            posture::channel_name: handle,
        }
        .root()
        .expect("canonical channel has one root");
        if id != expected {
            continue;
        }
        channels.push((read_text(&texts, handle, "channel name")?, id));
    }
    channels.sort();
    channels.dedup();

    let filtered: Vec<(String, Vec<TermRegister>)> = channels
        .into_iter()
        .filter(|(name, _)| wanted.as_ref().is_none_or(|w| w == name))
        .map(|(name, id)| Ok((name, term_registers(&texts, &policy_facts, id)?)))
        .collect::<Result<Vec<_>, String>>()?;

    let mut out = String::new();
    if filtered.is_empty() {
        writeln!(
            out,
            "no channels defined (add one with posture vocab add <term> --channel <name>)"
        )
        .unwrap();
    }
    let mut divergent = 0usize;
    let entry = |register: &TermRegister| {
        let why = register.why();
        if why.is_empty() {
            format!("  {}", register.term)
        } else {
            format!("  {}  — {why}", register.term)
        }
    };
    for (name, terms) in &filtered {
        let (protected, released): (Vec<_>, Vec<_>) =
            terms.iter().partition(|register| register.protected());
        writeln!(out, "{name}  ({} protected term(s))", protected.len()).unwrap();
        for register in &protected {
            writeln!(out, "{}", entry(register)).unwrap();
        }
        if !released.is_empty() {
            writeln!(
                out,
                "{name}  released ({} term(s), not checked)",
                released.len()
            )
            .unwrap();
            for register in &released {
                writeln!(out, "{}", entry(register)).unwrap();
            }
        }
        for register in terms.iter().filter(|r| r.divergent()) {
            divergent += 1;
            writeln!(
                out,
                "!! {name}: {:?} has {} register heads; the register is a chain, so this is a bug or pre-register data. Counted as {}.",
                register.term,
                register.heads.len(),
                if register.protected() { "protected" } else { "released" }
            )
            .unwrap();
            for head in &register.heads {
                writeln!(
                    out,
                    "     {:x}  {}  {}",
                    head.id,
                    if head.protected { "protected" } else { "released" },
                    head.why.join("; ")
                )
                .unwrap();
            }
        }
    }
    if divergent > 0 {
        return Err(format!(
            "{out}{divergent} term register(s) have several heads; one vocab add or vocab release supersedes them all"
        ));
    }
    Ok(out)
}

fn write_term_state(host: &Host, protected: bool) -> Result<String, String> {
    host.only_arguments(&["term", "channel", "why"])?;
    let term_arg = required_string(host, "term")?;
    let channel_arg = required_string(host, "channel")?;
    let why_arg = host.string("why")?;

    let term_text = canonical_term(&term_arg)?;
    let channel_name = canonical_channel(&channel_arg)?;
    let why_text = why_arg
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());

    if !host.role_present(POLICY_SCOPE_ID)? {
        return Err("workspace collection role posture_policy is unconfigured".to_owned());
    }
    host.require_complete(POLICY_SCOPE_ID)?;

    let policy_facts = host.facts(POLICY_SCOPE_ID);
    let texts = host.texts();

    let mut fragment = Fragment::empty();
    let channel_id = append_channel(&mut fragment, &channel_name);
    if let Some(existing) = channel_by_name(&texts, &policy_facts, &channel_name)? {
        if existing != channel_id {
            return Err("canonical channel identity disagrees with stored channel".to_owned());
        }
    }
    let heads = term_registers(&texts, &policy_facts, channel_id)?
        .into_iter()
        .find(|register| register.term == term_text)
        .map(|register| register.heads)
        .unwrap_or_default();
    if !protected && heads.is_empty() {
        return Err(format!(
            "{term_text:?} has never been protected on channel {channel_name:?}; nothing to release"
        ));
    }

    let verb = if protected { "protecting" } else { "released" };
    if let [head] = heads.as_slice() {
        if head.protected == protected {
            return Ok(format!(
                "already {verb} {term_text:?} on channel {channel_name:?}; nothing written\n"
            ));
        }
    }

    let head_ids: Vec<Id> = heads.iter().map(|head| head.id).collect();
    let (state, state_id) =
        term_state_fragment(channel_id, &term_text, protected, why_text, &head_ids);
    fragment += state;
    host.stage_fragment(POLICY_SCOPE_ID, &fragment)?;
    Ok(format!(
        "{verb} {term_text:?} on channel {channel_name:?}  (state {state_id:x}, superseding {})\n",
        head_ids.len()
    ))
}

fn vocab_add(host: &Host) -> Result<String, String> {
    write_term_state(host, true)
}

fn vocab_release(host: &Host) -> Result<String, String> {
    write_term_state(host, false)
}
