//! Pure-pile Zooid tools (`zooid_list`, `zooid_show`, `zooid_brief`,
//! `zooid_despawn`) as a native Rust guest.
//!
//! Leaves host-key `zooid_spawn` (`here: true` / `local_host()` / `slot_workdir`)
//! and `zooid_goal` (which delegates to `spawn`) on built-in Rust.
//!
//! Compiles `faculties/src/schemas/spawn.rs`, `faculties/src/schemas/relations.rs`,
//! `faculties/src/schemas/blockdag.rs`, and `faculties/src/schemas/quota.rs`
//! directly via `#[path]` (zero new `RustDepKit` crates, zero host-ABI changes)
//! and preserves exact open-world TribleSpace Zooid semantics: tolerant
//! partial-cover reads on `zooid_list`/`zooid_show`, strict complete-view gating
//! on `zooid_brief`/`zooid_despawn`, active Relations persona resolution
//! (including agreed forked lifecycle heads), brief/declaration lineage DAG
//! heads & fork-joining, idempotent no-op writes, spawner-or-self despawn vs
//! third-party plain rest, non-poisoning missing-blob probes via
//! `OP_TRY_GET_BLOB`, and byte-for-byte parity with hosted
//! `faculties::spawn::mcp::Zooid`.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use erlkonig_guest::{Host, HostTexts};
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::macros::{entity, exists, find, pattern};
use triblespace::prelude::{
    blobencodings::UTF8String,
    inlineencodings::{self, Handle, NsTAIInterval, U256BE},
    ExclusiveId, Fragment, Inline,
};

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/spawn.rs"]
mod spawn_schema;

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/relations.rs"]
mod relations_schema;

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/blockdag.rs"]
mod blockdag_schema;

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/quota.rs"]
mod quota_schema;

/// Minimal legacy Archive `author` pin at `crate::schemas::archive::archive`
/// so `relations.rs` and `blockdag.rs` compiled via `#[path]` resolve it.
mod schemas {
    pub mod archive {
        pub mod archive {
            use triblespace::prelude::inlineencodings::GenId;
            use triblespace::prelude::*;
            attributes! {
                "838CC157FFDD37C6AC7CC5A472E43ADB" unsafe as pub author: GenId;
            }
        }
    }
}

/// Minimal Imagine token-usage attributes (explicit-anchor form; zero `unsafe as`).
mod imagine_attrs {
    use triblespace::prelude::inlineencodings::U256BE;
    use triblespace::prelude::*;
    attributes! {
        "33D5D7BBBE5DC559DEB546691A16D9F1" as pub input_tokens: U256BE;
        "7C5CBEBD1CC691DC466592869A339668" as pub output_tokens: U256BE;
    }
}

use blockdag_schema::source_projection;
use quota_schema::quota as quota_attrs;
use relations_schema::{
    lifecycle, profile, DEFAULT_SCOPE_ID as RELATIONS_SCOPE_ID, KIND_PERSON_ID,
    KIND_PERSON_LIFECYCLE, KIND_PERSON_PROFILE,
};
use schemas::archive::archive as archive_attrs;
use spawn_schema::{
    spawn as attrs, DEFAULT_SCOPE_ID as SPAWN_SCOPE_ID, KIND_BRIEF, KIND_DECLARATION,
    KIND_OCCURRENCE, KIND_OUTCOME, KIND_REQUEST, KIND_RUN, KIND_SPAWN, OUTCOME_ACCEPTED,
    OUTCOME_REFUSED, OUTCOME_RUNNING, OUTCOME_TERMINAL, PLACE_ANY_HOST, PLACE_AT_REST,
    TAG_ADDRESSED_ONLY, TAG_COMPACTED_RUN, TAG_CONTEXT_FULL_RUN, TAG_DESPAWN,
    TAG_HOOK_ENDED_TURN_RUN, TAG_LIMIT_ENDED_RUN, TAG_PARENT_STOPPED_RUN,
    TAG_PROVIDER_ERROR_RUN, TAG_RESIDENT_RUN, TAG_SCHEDULED, TAG_STOPPED_UNEXITED_RUN,
    TAG_TASK_UNFINISHED_RUN,
};

type TextHandle = Inline<Handle<UTF8String>>;
type IntervalValue = Inline<NsTAIInterval>;
type HostKey = Inline<inlineencodings::ED25519PublicKey>;
type DigestValue = Inline<inlineencodings::Hash<inlineencodings::Blake3>>;

const NANOS_PER_SECOND: i128 = 1_000_000_000;
const SECS_PER_DAY: i128 = 86_400;
const UNIX_DAYS_1900_01_01: i128 = -25_567;
const SIGN_BIT: u128 = 1u128 << 127;

const SHOWN_LATEST: usize = 3;
const TIMEOUT_RESULT: &str = "timeout";
const RUNTIME_LIMIT_NOTE: &str = "stopped at its runtime limit";

const CONSONANTS: &[u8; 16] = b"bdfghjklmnprstvz";
const VOWELS: &[u8; 4] = b"aiou";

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
    "erlkonig_zooid_list" => zooid_list,
    "erlkonig_zooid_show" => zooid_show,
    "erlkonig_zooid_brief" => zooid_brief,
    "erlkonig_zooid_despawn" => zooid_despawn,
}

// ---------------------------------------------------------------------------
// Formatting, proquint & pure-Rust TAI -> UTC calendar helpers
// ---------------------------------------------------------------------------

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn host_text(host: HostKey) -> String {
    hex_encode(&host.raw)
}

fn handle_text(handle: TextHandle) -> String {
    format!("blake3:{}", hex_encode(&handle.raw))
}

fn text_handle(text: &str) -> TextHandle {
    Fragment::empty().put::<UTF8String, _>(text.to_owned())
}

fn proquint(word: u16) -> String {
    let c = |shift: u16| CONSONANTS[usize::from((word >> shift) & 0xF)] as char;
    let v = |shift: u16| VOWELS[usize::from((word >> shift) & 0x3)] as char;
    [c(12), v(10), c(6), v(4), c(0)].into_iter().collect()
}

fn proquints(bytes: &[u8]) -> String {
    bytes
        .chunks(2)
        .map(|pair| proquint(u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)])))
        .collect::<Vec<_>>()
        .join("-")
}

fn name_for(brief: TextHandle) -> String {
    proquints(&brief.raw[..4])
}

