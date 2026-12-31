//! Relations faculty (all 27 MCP tools) as a native Rust guest.
//!
//! Preserves exact open-world TribleSpace patterns, intrinsic snapshot DAGs
//! (profiles, lifecycles, groups, identity verdicts, organisations, and ties),
//! fork visibility, and per-operation completeness semantics of hosted
//! `faculties::relations`:
//! - Strict operations that supersede a head or refuse from absence call
//!   `Host::require_complete(DEFAULT_SCOPE_ID)` before deciding.
//! - Reads and pure appends (`relations_add`, `relations_tie_add`,
//!   `relations_tie_end`, and all `list`/`show`/`ties` tools) run over what is
//!   resident and let the host attach unread-foundation notes.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use erlkonig_guest::{Host, HostTexts};
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::macros::{entity, find, pattern};
use triblespace::prelude::{
    blobencodings::UTF8String,
    inlineencodings::Handle,
    ExclusiveId, Fragment, Inline,
};

mod time;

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
#[path = "../../../../faculties/src/schemas/relations.rs"]
mod relations_schema;

use relations_schema::validity::{self, Bound};
use relations_schema::{
    group, identity, lifecycle, profile, relations as legacy, tie, DEFAULT_SCOPE_ID, KIND_COLONY,
    KIND_GROUP, KIND_GROUP_SNAPSHOT, KIND_IDENTITY_VERDICT, KIND_ORGANISATION,
    KIND_ORGANISATION_LIFECYCLE, KIND_ORGANISATION_PROFILE, KIND_PERSON_ID, KIND_PERSON_LIFECYCLE,
    KIND_PERSON_PROFILE, KIND_TIE,
};
use time::{format_when, parse_when, ObservedAt};

type TextHandle = Inline<Handle<UTF8String>>;

erlkonig_guest::export_faculty! {
    "erlkonig_relations_add" => add,
    "erlkonig_relations_set" => set,
    "erlkonig_relations_reconcile" => reconcile,
    "erlkonig_relations_list" => list,
    "erlkonig_relations_show" => show,
    "erlkonig_relations_retire" => retire,
    "erlkonig_relations_unretire" => unretire,
    "erlkonig_relations_group_create" => group_create,
    "erlkonig_relations_group_add" => group_add,
    "erlkonig_relations_group_remove" => group_remove,
    "erlkonig_relations_group_rename" => group_rename,
    "erlkonig_relations_group_colony" => group_colony,
    "erlkonig_relations_group_reconcile" => group_reconcile,
    "erlkonig_relations_group_list" => group_list,
    "erlkonig_relations_group_show" => group_show,
    "erlkonig_relations_identity_resolve" => identity_resolve,
    "erlkonig_relations_identity_list" => identity_list,
    "erlkonig_relations_org_add" => org_add,
    "erlkonig_relations_org_set" => org_set,
    "erlkonig_relations_org_list" => org_list,
    "erlkonig_relations_org_show" => org_show,
    "erlkonig_relations_org_retire" => org_retire,
    "erlkonig_relations_org_unretire" => org_unretire,
    "erlkonig_relations_tie_add" => tie_add,
    "erlkonig_relations_tie_end" => tie_end,
    "erlkonig_relations_tie_correct" => tie_correct,
    "erlkonig_relations_ties" => ties,
}

// ── Shared domain types & helpers ───────────────────────────────────────────

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum EntryKind {
    Person,
    Organisation,
}

impl EntryKind {
    const ALL: [EntryKind; 2] = [EntryKind::Person, EntryKind::Organisation];

    fn anchor_tag(self) -> Id {
        match self {
            Self::Person => KIND_PERSON_ID,
            Self::Organisation => KIND_ORGANISATION,
        }
    }

    fn profile_tag(self) -> Id {
        match self {
            Self::Person => KIND_PERSON_PROFILE,
            Self::Organisation => KIND_ORGANISATION_PROFILE,
        }
    }

