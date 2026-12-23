//! Malleable, demand-driven Avalanche view faculty tools (`rules_view_seed`,
//! `rules_view_list`, `rules_view_show`, `rules_view_publish`, `rules_view_run`)
//! as a native Rust guest.
//!
//! Leaves host-clock/spawn `rules_idle_*`, `rules_peer_silence_*`, and
//! `chrono-tz` `rules_schedule_*` on built-in Rust.
//!
//! Compiles `faculties/src/schemas/{rules,decide,habit,quota}.rs` directly via
//! `#[path]` (zero mirrored `unsafe as` pins, zero new `RustDepKit` crates,
//! zero `host_abi.rs` changes) and preserves exact hosted semantics:
//! - built-in `quota-summary` and `habit-due` seed views using host `fresh_id`,
//! - FKMP weak-acyclicity static termination gating (`WeaklyAcyclic` only;
//!   refuses `PotentialAvalanche` and `DynamicProgram`),
//! - `rules_view_list` register head resolution and non-fatal missing-blob
//!   `<unnamed>` fallback via `OP_TRY_GET_BLOB`,
//! - `rules_view_show` exact editable `.rules` source projection with standard
//!   alias header,
//! - `rules_view_run` ephemeral in-memory `reactive::Environment` evaluation
//!   writing zero pile bytes, with snapshot seeds (`latest_quota`,
//!   `active_habits`, `open_decisions`) extending explicit `targets`, explicit
//!   `collection` overriding the seed default, named collections plus raw
//!   32-hex scope IDs, same-root `rules` + `readings` snapshots, and exact
//!   Unix-seconds-to-TAI leap-second conversion for `as_of`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use erlkonig_guest::{Host, HostFacts};
use triblespace::core::id::Id;
use triblespace::core::inline::encodings::{
    f64::F64,
    genid::GenId,
    time::{Lower, NsDuration, NsTAIInterval},
    UnknownInline,
};
use triblespace::core::inline::Encodes;
use triblespace::core::metadata;
use triblespace::core::query::register::{resolve, ObservationOrder};
use triblespace::core::query::TriblePattern;
use triblespace::core::reactive::analysis::{analyze, TerminationVerdict};
use triblespace::core::reactive::{schema as r, text, Environment, Progress};
use triblespace::macros::{entity, find, id_hex, pattern};
use triblespace::prelude::{
    blobencodings::UTF8String,
    inlineencodings::Handle,
    and, ExclusiveId, Fragment, Inline, IntoInline, Trible, TribleSet, TryFromInline,
};

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/rules.rs"]
mod rules_schema;

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/decide.rs"]
mod decide_schema;

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/habit.rs"]
mod habit_schema;

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/quota.rs"]
mod quota_schema;

use decide_schema::{
    decide, DEFAULT_SCOPE_ID as DECISIONS_SCOPE_ID, KIND_DECISION, KIND_RESOLUTION_SNAPSHOT,
};
use habit_schema::{
    attrs as habit_attrs, Condition as HabitCondition, DEFAULT_SCOPE_ID as HABITS_SCOPE_ID,
    KIND_DONE_ID, KIND_HABIT_ID, KIND_STATE_ID, STATE_PAUSED,
};
use quota_schema::{
    quota, DEFAULT_SCOPE_ID as QUOTA_SCOPE_ID, KIND_QUOTA_OBSERVATION,
};
use rules_schema::{
    view::{self, DUE_COOLING, DUE_NOW, KIND_VIEW_REVISION, PACE_OVER, PACE_UNDER},
    DEFAULT_SCOPE_ID as RULES_SCOPE_ID,
};

const GOALS_SCOPE_ID: Id = id_hex!("B9566CF892C55CCB0E58411E1B18CD7F");
const KNOWLEDGE_SCOPE_ID: Id = id_hex!("5E2E291C8CD660400D807E916EDEAF1D");
const CODE_SCOPE_ID: Id = id_hex!("EB416080F8F2C34CA05598C4FCBA3535");
const PAPER_REVIEW_SCOPE_ID: Id = id_hex!("BAB6C9745226AC247B226976C53EA03A");

type TextHandle = Inline<Handle<UTF8String>>;
type IntervalValue = Inline<NsTAIInterval>;

const SECS_PER_DAY: i128 = 86_400;
const NANOS_PER_SECOND: i128 = 1_000_000_000;
const UNIX_DAYS_1900_01_01: i128 = -25_567;
const SIGN_BIT: u128 = 1u128 << 127;

