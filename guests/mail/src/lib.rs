//! Pure-pile Mail faculty tools (`mail_account_list`, `mail_outbox`,
//! `mail_list`, `mail_read`, `mail_show`, `mail_attachments`, `mail_search`) as a native Rust
//! guest.
//!
//! Leaves IMAP/SMTP transport (`mail_fetch`, `mail_send`), Secrets-checking
//! account configuration (`mail_account_set`), multi-collection draft/reply
//! publication (`mail_draft`, `mail_reply`), and WeMM semantic search (`mail_similar`) on built-in Rust.
//!
//! Compiles `faculties/src/schemas/mail.rs` and
//! `faculties/src/schemas/relations.rs` directly via `#[path]` (zero new
//! `RustDepKit` crates) and requires only the exact collection roles each tool
//! touches (`MAIL`, plus `RELATIONS` for `mail_list`/`mail_read` and `FILES`
//! for `mail_attachments`; never `SECRETS` or `DECISIONS`). Preserves exact
//! open-world TribleSpace projections, Relations identity-component read
//! equivalence, tolerant partial-cover reads/writes, non-poisoning attachment
//! residency probes (`OP_TRY_GET_BLOB`), and byte-for-byte presentation parity
//! with hosted `faculties::mail::mcp::Mail`.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use anybytes::View;
use erlkonig_guest::{Host, HostTexts};
use triblespace::core::attribute::Attribute;
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{entity, exists, find, id_hex, pattern};
use triblespace::prelude::{
    blobencodings::{RawBytes, UTF8String},
    inlineencodings::{Blake3, Handle, Hash, NsTAIInterval},
    Inline,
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

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/mail.rs"]
mod mail_schema;

#[allow(dead_code, unused_imports)]
#[path = "../../../../faculties/src/schemas/relations.rs"]
mod relations_schema;

/// Minimal Files schema subset for `mail_attachments`.
///
/// `faculties/src/schemas/files.rs` imports `triblespace_search::schemas::Embedding`,
/// which is outside `DEFAULT_RUST_GUEST_DIRECT_CRATES`; only these exact IDs
/// and attributes are needed to resolve attachment file blobs.
mod files_schema {
    use super::*;

    pub const DEFAULT_SCOPE_ID: Id = id_hex!("56002AB0A2A7D56753EE20C61900BFB0");
    pub const KIND_FILE: Id = id_hex!("1F9C9DCA69504452F318BA11E81D47D1");
    pub const KIND_MEDIA_TYPE: Id = id_hex!("C0DA01871FCB60E8D7F0B5AC5CF4F960");

    pub mod file {
        use triblespace::prelude::*;
        attributes! {
            "C1E3A12230595280F22ABEB8733D082C" unsafe as pub content:
                inlineencodings::Handle<blobencodings::RawBytes>;
            "AA6AB6F5E68F3A9D95681251C2B9DAFA" unsafe as pub name:
                inlineencodings::Handle<blobencodings::UTF8String>;
            "B300DAE46621BF56D11621BAD9C66BA5" unsafe as pub media_type:
                inlineencodings::GenId;
        }
    }
}

use files_schema::{
    file as file_attrs, DEFAULT_SCOPE_ID as FILES_SCOPE_ID, KIND_FILE, KIND_MEDIA_TYPE,
};
use mail_schema::{
    acceptance, account, attachment_occurrence, attempt, draft, imported, observation, projection,
    read, wire, DEFAULT_SCOPE_ID as MAIL_SCOPE_ID, IMPORT_RECEIVED, KIND_ACCOUNT_CONFIG,
    KIND_ATTACHMENT_OCCURRENCE, KIND_DRAFT_INTENT, KIND_IMAP_OBSERVATION,
    KIND_IMPORTED_OBSERVATION, KIND_MAIL_ACCOUNT, KIND_PARSED_PROJECTION, KIND_POP_OBSERVATION,
    KIND_READ_OBSERVATION, KIND_SEND_ATTEMPT, KIND_SMTP_ACCEPTANCE, KIND_WIRE_MESSAGE,
    RECIPE_RFC5322_V1,
};
use relations_schema::{
    identity, lifecycle, profile, DEFAULT_SCOPE_ID as RELATIONS_SCOPE_ID, KIND_IDENTITY_VERDICT,
    KIND_PERSON_ID, KIND_PERSON_LIFECYCLE, KIND_PERSON_PROFILE,
};

type TextHandle = Inline<Handle<UTF8String>>;
type BytesHandle = Inline<Handle<RawBytes>>;
type DigestValue = Inline<Hash<Blake3>>;
type IntervalValue = Inline<NsTAIInterval>;

erlkonig_guest::export_faculty! {
    "erlkonig_mail_account_list" => account_list,
    "erlkonig_mail_outbox" => outbox,
    "erlkonig_mail_list" => list,
    "erlkonig_mail_read" => read_message,
    "erlkonig_mail_show" => show,
    "erlkonig_mail_attachments" => attachments,
    "erlkonig_mail_search" => search,
}

// ---------------------------------------------------------------------------
// Generic formatting & argument helpers
// ---------------------------------------------------------------------------

fn finish_lines(lines: Vec<String>) -> String {
    if lines.is_empty() {
        String::new()
    } else {
        let mut out = lines.join("\n");
        out.push('\n');
        out
    }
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

fn sorted_ids(values: impl IntoIterator<Item = Id>) -> Vec<Id> {
    let mut values: Vec<_> = values.into_iter().collect();
    values.sort_unstable();
    values.dedup();
    values
}

fn one<T: Ord>(mut values: BTreeSet<T>, field: &str) -> Result<Option<T>, String> {
    match values.len() {
        0 => Ok(None),
        1 => Ok(values.pop_first()),
        count => Err(format!("{field} is ambiguous ({count} distinct values)")),
    }
}

fn required<T: Ord>(values: BTreeSet<T>, field: &str) -> Result<T, String> {
    one(values, field)?.ok_or_else(|| format!("missing {field}"))
}

fn ids_of_kind<P: TriblePattern>(facts: &P, kind: Id) -> BTreeSet<Id> {
    find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: &kind }])).collect()
}

