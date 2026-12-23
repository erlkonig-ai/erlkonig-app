//! Pure-pile LinkedIn identity-resolution faculty tools (`linkedin_review`,
//! `linkedin_resolve`) as a native Rust guest.
//!
//! Leaves `linkedin_pull` (LinkedIn DMA HTTP API with trusted host token) and
//! `linkedin_import` (array-of-objects connection batch import) on built-in
//! Rust.
//!
//! Compiles `faculties/src/schemas/relations.rs` directly via `#[path]` (zero
//! new `RustDepKit` crates) and operates strictly on the `RELATIONS`
//! collection role. Preserves exact open-world profile projections,
//! `IdentityComponents` equivalence and mixed-fork review surfacing,
//! strict-complete `linkedin_resolve` with idempotent no-ops and fork-head
//! supersession, tolerant partial-cover `linkedin_review`, and byte-for-byte
//! presentation parity with hosted `faculties::linkedin::mcp::LinkedIn`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

use anybytes::View;
use erlkonig_guest::{Host, HostTexts};
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{entity, find, pattern};
use triblespace::prelude::{blobencodings::UTF8String, inlineencodings::Handle, Inline};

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
#[path = "../../../../faculties/src/schemas/relations.rs"]
mod relations_schema;

use relations_schema::{
    identity, profile, DEFAULT_SCOPE_ID as RELATIONS_SCOPE_ID, KIND_IDENTITY_VERDICT,
    KIND_PERSON_ID, KIND_PERSON_PROFILE,
};

type TextHandle = Inline<Handle<UTF8String>>;

erlkonig_guest::export_faculty! {
    "erlkonig_linkedin_review" => review,
    "erlkonig_linkedin_resolve" => resolve,
}

// ---------------------------------------------------------------------------
// Generic helpers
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

fn sorted_ids(values: impl IntoIterator<Item = Id>) -> Vec<Id> {
    let mut values: Vec<_> = values.into_iter().collect();
    values.sort_unstable();
    values.dedup();
    values
}

fn sorted_handles(values: impl IntoIterator<Item = TextHandle>) -> Vec<TextHandle> {
    let mut values: Vec<_> = values.into_iter().collect();
    values.sort_by_key(|v| v.raw);
    values.dedup_by_key(|v| v.raw);
    values
}

fn load_text(texts: &HostTexts<'_>, handle: TextHandle) -> Result<String, String> {
    let view: View<str> = texts.get(handle).map_err(|e| {
        format!(
            "read Relations text payload {}: {e}",
            hex_encode(&handle.raw)
        )
    })?;
    Ok(view.to_string())
}

fn lookup_key(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

fn require_role(host: &Host, role: Id, label: &str) -> Result<(), String> {
    if !host.role_present(role)? {
        return Err(format!("workspace collection role {label} is unconfigured"));
    }
    Ok(())
}

fn validate_person_selector(raw: &str) -> Result<(), String> {
    let prefix = raw.trim();
    if prefix.is_empty() || prefix.len() > 32 || !prefix.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("person id must be hex (got '{raw}')"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Relations profile & identity-verdict projections
// ---------------------------------------------------------------------------

enum Head {
    Missing,
    Unique(Id),
    Forked(Vec<Id>),
}

fn person_anchors<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: &KIND_PERSON_ID }])).collect()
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

struct ProfileSnapshot {
    label: TextHandle,
    aliases: Vec<TextHandle>,
    emails: Vec<TextHandle>,
    company: Option<TextHandle>,
    position: Option<TextHandle>,
    profile_urls: Vec<TextHandle>,
    predecessors: Vec<Id>,
}

fn profile_snapshot<P: TriblePattern>(facts: &P, id: Id) -> Result<ProfileSnapshot, String> {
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
    let aliases =
        sorted_handles(find!(v: TextHandle, pattern!(facts, [{ id @ profile::alias: ?v }])));
    let emails =
        sorted_handles(find!(v: TextHandle, pattern!(facts, [{ id @ profile::email: ?v }])));
    let company = find!(v: TextHandle, pattern!(facts, [{ id @ profile::company: ?v }]))
        .min_by_key(|v| v.raw);
    let position = find!(v: TextHandle, pattern!(facts, [{ id @ profile::position: ?v }]))
        .min_by_key(|v| v.raw);
    let profile_urls = sorted_handles(find!(
        v: TextHandle,
        pattern!(facts, [{ id @ profile::profile_url: ?v }])
    ));
    let predecessors =
        sorted_ids(find!(v: Id, pattern!(facts, [{ id @ metadata::supersedes: ?v }])));
    Ok(ProfileSnapshot {
        label,
        aliases,
        emails,
        company,
        position,
        profile_urls,
        predecessors,
    })
}

