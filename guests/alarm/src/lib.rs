//! Pure-pile Alarm faculty tools (`alarm_show`, `alarm_ack`, `alarm_resolve`,
//! `alarm_note`) as a native Rust guest.
//!
//! Leaves `alarm_raise` (external Discord/colony/sound/lights side effects +
//! follower spawn) and `alarm_list` (launcher-configured `jp_discord_user`
//! pending-ack detection) on built-in Rust.
//!
//! Preserves exact open-world TribleSpace patterns, monotone closure semantics
//! (tolerant reads without `require_complete` so closing or noting a visible
//! alarm keeps working while another foundation is away), Relations active
//! person resolution, and graceful missing-blob rendering (`OP_TRY_GET_BLOB`)
//! of hosted `faculties::alarm`.

use std::collections::HashSet;
use std::fmt::Write as _;

use erlkonig_guest::{Host, HostTexts};
use triblespace::core::id::Id;
use triblespace::core::inline::encodings::time::Lower;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::macros::{entity, exists, find, pattern};
use triblespace::prelude::{
    blobencodings::UTF8String,
    inlineencodings::{Handle, NsTAIInterval},
    ExclusiveId, Fragment, Inline,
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
#[path = "../../../../faculties/src/schemas/alarm.rs"]
mod alarm_schema;

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/message.rs"]
mod message_schema;

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/quota.rs"]
mod quota_schema;

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/relations.rs"]
mod relations_schema;

use alarm_schema::{
    alarm as attrs, CLASSES, DEFAULT_SCOPE_ID as ALARM_SCOPE_ID, KIND_ACK, KIND_ALARM,
    KIND_FALSE_ALARM, KIND_NOTE, KIND_RESOLVE, KIND_STEP, KIND_STEP_DELIVERED, KIND_STEP_FAILED,
    KIND_TEST, RUNGS, VIAS, VIA_CLI, VIA_RELAYED,
};
use message_schema::local as message;
use quota_schema::quota as quota_attrs;
use relations_schema::{
    lifecycle, profile, DEFAULT_SCOPE_ID as RELATIONS_SCOPE_ID, KIND_PERSON_ID,
    KIND_PERSON_LIFECYCLE, KIND_PERSON_PROFILE,
};

type TextHandle = Inline<Handle<UTF8String>>;
type IntervalValue = Inline<NsTAIInterval>;

const SECOND: i128 = 1_000_000_000;
const SECS_PER_DAY: i128 = 86_400;
const UNIX_DAYS_1900_01_01: i128 = -25_567;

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
    "erlkonig_alarm_show" => show,
    "erlkonig_alarm_ack" => ack,
    "erlkonig_alarm_resolve" => resolve,
    "erlkonig_alarm_note" => note,
}

fn short(id: Id) -> String {
    format!("{id:x}")[..8].to_owned()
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

fn fmt_ids(ids: &[Id]) -> String {
    ids.iter()
        .map(|id| format!("{id:x}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn name_in(table: &[(Id, &'static str)], id: Id) -> Option<&'static str> {
    table
        .iter()
        .find(|(known, _)| *known == id)
        .map(|(_, name)| *name)
}

fn class_name(id: Id) -> Option<&'static str> {
    name_in(&CLASSES, id)
}

fn rung_name(id: Id) -> Option<&'static str> {
    name_in(&RUNGS, id)
}

fn via_name(id: Id) -> Option<&'static str> {
    name_in(&VIAS, id)
}

fn days_since_1900(year: i32, month: u8, day: u8) -> i128 {
    let y = i128::from(year) - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i128::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i128::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let unix_days = era * 146_097 + doe - 719_468;
    unix_days - UNIX_DAYS_1900_01_01
}

fn civil_from_days_since_1900(days: i128) -> (i32, u8, u8) {
    let z = days + UNIX_DAYS_1900_01_01 + 719_468;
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

/// TAI nanoseconds formatted as UTC `%Y-%m-%d %H:%M:%SZ`, matching
/// `faculties::alarm::render::utc` (`hifitime::Epoch::to_unix_seconds().floor()`).
fn utc(tai_ns: i128) -> String {
    let mut offset = 0i128;
    for &(ly, lm, ld, secs) in LEAP_SECONDS {
        let midnight_tai_ns = (days_since_1900(ly, lm, ld) * SECS_PER_DAY + secs) * SECOND;
        if tai_ns >= midnight_tai_ns {
            offset = secs;
        } else {
            break;
        }
    }
    let utc_secs = (tai_ns - offset * SECOND).div_euclid(SECOND);
    let days = utc_secs.div_euclid(SECS_PER_DAY);
    let rem = utc_secs.rem_euclid(SECS_PER_DAY) as u32;
    let (year, month, day) = civil_from_days_since_1900(days);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}Z")
}