fn read_text(texts: &HostTexts<'_>, handle: TextHandle) -> Result<String, String> {
    let view: View<str> = texts
        .get(handle)
        .map_err(|e| format!("read Mail text blob {}: {e}", hex_encode(&handle.raw)))?;
    Ok(view.to_string())
}

fn text_values<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    id: Id,
    attribute: &Attribute<Handle<UTF8String>>,
) -> Result<Vec<String>, String> {
    let handles: BTreeSet<TextHandle> =
        find!(handle: TextHandle, pattern!(facts, [{ id @ attribute: ?handle }])).collect();
    handles
        .into_iter()
        .map(|handle| read_text(texts, handle))
        .collect()
}

fn validate_text(value: &str, field: &str) -> Result<(), String> {
    if value.contains('\0') {
        return Err(format!("{field} must not contain NUL"));
    }
    Ok(())
}

fn validate_nonempty(value: &str, field: &str) -> Result<(), String> {
    validate_text(value, field)?;
    if value.trim().is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    Ok(())
}

fn required_nonempty_string(host: &Host, name: &str) -> Result<String, String> {
    let value = host
        .string(name)?
        .ok_or_else(|| format!("missing required argument `{name}`"))?;
    validate_nonempty(&value, name)?;
    Ok(value)
}

fn require_role(host: &Host, role: Id, label: &str) -> Result<(), String> {
    if !host.role_present(role)? {
        return Err(format!("workspace collection role {label} is unconfigured"));
    }
    Ok(())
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

// ---------------------------------------------------------------------------
// Relations resolution & identity equivalence
// ---------------------------------------------------------------------------

mod relations {
    use super::{
        fmt_ids, hex_encode, identity, lifecycle, profile, TextHandle, KIND_IDENTITY_VERDICT,
        KIND_PERSON_ID, KIND_PERSON_LIFECYCLE, KIND_PERSON_PROFILE,
    };
    use anybytes::View;
    use std::collections::{BTreeMap, BTreeSet, HashMap};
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
                .require_unique("active Relations person", input);
        }
        let anchors = person_anchors(facts);
        let normalized = trimmed.to_ascii_lowercase();
        let (exact_id, id_matches) = id_candidates(&normalized, &anchors);
        if exact_id && id_matches.is_empty() {
            return SelectorOutcome::Missing.require_unique("active Relations person", input);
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
            let retired_state = retired_verdict(facts, person, &lifecycle_state)?;
            if retired_state == Some(true) {
                retired.insert(person);
                continue;
            }
            if matches!(profile_state, Head::Forked(_)) || retired_state.is_none() {
                forked.insert(person);
                continue;
            }
            settled.insert(person);
        }
        selector_outcome(settled, forked, retired).require_unique("active Relations person", input)
    }

    // ── Identity equivalence ────────────────────────────────────────────────

    struct IdentityVerdict {
        same: bool,
        predecessors: Vec<Id>,
    }

    fn identity_verdict<P: TriblePattern>(facts: &P, id: Id) -> Result<IdentityVerdict, String> {
        let (_, _, same) = find!(
            (low: Id, high: Id, same: bool),
            pattern!(facts, [{ id @
                metadata::tag: &KIND_IDENTITY_VERDICT,
                identity::low: ?low,
                identity::high: ?high,
                identity::same: ?same,
            }])
        )
        .min_by(|(al, ah, asame), (bl, bh, bsame)| {
            al.cmp(bl)
                .then_with(|| ah.cmp(bh))
                .then_with(|| asame.cmp(bsame))
        })
        .ok_or_else(|| format!("Relations entity {id:x} has no decodable identity verdict"))?;
        let mut predecessors: Vec<Id> =
            find!(p: Id, pattern!(facts, [{ id @ metadata::supersedes: ?p }])).collect();
        predecessors.sort_unstable();
        predecessors.dedup();
        Ok(IdentityVerdict { same, predecessors })
    }

    fn dag_heads(graph: &BTreeMap<Id, Vec<Id>>, label: &str) -> Result<Vec<Id>, String> {
        for (&id, predecessors) in graph {
            for predecessor in predecessors {
                if !graph.contains_key(predecessor) {
                    return Err(format!(
                        "{label} node {id:x} names missing predecessor {predecessor:x}"
                    ));
                }
            }
        }
        fn visit(
            id: Id,
            graph: &BTreeMap<Id, Vec<Id>>,
            visiting: &mut BTreeSet<Id>,
            done: &mut BTreeSet<Id>,
            label: &str,
        ) -> Result<(), String> {
            if done.contains(&id) {
                return Ok(());
            }
            if !visiting.insert(id) {
                return Err(format!("{label} contains a cycle through {id:x}"));
            }
            for predecessor in &graph[&id] {
                visit(*predecessor, graph, visiting, done, label)?;
            }
            visiting.remove(&id);
            done.insert(id);
            Ok(())
        }
        let mut visiting = BTreeSet::new();
        let mut done = BTreeSet::new();
        for &id in graph.keys() {
            visit(id, graph, &mut visiting, &mut done, label)?;
        }
        let superseded: BTreeSet<_> = graph.values().flatten().copied().collect();
        Ok(graph
            .keys()
            .filter(|id| !superseded.contains(*id))
            .copied()
            .collect())
    }

    fn identity_head<P: TriblePattern>(facts: &P, low: Id, high: Id) -> Result<Head, String> {
        let mut graph = BTreeMap::new();
        let ids: BTreeSet<Id> = find!(
            id: Id,
            pattern!(facts, [{ ?id @
                metadata::tag: &KIND_IDENTITY_VERDICT,
                identity::low: &low,
                identity::high: &high,
                identity::same: _?same,
            }])
        )
        .collect();
        for id in ids {
            let verdict = identity_verdict(facts, id)?;
            graph.insert(id, verdict.predecessors);
        }
        let heads = dag_heads(
            &graph,
            &format!("identity verdict DAG for ({low:x}, {high:x})"),
        )?;
        Ok(match heads.as_slice() {
            [] => Head::Missing,
            [head] => Head::Unique(*head),
            _ => Head::Forked(heads),
        })
    }

    pub struct IdentityComponents {
        parent: HashMap<Id, Id>,
        contradictions: BTreeSet<Id>,
        poisoned_components: BTreeSet<Id>,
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
        pub fn from_facts<P: TriblePattern>(facts: &P) -> Result<Self, String> {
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
            for (low, high) in distinct {
                let low_root = find_root(&parent, low);
                let high_root = find_root(&parent, high);
                if low_root == high_root {
                    contradictions.insert(low_root);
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
                contradictions,
                poisoned_components,
            })
        }

        pub fn component(&self, person: Id) -> Result<BTreeSet<Id>, String> {
            if !self.parent.contains_key(&person) {
                return Err(format!("unknown person anchor {person:x}"));
            }
            let root = find_root(&self.parent, person);
            if self.contradictions.contains(&root) || self.poisoned_components.contains(&root) {
                return Err(format!(
                    "identity component containing {person:x} is contradictory or unsettled"
                ));
            }
            Ok(self
                .parent
                .keys()
                .copied()
                .filter(|&candidate| find_root(&self.parent, candidate) == root)
                .collect())
        }
    }
}