fn profile_head<P: TriblePattern>(facts: &P, person: Id) -> Result<Head, String> {
    let mut graph = BTreeMap::new();
    let ids: BTreeSet<Id> = find!(
        id: Id,
        pattern!(facts, [{ ?id @
            metadata::tag: &KIND_PERSON_PROFILE,
            profile::of: &person,
            metadata::name: _?label,
        }])
    )
    .collect();
    for id in ids {
        let snap = profile_snapshot(facts, id)?;
        graph.insert(id, snap.predecessors);
    }
    let heads = dag_heads(&graph, &format!("person {person:x} profile DAG"))?;
    Ok(match heads.as_slice() {
        [] => Head::Missing,
        [id] => Head::Unique(*id),
        _ => Head::Forked(heads),
    })
}

struct ProfileView {
    label: String,
    aliases: Vec<String>,
    position: Option<String>,
    company: Option<String>,
    emails: Vec<String>,
    profile_urls: Vec<String>,
}

fn load_profile_view(texts: &HostTexts<'_>, snap: &ProfileSnapshot) -> Result<ProfileView, String> {
    let read_all = |handles: &[TextHandle]| -> Result<Vec<String>, String> {
        handles.iter().map(|&h| load_text(texts, h)).collect()
    };
    Ok(ProfileView {
        label: load_text(texts, snap.label)?,
        aliases: read_all(&snap.aliases)?,
        position: snap.position.map(|h| load_text(texts, h)).transpose()?,
        company: snap.company.map(|h| load_text(texts, h)).transpose()?,
        emails: read_all(&snap.emails)?,
        profile_urls: read_all(&snap.profile_urls)?,
    })
}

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
    let predecessors =
        sorted_ids(find!(p: Id, pattern!(facts, [{ id @ metadata::supersedes: ?p }])));
    Ok(IdentityVerdict { same, predecessors })
}

fn identity_head<P: TriblePattern>(facts: &P, first: Id, second: Id) -> Result<Head, String> {
    let (low, high) = if first < second {
        (first, second)
    } else {
        (second, first)
    };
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

#[derive(Clone, Copy, Eq, PartialEq)]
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
}

fn direct_verdict_is_mixed<P: TriblePattern>(
    facts: &P,
    first: Id,
    second: Id,
) -> Result<bool, String> {
    let Head::Forked(heads) = identity_head(facts, first, second)? else {
        return Ok(false);
    };
    let values: BTreeSet<bool> = heads
        .into_iter()
        .map(|id| Ok(identity_verdict(facts, id)?.same))
        .collect::<Result<_, String>>()?;
    Ok(values.len() > 1)
}

fn resolve_person_id<P: TriblePattern>(facts: &P, raw: &str) -> Result<Id, String> {
    validate_person_selector(raw)?;
    let prefix = raw.trim().to_ascii_lowercase();
    let mut matches = Vec::new();
    for id in person_anchors(facts) {
        let hex = format!("{id:x}");
        if hex == prefix || (prefix.len() < 32 && hex.starts_with(&prefix)) {
            matches.push(id);
        }
    }
    match matches.len() {
        0 => Err(format!("no person matches '{raw}'")),
        1 => Ok(matches[0]),
        _ => Err(format!("ambiguous person prefix '{raw}'")),
    }
}

fn write_person(out: &mut String, person: Id, profile: &ProfileView) {
    let _ = writeln!(out, "{person:x}  {}", profile.label);
    if let Some(position) = &profile.position {
        let _ = writeln!(out, "    position: {position}");
    }
    if let Some(company) = &profile.company {
        let _ = writeln!(out, "    company:  {company}");
    }
    for email in &profile.emails {
        let _ = writeln!(out, "    email:    {email}");
    }
    for url in &profile.profile_urls {
        let _ = writeln!(out, "    url:      {url}");
    }
}

// ---------------------------------------------------------------------------
// Exported MCP tools
// ---------------------------------------------------------------------------

