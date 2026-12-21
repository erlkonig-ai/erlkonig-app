//! Goals tools (`goals_list`, `goals_add`, `goals_move`, `goals_tag`) as a
//! native Rust guest.
//!
//! `goals_list` compiles the hosted tool's own `read.rs` unchanged. The write
//! tools (`add`, `move`, `tag`) stage the exact same Compass facts and
//! intrinsic entity IDs through the host's ABI v2 write ops, so the host
//! enforces `write_roles`, host consent, and collection WRITE admission and
//! commits atomically only on `Ok`.

use std::collections::HashSet;
use std::fmt::Write as _;

use erlkonig_guest::Host;
use triblespace::core::id::Id;
use triblespace::core::inline::encodings::genid::GenId;
use triblespace::core::inline::RawInline;
use triblespace::core::metadata;
use triblespace::macros::{entity, exists, pattern};
use triblespace::prelude::{blobencodings::UTF8String, ExclusiveId, Fragment, IntoInline};

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/compass.rs"]
mod compass;
#[allow(dead_code)]
#[path = "../../../../faculties/src/goals/read.rs"]
mod read;
/// Where those files expect the schema.
mod schemas {
    pub(crate) use crate::compass;
}

use compass::{
    board, text_handle, DEFAULT_SCOPE_ID, KIND_GOAL_ID, KIND_NOTE_ID, KIND_SPECS, KIND_STATUS_ID,
};

erlkonig_guest::export_faculty! {
    "erlkonig_goals_list" => list,
    "erlkonig_goals_add" => add,
    "erlkonig_goals_move" => move_goal,
    "erlkonig_goals_tag" => tag,
}

fn list(host: &Host) -> Result<String, String> {
    host.only_arguments(&["all", "statuses", "tags"])?;
    let all = host.flag("all")?.unwrap_or(false);
    let tags = host.strings("tags")?;
    let statuses = read::board_statuses(host.strings("statuses")?).map_err(|e| format!("{e:#}"))?;

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let current = host.register(
        DEFAULT_SCOPE_ID,
        board::status_of.id(),
        metadata::created_at.id(),
    );
    let board = read::read_board(&host.texts(), &facts, current, &statuses, &tags, all)
        .map_err(|error| format!("{error:#}"))?;
    for note in &board.notes {
        host.note(note);
    }
    Ok(board.text)
}

fn add(host: &Host) -> Result<String, String> {
    host.only_arguments(&["title", "status", "parent", "tags", "note", "persona"])?;
    let title = host
        .string("title")?
        .ok_or_else(|| "missing required argument `title`".to_owned())?;
    let status = canonical_status(host.string("status")?.unwrap_or_else(|| "todo".to_owned()))?;
    let parent = host.string("parent")?;
    let tags = canonical_tags(host.strings("tags")?)?;
    let note = host.string("note")?;
    if host.string("persona")?.is_some() {
        return Err("persona attribution is not yet supported in this Rust goals guest".to_owned());
    }
    if has_mention_label(&title) || note.as_deref().is_some_and(has_mention_label) {
        return Err("@mentions are not yet supported in this Rust goals guest".to_owned());
    }

    let parent_id = parent
        .as_deref()
        .map(|prefix| resolve_goal_id(host, prefix))
        .transpose()?;
    let now = host.now_tai()?;

    stage_kind_catalog(host)?;

    let title_handle = host.put::<UTF8String, _>(title)?;
    let mut goal_rows: Vec<(Id, RawInline)> = Vec::with_capacity(4 + tags.len());
    goal_rows.push((metadata::tag.id(), id_raw(KIND_GOAL_ID)));
    goal_rows.push((board::title.id(), title_handle.raw));
    goal_rows.push((metadata::created_at.id(), now.raw));
    if let Some(pid) = parent_id {
        goal_rows.push((board::parent.id(), id_raw(pid)));
    }
    for tag in &tags {
        let tag_handle = host.put::<UTF8String, _>(tag.clone())?;
        goal_rows.push((board::tag.id(), tag_handle.raw));
    }
    let goal_id = host.stage_intrinsic(DEFAULT_SCOPE_ID, &goal_rows)?;

    let status_handle = host.put::<UTF8String, _>(status)?;
    let status_rows = [
        (metadata::tag.id(), id_raw(KIND_STATUS_ID)),
        (board::status_of.id(), id_raw(goal_id)),
        (board::status.id(), status_handle.raw),
        (metadata::created_at.id(), now.raw),
    ];
    host.stage_intrinsic(DEFAULT_SCOPE_ID, &status_rows)?;

    let mut out = String::new();
    let _ = writeln!(out, "Added goal {goal_id:x}");

    if let Some(body) = note {
        let references = extract_reference_values(&body);
        let body_handle = host.put::<UTF8String, _>(body)?;
        let mut note_rows: Vec<(Id, RawInline)> = Vec::with_capacity(4 + references.len());
        note_rows.push((metadata::tag.id(), id_raw(KIND_NOTE_ID)));
        note_rows.push((board::task.id(), id_raw(goal_id)));
        note_rows.push((board::note.id(), body_handle.raw));
        note_rows.push((metadata::created_at.id(), now.raw));
        for reference in references {
            let ref_handle = host.put::<UTF8String, _>(reference)?;
            note_rows.push((board::reference.id(), ref_handle.raw));
        }
        let note_id = host.stage_intrinsic(DEFAULT_SCOPE_ID, &note_rows)?;
        let _ = writeln!(out, "Added note {note_id:x} to goal {goal_id:x}");
    }

    Ok(out)
}