// ---------------------------------------------------------------------------
// Mail domain projections (matching faculties/src/mail.rs)
// ---------------------------------------------------------------------------

enum MailHead {
    Missing,
    Unique(Id),
    Forked(Vec<Id>),
}

struct AccountConfigRecord {
    account: Id,
    address: TextHandle,
    enabled: bool,
    quiet: bool,
    predecessors: Vec<Id>,
}

fn mail_dag_heads(graph: &BTreeMap<Id, Vec<Id>>, label: &str) -> Result<Vec<Id>, String> {
    for (&id, predecessors) in graph {
        for predecessor in predecessors {
            if !graph.contains_key(predecessor) {
                return Err(format!(
                    "{label} node {id:x} names missing predecessor {predecessor:x}"
                ));
            }
        }
    }
    fn visit(
        id: Id,
        graph: &BTreeMap<Id, Vec<Id>>,
        visiting: &mut BTreeSet<Id>,
        done: &mut BTreeSet<Id>,
        label: &str,
    ) -> Result<(), String> {
        if done.contains(&id) {
            return Ok(());
        }
        if !visiting.insert(id) {
            return Err(format!("{label} contains a cycle through {id:x}"));
        }
        for predecessor in &graph[&id] {
            visit(*predecessor, graph, visiting, done, label)?;
        }
        visiting.remove(&id);
        done.insert(id);
        Ok(())
    }
    let mut visiting = BTreeSet::new();
    let mut done = BTreeSet::new();
    for &id in graph.keys() {
        visit(id, graph, &mut visiting, &mut done, label)?;
    }
    let superseded: BTreeSet<_> = graph.values().flatten().copied().collect();
    Ok(graph
        .keys()
        .filter(|id| !superseded.contains(*id))
        .copied()
        .collect())
}