fn join<T: std::fmt::Display>(values: &[T]) -> String {
    if values.is_empty() {
        return "-".to_owned();
    }
    values
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn fmt_ids(values: &[Id]) -> String {
    values
        .iter()
        .map(|id| format!("{id:x}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn ids(values: &[Id]) -> String {
    if values.is_empty() {
        "-".to_owned()
    } else {
        fmt_ids(values)
    }
}

fn i128_from_ordered_be(bytes: [u8; 16]) -> i128 {
    (u128::from_be_bytes(bytes) ^ SIGN_BIT) as i128
}

/// Decode an `NsTAIInterval` into `(from_tai_ns, to_tai_ns)`, returning `None`
/// when `from > to` (matching `hifitime`-backed `try_from_inline::<(Epoch, Epoch)>`).
fn decode_interval(value: IntervalValue) -> Option<(i128, i128)> {
    let from = i128_from_ordered_be(value.raw[0..16].try_into().ok()?);
    let to = i128_from_ordered_be(value.raw[16..32].try_into().ok()?);
    if from > to {
        return None;
    }
    Some((from, to))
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

fn days_since_1900(year: i32, month: u8, day: u8) -> i128 {
    days_from_civil_unix(year, month, day) - UNIX_DAYS_1900_01_01
}

/// Convert TAI nanoseconds since 1900-01-01T00:00:00 TAI into UTC Gregorian
/// `(year, month, day, hour, minute, second)`, matching `hifitime::Epoch::to_gregorian_utc()`.
fn tai_ns_to_gregorian_utc(tai_ns: i128) -> (i32, u8, u8, u8, u8, u8) {
    let mut offset = 0i128;
    for &(ly, lm, ld, secs) in LEAP_SECONDS {
        let transition_tai_ns = days_since_1900(ly, lm, ld) * SECS_PER_DAY * NANOS_PER_SECOND;
        if tai_ns >= transition_tai_ns {
            offset = secs;
        } else {
            break;
        }
    }
    let utc_secs_1900 = (tai_ns - offset * NANOS_PER_SECOND).div_euclid(NANOS_PER_SECOND);
    let unix_secs = utc_secs_1900 + UNIX_DAYS_1900_01_01 * SECS_PER_DAY;
    let unix_days = unix_secs.div_euclid(SECS_PER_DAY);
    let rem = unix_secs.rem_euclid(SECS_PER_DAY) as u32;
    let (y, mo, d) = civil_from_unix_days(unix_days);
    let h = (rem / 3600) as u8;
    let mi = ((rem % 3600) / 60) as u8;
    let s = (rem % 60) as u8;
    (y, mo, d, h, mi, s)
}

fn format_instant_tai_ns(tai_ns: i128) -> String {
    let (y, mo, d, h, mi, s) = tai_ns_to_gregorian_utc(tai_ns);
    if s == 0 {
        format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}Z")
    } else {
        format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
    }
}

/// Match `faculties::care::format_time`.
fn format_time(value: IntervalValue) -> String {
    let Some((from, to)) = decode_interval(value) else {
        return "?".to_owned();
    };
    if from == to {
        format_instant_tai_ns(from)
    } else {
        format!(
            "{}..{}",
            format_instant_tai_ns(from),
            format_instant_tai_ns(to)
        )
    }
}

fn earliest(times: &[IntervalValue]) -> i128 {
    times
        .iter()
        .map(|at| decode_interval(*at).map(|(start, _)| start).unwrap_or(i128::MIN))
        .min()
        .unwrap_or(i128::MIN)
}

/// Non-poisoning blob text lookup matching `faculties::spawn::operations::read_text`.
fn read_text(texts: &HostTexts<'_>, handle: TextHandle) -> Option<String> {
    match texts.try_get_raw(handle.raw) {
        Ok(Some(bytes)) => std::str::from_utf8(bytes.as_ref()).ok().map(str::to_owned),
        _ => None,
    }
}

fn read_texts(texts: &HostTexts<'_>, handles: Vec<TextHandle>) -> Vec<String> {
    handles
        .into_iter()
        .map(|handle| read_text(texts, handle).unwrap_or_else(|| handle_text(handle)))
        .collect()
}

fn counts(values: Vec<Inline<U256BE>>) -> Vec<u64> {
    values
        .into_iter()
        .filter_map(|value| value.try_from_inline::<u64>().ok())
        .collect()
}

// ---------------------------------------------------------------------------
// Relations active-persona resolution (matching `Relations::person_state`)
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
                Self::Invalid(reason) => {
                    Err(format!("invalid {kind} selector '{input}': {reason}"))
                }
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

    pub fn person_is_retired<P: TriblePattern>(facts: &P, person: Id) -> Result<bool, String> {
        let state = lifecycle_head(facts, person);
        match retired_verdict(facts, person, &state)? {
            Some(retired) => Ok(retired),
            None => Err(format!("person {person:x} has unreconciled lifecycle state")),
        }
    }
}

fn active_persona(host: &Host, persona: &str) -> Result<Id, String> {
    if !host.role_present(RELATIONS_SCOPE_ID)? {
        return Err("workspace collection role relations is unconfigured".to_owned());
    }
    host.require_complete(RELATIONS_SCOPE_ID)?;
    let rel_facts = host.facts(RELATIONS_SCOPE_ID);
    let texts = host.texts();
    match relations::resolve_person(&texts, &rel_facts, persona, true)? {
        relations::SelectorOutcome::Missing => Err(format!("no persona matches {persona}")),
        outcome => {
            let id = outcome.require_unique("person", persona)?;
            if relations::person_is_retired(&rel_facts, id)? {
                return Err(format!("persona {persona} is retired"));
            }
            Ok(id)
        }
    }
}

// ---------------------------------------------------------------------------
// Spawn views (declarations, brief revisions, occurrences, runs, requests)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Place {
    Host(HostKey),
    AnyHost,
    Rest,
}

#[derive(Clone, Debug)]
struct Declaration {
    rights: Option<spawn_schema::Rights>,
    id: Id,
    host: Vec<HostKey>,
    place: Vec<Id>,
    model_spec: Vec<Id>,
    provider: Vec<String>,
    effort: Vec<String>,
    relative_workdir: Vec<String>,
    scheduled: bool,
    addressed_only: bool,
    cover_percent: Vec<f64>,
    window: Vec<u64>,
    author: Vec<Id>,
    declared_at: Vec<IntervalValue>,
    host_label: Vec<String>,
    model_label: Vec<String>,
    reason: Vec<String>,
    despawn: bool,
    report: Vec<String>,
}

impl Declaration {
    fn single_place(&self) -> Result<Place, String> {
        match (self.host.as_slice(), self.place.as_slice()) {
            ([host], []) => Ok(Place::Host(*host)),
            ([], [place]) if *place == PLACE_ANY_HOST => Ok(Place::AnyHost),
            ([], [place]) if *place == PLACE_AT_REST => Ok(Place::Rest),
            ([], []) => Err(format!("declaration {:x} names no place", self.id)),
            ([], [place]) => Err(format!(
                "declaration {:x} names a place this build does not know ({place:x})",
                self.id
            )),
            _ => Err(format!(
                "declaration {:x} names several places: {}",
                self.id,
                self.describe_place()
            )),
        }
    }

    fn says_plain_rest(&self) -> bool {
        self.single_place().is_ok_and(|own| own == Place::Rest)
            && self.model_spec.is_empty()
            && self.provider.is_empty()
            && self.effort.is_empty()
            && self.relative_workdir.is_empty()
            && !self.scheduled
            && !self.addressed_only
            && self.cover_percent.is_empty()
            && self.window.is_empty()
    }

    fn describe_place(&self) -> String {
        let mut places: Vec<String> = self
            .host
            .iter()
            .map(|host| match self.host_label.as_slice() {
                [] => format!("host {}", host_text(*host)),
                labels => format!("host {} ({})", host_text(*host), join(labels)),
            })
            .collect();
        places.extend(self.place.iter().map(|place| match *place {
            PLACE_ANY_HOST => "any host".to_owned(),
            PLACE_AT_REST => "at rest".to_owned(),
            other => format!("place {other:x}, unknown here"),
        }));
        join(&places)
    }
}

fn declared_ids<P: TriblePattern>(facts: &P, zooid: Id) -> BTreeSet<Id> {
    find!(
        declaration: Id,
        pattern!(facts, [{ ?declaration @
            metadata::tag: KIND_DECLARATION,
            attrs::zooid: zooid,
        }])
    )
    .collect()
}

fn declaration_heads<P: TriblePattern>(facts: &P, zooid: Id) -> BTreeSet<Id> {
    let followed: BTreeSet<Id> = find!(
        (later: Id, earlier: Id),
        pattern!(facts, [{ ?later @
            metadata::tag: KIND_DECLARATION,
            attrs::zooid: zooid,
            attrs::follows: ?earlier,
        }])
    )
    .filter(|(later, earlier)| later != earlier)
    .map(|(_, earlier)| earlier)
    .collect();
    declared_ids(facts, zooid)
        .difference(&followed)
        .copied()
        .collect()
}

fn declaration_view<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    id: Id,
) -> Declaration {
    Declaration {
        rights: spawn_schema::Rights::read_from(facts,id),
        addressed_only: exists!(pattern!(facts, [{ id @ metadata::tag: TAG_ADDRESSED_ONLY }])),
        scheduled: exists!(pattern!(facts, [{ id @ metadata::tag: TAG_SCHEDULED }])),
        id,
        host: find!(host: HostKey, pattern!(facts, [{ id @ attrs::host: ?host }])).collect(),
        place: find!(place: Id, pattern!(facts, [{ id @ attrs::place: ?place }])).collect(),
        model_spec: find!(spec: Id, pattern!(facts, [{ id @ attrs::model_spec: ?spec }])).collect(),
        provider: read_texts(
            texts,
            find!(text: TextHandle, pattern!(facts, [{ id @ attrs::provider: ?text }])).collect(),
        ),
        effort: read_texts(
            texts,
            find!(text: TextHandle, pattern!(facts, [{ id @ attrs::effort: ?text }])).collect(),
        ),
        relative_workdir: read_texts(
            texts,
            find!(text: TextHandle, pattern!(facts, [{ id @ attrs::relative_workdir: ?text }]))
                .collect(),
        ),
        cover_percent: find!(
            percent: f64,
            pattern!(facts, [{ id @ attrs::cover_percent: ?percent }])
        )
        .collect(),
        window: counts(
            find!(
                window: Inline<U256BE>,
                pattern!(facts, [{ id @ attrs::window: ?window }])
            )
            .collect(),
        ),
        author: find!(who: Id, pattern!(facts, [{ id @ archive_attrs::author: ?who }])).collect(),
        declared_at: find!(
            at: IntervalValue,
            pattern!(facts, [{ id @ metadata::created_at: ?at }])
        )
        .collect(),
        host_label: read_texts(
            texts,
            find!(text: TextHandle, pattern!(facts, [{ id @ attrs::host_label: ?text }])).collect(),
        ),
        model_label: read_texts(
            texts,
            find!(text: TextHandle, pattern!(facts, [{ id @ attrs::model: ?text }])).collect(),
        ),
        reason: read_texts(
            texts,
            find!(text: TextHandle, pattern!(facts, [{ id @ attrs::reason: ?text }])).collect(),
        ),
        despawn: exists!(pattern!(facts, [{ id @ metadata::tag: TAG_DESPAWN }])),
        report: read_texts(
            texts,
            find!(text: TextHandle, pattern!(facts, [{ id @ attrs::report: ?text }])).collect(),
        ),
    }
}

struct Declared {
    heads: Vec<Declaration>,
    followed: usize,
}

fn declared_view<P: TriblePattern>(facts: &P, texts: &HostTexts<'_>, zooid: Id) -> Declared {
    let heads = declaration_heads(facts, zooid);
    Declared {
        followed: declared_ids(facts, zooid).len() - heads.len(),
        heads: heads
            .into_iter()
            .map(|id| declaration_view(facts, texts, id))
            .collect(),
    }
}