/// IERS UTC -> TAI integer leap-second transitions since 1972-01-01.
const LEAP_SECONDS: &[(i32, u8, u8, i128)] = &[
    (1972, 1, 1, 10),
    (1972, 7, 1, 11),
    (1973, 1, 1, 12),
    (1974, 1, 1, 13),
    (1975, 1, 1, 14),
    (1976, 1, 1, 15),
    (1977, 1, 1, 16),
    (1978, 1, 1, 17),
    (1979, 1, 1, 18),
    (1980, 1, 1, 19),
    (1981, 7, 1, 20),
    (1982, 7, 1, 21),
    (1983, 7, 1, 22),
    (1985, 7, 1, 23),
    (1988, 1, 1, 24),
    (1990, 1, 1, 25),
    (1991, 1, 1, 26),
    (1992, 7, 1, 27),
    (1993, 7, 1, 28),
    (1994, 7, 1, 29),
    (1996, 1, 1, 30),
    (1997, 7, 1, 31),
    (1999, 1, 1, 32),
    (2006, 1, 1, 33),
    (2009, 1, 1, 34),
    (2012, 7, 1, 35),
    (2015, 7, 1, 36),
    (2017, 1, 1, 37),
];

erlkonig_guest::export_faculty! {
    "erlkonig_rules_view_seed" => rules_view_seed,
    "erlkonig_rules_view_list" => rules_view_list,
    "erlkonig_rules_view_show" => rules_view_show,
    "erlkonig_rules_view_publish" => rules_view_publish,
    "erlkonig_rules_view_run" => rules_view_run,
}

fn days_from_civil_unix(year: i32, month: u8, day: u8) -> i128 {
    let y = i128::from(year) - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i128::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i128::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn i128_to_ordered_be(v: i128) -> [u8; 16] {
    ((v as u128) ^ SIGN_BIT).to_be_bytes()
}

fn unix_to_tai_ns(seconds: i64) -> i128 {
    let unix_secs = i128::from(seconds);
    let mut offset = 0i128;
    for &(ly, lm, ld, secs) in LEAP_SECONDS {
        let trans_unix = days_from_civil_unix(ly, lm, ld) * SECS_PER_DAY;
        if unix_secs >= trans_unix {
            offset = secs;
        } else {
            break;
        }
    }
    (unix_secs - UNIX_DAYS_1900_01_01 * SECS_PER_DAY + offset) * NANOS_PER_SECOND
}

fn tai_point(tai_ns: i128) -> IntervalValue {
    let be = i128_to_ordered_be(tai_ns);
    let mut raw = [0u8; 32];
    raw[0..16].copy_from_slice(&be);
    raw[16..32].copy_from_slice(&be);
    Inline::new(raw)
}

fn unix_point(seconds: i64) -> IntervalValue {
    tai_point(unix_to_tai_ns(seconds))
}

fn point_from_interval(interval: IntervalValue) -> Result<IntervalValue, String> {
    let (lower, _) = <(i128, i128)>::try_from_inline(&interval)
        .map_err(|e| format!("invalid host clock interval: {e:?}"))?;
    Ok(tai_point(lower))
}

fn parse_id(label: &str, raw: &str) -> Result<Id, String> {
    Id::from_hex(raw.trim()).ok_or_else(|| format!("invalid 32-hex {label} id {raw:?}"))
}

fn resolve_collection_scope(spec: &str) -> Result<Id, String> {
    let trimmed = spec.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "quota" => Ok(QUOTA_SCOPE_ID),
        "goals" | "compass" => Ok(GOALS_SCOPE_ID),
        "habits" | "habit" => Ok(HABITS_SCOPE_ID),
        "decisions" | "decide" => Ok(DECISIONS_SCOPE_ID),
        "knowledge" | "wiki" => Ok(KNOWLEDGE_SCOPE_ID),
        "rules" => Ok(RULES_SCOPE_ID),
        "code" => Ok(CODE_SCOPE_ID),
        "paper_review" | "paper-review" => Ok(PAPER_REVIEW_SCOPE_ID),
        _ => Id::from_hex(trimmed).ok_or_else(|| {
            format!(
                "unknown collection {spec:?}; expected quota, goals, habits, decisions, knowledge, rules, code, paper_review, or a 32-hex scope ID"
            )
        }),
    }
}