fn move_goal(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "status", "persona"])?;
    let id = host
        .string("id")?
        .ok_or_else(|| "missing required argument `id`".to_owned())?;
    let status = host
        .string("status")?
        .ok_or_else(|| "missing required argument `status`".to_owned())?;
    if host.string("persona")?.is_some() {
        return Err("persona attribution is not yet supported in this Rust goals guest".to_owned());
    }
    let status = canonical_status(status)?;
    let goal = resolve_goal_id(host, &id)?;
    let now = host.now_tai()?;

    stage_kind_catalog(host)?;

    let status_handle = host.put::<UTF8String, _>(status.clone())?;
    let rows = [
        (metadata::tag.id(), id_raw(KIND_STATUS_ID)),
        (board::status_of.id(), id_raw(goal)),
        (board::status.id(), status_handle.raw),
        (metadata::created_at.id(), now.raw),
    ];
    host.stage_intrinsic(DEFAULT_SCOPE_ID, &rows)?;
    Ok(format!("Moved goal {goal:x} to {status}\n"))
}

fn tag(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "tags"])?;
    let id = host
        .string("id")?
        .ok_or_else(|| "missing required argument `id`".to_owned())?;
    let tags = canonical_tags(host.strings("tags")?)?;
    if tags.is_empty() {
        return Err("at least one tag is required".to_owned());
    }
    let goal = resolve_goal_id(host, &id)?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    if !exists!(pattern!(&facts, [{ goal @ metadata::tag: &KIND_GOAL_ID }])) {
        return Err(format!(
            "no goal {goal:x} in this view; tags are added to existing goals only"
        ));
    }

    let (held, added): (Vec<String>, Vec<String>) = tags.into_iter().partition(|tag| {
        let handle = text_handle(tag);
        exists!(pattern!(&facts, [{ goal @ board::tag: handle }]))
    });

    if !added.is_empty() {
        let mut change = kind_catalog_fragment();
        change += entity! { ExclusiveId::force_ref(&goal) @
            board::tag*: added.iter().map(String::as_str),
        };
        host.stage_fragment(DEFAULT_SCOPE_ID, &change)?;
    }

    let mut out = String::new();
    if !added.is_empty() {
        let _ = writeln!(out, "Tagged goal {goal:x}: {}", added.join(", "));
    }
    if !held.is_empty() {
        let _ = writeln!(out, "Goal {goal:x} already has: {}", held.join(", "));
    }
    Ok(out)
}

fn id_raw(id: Id) -> RawInline {
    let inline: triblespace::core::inline::Inline<GenId> = id.to_inline();
    inline.raw
}

fn validate_label(label: &str, value: &str) -> Result<(), String> {
    if value.bytes().any(|byte| byte == 0) {
        return Err(format!("{label} contains a NUL byte: {value}"));
    }
    Ok(())
}

fn canonical_status(value: String) -> Result<String, String> {
    let value = value.trim().to_ascii_lowercase();
    validate_label("status", &value)?;
    Ok(value)
}

fn canonical_tags(values: Vec<String>) -> Result<Vec<String>, String> {
    let mut values: Vec<String> = values
        .into_iter()
        .map(|value| value.trim().to_owned())
        .collect();
    for value in &values {
        validate_label("tag", value)?;
    }
    values.sort();
    values.dedup();
    Ok(values)
}

fn resolve_goal_id(host: &Host, input: &str) -> Result<Id, String> {
    let trimmed = input.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err("empty id".to_owned());
    }
    if trimmed.len() == 32 {
        return Id::from_hex(&trimmed).ok_or_else(|| format!("invalid id '{trimmed}'"));
    }
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let mut matches: HashSet<Id> = HashSet::new();
    for id in read::all_goal_ids(&facts) {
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

fn stage_kind_catalog(host: &Host) -> Result<(), String> {
    for (id, label) in KIND_SPECS {
        let name = host.put::<UTF8String, _>(label.to_owned())?;
        host.stage_rooted(DEFAULT_SCOPE_ID, id, &[(metadata::name.id(), name.raw)])?;
    }
    Ok(())
}

fn kind_catalog_fragment() -> Fragment {
    let mut fragment = Fragment::empty();
    for (id, label) in KIND_SPECS {
        let name = fragment.put::<UTF8String, _>(label.to_owned());
        fragment += entity! { ExclusiveId::force_ref(&id) @ metadata::name: name };
    }
    fragment
}

fn has_mention_label(text: &str) -> bool {
    let mut previous: Option<char> = None;
    for (at, ch) in text.char_indices() {
        let starts = ch == '@' && !previous.is_some_and(char::is_alphanumeric);
        previous = Some(ch);
        if !starts {
            continue;
        }
        let rest = &text[at + 1..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
            .unwrap_or(rest.len());
        let label = rest[..end].trim_end_matches(['_', '.', '-']);
        if !label.is_empty() {
            return true;
        }
    }
    false
}

fn extract_reference_values(text: &str) -> Vec<String> {
    let mut refs = Vec::new();
    let mut rest = text;
    while let Some(paren) = rest.find("](") {
        let after = &rest[paren + 2..];
        let Some(end) = after.find(')') else {
            break;
        };
        let link = &after[..end];
        if let Some(colon) = link.find(':') {
            let faculty = &link[..colon];
            let hex: String = link[colon + 1..]
                .chars()
                .take_while(|c| c.is_ascii_hexdigit())
                .collect();
            if hex.len() >= 4
                && !faculty.is_empty()
                && faculty
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                refs.push(format!("{faculty}:{hex}"));
            }
        }
        rest = &after[end + 1..];
    }
    refs.sort();
    refs.dedup();
    refs
}