impl Declared {
    fn show(&self, out: &mut String) {
        if self.heads.is_empty() && self.followed > 0 {
            writeln!(
                out,
                "declares nothing now: each of its {} declaration(s) is followed by another",
                self.followed
            )
            .unwrap();
        }
        if self.heads.len() > 1 {
            writeln!(
                out,
                "{} declarations stand, none following the others; nothing follows from them \
                 until one does",
                self.heads.len()
            )
            .unwrap();
        }
        for head in &self.heads {
            let despawned = if head.despawn { "despawned, " } else { "" };
            write!(
                out,
                "declares: {despawned}{} (declaration {:x}",
                head.describe_place(),
                head.id
            )
            .unwrap();
            for at in &head.declared_at {
                write!(out, ", {}", format_time(*at)).unwrap();
            }
            if !head.author.is_empty() {
                write!(out, ", by {}", ids(&head.author)).unwrap();
            }
            writeln!(out, ")").unwrap();
            if let Some(rights) = &head.rights {
                writeln!(
                    out,
                    "  workspace roots: {} read, {} write, {} delegate",
                    rights.read.len(),
                    rights.write.len(),
                    rights.delegate.len()
                )
                .unwrap();
            }
            if !head.model_spec.is_empty() {
                writeln!(out, "  binds model: {}", ids(&head.model_spec)).unwrap();
            }
            if !head.model_label.is_empty() {
                writeln!(out, "  model label: {}", join(&head.model_label)).unwrap();
            }
            for (what, values) in [
                ("provider", &head.provider),
                ("effort", &head.effort),
                ("relative_workdir", &head.relative_workdir),
            ] {
                if !values.is_empty() {
                    writeln!(out, "  asks {what}: {}", join(values)).unwrap();
                }
            }
            if head.scheduled {
                writeln!(out, "  scheduled: one turn per run").unwrap();
            }
            if !head.cover_percent.is_empty() {
                let percents: Vec<String> = head
                    .cover_percent
                    .iter()
                    .map(|percent| format!("{percent}%"))
                    .collect();
                writeln!(out, "  asks cover: {}", join(&percents)).unwrap();
            }
            if !head.window.is_empty() {
                let windows: Vec<String> = head
                    .window
                    .iter()
                    .map(|window| window.to_string())
                    .collect();
                writeln!(out, "  asks window: {}", join(&windows)).unwrap();
            }
            for why in &head.reason {
                writeln!(out, "  why: {why}").unwrap();
            }
            match head.report.as_slice() {
                [] if head.despawn => writeln!(out, "  no report").unwrap(),
                [] => {}
                reports => {
                    for report in reports {
                        writeln!(out, "  --- despawn report").unwrap();
                        for line in report.lines() {
                            writeln!(out, "  {line}").unwrap();
                        }
                    }
                }
            }
        }
    }
}

fn placed_by<P: TriblePattern>(facts: &P, texts: &HostTexts<'_>, zooid: Id, author: Id) -> bool {
    declared_ids(facts, zooid).into_iter().any(|id| {
        let declaration = declaration_view(facts, texts, id);
        declaration.author.contains(&author)
            && !matches!(declaration.single_place(), Ok(Place::Rest))
    })
}

// --- Brief revisions ---

struct BriefRevision {
    id: Id,
    brief: Vec<TextHandle>,
    author: Vec<Id>,
    recorded_at: Vec<IntervalValue>,
    reason: Vec<String>,
}

impl BriefRevision {
    fn latest(&self) -> i128 {
        self.recorded_at
            .iter()
            .filter_map(|at| decode_interval(*at))
            .map(|(from, _)| from)
            .max()
            .unwrap_or(i128::MIN)
    }
}

fn brief_revisions<P: TriblePattern>(facts: &P, zooid: Id) -> BTreeSet<Id> {
    find!(
        revision: Id,
        pattern!(facts, [{ ?revision @ metadata::tag: KIND_BRIEF, attrs::zooid: zooid }])
    )
    .collect()
}

fn brief_heads<P: TriblePattern>(facts: &P, zooid: Id) -> BTreeSet<Id> {
    let followed: BTreeSet<Id> = find!(
        (later: Id, earlier: Id),
        pattern!(facts, [{ ?later @
            metadata::tag: KIND_BRIEF,
            attrs::zooid: zooid,
            attrs::follows: ?earlier,
        }])
    )
    .filter(|(later, earlier)| later != earlier)
    .map(|(_, earlier)| earlier)
    .collect();
    brief_revisions(facts, zooid)
        .difference(&followed)
        .copied()
        .collect()
}

fn revision_view<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    id: Id,
) -> BriefRevision {
    BriefRevision {
        id,
        brief: find!(text: TextHandle, pattern!(facts, [{ id @ attrs::brief: ?text }])).collect(),
        author: find!(who: Id, pattern!(facts, [{ id @ archive_attrs::author: ?who }])).collect(),
        recorded_at: find!(
            at: IntervalValue,
            pattern!(facts, [{ id @ metadata::created_at: ?at }])
        )
        .collect(),
        reason: read_texts(
            texts,
            find!(text: TextHandle, pattern!(facts, [{ id @ attrs::reason: ?text }])).collect(),
        ),
    }
}

struct Briefed {
    first: TextHandle,
    current: TextHandle,
    current_text: Option<String>,
    current_from: Option<Id>,
    heads: Vec<BriefRevision>,
    followed: usize,
}

impl Briefed {
    fn changed(&self) -> bool {
        self.current != self.first
    }

    fn current_head(&self) -> Option<&BriefRevision> {
        let from = self.current_from?;
        self.heads.iter().find(|head| head.id == from)
    }

    fn show(&self, out: &mut String) {
        let Some(head) = self.current_head() else {
            return;
        };
        let by = if head.author.is_empty() {
            "an unrecorded writer".to_owned()
        } else {
            ids(&head.author)
        };
        let at = if head.recorded_at.is_empty() {
            "an unrecorded time".to_owned()
        } else {
            join(
                &head
                    .recorded_at
                    .iter()
                    .map(|at| format_time(*at))
                    .collect::<Vec<_>>(),
            )
        };
        writeln!(
            out,
            "brief now: {} (changed {at} by {by}, revision {:x}; {} earlier revision(s))",
            handle_text(self.current),
            head.id,
            self.followed
        )
        .unwrap();
        for why in &head.reason {
            writeln!(out, "  why: {why}").unwrap();
        }
        if self.heads.len() > 1 {
            writeln!(
                out,
                "  {} brief revisions stand and none follows the others; the one recorded \
                 latest is current: {}",
                self.heads.len(),
                self.heads
                    .iter()
                    .map(|head| format!("{:x}", head.id))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
            .unwrap();
        }
    }
}

fn current_brief<'a>(
    first: TextHandle,
    heads: impl IntoIterator<Item = &'a BriefRevision>,
) -> (TextHandle, Option<Id>) {
    heads
        .into_iter()
        .flat_map(|head| head.brief.iter().map(move |brief| (head, *brief)))
        .max_by(|(a, a_brief), (b, b_brief)| {
            (a.latest(), a_brief.raw, a.id).cmp(&(b.latest(), b_brief.raw, b.id))
        })
        .map(|(head, brief)| (brief, Some(head.id)))
        .unwrap_or((first, None))
}

fn briefed_view<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    zooid: Id,
    first: TextHandle,
) -> Briefed {
    let heads: Vec<BriefRevision> = brief_heads(facts, zooid)
        .into_iter()
        .map(|id| revision_view(facts, texts, id))
        .collect();
    let (current, current_from) = current_brief(first, &heads);
    Briefed {
        first,
        current,
        current_text: read_text(texts, current),
        current_from,
        followed: brief_revisions(facts, zooid).len() - heads.len(),
        heads,
    }
}

// --- Occurrences ---

#[derive(Clone, Debug, Eq, PartialEq)]
enum Disposition {
    Pending,
    Superseded { by: Id },
    Started { runs: Vec<Id>, finished: bool },
}

struct Occurrence {
    id: Id,
    slot: Vec<String>,
    under: Vec<Id>,
    host: Vec<HostKey>,
    workdir: Vec<String>,
    submitted_at: Vec<IntervalValue>,
    disposition: Disposition,
}

impl Occurrence {
    fn slot_text(&self) -> String {
        join(&self.slot)
    }

