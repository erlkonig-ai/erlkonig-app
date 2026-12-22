//! Schema catalog tools (`schemas_list`, `schemas_show`) as a native Rust guest —
//! all 2 Schemas MCP tools over the additive Atlas role.
//!
//! Schemas facts are additive schema evidence rather than mutable scalar state.
//! Multiple names, descriptions, and source modules therefore remain visible
//! sorted variants; unrelated open-world facts and payloads are ignored.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anybytes::View;
use erlkonig_guest::Host;
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{find, pattern};
use triblespace::prelude::{blobencodings::UTF8String, inlineencodings::Handle, Inline};

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/atlas.rs"]
mod atlas;

use atlas::DEFAULT_SCOPE_ID;

type TextHandle = Inline<Handle<UTF8String>>;

erlkonig_guest::export_faculty! {
    "erlkonig_schemas_list" => list,
    "erlkonig_schemas_show" => show,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SchemasEntry {
    id: Id,
    names: Vec<String>,
    descriptions: Vec<String>,
    source_modules: Vec<String>,
    tags: Vec<Id>,
    members: Vec<Id>,
}

impl SchemasEntry {
    fn names_label(&self) -> String {
        self.names.join(" / ")
    }
}

fn read_text<R: BlobStoreGet>(
    reader: &R,
    handle: TextHandle,
    field: &str,
    id: Id,
) -> Result<String, String> {
    let value: View<str> = reader
        .get(handle)
        .map_err(|error| format!("read Schemas {field} for {id:x}: {error:?}"))?;
    Ok(value.to_string())
}

fn read_text_variants<R: BlobStoreGet>(
    reader: &R,
    handles: BTreeSet<TextHandle>,
    field: &str,
    id: Id,
) -> Result<Vec<String>, String> {
    handles
        .into_iter()
        .map(|handle| read_text(reader, handle, field, id))
        .collect::<Result<BTreeSet<_>, _>>()
        .map(|values| values.into_iter().collect())
}

fn named_entries<R, P>(reader: &R, facts: &P) -> Result<Vec<SchemasEntry>, String>
where
    R: BlobStoreGet,
    P: TriblePattern,
{
    let mut name_handles = BTreeMap::<Id, BTreeSet<TextHandle>>::new();
    for (id, handle) in find!(
        (id: Id, handle: TextHandle),
        pattern!(facts, [{ ?id @ metadata::name: ?handle }])
    ) {
        name_handles.entry(id).or_default().insert(handle);
    }

    let mut description_handles = BTreeMap::<Id, BTreeSet<TextHandle>>::new();
    for (id, handle) in find!(
        (id: Id, handle: TextHandle),
        pattern!(facts, [{ ?id @ metadata::description: ?handle }])
    ) {
        description_handles.entry(id).or_default().insert(handle);
    }

    let mut source_module_handles = BTreeMap::<Id, BTreeSet<TextHandle>>::new();
    for (id, handle) in find!(
        (id: Id, handle: TextHandle),
        pattern!(facts, [{ ?id @ metadata::source_module: ?handle }])
    ) {
        source_module_handles.entry(id).or_default().insert(handle);
    }

    let mut tags = BTreeMap::<Id, BTreeSet<Id>>::new();
    let mut members = BTreeMap::<Id, BTreeSet<Id>>::new();
    for (entity, tag) in find!(
        (entity: Id, tag: Id),
        pattern!(facts, [{ ?entity @ metadata::tag: ?tag }])
    ) {
        tags.entry(entity).or_default().insert(tag);
        members.entry(tag).or_default().insert(entity);
    }

    let mut entries = Vec::with_capacity(name_handles.len());
    for (id, handles) in name_handles {
        let names = read_text_variants(reader, handles, "name", id)?;
        let descriptions = read_text_variants(
            reader,
            description_handles.remove(&id).unwrap_or_default(),
            "description",
            id,
        )?;
        let source_modules = read_text_variants(
            reader,
            source_module_handles.remove(&id).unwrap_or_default(),
            "source module",
            id,
        )?;
        entries.push(SchemasEntry {
            id,
            names,
            descriptions,
            source_modules,
            tags: tags.remove(&id).unwrap_or_default().into_iter().collect(),
            members: members
                .remove(&id)
                .unwrap_or_default()
                .into_iter()
                .collect(),
        });
    }
    Ok(entries)
}

fn named_entry<R, P>(reader: &R, facts: &P, id: Id) -> Result<Option<SchemasEntry>, String>
where
    R: BlobStoreGet,
    P: TriblePattern,
{
    let names = read_text_variants(
        reader,
        find!(
            handle: TextHandle,
            pattern!(facts, [{ id @ metadata::name: ?handle }])
        )
        .collect(),
        "name",
        id,
    )?;
    if names.is_empty() {
        return Ok(None);
    }

    let descriptions = read_text_variants(
        reader,
        find!(
            handle: TextHandle,
            pattern!(facts, [{ id @ metadata::description: ?handle }])
        )
        .collect(),
        "description",
        id,
    )?;
    let source_modules = read_text_variants(
        reader,
        find!(
            handle: TextHandle,
            pattern!(facts, [{ id @ metadata::source_module: ?handle }])
        )
        .collect(),
        "source module",
        id,
    )?;
    let tags = find!(tag: Id, pattern!(facts, [{ id @ metadata::tag: ?tag }]))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let members = find!(member: Id, pattern!(facts, [{ ?member @ metadata::tag: id }]))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    Ok(Some(SchemasEntry {
        id,
        names,
        descriptions,
        source_modules,
        tags,
        members,
    }))
}

fn resolve_prefix<P: TriblePattern>(facts: &P, prefix: &str) -> Result<Id, String> {
    let prefix = prefix.trim().to_lowercase();
    if prefix.is_empty() {
        return Err("id prefix is empty".to_owned());
    }
    let mut matches = find!(id: Id, pattern!(facts, [{ ?id @ metadata::name: _?name }]))
        .filter(|id| format!("{id:x}").starts_with(&prefix))
        .collect::<BTreeSet<_>>()
        .into_iter();
    match (matches.next(), matches.next()) {
        (None, _) => Err(format!("no id matches prefix '{prefix}'")),
        (Some(id), None) => Ok(id),
        (Some(_), Some(_)) => Err(format!("multiple ids match prefix '{prefix}'")),
    }
}

fn list_line(row: &SchemasEntry) -> String {
    let tags = if row.tags.is_empty() {
        String::new()
    } else {
        format!(
            " [tags: {}]",
            row.tags
                .iter()
                .map(|id| format!("{id:x}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let grouped_by = if row.members.is_empty() {
        String::new()
    } else {
        format!(
            " [groups: {}]",
            row.members
                .iter()
                .map(|id| format!("{id:x}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let description = (!row.descriptions.is_empty())
        .then(|| format!(" - {}", row.descriptions.join(" / ")))
        .unwrap_or_default();
    let source_module = (!row.source_modules.is_empty())
        .then(|| format!(" @{}", row.source_modules.join(" / ")))
        .unwrap_or_default();
    let variants = (row.names.len() > 1)
        .then(|| format!(" [{} name variants]", row.names.len()))
        .unwrap_or_default();
    format!(
        "{id:x} {name}{variants}{source_module}{tags}{grouped_by}{description}",
        id = row.id,
        name = row.names_label(),
    )
}

fn show_lines(row: &SchemasEntry) -> Vec<String> {
    let mut lines = vec![format!("id: {:x}", row.id)];
    lines.extend(row.names.iter().map(|name| format!("name: {name}")));
    lines.extend(
        row.descriptions
            .iter()
            .map(|description| format!("description: {description}")),
    );
    lines.extend(
        row.source_modules
            .iter()
            .map(|module| format!("source_module: {module}")),
    );
    if !row.tags.is_empty() {
        lines.push(format!(
            "tags: {}",
            row.tags
                .iter()
                .map(|id| format!("{id:x}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !row.members.is_empty() {
        lines.push(format!(
            "grouped_by: {}",
            row.members
                .iter()
                .map(|id| format!("{id:x}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    lines
}

fn list(host: &Host) -> Result<String, String> {
    host.only_arguments(&[])?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let mut rows = named_entries(&texts, &facts)?;
    rows.sort_by(|left, right| {
        left.names
            .cmp(&right.names)
            .then_with(|| left.id.cmp(&right.id))
    });
    let mut out = String::new();
    for row in &rows {
        let _ = writeln!(&mut out, "{}", list_line(row));
    }
    Ok(out)
}

fn show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id"])?;
    let prefix = host
        .string("id")?
        .ok_or_else(|| "missing required argument `id`".to_owned())?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let texts = host.texts();
    let id = resolve_prefix(&facts, &prefix)?;
    let row = named_entry(&texts, &facts, id)?
        .ok_or_else(|| format!("resolved Schemas id {id:x} has no typed name"))?;
    let mut out = String::new();
    for line in show_lines(&row) {
        let _ = writeln!(&mut out, "{line}");
    }
    Ok(out)
}