fn try_get_utf8(host: &Host, handle: TextHandle) -> Result<Option<String>, String> {
    match host.texts().try_get_raw(handle.raw) {
        Ok(Some(bytes)) => Ok(String::from_utf8(bytes.as_ref().to_vec()).ok()),
        Ok(None) => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

fn standard_view_aliases() -> Vec<(&'static str, Id)> {
    vec![
        ("demand_target", view::demand_target.id()),
        ("demand_as_of", view::demand_as_of.id()),
        ("answers", view::answers.id()),
        ("elapsed_percent", view::elapsed_percent.id()),
        ("pace_delta", view::pace_delta.id()),
        ("pace_state", view::pace_state.id()),
        ("PACE_UNDER", PACE_UNDER),
        ("PACE_OVER", PACE_OVER),
        ("snapshot_last_done", view::snapshot_last_done.id()),
        ("snapshot_cooldown", view::snapshot_cooldown.id()),
        ("elapsed_duration", view::elapsed_duration.id()),
        ("due_state", view::due_state.id()),
        ("DUE_NOW", DUE_NOW),
        ("DUE_COOLING", DUE_COOLING),
        ("quota_provider", quota::provider.id()),
        ("quota_window", quota::window.id()),
        ("quota_used_percent", quota::used_percent.id()),
        ("quota_resets_at", quota::resets_at.id()),
        ("created_at", metadata::created_at.id()),
    ]
}

fn prepend_standard_aliases(source: &str) -> String {
    let mut out = String::new();
    for (name, id) in standard_view_aliases() {
        let decl = format!("alias {name} =");
        if !source.contains(&decl) {
            let _ = writeln!(out, "alias {name} = id\"{id:x}\";");
        }
    }
    out.push_str(source);
    out
}

fn fresh_ids<const N: usize>(host: &Host) -> Result<[Id; N], String> {
    let mut out = [RULES_SCOPE_ID; N];
    for slot in &mut out {
        *slot = host.fresh_id()?;
    }
    Ok(out)
}

fn quota_summary_v1_source(host: &Host) -> Result<String, String> {
    let [rev, c0, c1, c2, c3, t_dem, t_obs, t_used, t_ans] = fresh_ids::<9>(host)?;
    Ok(format!(
        r#"// quota-summary v1: reports used_percent for a demanded Quota observation.
alias rev_summary = id"{rev:x}";
alias c0 = id"{c0:x}";
alias c1 = id"{c1:x}";
alias c2 = id"{c2:x}";
alias c3 = id"{c3:x}";
alias t_dem = id"{t_dem:x}";
alias t_obs = id"{t_obs:x}";
alias t_used = id"{t_used:x}";
alias t_ans = id"{t_ans:x}";

rule @rev_summary {{
  operation POSITIVE;
  matches @c0 (?t_dem @demand_target ?t_obs);
  matches @c1 (?t_obs @quota_used_percent ?t_used);
  core @c2 (?t_ans @answers ?t_dem);
  emits @c3 (?t_ans @quota_used_percent ?t_used);
}}
"#
    ))
}

fn habit_due_v1_source(host: &Host) -> Result<String, String> {
    let [r_elapsed, r_due, r_cooling] = fresh_ids::<3>(host)?;
    let c = fresh_ids::<16>(host)?;
    let t = fresh_ids::<10>(host)?;
    Ok(format!(
        r#"// habit-due v1: computes elapsed since last completion and classifies DUE_NOW vs DUE_COOLING.
alias r_elapsed = id"{r_elapsed:x}";
alias r_due = id"{r_due:x}";
alias r_cooling = id"{r_cooling:x}";
alias c0 = id"{c0:x}"; alias c1 = id"{c1:x}"; alias c2 = id"{c2:x}"; alias c3 = id"{c3:x}";
alias c4 = id"{c4:x}"; alias c5 = id"{c5:x}"; alias c6 = id"{c6:x}"; alias c7 = id"{c7:x}";
alias c8 = id"{c8:x}"; alias c9 = id"{c9:x}"; alias c10 = id"{c10:x}"; alias c11 = id"{c11:x}";
alias c12 = id"{c12:x}"; alias c13 = id"{c13:x}"; alias c14 = id"{c14:x}"; alias c15 = id"{c15:x}";
alias t_dem = id"{t0:x}"; alias t_hab = id"{t1:x}"; alias t_now = id"{t2:x}";
alias t_done = id"{t3:x}"; alias t_cool = id"{t4:x}"; alias t_elapsed = id"{t5:x}";
alias t_ans = id"{t6:x}"; alias t_due = id"{t7:x}"; alias t_cool_tag = id"{t8:x}";

rule @r_elapsed {{
  operation POSITIVE;
  matches @c0 (?t_dem @demand_target ?t_hab);
  matches @c1 (?t_dem @demand_as_of ?t_now);
  matches @c2 (?t_hab @snapshot_last_done ?t_done);
  matches @c3 (?t_hab @snapshot_cooldown ?t_cool);
  compute @c4 NS_TAI_DIFF(?t_now, ?t_done) -> ?t_elapsed;
  core @c5 (?t_ans @answers ?t_dem);
  emits @c6 (?t_ans @elapsed_duration ?t_elapsed);
  emits @c7 (?t_ans @snapshot_cooldown ?t_cool);
}}

rule @r_due {{
  operation POSITIVE;
  matches @c8 (?t_ans @elapsed_duration ?t_elapsed);
  matches @c9 (?t_ans @snapshot_cooldown ?t_cool);
  literal ?t_due genid(@DUE_NOW);
  constraint @c10 NS_DURATION_LE(?t_cool, ?t_elapsed);
  emits @c11 (?t_ans @due_state ?t_due);
}}

rule @r_cooling {{
  operation POSITIVE;
  matches @c12 (?t_ans @elapsed_duration ?t_elapsed);
  matches @c13 (?t_ans @snapshot_cooldown ?t_cool);
  literal ?t_cool_tag genid(@DUE_COOLING);
  constraint @c14 NS_DURATION_LT(?t_elapsed, ?t_cool);
  emits @c15 (?t_ans @due_state ?t_cool_tag);
}}
"#,
        c0 = c[0],
        c1 = c[1],
        c2 = c[2],
        c3 = c[3],
        c4 = c[4],
        c5 = c[5],
        c6 = c[6],
        c7 = c[7],
        c8 = c[8],
        c9 = c[9],
        c10 = c[10],
        c11 = c[11],
        c12 = c[12],
        c13 = c[13],
        c14 = c[14],
        c15 = c[15],
        t0 = t[0],
        t1 = t[1],
        t2 = t[2],
        t3 = t[3],
        t4 = t[4],
        t5 = t[5],
        t6 = t[6],
        t7 = t[7],
        t8 = t[8],
    ))
}

struct CompiledView {
    view_revision: Id,
    rule_revisions: Vec<Id>,
    fragment: Fragment,
}

fn compile_view_revision(
    name: &str,
    source: &str,
    supersedes: Option<Id>,
) -> Result<CompiledView, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("view name must not be empty".to_owned());
    }
    let full = prepend_standard_aliases(source);
    let parsed = text::parse(anybytes::Bytes::from(full.into_bytes()))
        .map_err(|e| format!("parse view rules: {e}"))?;

    let rule_revisions: Vec<Id> = find!(
        rev: Id,
        parsed
            .facts()
            .pattern::<GenId>(rev, r::operation.id().to_inline(), r::POSITIVE.to_inline())
    )
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect();
    if rule_revisions.is_empty() {
        return Err("view source defines no POSITIVE rule revisions".to_owned());
    }
    let analysis = analyze(parsed.facts(), rule_revisions.iter().copied())
        .map_err(|e| format!("analyze view rules: {e:?}"))?;
    match &analysis.termination {
        TerminationVerdict::WeaklyAcyclic { .. } => {}
        TerminationVerdict::PotentialAvalanche { construct_cycles } => {
            return Err(format!(
                "refusing malleable view {trimmed:?}: FKMP analysis found {} cyclic Construct SCC(s) (PotentialAvalanche)",
                construct_cycles.len()
            ));
        }
        TerminationVerdict::DynamicProgram {
            program_writing_rules,
        } => {
            return Err(format!(
                "refusing malleable view {trimmed:?}: {} rule(s) write reactive::schema vocabulary (DynamicProgram)",
                program_writing_rules.len()
            ));
        }
    }

    let mut fragment = parsed;
    let name_handle = fragment.put::<UTF8String, _>(trimmed.to_owned());
    let view_entity = entity! {
        metadata::tag: &KIND_VIEW_REVISION,
        metadata::name: name_handle,
        view::view_rule*: rule_revisions.iter().copied(),
        metadata::supersedes?: supersedes,
    };
    let view_revision = view_entity
        .root()
        .expect("malleable view revision has one intrinsic root");
    fragment += view_entity;

    Ok(CompiledView {
        view_revision,
        rule_revisions,
        fragment,
    })
}