    fn line(&self) -> String {
        let state = match &self.disposition {
            Disposition::Pending => "pending".to_owned(),
            Disposition::Superseded { by } => format!("superseded by {by:x}; it will not start"),
            Disposition::Started { runs, finished } => format!(
                "started by run {}{}",
                ids(runs),
                if *finished {
                    ", ended"
                } else {
                    ", not settled yet"
                }
            ),
        };
        let mut line = format!("occurrence {:x} slot {}: {state}", self.id, self.slot_text());
        if !self.workdir.is_empty() {
            line.push_str(&format!(
                "; directory {} on {}",
                join(&self.workdir),
                self.host
                    .iter()
                    .map(|host| host_text(*host))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !self.under.is_empty() {
            line.push_str(&format!("; under declaration {}", ids(&self.under)));
        }
        line
    }
}

fn occurrences_of<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    zooid: Id,
) -> Vec<Occurrence> {
    let occ_ids: BTreeSet<Id> = find!(
        occurrence: Id,
        pattern!(facts, [{ ?occurrence @
            metadata::tag: KIND_OCCURRENCE,
            attrs::zooid: zooid,
        }])
    )
    .collect();
    let mut occurrences: Vec<(i128, Occurrence)> = occ_ids
        .into_iter()
        .map(|id| {
            let submitted_at: Vec<IntervalValue> = find!(
                at: IntervalValue,
                pattern!(facts, [{ id @ metadata::created_at: ?at }])
            )
            .collect();
            let runs: Vec<Id> = find!(
                run: Id,
                pattern!(facts, [{ ?run @ metadata::tag: KIND_RUN, attrs::occurrence: id }])
            )
            .collect();
            let finished = !runs.is_empty()
                && runs.iter().all(|&run| {
                    find!(
                        at: IntervalValue,
                        pattern!(facts, [{ run @ metadata::finished_at: ?at }])
                    )
                    .next()
                    .is_some()
                });
            let occurrence = Occurrence {
                id,
                slot: read_texts(
                    texts,
                    find!(text: TextHandle, pattern!(facts, [{ id @ attrs::slot: ?text }]))
                        .collect(),
                ),
                under: find!(d: Id, pattern!(facts, [{ id @ attrs::under: ?d }])).collect(),
                host: find!(host: HostKey, pattern!(facts, [{ id @ attrs::host: ?host }]))
                    .collect(),
                workdir: read_texts(
                    texts,
                    find!(text: TextHandle, pattern!(facts, [{ id @ attrs::workdir: ?text }]))
                        .collect(),
                ),
                disposition: if runs.is_empty() {
                    Disposition::Pending
                } else {
                    Disposition::Started { runs, finished }
                },
                submitted_at,
            };
            (earliest(&occurrence.submitted_at), occurrence)
        })
        .collect();
    occurrences.sort_by_key(|(at, occurrence)| (*at, occurrence.id));
    let mut occurrences: Vec<Occurrence> = occurrences
        .into_iter()
        .map(|(_, occurrence)| occurrence)
        .collect();
    if let Some(newest) = occurrences.last().map(|occurrence| occurrence.id) {
        let count = occurrences.len();
        for occurrence in &mut occurrences[..count - 1] {
            if occurrence.disposition == Disposition::Pending {
                occurrence.disposition = Disposition::Superseded { by: newest };
            }
        }
    }
    occurrences
}

// --- Runs & past requests ---

#[allow(dead_code)]
struct RunView {
    id: Id,
    started: Option<IntervalValue>,
    brief: Vec<TextHandle>,
    finished: Vec<IntervalValue>,
    exit_code: Vec<u64>,
    result: Vec<String>,
    signal: Vec<String>,
    unit: Vec<String>,
    workdir: Vec<String>,
    effort: Vec<String>,
    persona: Vec<Id>,
    spawner: Vec<Id>,
    prompt: Vec<TextHandle>,
    wake: Vec<TextHandle>,
    report: Vec<TextHandle>,
    report_text: Option<String>,
    provider: Vec<String>,
    provider_reason: Vec<String>,
    account: Vec<String>,
    untinted: Vec<String>,
    lexical_fallback: Vec<String>,
    launched_by: Vec<String>,
    resumes: Vec<Id>,
    realises: Vec<Id>,
    previous_context: Vec<Id>,
    model: Vec<String>,
    model_unset: Vec<String>,
    message: Vec<Id>,
    settle_failure: Vec<String>,
    goal_note: Vec<Id>,
    request: Vec<Id>,
    input_tokens: Vec<u64>,
    cached_input_tokens: Vec<u64>,
    output_tokens: Vec<u64>,
    cost_usd: Vec<f64>,
    cover_sizing: Vec<String>,
    context_window: Vec<u64>,
    first_call_input_tokens: Vec<u64>,
    source_locator: Vec<String>,
    archive_end: Vec<u64>,
    archive_digest: Vec<DigestValue>,
    archive_withheld: Vec<u64>,
    archive_outcome: Vec<String>,
    archive_start: Vec<u64>,
    archive_imported: Vec<u64>,
    resident: bool,
    limit_ended: bool,
    provider_error_ended: bool,
    compacted: bool,
    context_full: bool,
    stopped_unexited: bool,
    parent_stopped: bool,
    hook_ended_turn: bool,
    task_unfinished: bool,
    context_occupancy: Vec<u64>,
    context_limit: Vec<u64>,
}

impl RunView {
    fn ended(&self) -> bool {
        !self.finished.is_empty()
    }
}

fn run_view<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    run: Id,
    started: IntervalValue,
) -> RunView {
    let report: Vec<TextHandle> =
        find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::report: ?handle }])).collect();
    RunView {
        id: run,
        started: Some(started),
        brief: find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::brief: ?handle }]))
            .collect(),
        finished: find!(
            at: IntervalValue,
            pattern!(facts, [{ run @ metadata::finished_at: ?at }])
        )
        .collect(),
        exit_code: counts(
            find!(
                code: Inline<U256BE>,
                pattern!(facts, [{ run @ attrs::exit_code: ?code }])
            )
            .collect(),
        ),
        result: read_texts(
            texts,
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::result: ?handle }]))
                .collect(),
        ),
        signal: read_texts(
            texts,
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::signal: ?handle }]))
                .collect(),
        ),
        unit: read_texts(
            texts,
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::unit: ?handle }])).collect(),
        ),
        workdir: read_texts(
            texts,
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::workdir: ?handle }]))
                .collect(),
        ),
        effort: read_texts(
            texts,
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::effort: ?handle }]))
                .collect(),
        ),
        persona: find!(id: Id, pattern!(facts, [{ run @ attrs::persona: ?id }])).collect(),
        spawner: find!(id: Id, pattern!(facts, [{ run @ archive_attrs::author: ?id }])).collect(),
        prompt: find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::prompt: ?handle }]))
            .collect(),
        wake: find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::wake: ?handle }])).collect(),
        report_text: report.first().and_then(|handle| read_text(texts, *handle)),
        report,
        provider: read_texts(
            texts,
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::provider: ?handle }]))
                .collect(),
        ),
        provider_reason: read_texts(
            texts,
            find!(
                handle: TextHandle,
                pattern!(facts, [{ run @ attrs::provider_reason: ?handle }])
            )
            .collect(),
        ),
        account: read_texts(
            texts,
            find!(handle: TextHandle, pattern!(facts, [{ run @ quota_attrs::account: ?handle }]))
                .collect(),
        ),
        untinted: read_texts(
            texts,
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::untinted: ?handle }]))
                .collect(),
        ),
        lexical_fallback: read_texts(
            texts,
            find!(
                handle: TextHandle,
                pattern!(facts, [{ run @ attrs::lexical_fallback: ?handle }])
            )
            .collect(),
        ),
        launched_by: read_texts(
            texts,
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::launched_by: ?handle }]))
                .collect(),
        ),
        resumes: find!(node: Id, pattern!(facts, [{ run @ attrs::resumes: ?node }])).collect(),
        realises: find!(id: Id, pattern!(facts, [{ run @ attrs::realises: ?id }])).collect(),
        previous_context: find!(id: Id, pattern!(facts, [{ run @ attrs::previous_life: ?id }]))
            .collect(),
        model: read_texts(
            texts,
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::model: ?handle }])).collect(),
        ),
        model_unset: read_texts(
            texts,
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::model_unset: ?handle }]))
                .collect(),
        ),
        message: find!(id: Id, pattern!(facts, [{ run @ attrs::message: ?id }])).collect(),
        settle_failure: read_texts(
            texts,
            find!(
                handle: TextHandle,
                pattern!(facts, [{ run @ attrs::settle_failure: ?handle }])
            )
            .collect(),
        ),
        goal_note: find!(id: Id, pattern!(facts, [{ run @ attrs::goal_note: ?id }])).collect(),
        request: find!(id: Id, pattern!(facts, [{ run @ attrs::request: ?id }])).collect(),
        input_tokens: counts(
            find!(
                count: Inline<U256BE>,
                pattern!(facts, [{ run @ imagine_attrs::input_tokens: ?count }])
            )
            .collect(),
        ),
        cached_input_tokens: counts(
            find!(
                count: Inline<U256BE>,
                pattern!(facts, [{ run @ attrs::cached_input_tokens: ?count }])
            )
            .collect(),
        ),
        output_tokens: counts(
            find!(
                count: Inline<U256BE>,
                pattern!(facts, [{ run @ imagine_attrs::output_tokens: ?count }])
            )
            .collect(),
        ),
        cost_usd: find!(cost: f64, pattern!(facts, [{ run @ attrs::cost_usd: ?cost }])).collect(),
        cover_sizing: read_texts(
            texts,
            find!(handle: TextHandle, pattern!(facts, [{ run @ attrs::cover_sizing: ?handle }]))
                .collect(),
        ),
        context_window: counts(
            find!(
                count: Inline<U256BE>,
                pattern!(facts, [{ run @ attrs::context_window: ?count }])
            )
            .collect(),
        ),
        first_call_input_tokens: counts(
            find!(
                count: Inline<U256BE>,
                pattern!(facts, [{ run @ attrs::first_call_input_tokens: ?count }])
            )
            .collect(),
        ),
        source_locator: read_texts(
            texts,
            find!(
                handle: TextHandle,
                pattern!(facts, [{ run @ source_projection::source_locator: ?handle }])
            )
            .collect(),
        ),
        archive_end: counts(
            find!(
                count: Inline<U256BE>,
                pattern!(facts, [{ run @ attrs::archive_end: ?count }])
            )
            .collect(),
        ),
        archive_digest: find!(
            digest: DigestValue,
            pattern!(facts, [{ run @ attrs::archive_digest: ?digest }])
        )
        .collect(),
        archive_withheld: counts(
            find!(
                count: Inline<U256BE>,
                pattern!(facts, [{ run @ attrs::archive_withheld: ?count }])
            )
            .collect(),
        ),
        archive_outcome: read_texts(
            texts,
            find!(
                handle: TextHandle,
                pattern!(facts, [{ run @ attrs::archive_outcome: ?handle }])
            )
            .collect(),
        ),
        archive_start: counts(
            find!(
                count: Inline<U256BE>,
                pattern!(facts, [{ run @ attrs::archive_start: ?count }])
            )
            .collect(),
        ),
        archive_imported: counts(
            find!(
                count: Inline<U256BE>,
                pattern!(facts, [{ run @ attrs::archive_imported: ?count }])
            )
            .collect(),
        ),
        resident: exists!(pattern!(facts, [{ run @ metadata::tag: TAG_RESIDENT_RUN }])),
        limit_ended: exists!(pattern!(facts, [{ run @ metadata::tag: TAG_LIMIT_ENDED_RUN }])),
        provider_error_ended: exists!(pattern!(
            facts,
            [{ run @ metadata::tag: TAG_PROVIDER_ERROR_RUN }]
        )),
        compacted: exists!(pattern!(facts, [{ run @ metadata::tag: TAG_COMPACTED_RUN }])),
        context_full: exists!(pattern!(facts, [{ run @ metadata::tag: TAG_CONTEXT_FULL_RUN }])),
        stopped_unexited: exists!(pattern!(
            facts,
            [{ run @ metadata::tag: TAG_STOPPED_UNEXITED_RUN }]
        )),
        parent_stopped: exists!(pattern!(
            facts,
            [{ run @ metadata::tag: TAG_PARENT_STOPPED_RUN }]
        )),
        hook_ended_turn: exists!(pattern!(
            facts,
            [{ run @ metadata::tag: TAG_HOOK_ENDED_TURN_RUN }]
        )),
        task_unfinished: exists!(pattern!(
            facts,
            [{ run @ metadata::tag: TAG_TASK_UNFINISHED_RUN }]
        )),
        context_occupancy: counts(
            find!(
                count: Inline<U256BE>,
                pattern!(facts, [{ run @ attrs::life_occupancy: ?count }])
            )
            .collect(),
        ),
        context_limit: counts(
            find!(
                count: Inline<U256BE>,
                pattern!(facts, [{ run @ attrs::life_limit: ?count }])
            )
            .collect(),
        ),
    }
}

