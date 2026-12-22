//! Pure-pile Habits faculty tools (`habit_add`, `habit_show`, `habit_done`,
//! `habit_pause`, `habit_resume`, `habit_check`) as a native Rust guest.
//!
//! Leaves `habit_due` (always executes stored shell predicates on the host) and
//! `habit_list` (`evaluate_conditions=true` executes stored shell predicates on
//! the host) on built-in Rust.
//!
//! For `habit_add`, `workspace_dispatch::prepare_host_input` intercepts
//! `script_path` before workspace lease. This guest handles no-script, literal
//! `script`, and `script_file_id` (exact 32-hex Files entity ID or single-file
//! import ID under `InputBudget::per_call()` = 1 GiB) without requiring the
//! Files role for literal-only or no-script calls, and without requiring the
//! Relations role when `personas` is empty or contains only exact 32-hex IDs.
//! `habit_check` reads the Habit collection and emits open-world audit notes
//! without evaluating any predicate and without letting a missing blob poison
//! the invocation (`OP_TRY_GET_BLOB`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;

use anybytes::{Bytes, View};
use erlkonig_guest::{Host, HostTexts};
use triblespace::core::blob::IntoBlob;
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{entity, exists, find, id_hex, pattern};
use triblespace::prelude::{
    blobencodings::{RawBytes, UTF8String},
    inlineencodings::{Handle, NsTAIInterval},
    Fragment, Inline,
};

mod schemas {
    pub mod archive {
        pub mod archive {
            use triblespace::prelude::*;
            attributes! {
                /// Generic author relation from `faculties/src/schemas/archive.rs`.
                "838CC157FFDD37C6AC7CC5A472E43ADB" unsafe as pub author: inlineencodings::GenId;
            }
        }
    }
}

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/habit.rs"]
mod habit_schema;

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/relations.rs"]
mod relations_schema;

/// Minimal Files schema subset for `habit_add(script_file_id)`.
///
/// `faculties/src/schemas/files.rs` imports `triblespace_search::schemas::Embedding`,
/// which is outside `DEFAULT_RUST_GUEST_DIRECT_CRATES`; only these exact IDs
/// and attributes are needed to resolve a Files entity or single-file import ID.
mod files_schema {
    use super::*;

    pub const DEFAULT_SCOPE_ID: Id = id_hex!("56002AB0A2A7D56753EE20C61900BFB0");
    pub const KIND_FILE: Id = id_hex!("1F9C9DCA69504452F318BA11E81D47D1");
    pub const KIND_IMPORT: Id = id_hex!("89655D039A90634F09207BFEB5BE65AD");

    pub mod file {
        use triblespace::prelude::*;
        attributes! {
            "C1E3A12230595280F22ABEB8733D082C" unsafe as pub content:
                inlineencodings::Handle<blobencodings::RawBytes>;
            "7B36A7A304C26C5504EA54F5723FA135" unsafe as pub root:
                inlineencodings::GenId;
        }
    }
}

use files_schema::{
    file as file_attrs, DEFAULT_SCOPE_ID as FILES_SCOPE_ID, KIND_FILE, KIND_IMPORT,
};
use habit_schema::{
    attrs, Condition, DEFAULT_SCOPE_ID as HABIT_SCOPE_ID, KIND_DONE_ID, KIND_HABIT_ID,
    KIND_STATE_ID, SCRIPT_TOKEN, STATE_ACTIVE, STATE_PAUSED,
};
use relations_schema::{
    lifecycle, profile, DEFAULT_SCOPE_ID as RELATIONS_SCOPE_ID, KIND_PERSON_ID,
    KIND_PERSON_LIFECYCLE, KIND_PERSON_PROFILE,
};

type TextHandle = Inline<Handle<UTF8String>>;
type ScriptHandle = Inline<Handle<RawBytes>>;
type IntervalValue = Inline<NsTAIInterval>;

/// Per-call byte budget matching `faculties::mcp::input::MAX_CALL_INPUT_BYTES` (1 GiB).
const MAX_CALL_INPUT_BYTES: u64 = 1 << 30;