fn try_read_text(texts: &HostTexts<'_>, handle: TextHandle) -> Option<String> {
    let raw = texts.try_get_raw(handle.raw).ok().flatten()?;
    std::str::from_utf8(raw.as_ref()).ok().map(str::to_owned)
}

fn text_or_missing(texts: &HostTexts<'_>, handle: TextHandle) -> String {
    try_read_text(texts, handle).unwrap_or_else(|| "(text not here yet)".to_owned())
}

fn collect_texts(texts: &HostTexts<'_>, handles: impl IntoIterator<Item = TextHandle>) -> Vec<String> {
    let mut handles: Vec<TextHandle> = handles.into_iter().collect();
    handles.sort();
    handles.dedup();
    handles
        .into_iter()
        .map(|handle| text_or_missing(texts, handle))
        .collect()
}

fn required_from<'a>(value: &'a str) -> Result<&'a str, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("from must name who acts".to_owned());
    }
    Ok(value)
}

fn required_text(value: &str, field: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} is empty"));
    }
    Ok(trimmed.to_owned())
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

fn resolve_alarm<P: TriblePattern>(facts: &P, selector: &str) -> Result<Id, String> {
    let candidates = find!(
        alarm: Id,
        pattern!(facts, [{ ?alarm @ metadata::tag: &KIND_ALARM }])
    );
    resolve_id_prefix(selector, candidates)
        .map_err(|err| format!("no alarm matches {selector:?}: {err}"))
}

fn is_closed<P: TriblePattern>(facts: &P, alarm: Id) -> bool {
    exists!(pattern!(facts, [{ _?record @ metadata::tag: &KIND_ACK, attrs::of: alarm }]))
        || exists!(pattern!(facts, [{ _?record @ metadata::tag: &KIND_RESOLVE, attrs::of: alarm }]))
}

fn name_fact(fragment: &mut Fragment, named: Id, name: &str) {
    let handle: TextHandle = fragment.put(name.to_owned());
    *fragment += entity! { ExclusiveId::force_ref(&named) @ metadata::name: handle };
}

// ---------------------------------------------------------------------------
// Relations helpers (active person resolution & display label)
// ---------------------------------------------------------------------------

mod relations {
    use super::{fmt_ids, hex_encode, try_read_text, TextHandle};
    use super::{
        lifecycle, profile, KIND_PERSON_ID, KIND_PERSON_LIFECYCLE, KIND_PERSON_PROFILE,
    };
    use anybytes::View;
    use erlkonig_guest::HostTexts;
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

    pub fn resolve_active_person<Store, P>(
        reader: &Store,
        facts: &P,
        input: &str,
    ) -> Result<Id, String>
    where
        Store: BlobStoreGet + ?Sized,
        P: TriblePattern,
    {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return SelectorOutcome::Invalid("empty selector".to_owned())
                .require_unique("active person", input);
        }
        let anchors = person_anchors(facts);
        let normalized = trimmed.to_ascii_lowercase();
        let (exact_id, id_matches) = id_candidates(&normalized, &anchors);
        if exact_id && id_matches.is_empty() {
            return SelectorOutcome::Missing.require_unique("active person", input);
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
            if !label_matches {
                continue;
            }
            let lifecycle_state = lifecycle_head(facts, person);
            if matches!(lifecycle_state, Head::Missing) {
                return Err(format!("person {person:x} has no lifecycle snapshot"));
            }
            let retired_state = retired_verdict(facts, person, &lifecycle_state)?;
            match (retired_state, &profile_state, &lifecycle_state) {
                (Some(true), _, _) => {
                    retired.insert(person);
                }
                (Some(false), Head::Unique(_), Head::Unique(_)) => {
                    settled.insert(person);
                }
                _ => {
                    forked.insert(person);
                }
            }
        }
        selector_outcome(settled, forked, retired).require_unique("active person", input)
    }

    pub fn person_label<P: TriblePattern>(texts: &HostTexts<'_>, facts: &P, person: Id) -> String {
        match profile_head(facts, person) {
            Head::Unique(id) => profile_label_and_aliases(facts, id)
                .ok()
                .and_then(|(label, _)| try_read_text(texts, label))
                .unwrap_or_else(|| format!("{person:x}")),
            Head::Missing | Head::Forked(_) => format!("{person:x}"),
        }
    }
}