struct OutcomeView {
    id: Id,
    kind: Id,
    at: Vec<IntervalValue>,
    run: Vec<Id>,
    reason: Vec<String>,
}

struct RequestView {
    id: Id,
    host: Vec<HostKey>,
    host_label: Vec<String>,
    provider: Vec<String>,
    effort: Vec<String>,
    previous: Vec<Id>,
    handoff: Vec<String>,
    cover_percent: Vec<f64>,
    spawner: Vec<Id>,
    requested_at: Vec<IntervalValue>,
    outcomes: Vec<OutcomeView>,
    runs: Vec<(Id, bool)>,
}

fn request_view<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    request: Id,
) -> RequestView {
    let mut outcomes: Vec<OutcomeView> = find!(
        (outcome: Id, kind: Id),
        pattern!(facts, [{ ?outcome @
            metadata::tag: KIND_OUTCOME,
            attrs::request: request,
            attrs::outcome: ?kind,
        }])
    )
    .map(|(outcome, kind)| OutcomeView {
        id: outcome,
        kind,
        at: find!(
            at: IntervalValue,
            pattern!(facts, [{ outcome @ metadata::created_at: ?at }])
        )
        .collect(),
        run: find!(id: Id, pattern!(facts, [{ outcome @ attrs::outcome_run: ?id }])).collect(),
        reason: read_texts(
            texts,
            find!(handle: TextHandle, pattern!(facts, [{ outcome @ attrs::reason: ?handle }]))
                .collect(),
        ),
    })
    .collect();
    outcomes.sort_by_key(|outcome| (earliest(&outcome.at), outcome.id));
    let runs = find!(
        run: Id,
        pattern!(facts, [{ ?run @ metadata::tag: KIND_RUN, attrs::request: request }])
    )
    .map(|run| {
        let ended = find!(
            at: IntervalValue,
            pattern!(facts, [{ run @ metadata::finished_at: ?at }])
        )
        .next()
        .is_some();
        (run, ended)
    })
    .collect();
    RequestView {
        id: request,
        host: find!(host: HostKey, pattern!(facts, [{ request @ attrs::host: ?host }])).collect(),
        host_label: read_texts(
            texts,
            find!(
                handle: TextHandle,
                pattern!(facts, [{ request @ attrs::host_label: ?handle }])
            )
            .collect(),
        ),
        provider: read_texts(
            texts,
            find!(handle: TextHandle, pattern!(facts, [{ request @ attrs::provider: ?handle }]))
                .collect(),
        ),
        effort: read_texts(
            texts,
            find!(handle: TextHandle, pattern!(facts, [{ request @ attrs::effort: ?handle }]))
                .collect(),
        ),
        previous: find!(id: Id, pattern!(facts, [{ request @ attrs::previous: ?id }])).collect(),
        handoff: read_texts(
            texts,
            find!(handle: TextHandle, pattern!(facts, [{ request @ attrs::handoff: ?handle }]))
                .collect(),
        ),
        cover_percent: find!(
            percent: f64,
            pattern!(facts, [{ request @ attrs::cover_percent: ?percent }])
        )
        .collect(),
        spawner: find!(id: Id, pattern!(facts, [{ request @ archive_attrs::author: ?id }]))
            .collect(),
        requested_at: find!(
            at: IntervalValue,
            pattern!(facts, [{ request @ metadata::created_at: ?at }])
        )
        .collect(),
        outcomes,
        runs,
    }
}

fn requests_of<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    zooid: Id,
) -> Vec<RequestView> {
    let mut requests: Vec<RequestView> = find!(
        request: Id,
        pattern!(facts, [{ ?request @ metadata::tag: KIND_REQUEST, attrs::zooid: zooid }])
    )
    .map(|request| request_view(facts, texts, request))
    .collect();
    requests.sort_by_key(|view| (earliest(&view.requested_at), view.id));
    requests
}

fn stored_names<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    spawn: Id,
) -> (Vec<String>, Vec<TextHandle>) {
    let mut names = Vec::new();
    let mut missing = Vec::new();
    for handle in find!(
        handle: TextHandle,
        pattern!(facts, [{ spawn @ attrs::name: ?handle }])
    ) {
        match read_text(texts, handle) {
            Some(text) => names.push(text),
            None => missing.push(handle),
        }
    }
    names.sort();
    names.dedup();
    (names, missing)
}

fn shown_names<P: TriblePattern>(facts: &P, texts: &HostTexts<'_>, spawn: Id) -> Vec<String> {
    let (mut names, missing) = stored_names(facts, texts, spawn);
    names.extend(missing.into_iter().map(handle_text));
    names.sort();
    names
}

struct SpawnView {
    id: Id,
    name: String,
    names: Vec<String>,
    origin_colony: Vec<Id>,
    brief: TextHandle,
    goal: Vec<Id>,
    goal_revision: Vec<Id>,
    declared: Declared,
    briefed: Briefed,
    runs: Vec<RunView>,
    occurrences: Vec<Occurrence>,
    requests: Vec<RequestView>,
}

fn spawn_view<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    spawn: Id,
    brief: TextHandle,
) -> SpawnView {
    let mut runs = find!(
        (run: Id, started: IntervalValue),
        pattern!(facts, [{ ?run @
            metadata::tag: KIND_RUN,
            attrs::of: spawn,
            metadata::started_at: ?started,
        }])
    )
    .collect::<Vec<_>>();
    runs.sort_by_key(|(run, started)| {
        let start = decode_interval(*started)
            .map(|(start, _)| start)
            .unwrap_or(i128::MIN);
        (start, *run)
    });
    let runs = runs
        .into_iter()
        .map(|(run, started)| run_view(facts, texts, run, started))
        .collect();
    let names = shown_names(facts, texts, spawn);
    SpawnView {
        id: spawn,
        name: if names.is_empty() {
            name_for(brief)
        } else {
            names.join(" | ")
        },
        names,
        origin_colony: find!(id: Id, pattern!(facts, [{ spawn @ attrs::origin_colony: ?id }]))
            .collect(),
        brief,
        goal: find!(id: Id, pattern!(facts, [{ spawn @ attrs::goal: ?id }])).collect(),
        goal_revision: find!(id: Id, pattern!(facts, [{ spawn @ attrs::goal_revision: ?id }]))
            .collect(),
        declared: declared_view(facts, texts, spawn),
        briefed: briefed_view(facts, texts, spawn, brief),
        runs,
        occurrences: occurrences_of(facts, texts, spawn),
        requests: requests_of(facts, texts, spawn),
    }
}