fn account_config<P: TriblePattern>(facts: &P, id: Id) -> Result<AccountConfigRecord, String> {
    let owner = required(
        find!(v: Id, pattern!(facts, [{ id @ account::of: ?v }])).collect(),
        "account config owner",
    )?;
    let address = required(
        find!(v: TextHandle, pattern!(facts, [{ id @ account::address: ?v }])).collect(),
        "account address",
    )?;
    let _display_name = required(
        find!(v: TextHandle, pattern!(facts, [{ id @ account::display_name: ?v }])).collect(),
        "account display name",
    )?;
    let _pop_endpoint = one(
        find!(v: TextHandle, pattern!(facts, [{ id @ account::pop_endpoint: ?v }])).collect(),
        "POP endpoint",
    )?;
    let _imap_endpoint = one(
        find!(v: TextHandle, pattern!(facts, [{ id @ account::imap_endpoint: ?v }])).collect(),
        "IMAP endpoint",
    )?;
    let _smtp_endpoint = required(
        find!(v: TextHandle, pattern!(facts, [{ id @ account::smtp_endpoint: ?v }])).collect(),
        "SMTP endpoint",
    )?;
    let _username = required(
        find!(v: TextHandle, pattern!(facts, [{ id @ account::username: ?v }])).collect(),
        "account username",
    )?;
    let _credential = required(
        find!(v: Id, pattern!(facts, [{ id @ account::credential: ?v }])).collect(),
        "account credential",
    )?;
    let enabled = required(
        find!(v: bool, pattern!(facts, [{ id @ account::enabled: ?v }])).collect(),
        "account enabled flag",
    )?;
    let quiet = exists!(pattern!(facts, [{ id @ account::quiet: true }]));
    let predecessors =
        sorted_ids(find!(v: Id, pattern!(facts, [{ id @ metadata::supersedes: ?v }])));
    Ok(AccountConfigRecord {
        account: owner,
        address,
        enabled,
        quiet,
        predecessors,
    })
}

fn account_head<P: TriblePattern>(facts: &P, anchor: Id) -> Result<MailHead, String> {
    let mut graph = BTreeMap::new();
    for id in ids_of_kind(facts, KIND_ACCOUNT_CONFIG) {
        let record = account_config(facts, id)?;
        if record.account == anchor {
            graph.insert(id, record.predecessors);
        }
    }
    let heads = mail_dag_heads(&graph, &format!("account {anchor:x} configuration DAG"))?;
    Ok(match heads.as_slice() {
        [] => MailHead::Missing,
        [id] => MailHead::Unique(*id),
        _ => MailHead::Forked(heads),
    })
}

fn draft_subject<P: TriblePattern>(facts: &P, id: Id) -> Result<TextHandle, String> {
    if !ids_of_kind(facts, KIND_DRAFT_INTENT).contains(&id) {
        return Err(format!("unknown draft {id:x}"));
    }
    let _nonce = required(
        find!(v: Id, pattern!(facts, [{ id @ draft::nonce: ?v }])).collect(),
        "draft nonce",
    )?;
    let _account = required(
        find!(v: Id, pattern!(facts, [{ id @ draft::account: ?v }])).collect(),
        "draft account",
    )?;
    let _envelope_from = required(
        find!(v: TextHandle, pattern!(facts, [{ id @ draft::envelope_from: ?v }])).collect(),
        "draft envelope sender",
    )?;
    let subject = required(
        find!(v: TextHandle, pattern!(facts, [{ id @ draft::subject: ?v }])).collect(),
        "draft subject",
    )?;
    let _body = required(
        find!(v: TextHandle, pattern!(facts, [{ id @ draft::body: ?v }])).collect(),
        "draft body",
    )?;
    let _created_at = required(
        find!(v: IntervalValue, pattern!(facts, [{ id @ metadata::created_at: ?v }])).collect(),
        "draft creation time",
    )?;
    Ok(subject)
}

fn attempts_for_draft<P: TriblePattern>(facts: &P, draft_id: Id) -> Vec<Id> {
    find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: &KIND_SEND_ATTEMPT, attempt::draft: &draft_id }]))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn acceptances_for_attempt<P: TriblePattern>(facts: &P, attempt_id: Id) -> Vec<Id> {
    find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: &KIND_SMTP_ACCEPTANCE, acceptance::attempt: &attempt_id }]))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn canonical_message_id_value(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("empty Message-ID field".to_owned());
    }
    let value = if raw.starts_with('<') || raw.ends_with('>') {
        if !(raw.starts_with('<') && raw.ends_with('>')) || raw.len() < 3 {
            return Err(format!("malformed Message-ID field {raw:?}"));
        }
        &raw[1..raw.len() - 1]
    } else {
        raw
    };
    if value.trim() != value
        || value.is_empty()
        || value.chars().any(char::is_whitespace)
        || value.contains(['<', '>'])
    {
        return Err(format!(
            "Message-ID must contain one opaque id, got {raw:?}"
        ));
    }
    Ok(value.to_owned())
}

fn wire_claimed_message_id<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    wire_id: Id,
) -> Result<Option<String>, String> {
    if !ids_of_kind(facts, KIND_WIRE_MESSAGE).contains(&wire_id) {
        return Err(format!("unknown wire message {wire_id:x}"));
    }
    let claimed = one(
        find!(v: TextHandle, pattern!(facts, [{ wire_id @ wire::claimed_message_id: ?v }]))
            .collect(),
        "wire claimed Message-ID",
    )?;
    let digest = one(
        find!(v: DigestValue, pattern!(facts, [{ wire_id @ wire::raw_digest: ?v }])).collect(),
        "wire raw digest",
    )?;
    match (claimed, digest) {
        (Some(handle), None) => Ok(Some(canonical_message_id_value(&read_text(
            texts, handle,
        )?)?)),
        (None, Some(_)) => Ok(None),
        (Some(_), Some(_)) => Err(format!(
            "wire {wire_id:x} mixes claimed and raw-digest identity"
        )),
        (None, None) => Err(format!("wire {wire_id:x} has no identity")),
    }
}