fn view_rule_subgraph_from_host(
    rules_facts: &HostFacts<'_>,
    view_revision: Id,
) -> Result<(Vec<Id>, TribleSet), String> {
    let rule_revisions: Vec<Id> = find!(
        r_id: Id,
        rules_facts.pattern::<GenId>(
            view_revision.to_inline(),
            view::view_rule.id().to_inline(),
            r_id
        )
    )
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect();
    if rule_revisions.is_empty() {
        return Err(format!(
            "view revision {view_revision:x} has no linked view_rule revisions"
        ));
    }

    let mut sub = TribleSet::new();
    let mut terms = BTreeSet::new();
    let mut children = BTreeSet::new();
    let rev_links = [
        r::matches.id(),
        r::core.id(),
        r::emits.id(),
        r::constraints.id(),
        r::computes.id(),
    ];
    let term_attrs = [
        r::subject.id(),
        r::object.id(),
        r::container.id(),
        r::needle.id(),
        r::left.id(),
        r::right.id(),
        r::output.id(),
    ];

    for &rev in &rule_revisions {
        for (a, v) in find!(
            (a: Id, v: Inline<UnknownInline>),
            rules_facts.pattern(rev.to_inline(), a, v)
        ) {
            sub.insert(&Trible::new(&ExclusiveId::force_ref(&rev), &a, &v));
            if rev_links.contains(&a) {
                if let Ok(child) = Id::try_from_inline(&Inline::<GenId>::new(v.raw)) {
                    children.insert(child);
                }
            }
        }
    }
    for &child in &children {
        for (a, v) in find!(
            (a: Id, v: Inline<UnknownInline>),
            rules_facts.pattern(child.to_inline(), a, v)
        ) {
            sub.insert(&Trible::new(&ExclusiveId::force_ref(&child), &a, &v));
            if term_attrs.contains(&a) {
                if let Ok(term) = Id::try_from_inline(&Inline::<GenId>::new(v.raw)) {
                    terms.insert(term);
                }
            }
        }
    }
    for &term in &terms {
        let lit_attr = r::literal.id();
        for v in find!(
            v: Inline<UnknownInline>,
            rules_facts.pattern(term.to_inline(), lit_attr.to_inline(), v)
        ) {
            sub.insert(&Trible::new(&ExclusiveId::force_ref(&term), &lit_attr, &v));
        }
    }
    Ok((rule_revisions, sub))
}