// ---------------------------------------------------------------------------
// MCP tool entrypoints
// ---------------------------------------------------------------------------

fn show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id"])?;
    let id_arg = host
        .string("id")?
        .ok_or_else(|| "missing required argument `id`".to_owned())?;
    if id_arg.trim().is_empty() {
        return Err("invalid alarm id: empty id".to_owned());
    }
    if !host.role_present(ALARM_SCOPE_ID)? {
        return Err("Alarm role is not present in this workspace".to_owned());
    }
    let alarm_facts = host.facts(ALARM_SCOPE_ID);
    let alarm = resolve_alarm(&alarm_facts, &id_arg)?;

    let has_relations = host.role_present(RELATIONS_SCOPE_ID)?;
    let rel_facts = has_relations.then(|| host.facts(RELATIONS_SCOPE_ID));
    let texts = host.texts();
    let label_for = |person: Id| match &rel_facts {
        Some(rel) => relations::person_label(&texts, rel, person),
        None => format!("{person:x}"),
    };

    let raised_at = find!(
        at: Lower,
        pattern!(&alarm_facts, [{ alarm @ metadata::tag: &KIND_ALARM, metadata::created_at: ?at }])
    )
    .map(|at| at.0)
    .min()
    .ok_or_else(|| format!("alarm {alarm:x} has no dated raise here"))?;
    let raiser = find!(
        raiser: Id,
        pattern!(&alarm_facts, [{ alarm @ message::from: ?raiser }])
    )
    .min()
    .unwrap_or(alarm);
    let raiser_label = label_for(raiser);

    let mut class_tags: Vec<Id> = find!(
        tag: Id,
        pattern!(&alarm_facts, [{ alarm @ metadata::tag: ?tag }])
    )
    .collect();
    class_tags.sort_unstable();
    class_tags.dedup();
    let class = class_tags
        .into_iter()
        .filter_map(class_name)
        .collect::<Vec<_>>()
        .join(" / ");

    let host_text = collect_texts(
        &texts,
        find!(h: TextHandle, pattern!(&alarm_facts, [{ alarm @ quota_attrs::host: ?h }])),
    )
    .join(" / ");
    let what = collect_texts(
        &texts,
        find!(h: TextHandle, pattern!(&alarm_facts, [{ alarm @ metadata::description: ?h }])),
    )
    .join(" / ");
    let decays = collect_texts(
        &texts,
        find!(h: TextHandle, pattern!(&alarm_facts, [{ alarm @ attrs::decays: ?h }])),
    )
    .join(" / ");
    let evidence = collect_texts(
        &texts,
        find!(h: TextHandle, pattern!(&alarm_facts, [{ alarm @ attrs::evidence: ?h }])),
    )
    .join(" / ");
    let incident = collect_texts(
        &texts,
        find!(h: TextHandle, pattern!(&alarm_facts, [{ alarm @ attrs::incident: ?h }])),
    );
    let test = exists!(pattern!(&alarm_facts, [{ alarm @ metadata::tag: &KIND_TEST }]));
    let open = !is_closed(&alarm_facts, alarm);

    let mut step_rows: Vec<(i128, Id, Id, bool, bool)> = find!(
        (step: Id, rung: Id, started: Lower),
        pattern!(&alarm_facts, [{ ?step @
            metadata::tag: &KIND_STEP,
            attrs::of: alarm,
            attrs::rung: ?rung,
            metadata::started_at: ?started,
        }])
    )
    .map(|(step, rung, started)| {
        let delivered =
            exists!(pattern!(&alarm_facts, [{ step @ metadata::tag: &KIND_STEP_DELIVERED }]));
        let failed = exists!(pattern!(&alarm_facts, [{ step @ metadata::tag: &KIND_STEP_FAILED }]));
        (started.0, step, rung, delivered, failed)
    })
    .collect();
    step_rows.sort_by_key(|&(started, step, _, _, _)| (started, step));

    struct EventRow {
        at: i128,
        kind: &'static str,
        by: String,
        via: Option<String>,
        text: Option<String>,
    }

    let mut events = Vec::new();
    for (kind, tag) in [
        ("ack", KIND_ACK),
        ("resolve", KIND_RESOLVE),
        ("note", KIND_NOTE),
    ] {
        for (record, by, at) in find!(
            (record: Id, by: Id, at: Lower),
            pattern!(&alarm_facts, [{ ?record @
                metadata::tag: tag,
                attrs::of: alarm,
                message::from: ?by,
                metadata::created_at: ?at,
            }])
        ) {
            let false_alarm =
                exists!(pattern!(&alarm_facts, [{ record @ metadata::tag: &KIND_FALSE_ALARM }]));
            let via = find!(via: Id, pattern!(&alarm_facts, [{ record @ attrs::via: ?via }]))
                .map(|via| {
                    via_name(via)
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{via:x}"))
                })
                .min();
            let text_parts = collect_texts(
                &texts,
                find!(
                    h: TextHandle,
                    pattern!(&alarm_facts, [{ record @ metadata::description: ?h }])
                ),
            );
            events.push(EventRow {
                at: at.0,
                kind: if false_alarm {
                    "false-alarm resolve"
                } else {
                    kind
                },
                by: label_for(by),
                via,
                text: (!text_parts.is_empty()).then(|| text_parts.join(" / ")),
            });
        }
    }
    events.sort_by(|left, right| (left.at, left.kind).cmp(&(right.at, right.kind)));

    let mut out = String::new();
    let _ = writeln!(
        out,
        "alarm {alarm:x} {}{}",
        if test { "TEST " } else { "" },
        if open { "OPEN" } else { "closed" }
    );
    let _ = writeln!(out, "  class    {class}");
    let _ = writeln!(
        out,
        "  raised   {} by {} on {}",
        utc(raised_at),
        raiser_label,
        host_text
    );
    let _ = writeln!(out, "  what     {what}");
    let _ = writeln!(out, "  decays   {decays}");
    let _ = writeln!(out, "  evidence {evidence}");
    if !incident.is_empty() {
        let _ = writeln!(out, "  incident {}", incident.join(" / "));
    }
    for (started, step, rung, delivered, failed) in step_rows {
        let rung_label = rung_name(rung)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{rung:x}"));
        let step_hosts = collect_texts(
            &texts,
            find!(h: TextHandle, pattern!(&alarm_facts, [{ step @ quota_attrs::host: ?h }])),
        );
        let step_errors = if failed {
            collect_texts(
                &texts,
                find!(
                    h: TextHandle,
                    pattern!(&alarm_facts, [{ step @ metadata::description: ?h }])
                ),
            )
        } else {
            Vec::new()
        };
        let _ = writeln!(
            out,
            "  step t+{}s {} {}{}{}",
            (started - raised_at) / SECOND,
            rung_label,
            match (delivered, failed) {
                (true, false) => "delivered",
                (false, true) => "FAILED",
                (true, true) => "delivered+FAILED",
                (false, false) => "outcome unknown",
            },
            if step_hosts.is_empty() {
                String::new()
            } else {
                format!(" on {}", step_hosts.join(","))
            },
            if step_errors.is_empty() {
                String::new()
            } else {
                format!(": {}", step_errors.join(" / "))
            }
        );
    }
    for event in events {
        let _ = writeln!(
            out,
            "  {} {} by {}{}{}",
            utc(event.at),
            event.kind,
            event.by,
            event
                .via
                .as_ref()
                .map(|via| format!(" via {via}"))
                .unwrap_or_default(),
            event
                .text
                .as_ref()
                .map(|text| format!(": {text}"))
                .unwrap_or_default()
        );
    }
    Ok(out)
}