struct ProjectionView {
    source: Id,
    wire: Id,
    message_id: Option<String>,
    from: Option<String>,
    to: Vec<String>,
    cc: Vec<String>,
    subject: String,
    body: String,
    spam: bool,
    attachments: Vec<Id>,
}

struct ProjectionSummary {
    source: Id,
    wire: Id,
    from_handle: Option<TextHandle>,
    subject_handle: TextHandle,
    spam: bool,
}

fn projection_summary<P: TriblePattern>(
    facts: &P,
    projection_id: Id,
) -> Result<ProjectionSummary, String> {
    if !exists!(pattern!(facts, [{ projection_id @ metadata::tag: &KIND_PARSED_PROJECTION }])) {
        return Err(format!("unknown Mail projection {projection_id:x}"));
    }
    let source = required(
        find!(v: Id, pattern!(facts, [{ projection_id @ projection::source: ?v }])).collect(),
        "projection source",
    )?;
    let wire = required(
        find!(v: Id, pattern!(facts, [{ source @ observation::wire: ?v }])).collect(),
        "source wire message",
    )?;
    let from_handle = one(
        find!(v: TextHandle, pattern!(facts, [{ projection_id @ projection::from: ?v }])).collect(),
        "projection From",
    )?;
    let subject_handle = required(
        find!(v: TextHandle, pattern!(facts, [{ projection_id @ projection::subject: ?v }]))
            .collect(),
        "projection subject",
    )?;
    let _claimed_date = one(
        find!(v: IntervalValue, pattern!(facts, [{ projection_id @ projection::claimed_date: ?v }]))
            .collect(),
        "projection claimed date",
    )?;
    let spam = required(
        find!(v: bool, pattern!(facts, [{ projection_id @ projection::spam: ?v }])).collect(),
        "projection spam flag",
    )?;
    Ok(ProjectionSummary {
        source,
        wire,
        from_handle,
        subject_handle,
        spam,
    })
}

fn projection_view<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    projection_id: Id,
) -> Result<ProjectionView, String> {
    let ProjectionSummary { source, wire, from_handle, subject_handle, spam } =
        projection_summary(facts, projection_id)?;
    let body_handle = required(
        find!(v: TextHandle, pattern!(facts, [{ projection_id @ projection::body: ?v }])).collect(),
        "projection body",
    )?;
    let message_id = wire_claimed_message_id(texts, facts, wire)?;
    let from = from_handle
        .map(|handle| read_text(texts, handle))
        .transpose()?;
    let to = text_values(texts, facts, projection_id, &projection::to)?;
    let cc = text_values(texts, facts, projection_id, &projection::cc)?;
    let _bcc = text_values(texts, facts, projection_id, &projection::bcc)?;
    let subject = read_text(texts, subject_handle)?;
    let body = read_text(texts, body_handle)?;
    let attachments = sorted_ids(find!(
        v: Id,
        pattern!(facts, [{ projection_id @ projection::attachment: ?v }])
    ));
    Ok(ProjectionView {
        source,
        wire,
        message_id,
        from,
        to,
        cc,
        subject,
        body,
        spam,
        attachments,
    })
}

fn resolve_wire<P: TriblePattern>(facts: &P, selector: &str) -> Result<Id, String> {
    let candidates = ids_of_kind(facts, KIND_WIRE_MESSAGE);
    resolve_id_prefix(selector, candidates)
}

fn wire_projections<P: TriblePattern>(facts: &P, selector: &str) -> Result<BTreeSet<Id>, String> {
    let wire = resolve_wire(facts, selector)?;
    let projections: BTreeSet<Id> = find!(
        id: Id,
        pattern!(facts, [
            { _?source @ observation::wire: &wire },
            { ?id @ projection::source: _?source, projection::recipe: &RECIPE_RFC5322_V1 }
        ])
    )
    .collect();
    if projections.is_empty() {
        return Err(format!("wire message {wire:x} has no parser projection"));
    }
    Ok(projections)
}

#[derive(Clone, Copy)]
struct OccurrenceFile {
    content: BytesHandle,
    name: TextHandle,
    media_type: TextHandle,
}

struct OccurrenceRow {
    occurrence: Id,
    ordinal: Option<u64>,
    named_file: Option<Id>,
    file: Option<OccurrenceFile>,
}