fn review(host: &Host) -> Result<String, String> {
    host.only_arguments(&["limit"])?;
    let limit_i64 = host.integer("limit")?.unwrap_or(50);
    if limit_i64 < 0 {
        return Err("limit must be non-negative".to_owned());
    }
    let limit = limit_i64 as usize;

    require_role(host, RELATIONS_SCOPE_ID, "relations")?;
    let facts = host.facts(RELATIONS_SCOPE_ID);
    let texts = host.texts();

    let identities = IdentityComponents::from_facts(&facts)?;
    let mut labels: BTreeMap<String, BTreeSet<Id>> = BTreeMap::new();
    let mut profiles: BTreeMap<Id, ProfileView> = BTreeMap::new();
    for person in person_anchors(&facts) {
        let Head::Unique(profile_id) = profile_head(&facts, person)? else {
            continue;
        };
        let snap = profile_snapshot(&facts, profile_id)?;
        let view = load_profile_view(&texts, &snap)?;
        for label in std::iter::once(&view.label).chain(view.aliases.iter()) {
            labels.entry(lookup_key(label)).or_default().insert(person);
        }
        profiles.insert(person, view);
    }

    let mut pairs = BTreeSet::new();
    for people in labels.into_values() {
        let people: Vec<Id> = people.into_iter().collect();
        for (index, &first) in people.iter().enumerate() {
            for &second in &people[index + 1..] {
                match identities.relation(first, second) {
                    Ok(IdentityRelation::Same) | Ok(IdentityRelation::Distinct) => {}
                    Ok(IdentityRelation::Unknown) => {
                        pairs.insert((first, second));
                    }
                    Err(_) if direct_verdict_is_mixed(&facts, first, second)? => {
                        pairs.insert((first, second));
                    }
                    Err(_) => {}
                }
            }
        }
    }

    let total = pairs.len();
    if total == 0 {
        return Ok("No open review candidates. 🎉\n".to_owned());
    }
    let shown: Vec<(Id, Id)> = pairs.into_iter().take(limit).collect();
    let mut out = String::new();
    let _ = writeln!(out, "{total} open review candidate(s):\n");
    for (index, &(first, second)) in shown.iter().enumerate() {
        let _ = writeln!(out, "[{}] ─────────────────────────────────────", index + 1);
        write_person(&mut out, first, &profiles[&first]);
        let _ = writeln!(out, "    ~ same person? ~");
        write_person(&mut out, second, &profiles[&second]);
        let _ = writeln!(
            out,
            "  → linkedin_resolve: first={first:x}, second={second:x}, same=true or false\n"
        );
    }
    if total > shown.len() {
        let _ = writeln!(out, "(+{} more; raise limit)", total - shown.len());
    }
    Ok(out)
}

fn resolve(host: &Host) -> Result<String, String> {
    host.only_arguments(&["first", "second", "same"])?;
    let first = host
        .string("first")?
        .ok_or_else(|| "missing required argument `first`".to_owned())?;
    let second = host
        .string("second")?
        .ok_or_else(|| "missing required argument `second`".to_owned())?;
    let same = host
        .flag("same")?
        .ok_or_else(|| "missing required argument `same`".to_owned())?;
    validate_person_selector(&first)?;
    validate_person_selector(&second)?;

    // Hosted `linkedin_resolve` runs under a strict complete session so no
    // concurrent verdict head is missed before superseding.
    host.require_complete(RELATIONS_SCOPE_ID)?;
    let facts = host.facts(RELATIONS_SCOPE_ID);

    let a = resolve_person_id(&facts, &first)?;
    let b = resolve_person_id(&facts, &second)?;
    if a == b {
        return Err(format!("both ids resolve to the same person {a:x}"));
    }
    let predecessors = match identity_head(&facts, a, b)? {
        Head::Missing => Vec::new(),
        Head::Unique(id) => {
            if identity_verdict(&facts, id)?.same == same {
                return Ok(format!("Identity verdict is already settled at {id:x}.\n"));
            }
            vec![id]
        }
        Head::Forked(ids) => ids,
    };

    let (low, high) = if a < b { (a, b) } else { (b, a) };
    let predecessors = sorted_ids(predecessors);
    let fragment = entity! {
        metadata::tag: &KIND_IDENTITY_VERDICT,
        identity::low: &low,
        identity::high: &high,
        identity::same: same,
        metadata::supersedes*: predecessors.iter(),
    };
    let verdict = fragment
        .root()
        .ok_or_else(|| "identity verdict has no intrinsic root".to_owned())?;
    host.stage_fragment(RELATIONS_SCOPE_ID, &fragment)?;
    let label = if same { "same_as" } else { "distinct_from" };
    Ok(format!("Recorded {label}: {a:x} ↔ {b:x} ({verdict:x})\n"))
}