    fn lifecycle_tag(self) -> Id {
        match self {
            Self::Person => KIND_PERSON_LIFECYCLE,
            Self::Organisation => KIND_ORGANISATION_LIFECYCLE,
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Organisation => "organisation",
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct ProfileInput {
    label: String,
    aliases: Vec<String>,
    affinities: Vec<String>,
    first_name: Option<String>,
    last_name: Option<String>,
    display_name: Option<String>,
    note: Option<String>,
    teams_user_ids: Vec<String>,
    emails: Vec<String>,
    phones: Vec<String>,
    company: Option<String>,
    position: Option<String>,
    profile_urls: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum ProfileField {
    Aliases,
    Affinities,
    FirstName,
    LastName,
    DisplayName,
    Note,
    TeamsUserIds,
    Emails,
    Phones,
    Company,
    Position,
    ProfileUrls,
}

#[derive(Clone, Debug, Default)]
struct ProfilePatch {
    label: Option<String>,
    aliases: Option<Vec<String>>,
    affinities: Option<Vec<String>>,
    first_name: Option<String>,
    last_name: Option<String>,
    display_name: Option<String>,
    note: Option<String>,
    teams_user_ids: Option<Vec<String>>,
    emails: Option<Vec<String>>,
    phones: Option<Vec<String>>,
    company: Option<String>,
    position: Option<String>,
    profile_urls: Option<Vec<String>>,
    clear: Vec<ProfileField>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ProfileSnapshot {
    id: Id,
    person: Id,
    label: TextHandle,
    aliases: Vec<TextHandle>,
    affinities: Vec<TextHandle>,
    first_name: Option<TextHandle>,
    last_name: Option<TextHandle>,
    display_name: Option<TextHandle>,
    note: Option<TextHandle>,
    teams_user_ids: Vec<TextHandle>,
    emails: Vec<TextHandle>,
    phones: Vec<TextHandle>,
    company: Option<TextHandle>,
    position: Option<TextHandle>,
    profile_urls: Vec<TextHandle>,
    predecessors: Vec<Id>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct LifecycleSnapshot {
    id: Id,
    person: Id,
    retired: bool,
    predecessors: Vec<Id>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct GroupSnapshot {
    id: Id,
    group: Id,
    name: TextHandle,
    members: Vec<Id>,
    predecessors: Vec<Id>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct IdentityVerdict {
    id: Id,
    low: Id,
    high: Id,
    same: bool,
    predecessors: Vec<Id>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Head {
    Missing,
    Unique(Id),
    Forked(Vec<Id>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum SelectorOutcome {
    Missing,
    Unique(Id),
    Ambiguous(Vec<Id>),
    Forked { forked: Vec<Id>, settled: Vec<Id> },
    Invalid(String),
}

impl SelectorOutcome {
    fn candidates(&self) -> Vec<Id> {
        match self {
            Self::Unique(id) => vec![*id],
            Self::Ambiguous(ids) => ids.clone(),
            Self::Forked { forked, settled } => {
                sorted_ids(forked.iter().copied().chain(settled.iter().copied()))
            }
            Self::Missing | Self::Invalid(_) => Vec::new(),
        }
    }

    fn require_unique(self, kind: &str, input: &str) -> Result<Id, String> {
        match self {
            Self::Unique(id) => Ok(id),
            Self::Missing => Err(format!("no {kind} matches '{input}'")),
            Self::Ambiguous(ids) => Err(format!(
                "multiple {kind}s match '{input}': {}",
                ids.iter()
                    .map(|id| format!("{id:x}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            Self::Forked { forked, settled } => {
                let mut message = format!(
                    "cannot resolve {kind} '{input}': unreconciled {kind} state on {}",
                    forked
                        .iter()
                        .map(|id| format!("{id:x}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                if !settled.is_empty() {
                    message.push_str(&format!(
                        " (also matched, but not selectable while the fork stands: {})",
                        settled
                            .iter()
                            .map(|id| format!("{id:x}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                Err(message)
            }
            Self::Invalid(reason) => Err(format!("invalid {kind} selector '{input}': {reason}")),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PeopleFilter {
    Active,
    All,
    Retired,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct TieClaim {
    id: Id,
    subject: Id,
    relation: TextHandle,
    object: Id,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct TieAnnotation {
    sources: Vec<String>,
    started_at: Option<ObservedAt>,
    finished_at: Option<ObservedAt>,
    created_at: Option<ObservedAt>,
    author: Option<Id>,
}

fn fmt_id(id: Id) -> String {
    format!("{id:x}")
}

fn hex_32(bytes: [u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn read_text(texts: &HostTexts<'_>, handle: TextHandle) -> Result<String, String> {
    let Some(bytes) = texts.try_get_raw(handle.raw).map_err(|e| format!("{e:?}"))? else {
        return Err(format!(
            "read Relations text payload {}",
            hex_32(handle.raw)
        ));
    };
    String::from_utf8(bytes.to_vec()).map_err(|error| {
        format!(
            "read Relations text payload {}: invalid UTF-8 ({error})",
            hex_32(handle.raw)
        )
    })
}

fn try_read_text(texts: &HostTexts<'_>, handle: TextHandle) -> Option<String> {
    read_text(texts, handle).ok()
}

fn sorted_ids(values: impl IntoIterator<Item = Id>) -> Vec<Id> {
    let mut values: Vec<Id> = values.into_iter().collect();
    values.sort_unstable();
    values.dedup();
    values
}

fn sorted_handles(values: impl IntoIterator<Item = TextHandle>) -> Vec<TextHandle> {
    let mut values: Vec<TextHandle> = values.into_iter().collect();
    values.sort_unstable_by_key(|value| value.raw);
    values.dedup();
    values
}

fn sorted_strings(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut values: Vec<String> = values.into_iter().collect();
    values.sort();
    values.dedup();
    values
}

fn sorted_observations(values: impl IntoIterator<Item = ObservedAt>) -> Vec<ObservedAt> {
    let mut values: Vec<_> = values.into_iter().collect();
    values.sort_unstable_by_key(|value| value.raw);
    values.dedup();
    values
}

fn lookup_key(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

fn required_text(value: impl Into<String>, field: &str) -> Result<String, String> {
    let value = value.into();
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} is empty"));
    }
    if trimmed.bytes().any(|byte| byte == 0) {
        return Err(format!("{field} contains a NUL byte"));
    }
    Ok(trimmed.to_owned())
}

fn optional_text(value: Option<String>, field: &str) -> Result<Option<String>, String> {
    value.map(|value| required_text(value, field)).transpose()
}

fn text_set(values: Vec<String>, field: &str) -> Result<Vec<String>, String> {
    let mut values: Vec<String> = values
        .into_iter()
        .map(|value| required_text(value, field))
        .collect::<Result<_, _>>()?;
    values.sort();
    values.dedup();
    Ok(values)
}

fn source_set(mut values: Vec<String>) -> Result<Vec<String>, String> {
    if values
        .iter()
        .any(|value| value.bytes().any(|byte| byte == 0))
    {
        return Err("source contains a NUL byte".to_owned());
    }
    values.sort();
    values.dedup();
    Ok(values)
}

// ── Fragment builders ───────────────────────────────────────────────────────

fn provenance_record(anchor: Id, sources: &[String], observed_at: &[ObservedAt]) -> Fragment {
    entity! { ExclusiveId::force_ref(&anchor) @
        legacy::source*: sources.iter().map(String::as_str),
        metadata::created_at*: observed_at.iter(),
    }
}

fn person_provenance_fragment(
    person: Id,
    sources: Vec<String>,
    observed_at: &[ObservedAt],
) -> Result<Fragment, String> {
    let sources = source_set(sources)?;
    let observed_at = sorted_observations(observed_at.iter().copied());
    Ok(provenance_record(person, &sources, &observed_at))
}

fn group_provenance_fragment(group: Id, observed_at: &[ObservedAt]) -> Fragment {
    provenance_record(
        group,
        &[],
        &sorted_observations(observed_at.iter().copied()),
    )
}

fn anchor_fragment(anchor: Id, kind: Id) -> Fragment {
    entity! { ExclusiveId::force_ref(&anchor) @ metadata::tag: &kind }
}

fn profile_record_of(kind: EntryKind, snapshot: &ProfileSnapshot) -> Fragment {
    let tag = kind.profile_tag();
    entity! {
        metadata::tag: &tag,
        profile::of: &snapshot.person,
        metadata::name: snapshot.label,
        profile::alias*: snapshot.aliases.iter(),
        profile::affinity*: snapshot.affinities.iter(),
        profile::first_name?: snapshot.first_name,
        profile::last_name?: snapshot.last_name,
        profile::display_name?: snapshot.display_name,
        metadata::description?: snapshot.note,
        profile::teams_user_id*: snapshot.teams_user_ids.iter(),
        profile::email*: snapshot.emails.iter(),
        profile::phone*: snapshot.phones.iter(),
        profile::company?: snapshot.company,
        profile::position?: snapshot.position,
        profile::profile_url*: snapshot.profile_urls.iter(),
        metadata::supersedes*: snapshot.predecessors.iter(),
    }
}

fn lifecycle_record_of(kind: EntryKind, snapshot: &LifecycleSnapshot) -> Fragment {
    let tag = kind.lifecycle_tag();
    entity! {
        metadata::tag: &tag,
        lifecycle::of: &snapshot.person,
        lifecycle::retired: snapshot.retired,
        metadata::supersedes*: snapshot.predecessors.iter(),
    }
}

fn group_record(snapshot: &GroupSnapshot) -> Fragment {
    entity! {
        metadata::tag: &KIND_GROUP_SNAPSHOT,
        group::snapshot_of: &snapshot.group,
        metadata::name: snapshot.name,
        group::member*: snapshot.members.iter(),
        metadata::supersedes*: snapshot.predecessors.iter(),
    }
}

fn identity_record(snapshot: &IdentityVerdict) -> Fragment {
    entity! {
        metadata::tag: &KIND_IDENTITY_VERDICT,
        identity::low: &snapshot.low,
        identity::high: &snapshot.high,
        identity::same: snapshot.same,
        metadata::supersedes*: snapshot.predecessors.iter(),
    }
}

fn profile_fragment_of(
    kind: EntryKind,
    person: Id,
    input: ProfileInput,
    predecessors: &[Id],
) -> Result<Fragment, String> {
    let label = required_text(input.label, "label")?;
    let aliases = text_set(input.aliases, "alias")?;
    let affinities = text_set(input.affinities, "affinity")?;
    let teams_user_ids = text_set(input.teams_user_ids, "Teams user id")?;
    let emails = text_set(input.emails, "email")?;
    let phones = text_set(input.phones, "phone")?;
    let profile_urls = text_set(input.profile_urls, "profile URL")?;
    let first_name = optional_text(input.first_name, "first name")?;
    let last_name = optional_text(input.last_name, "last name")?;
    let display_name = optional_text(input.display_name, "display name")?;
    let company = optional_text(input.company, "company")?;
    let position = optional_text(input.position, "position")?;

    let mut fragment = Fragment::empty();
    let snapshot = ProfileSnapshot {
        id: person,
        person,
        label: fragment.put(label),
        aliases: aliases
            .into_iter()
            .map(|value| fragment.put(value))
            .collect(),
        affinities: affinities
            .into_iter()
            .map(|value| fragment.put(value))
            .collect(),
        first_name: first_name.map(|value| fragment.put(value)),
        last_name: last_name.map(|value| fragment.put(value)),
        display_name: display_name.map(|value| fragment.put(value)),
        note: input.note.map(|value| fragment.put(value)),
        teams_user_ids: teams_user_ids
            .into_iter()
            .map(|value| fragment.put(value))
            .collect(),
        emails: emails
            .into_iter()
            .map(|value| fragment.put(value))
            .collect(),
        phones: phones
            .into_iter()
            .map(|value| fragment.put(value))
            .collect(),
        company: company.map(|value| fragment.put(value)),
        position: position.map(|value| fragment.put(value)),
        profile_urls: profile_urls
            .into_iter()
            .map(|value| fragment.put(value))
            .collect(),
        predecessors: sorted_ids(predecessors.iter().copied()),
    };
    fragment += profile_record_of(kind, &snapshot);
    Ok(fragment)
}

fn lifecycle_fragment_of(
    kind: EntryKind,
    person: Id,
    retired: bool,
    predecessors: &[Id],
) -> Fragment {
    lifecycle_record_of(
        kind,
        &LifecycleSnapshot {
            id: person,
            person,
            retired,
            predecessors: sorted_ids(predecessors.iter().copied()),
        },
    )
}

fn entry_fragment(
    kind: EntryKind,
    anchor: Id,
    input: ProfileInput,
) -> Result<(Fragment, Id, Id), String> {
    let mut fragment = anchor_fragment(anchor, kind.anchor_tag());
    let profile = profile_fragment_of(kind, anchor, input, &[])?;
    let profile_id = profile
        .root()
        .expect("profile fragment has one intrinsic root");
    fragment += profile;
    let lifecycle = lifecycle_fragment_of(kind, anchor, false, &[]);
    let lifecycle_id = lifecycle
        .root()
        .expect("lifecycle fragment has one intrinsic root");
    fragment += lifecycle;
    Ok((fragment, profile_id, lifecycle_id))
}

fn group_snapshot_fragment(
    group_id: Id,
    name: impl Into<String>,
    members: &[Id],
    predecessors: &[Id],
) -> Result<Fragment, String> {
    let name = required_text(name, "group name")?;
    let mut fragment = Fragment::empty();
    let snapshot = GroupSnapshot {
        id: group_id,
        group: group_id,
        name: fragment.put(name),
        members: sorted_ids(members.iter().copied()),
        predecessors: sorted_ids(predecessors.iter().copied()),
    };
    fragment += group_record(&snapshot);
    Ok(fragment)
}

fn group_create_fragment(group_id: Id, name: impl Into<String>) -> Result<(Fragment, Id), String> {
    let mut fragment = anchor_fragment(group_id, KIND_GROUP);
    let snapshot = group_snapshot_fragment(group_id, name, &[], &[])?;
    let snapshot_id = snapshot
        .root()
        .expect("group snapshot fragment has one intrinsic root");
    fragment += snapshot;
    Ok((fragment, snapshot_id))
}

fn reconcile_group_fragment<P: TriblePattern>(
    facts: &P,
    group_id: Id,
    name: impl Into<String>,
    predecessors: &[Id],
) -> Result<Fragment, String> {
    let predecessors = sorted_ids(predecessors.iter().copied());
    if predecessors.len() < 2 {
        return Err("group reconciliation requires at least two distinct predecessors".to_owned());
    }
    let mut members = BTreeSet::new();
    for predecessor in &predecessors {
        let snapshot = group_snapshot(facts, *predecessor)
            .map_err(|e| format!("read group reconciliation predecessor {predecessor:x}: {e}"))?;
        if snapshot.group != group_id {
            return Err(format!(
                "group reconciliation predecessor {predecessor:x} belongs to group {:x}, not {group_id:x}",
                snapshot.group
            ));
        }
        members.extend(snapshot.members);
    }
    let members: Vec<_> = members.into_iter().collect();
    group_snapshot_fragment(group_id, name, &members, &predecessors)
}

fn colony_mark_fragment(group: Id) -> Fragment {
    entity! { ExclusiveId::force_ref(&group) @ metadata::tag: &KIND_COLONY }
}

fn identity_verdict_fragment(
    first: Id,
    second: Id,
    same: bool,
    predecessors: &[Id],
) -> Result<Fragment, String> {
    if first == second {
        return Err("identity verdict endpoints must be different people".to_owned());
    }
    let (low, high) = if first < second {
        (first, second)
    } else {
        (second, first)
    };
    Ok(identity_record(&IdentityVerdict {
        id: low,
        low,
        high,
        same,
        predecessors: sorted_ids(predecessors.iter().copied()),
    }))
}

fn tie_fragment(
    subject: Id,
    relation: impl Into<String>,
    object: Id,
    role: Option<String>,
) -> Result<Fragment, String> {
    if subject == object {
        return Err("a tie needs two different entries".to_owned());
    }
    let relation = required_text(relation, "relation")?;
    let role = optional_text(role, "role")?;
    let mut fragment = Fragment::empty();
    let relation = fragment.put(relation);
    let role = role.map(|role| fragment.put(role));
    fragment += entity! {
        metadata::tag: &KIND_TIE,
        tie::subject: &subject,
        tie::relation: relation,
        tie::object: &object,
        tie::role?: role,
    };
    Ok(fragment)
}

fn tie_annotation_fragment(tie: Id, annotation: TieAnnotation) -> Result<Fragment, String> {
    let sources = text_set(annotation.sources, "source")?;
    Ok(entity! { ExclusiveId::force_ref(&tie) @
        legacy::source*: sources.iter().map(String::as_str),
        metadata::started_at?: annotation.started_at,
        metadata::finished_at?: annotation.finished_at,
        metadata::created_at?: annotation.created_at,
        tie::author?: annotation.author.as_ref(),
    })
}

// ── Query & resolution ──────────────────────────────────────────────────────

fn ids_of_kind<P: TriblePattern>(facts: &P, kind: Id) -> BTreeSet<Id> {
    find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: kind }])).collect()
}

fn person_anchors<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    ids_of_kind(facts, KIND_PERSON_ID)
}

fn entry_anchors<P: TriblePattern>(facts: &P, kind: EntryKind) -> BTreeSet<Id> {
    ids_of_kind(facts, kind.anchor_tag())
}

fn entry_kinds<P: TriblePattern>(facts: &P, anchor: Id) -> Vec<EntryKind> {
    let tags: BTreeSet<Id> =
        find!(tag: Id, pattern!(facts, [{ anchor @ metadata::tag: ?tag }])).collect();
    EntryKind::ALL
        .into_iter()
        .filter(|kind| tags.contains(&kind.anchor_tag()))
        .collect()
}

fn group_anchors<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    ids_of_kind(facts, KIND_GROUP)
}

fn colony_anchors<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    let groups = group_anchors(facts);
    ids_of_kind(facts, KIND_COLONY)
        .into_iter()
        .filter(|id| groups.contains(id))
        .collect()
}

fn tie_ids<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    ids_of_kind(facts, KIND_TIE)
}

fn head_from(ids: BTreeSet<Id>, superseded: BTreeSet<Id>) -> Head {
    let heads: Vec<Id> = ids.difference(&superseded).copied().collect();
    match heads.as_slice() {
        [] => Head::Missing,
        [head] => Head::Unique(*head),
        _ => Head::Forked(heads),
    }
}

fn profile_head_of<P: TriblePattern>(facts: &P, person: Id, kind: EntryKind) -> Head {
    let tag = kind.profile_tag();
    let ids: BTreeSet<Id> = find!(
        id: Id,
        pattern!(facts, [{ ?id @
            metadata::tag: tag,
            profile::of: person,
            metadata::name: _?label,
        }])
    )
    .collect();
    let superseded = find!(
        predecessor: Id,
        pattern!(facts, [{ _?id @
            metadata::tag: tag,
            profile::of: person,
            metadata::name: _?label,
            metadata::supersedes: ?predecessor,
        }])
    )
    .collect();
    head_from(ids, superseded)
}

fn lifecycle_head_of<P: TriblePattern>(facts: &P, person: Id, kind: EntryKind) -> Head {
    let tag = kind.lifecycle_tag();
    let ids: BTreeSet<Id> = find!(
        id: Id,
        pattern!(facts, [{ ?id @
            metadata::tag: tag,
            lifecycle::of: person,
            lifecycle::retired: _?retired,
        }])
    )
    .collect();
    let superseded = find!(
        predecessor: Id,
        pattern!(facts, [{ _?id @
            metadata::tag: tag,
            lifecycle::of: person,
            lifecycle::retired: _?retired,
            metadata::supersedes: ?predecessor,
        }])
    )
    .collect();
    head_from(ids, superseded)
}

fn group_head<P: TriblePattern>(facts: &P, group_id: Id) -> Head {
    let ids: BTreeSet<Id> = find!(
        id: Id,
        pattern!(facts, [{ ?id @
            metadata::tag: &KIND_GROUP_SNAPSHOT,
            group::snapshot_of: group_id,
            metadata::name: _?name,
        }])
    )
    .collect();
    let superseded = find!(
        predecessor: Id,
        pattern!(facts, [{ _?id @
            metadata::tag: &KIND_GROUP_SNAPSHOT,
            group::snapshot_of: group_id,
            metadata::name: _?name,
            metadata::supersedes: ?predecessor,
        }])
    )
    .collect();
    head_from(ids, superseded)
}

fn pair(first: Id, second: Id) -> Result<(Id, Id), String> {
    if first == second {
        return Err("identity pair endpoints are equal".to_owned());
    }
    Ok(if first < second {
        (first, second)
    } else {
        (second, first)
    })
}

fn identity_head<P: TriblePattern>(facts: &P, first: Id, second: Id) -> Result<Head, String> {
    let (low, high) = pair(first, second)?;
    let ids: BTreeSet<Id> = find!(
        id: Id,
        pattern!(facts, [{ ?id @
            metadata::tag: &KIND_IDENTITY_VERDICT,
            identity::low: low,
            identity::high: high,
            identity::same: _?same,
        }])
    )
    .collect();
    let superseded = find!(
        predecessor: Id,
        pattern!(facts, [{ _?id @
            metadata::tag: &KIND_IDENTITY_VERDICT,
            identity::low: low,
            identity::high: high,
            identity::same: _?same,
            metadata::supersedes: ?predecessor,
        }])
    )
    .collect();
    Ok(head_from(ids, superseded))
}

fn profile_snapshot_of<P: TriblePattern>(
    facts: &P,
    id: Id,
    kind: EntryKind,
) -> Result<ProfileSnapshot, String> {
    let tag = kind.profile_tag();
    let (person, label) = find!(
        (person: Id, label: TextHandle),
        pattern!(facts, [{ id @
            metadata::tag: tag,
            profile::of: ?person,
            metadata::name: ?label,
        }])
    )
    .min_by(|(lp, ll), (rp, rl)| lp.cmp(rp).then_with(|| ll.raw.cmp(&rl.raw)))
    .ok_or_else(|| format!("Relations entity {id:x} has no decodable profile projection"))?;
    Ok(ProfileSnapshot {
        id,
        person,
        label,
        aliases: sorted_handles(
            find!(v: TextHandle, pattern!(facts, [{ id @ profile::alias: ?v }])),
        ),
        affinities: sorted_handles(find!(
            v: TextHandle,
            pattern!(facts, [{ id @ profile::affinity: ?v }])
        )),
        first_name: find!(v: TextHandle, pattern!(facts, [{ id @ profile::first_name: ?v }]))
            .min_by_key(|v| v.raw),
        last_name: find!(v: TextHandle, pattern!(facts, [{ id @ profile::last_name: ?v }]))
            .min_by_key(|v| v.raw),
        display_name: find!(v: TextHandle, pattern!(facts, [{ id @ profile::display_name: ?v }]))
            .min_by_key(|v| v.raw),
        note: find!(v: TextHandle, pattern!(facts, [{ id @ metadata::description: ?v }]))
            .min_by_key(|v| v.raw),
        teams_user_ids: sorted_handles(find!(
            v: TextHandle,
            pattern!(facts, [{ id @ profile::teams_user_id: ?v }])
        )),
        emails: sorted_handles(find!(
            v: TextHandle,
            pattern!(facts, [{ id @ profile::email: ?v }])
        )),
        phones: sorted_handles(find!(
            v: TextHandle,
            pattern!(facts, [{ id @ profile::phone: ?v }])
        )),
        company: find!(v: TextHandle, pattern!(facts, [{ id @ profile::company: ?v }]))
            .min_by_key(|v| v.raw),
        position: find!(v: TextHandle, pattern!(facts, [{ id @ profile::position: ?v }]))
            .min_by_key(|v| v.raw),
        profile_urls: sorted_handles(find!(
            v: TextHandle,
            pattern!(facts, [{ id @ profile::profile_url: ?v }])
        )),
        predecessors: sorted_ids(find!(
            v: Id,
            pattern!(facts, [{ id @ metadata::supersedes: ?v }])
        )),
    })
}

fn lifecycle_snapshot_of<P: TriblePattern>(
    facts: &P,
    id: Id,
    kind: EntryKind,
) -> Result<LifecycleSnapshot, String> {
    let tag = kind.lifecycle_tag();
    let (person, retired) = find!(
        (person: Id, retired: bool),
        pattern!(facts, [{ id @
            metadata::tag: tag,
            lifecycle::of: ?person,
            lifecycle::retired: ?retired,
        }])
    )
    .min_by(|left, right| left.cmp(right))
    .ok_or_else(|| format!("Relations entity {id:x} has no decodable lifecycle projection"))?;
    Ok(LifecycleSnapshot {
        id,
        person,
        retired,
        predecessors: sorted_ids(find!(
            v: Id,
            pattern!(facts, [{ id @ metadata::supersedes: ?v }])
        )),
    })
}

fn group_snapshot<P: TriblePattern>(facts: &P, id: Id) -> Result<GroupSnapshot, String> {
    let (group, name) = find!(
        (group: Id, name: TextHandle),
        pattern!(facts, [{ id @
            metadata::tag: &KIND_GROUP_SNAPSHOT,
            group::snapshot_of: ?group,
            metadata::name: ?name,
        }])
    )
    .min_by(|(lg, ln), (rg, rn)| lg.cmp(rg).then_with(|| ln.raw.cmp(&rn.raw)))
    .ok_or_else(|| format!("Relations entity {id:x} has no decodable group projection"))?;
    Ok(GroupSnapshot {
        id,
        group,
        name,
        members: sorted_ids(find!(v: Id, pattern!(facts, [{ id @ group::member: ?v }]))),
        predecessors: sorted_ids(find!(
            v: Id,
            pattern!(facts, [{ id @ metadata::supersedes: ?v }])
        )),
    })
}

fn identity_verdict<P: TriblePattern>(facts: &P, id: Id) -> Result<IdentityVerdict, String> {
    let (low, high, same) = find!(
        (low: Id, high: Id, same: bool),
        pattern!(facts, [{ id @
            metadata::tag: &KIND_IDENTITY_VERDICT,
            identity::low: ?low,
            identity::high: ?high,
            identity::same: ?same,
        }])
    )
    .min_by(|left, right| left.cmp(right))
    .ok_or_else(|| format!("Relations entity {id:x} has no decodable identity projection"))?;
    Ok(IdentityVerdict {
        id,
        low,
        high,
        same,
        predecessors: sorted_ids(find!(
            v: Id,
            pattern!(facts, [{ id @ metadata::supersedes: ?v }])
        )),
    })
}

fn profile_input(texts: &HostTexts<'_>, snapshot: &ProfileSnapshot) -> Result<ProfileInput, String> {
    let read_all = |handles: &[TextHandle]| -> Result<Vec<String>, String> {
        handles
            .iter()
            .map(|&handle| read_text(texts, handle))
            .collect()
    };
    Ok(ProfileInput {
        label: read_text(texts, snapshot.label)?,
        aliases: read_all(&snapshot.aliases)?,
        affinities: read_all(&snapshot.affinities)?,
        first_name: snapshot
            .first_name
            .map(|h| read_text(texts, h))
            .transpose()?,
        last_name: snapshot
            .last_name
            .map(|h| read_text(texts, h))
            .transpose()?,
        display_name: snapshot
            .display_name
            .map(|h| read_text(texts, h))
            .transpose()?,
        note: snapshot.note.map(|h| read_text(texts, h)).transpose()?,
        teams_user_ids: read_all(&snapshot.teams_user_ids)?,
        emails: read_all(&snapshot.emails)?,
        phones: read_all(&snapshot.phones)?,
        company: snapshot.company.map(|h| read_text(texts, h)).transpose()?,
        position: snapshot.position.map(|h| read_text(texts, h)).transpose()?,
        profile_urls: read_all(&snapshot.profile_urls)?,
    })
}

fn current_profile_of<P: TriblePattern>(
    facts: &P,
    person: Id,
    kind: EntryKind,
) -> Result<ProfileSnapshot, String> {
    let noun = kind.noun();
    match profile_head_of(facts, person, kind) {
        Head::Unique(id) => profile_snapshot_of(facts, id, kind),
        Head::Missing => Err(format!("{noun} {person:x} has no profile")),
        Head::Forked(heads) => Err(format!(
            "{noun} {person:x} profile is forked across {} heads: {}",
            heads.len(),
            heads
                .iter()
                .map(|id| format!("{id:x}"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn current_group<P: TriblePattern>(facts: &P, group_id: Id) -> Result<GroupSnapshot, String> {
    match group_head(facts, group_id) {
        Head::Unique(id) => group_snapshot(facts, id),
        Head::Missing => Err(format!("group {group_id:x} has no snapshot")),
        Head::Forked(heads) => Err(format!(
            "group {group_id:x} is forked across {} heads: {}",
            heads.len(),
            heads
                .iter()
                .map(|id| format!("{id:x}"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn sources_of<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    entity: Id,
) -> Result<Vec<String>, String> {
    Ok(sorted_strings(
        find!(
            value: TextHandle,
            pattern!(facts, [{ entity @ legacy::source: ?value }])
        )
        .map(|value| read_text(texts, value))
        .collect::<Result<Vec<_>, _>>()?,
    ))
}

fn creation_observations<P: TriblePattern>(facts: &P, anchor: Id) -> Vec<ObservedAt> {
    sorted_observations(find!(
        value: ObservedAt,
        pattern!(facts, [{ anchor @ metadata::created_at: ?value }])
    ))
}

fn profile_matches(
    texts: &HostTexts<'_>,
    snapshot: &ProfileSnapshot,
    key: &str,
) -> Result<bool, String> {
    if lookup_key(&read_text(texts, snapshot.label)?) == key {
        return Ok(true);
    }
    for &alias in &snapshot.aliases {
        if lookup_key(&read_text(texts, alias)?) == key {
            return Ok(true);
        }
    }
    Ok(false)
}

fn id_candidates(input: &str, anchors: &BTreeSet<Id>) -> (bool, BTreeSet<Id>) {
    if !input.is_empty() && input.bytes().all(|byte| byte.is_ascii_hexdigit()) {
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
    match settled.into_iter().collect::<Vec<_>>().as_slice() {
        [] if !retired.is_empty() => SelectorOutcome::Invalid(format!(
            "the only match is retired and therefore not addressable: {} (`relations unretire` \
             to restore it)",
            retired
                .iter()
                .map(|id| format!("{id:x}"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
        [] => SelectorOutcome::Missing,
        [id] => SelectorOutcome::Unique(*id),
        ids => SelectorOutcome::Ambiguous(ids.to_vec()),
    }
}

fn retired_verdict<P: TriblePattern>(
    facts: &P,
    person: Id,
    state: &Head,
    kind: EntryKind,
) -> Result<Option<bool>, String> {
    match state {
        Head::Unique(id) => Ok(Some(lifecycle_snapshot_of(facts, *id, kind)?.retired)),
        Head::Forked(heads) => {
            let values: BTreeSet<bool> = heads
                .iter()
                .map(|id| Ok(lifecycle_snapshot_of(facts, *id, kind)?.retired))
                .collect::<Result<_, String>>()?;
            Ok(match values.len() {
                1 => values.into_iter().next(),
                _ => None,
            })
        }
        Head::Missing => Err(format!(
            "{} {person:x} has no lifecycle snapshot",
            kind.noun()
        )),
    }
}

fn resolve_entry<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    input: &str,
    include_retired: bool,
    kinds: &[EntryKind],
) -> Result<SelectorOutcome, String> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(SelectorOutcome::Invalid("empty selector".to_owned()));
    }
    let anchors: Vec<(Id, EntryKind)> = kinds
        .iter()
        .flat_map(|&kind| {
            entry_anchors(facts, kind)
                .into_iter()
                .map(move |id| (id, kind))
        })
        .collect();
    let all: BTreeSet<Id> = anchors.iter().map(|(id, _)| *id).collect();
    let normalized = input.to_ascii_lowercase();
    let (exact_id, id_matches) = id_candidates(&normalized, &all);
    if exact_id && id_matches.is_empty() {
        return Ok(SelectorOutcome::Missing);
    }

    let key = lookup_key(input);
    let mut settled = BTreeSet::new();
    let mut forked = BTreeSet::new();
    let mut retired = BTreeSet::new();
    for (person, kind) in anchors {
        if exact_id && !id_matches.contains(&person) {
            continue;
        }
        let noun = kind.noun();
        let profile_state = profile_head_of(facts, person, kind);
        if matches!(profile_state, Head::Missing) {
            return Err(format!("{noun} {person:x} has no profile snapshot"));
        }
        let label_matches = id_matches.contains(&person)
            || match &profile_state {
                Head::Unique(id) => {
                    profile_matches(texts, &profile_snapshot_of(facts, *id, kind)?, &key)?
                }
                Head::Forked(heads) => {
                    let mut matches = false;
                    for head in heads {
                        let snapshot = profile_snapshot_of(facts, *head, kind)?;
                        if profile_matches(texts, &snapshot, &key)? {
                            matches = true;
                            break;
                        }
                    }
                    matches
                }
                Head::Missing => return Err(format!("{noun} {person:x} has no profile snapshot")),
            };
        if !id_matches.contains(&person) && (exact_id || !label_matches) {
            continue;
        }
        let lifecycle_state = lifecycle_head_of(facts, person, kind);
        let retired_state = retired_verdict(facts, person, &lifecycle_state, kind)?;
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

fn resolve_person<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    input: &str,
    include_retired: bool,
) -> Result<SelectorOutcome, String> {
    resolve_entry(texts, facts, input, include_retired, &[EntryKind::Person])
}

fn resolve_organisation<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    input: &str,
    include_retired: bool,
) -> Result<SelectorOutcome, String> {
    resolve_entry(
        texts,
        facts,
        input,
        include_retired,
        &[EntryKind::Organisation],
    )
}

fn resolve_person_anchor<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    selector: &str,
    include_retired: bool,
) -> Result<Id, String> {
    match resolve_person(texts, facts, selector, include_retired)? {
        SelectorOutcome::Unique(id) => Ok(id),
        SelectorOutcome::Forked {
            ref forked,
            ref settled,
        } if forked.len() == 1 && settled.is_empty() => Ok(forked[0]),
        outcome => outcome.require_unique("person", selector),
    }
}

fn resolve_entry_anchor<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    selector: &str,
    include_retired: bool,
    kinds: &[EntryKind],
) -> Result<(Id, EntryKind), String> {
    let noun = match kinds {
        [kind] => kind.noun(),
        _ => "entry",
    };
    let id = match resolve_entry(texts, facts, selector, include_retired, kinds)? {
        SelectorOutcome::Unique(id) => id,
        SelectorOutcome::Forked {
            ref forked,
            ref settled,
        } if forked.len() == 1 && settled.is_empty() => forked[0],
        outcome => outcome.require_unique(noun, selector)?,
    };
    let kind = entry_kinds(facts, id)
        .into_iter()
        .find(|kind| kinds.contains(kind))
        .expect("a resolved entry carries one of the requested kinds");
    Ok((id, kind))
}

fn resolve_tie_end<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    selector: &str,
) -> Result<Id, String> {
    match resolve_entry_anchor(texts, facts, selector, false, &EntryKind::ALL) {
        Ok((id, _)) => Ok(id),
        Err(live) => resolve_entry_anchor(texts, facts, selector, true, &EntryKind::ALL)
            .map(|(id, _)| id)
            .map_err(|_| live),
    }
}

fn resolve_group<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    input: &str,
) -> Result<SelectorOutcome, String> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(SelectorOutcome::Invalid("empty selector".to_owned()));
    }
    let anchors = group_anchors(facts);
    let normalized = input.to_ascii_lowercase();
    let (exact_id, id_matches) = id_candidates(&normalized, &anchors);
    if exact_id && id_matches.is_empty() {
        return Ok(SelectorOutcome::Missing);
    }
    let key = lookup_key(input);
    let mut settled = BTreeSet::new();
    let mut forked = BTreeSet::new();
    for group_id in anchors {
        if exact_id && !id_matches.contains(&group_id) {
            continue;
        }
        let state = group_head(facts, group_id);
        let label_matches = id_matches.contains(&group_id)
            || match &state {
                Head::Unique(id) => {
                    let snapshot = group_snapshot(facts, *id)?;
                    lookup_key(&read_text(texts, snapshot.name)?) == key
                }
                Head::Forked(heads) => {
                    let mut matches = false;
                    for head in heads {
                        let snapshot = group_snapshot(facts, *head)?;
                        if lookup_key(&read_text(texts, snapshot.name)?) == key {
                            matches = true;
                            break;
                        }
                    }
                    matches
                }
                Head::Missing => return Err(format!("group {group_id:x} has no snapshot")),
            };
        if !id_matches.contains(&group_id) && (exact_id || !label_matches) {
            continue;
        }
        match state {
            Head::Unique(_) => {
                settled.insert(group_id);
            }
            Head::Forked(_) => {
                forked.insert(group_id);
            }
            Head::Missing => return Err(format!("group {group_id:x} has no snapshot")),
        }
    }
    Ok(selector_outcome(settled, forked, BTreeSet::new()))
}

fn resolve_group_anchor<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    selector: &str,
) -> Result<Id, String> {
    match resolve_group(texts, facts, selector)? {
        SelectorOutcome::Unique(id) => Ok(id),
        SelectorOutcome::Forked {
            ref forked,
            ref settled,
        } if forked.len() == 1 && settled.is_empty() => Ok(forked[0]),
        outcome => outcome.require_unique("group", selector),
    }
}

fn resolve_tie<P: TriblePattern>(facts: &P, input: &str) -> SelectorOutcome {
    let input = input.trim().to_ascii_lowercase();
    if input.is_empty() {
        return SelectorOutcome::Invalid("empty selector".to_owned());
    }
    if !input.bytes().all(|byte| byte.is_ascii_hexdigit()) || input.len() > 32 {
        return SelectorOutcome::Invalid("a tie is selected by its id or an id prefix".to_owned());
    }
    let (_, matches) = id_candidates(&input, &tie_ids(facts));
    selector_outcome(matches, BTreeSet::new(), BTreeSet::new())
}

fn resolve_author<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    persona: Option<&str>,
) -> Result<Option<Id>, String> {
    persona
        .map(|persona| {
            resolve_person(texts, facts, persona, false)?.require_unique("persona", persona)
        })
        .transpose()
}

fn head_ids(head: Head, subject: &str) -> Result<Vec<Id>, String> {
    match head {
        Head::Missing => Err(format!("{subject} has no snapshot")),
        Head::Unique(id) => Ok(vec![id]),
        Head::Forked(ids) => Ok(ids),
    }
}

fn resolve_head_selector(raw: &str, heads: &[Id], label: &str) -> Result<Id, String> {
    let raw = raw.trim().to_ascii_lowercase();
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_hexdigit()) || raw.len() > 32 {
        return Err(format!("invalid {label} head selector '{raw}'"));
    }
    let matches: Vec<Id> = heads
        .iter()
        .copied()
        .filter(|id| format!("{id:x}").starts_with(&raw))
        .collect();
    match matches.as_slice() {
        [] => Err(format!("'{raw}' is not a current {label} head")),
        [id] => Ok(*id),
        _ => Err(format!("'{raw}' matches multiple current {label} heads")),
    }
}

fn entry_label<P: TriblePattern>(texts: &HostTexts<'_>, facts: &P, anchor: Id) -> String {
    for kind in entry_kinds(facts, anchor) {
        if let Ok(profile) = current_profile_of(facts, anchor, kind) {
            if let Some(label) = try_read_text(texts, profile.label) {
                return label;
            }
        }
    }
    if let Head::Unique(snapshot) = group_head(facts, anchor) {
        if let Ok(snapshot) = group_snapshot(facts, snapshot) {
            if let Some(name) = try_read_text(texts, snapshot.name) {
                return name;
            }
        }
    }
    fmt_id(anchor)
}

// ── Identity equivalence ────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IdentityRelation {
    Same,
    Distinct,
    Unknown,
}

struct IdentityComponents {
    parent: HashMap<Id, Id>,
    distinct_components: BTreeSet<(Id, Id)>,
    contradictions: BTreeSet<Id>,
    poisoned_components: BTreeSet<Id>,
    mixed_forked_pairs: BTreeSet<(Id, Id)>,
}

fn find_root(parent: &HashMap<Id, Id>, mut id: Id) -> Id {
    while let Some(&next) = parent.get(&id) {
        if next == id {
            break;
        }
        id = next;
    }
    id
}

fn union_roots(parent: &mut HashMap<Id, Id>, first: Id, second: Id) {
    let first = find_root(parent, first);
    let second = find_root(parent, second);
    if first == second {
        return;
    }
    let (low, high) = if first < second {
        (first, second)
    } else {
        (second, first)
    };
    parent.insert(high, low);
}

impl IdentityComponents {
    fn from_facts<P: TriblePattern>(facts: &P) -> Result<Self, String> {
        let people = person_anchors(facts);
        let mut parent: HashMap<Id, Id> = people.iter().map(|&id| (id, id)).collect();
        let pairs: BTreeSet<(Id, Id)> = find!(
            (low: Id, high: Id),
            pattern!(facts, [
                { _?verdict @
                    metadata::tag: &KIND_IDENTITY_VERDICT,
                    identity::low: ?low,
                    identity::high: ?high,
                    identity::same: _?same,
                },
                { ?low @ metadata::tag: &KIND_PERSON_ID },
                { ?high @ metadata::tag: &KIND_PERSON_ID },
            ])
        )
        .filter(|(low, high)| low < high)
        .collect();

        let mut same = Vec::new();
        let mut distinct = Vec::new();
        let mut mixed_forked_pairs = BTreeSet::new();
        for (low, high) in pairs {
            match identity_head(facts, low, high)? {
                Head::Unique(id) => {
                    if identity_verdict(facts, id)?.same {
                        same.push((low, high));
                    } else {
                        distinct.push((low, high));
                    }
                }
                Head::Forked(heads) => {
                    let values: BTreeSet<bool> = heads
                        .into_iter()
                        .map(|id| Ok(identity_verdict(facts, id)?.same))
                        .collect::<Result<_, String>>()?;
                    if values.len() == 1 && values.contains(&true) {
                        same.push((low, high));
                    } else if values.len() == 1 && values.contains(&false) {
                        distinct.push((low, high));
                    } else {
                        mixed_forked_pairs.insert((low, high));
                    }
                }
                Head::Missing => unreachable!("pair came from a verdict"),
            }
        }

        for (low, high) in same {
            union_roots(&mut parent, low, high);
        }

        let mut contradictions = BTreeSet::new();
        let mut distinct_components = BTreeSet::new();
        for (low, high) in distinct {
            let low_root = find_root(&parent, low);
            let high_root = find_root(&parent, high);
            if low_root == high_root {
                contradictions.insert(low_root);
            } else if low_root < high_root {
                distinct_components.insert((low_root, high_root));
            } else {
                distinct_components.insert((high_root, low_root));
            }
        }
        let mut poisoned_components = BTreeSet::new();
        for &(low, high) in &mixed_forked_pairs {
            let low_root = find_root(&parent, low);
            let high_root = find_root(&parent, high);
            if low_root == high_root {
                poisoned_components.insert(low_root);
            }
        }
        Ok(Self {
            parent,
            distinct_components,
            contradictions,
            poisoned_components,
            mixed_forked_pairs,
        })
    }

    fn relation(&self, first: Id, second: Id) -> Result<IdentityRelation, String> {
        let first_root = find_root(&self.parent, first);
        let second_root = find_root(&self.parent, second);
        if self.contradictions.contains(&first_root)
            || self.contradictions.contains(&second_root)
            || self.poisoned_components.contains(&first_root)
            || self.poisoned_components.contains(&second_root)
        {
            return Err(
                "identity comparison touches a contradictory or unsettled component".to_owned(),
            );
        }
        if first_root == second_root {
            return Ok(IdentityRelation::Same);
        }
        let roots = if first_root < second_root {
            (first_root, second_root)
        } else {
            (second_root, first_root)
        };
        if self.mixed_forked_pairs.iter().any(|&(low, high)| {
            let low = find_root(&self.parent, low);
            let high = find_root(&self.parent, high);
            let pair_roots = if low < high { (low, high) } else { (high, low) };
            pair_roots == roots
        }) {
            return Err("identity comparison is unsettled by a forked pair verdict".to_owned());
        }
        if self.distinct_components.contains(&roots) {
            Ok(IdentityRelation::Distinct)
        } else {
            Ok(IdentityRelation::Unknown)
        }
    }

    fn equivalent(&self, first: Id, second: Id) -> Result<bool, String> {
        Ok(self.relation(first, second)? == IdentityRelation::Same)
    }
}

fn identity_heads<P: TriblePattern>(facts: &P) -> Result<BTreeMap<(Id, Id), Head>, String> {
    let pairs: BTreeSet<(Id, Id)> = find!(
        (low: Id, high: Id),
        pattern!(facts, [
            { _?verdict @
                metadata::tag: &KIND_IDENTITY_VERDICT,
                identity::low: ?low,
                identity::high: ?high,
                identity::same: _?same,
            },
            { ?low @ metadata::tag: &KIND_PERSON_ID },
            { ?high @ metadata::tag: &KIND_PERSON_ID },
        ])
    )
    .filter(|(low, high)| low < high)
    .collect();
    pairs
        .into_iter()
        .map(|pair| Ok((pair, identity_head(facts, pair.0, pair.1)?)))
        .collect()
}

// ── Ties queries ────────────────────────────────────────────────────────────

fn ties_touching<P: TriblePattern>(facts: &P, anchor: Id) -> Vec<TieClaim> {
    let outgoing = find!(
        (id: Id, relation: TextHandle, object: Id),
        pattern!(facts, [{ ?id @
            metadata::tag: &KIND_TIE,
            tie::subject: anchor,
            tie::relation: ?relation,
            tie::object: ?object,
        }])
    )
    .map(|(id, relation, object)| (id, anchor, relation.raw, object, relation));
    let incoming = find!(
        (id: Id, subject: Id, relation: TextHandle),
        pattern!(facts, [{ ?id @
            metadata::tag: &KIND_TIE,
            tie::subject: ?subject,
            tie::relation: ?relation,
            tie::object: anchor,
        }])
    )
    .map(|(id, subject, relation)| (id, subject, relation.raw, anchor, relation));
    let claims: BTreeMap<_, TextHandle> = outgoing
        .chain(incoming)
        .map(|(id, subject, raw, object, relation)| ((id, subject, raw, object), relation))
        .collect();
    claims
        .into_iter()
        .map(|((id, subject, _, object), relation)| TieClaim {
            id,
            subject,
            relation,
            object,
        })
        .collect()
}

fn tie_claims<P: TriblePattern>(facts: &P, tie: Id) -> Vec<TieClaim> {
    let mut claims: Vec<TieClaim> = find!(
        (subject: Id, relation: TextHandle, object: Id),
        pattern!(facts, [{ tie @
            metadata::tag: &KIND_TIE,
            tie::subject: ?subject,
            tie::relation: ?relation,
            tie::object: ?object,
        }])
    )
    .map(|(subject, relation, object)| TieClaim {
        id: tie,
        subject,
        relation,
        object,
    })
    .collect();
    claims.sort_by(|left, right| {
        (left.subject, left.relation.raw, left.object).cmp(&(
            right.subject,
            right.relation.raw,
            right.object,
        ))
    });
    claims
}

fn tie_roles<P: TriblePattern>(facts: &P, tie: Id) -> Vec<TextHandle> {
    sorted_handles(find!(v: TextHandle, pattern!(facts, [{ tie @ tie::role: ?v }])))
}

fn tie_authors<P: TriblePattern>(facts: &P, tie: Id) -> Vec<Id> {
    sorted_ids(find!(v: Id, pattern!(facts, [{ tie @ tie::author: ?v }])))
}

// ── Patch application & argument decoding ───────────────────────────────────

fn replacement_conflict(
    clears: &HashSet<ProfileField>,
    field: ProfileField,
    replacement_present: bool,
) -> Result<(), String> {
    if clears.contains(&field) && replacement_present {
        return Err(format!("clearing {field:?} conflicts with its replacement"));
    }
    Ok(())
}

fn apply_profile_patch(input: &mut ProfileInput, patch: ProfilePatch) -> Result<bool, String> {
    let before = input.clone();
    let clears: HashSet<ProfileField> = patch.clear.into_iter().collect();
    if let Some(label) = patch.label {
        input.label = label;
    }
    macro_rules! scalar {
        ($field:ident, $variant:ident) => {
            replacement_conflict(&clears, ProfileField::$variant, patch.$field.is_some())?;
            if clears.contains(&ProfileField::$variant) {
                input.$field = None;
            } else if let Some(value) = patch.$field {
                input.$field = Some(value);
            }
        };
    }
    macro_rules! repeated {
        ($field:ident, $variant:ident) => {
            replacement_conflict(&clears, ProfileField::$variant, patch.$field.is_some())?;
            if clears.contains(&ProfileField::$variant) {
                input.$field.clear();
            } else if let Some(value) = patch.$field {
                input.$field = value;
            }
        };
    }
    repeated!(aliases, Aliases);
    repeated!(affinities, Affinities);
    scalar!(first_name, FirstName);
    scalar!(last_name, LastName);
    scalar!(display_name, DisplayName);
    scalar!(note, Note);
    repeated!(teams_user_ids, TeamsUserIds);
    repeated!(emails, Emails);
    repeated!(phones, Phones);
    scalar!(company, Company);
    scalar!(position, Position);
    repeated!(profile_urls, ProfileUrls);
    Ok(*input != before)
}

fn required_string(host: &Host, name: &str) -> Result<String, String> {
    host.string(name)?
        .ok_or_else(|| format!("missing required argument `{name}`"))
}

fn parse_limit(host: &Host, default: usize) -> Result<usize, String> {
    match host.integer("limit")? {
        None => Ok(default),
        Some(value) => usize::try_from(value)
            .map_err(|_| format!("argument `limit` must be >= 0, got {value}")),
    }
}

fn parse_filter(host: &Host) -> Result<PeopleFilter, String> {
    match host.string("filter")?.as_deref() {
        None | Some("active") => Ok(PeopleFilter::Active),
        Some("all") => Ok(PeopleFilter::All),
        Some("retired") => Ok(PeopleFilter::Retired),
        Some(other) => Err(format!(
            "invalid filter {other:?}; expected \"active\", \"all\", or \"retired\""
        )),
    }
}

fn parse_person_clear_field(name: &str) -> Result<ProfileField, String> {
    match name {
        "aliases" => Ok(ProfileField::Aliases),
        "affinities" => Ok(ProfileField::Affinities),
        "first_name" => Ok(ProfileField::FirstName),
        "last_name" => Ok(ProfileField::LastName),
        "display_name" => Ok(ProfileField::DisplayName),
        "note" => Ok(ProfileField::Note),
        "teams_user_ids" => Ok(ProfileField::TeamsUserIds),
        "emails" => Ok(ProfileField::Emails),
        "phones" => Ok(ProfileField::Phones),
        "company" => Ok(ProfileField::Company),
        "position" => Ok(ProfileField::Position),
        "profile_urls" => Ok(ProfileField::ProfileUrls),
        other => Err(format!("unknown clear field {other:?}")),
    }
}

fn parse_org_clear_field(name: &str) -> Result<ProfileField, String> {
    match name {
        "aliases" => Ok(ProfileField::Aliases),
        "display_name" => Ok(ProfileField::DisplayName),
        "note" => Ok(ProfileField::Note),
        "urls" => Ok(ProfileField::ProfileUrls),
        "emails" => Ok(ProfileField::Emails),
        "phones" => Ok(ProfileField::Phones),
        other => Err(format!("unknown clear field {other:?}")),
    }
}

fn decode_person_profile(host: &Host, label: String) -> Result<ProfileInput, String> {
    const KEYS: &[&str] = &[
        "aliases",
        "affinities",
        "first_name",
        "last_name",
        "display_name",
        "note",
        "teams_user_ids",
        "emails",
        "phones",
        "company",
        "position",
        "profile_urls",
    ];
    if !host.only_arguments_at(&["profile"], KEYS)? {
        return Ok(ProfileInput {
            label,
            ..ProfileInput::default()
        });
    }
    Ok(ProfileInput {
        label,
        aliases: host.strings_at(&["profile", "aliases"])?,
        affinities: host.strings_at(&["profile", "affinities"])?,
        first_name: host.string_at(&["profile", "first_name"])?,
        last_name: host.string_at(&["profile", "last_name"])?,
        display_name: host.string_at(&["profile", "display_name"])?,
        note: host.string_at(&["profile", "note"])?,
        teams_user_ids: host.strings_at(&["profile", "teams_user_ids"])?,
        emails: host.strings_at(&["profile", "emails"])?,
        phones: host.strings_at(&["profile", "phones"])?,
        company: host.string_at(&["profile", "company"])?,
        position: host.string_at(&["profile", "position"])?,
        profile_urls: host.strings_at(&["profile", "profile_urls"])?,
    })
}

fn decode_person_patch(host: &Host) -> Result<ProfilePatch, String> {
    const KEYS: &[&str] = &[
        "label",
        "aliases",
        "affinities",
        "first_name",
        "last_name",
        "display_name",
        "note",
        "teams_user_ids",
        "emails",
        "phones",
        "company",
        "position",
        "profile_urls",
        "clear",
    ];
    if !host.only_arguments_at(&["patch"], KEYS)? {
        return Ok(ProfilePatch::default());
    }
    let clear = host
        .strings_at(&["patch", "clear"])?
        .into_iter()
        .map(|s| parse_person_clear_field(&s))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ProfilePatch {
        label: host.string_at(&["patch", "label"])?,
        aliases: host.optional_strings_at(&["patch", "aliases"])?,
        affinities: host.optional_strings_at(&["patch", "affinities"])?,
        first_name: host.string_at(&["patch", "first_name"])?,
        last_name: host.string_at(&["patch", "last_name"])?,
        display_name: host.string_at(&["patch", "display_name"])?,
        note: host.string_at(&["patch", "note"])?,
        teams_user_ids: host.optional_strings_at(&["patch", "teams_user_ids"])?,
        emails: host.optional_strings_at(&["patch", "emails"])?,
        phones: host.optional_strings_at(&["patch", "phones"])?,
        company: host.string_at(&["patch", "company"])?,
        position: host.string_at(&["patch", "position"])?,
        profile_urls: host.optional_strings_at(&["patch", "profile_urls"])?,
        clear,
    })
}

fn decode_org_profile(host: &Host, label: String) -> Result<ProfileInput, String> {
    const KEYS: &[&str] = &["aliases", "display_name", "note", "urls", "emails", "phones"];
    if !host.only_arguments_at(&["profile"], KEYS)? {
        return Ok(ProfileInput {
            label,
            ..ProfileInput::default()
        });
    }
    Ok(ProfileInput {
        label,
        aliases: host.strings_at(&["profile", "aliases"])?,
        display_name: host.string_at(&["profile", "display_name"])?,
        note: host.string_at(&["profile", "note"])?,
        profile_urls: host.strings_at(&["profile", "urls"])?,
        emails: host.strings_at(&["profile", "emails"])?,
        phones: host.strings_at(&["profile", "phones"])?,
        ..ProfileInput::default()
    })
}

fn decode_org_patch(host: &Host) -> Result<ProfilePatch, String> {
    const KEYS: &[&str] = &[
        "label",
        "aliases",
        "display_name",
        "note",
        "urls",
        "emails",
        "phones",
        "clear",
    ];
    if !host.only_arguments_at(&["patch"], KEYS)? {
        return Ok(ProfilePatch::default());
    }
    let clear = host
        .strings_at(&["patch", "clear"])?
        .into_iter()
        .map(|s| parse_org_clear_field(&s))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ProfilePatch {
        label: host.string_at(&["patch", "label"])?,
        aliases: host.optional_strings_at(&["patch", "aliases"])?,
        display_name: host.string_at(&["patch", "display_name"])?,
        note: host.string_at(&["patch", "note"])?,
        profile_urls: host.optional_strings_at(&["patch", "urls"])?,
        emails: host.optional_strings_at(&["patch", "emails"])?,
        phones: host.optional_strings_at(&["patch", "phones"])?,
        clear,
        ..ProfilePatch::default()
    })
}

// ── Rendering helpers ───────────────────────────────────────────────────────

fn print_values(output: &mut String, label: &str, values: &[String]) {
    for value in values {
        let _ = writeln!(output, "{label}: {value}");
    }
}

fn print_profile(output: &mut String, id: Id, input: &ProfileInput) {
    let _ = writeln!(output, "profile: {}", fmt_id(id));
    let _ = writeln!(output, "label: {}", input.label);
    print_values(output, "alias", &input.aliases);
    print_values(output, "affinity", &input.affinities);
    if let Some(value) = &input.first_name {
        let _ = writeln!(output, "first_name: {value}");
    }
    if let Some(value) = &input.last_name {
        let _ = writeln!(output, "last_name: {value}");
    }
    if let Some(value) = &input.display_name {
        let _ = writeln!(output, "display_name: {value}");
    }
    if let Some(value) = &input.company {
        let _ = writeln!(output, "company: {value}");
    }
    if let Some(value) = &input.position {
        let _ = writeln!(output, "position: {value}");
    }
    print_values(output, "teams_user_id", &input.teams_user_ids);
    print_values(output, "email", &input.emails);
    print_values(output, "phone", &input.phones);
    print_values(output, "profile_url", &input.profile_urls);
    if let Some(value) = &input.note {
        let _ = writeln!(output, "note:\n{value}");
    }
}

fn print_ties<P: TriblePattern>(
    output: &mut String,
    texts: &HostTexts<'_>,
    facts: &P,
    anchor: Id,
) -> Result<(), String> {
    let claims = ties_touching(facts, anchor);
    if claims.is_empty() {
        return Ok(());
    }
    let _ = writeln!(output, "ties: {}", claims.len());
    for claim in claims {
        let _ = writeln!(
            output,
            "- {}: {} ({}) --{}--> {} ({})",
            fmt_id(claim.id),
            entry_label(texts, facts, claim.subject),
            fmt_id(claim.subject),
            read_text(texts, claim.relation)?,
            entry_label(texts, facts, claim.object),
            fmt_id(claim.object),
        );
        for role in tie_roles(facts, claim.id) {
            let _ = writeln!(output, "  role: {}", read_text(texts, role)?);
        }
        output.push_str(&validity::render(facts, claim.id, format_when));
        for source in sources_of(texts, facts, claim.id)? {
            let _ = writeln!(output, "  source: {source}");
        }
        for author in tie_authors(facts, claim.id) {
            let _ = writeln!(output, "  by: {}", entry_label(texts, facts, author));
        }
    }
    Ok(())
}

fn print_group_snapshot<P: TriblePattern>(
    output: &mut String,
    texts: &HostTexts<'_>,
    facts: &P,
    snapshot: GroupSnapshot,
) -> Result<(), String> {
    let _ = writeln!(output, "snapshot: {}", fmt_id(snapshot.id));
    let _ = writeln!(output, "name: {}", read_text(texts, snapshot.name)?);
    for member in snapshot.members {
        let label = current_profile_of(facts, member, EntryKind::Person)
            .ok()
            .and_then(|profile| try_read_text(texts, profile.label))
            .unwrap_or_else(|| "<unsettled profile>".to_owned());
        let _ = writeln!(output, "member: {} {label}", fmt_id(member));
    }
    Ok(())
}

// ── Tool implementations (all 26) ───────────────────────────────────────────

fn add(host: &Host) -> Result<String, String> {
    host.only_arguments(&["label", "id", "sources", "profile"])?;
    let label = required_string(host, "label")?;
    let explicit_id = host
        .string("id")?
        .map(|id| {
            Id::from_hex(id.trim())
                .ok_or_else(|| "id must be an exact 32-character nonzero hex id".to_owned())
        })
        .transpose()?;
    let sources = host.strings("sources")?;
    let profile = decode_person_profile(host, label)?;
    let person = match explicit_id {
        Some(id) => id,
        None => host.fresh_id()?,
    };
    let (mut fragment, profile_id, lifecycle_id) = entry_fragment(EntryKind::Person, person, profile)?;
    let now = host.now_tai()?;
    fragment += person_provenance_fragment(person, sources, &[now])?;
    host.stage_fragment(DEFAULT_SCOPE_ID, &fragment)?;
    Ok(format!(
        "person: {person:x}\nprofile: {profile_id:x}\nlifecycle: {lifecycle_id:x}\n"
    ))
}

fn set_entry_profile(
    host: &Host,
    kind: EntryKind,
    selector: String,
    sources: Vec<String>,
    patch: ProfilePatch,
) -> Result<String, String> {
    host.require_complete(DEFAULT_SCOPE_ID)?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let person = match kind {
        EntryKind::Person => resolve_person_anchor(&texts, &facts, &selector, true)?,
        EntryKind::Organisation => {
            resolve_entry_anchor(&texts, &facts, &selector, true, &[kind])?.0
        }
    };
    let current = current_profile_of(&facts, person, kind)?;
    let mut value = profile_input(&texts, &current)?;
    let changed = apply_profile_patch(&mut value, patch)?;

    let mut fragment = Fragment::empty();
    let new = if changed {
        let profile = profile_fragment_of(kind, person, value, &[current.id])?;
        let id = profile.root().expect("profile snapshot root");
        fragment += profile;
        Some(id)
    } else {
        None
    };
    let provenance_added = !sources.is_empty();
    if provenance_added {
        fragment += person_provenance_fragment(person, sources, &[])?;
    }
    if !fragment.facts().is_empty() {
        host.stage_fragment(DEFAULT_SCOPE_ID, &fragment)?;
    }

    let mut out = String::new();
    if let Some(next_id) = new {
        let _ = writeln!(out, "profile: {:x} -> {next_id:x}", current.id);
    }
    if provenance_added {
        let _ = writeln!(out, "Added provenance for {person:x}.");
    } else if new.is_none() {
        let _ = writeln!(out, "No profile change for {person:x}.");
    }
    Ok(out)
}

fn set(host: &Host) -> Result<String, String> {
    host.only_arguments(&["person", "sources", "patch"])?;
    let person = required_string(host, "person")?;
    let sources = host.strings("sources")?;
    let patch = decode_person_patch(host)?;
    set_entry_profile(host, EntryKind::Person, person, sources, patch)
}

fn reconcile(host: &Host) -> Result<String, String> {
    host.only_arguments(&["person", "base", "patch"])?;
    let selector = required_string(host, "person")?;
    let base = host.string("base")?;
    let patch = decode_person_patch(host)?;
    host.require_complete(DEFAULT_SCOPE_ID)?;

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let person = resolve_person_anchor(&texts, &facts, &selector, true)?;
    let heads = head_ids(
        profile_head_of(&facts, person, EntryKind::Person),
        "person profile",
    )?;
    let snapshots: Vec<(ProfileSnapshot, ProfileInput)> = heads
        .iter()
        .map(|&id| {
            let snapshot = profile_snapshot_of(&facts, id, EntryKind::Person)?;
            let input = profile_input(&texts, &snapshot)?;
            Ok((snapshot, input))
        })
        .collect::<Result<_, String>>()?;
    let base_id = if let Some(base) = base {
        resolve_head_selector(&base, &heads, "profile")?
    } else {
        let first = &snapshots[0].1;
        if snapshots.iter().skip(1).any(|(_, value)| value != first) {
            return Err(
                "profile heads disagree; choose the intended value with --base <head>".to_owned(),
            );
        }
        snapshots[0].0.id
    };
    let mut value = snapshots
        .iter()
        .find(|(snapshot, _)| snapshot.id == base_id)
        .map(|(_, value)| value.clone())
        .expect("selected current head");
    let changed = apply_profile_patch(&mut value, patch)?;
    if heads.len() == 1 && !changed {
        return Ok(format!("Profile {base_id:x} is already settled.\n"));
    }
    let fragment = profile_fragment_of(EntryKind::Person, person, value, &heads)?;
    let successor = fragment.root().expect("profile snapshot root");
    host.stage_fragment(DEFAULT_SCOPE_ID, &fragment)?;
    Ok(format!("profile: {} heads -> {successor:x}\n", heads.len()))
}

fn list_entries(host: &Host, kind: EntryKind, default_limit: usize) -> Result<String, String> {
    host.only_arguments(&["limit", "filter"])?;
    let limit = parse_limit(host, default_limit)?;
    let filter = parse_filter(host)?;
    let all = filter == PeopleFilter::All;
    let retired_only = filter == PeopleFilter::Retired;

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let mut rows = Vec::new();
    for person in entry_anchors(&facts, kind) {
        let lifecycle = lifecycle_head_of(&facts, person, kind);
        let retired = match &lifecycle {
            Head::Unique(id) => Some(lifecycle_snapshot_of(&facts, *id, kind)?.retired),
            Head::Missing | Head::Forked(_) => None,
        };
        if retired_only && retired != Some(true) {
            continue;
        }
        if !all && !retired_only && retired == Some(true) {
            continue;
        }
        let profile = profile_head_of(&facts, person, kind);
        let (label, marker) = match profile {
            Head::Unique(id) => {
                let snapshot = profile_snapshot_of(&facts, id, kind)?;
                (read_text(&texts, snapshot.label)?, String::new())
            }
            Head::Forked(ids) => (
                "<forked profile>".to_owned(),
                format!(" [profile fork: {} heads]", ids.len()),
            ),
            Head::Missing => ("<missing profile>".to_owned(), " [invalid]".to_owned()),
        };
        let lifecycle_marker = match lifecycle {
            Head::Forked(ids) => format!(" [lifecycle fork: {} heads]", ids.len()),
            _ if retired == Some(true) => " [retired]".to_owned(),
            _ => String::new(),
        };
        rows.push((
            lookup_key(&label),
            person,
            label,
            marker,
            lifecycle_marker,
        ));
    }
    rows.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let total = rows.len();
    let take_count = if limit == 0 { total } else { limit.min(total) };
    let mut output = String::new();
    if total == 0 {
        match kind {
            EntryKind::Person => {
                let _ = writeln!(output, "No people.");
            }
            EntryKind::Organisation => {
                let _ = writeln!(output, "No organisations.");
            }
        }
    }
    for (_, person, label, marker, lifecycle) in rows.into_iter().take(take_count) {
        let _ = writeln!(output, "[{}] {label}{marker}{lifecycle}", fmt_id(person));
    }
    if take_count < total {
        let noun = match kind {
            EntryKind::Person => "people",
            EntryKind::Organisation => "organisations",
        };
        let _ = writeln!(
            output,
            "(showing {take_count} of {total} matching {noun}; pass limit=0 for all)"
        );
    }
    Ok(output)
}

fn list(host: &Host) -> Result<String, String> {
    list_entries(host, EntryKind::Person, 50)
}

fn show_entry(host: &Host, selector: String, kinds: &[EntryKind]) -> Result<String, String> {
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let (person, kind) = resolve_entry_anchor(&texts, &facts, &selector, true, kinds)?;
    let mut output = String::new();
    let _ = writeln!(output, "{}: {}", kind.noun(), fmt_id(person));
    print_values(&mut output, "source", &sources_of(&texts, &facts, person)?);
    let observations = creation_observations(&facts, person);
    if !observations.is_empty() {
        let _ = writeln!(output, "creation_observations: {}", observations.len());
    }
    match profile_head_of(&facts, person, kind) {
        Head::Missing => {
            let _ = writeln!(output, "profile: missing");
        }
        Head::Unique(id) => {
            let snapshot = profile_snapshot_of(&facts, id, kind)?;
            print_profile(&mut output, id, &profile_input(&texts, &snapshot)?);
        }
        Head::Forked(ids) => {
            let _ = writeln!(output, "profile_fork: {} heads", ids.len());
            for id in ids {
                let snapshot = profile_snapshot_of(&facts, id, kind)?;
                print_profile(&mut output, id, &profile_input(&texts, &snapshot)?);
            }
        }
    }
    match lifecycle_head_of(&facts, person, kind) {
        Head::Missing => {
            let _ = writeln!(output, "lifecycle: missing");
        }
        Head::Unique(id) => {
            let _ = writeln!(
                output,
                "retired: {}\nlifecycle: {}",
                lifecycle_snapshot_of(&facts, id, kind)?.retired,
                fmt_id(id)
            );
        }
        Head::Forked(ids) => {
            let _ = writeln!(output, "lifecycle_fork: {} heads", ids.len());
            for id in ids {
                let _ = writeln!(
                    output,
                    "- {} retired={}",
                    fmt_id(id),
                    lifecycle_snapshot_of(&facts, id, kind)?.retired
                );
            }
        }
    }
    print_ties(&mut output, &texts, &facts, person)?;
    Ok(output)
}

fn show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["person"])?;
    let selector = required_string(host, "person")?;
    show_entry(host, selector, &EntryKind::ALL)
}

fn set_retired(
    host: &Host,
    kind: EntryKind,
    selector: String,
    retired: bool,
) -> Result<String, String> {
    host.require_complete(DEFAULT_SCOPE_ID)?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let person = match kind {
        EntryKind::Person => resolve_person_anchor(&texts, &facts, &selector, true)?,
        EntryKind::Organisation => {
            resolve_entry_anchor(&texts, &facts, &selector, true, &[kind])?.0
        }
    };
    let (heads, current) = match lifecycle_head_of(&facts, person, kind) {
        Head::Missing => {
            return Err(format!(
                "{} {} has no lifecycle",
                kind.noun(),
                fmt_id(person)
            ))
        }
        Head::Unique(id) => (
            vec![id],
            Some(lifecycle_snapshot_of(&facts, id, kind)?.retired),
        ),
        Head::Forked(ids) => (ids, None),
    };
    let state = if retired { "retired" } else { "active" };
    if current == Some(retired) {
        return Ok(format!("{person:x} is already {state}.\n"));
    }
    let fragment = lifecycle_fragment_of(kind, person, retired, &heads);
    let successor = fragment.root().expect("lifecycle snapshot root");
    host.stage_fragment(DEFAULT_SCOPE_ID, &fragment)?;
    Ok(format!("{state}: {person:x} ({successor:x})\n"))
}

fn retire(host: &Host) -> Result<String, String> {
    host.only_arguments(&["person"])?;
    let selector = required_string(host, "person")?;
    set_retired(host, EntryKind::Person, selector, true)
}

fn unretire(host: &Host) -> Result<String, String> {
    host.only_arguments(&["person"])?;
    let selector = required_string(host, "person")?;
    set_retired(host, EntryKind::Person, selector, false)
}

fn group_create(host: &Host) -> Result<String, String> {
    host.only_arguments(&["name"])?;
    let name = required_string(host, "name")?;
    host.require_complete(DEFAULT_SCOPE_ID)?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    match resolve_group(&texts, &facts, &name)? {
        SelectorOutcome::Missing => {}
        outcome => {
            let existing = outcome.require_unique("group", &name)?;
            return Err(format!(
                "group '{}' already resolves to {}",
                name,
                fmt_id(existing)
            ));
        }
    }
    let group = host.fresh_id()?;
    let (mut fragment, snapshot) = group_create_fragment(group, name)?;
    let now = host.now_tai()?;
    fragment += group_provenance_fragment(group, &[now]);
    host.stage_fragment(DEFAULT_SCOPE_ID, &fragment)?;
    Ok(format!("group: {group:x}\nsnapshot: {snapshot:x}\n"))
}

fn group_add(host: &Host) -> Result<String, String> {
    host.only_arguments(&["group", "person"])?;
    let group_selector = required_string(host, "group")?;
    let person_selector = required_string(host, "person")?;
    host.require_complete(DEFAULT_SCOPE_ID)?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let group = resolve_group_anchor(&texts, &facts, &group_selector)?;
    let person = resolve_person_anchor(&texts, &facts, &person_selector, true)?;
    let current = current_group(&facts, group)?;
    let identities = IdentityComponents::from_facts(&facts)?;
    for &member in &current.members {
        if identities.equivalent(person, member)? {
            return Ok(format!("{person:x} is already represented in the group.\n"));
        }
    }
    let mut members = current.members.clone();
    members.push(person);
    let name = read_text(&texts, current.name)?;
    let old = current.id;
    let fragment = group_snapshot_fragment(group, name, &members, &[old])?;
    let new = fragment.root().expect("group snapshot root");
    host.stage_fragment(DEFAULT_SCOPE_ID, &fragment)?;
    Ok(format!("snapshot: {old:x} -> {new:x}\n"))
}

fn group_remove(host: &Host) -> Result<String, String> {
    host.only_arguments(&["group", "person"])?;
    let group_selector = required_string(host, "group")?;
    let person_selector = required_string(host, "person")?;
    host.require_complete(DEFAULT_SCOPE_ID)?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let group = resolve_group_anchor(&texts, &facts, &group_selector)?;
    let person = resolve_person_anchor(&texts, &facts, &person_selector, true)?;
    let current = current_group(&facts, group)?;
    let identities = IdentityComponents::from_facts(&facts)?;
    let mut members = Vec::new();
    for member in current.members.iter().copied() {
        if !identities.equivalent(person, member)? {
            members.push(member);
        }
    }
    if members.len() == current.members.len() {
        return Ok(format!("{person:x} is not represented in the group.\n"));
    }
    let name = read_text(&texts, current.name)?;
    let old = current.id;
    let fragment = group_snapshot_fragment(group, name, &members, &[old])?;
    let new = fragment.root().expect("group snapshot root");
    host.stage_fragment(DEFAULT_SCOPE_ID, &fragment)?;
    Ok(format!("snapshot: {old:x} -> {new:x}\n"))
}

fn group_rename(host: &Host) -> Result<String, String> {
    host.only_arguments(&["group", "name"])?;
    let group_selector = required_string(host, "group")?;
    let name = required_string(host, "name")?;
    host.require_complete(DEFAULT_SCOPE_ID)?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let group = resolve_group_anchor(&texts, &facts, &group_selector)?;
    let current = current_group(&facts, group)?;
    let old_name = read_text(&texts, current.name)?;
    if old_name.trim() == name.trim() {
        return Ok(format!("Group is already named {old_name}.\n"));
    }
    let old = current.id;
    let fragment = group_snapshot_fragment(group, name, &current.members, &[old])?;
    let new = fragment.root().expect("group snapshot root");
    host.stage_fragment(DEFAULT_SCOPE_ID, &fragment)?;
    Ok(format!("snapshot: {old:x} -> {new:x}\n"))
}

fn group_colony(host: &Host) -> Result<String, String> {
    host.only_arguments(&["group"])?;
    let group_selector = required_string(host, "group")?;
    host.require_complete(DEFAULT_SCOPE_ID)?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let group = resolve_group_anchor(&texts, &facts, &group_selector)?;
    if colony_anchors(&facts).contains(&group) {
        return Ok(format!("Group {group:x} is already a colony.\n"));
    }
    let fragment = colony_mark_fragment(group);
    host.stage_fragment(DEFAULT_SCOPE_ID, &fragment)?;
    Ok(format!("Group {group:x} is now a colony.\n"))
}

fn group_reconcile(host: &Host) -> Result<String, String> {
    host.only_arguments(&["group", "name"])?;
    let selector = required_string(host, "group")?;
    let explicit_name = host.string("name")?;
    host.require_complete(DEFAULT_SCOPE_ID)?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let group = resolve_group_anchor(&texts, &facts, &selector)?;
    let heads = head_ids(group_head(&facts, group), "group")?;
    if heads.len() == 1 && explicit_name.is_none() {
        return Ok(format!("Group is already settled at {:x}.\n", heads[0]));
    }
    if heads.len() == 1 {
        return Err(
            "group has one head; use `relations group rename` to change its name".to_owned(),
        );
    }
    let snapshots: Vec<GroupSnapshot> = heads
        .iter()
        .map(|&id| group_snapshot(&facts, id))
        .collect::<Result<_, _>>()?;
    let name = if let Some(name) = explicit_name {
        name
    } else {
        let names: BTreeSet<String> = snapshots
            .iter()
            .map(|snapshot| read_text(&texts, snapshot.name))
            .collect::<Result<_, _>>()?;
        if names.len() != 1 {
            return Err("group heads disagree on the name; provide --name".to_owned());
        }
        names.into_iter().next().expect("one name")
    };
    let fragment = reconcile_group_fragment(&facts, group, name, &heads)?;
    let successor = fragment.root().expect("group snapshot root");
    host.stage_fragment(DEFAULT_SCOPE_ID, &fragment)?;
    Ok(format!("group: {} heads -> {successor:x}\n", heads.len()))
}

fn group_list(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let colonies = colony_anchors(&facts);
    let mut rows = Vec::new();
    for group in group_anchors(&facts) {
        match group_head(&facts, group) {
            Head::Unique(id) => {
                let snapshot = group_snapshot(&facts, id)?;
                rows.push((
                    read_text(&texts, snapshot.name)?,
                    group,
                    format!("{} members", snapshot.members.len()),
                ));
            }
            Head::Forked(ids) => rows.push((
                "<forked group>".to_owned(),
                group,
                format!("fork: {} heads", ids.len()),
            )),
            Head::Missing => {
                rows.push(("<missing group>".to_owned(), group, "invalid".to_owned()))
            }
        }
    }
    rows.sort_by(|left, right| {
        lookup_key(&left.0)
            .cmp(&lookup_key(&right.0))
            .then_with(|| left.1.cmp(&right.1))
    });
    let mut output = String::new();
    if rows.is_empty() {
        let _ = writeln!(output, "No groups.");
    }
    for (name, group, state) in rows {
        let colony = if colonies.contains(&group) {
            ", colony"
        } else {
            ""
        };
        let _ = writeln!(output, "[{}] {name} ({state}{colony})", fmt_id(group));
    }
    Ok(output)
}

fn group_show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["group"])?;
    let selector = required_string(host, "group")?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let group = resolve_group_anchor(&texts, &facts, &selector)?;
    let mut output = String::new();
    let _ = writeln!(output, "group: {}", fmt_id(group));
    if colony_anchors(&facts).contains(&group) {
        let _ = writeln!(output, "colony: yes");
    }
    match group_head(&facts, group) {
        Head::Missing => {
            let _ = writeln!(output, "snapshot: missing");
        }
        Head::Unique(id) => {
            print_group_snapshot(&mut output, &texts, &facts, group_snapshot(&facts, id)?)?;
        }
        Head::Forked(ids) => {
            let _ = writeln!(output, "group_fork: {} heads", ids.len());
            for id in ids {
                print_group_snapshot(&mut output, &texts, &facts, group_snapshot(&facts, id)?)?;
            }
        }
    }
    Ok(output)
}

fn identity_resolve(host: &Host) -> Result<String, String> {
    host.only_arguments(&["first", "second", "same"])?;
    let first_sel = required_string(host, "first")?;
    let second_sel = required_string(host, "second")?;
    let same = host
        .flag("same")?
        .ok_or_else(|| "missing required argument `same`".to_owned())?;
    host.require_complete(DEFAULT_SCOPE_ID)?;

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let first = resolve_person_anchor(&texts, &facts, &first_sel, true)?;
    let second = resolve_person_anchor(&texts, &facts, &second_sel, true)?;
    if first == second {
        return Err("an identity verdict requires two different person anchors".to_owned());
    }
    let predecessors = match identity_head(&facts, first, second)? {
        Head::Missing => Vec::new(),
        Head::Unique(id) => {
            if identity_verdict(&facts, id)?.same == same {
                return Ok(format!("Identity verdict is already settled at {id:x}.\n"));
            }
            vec![id]
        }
        Head::Forked(ids) => ids,
    };
    let fragment = identity_verdict_fragment(first, second, same, &predecessors)?;
    let successor = fragment.root().expect("identity verdict root");
    host.stage_fragment(DEFAULT_SCOPE_ID, &fragment)?;
    let relation = if same { "same-as" } else { "distinct-from" };
    Ok(format!(
        "identity: {first:x} {relation} {second:x} ({successor:x})\n"
    ))
}

fn identity_list(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let heads = identity_heads(&facts)?;
    let mut output = String::new();
    if heads.is_empty() {
        let _ = writeln!(output, "No identity verdicts.");
    }
    for ((low, high), head) in heads {
        match head {
            Head::Missing => unreachable!("listed pair has a verdict"),
            Head::Unique(id) => {
                let _ = writeln!(
                    output,
                    "{} {} {} [{}]",
                    fmt_id(low),
                    if identity_verdict(&facts, id)?.same {
                        "same-as"
                    } else {
                        "distinct-from"
                    },
                    fmt_id(high),
                    fmt_id(id)
                );
            }
            Head::Forked(ids) => {
                let _ = writeln!(
                    output,
                    "{} ? {} [fork: {} heads]",
                    fmt_id(low),
                    fmt_id(high),
                    ids.len()
                );
                for id in ids {
                    let _ = writeln!(
                        output,
                        "- {} {}",
                        fmt_id(id),
                        if identity_verdict(&facts, id)?.same {
                            "same-as"
                        } else {
                            "distinct-from"
                        }
                    );
                }
            }
        }
    }
    Ok(output)
}

fn org_add(host: &Host) -> Result<String, String> {
    host.only_arguments(&["label", "sources", "profile"])?;
    let label = required_string(host, "label")?;
    let sources = host.strings("sources")?;
    let profile = decode_org_profile(host, label)?;
    host.require_complete(DEFAULT_SCOPE_ID)?;

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    for key in std::iter::once(&profile.label).chain(profile.aliases.iter()) {
        match resolve_organisation(&texts, &facts, key, true)? {
            SelectorOutcome::Missing | SelectorOutcome::Invalid(_) => {}
            outcome => {
                return Err(format!(
                    "organisation '{key}' already exists: {} (use `relations org set`)",
                    outcome
                        .candidates()
                        .into_iter()
                        .map(fmt_id)
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
    }
    let organisation = host.fresh_id()?;
    let (mut fragment, profile_id, lifecycle_id) =
        entry_fragment(EntryKind::Organisation, organisation, profile)?;
    let now = host.now_tai()?;
    fragment += person_provenance_fragment(organisation, sources, &[now])?;
    host.stage_fragment(DEFAULT_SCOPE_ID, &fragment)?;
    Ok(format!(
        "organisation: {organisation:x}\nprofile: {profile_id:x}\nlifecycle: {lifecycle_id:x}\n"
    ))
}

fn org_set(host: &Host) -> Result<String, String> {
    host.only_arguments(&["organisation", "sources", "patch"])?;
    let organisation = required_string(host, "organisation")?;
    let sources = host.strings("sources")?;
    let patch = decode_org_patch(host)?;
    set_entry_profile(host, EntryKind::Organisation, organisation, sources, patch)
}

fn org_list(host: &Host) -> Result<String, String> {
    list_entries(host, EntryKind::Organisation, 200)
}

fn org_show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["organisation"])?;
    let selector = required_string(host, "organisation")?;
    show_entry(host, selector, &[EntryKind::Organisation])
}

fn org_retire(host: &Host) -> Result<String, String> {
    host.only_arguments(&["organisation"])?;
    let selector = required_string(host, "organisation")?;
    set_retired(host, EntryKind::Organisation, selector, true)
}

fn org_unretire(host: &Host) -> Result<String, String> {
    host.only_arguments(&["organisation"])?;
    let selector = required_string(host, "organisation")?;
    set_retired(host, EntryKind::Organisation, selector, false)
}

fn tie_add(host: &Host) -> Result<String, String> {
    host.only_arguments(&[
        "subject", "relation", "object", "role", "since", "until", "sources", "persona",
    ])?;
    let subject_sel = required_string(host, "subject")?;
    let relation = required_string(host, "relation")?;
    let object_sel = required_string(host, "object")?;
    let role = host.string("role")?;
    let since = host.string("since")?.as_deref().map(parse_when).transpose()?;
    let until = host.string("until")?.as_deref().map(parse_when).transpose()?;
    let sources = host.strings("sources")?;
    let persona = host.string("persona")?;

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let subject = resolve_tie_end(&texts, &facts, &subject_sel)?;
    let object = resolve_tie_end(&texts, &facts, &object_sel)?;
    let author = resolve_author(&texts, &facts, persona.as_deref())?;
    let mut fragment = tie_fragment(subject, relation, object, role)?;
    let tie = fragment
        .root()
        .expect("tie fragment has one intrinsic root");
    let known = !tie_claims(&facts, tie).is_empty();
    let now = host.now_tai()?;
    for (bound, date) in [(Bound::Since, since), (Bound::Until, until)] {
        if let Some(date) = date {
            fragment += bound.append(&facts, tie, date);
        }
    }
    fragment += tie_annotation_fragment(
        tie,
        TieAnnotation {
            sources,
            created_at: Some(now),
            author,
            ..TieAnnotation::default()
        },
    )?;
    host.stage_fragment(DEFAULT_SCOPE_ID, &fragment)?;
    Ok(format!(
        "tie: {tie:x}\n{subject:x} -> {object:x}{}\n",
        if known {
            " (claim already recorded; annotations added)"
        } else {
            ""
        }
    ))
}

fn tie_end(host: &Host) -> Result<String, String> {
    host.only_arguments(&["tie", "until", "sources", "persona"])?;
    let selector = required_string(host, "tie")?;
    let until = required_string(host, "until")?;
    let sources = host.strings("sources")?;
    let persona = host.string("persona")?;
    let finished = parse_when(&until)?;

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let tie = resolve_tie(&facts, &selector).require_unique("tie", &selector)?;
    let author = resolve_author(&texts, &facts, persona.as_deref())?;
    let mut fragment = Bound::Until.append(&facts, tie, finished);
    fragment += tie_annotation_fragment(
        tie,
        TieAnnotation {
            sources,
            author,
            ..TieAnnotation::default()
        },
    )?;
    if !fragment.facts().is_empty() {
        host.stage_fragment(DEFAULT_SCOPE_ID, &fragment)?;
    }
    Ok(format!("tie: {tie:x} until {}\n", format_when(finished)))
}

fn tie_correct(host: &Host) -> Result<String, String> {
    host.only_arguments(&["tie", "since", "until", "sources", "persona"])?;
    let selector = required_string(host, "tie")?;
    let since = host.string("since")?;
    let until = host.string("until")?;
    if since.is_none() && until.is_none() {
        return Err("provide since or until to correct a tie".into());
    }
    let sources = text_set(host.strings("sources")?, "source")?;
    let persona = host.string("persona")?;
    host.require_complete(DEFAULT_SCOPE_ID)?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let tie = resolve_tie(&facts, &selector).require_unique("tie", &selector)?;
    let author = resolve_author(&host.texts(), &facts, persona.as_deref())?;
    let fragment = validity::correction(
        &facts,
        tie,
        [since.as_deref(), until.as_deref()],
        &sources,
        author,
        host.now_tai()?,
        parse_when,
    )?;
    host.stage_fragment(DEFAULT_SCOPE_ID, &fragment)?;
    Ok(format!("tie: {tie:x} validity corrected\n"))
}

fn ties(host: &Host) -> Result<String, String> {
    host.only_arguments(&["entry"])?;
    let selector = required_string(host, "entry")?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let (anchor, kind) = resolve_entry_anchor(&texts, &facts, &selector, true, &EntryKind::ALL)?;
    let mut output = String::new();
    let _ = writeln!(
        output,
        "{}: {} {}",
        kind.noun(),
        fmt_id(anchor),
        entry_label(&texts, &facts, anchor)
    );
    print_ties(&mut output, &texts, &facts, anchor)?;
    if ties_touching(&facts, anchor).is_empty() {
        let _ = writeln!(output, "No ties.");
    }
    Ok(output)
}