fn projection_attachment_rows<M: TriblePattern, F: TriblePattern>(
    mail_facts: &M,
    files_facts: &F,
    projection_id: Id,
) -> Vec<OccurrenceRow> {
    let mut rows = Vec::new();
    let occurrences = sorted_ids(find!(
        v: Id,
        pattern!(mail_facts, [{ projection_id @ projection::attachment: ?v }])
    ));
    for occurrence in occurrences {
        let named: BTreeSet<(u64, Id)> = find!(
            (ordinal: u64, file: Id),
            pattern!(mail_facts, [{ occurrence @
                metadata::tag: &KIND_ATTACHMENT_OCCURRENCE,
                attachment_occurrence::ordinal: ?ordinal,
                attachment_occurrence::file: ?file,
            }])
        )
        .collect();
        if named.is_empty() {
            rows.push(OccurrenceRow {
                occurrence,
                ordinal: None,
                named_file: None,
                file: None,
            });
        }
        for (ordinal, file) in named {
            let records: BTreeSet<(BytesHandle, TextHandle, TextHandle)> = find!(
                (content: BytesHandle, name: TextHandle, media: TextHandle),
                pattern!(files_facts, [
                    { file @
                        metadata::tag: &KIND_FILE,
                        file_attrs::content: ?content,
                        file_attrs::name: ?name,
                        file_attrs::media_type: _?media_type,
                    },
                    { _?media_type @
                        metadata::tag: &KIND_MEDIA_TYPE,
                        metadata::name: ?media,
                    },
                ])
            )
            .collect();
            if records.is_empty() {
                rows.push(OccurrenceRow {
                    occurrence,
                    ordinal: Some(ordinal),
                    named_file: Some(file),
                    file: None,
                });
            }
            for (content, name, media_type) in records {
                rows.push(OccurrenceRow {
                    occurrence,
                    ordinal: Some(ordinal),
                    named_file: Some(file),
                    file: Some(OccurrenceFile {
                        content,
                        name,
                        media_type,
                    }),
                });
            }
        }
    }
    rows.sort_by_key(|row| (row.ordinal.is_none(), row.ordinal, row.occurrence));
    rows
}

enum AttachmentState {
    Resident {
        filename: String,
        media_type: String,
        content: [u8; 32],
        len: usize,
    },
    NotResident(String),
}

fn resident_attachment(
    texts: &HostTexts<'_>,
    file: OccurrenceFile,
) -> Result<AttachmentState, String> {
    let content = file.content.raw;
    let Some(bytes) = texts.try_get_raw(content).map_err(|e| {
        format!(
            "probe attachment content blob {}: {e}",
            hex_encode(&content)
        )
    })?
    else {
        return Ok(AttachmentState::NotResident(format!(
            "content blob {}",
            hex_encode(&content)
        )));
    };
    let Some(name_bytes) = texts.try_get_raw(file.name.raw).map_err(|e| {
        format!(
            "probe attachment name blob {}: {e}",
            hex_encode(&file.name.raw)
        )
    })?
    else {
        return Ok(AttachmentState::NotResident(format!(
            "name blob {}",
            hex_encode(&file.name.raw)
        )));
    };
    let Ok(filename) = std::str::from_utf8(name_bytes.as_ref()).map(str::to_owned) else {
        return Ok(AttachmentState::NotResident(format!(
            "name blob {}",
            hex_encode(&file.name.raw)
        )));
    };
    let Some(media_bytes) = texts.try_get_raw(file.media_type.raw).map_err(|e| {
        format!(
            "probe attachment media type blob {}: {e}",
            hex_encode(&file.media_type.raw)
        )
    })?
    else {
        return Ok(AttachmentState::NotResident(format!(
            "media type blob {}",
            hex_encode(&file.media_type.raw)
        )));
    };
    let Ok(media_type) = std::str::from_utf8(media_bytes.as_ref()).map(str::to_owned) else {
        return Ok(AttachmentState::NotResident(format!(
            "media type blob {}",
            hex_encode(&file.media_type.raw)
        )));
    };
    Ok(AttachmentState::Resident {
        filename,
        media_type,
        content,
        len: bytes.len(),
    })
}

// ---------------------------------------------------------------------------
// Exported MCP tools
// ---------------------------------------------------------------------------

fn account_list(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    require_role(host, MAIL_SCOPE_ID, "mail")?;
    let mail_facts = host.facts(MAIL_SCOPE_ID);
    let texts = host.texts();
    let mut lines = Vec::new();
    for account_id in ids_of_kind(&mail_facts, KIND_MAIL_ACCOUNT) {
        match account_head(&mail_facts, account_id)? {
            MailHead::Missing => lines.push(format!("{account_id:x}  MISSING")),
            MailHead::Forked(ids) => lines.push(format!("{account_id:x}  FORKED {ids:?}")),
            MailHead::Unique(config_id) => {
                let config = account_config(&mail_facts, config_id)?;
                let address = read_text(&texts, config.address)?;
                lines.push(format!(
                    "{account_id:x}  {address}  {}{}  config={config_id:x}",
                    if config.enabled {
                        "enabled"
                    } else {
                        "disabled"
                    },
                    if config.quiet { "  quiet" } else { "" },
                ));
            }
        }
    }
    Ok(finish_lines(lines))
}

fn outbox(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    require_role(host, MAIL_SCOPE_ID, "mail")?;
    let mail_facts = host.facts(MAIL_SCOPE_ID);
    let texts = host.texts();
    let mut lines = Vec::new();
    for draft_id in ids_of_kind(&mail_facts, KIND_DRAFT_INTENT) {
        let subject_handle = draft_subject(&mail_facts, draft_id)?;
        let subject = read_text(&texts, subject_handle)?;
        let attempts = attempts_for_draft(&mail_facts, draft_id);
        let state = match attempts.as_slice() {
            [] => "pending".to_owned(),
            [attempt_id] if acceptances_for_attempt(&mail_facts, *attempt_id).is_empty() => {
                format!("UNCERTAIN attempt={attempt_id:x}")
            }
            [attempt_id] => format!("accepted attempt={attempt_id:x}"),
            _ => "INVALID multiple attempts".to_owned(),
        };
        lines.push(format!("{draft_id:x}  {state}  {subject}"));
    }
    Ok(finish_lines(lines))
}