fn record_on_alarm(
    host: &Host,
    alarm_selector: &str,
    from_selector: &str,
    what: &str,
    build: impl FnOnce(Id, Id, IntervalValue) -> Result<(Fragment, Id), String>,
) -> Result<String, String> {
    if !host.role_present(ALARM_SCOPE_ID)? {
        return Err("Alarm role is not present in this workspace".to_owned());
    }
    if !host.role_present(RELATIONS_SCOPE_ID)? {
        return Err("Relations role is required to resolve active person".to_owned());
    }
    let alarm_facts = host.facts(ALARM_SCOPE_ID);
    let alarm = resolve_alarm(&alarm_facts, alarm_selector)?;
    let rel_facts = host.facts(RELATIONS_SCOPE_ID);
    let texts = host.texts();
    let by = relations::resolve_active_person(&texts, &rel_facts, from_selector)?;
    let was_closed = is_closed(&alarm_facts, alarm);
    let at = host.now_tai()?;
    let (fragment, record) = build(alarm, by, at)?;
    host.stage_fragment(ALARM_SCOPE_ID, &fragment)?;
    Ok(format!(
        "{what} {} recorded on alarm {}{}\n",
        short(record),
        short(alarm),
        if was_closed {
            " (it was already closed)"
        } else {
            ""
        }
    ))
}