erlkonig_guest::export_faculty! {
    "erlkonig_habit_add" => add,
    "erlkonig_habit_show" => show,
    "erlkonig_habit_done" => done,
    "erlkonig_habit_pause" => pause,
    "erlkonig_habit_resume" => resume,
    "erlkonig_habit_check" => check,
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_encode_upper(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn fmt_ids(ids: &[Id]) -> String {
    ids.iter()
        .map(|id| format!("{id:x}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn persona_targets(personas: &[Id]) -> String {
    if personas.is_empty() {
        "everyone".to_owned()
    } else {
        fmt_ids(personas)
    }
}

fn sorted_ids(values: impl IntoIterator<Item = Id>) -> Vec<Id> {
    let mut values: Vec<_> = values.into_iter().collect();
    values.sort_unstable();
    values.dedup();
    values
}

fn required_string(host: &Host, name: &str) -> Result<String, String> {
    host.string(name)?
        .ok_or_else(|| format!("missing required argument `{name}`"))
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

fn point_interval(value: IntervalValue, field: &str) -> Result<(), String> {
    let (lower, upper): (i128, i128) = value
        .try_from_inline()
        .map_err(|error| format!("decode {field}: {error:?}"))?;
    if lower != upper {
        return Err(format!("{field} must be a point interval"));
    }
    Ok(())
}

fn interval_second(value: IntervalValue) -> Option<i64> {
    let (lower, _): (i128, i128) = value.try_from_inline().ok()?;
    i64::try_from(lower / 1_000_000_000).ok()
}

fn script_digest(bytes: &[u8]) -> String {
    let mut fragment = Fragment::empty();
    let handle = fragment.put::<RawBytes, _>(bytes.to_vec());
    hex_encode(&handle.raw)
}

fn check_script_agreement(
    condition: &Condition,
    has_script: bool,
    subject: &str,
) -> Result<(), String> {
    match (condition.uses_script(), has_script) {
        (true, false) => Err(format!(
            "{subject} condition names `{SCRIPT_TOKEN}` but carries no script; \
             attach one with `--script <path>`"
        )),
        (false, true) => Err(format!(
            "{subject} carries a script no condition reaches; \
             write the condition as `when {SCRIPT_TOKEN} <args>`"
        )),
        _ => Ok(()),
    }
}

fn resolve_id_prefix<I>(input: &str, candidates: I) -> Result<Id, String>
where
    I: IntoIterator<Item = Id>,
{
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

#[derive(Clone, Debug, Eq, PartialEq)]
struct Script {
    handle: ScriptHandle,
    bytes: Vec<u8>,
}

impl Script {
    fn digest(&self) -> String {
        hex_encode(&self.handle.raw)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Habit {
    id: Id,
    label: String,
    condition: String,
    nudge: String,
    script: Option<Script>,
    supersedes: Vec<Id>,
    personas: Vec<Id>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum DeclaredState {
    Active,
    Paused,
}

impl DeclaredState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Active => STATE_ACTIVE,
            Self::Paused => STATE_PAUSED,
        }
    }

    fn from_handle(value: TextHandle) -> Option<Self> {
        [Self::Active, Self::Paused]
            .into_iter()
            .find(|state| state.as_str().to_owned().to_blob().get_handle() == value)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct StateAssertion {
    id: Id,
    state: DeclaredState,
    predecessors: Vec<Id>,
    asserted_at: IntervalValue,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Activation {
    Active(Vec<StateAssertion>),
    Paused(Vec<StateAssertion>),
    Forked(Vec<StateAssertion>),
}

impl Activation {
    fn head_ids(&self) -> Vec<Id> {
        match self {
            Self::Active(heads) | Self::Paused(heads) | Self::Forked(heads) => {
                heads.iter().map(|head| head.id).collect()
            }
        }
    }

    fn declared(&self) -> Option<DeclaredState> {
        match self {
            Self::Active(_) => Some(DeclaredState::Active),
            Self::Paused(_) => Some(DeclaredState::Paused),
            Self::Forked(_) => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RawHabit {
    id: Id,
    label: TextHandle,
    condition: TextHandle,
    nudge: TextHandle,
    script: Option<ScriptHandle>,
    supersedes: Vec<Id>,
    personas: Vec<Id>,
}

fn ids_of_kind<P: TriblePattern>(facts: &P, kind: Id) -> BTreeSet<Id> {
    find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: kind }])).collect()
}

fn definition_ids<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    find!(
        id: Id,
        pattern!(facts, [{ ?id @
            metadata::tag: &KIND_HABIT_ID,
            attrs::label: _?label,
            attrs::condition: _?condition,
            attrs::nudge: _?nudge,
        }])
    )
    .collect()
}

fn superseded_definition_ids<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    find!(
        predecessor: Id,
        pattern!(facts, [{ _?successor @
            metadata::tag: &KIND_HABIT_ID,
            attrs::label: _?label,
            attrs::condition: _?condition,
            attrs::nudge: _?nudge,
            metadata::supersedes: ?predecessor,
        }])
    )
    .collect()
}

fn projected_definitions<P: TriblePattern>(facts: &P) -> Vec<RawHabit> {
    let mut definitions = Vec::new();
    for (id, label, condition, nudge) in find!(
        (id: Id, label: TextHandle, condition: TextHandle, nudge: TextHandle),
        pattern!(facts, [{ ?id @
            metadata::tag: &KIND_HABIT_ID,
            attrs::label: ?label,
            attrs::condition: ?condition,
            attrs::nudge: ?nudge,
        }])
    ) {
        let supersedes = sorted_ids(find!(
            predecessor: Id,
            pattern!(facts, [{ id @ metadata::supersedes: ?predecessor }])
        ));
        let personas = sorted_ids(find!(
            persona: Id,
            pattern!(facts, [{ id @ attrs::persona: ?persona }])
        ));
        let mut scripts: Vec<ScriptHandle> = find!(
            script: ScriptHandle,
            pattern!(facts, [{ id @ attrs::script: ?script }])
        )
        .collect();
        scripts.sort_by_key(|script| script.raw);
        scripts.dedup();

        if scripts.is_empty() {
            definitions.push(RawHabit {
                id,
                label,
                condition,
                nudge,
                script: None,
                supersedes,
                personas,
            });
        } else {
            definitions.extend(scripts.into_iter().map(|script| RawHabit {
                id,
                label,
                condition,
                nudge,
                script: Some(script),
                supersedes: supersedes.clone(),
                personas: personas.clone(),
            }));
        }
    }

    definitions.sort_by(|left, right| {
        (
            left.id,
            left.label.raw,
            left.condition.raw,
            left.nudge.raw,
            left.script.map(|script| script.raw),
            &left.supersedes,
        )
            .cmp(&(
                right.id,
                right.label.raw,
                right.condition.raw,
                right.nudge.raw,
                right.script.map(|script| script.raw),
                &right.supersedes,
            ))
    });
    definitions.dedup();
    definitions
}

fn load_text(texts: &HostTexts<'_>, handle: TextHandle, field: &str) -> Result<String, String> {
    let value: View<str> = texts.get(handle).map_err(|error| {
        format!(
            "read Habit {field} payload {}: {error}",
            hex_encode(&handle.raw)
        )
    })?;
    Ok(value.to_string())
}

fn load_script(texts: &HostTexts<'_>, handle: ScriptHandle, habit: Id) -> Result<Script, String> {
    let bytes: Bytes = texts.get(handle).map_err(|error| {
        format!(
            "Habit {habit:x} script blob {} is not in this snapshot: {error}",
            hex_encode(&handle.raw)
        )
    })?;
    Ok(Script {
        handle,
        bytes: bytes.to_vec(),
    })
}

fn decode_definitions(
    texts: &HostTexts<'_>,
    projected: impl IntoIterator<Item = RawHabit>,
) -> Result<Vec<Habit>, String> {
    let mut cache = HashMap::<[u8; 32], String>::new();
    let mut definitions = Vec::new();
    for raw in projected {
        let label = match cache.get(&raw.label.raw) {
            Some(value) => value.clone(),
            None => {
                let value = load_text(texts, raw.label, "label")?;
                cache.insert(raw.label.raw, value.clone());
                value
            }
        };
        let condition = match cache.get(&raw.condition.raw) {
            Some(value) => value.clone(),
            None => {
                let value = load_text(texts, raw.condition, "condition")?;
                cache.insert(raw.condition.raw, value.clone());
                value
            }
        };
        let nudge = match cache.get(&raw.nudge.raw) {
            Some(value) => value.clone(),
            None => {
                let value = load_text(texts, raw.nudge, "nudge")?;
                cache.insert(raw.nudge.raw, value.clone());
                value
            }
        };
        let script = raw
            .script
            .map(|handle| load_script(texts, handle, raw.id))
            .transpose()?;
        definitions.push(Habit {
            id: raw.id,
            label,
            condition,
            nudge,
            script,
            supersedes: raw.supersedes,
            personas: raw.personas,
        });
    }
    definitions.sort_by(|left, right| {
        (&left.label, left.id, &left.condition, &left.nudge).cmp(&(
            &right.label,
            right.id,
            &right.condition,
            &right.nudge,
        ))
    });
    Ok(definitions)
}

/// Non-poisoning decode for `habit_check`: uses `OP_TRY_GET_BLOB` so a missing
/// attachment emits an audit note instead of failing the whole check.
fn try_load_text(texts: &HostTexts<'_>, handle: TextHandle, field: &str) -> Result<String, String> {
    let raw = texts
        .try_get_raw(handle.raw)
        .map_err(|error| {
            format!(
                "read Habit {field} payload {}: {error}",
                hex_encode(&handle.raw)
            )
        })?
        .ok_or_else(|| {
            format!(
                "read Habit {field} payload {}: blob is not in this snapshot",
                hex_encode(&handle.raw)
            )
        })?;
    std::str::from_utf8(raw.as_ref())
        .map(str::to_owned)
        .map_err(|error| {
            format!(
                "read Habit {field} payload {}: {error}",
                hex_encode(&handle.raw)
            )
        })
}

fn try_load_script(
    texts: &HostTexts<'_>,
    handle: ScriptHandle,
    habit: Id,
) -> Result<Script, String> {
    let raw = texts
        .try_get_raw(handle.raw)
        .map_err(|error| {
            format!(
                "Habit {habit:x} script blob {} is not in this snapshot: {error}",
                hex_encode(&handle.raw)
            )
        })?
        .ok_or_else(|| {
            format!(
                "Habit {habit:x} script blob {} is not in this snapshot",
                hex_encode(&handle.raw)
            )
        })?;
    Ok(Script {
        handle,
        bytes: raw.to_vec(),
    })
}

fn try_decode_definition(texts: &HostTexts<'_>, raw: RawHabit) -> Result<Habit, String> {
    let label = try_load_text(texts, raw.label, "label")?;
    let condition = try_load_text(texts, raw.condition, "condition")?;
    let nudge = try_load_text(texts, raw.nudge, "nudge")?;
    let script = raw
        .script
        .map(|handle| try_load_script(texts, handle, raw.id))
        .transpose()?;
    Ok(Habit {
        id: raw.id,
        label,
        condition,
        nudge,
        script,
        supersedes: raw.supersedes,
        personas: raw.personas,
    })
}

fn state_assertions<P: TriblePattern>(facts: &P, habit: Id) -> Vec<StateAssertion> {
    let mut assertions = Vec::new();
    for (id, state, asserted_at) in find!(
        (id: Id, state: TextHandle, asserted_at: IntervalValue),
        pattern!(facts, [{ ?id @
            metadata::tag: &KIND_STATE_ID,
            attrs::of: &habit,
            attrs::state: ?state,
            metadata::created_at: ?asserted_at,
        }])
    ) {
        let Some(state) = DeclaredState::from_handle(state) else {
            continue;
        };
        assertions.push(StateAssertion {
            id,
            state,
            predecessors: sorted_ids(find!(
                predecessor: Id,
                pattern!(facts, [{ id @ metadata::supersedes: ?predecessor }])
            )),
            asserted_at,
        });
    }
    assertions.sort_by(|left, right| {
        (
            left.id,
            left.state,
            left.asserted_at.raw,
            &left.predecessors,
        )
            .cmp(&(
                right.id,
                right.state,
                right.asserted_at.raw,
                &right.predecessors,
            ))
    });
    assertions.dedup();
    assertions
}

fn activation<P: TriblePattern>(facts: &P, habit: Id) -> Activation {
    let assertions = state_assertions(facts, habit);
    let superseded: BTreeSet<Id> = assertions
        .iter()
        .flat_map(|assertion| assertion.predecessors.iter().copied())
        .collect();
    let heads: Vec<_> = assertions
        .into_iter()
        .filter(|assertion| !superseded.contains(&assertion.id))
        .collect();
    let Some(first) = heads.first().map(|head| head.state) else {
        return Activation::Active(Vec::new());
    };
    if heads.iter().all(|head| head.state == first) {
        return match first {
            DeclaredState::Active => Activation::Active(heads),
            DeclaredState::Paused => Activation::Paused(heads),
        };
    }
    Activation::Forked(heads)
}

fn habit_fragment(
    label: &str,
    condition: &str,
    nudge: &str,
    script: Option<Vec<u8>>,
    supersedes: &[Id],
    personas: &[Id],
) -> Result<(Fragment, Id), String> {
    let label = canonical_required(label, "Habit label")?;
    let condition = canonical_required(condition, "Habit condition")?;
    let parsed = Condition::parse(&condition)?;
    let nudge = canonical_required(nudge, "Habit nudge")?;
    if let Some(bytes) = &script {
        if bytes.is_empty() {
            return Err("Habit script is empty".to_owned());
        }
    }
    check_script_agreement(&parsed, script.is_some(), &format!("Habit {label:?}"))?;

    let supersedes = sorted_ids(supersedes.iter().copied());
    let personas = sorted_ids(personas.iter().copied());
    let mut fragment = Fragment::empty();
    let label_h: TextHandle = fragment.put(label);
    let condition_h: TextHandle = fragment.put(condition);
    let nudge_h: TextHandle = fragment.put(nudge);
    let script_h = script.map(|bytes| fragment.put::<RawBytes, _>(bytes));
    let record = entity! { _ @
        metadata::tag: &KIND_HABIT_ID,
        attrs::label: label_h,
        attrs::condition: condition_h,
        attrs::nudge: nudge_h,
        attrs::script?: script_h,
        attrs::persona*: personas.iter(),
        metadata::supersedes*: supersedes.iter(),
    };
    let id = record
        .root()
        .expect("Habit definition has one intrinsic root");
    fragment += record;
    Ok((fragment, id))
}

fn completion_fragment(habit: Id, completed_at: IntervalValue) -> Result<(Fragment, Id), String> {
    point_interval(completed_at, "Habit completion time")?;
    let fragment = entity! { _ @
        metadata::tag: &KIND_DONE_ID,
        attrs::of: &habit,
        metadata::created_at: completed_at,
    };
    let id = fragment
        .root()
        .expect("Habit completion has one intrinsic root");
    Ok((fragment, id))
}

fn state_fragment(
    habit: Id,
    state: DeclaredState,
    predecessors: &[Id],
    asserted_at: IntervalValue,
) -> Result<(Fragment, Id), String> {
    point_interval(asserted_at, "Habit state assertion time")?;
    let predecessors = sorted_ids(predecessors.iter().copied());
    let fragment = entity! { _ @
        metadata::tag: &KIND_STATE_ID,
        attrs::of: &habit,
        attrs::state: state.as_str(),
        metadata::supersedes*: predecessors.iter(),
        metadata::created_at: asserted_at,
    };
    let id = fragment
        .root()
        .expect("Habit state assertion has one intrinsic root");
    Ok((fragment, id))
}

fn distinct_ids(habits: &[&Habit]) -> Vec<Id> {
    habits
        .iter()
        .map(|habit| habit.id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn id_list(habits: &[&Habit]) -> String {
    fmt_ids(&distinct_ids(habits))
}

fn first_reading<'a>(definitions: &'a [Habit], id: Id) -> Result<&'a Habit, String> {
    definitions
        .iter()
        .find(|habit| habit.id == id)
        .ok_or_else(|| format!("no Habit definition {id:x}"))
}

fn select_habit<'a>(
    definitions: &'a [Habit],
    superseded: &BTreeSet<Id>,
    selector: &str,
    history: bool,
) -> Result<&'a Habit, String> {
    let selector = selector.trim();
    let labelled: Vec<_> = definitions
        .iter()
        .filter(|habit| habit.label.eq_ignore_ascii_case(selector))
        .collect();
    let live: Vec<_> = labelled
        .iter()
        .copied()
        .filter(|habit| !superseded.contains(&habit.id))
        .collect();
    match distinct_ids(&live).as_slice() {
        [_] => return Ok(live[0]),
        [] => {}
        many => {
            return Err(format!(
                "label {selector:?} names {} live Habits; address one by id: {}",
                many.len(),
                id_list(&live)
            ));
        }
    }
    if history {
        match distinct_ids(&labelled).as_slice() {
            [_] => return Ok(labelled[0]),
            [] => {}
            many => {
                return Err(format!(
                    "label {selector:?} names {} superseded Habit revisions and no live one; address one by id: {}",
                    many.len(),
                    id_list(&labelled)
                ));
            }
        }
    }

    let ids: BTreeSet<_> = definitions.iter().map(|habit| habit.id).collect();
    let id = resolve_id_prefix(selector, ids)
        .map_err(|error| format!("no Habit labelled {selector:?}, and {error}"))?;
    if !history && superseded.contains(&id) {
        return Err(format!(
            "Habit {id:x} is superseded history and cannot be mutated"
        ));
    }
    first_reading(definitions, id)
}

fn resolve_predecessor(definitions: &[Habit], selector: &str) -> Result<Id, String> {
    let ids: BTreeSet<_> = definitions.iter().map(|habit| habit.id).collect();
    resolve_id_prefix(selector, ids)
        .map_err(|error| format!("invalid superseded Habit id {selector:?}: {error}"))
}

// ---------------------------------------------------------------------------
// Files `script_file_id` resolution (exact Files entity or single-file import)
// ---------------------------------------------------------------------------

fn read_script_file_id(host: &Host, id: &str) -> Result<Vec<u8>, String> {
    let Some(eid) = (id.len() == 32).then(|| Id::from_hex(id)).flatten() else {
        return Err(
            "file_id must be an exact 32-character Files entity or single-file import id"
                .to_owned(),
        );
    };
    if !host.role_present(FILES_SCOPE_ID)? {
        return Err("workspace collection role files is unconfigured".to_owned());
    }
    let files_facts = host.facts(FILES_SCOPE_ID);
    let target = if exists!(pattern!(&files_facts, [{ eid @ metadata::tag: &KIND_IMPORT }])) {
        let roots = sorted_ids(find!(
            r: Id,
            pattern!(&files_facts, [{ eid @ file_attrs::root: ?r }])
        ));
        match roots.as_slice() {
            [] => return Err("import has no root".to_owned()),
            [root] => *root,
            many => {
                return Err(format!(
                    "import {eid:x} has {} roots; select one: {}",
                    many.len(),
                    fmt_ids(many)
                ));
            }
        }
    } else {
        eid
    };
    if !exists!(pattern!(&files_facts, [{ target @ metadata::tag: &KIND_FILE }])) {
        return Err(format!(
            "{id} is a directory or folder import, not one file; give a single file's id (files_tree lists them), or use CLI extraction for the tree"
        ));
    }
    let contents: Vec<ScriptHandle> = find!(
        h: ScriptHandle,
        pattern!(&files_facts, [{ target @ file_attrs::content: ?h }])
    )
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect();
    let content = match contents.as_slice() {
        [] => return Err("no content for file".to_owned()),
        [one] => *one,
        many => {
            return Err(format!(
                "file {target:x} has {} contents; select one: {}",
                many.len(),
                many.iter()
                    .map(|h| format!("files:{}", hex_encode(&h.raw)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    };
    let bytes: Bytes = host
        .texts()
        .get(content)
        .map_err(|error| format!("get file blob: {error}"))?;
    if bytes.len() as u64 > MAX_CALL_INPUT_BYTES {
        return Err(format!(
            "file_id {id} would exceed the {MAX_CALL_INPUT_BYTES}-byte input budget of one call \
             (0 bytes already read by its other inputs)"
        ));
    }
    Ok(bytes.to_vec())
}

// ---------------------------------------------------------------------------
// Relations person resolution (`include_retired = true`, matching Habits ops)
// ---------------------------------------------------------------------------

mod relations {
    use super::{
        fmt_ids, hex_encode, lifecycle, profile, TextHandle, KIND_PERSON_ID,
        KIND_PERSON_LIFECYCLE, KIND_PERSON_PROFILE,
    };
    use anybytes::View;
    use std::collections::BTreeSet;
    use triblespace::core::id::Id;
    use triblespace::core::metadata;
    use triblespace::core::query::TriblePattern;
    use triblespace::core::repo::BlobStoreGet;
    use triblespace::macros::{find, pattern};

    enum Head {
        Missing,
        Unique(Id),
        Forked(Vec<Id>),
    }

    pub enum SelectorOutcome {
        Missing,
        Unique(Id),
        Ambiguous(Vec<Id>),
        Forked { forked: Vec<Id>, settled: Vec<Id> },
        Invalid(String),
    }

    impl SelectorOutcome {
        pub fn require_unique(self, kind: &str, input: &str) -> Result<Id, String> {
            match self {
                Self::Unique(id) => Ok(id),
                Self::Missing => Err(format!("no {kind} matches '{input}'")),
                Self::Ambiguous(ids) => Err(format!(
                    "multiple {kind}s match '{input}': {}",
                    fmt_ids(&ids)
                )),
                Self::Forked { forked, settled } => {
                    let mut message = format!(
                        "cannot resolve {kind} '{input}': unreconciled {kind} state on {}",
                        fmt_ids(&forked)
                    );
                    if !settled.is_empty() {
                        message.push_str(&format!(
                            " (also matched, but not selectable while the fork stands: {})",
                            fmt_ids(&settled)
                        ));
                    }
                    Err(message)
                }
                Self::Invalid(reason) => Err(format!("invalid {kind} selector '{input}': {reason}")),
            }
        }
    }

    fn head_from(ids: BTreeSet<Id>, superseded: BTreeSet<Id>) -> Head {
        let heads: Vec<Id> = ids.difference(&superseded).copied().collect();
        match heads.as_slice() {
            [] => Head::Missing,
            [head] => Head::Unique(*head),
            _ => Head::Forked(heads),
        }
    }

    fn lookup_key(value: &str) -> String {
        value.trim().to_ascii_lowercase()
    }

    fn person_anchors<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
        find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: &KIND_PERSON_ID }])).collect()
    }

    fn profile_head<P: TriblePattern>(facts: &P, person: Id) -> Head {
        let ids: BTreeSet<Id> = find!(
            id: Id,
            pattern!(facts, [{ ?id @
                metadata::tag: &KIND_PERSON_PROFILE,
                profile::of: person,
                metadata::name: _?label,
            }])
        )
        .collect();
        let superseded: BTreeSet<Id> = find!(
            predecessor: Id,
            pattern!(facts, [{ _?id @
                metadata::tag: &KIND_PERSON_PROFILE,
                profile::of: person,
                metadata::name: _?label,
                metadata::supersedes: ?predecessor,
            }])
        )
        .collect();
        head_from(ids, superseded)
    }

    fn profile_label_and_aliases<P: TriblePattern>(
        facts: &P,
        id: Id,
    ) -> Result<(TextHandle, Vec<TextHandle>), String> {
        let (_, label) = find!(
            (person: Id, label: TextHandle),
            pattern!(facts, [{ id @
                metadata::tag: &KIND_PERSON_PROFILE,
                profile::of: ?person,
                metadata::name: ?label,
            }])
        )
        .min_by(|(lp, ll), (rp, rl)| lp.cmp(rp).then_with(|| ll.raw.cmp(&rl.raw)))
        .ok_or_else(|| format!("Relations entity {id:x} has no decodable profile projection"))?;
        let mut aliases: Vec<TextHandle> =
            find!(v: TextHandle, pattern!(facts, [{ id @ profile::alias: ?v }])).collect();
        aliases.sort_by_key(|v| v.raw);
        aliases.dedup_by_key(|v| v.raw);
        Ok((label, aliases))
    }

    fn lifecycle_head<P: TriblePattern>(facts: &P, person: Id) -> Head {
        let ids: BTreeSet<Id> = find!(
            id: Id,
            pattern!(facts, [{ ?id @
                metadata::tag: &KIND_PERSON_LIFECYCLE,
                lifecycle::of: person,
                lifecycle::retired: _?retired,
            }])
        )
        .collect();
        let superseded: BTreeSet<Id> = find!(
            predecessor: Id,
            pattern!(facts, [{ _?id @
                metadata::tag: &KIND_PERSON_LIFECYCLE,
                lifecycle::of: person,
                lifecycle::retired: _?retired,
                metadata::supersedes: ?predecessor,
            }])
        )
        .collect();
        head_from(ids, superseded)
    }

    fn lifecycle_retired<P: TriblePattern>(facts: &P, id: Id) -> Result<bool, String> {
        find!(
            (person: Id, retired: bool),
            pattern!(facts, [{ id @
                metadata::tag: &KIND_PERSON_LIFECYCLE,
                lifecycle::of: ?person,
                lifecycle::retired: ?retired,
            }])
        )
        .min_by(|(lp, lr), (rp, rr)| lp.cmp(rp).then_with(|| lr.cmp(rr)))
        .map(|(_, retired)| retired)
        .ok_or_else(|| format!("Relations entity {id:x} has no decodable lifecycle projection"))
    }

    fn retired_verdict<P: TriblePattern>(
        facts: &P,
        person: Id,
        state: &Head,
    ) -> Result<Option<bool>, String> {
        match state {
            Head::Unique(id) => Ok(Some(lifecycle_retired(facts, *id)?)),
            Head::Forked(heads) => {
                let mut values = BTreeSet::new();
                for &id in heads {
                    values.insert(lifecycle_retired(facts, id)?);
                }
                Ok(match values.len() {
                    1 => values.into_iter().next(),
                    _ => None,
                })
            }
            Head::Missing => Err(format!("person {person:x} has no lifecycle snapshot")),
        }
    }

    fn load_text<Store: BlobStoreGet + ?Sized>(
        reader: &Store,
        handle: TextHandle,
    ) -> Result<String, String> {
        let view: View<str> = reader.get(handle).map_err(|e| {
            format!(
                "read Relations text payload {}: {e}",
                hex_encode(&handle.raw)
            )
        })?;
        Ok(view.to_string())
    }

    fn profile_matches<Store: BlobStoreGet + ?Sized>(
        reader: &Store,
        label: TextHandle,
        aliases: &[TextHandle],
        key: &str,
    ) -> Result<bool, String> {
        if lookup_key(&load_text(reader, label)?) == key {
            return Ok(true);
        }
        for &alias in aliases {
            if lookup_key(&load_text(reader, alias)?) == key {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn id_candidates(input: &str, anchors: &BTreeSet<Id>) -> (bool, BTreeSet<Id>) {
        if input.len() >= 4 && input.bytes().all(|b| b.is_ascii_hexdigit()) {
            if input.len() == 32 {
                let exact = Id::from_hex(input)
                    .filter(|id| anchors.contains(id))
                    .into_iter()
                    .collect();
                return (true, exact);
            }
            if input.len() < 32 {
                return (
                    false,
                    anchors
                        .iter()
                        .copied()
                        .filter(|id| format!("{id:x}").starts_with(input))
                        .collect(),
                );
            }
        }
        (false, BTreeSet::new())
    }

    fn selector_outcome(
        settled: BTreeSet<Id>,
        forked: BTreeSet<Id>,
        retired: BTreeSet<Id>,
    ) -> SelectorOutcome {
        if !forked.is_empty() {
            return SelectorOutcome::Forked {
                forked: forked.into_iter().collect(),
                settled: settled.into_iter().collect(),
            };
        }
        let settled: Vec<Id> = settled.into_iter().collect();
        match settled.as_slice() {
            [] if !retired.is_empty() => SelectorOutcome::Invalid(format!(
                "the only match is retired and therefore not addressable: {} (`relations unretire` to restore it)",
                fmt_ids(&retired.into_iter().collect::<Vec<_>>())
            )),
            [] => SelectorOutcome::Missing,
            [id] => SelectorOutcome::Unique(*id),
            ids => SelectorOutcome::Ambiguous(ids.to_vec()),
        }
    }

    pub fn resolve_person<Store, P>(
        reader: &Store,
        facts: &P,
        input: &str,
        include_retired: bool,
    ) -> Result<SelectorOutcome, String>
    where
        Store: BlobStoreGet + ?Sized,
        P: TriblePattern,
    {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Ok(SelectorOutcome::Invalid("empty selector".to_owned()));
        }
        let anchors = person_anchors(facts);
        let normalized = trimmed.to_ascii_lowercase();
        let (exact_id, id_matches) = id_candidates(&normalized, &anchors);
        if exact_id && id_matches.is_empty() {
            return Ok(SelectorOutcome::Missing);
        }

        let key = lookup_key(trimmed);
        let mut settled = BTreeSet::new();
        let mut forked = BTreeSet::new();
        let mut retired = BTreeSet::new();
        for person in anchors {
            if exact_id && !id_matches.contains(&person) {
                continue;
            }
            let profile_state = profile_head(facts, person);
            if matches!(profile_state, Head::Missing) {
                return Err(format!("person {person:x} has no profile snapshot"));
            }
            let label_matches = id_matches.contains(&person)
                || match &profile_state {
                    Head::Unique(id) => {
                        let (label, aliases) = profile_label_and_aliases(facts, *id)?;
                        profile_matches(reader, label, &aliases, &key)?
                    }
                    Head::Forked(heads) => {
                        let mut matched = false;
                        for &head in heads {
                            let (label, aliases) = profile_label_and_aliases(facts, head)?;
                            if profile_matches(reader, label, &aliases, &key)? {
                                matched = true;
                                break;
                            }
                        }
                        matched
                    }
                    Head::Missing => false,
                };
            if !id_matches.contains(&person) && (exact_id || !label_matches) {
                continue;
            }
            let lifecycle_state = lifecycle_head(facts, person);
            let retired_state = retired_verdict(facts, person, &lifecycle_state)?;
            if !include_retired && retired_state == Some(true) {
                retired.insert(person);
                continue;
            }
            if matches!(profile_state, Head::Forked(_)) || retired_state.is_none() {
                forked.insert(person);
                continue;
            }
            settled.insert(person);
        }
        Ok(selector_outcome(settled, forked, retired))
    }
}

// ---------------------------------------------------------------------------
// Renderers (byte-for-byte parity with `faculties::habits::render`)
// ---------------------------------------------------------------------------

fn render_shown_reading(habit: &Habit, superseded: bool, out: &mut String) {
    writeln!(out, "label:       {}", habit.label).unwrap();
    writeln!(out, "id:          {:x}", habit.id).unwrap();
    writeln!(out, "personas:    {}", persona_targets(&habit.personas)).unwrap();
    writeln!(
        out,
        "definition:  {}",
        if superseded { "superseded" } else { "live" }
    )
    .unwrap();
    writeln!(out, "condition:   {}", habit.condition).unwrap();
    writeln!(out, "nudge:\n{}", habit.nudge).unwrap();
    match &habit.script {
        Some(script) => writeln!(
            out,
            "script:      {} ({} bytes, carried in the pile)",
            script.digest(),
            script.bytes.len()
        )
        .unwrap(),
        None => writeln!(out, "script:      none").unwrap(),
    }
    writeln!(
        out,
        "supersedes:  {}",
        if habit.supersedes.is_empty() {
            "none".to_owned()
        } else {
            fmt_ids(&habit.supersedes)
        }
    )
    .unwrap();
}

// ---------------------------------------------------------------------------
// MCP tool entrypoints
// ---------------------------------------------------------------------------

fn add(host: &Host) -> Result<String, String> {
    host.only_arguments(&[
        "label",
        "when",
        "nudge",
        "script",
        "script_file_id",
        "script_path",
        "supersedes",
        "personas",
    ])?;
    let label = required_string(host, "label")?;
    let when = required_string(host, "when")?;
    let nudge = required_string(host, "nudge")?;
    let script_arg = host.string("script")?;
    let script_file_id = host.string("script_file_id")?;
    let script_path = host.string("script_path")?;
    let supersedes = host.strings("supersedes")?;
    let personas = host.strings("personas")?;

    let script_bytes: Option<Vec<u8>> = match (&script_arg, &script_file_id, &script_path) {
        (None, None, None) => None,
        (Some(text), None, None) => Some(text.as_bytes().to_vec()),
        (None, Some(file_id), None) => Some(read_script_file_id(host, file_id)?),
        (None, None, Some(path)) => {
            if !Path::new(path).is_absolute() {
                return Err(format!(
                    "path {path} must be absolute on the MCP server's host"
                ));
            }
            return Err("habit_add with script_path requires host file input preparation".to_owned());
        }
        _ => {
            return Err("supply exactly one of script or script_file_id or script_path".to_owned());
        }
    };

    let cooldown_secs = Condition::parse(when.trim())?.cooldown_secs;
    let carried = script_bytes
        .as_deref()
        .map(|bytes| (script_digest(bytes), bytes.len()));

    if !host.role_present(HABIT_SCOPE_ID)? {
        return Err("workspace collection role habit is unconfigured".to_owned());
    }

    let mut targets = Vec::new();
    let mut labels = Vec::new();
    for input in &personas {
        let trimmed = input.trim();
        match Id::from_hex(trimmed) {
            Some(id) => targets.push(id),
            None => labels.push(trimmed),
        }
    }
    if !labels.is_empty() {
        if !host.role_present(RELATIONS_SCOPE_ID)? {
            return Err("workspace collection role relations is unconfigured".to_owned());
        }
        let rel_facts = host.facts(RELATIONS_SCOPE_ID);
        let texts = host.texts();
        for person_label in labels {
            targets.push(
                relations::resolve_person(&texts, &rel_facts, person_label, true)?
                    .require_unique("persona", person_label)?,
            );
        }
    }
    targets.sort_unstable();
    targets.dedup();

    let habit_facts = host.facts(HABIT_SCOPE_ID);
    let texts = host.texts();
    let definitions = decode_definitions(&texts, projected_definitions(&habit_facts))?;
    let superseded = superseded_definition_ids(&habit_facts);
    let mut retiring = supersedes
        .iter()
        .map(|s| resolve_predecessor(&definitions, s))
        .collect::<Result<Vec<_>, _>>()?;
    retiring.sort_unstable();
    retiring.dedup();

    let (fragment, id) = habit_fragment(&label, &when, &nudge, script_bytes, &retiring, &targets)?;
    let already_present = definitions.iter().any(|habit| habit.id == id);
    let sharing: Vec<Id> = definitions
        .iter()
        .filter(|habit| !superseded.contains(&habit.id))
        .filter(|habit| {
            habit.id != id
                && habit.label.eq_ignore_ascii_case(label.trim())
                && !retiring.contains(&habit.id)
        })
        .map(|habit| habit.id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    if !already_present {
        host.stage_fragment(HABIT_SCOPE_ID, &fragment)?;
    }

    let mut out = String::new();
    if already_present {
        writeln!(out, "Habit already present [{id:x}]").unwrap();
        writeln!(out, "  personas: {}", persona_targets(&targets)).unwrap();
        return Ok(out);
    }
    let carried_text = carried
        .as_ref()
        .map(|(digest, len)| {
            format!(
                " · script {} ({len} bytes, carried in the pile)",
                &digest[..8]
            )
        })
        .unwrap_or_default();
    writeln!(
        out,
        "added {} [{id:x}] · cooldown {cooldown_secs}s{carried_text}",
        label.trim()
    )
    .unwrap();
    writeln!(out, "  personas: {}", persona_targets(&targets)).unwrap();
    for pred in &retiring {
        writeln!(out, "  supersedes [{pred:x}]").unwrap();
    }
    if !sharing.is_empty() {
        writeln!(
            out,
            "  note: {} other live Habit(s) share this label and remain live: {}",
            sharing.len(),
            fmt_ids(&sharing)
        )
        .unwrap();
        writeln!(
            out,
            "        add `--supersedes <id>` if this revision replaces one."
        )
        .unwrap();
    }
    Ok(out)
}

fn show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["habit"])?;
    let selector = required_string(host, "habit")?;
    if !host.role_present(HABIT_SCOPE_ID)? {
        return Err("workspace collection role habit is unconfigured".to_owned());
    }
    let facts = host.facts(HABIT_SCOPE_ID);
    let definitions = decode_definitions(&host.texts(), projected_definitions(&facts))?;
    let superseded = superseded_definition_ids(&facts);
    let id = select_habit(&definitions, &superseded, &selector, true)?.id;
    let is_superseded = superseded.contains(&id);
    let mut readings = definitions.into_iter().filter(|habit| habit.id == id);
    let primary = readings.next().expect("the selected id has a reading");
    let alternatives: Vec<Habit> = readings.collect();

    let mut out = String::new();
    render_shown_reading(&primary, is_superseded, &mut out);
    let total = alternatives.len() + 1;
    for (index, habit) in alternatives.iter().enumerate() {
        writeln!(out).unwrap();
        writeln!(
            out,
            "reading {} of {total} (several values for one attribute; each is read)",
            index + 2
        )
        .unwrap();
        render_shown_reading(habit, is_superseded, &mut out);
    }
    Ok(out)
}

fn done(host: &Host) -> Result<String, String> {
    host.only_arguments(&["habit"])?;
    let selector = required_string(host, "habit")?;
    if !host.role_present(HABIT_SCOPE_ID)? {
        return Err("workspace collection role habit is unconfigured".to_owned());
    }
    let facts = host.facts(HABIT_SCOPE_ID);
    let definitions = decode_definitions(&host.texts(), projected_definitions(&facts))?;
    let superseded = superseded_definition_ids(&facts);
    let habit = select_habit(&definitions, &superseded, &selector, false)?.clone();
    let now = host.now_tai()?;
    let (fragment, event) = completion_fragment(habit.id, now)?;
    host.stage_fragment(HABIT_SCOPE_ID, &fragment)?;
    Ok(format!("done {} [{event:x}]\n", habit.label))
}

fn set_state(host: &Host, desired: DeclaredState) -> Result<String, String> {
    host.only_arguments(&["habit"])?;
    let selector = required_string(host, "habit")?;
    if !host.role_present(HABIT_SCOPE_ID)? {
        return Err("workspace collection role habit is unconfigured".to_owned());
    }
    let facts = host.facts(HABIT_SCOPE_ID);
    let definitions = decode_definitions(&host.texts(), projected_definitions(&facts))?;
    let superseded = superseded_definition_ids(&facts);
    let habit = select_habit(&definitions, &superseded, &selector, false)?.clone();
    let current = activation(&facts, habit.id);
    if current.declared() == Some(desired) {
        return Ok(format!("{} already {}\n", habit.label, desired.as_str()));
    }
    let now = host.now_tai()?;
    let (fragment, id) = state_fragment(habit.id, desired, &current.head_ids(), now)?;
    host.stage_fragment(HABIT_SCOPE_ID, &fragment)?;
    Ok(format!("{} {} [{id:x}]\n", desired.as_str(), habit.label))
}

fn pause(host: &Host) -> Result<String, String> {
    set_state(host, DeclaredState::Paused)
}

fn resume(host: &Host) -> Result<String, String> {
    set_state(host, DeclaredState::Active)
}

fn check(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    let collection_raw = host
        .role_collection(HABIT_SCOPE_ID)?
        .ok_or_else(|| "workspace collection role habit is unconfigured".to_owned())?;
    let collection_hex = hex_encode_upper(&collection_raw);

    let facts = host.facts(HABIT_SCOPE_ID);
    let texts = host.texts();

    let mut notes = Vec::new();
    let known = definition_ids(&facts);
    let superseded = superseded_definition_ids(&facts);

    let unread = ids_of_kind(&facts, KIND_HABIT_ID).difference(&known).count();
    if unread > 0 {
        notes.push(format!(
            "{unread} Habit-tagged entit(ies) carry no complete text label, condition and \
             nudge, so no reader takes them for definitions"
        ));
    }

    let mut scripted = 0usize;
    for &habit in &known {
        let labels: BTreeSet<[u8; 32]> = find!(
            value: TextHandle,
            pattern!(&facts, [{ habit @ attrs::label: ?value }])
        )
        .map(|value| value.raw)
        .collect();
        let conditions: BTreeSet<[u8; 32]> = find!(
            value: TextHandle,
            pattern!(&facts, [{ habit @ attrs::condition: ?value }])
        )
        .map(|value| value.raw)
        .collect();
        let nudges: BTreeSet<[u8; 32]> = find!(
            value: TextHandle,
            pattern!(&facts, [{ habit @ attrs::nudge: ?value }])
        )
        .map(|value| value.raw)
        .collect();
        let scripts: BTreeSet<[u8; 32]> = find!(
            value: ScriptHandle,
            pattern!(&facts, [{ habit @ attrs::script: ?value }])
        )
        .map(|value| value.raw)
        .collect();
        if !scripts.is_empty() {
            scripted += 1;
        }
        for (count, field) in [
            (labels.len(), "labels"),
            (conditions.len(), "conditions"),
            (nudges.len(), "nudges"),
            (scripts.len(), "scripts"),
        ] {
            if count > 1 {
                notes.push(format!(
                    "definition {habit:x} has {count} {field}; each combination is read as \
                     its own reading, and the intention is due when any reading is"
                ));
            }
        }
    }

    for raw in projected_definitions(&facts) {
        let id = raw.id;
        let history = if superseded.contains(&id) {
            " (superseded)"
        } else {
            ""
        };
        let habit = match try_decode_definition(&texts, raw) {
            Ok(decoded) => decoded,
            Err(error) => {
                notes.push(format!(
                    "definition {id:x}{history} cannot be read here: {error}"
                ));
                continue;
            }
        };
        match Condition::parse(&habit.condition) {
            Ok(condition) => {
                if let Err(error) = check_script_agreement(
                    &condition,
                    habit.script.is_some(),
                    &format!("definition {id:x}{history}"),
                ) {
                    notes.push(format!("{error}; `habit list` reports it as an error"));
                }
            }
            Err(error) => notes.push(format!(
                "definition {id:x}{history} condition {:?} does not parse ({error}); \
                 `habit list` shows it BROKEN",
                habit.condition
            )),
        }
    }

    let reachable = |habit: &Id| known.contains(habit) || superseded.contains(habit);
    let mut completions = BTreeSet::new();
    let mut waiting_completions = BTreeMap::<Id, BTreeSet<Id>>::new();
    let mut untimed = BTreeSet::new();
    for (id, habit, completed_at) in find!(
        (id: Id, habit: Id, completed_at: IntervalValue),
        pattern!(&facts, [{ ?id @
            metadata::tag: &KIND_DONE_ID,
            attrs::of: ?habit,
            metadata::created_at: ?completed_at,
        }])
    ) {
        completions.insert(id);
        if interval_second(completed_at).is_none() {
            untimed.insert(id);
        }
        if !reachable(&habit) {
            waiting_completions.entry(habit).or_default().insert(id);
        }
    }
    for (habit, events) in &waiting_completions {
        notes.push(format!(
            "{} completion(s) name {habit:x}, no known definition yet; they count once it \
             arrives",
            events.len()
        ));
    }
    for id in &untimed {
        notes.push(format!(
            "completion {id:x} has a time that does not decode as an interval; readers skip it"
        ));
    }

    let mut assertions = BTreeSet::new();
    let mut tracks = BTreeSet::new();
    let mut waiting_assertions = BTreeMap::<Id, BTreeSet<Id>>::new();
    let mut unknown = BTreeSet::new();
    for (id, habit, state) in find!(
        (id: Id, habit: Id, state: TextHandle),
        pattern!(&facts, [{ ?id @
            metadata::tag: &KIND_STATE_ID,
            attrs::of: ?habit,
            attrs::state: ?state,
            metadata::created_at: _?asserted_at,
        }])
    ) {
        assertions.insert(id);
        tracks.insert(habit);
        if DeclaredState::from_handle(state).is_none() {
            unknown.insert(id);
        }
        if !reachable(&habit) {
            waiting_assertions.entry(habit).or_default().insert(id);
        }
    }
    for (habit, events) in &waiting_assertions {
        notes.push(format!(
            "{} state assertion(s) name {habit:x}, no known definition yet; they apply once \
             it arrives",
            events.len()
        ));
    }
    for id in &unknown {
        notes.push(format!(
            "state assertion {id:x} declares a state this reader does not know; readers skip it"
        ));
    }
    for habit in &tracks {
        let track_assertions = state_assertions(&facts, *habit);
        let track: BTreeSet<Id> = track_assertions.iter().map(|a| a.id).collect();
        for assertion in &track_assertions {
            for predecessor in &assertion.predecessors {
                if !track.contains(predecessor) {
                    notes.push(format!(
                        "state assertion {:x} cites predecessor {predecessor:x}, not in this \
                         view; it is already superseded if it arrives",
                        assertion.id
                    ));
                }
            }
        }
        if !track.is_empty() && activation(&facts, *habit).head_ids().is_empty() {
            notes.push(format!(
                "state track for {habit:x} has no maximal assertion (a predecessor cycle); it \
                 declares nothing until an assertion cites it"
            ));
        }
    }

    for note in &notes {
        host.note(note);
    }

    Ok(format!(
        "Habit collection {collection_hex} (scope {:X}): {} definitions ({} live, {} carrying their own script), {} completions, {} state assertions read\n",
        HABIT_SCOPE_ID,
        known.len(),
        known.difference(&superseded).count(),
        scripted,
        completions.len(),
        assertions.len(),
    ))
}