fn list(host: &Host) -> Result<String, String> {
    host.only_arguments(&["persona", "unread", "spam"])?;
    let persona_arg = required_nonempty_string(host, "persona")?;
    let unread_only = host.flag("unread")?.unwrap_or(false);
    let spam_only = host.flag("spam")?.unwrap_or(false);
    require_role(host, MAIL_SCOPE_ID, "mail")?;
    require_role(host, RELATIONS_SCOPE_ID, "relations")?;

    let mail_facts = host.facts(MAIL_SCOPE_ID);
    let relations_facts = host.facts(RELATIONS_SCOPE_ID);
    let texts = host.texts();

    let persona = relations::resolve_active_person(&texts, &relations_facts, &persona_arg)?;
    let identities = relations::IdentityComponents::from_facts(&relations_facts)?;
    let component = identities.component(persona)?;

    let read_wires: BTreeSet<Id> = find!(
        (wire_id: Id, reader_id: Id),
        pattern!(&mail_facts, [{ _?read @
            metadata::tag: &KIND_READ_OBSERVATION,
            read::wire: ?wire_id,
            read::reader: ?reader_id,
        }])
    )
    .filter_map(|(wire_id, reader_id)| component.contains(&reader_id).then_some(wire_id))
    .collect();

    let mut sources: BTreeMap<Id, Id> = find!(
        (source: Id, wire_id: Id),
        pattern!(&mail_facts, [{ ?source @
            metadata::tag: &KIND_POP_OBSERVATION,
            observation::wire: ?wire_id,
        }])
    )
    .collect();
    sources.extend(find!(
        (source: Id, wire_id: Id),
        pattern!(&mail_facts, [{ ?source @
            metadata::tag: &KIND_IMAP_OBSERVATION,
            observation::wire: ?wire_id,
        }])
    ));
    sources.extend(find!(
        (source: Id, wire_id: Id),
        pattern!(&mail_facts, [{ ?source @
            metadata::tag: &KIND_IMPORTED_OBSERVATION,
            imported::direction: &IMPORT_RECEIVED,
            observation::wire: ?wire_id,
        }])
    ));

    let mut rows: Vec<(Id, Id, Id, bool)> = Vec::new();
    for (source, wire_id) in sources {
        for projection_id in find!(
            id: Id,
            pattern!(&mail_facts, [{ ?id @
                metadata::tag: &KIND_PARSED_PROJECTION,
                projection::source: &source,
                projection::recipe: &RECIPE_RFC5322_V1,
            }])
        ) {
            rows.push((
                wire_id,
                source,
                projection_id,
                !read_wires.contains(&wire_id),
            ));
        }
    }
    rows.sort_by_key(|&(wire_id, source, projection_id, _)| (wire_id, source, projection_id));

    let mut lines = Vec::new();
    for (_, _, projection_id, unread) in rows {
        if unread_only && !unread {
            continue;
        }
        let view = projection_view(&texts, &mail_facts, projection_id)?;
        if spam_only && !view.spam {
            continue;
        }
        lines.push(format!(
            "{:x}  {}{}  {}  {}",
            view.wire,
            if unread { "UNREAD" } else { "read" },
            if view.spam { "/spam" } else { "" },
            view.from.as_deref().unwrap_or("(no From)"),
            view.subject
        ));
    }
    Ok(finish_lines(lines))
}

fn read_message(host: &Host) -> Result<String, String> {
    host.only_arguments(&["persona", "message"])?;
    let persona_arg = required_nonempty_string(host, "persona")?;
    let message_arg = required_nonempty_string(host, "message")?;
    require_role(host, MAIL_SCOPE_ID, "mail")?;
    require_role(host, RELATIONS_SCOPE_ID, "relations")?;

    let mail_facts = host.facts(MAIL_SCOPE_ID);
    let relations_facts = host.facts(RELATIONS_SCOPE_ID);
    let texts = host.texts();

    let wire = resolve_wire(&mail_facts, &message_arg)?;
    let reader = relations::resolve_active_person(&texts, &relations_facts, &persona_arg)?;

    let fragment = entity! {
        metadata::tag: &KIND_READ_OBSERVATION,
        read::wire: &wire,
        read::reader: &reader,
    };
    let observation = fragment
        .root()
        .ok_or_else(|| "read observation has no intrinsic root".to_owned())?;
    host.stage_fragment(MAIL_SCOPE_ID, &fragment)?;
    Ok(format!("Read {wire:x} ({observation:x})\n"))
}