fn ack(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "from", "via", "evidence"])?;
    let id_arg = host
        .string("id")?
        .ok_or_else(|| "missing required argument `id`".to_owned())?;
    let from_arg = host
        .string("from")?
        .ok_or_else(|| "missing required argument `from`".to_owned())?;
    let by = required_from(&from_arg)?;
    let via_arg = host.string("via")?;
    let via = match via_arg.as_deref().unwrap_or("cli") {
        "cli" => VIA_CLI,
        "relayed" => VIA_RELAYED,
        other => return Err(format!("via {other:?} is not cli or relayed")),
    };
    let evidence_arg = host.string("evidence")?;
    let evidence = evidence_arg
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    if via == VIA_RELAYED && evidence.is_none() {
        return Err(
            "a relayed ack needs --evidence: JP's words, and where he said them".to_owned(),
        );
    }
    let via_label = via_name(via).ok_or_else(|| format!("via {via:x} is not one this build writes"))?;
    record_on_alarm(host, &id_arg, by, "ack", |alarm, by_id, at| {
        let mut fragment = Fragment::empty();
        let note: Option<TextHandle> = evidence.map(|text| fragment.put(text.to_owned()));
        let record = entity! {
            metadata::tag: &KIND_ACK,
            attrs::of: alarm,
            message::from: by_id,
            attrs::via: via,
            metadata::created_at: at,
            metadata::description?: note,
        };
        let id = record.root().expect("an ack has one intrinsic root");
        fragment += record;
        name_fact(&mut fragment, via, via_label);
        Ok((fragment, id))
    })
}

fn resolve(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "from", "reason", "false_alarm"])?;
    let id_arg = host
        .string("id")?
        .ok_or_else(|| "missing required argument `id`".to_owned())?;
    let from_arg = host
        .string("from")?
        .ok_or_else(|| "missing required argument `from`".to_owned())?;
    let by = required_from(&from_arg)?;
    let reason_arg = host
        .string("reason")?
        .ok_or_else(|| "missing required argument `reason`".to_owned())?;
    let false_alarm = host.flag("false_alarm")?.unwrap_or(false);
    record_on_alarm(host, &id_arg, by, "resolve", |alarm, by_id, at| {
        let reason_text = required_text(&reason_arg, "resolve reason")?;
        let mut fragment = Fragment::empty();
        let reason: TextHandle = fragment.put(reason_text);
        let mut tags = vec![KIND_RESOLVE];
        if false_alarm {
            tags.push(KIND_FALSE_ALARM);
        }
        let record = entity! {
            metadata::tag*: tags,
            attrs::of: alarm,
            message::from: by_id,
            metadata::created_at: at,
            metadata::description: reason,
        };
        let id = record.root().expect("a resolve has one intrinsic root");
        fragment += record;
        Ok((fragment, id))
    })
}

fn note(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "from", "text"])?;
    let id_arg = host
        .string("id")?
        .ok_or_else(|| "missing required argument `id`".to_owned())?;
    let from_arg = host
        .string("from")?
        .ok_or_else(|| "missing required argument `from`".to_owned())?;
    let by = required_from(&from_arg)?;
    let text_arg = host
        .string("text")?
        .ok_or_else(|| "missing required argument `text`".to_owned())?;
    record_on_alarm(host, &id_arg, by, "note", |alarm, by_id, at| {
        let note_text = required_text(&text_arg, "note")?;
        let mut fragment = Fragment::empty();
        let text: TextHandle = fragment.put(note_text);
        let record = entity! {
            metadata::tag: &KIND_NOTE,
            attrs::of: alarm,
            message::from: by_id,
            metadata::created_at: at,
            metadata::description: text,
        };
        let id = record.root().expect("a note has one intrinsic root");
        fragment += record;
        Ok((fragment, id))
    })
}