fn spawns_in<P: TriblePattern>(facts: &P, texts: &HostTexts<'_>) -> Vec<SpawnView> {
    let mut spawns: Vec<SpawnView> = find!(
        (spawn: Id, brief: TextHandle),
        pattern!(facts, [{ ?spawn @ metadata::tag: KIND_SPAWN, attrs::brief: ?brief }])
    )
    .map(|(spawn, brief)| spawn_view(facts, texts, spawn, brief))
    .collect();
    spawns.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    spawns
}

fn show_in<P: TriblePattern>(
    facts: &P,
    texts: &HostTexts<'_>,
    name: &str,
) -> Result<SpawnView, String> {
    let name_handle = text_handle(name.trim());
    let found = find!(
        (spawn: Id, brief: TextHandle),
        pattern!(facts, [{ ?spawn @
            metadata::tag: KIND_SPAWN,
            attrs::name: name_handle,
            attrs::brief: ?brief,
        }])
    )
    .collect::<Vec<_>>();
    match found.as_slice() {
        [] => Err(format!("no spawn is named {name}")),
        [(spawn, brief)] => Ok(spawn_view(facts, texts, *spawn, *brief)),
        several => Err(format!(
            "{} briefs share the name {name}: {}",
            several.len(),
            several
                .iter()
                .map(|(spawn, _)| format!("{spawn:x}"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

// ---------------------------------------------------------------------------
// End description & rendering (matching `faculties::spawn::operations`)
// ---------------------------------------------------------------------------

fn outcome_name(kind: Id) -> String {
    match kind {
        kind if kind == OUTCOME_ACCEPTED => "accepted".to_owned(),
        kind if kind == OUTCOME_RUNNING => "running".to_owned(),
        kind if kind == OUTCOME_REFUSED => "refused".to_owned(),
        kind if kind == OUTCOME_TERMINAL => "task-terminal".to_owned(),
        other => format!("{other:x}"),
    }
}

fn has_hosted_capacity_adapter(run: &RunView) -> bool {
    matches!(run.provider.as_slice(), [provider] if provider == "claude" || provider == "codex")
}

fn hosted_end_exit(run: &RunView) -> bool {
    has_hosted_capacity_adapter(run)
        && (run.stopped_unexited || (run.exit_code.len() == 1 && run.signal.is_empty()))
        && !run.result.iter().any(|result| result == TIMEOUT_RESULT)
}

fn fed_hosted_end(run: &RunView) -> bool {
    has_hosted_capacity_adapter(run)
        && !run.limit_ended
        && !run.provider_error_ended
        && match (
            run.context_occupancy.as_slice(),
            run.context_limit.as_slice(),
        ) {
            ([occupancy], [limit]) => run.compacted || occupancy > limit,
            ([], []) => run.compacted,
            _ => false,
        }
}

fn reached_its_limit(run: &RunView) -> Result<(), String> {
    if has_hosted_capacity_adapter(run) {
        if !fed_hosted_end(run) && (!run.limit_ended || !hosted_end_exit(run)) {
            return Err("it recorded no hosted capacity end".to_owned());
        }
        return match (
            run.source_locator.as_slice(),
            run.archive_end.as_slice(),
            run.archive_imported.as_slice(),
        ) {
            ([locator], [end], [imported])
                if locator.starts_with("session/") && *end > 0 && end == imported =>
            {
                Ok(())
            }
            _ => Err("its capacity end has no archived predecessor".to_owned()),
        };
    }
    match (
        run.context_occupancy.as_slice(),
        run.context_limit.as_slice(),
    ) {
        ([occupancy], [limit]) if occupancy > limit => Ok(()),
        ([], []) if run.compacted || run.context_full => Ok(()),
        ([], []) => {
            Err("its context did not end (agy neither compacted it nor found it full)".to_owned())
        }
        _ => Err(format!(
            "its context limit is recorded oddly (occupancy {}, limit {})",
            join(&run.context_occupancy),
            join(&run.context_limit)
        )),
    }
}

fn ended_by_its_limit(run: &RunView) -> bool {
    run.limit_ended
        && !run.stopped_unexited
        && run.exit_code.len() == 1
        && run.signal.is_empty()
        && reached_its_limit(run).is_ok()
}

fn stopped_at_its_limit(run: &RunView) -> bool {
    run.stopped_unexited
        && (!has_hosted_capacity_adapter(run)
            || fed_hosted_end(run)
            || (has_hosted_capacity_adapter(run) && run.limit_ended))
        && reached_its_limit(run).is_ok()
}

fn own_end(run: &RunView) -> String {
    if !run.ended() {
        return "not ended".to_owned();
    }
    let end = if !run.exit_code.is_empty() {
        format!("exit {}", join(&run.exit_code))
    } else if !run.signal.is_empty() {
        format!("signal {}", join(&run.signal))
    } else if !run.result.is_empty() {
        join(&run.result)
    } else {
        "ended, exit unknown".to_owned()
    };
    if run.stopped_unexited {
        let hook = if run.hook_ended_turn {
            "its context-limit hook ended its turn, but "
        } else {
            ""
        };
        let task = if run.task_unfinished {
            " (a background task it started had not reported back)"
        } else {
            ""
        };
        if stopped_at_its_limit(run) {
            return format!(
                "{end}, its context ended (a clean end): {hook}its agent did not exit after its \
                 input closed{task}, so its feeder had its unit stopped"
            );
        }
        return format!(
            "{end}, its agent did not exit after its input closed{task}, so its feeder had its \
             unit stopped (not a clean end: its context is not recorded as ended)"
        );
    }
    if run.result.iter().any(|result| result == TIMEOUT_RESULT) {
        return format!("{end}, {RUNTIME_LIMIT_NOTE}");
    }
    if run.limit_ended && has_hosted_capacity_adapter(run) && hosted_end_exit(run) {
        let archive = if reached_its_limit(run).is_ok() {
            "a clean end"
        } else {
            "predecessor archive pending"
        };
        return format!("{end}, provider reported exhausted context ({archive})");
    }
    if ended_by_its_limit(run) && run.compacted {
        return format!(
            "{end}, ended by its context hook after its provider summarised its conversation \
             (a clean end)"
        );
    }
    if ended_by_its_limit(run) && run.context_full {
        return format!(
            "{end}, ended when its provider reported its context full or could not summarise \
             it (a clean end)"
        );
    }
    if ended_by_its_limit(run) {
        return format!("{end}, ended by its context-limit hook at its limit (a clean end)");
    }
    if run.compacted {
        return format!("{end}, after its provider summarised its conversation");
    }
    if run.context_full {
        return format!("{end}, after its provider reported its context full");
    }
    end
}

fn describe_end(run: &RunView) -> String {
    let end = own_end(run);
    if run.parent_stopped && run.ended() {
        format!("{end}; its node stopped it on its own way down")
    } else {
        end
    }
}

fn render_list(spawns: &[SpawnView]) -> String {
    let mut out = String::new();
    if spawns.is_empty() {
        out.push_str("No spawns.\n");
    }
    for spawn in spawns {
        let latest = spawn
            .runs
            .last()
            .map(|run| {
                let started = run.started.map(format_time).unwrap_or_default();
                format!("{started} {}", describe_end(run))
            })
            .unwrap_or_else(|| "never run".to_owned());
        let first_line = spawn
            .briefed
            .current_text
            .as_deref()
            .and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
            .unwrap_or("(brief not here)");
        let first_line: String = first_line.trim().chars().take(80).collect();
        let conflict = if spawn.names.len() > 1 {
            format!("  (name conflict: {} names)", spawn.names.len())
        } else {
            String::new()
        };
        writeln!(
            out,
            "{}  runs {}  latest {}  {}{conflict}",
            spawn.name,
            spawn.runs.len(),
            latest,
            first_line
        )
        .unwrap();
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShownRuns {
    Latest,
    All,
    One(Id),
}

fn shown_runs(all: bool, run: Option<&str>) -> Result<ShownRuns, String> {
    match (all, run) {
        (true, Some(_)) => Err("ask for every run or for one run, not both".to_owned()),
        (true, None) => Ok(ShownRuns::All),
        (false, Some(run)) => Id::from_hex(run.trim())
            .map(ShownRuns::One)
            .ok_or_else(|| format!("{run:?} is not a full run id (32 hex digits)")),
        (false, None) => Ok(ShownRuns::Latest),
    }
}

fn show_request(out: &mut String, request: &RequestView) {
    writeln!(out, "\npast request {:x}", request.id).unwrap();
    let hosts: Vec<String> = request.host.iter().map(|h| host_text(*h)).collect();
    let label = if request.host_label.is_empty() {
        String::new()
    } else {
        format!(" ({})", join(&request.host_label))
    };
    writeln!(out, "  host: {}{label}", join(&hosts)).unwrap();
    let asked: Vec<String> = request.requested_at.iter().map(|at| format_time(*at)).collect();
    writeln!(out, "  asked: {}", join(&asked)).unwrap();
    writeln!(out, "  spawner: {}", ids(&request.spawner)).unwrap();
    writeln!(out, "  provider: {}", join(&request.provider)).unwrap();
    writeln!(out, "  effort: {}", join(&request.effort)).unwrap();
    if !request.cover_percent.is_empty() {
        writeln!(out, "  cover: {}%", join(&request.cover_percent)).unwrap();
    }
    if !request.previous.is_empty() {
        writeln!(out, "  previous run: {}", ids(&request.previous)).unwrap();
    }
    for handoff in &request.handoff {
        writeln!(out, "  --- handoff").unwrap();
        for line in handoff.lines() {
            writeln!(out, "  {line}").unwrap();
        }
        writeln!(out, "  ---").unwrap();
    }
    for (run, ended) in &request.runs {
        writeln!(out, "  run {run:x}{}", if *ended { " (ended)" } else { "" }).unwrap();
    }
    for outcome in &request.outcomes {
        write!(out, "  {}", outcome_name(outcome.kind)).unwrap();
        if let Some(at) = outcome.at.first() {
            write!(out, " at {}", format_time(*at)).unwrap();
        }
        if !outcome.run.is_empty() {
            write!(out, ", run {}", ids(&outcome.run)).unwrap();
        }
        for reason in &outcome.reason {
            write!(out, ": {reason}").unwrap();
        }
        out.push('\n');
    }
    if request.outcomes.is_empty() {
        writeln!(out, "  no outcome recorded").unwrap();
    }
}

fn show_header(out: &mut String, spawn: &SpawnView) {
    writeln!(out, "spawn: {} ({:x})", spawn.name, spawn.id).unwrap();
    if spawn.names.len() > 1 {
        writeln!(
            out,
            "name conflict: hosts named this zooid apart; it answers to each of {}",
            spawn.names.join(", ")
        )
        .unwrap();
    }
    if !spawn.origin_colony.is_empty() {
        writeln!(out, "origin colony: {}", ids(&spawn.origin_colony)).unwrap();
    }
    writeln!(out, "brief: {}", handle_text(spawn.brief)).unwrap();
    spawn.briefed.show(out);
    if !spawn.goal.is_empty() {
        writeln!(out, "goal: {}", ids(&spawn.goal)).unwrap();
        writeln!(out, "goal revision: {}", ids(&spawn.goal_revision)).unwrap();
    }
    spawn.declared.show(out);
    for occurrence in spawn
        .occurrences
        .iter()
        .skip(spawn.occurrences.len().saturating_sub(3))
    {
        writeln!(out, "{}", occurrence.line()).unwrap();
    }
}

fn show_run(out: &mut String, name: &str, run: &RunView, whole: bool) {
    writeln!(out, "\nrun {:x}", run.id).unwrap();
    if let Some(started) = run.started {
        writeln!(out, "  started: {}", format_time(started)).unwrap();
    }
    writeln!(
        out,
        "  finished: {}",
        join(&run.finished.iter().map(|at| format_time(*at)).collect::<Vec<_>>())
    )
    .unwrap();
    writeln!(out, "  end: {}", describe_end(run)).unwrap();
    if !run.result.is_empty() {
        writeln!(out, "  systemd result: {}", join(&run.result)).unwrap();
    }
    writeln!(out, "  unit: {}", join(&run.unit)).unwrap();
    writeln!(out, "  workdir: {}", join(&run.workdir)).unwrap();
    writeln!(out, "  effort: {}", join(&run.effort)).unwrap();
    if !run.brief.is_empty() {
        let briefs: Vec<String> = run.brief.iter().map(|b| handle_text(*b)).collect();
        writeln!(out, "  brief: {}", join(&briefs)).unwrap();
    }
    writeln!(out, "  provider: {}", join(&run.provider)).unwrap();
    if !run.provider_reason.is_empty() {
        writeln!(out, "  provider reason: {}", join(&run.provider_reason)).unwrap();
    }
    if !run.account.is_empty() {
        writeln!(out, "  account: {}", join(&run.account)).unwrap();
    }
    if !run.model.is_empty() {
        writeln!(out, "  model: {}", join(&run.model)).unwrap();
    }
    for why in &run.model_unset {
        writeln!(out, "  model: none named; {why}").unwrap();
    }
    for why in &run.untinted {
        writeln!(out, "  untinted recollection: {why}").unwrap();
    }
    for build in &run.launched_by {
        writeln!(out, "  launched by: {build}").unwrap();
    }
    for why in &run.lexical_fallback {
        writeln!(
            out,
            "  semantic tint unavailable (used the lexical cue): {why}"
        )
        .unwrap();
    }
    if !run.resumes.is_empty() {
        writeln!(out, "  continues archived node: {}", ids(&run.resumes)).unwrap();
    }
    if !run.realises.is_empty() {
        writeln!(out, "  realises declaration: {}", ids(&run.realises)).unwrap();
    }
    if !run.previous_context.is_empty() {
        writeln!(
            out,
            "  started by itself after: {}",
            ids(&run.previous_context)
        )
        .unwrap();
    }
    for sizing in &run.cover_sizing {
        writeln!(out, "  cover sizing: {sizing}").unwrap();
    }
    if !run.context_window.is_empty() {
        writeln!(
            out,
            "  context window reported: {} tokens",
            join(&run.context_window)
        )
        .unwrap();
    }
    if !run.first_call_input_tokens.is_empty() {
        writeln!(
            out,
            "  first call input: {} tokens (overhead, prompt and cover together)",
            join(&run.first_call_input_tokens)
        )
        .unwrap();
    }
    if !run.source_locator.is_empty() {
        writeln!(out, "  conversation: {}", run.source_locator.join(", ")).unwrap();
    }
    if !run.archive_start.is_empty() {
        writeln!(
            out,
            "  continued its conversation from byte {}",
            join(&run.archive_start)
        )
        .unwrap();
    }
    if !run.archive_end.is_empty() && run.provider.iter().any(|p| p == "mistral") {
        writeln!(
            out,
            "  initial Vibe source: {} document bytes",
            join(&run.archive_end)
        )
        .unwrap();
    } else if !run.archive_end.is_empty() {
        writeln!(
            out,
            "  archived part: the first {} bytes of the transcript",
            join(&run.archive_end)
        )
        .unwrap();
    }
    if !run.archive_withheld.is_empty() {
        writeln!(
            out,
            "  withheld: an unfinished last line of {} bytes",
            join(&run.archive_withheld)
        )
        .unwrap();
    }
    for outcome in &run.archive_outcome {
        writeln!(out, "  archive: {outcome}").unwrap();
    }
    if !run.input_tokens.is_empty() || !run.output_tokens.is_empty() {
        writeln!(
            out,
            "  tokens: {} in ({} cached), {} out",
            join(&run.input_tokens),
            join(&run.cached_input_tokens),
            join(&run.output_tokens)
        )
        .unwrap();
    }
    if !run.cost_usd.is_empty() {
        let costs = run
            .cost_usd
            .iter()
            .map(|cost| format!("{cost:.4}"))
            .collect::<Vec<_>>();
        writeln!(
            out,
            "  cost: ${} (the agent's estimate at configured prices, not the bill)",
            costs.join(", $")
        )
        .unwrap();
    }
    if !run.goal_note.is_empty() {
        writeln!(out, "  goal note: {}", ids(&run.goal_note)).unwrap();
    }
    if !run.request.is_empty() {
        writeln!(out, "  request: {}", ids(&run.request)).unwrap();
    }
    writeln!(out, "  message: {}", ids(&run.message)).unwrap();
    for why in &run.settle_failure {
        writeln!(out, "  settlement failure: {why}").unwrap();
    }
    writeln!(out, "  persona: {}", ids(&run.persona)).unwrap();
    writeln!(out, "  spawner: {}", ids(&run.spawner)).unwrap();
    let handles = |values: &[TextHandle]| {
        join(&values.iter().map(|h| handle_text(*h)).collect::<Vec<_>>())
    };
    writeln!(out, "  prompt: {}", handles(&run.prompt)).unwrap();
    if !run.wake.is_empty() {
        writeln!(out, "  wake read by tools: {}", handles(&run.wake)).unwrap();
    }
    let what = if run.context_occupancy.is_empty() && !run.compacted && !run.context_full {
        "report"
    } else {
        "last reply"
    };
    writeln!(out, "  {what}: {}", handles(&run.report)).unwrap();
    match &run.report_text {
        Some(report) if whole => {
            writeln!(out, "  --- {what}").unwrap();
            for line in report.lines() {
                writeln!(out, "  {line}").unwrap();
            }
        }
        Some(_) => {
            writeln!(out, "  (`zooid show {name} --run {:x}` prints it)", run.id).unwrap();
        }
        None => {}
    }
}

fn render_show_runs(spawn: &SpawnView, with_brief: bool, shown: ShownRuns) -> Result<String, String> {
    let name = &spawn.name;
    let (runs, older) = match shown {
        ShownRuns::All => (&spawn.runs[..], 0),
        ShownRuns::Latest => {
            let older = spawn.runs.len().saturating_sub(SHOWN_LATEST);
            (&spawn.runs[older..], older)
        }
        ShownRuns::One(id) => match spawn.runs.iter().position(|run| run.id == id) {
            Some(at) => (&spawn.runs[at..=at], 0),
            None => {
                return Err(format!(
                    "{name} has no run {id:x} here (it has {} run(s); `zooid show {name}` shows the \
                     latest)",
                    spawn.runs.len()
                ))
            }
        },
    };
    let whole_report = match shown {
        ShownRuns::Latest => runs
            .iter()
            .rev()
            .find(|run| run.report_text.is_some())
            .map(|run| run.id),
        ShownRuns::All | ShownRuns::One(_) => None,
    };
    let mut out = String::new();
    show_header(&mut out, spawn);
    if older > 0 {
        writeln!(
            out,
            "\n{older} older run(s) not shown: `zooid show {name} --all` prints every run, \
             `zooid show {name} --run <id>` one."
        )
        .unwrap();
    }
    for run in runs {
        let whole = whole_report.is_none_or(|id| id == run.id);
        show_run(&mut out, name, run, whole);
    }
    if spawn.runs.is_empty() {
        writeln!(out, "\nno runs").unwrap();
    }
    let requests = match shown {
        ShownRuns::All => &spawn.requests[..],
        ShownRuns::Latest => {
            let older = spawn.requests.len().saturating_sub(SHOWN_LATEST);
            if older > 0 {
                writeln!(
                    out,
                    "\n{older} older past request(s) not shown: `zooid show {name} --all` \
                     prints them."
                )
                .unwrap();
            }
            &spawn.requests[older..]
        }
        ShownRuns::One(_) => &[],
    };
    for request in requests {
        show_request(&mut out, request);
    }
    if with_brief {
        if spawn.briefed.changed() {
            writeln!(
                out,
                "\n--- brief now (its first, {}, is its identity)",
                handle_text(spawn.brief)
            )
            .unwrap();
        } else {
            writeln!(out, "\n--- brief").unwrap();
        }
        out.push_str(
            spawn
                .briefed
                .current_text
                .as_deref()
                .unwrap_or("(brief not here)"),
        );
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Fragment builders for `zooid_brief` and `zooid_despawn`
// ---------------------------------------------------------------------------

fn brief_fragment(
    zooid: Id,
    brief: String,
    follows: Vec<Id>,
    author: Id,
    recorded_at: IntervalValue,
    reason: Option<String>,
) -> Result<(Fragment, Id, TextHandle), String> {
    if brief.trim().is_empty() {
        return Err("the brief is empty".to_owned());
    }
    let mut fragment = Fragment::empty();
    let brief_handle = fragment.put::<UTF8String, _>(brief);
    let core = entity! { _ @
        metadata::tag: KIND_BRIEF,
        attrs::zooid: zooid,
        attrs::brief: brief_handle,
        attrs::follows*: follows,
    };
    let id = core
        .root()
        .ok_or_else(|| "a brief revision has one intrinsic root".to_owned())?;
    fragment += core;
    let reason = reason.map(|text| fragment.put::<UTF8String, _>(text));
    fragment += entity! { ExclusiveId::force_ref(&id) @
        archive_attrs::author?: Some(author),
        metadata::created_at?: Some(recorded_at),
        attrs::reason?: reason,
    };
    Ok((fragment, id, brief_handle))
}

fn rest_declaration_fragment(
    ceiling: Option<&spawn_schema::Rights>,
    zooid: Id,
    follows: Vec<Id>,
    author: Id,
    declared_at: IntervalValue,
    reason: Option<String>,
    despawn: bool,
    report: Option<String>,
) -> (Fragment, Id) {
    let empty = spawn_schema::Rights::default();
    let rights = ceiling.unwrap_or(&empty);
    let core = entity! { _ @
        metadata::tag?: ceiling.is_some().then_some(spawn_schema::TAG_SCOPED),
        attrs::may_read*: rights.read.iter().copied(),
        attrs::may_write*: rights.write.iter().copied(),
        attrs::may_delegate*: rights.delegate.iter().copied(),
        metadata::tag: KIND_DECLARATION,
        attrs::zooid: zooid,
        attrs::place?: Some(PLACE_AT_REST),
        attrs::follows*: follows,
    };
    let id = core.root().expect("a declaration has one intrinsic root");
    let mut fragment = Fragment::empty();
    fragment += core;
    let reason = reason.map(|text| fragment.put::<UTF8String, _>(text));
    let report = report.map(|text| fragment.put::<UTF8String, _>(text));
    let despawn_tag = despawn.then_some(TAG_DESPAWN);
    fragment += entity! { ExclusiveId::force_ref(&id) @
        archive_attrs::author?: Some(author),
        metadata::created_at?: Some(declared_at),
        attrs::reason?: reason,
        metadata::tag?: despawn_tag,
        attrs::report?: report,
    };
    (fragment, id)
}

// ---------------------------------------------------------------------------
// Tool entry points
// ---------------------------------------------------------------------------

fn required_string(host: &Host, key: &str) -> Result<String, String> {
    host.string(key)?
        .ok_or_else(|| format!("missing required argument `{key}`"))
}

fn zooid_list(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    let facts = host.facts(SPAWN_SCOPE_ID);
    let texts = host.texts();
    let spawns = spawns_in(&facts, &texts);
    Ok(render_list(&spawns))
}

fn zooid_show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["name", "brief", "all", "run"])?;
    let name = required_string(host, "name")?;
    let brief = host.flag("brief")?.unwrap_or(false);
    let all = host.flag("all")?.unwrap_or(false);
    let run = host.string("run")?;
    let shown = shown_runs(all, run.as_deref())?;
    let facts = host.facts(SPAWN_SCOPE_ID);
    let texts = host.texts();
    let view = show_in(&facts, &texts, &name)?;
    render_show_runs(&view, brief, shown)
}

fn zooid_brief(host: &Host) -> Result<String, String> {
    host.only_arguments(&["name", "brief", "persona", "why"])?;
    let name = required_string(host, "name")?;
    let brief = required_string(host, "brief")?;
    let persona = required_string(host, "persona")?;
    let why = host.string("why")?;
    if brief.trim().is_empty() {
        return Err("brief is empty".to_owned());
    }
    let author = active_persona(host, &persona)?;
    host.require_complete(SPAWN_SCOPE_ID)?;
    let facts = host.facts(SPAWN_SCOPE_ID);
    let texts = host.texts();
    let view = show_in(&facts, &texts, &name)?;
    let handle = text_handle(&brief);
    if view.briefed.heads.len() <= 1 && view.briefed.current == handle {
        return Ok(format!(
            "{} already is {name}'s brief; nothing written\n",
            handle_text(handle)
        ));
    }
    let follows: Vec<Id> = view.briefed.heads.iter().map(|head| head.id).collect();
    let reason = why.filter(|text| !text.trim().is_empty());
    let recorded_at = host.now_tai()?;
    let (fragment, revision, brief_handle) =
        brief_fragment(view.id, brief, follows.clone(), author, recorded_at, reason)?;
    host.stage_fragment(SPAWN_SCOPE_ID, &fragment)?;
    let follows_str = match follows.as_slice() {
        [] => "its first".to_owned(),
        follows => format!("following {}", ids(follows)),
    };
    Ok(format!(
        "{name}'s brief is now {} (revision {revision:x}, {follows_str}). Its next run starts \
         from it; a run already going keeps the brief it started with\n",
        handle_text(brief_handle)
    ))
}

fn zooid_despawn(host: &Host) -> Result<String, String> {
    host.only_arguments(&["name", "persona", "report", "why"])?;
    let name = required_string(host, "name")?;
    let persona = required_string(host, "persona")?;
    let report = host.string("report")?;
    let why = host.string("why")?;
    let author = active_persona(host, &persona)?;
    host.require_complete(SPAWN_SCOPE_ID)?;
    let facts = host.facts(SPAWN_SCOPE_ID);
    let texts = host.texts();
    let view = show_in(&facts, &texts, &name)?;
    let own = view.runs.iter().any(|run| run.persona.contains(&author));
    let spawned = view.runs.iter().any(|run| run.spawner.contains(&author))
        || placed_by(&facts, &texts, view.id, author);
    let despawn = own || spawned;
    let report = report.filter(|text| !text.trim().is_empty());
    if !despawn && report.is_some() {
        return Err(format!(
            "{persona} is neither {name} nor the spawner of any of its runs: it can put it at \
             rest, but a report is the zooid's or its spawner's. Say why with --why instead"
        ));
    }
    let reason = why.filter(|text| !text.trim().is_empty());
    if let [head] = view.declared.heads.as_slice() {
        if head.despawn == despawn
            && report.is_none()
            && reason.is_none()
            && head.says_plain_rest()
        {
            let state = if despawn {
                "has already despawned"
            } else {
                "is already at rest"
            };
            return Ok(format!(
                "{name} {state} (declaration {:x}); nothing written\n",
                head.id
            ));
        }
    }
    let follows: Vec<Id> = view.declared.heads.iter().map(|head| head.id).collect();
    let declared_at = host.now_tai()?;
    if view.declared.heads.len() > 1 && view.declared.heads.iter().any(|head|head.rights.is_some()) {
        return Err("resolve concurrent workspace rights explicitly".into());
    }
    let (fragment, declaration) = rest_declaration_fragment(
        view.declared.heads.first().and_then(|head|head.rights.as_ref()),
        view.id,
        follows,
        author,
        declared_at,
        reason,
        despawn,
        report.clone(),
    );
    host.stage_fragment(SPAWN_SCOPE_ID, &fragment)?;
    if !despawn {
        return Ok(format!(
            "{name} is at rest (declaration {declaration:x}), put there by someone who is neither \
             it nor its spawner, so it is no despawn. Its context ends at its turn's end, and no \
             next context starts\n"
        ));
    }
    Ok(format!(
        "{name} despawned (declaration {declaration:x}, at rest, {}). Its context ends at its \
         turn's end, and no next context starts\n",
        if report.is_some() {
            "with its report"
        } else {
            "no report"
        }
    ))
}