fn collect_role_facts(facts: &HostFacts<'_>) -> TribleSet {
    let mut set = TribleSet::new();
    for (e, a, v) in find!(
        (e: Id, a: Id, v: Inline<UnknownInline>),
        facts.pattern(e, a, v)
    ) {
        set.insert(&Trible::new(&ExclusiveId::force_ref(&e), &a, &v));
    }
    set
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SnapshotSeed {
    LatestQuota,
    ActiveHabits,
    OpenDecisions,
}

impl SnapshotSeed {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "latest_quota" | "latest-quota" => Ok(Self::LatestQuota),
            "active_habits" | "active-habits" => Ok(Self::ActiveHabits),
            "open_decisions" | "open-decisions" => Ok(Self::OpenDecisions),
            other => Err(format!(
                "unknown snapshot seed {other:?}; expected latest_quota, active_habits, or open_decisions"
            )),
        }
    }

    fn default_collection(self) -> &'static str {
        match self {
            Self::LatestQuota => "quota",
            Self::ActiveHabits => "habits",
            Self::OpenDecisions => "decisions",
        }
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct QuotaGroupKey {
    provider: Id,
    account: TextHandle,
    window: i128,
    bucket: Option<TextHandle>,
}

struct SeededSnapshot {
    targets: Vec<Id>,
    extra_facts: TribleSet,
}

fn seed_snapshot_demands(
    seed: SnapshotSeed,
    readings_facts: &TribleSet,
    host: &Host,
) -> Result<SeededSnapshot, String> {
    match seed {
        SnapshotSeed::LatestQuota => {
            let mut latest: BTreeMap<QuotaGroupKey, (i128, Id)> = BTreeMap::new();
            for (event, provider, account, window, observed) in find!(
                (event: Id, provider: Id, account: TextHandle, window: i128, observed: Lower),
                pattern!(readings_facts, [{ ?event @
                    metadata::tag: &KIND_QUOTA_OBSERVATION,
                    quota::provider: ?provider,
                    quota::account: ?account,
                    quota::window: ?window,
                    metadata::created_at: ?observed,
                }])
            ) {
                let mut buckets = find!(
                    bucket: TextHandle,
                    pattern!(readings_facts, [{ event @ quota::bucket: ?bucket }])
                )
                .map(Some)
                .peekable();
                let unbucketed = buckets.peek().is_none().then_some(None);
                for bucket in buckets.chain(unbucketed) {
                    let key = QuotaGroupKey {
                        provider,
                        account,
                        window,
                        bucket,
                    };
                    latest
                        .entry(key)
                        .and_modify(|best| {
                            if (observed.0, event) > *best {
                                *best = (observed.0, event);
                            }
                        })
                        .or_insert((observed.0, event));
                }
            }
            let targets = latest.into_values().map(|(_, id)| id).collect();
            Ok(SeededSnapshot {
                targets,
                extra_facts: TribleSet::new(),
            })
        }
        SnapshotSeed::ActiveHabits => {
            let habits: BTreeSet<Id> = find!(
                h: Id,
                readings_facts.pattern::<GenId>(
                    h,
                    metadata::tag.id().to_inline(),
                    KIND_HABIT_ID.to_inline()
                )
            )
            .collect();
            let order = ObservationOrder::new(readings_facts, metadata::supersedes.id());
            let mut targets = Vec::new();
            let mut extra_facts = TribleSet::new();
            let epoch_zero = unix_point(0);

            for habit in habits {
                let state_events: Vec<Id> = find!(
                    s: Id,
                    and!(
                        readings_facts.pattern::<GenId>(
                            s,
                            metadata::tag.id().to_inline(),
                            KIND_STATE_ID.to_inline()
                        ),
                        readings_facts.pattern::<GenId>(
                            s,
                            habit_attrs::of.id().to_inline(),
                            habit.to_inline()
                        )
                    )
                )
                .collect();
                let state_heads = resolve(&order, state_events);
                let mut is_paused = false;
                for head in state_heads {
                    for h in find!(
                        h: TextHandle,
                        readings_facts.pattern(
                            head.to_inline(),
                            habit_attrs::state.id().to_inline(),
                            h
                        )
                    ) {
                        if let Some(s) = try_get_utf8(host, h)? {
                            if s == STATE_PAUSED {
                                is_paused = true;
                                break;
                            }
                        }
                    }
                    if is_paused {
                        break;
                    }
                }
                if is_paused {
                    continue;
                }
                let mut cooldown_secs = None;
                for h in find!(
                    h: TextHandle,
                    readings_facts.pattern(
                        habit.to_inline(),
                        habit_attrs::condition.id().to_inline(),
                        h
                    )
                ) {
                    if let Some(s) = try_get_utf8(host, h)? {
                        if let Ok(cond) = HabitCondition::parse(&s) {
                            cooldown_secs = Some(cond.cooldown_secs);
                            break;
                        }
                    }
                }
                let Some(cooldown_secs) = cooldown_secs else {
                    continue;
                };
                let last_done = find!(
                    (done: Id, at: Lower),
                    and!(
                        readings_facts.pattern::<GenId>(
                            done,
                            metadata::tag.id().to_inline(),
                            KIND_DONE_ID.to_inline()
                        ),
                        readings_facts.pattern::<GenId>(
                            done,
                            habit_attrs::of.id().to_inline(),
                            habit.to_inline()
                        ),
                        readings_facts.pattern(done, metadata::created_at.id().to_inline(), at)
                    )
                )
                .map(|(_, at)| at.0)
                .max();
                let last_done_val = match last_done {
                    Some(ns) => {
                        let enc = NsDuration::encode(ns).raw;
                        let mut raw = [0u8; 32];
                        raw[0..16].copy_from_slice(&enc[0..16]);
                        raw[16..32].copy_from_slice(&enc[0..16]);
                        Inline::new(raw)
                    }
                    None => epoch_zero,
                };
                let cooldown_ns = i128::from(cooldown_secs) * NANOS_PER_SECOND;
                extra_facts += entity! { ExclusiveId::force_ref(&habit) @
                    view::snapshot_last_done: last_done_val,
                    view::snapshot_cooldown: cooldown_ns,
                }
                .into_facts();
                targets.push(habit);
            }
            Ok(SeededSnapshot {
                targets,
                extra_facts,
            })
        }
        SnapshotSeed::OpenDecisions => {
            let all_decisions: BTreeSet<Id> = find!(
                d: Id,
                readings_facts.pattern::<GenId>(
                    d,
                    metadata::tag.id().to_inline(),
                    KIND_DECISION.to_inline()
                )
            )
            .collect();
            let resolved: BTreeSet<Id> = find!(
                (res: Id, dec: Id),
                and!(
                    readings_facts.pattern::<GenId>(
                        res,
                        metadata::tag.id().to_inline(),
                        KIND_RESOLUTION_SNAPSHOT.to_inline()
                    ),
                    readings_facts.pattern::<GenId>(res, decide::of.id().to_inline(), dec)
                )
            )
            .map(|(_, dec)| dec)
            .collect();
            let targets = all_decisions.difference(&resolved).copied().collect();
            Ok(SeededSnapshot {
                targets,
                extra_facts: TribleSet::new(),
            })
        }
    }
}