fn show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["message"])?;
    let message_arg = required_nonempty_string(host, "message")?;
    require_role(host, MAIL_SCOPE_ID, "mail")?;

    let mail_facts = host.facts(MAIL_SCOPE_ID);
    let texts = host.texts();

    let projections = wire_projections(&mail_facts, &message_arg)?;
    let mut lines = Vec::new();
    for projection_id in projections {
        let view = projection_view(&texts, &mail_facts, projection_id)?;
        lines.push(format!("Wire: {:x}", view.wire));
        lines.push(format!(
            "Message-ID: {}",
            view.message_id.as_deref().unwrap_or("(not claimed)")
        ));
        lines.push(format!("Source: {:x}", view.source));
        lines.push(format!(
            "From: {}",
            view.from.as_deref().unwrap_or_default()
        ));
        lines.push(format!("To: {}", view.to.join(", ")));
        if !view.cc.is_empty() {
            lines.push(format!("Cc: {}", view.cc.join(", ")));
        }
        lines.push(format!("Subject: {}", view.subject));
        lines.push(String::new());
        lines.push(view.body);
        if !view.attachments.is_empty() {
            lines.push(format!(
                "\nAttachment occurrences: {}",
                view.attachments
                    .iter()
                    .map(|id| format!("{id:x}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    Ok(finish_lines(lines))
}

fn attachments(host: &Host) -> Result<String, String> {
    host.only_arguments(&["message"])?;
    let message_arg = required_nonempty_string(host, "message")?;
    require_role(host, MAIL_SCOPE_ID, "mail")?;
    require_role(host, FILES_SCOPE_ID, "files")?;

    let mail_facts = host.facts(MAIL_SCOPE_ID);
    let files_facts = host.facts(FILES_SCOPE_ID);
    let texts = host.texts();

    let projections = wire_projections(&mail_facts, &message_arg)?;
    let mut lines = Vec::new();
    for projection_id in projections {
        for row in projection_attachment_rows(&mail_facts, &files_facts, projection_id) {
            let state = match (row.named_file, row.file) {
                (None, _) => AttachmentState::NotResident("occurrence facts".to_owned()),
                (Some(file), None) => {
                    AttachmentState::NotResident(format!("Files record {file:x}"))
                }
                (Some(_), Some(file)) => resident_attachment(&texts, file)?,
            };
            let ordinal = row
                .ordinal
                .map_or_else(|| "?".to_owned(), |ordinal| ordinal.to_string());
            let line = match state {
                AttachmentState::Resident {
                    filename,
                    media_type,
                    content,
                    len,
                } => format!(
                    "{ordinal}  {filename:?}  {media_type}  {len} bytes  blake3:{}  occurrence {:x}",
                    hex_encode(&content),
                    row.occurrence
                ),
                AttachmentState::NotResident(what) => {
                    format!("{ordinal}  not resident ({what})  occurrence {:x}", row.occurrence)
                }
            };
            lines.push(line);
        }
    }
    if lines.is_empty() {
        return Ok("No attachments.\n".to_owned());
    }
    Ok(finish_lines(lines))
}

fn search(host: &Host) -> Result<String, String> {
    use erlkonig_guest::TextSearchMode;
    use triblespace::prelude::and;
    host.only_arguments(&["query", "literal"])?;
    let query = host.string("query")?.ok_or("missing query")?;
    validate_text(&query, "query")?;
    if query.trim().is_empty() {
        return Err("mail search requires a query".into());
    }
    require_role(host, MAIL_SCOPE_ID, "mail")?;
    let literal = host.flag("literal")?.unwrap_or(false);
    let mode = if literal {
        TextSearchMode::Trigram
    } else {
        TextSearchMode::Word
    };
    let needle = query.to_lowercase();
    let facts = host.facts(MAIL_SCOPE_ID);
    let texts = host.texts();
    let mut notes = BTreeSet::new();
    let mut scores = BTreeMap::<Id, f32>::new();
    for (attr, weight) in [(&projection::subject, 1.0), (&projection::body, 0.5)] {
        let cover = host.text_search(MAIL_SCOPE_ID, attr.id(), mode, &query)?;
        notes.extend(cover.notes("Mail"));
        // Only a query without trigrams permits scanning. A lagging index
        // still filters Mail, and its residual is reported even on zero hits.
        let candidates: BTreeMap<TextHandle, f32> = if cover.unrestricted {
            find!(h: TextHandle, pattern!(&facts, [{ _?p @
                metadata::tag: &KIND_PARSED_PROJECTION, attr: ?h
            }]))
            .map(|h| (h, 0.0))
            .collect()
        } else {
            cover
                .hits
                .into_iter()
                .map(|(raw, score)| (Inline::new(raw), score))
                .collect()
        };
        for (handle, score) in candidates {
            // The index names a candidate. Project its value through
            // admitted Mail facts before requesting the literal text.
            let mut holders = find!(
                (p: Id, h: TextHandle),
                and!(
                    pattern!(&facts, [{ ?p @ metadata::tag: &KIND_PARSED_PROJECTION, attr: ?h }]),
                    h.is(handle),
                )
            ).peekable();
            let Some(&(_, text)) = holders.peek() else {
                continue;
            };
            if literal && !read_text(&texts, text)?.to_lowercase().contains(&needle) {
                continue;
            }
            for (p, _) in holders {
                *scores.entry(p).or_default() += score * weight;
            }
        }
    }
    for note in notes {
        host.note(&note);
    }
    // Literal candidates have zero scores, leaving projection ID order.
    let mut ranked: Vec<_> = scores.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut lines = Vec::new();
    for (id, score) in ranked {
        let summary = projection_summary(&facts, id)?;
        let from = summary
            .from_handle
            .map(|h| read_text(&texts, h))
            .transpose()?
            .unwrap_or_default();
        let subject = read_text(&texts, summary.subject_handle)?;
        let prefix = if literal {
            String::new()
        } else {
            format!("{score:.3}  ")
        };
        lines.push(format!("{prefix}{:x}  {from}  {subject}", summary.wire));
    }
    Ok(finish_lines(lines))
}