struct ViewAnswer {
    target: Id,
    answer_id: Id,
    used_percent: Option<f64>,
    elapsed_percent: Option<f64>,
    pace_delta: Option<f64>,
    pace_state: Option<Id>,
    elapsed_ns: Option<i128>,
    due_state: Option<Id>,
}

struct ViewEvalResult {
    view_revision: Id,
    firings: usize,
    answers: Vec<ViewAnswer>,
}

fn evaluate_view_with_extra(
    view_revision: Id,
    rule_revisions: &[Id],
    rule_subgraph: &TribleSet,
    readings_facts: &TribleSet,
    extra_facts: &TribleSet,
    targets: &[Id],
    as_of: IntervalValue,
    budget: usize,
) -> Result<ViewEvalResult, String> {
    let analysis = analyze(rule_subgraph, rule_revisions.iter().copied())
        .map_err(|e| format!("analyze view {view_revision:x}: {e:?}"))?;
    if !analysis.is_weakly_acyclic() {
        return Err(format!(
            "refusing to run non-WeaklyAcyclic view {view_revision:x}: {:?}",
            analysis.termination
        ));
    }

    let mut env = Environment::new();
    let (observed_at, _) = <(i128, i128)>::try_from_inline(&as_of)
        .map_err(|e| format!("invalid view as-of interval: {e:?}"))?;
    env.observe_time(observed_at);
    env.extend(rule_subgraph);
    env.extend(readings_facts);
    env.extend(extra_facts);

    let mut demands = Vec::with_capacity(targets.len());
    let mut demand_facts = TribleSet::new();
    for &target in targets {
        let d = entity! {
            view::demand_target: target,
            view::demand_as_of: as_of,
        };
        let demand_id = d.root().expect("demand entity has one intrinsic root");
        demand_facts += d.into_facts();
        demands.push((demand_id, target));
    }
    env.extend(&demand_facts);
    env.select(rule_revisions.iter().copied());

    let advance = env
        .advance(budget)
        .map_err(|e| format!("evaluate view {view_revision:x}: {e:?}"))?;
    if advance.progress != Progress::Quiescent {
        return Err(format!(
            "view {view_revision:x} did not reach quiescence within budget {budget} ({} firings)",
            advance.firings.len()
        ));
    }

    let facts = env.facts();
    let mut answers = Vec::new();
    for (demand, target) in demands {
        let answer_ids: BTreeSet<Id> = find!(
            ans: Id,
            facts.pattern::<GenId>(ans, view::answers.id().to_inline(), demand.to_inline())
        )
        .collect();
        for answer_id in answer_ids {
            let get_f64 = |attr: Id| -> Option<f64> {
                find!(
                    v: f64,
                    facts.pattern::<F64>(answer_id.to_inline(), attr.to_inline(), v)
                )
                .next()
            };
            let pace_state = find!(
                v: Id,
                facts.pattern::<GenId>(answer_id.to_inline(), view::pace_state.id().to_inline(), v)
            )
            .next();
            let elapsed_ns = find!(
                v: i128,
                facts.pattern::<NsDuration>(
                    answer_id.to_inline(),
                    view::elapsed_duration.id().to_inline(),
                    v
                )
            )
            .next();
            let due_state = find!(
                v: Id,
                facts.pattern::<GenId>(answer_id.to_inline(), view::due_state.id().to_inline(), v)
            )
            .next();
            answers.push(ViewAnswer {
                target,
                answer_id,
                used_percent: get_f64(quota::used_percent.id()),
                elapsed_percent: get_f64(view::elapsed_percent.id()),
                pace_delta: get_f64(view::pace_delta.id()),
                pace_state,
                elapsed_ns,
                due_state,
            });
        }
    }

    Ok(ViewEvalResult {
        view_revision,
        firings: advance.firings.len(),
        answers,
    })
}

fn render_eval_result(result: &ViewEvalResult) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "view_revision: {:x}", result.view_revision);
    let _ = writeln!(
        out,
        "firings: {} (ephemeral, 0 pile writes)",
        result.firings
    );
    let _ = writeln!(out, "answers: {}", result.answers.len());
    for ans in &result.answers {
        let _ = write!(
            out,
            "  target {:x} -> answer {:x}:",
            ans.target, ans.answer_id
        );
        if let Some(u) = ans.used_percent {
            let _ = write!(out, " used={u:.2}%");
        }
        if let Some(e) = ans.elapsed_percent {
            let _ = write!(out, " elapsed={e:.2}%");
        }
        if let Some(d) = ans.pace_delta {
            let _ = write!(out, " pace_delta={d:+.2}pp");
        }
        if let Some(s) = ans.pace_state {
            let label = if s == PACE_UNDER {
                "under_or_on_pace"
            } else if s == PACE_OVER {
                "over_pace"
            } else {
                "custom"
            };
            let _ = write!(out, " pace={label}({s:x})");
        }
        if let Some(ns) = ans.elapsed_ns {
            let secs = ns / NANOS_PER_SECOND;
            let _ = write!(out, " elapsed={secs}s");
        }
        if let Some(d) = ans.due_state {
            let label = if d == DUE_NOW {
                "due_now"
            } else if d == DUE_COOLING {
                "cooling"
            } else {
                "custom"
            };
            let _ = write!(out, " due={label}({d:x})");
        }
        let _ = writeln!(out);
    }
    out
}

fn rules_view_seed(host: &Host) -> Result<String, String> {
    host.only_arguments(&["view"])?;
    let view_arg = host
        .string("view")?
        .unwrap_or_else(|| "quota-summary".to_owned());
    let (view_name, source) = match view_arg.as_str() {
        "quota-summary" => ("quota-summary", quota_summary_v1_source(host)?),
        "habit-due" => ("habit-due", habit_due_v1_source(host)?),
        other => {
            return Err(format!(
                "unknown seed view {other:?}; expected quota-summary or habit-due"
            ));
        }
    };
    let compiled = compile_view_revision(view_name, &source, None)?;
    host.stage_fragment(RULES_SCOPE_ID, &compiled.fragment)?;
    Ok(format!(
        "seeded {view_name} view_revision={:x} ({} rule(s), WeaklyAcyclic)\n",
        compiled.view_revision,
        compiled.rule_revisions.len()
    ))
}

fn rules_view_list(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    let rules_facts = host.facts(RULES_SCOPE_ID);
    let all_revs: BTreeSet<Id> = find!(
        rev: Id,
        rules_facts.pattern::<GenId>(
            rev,
            metadata::tag.id().to_inline(),
            KIND_VIEW_REVISION.to_inline()
        )
    )
    .collect();
    if all_revs.is_empty() {
        return Ok("no malleable views stored\n".to_owned());
    }
    let heads = resolve(
        &ObservationOrder::new(&rules_facts, metadata::supersedes.id()),
        all_revs.iter().copied(),
    );

    let mut out = String::new();
    for view_revision in all_revs {
        let mut name = None;
        if let Some(h) = find!(
            h: TextHandle,
            rules_facts.pattern(view_revision.to_inline(), metadata::name.id().to_inline(), h)
        )
        .next()
        {
            name = try_get_utf8(host, h)?;
        }
        let rule_count = find!(
            r_id: Id,
            rules_facts.pattern::<GenId>(
                view_revision.to_inline(),
                view::view_rule.id().to_inline(),
                r_id
            )
        )
        .collect::<BTreeSet<_>>()
        .len();
        let head = if heads.contains(&view_revision) {
            " [head]"
        } else {
            ""
        };
        let label = name.as_deref().unwrap_or("<unnamed>");
        let _ = writeln!(out, "{view_revision:x}  {label}  ({rule_count} rule(s)){head}");
    }
    Ok(out)
}

fn rules_view_show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["revision"])?;
    let rev_raw = host
        .string("revision")?
        .ok_or_else(|| "missing required argument \"revision\"".to_owned())?;
    let view_revision = parse_id("view revision", &rev_raw)?;
    let rules_facts = host.facts(RULES_SCOPE_ID);
    let (_, subgraph) = view_rule_subgraph_from_host(&rules_facts, view_revision)?;

    let mut out = String::new();
    let _ = writeln!(out, "// View revision: {view_revision:x}");
    let _ = writeln!(out, "// Standard attribute IDs (for editing):");
    for (name, id) in standard_view_aliases() {
        let _ = writeln!(out, "//   @{name} = {id:x}");
    }
    let _ = writeln!(out);
    text::write(&subgraph, &mut out).map_err(|e| format!("project view rules to text: {e}"))?;
    Ok(out)
}

fn rules_view_publish(host: &Host) -> Result<String, String> {
    host.only_arguments(&["name", "source", "supersedes"])?;
    let name = host
        .string("name")?
        .ok_or_else(|| "missing required argument \"name\"".to_owned())?;
    let source = host
        .string("source")?
        .ok_or_else(|| "missing required argument \"source\"".to_owned())?;
    let supersedes = host
        .string("supersedes")?
        .map(|raw| parse_id("supersedes", &raw))
        .transpose()?;
    let compiled = compile_view_revision(&name, &source, supersedes)?;
    host.stage_fragment(RULES_SCOPE_ID, &compiled.fragment)?;
    Ok(format!(
        "published {:?} view_revision={:x} ({} rule(s), WeaklyAcyclic)\n",
        name,
        compiled.view_revision,
        compiled.rule_revisions.len()
    ))
}

fn rules_view_run(host: &Host) -> Result<String, String> {
    host.only_arguments(&["revision", "targets", "seed", "collection", "as_of", "budget"])?;
    let rev_raw = host
        .string("revision")?
        .ok_or_else(|| "missing required argument \"revision\"".to_owned())?;
    let targets_raw = host.strings("targets")?;
    let seed_raw = host.string("seed")?;
    let collection_raw = host.string("collection")?;
    let as_of_secs = host.integer("as_of")?;
    let budget = match host.integer("budget")? {
        Some(b) if b >= 1 => usize::try_from(b).map_err(|_| format!("invalid budget {b}"))?,
        Some(b) => return Err(format!("budget must be >= 1, got {b}")),
        None => 1024,
    };

    let parsed_seed = seed_raw
        .as_deref()
        .map(SnapshotSeed::parse)
        .transpose()?;
    if targets_raw.is_empty() && parsed_seed.is_none() {
        return Err("rules_view_run requires either non-empty targets or seed".to_owned());
    }
    let rev = parse_id("view revision", &rev_raw)?;
    let mut target_ids: Vec<Id> = targets_raw
        .iter()
        .map(|raw| parse_id("target", raw))
        .collect::<Result<_, _>>()?;
    let collection_name = collection_raw
        .as_deref()
        .unwrap_or_else(|| parsed_seed.map_or("quota", |s| s.default_collection()));
    let readings_scope = resolve_collection_scope(collection_name)?;
    let as_of = match as_of_secs {
        Some(secs) => unix_point(secs),
        None => point_from_interval(host.now_tai()?)?,
    };

    let rules_host = host.facts(RULES_SCOPE_ID);
    let (rule_revisions, rule_subgraph) = view_rule_subgraph_from_host(&rules_host, rev)?;

    let readings_host = host.facts(readings_scope);
    let readings_facts = collect_role_facts(&readings_host);

    let mut extra_facts = TribleSet::new();
    if let Some(seed_kind) = parsed_seed {
        let seeded = seed_snapshot_demands(seed_kind, &readings_facts, host)?;
        target_ids.extend(seeded.targets);
        extra_facts += seeded.extra_facts;
    }

    let result = evaluate_view_with_extra(
        rev,
        &rule_revisions,
        &rule_subgraph,
        &readings_facts,
        &extra_facts,
        &target_ids,
        as_of,
        budget,
    )?;
    Ok(render_eval_result(&result))
}
