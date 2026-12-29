//! Goals tools (`goals_list`, `goals_resolve`, `goals_priorities`,
//! `goals_priority_pair`, `goals_show`, `goals_add`, `goals_move`, `goals_tag`,
//! `goals_note`, `goals_prioritize`, `goals_deprioritize`) as a native Rust
//! guest — all 11 Goals MCP tools.
//!
//! Read tools compile the hosted tool's own `read.rs` unchanged. Write tools
//! stage the exact same Compass facts, intrinsic entity IDs, and Relations-
//! resolved `board::by` / `board::mention` annotations through the host's ABI v2
//! ops, so the host enforces `write_roles`, host consent, and collection WRITE
//! admission and commits atomically only on `Ok`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;

use erlkonig_guest::Host;
use triblespace::core::id::Id;
use triblespace::core::inline::encodings::genid::GenId;
use triblespace::core::inline::RawInline;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{entity, exists, find, pattern};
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
    board, interval_key, latest_status_event, text_handle, IntervalValue, TextHandle,
    DEFAULT_SCOPE_ID, DEFAULT_STATUSES, KIND_GOAL_ID, KIND_NOTE_ID, KIND_PRIORITY_ID, KIND_SPECS,
    KIND_STATUS_ID,
};

erlkonig_guest::export_faculty! {
    "erlkonig_goals_list" => list,
    "erlkonig_goals_resolve" => resolve,
    "erlkonig_goals_priorities" => priorities,
    "erlkonig_goals_priority_pair" => priority_pair,
    "erlkonig_goals_show" => show,
    "erlkonig_goals_add" => add,
    "erlkonig_goals_move" => move_goal,
    "erlkonig_goals_tag" => tag,
    "erlkonig_goals_note" => note,
    "erlkonig_goals_prioritize" => prioritize,
    "erlkonig_goals_deprioritize" => deprioritize,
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

fn resolve(host: &Host) -> Result<String, String> {
    host.only_arguments(&["prefix"])?;
    let prefix = host
        .string("prefix")?
        .ok_or_else(|| "missing required argument `prefix`".to_owned())?;
    let goal = resolve_goal_id(host, &prefix)?;
    Ok(format!("{goal:x}\n"))
}

/// The priority game's next pair, from the same picker the viewer and the
/// hosted tool use. Skips hold only for this call; nothing is written.
fn priority_pair(host: &Host) -> Result<String, String> {
    let names = host.checked_argument_names(&["seed", "skip"])?;
    let seed = match host.integer("seed")? {
        Some(seed) => u64::try_from(seed)
            .map_err(|_| "argument `seed` must be a non-negative integer".to_owned())?,
        // Unseeded calls only need a fresh tie-break, not the hosted clock's.
        None => interval_key(host.now_tai()?).unwrap_or_default() as u64,
    };
    // `skip` may be omitted, never null, and holds pairs of strings.
    let mut skip = Vec::new();
    if names.iter().any(|name| name == "skip") {
        let shape = "argument `skip` must be an array of goal id pairs";
        let len = host.array_len("skip")?.ok_or(shape)?;
        for index in 0..len {
            let index = index.to_string();
            let pair = host.optional_strings_at(&["skip", &index])?.ok_or(shape)?;
            skip.push(<[String; 2]>::try_from(pair).map_err(|_| shape.to_owned())?);
        }
    }
    let seen = read::priority_pair_skips(&skip).map_err(|e| format!("{e:#}"))?;

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let current = host.register(
        DEFAULT_SCOPE_ID,
        board::status_of.id(),
        metadata::created_at.id(),
    );
    read::priority_pair(&host.texts(), &facts, current, seed, &seen)
        .map_err(|error| format!("{error:#}"))
}

fn priorities(host: &Host) -> Result<String, String> {
    host.only_arguments(&["all", "statuses", "tags"])?;
    let show_done = host.flag("all")?.unwrap_or(false);
    let tag_filter = host.strings("tags")?;
    let status_filter =
        read::board_statuses(host.strings("statuses")?).map_err(|e| format!("{e:#}"))?;

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let status_register = host.register(
        DEFAULT_SCOPE_ID,
        board::status_of.id(),
        metadata::created_at.id(),
    );
    let reader = host.texts();

    let goals = read::all_goal_ids(&facts);
    let explicit = read::active_priority_edges(&facts);
    let edges = read::goal_priority_edges(&facts);
    let ranks = read::priority_ranks(goals.iter().copied(), &edges);
    let notes = read::priority_notes(&facts, goals.iter().copied(), &edges);

    let mut selected = BTreeSet::new();
    for &goal in &goals {
        let status = latest_status_event(&facts, status_register, goal)
            .map(|(_, status, _)| status)
            .unwrap_or_else(|| text_handle("todo"));
        if status_filter.is_empty() {
            if !show_done && status == text_handle("done") {
                continue;
            }
        } else if !status_filter.iter().any(|s| text_handle(s) == status) {
            continue;
        }
        if !tag_filter.is_empty()
            && !tag_filter.iter().any(|tag| {
                let h = text_handle(tag);
                exists!(pattern!(&facts, [{ goal @ board::tag: h }]))
            })
        {
            continue;
        }
        selected.insert(goal);
    }

    let mut text = String::from(
        "Priority layers use the full board, including filtered goals; ID order is display only.\n\
         Within acyclic layers, goals are incomparable; different layers can also be incomparable.\n",
    );
    let mut ordered: Vec<_> = selected.iter().copied().collect();
    ordered.sort_by_key(|goal| (ranks[goal], *goal));
    let mut layer = None;
    for goal in ordered {
        let rank = ranks[&goal];
        if layer != Some(rank) {
            let _ = writeln!(text, "\n== LAYER {} ==", rank + 1);
            layer = Some(rank);
        }
        let status = latest_status_event(&facts, status_register, goal)
            .map(|(_, status, _)| status)
            .unwrap_or_else(|| text_handle("todo"));
        let title = read::task_title(&reader, &facts, goal).map_err(|e| format!("{e:#}"))?;
        let status_word =
            read::word(&reader, status, &DEFAULT_STATUSES).map_err(|e| format!("{e:#}"))?;
        let _ = writeln!(text, "- [{goal:x}] {title} ({status_word})");
    }
    if selected.is_empty() {
        let _ = writeln!(text, "\nNo matching goals.");
    }
    let _ = writeln!(
        text,
        "\nDirect relations (higher > lower; * = outside selection):"
    );
    let mut any = false;
    for &(higher, lower) in &edges {
        if !selected.contains(&higher) && !selected.contains(&lower) {
            continue;
        }
        let structural = exists!(pattern!(&facts, [{
            higher @ metadata::tag: &KIND_GOAL_ID, board::parent: &lower
        }, { lower @ metadata::tag: &KIND_GOAL_ID }]));
        let kind = match (explicit.contains(&(higher, lower)), structural) {
            (true, true) => "explicit + child-before-parent",
            (true, false) => "explicit",
            _ => "child-before-parent",
        };
        let higher_label = if selected.contains(&higher) {
            format!(
                " {}",
                read::task_title(&reader, &facts, higher).map_err(|e| format!("{e:#}"))?
            )
        } else {
            "*".to_owned()
        };
        let lower_label = if selected.contains(&lower) {
            format!(
                " {}",
                read::task_title(&reader, &facts, lower).map_err(|e| format!("{e:#}"))?
            )
        } else {
            "*".to_owned()
        };
        let _ = writeln!(
            text,
            "- [{higher:x}]{higher_label} > [{lower:x}]{lower_label} ({kind})"
        );
        any = true;
    }
    if !any {
        let _ = writeln!(text, "(none touching selected goals)");
    }
    for note in &notes {
        host.note(note);
    }
    Ok(text)
}

fn show(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id"])?;
    let id = host
        .string("id")?
        .ok_or_else(|| "missing required argument `id`".to_owned())?;
    let task_id = resolve_goal_id(host, &id)?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let status_register = host.register(
        DEFAULT_SCOPE_ID,
        board::status_of.id(),
        metadata::created_at.id(),
    );
    let reader = host.texts();

    let mut output = String::new();
    let _ = writeln!(output, "Goal {task_id:x}");
    for title in read::task_titles(&reader, &facts, task_id).map_err(|e| format!("{e:#}"))? {
        let _ = writeln!(output, "Title: {title}");
    }
    if let Some(created) = read::task_created_at(&facts, task_id).and_then(format_interval) {
        let _ = writeln!(output, "Created: {created}");
    }

    if let Some((_, status, at)) = latest_status_event(&facts, status_register, task_id) {
        let status_word =
            read::word(&reader, status, &DEFAULT_STATUSES).map_err(|e| format!("{e:#}"))?;
        match format_interval(at) {
            Some(at) => {
                let _ = writeln!(output, "Status: {status_word} (since {at})");
            }
            None => {
                let _ = writeln!(output, "Status: {status_word}");
            }
        }
    }

    let tags = read::task_tags(&reader, &facts, task_id, &[]).map_err(|e| format!("{e:#}"))?;
    if !tags.is_empty() {
        let _ = writeln!(output, "Tags: {}", tags.join(", "));
    }

    for parent_id in read::task_parents(&facts, task_id) {
        let parent_title =
            read::task_title(&reader, &facts, parent_id).map_err(|e| format!("{e:#}"))?;
        if parent_title.is_empty() {
            let _ = writeln!(output, "Parent: {parent_id:x}");
        } else {
            let _ = writeln!(output, "Parent: {parent_title} ({parent_id:x})");
        }
    }

    let mut history: Vec<(i128, Id, String, String, Vec<Id>)> = Vec::new();
    for (event, status, at) in find!(
        (event: Id, status: TextHandle, at: IntervalValue),
        pattern!(&facts, [{
            ?event @
            metadata::tag: &KIND_STATUS_ID,
            board::status_of: &task_id,
            board::status: ?status,
            metadata::created_at: ?at,
        }])
    ) {
        let (Some(key), Some(at)) = (interval_key(at), format_interval(at)) else {
            continue;
        };
        let status_word =
            read::word(&reader, status, &DEFAULT_STATUSES).map_err(|e| format!("{e:#}"))?;
        history.push((key, event, status_word, at, event_actors(&facts, event)));
    }
    if !history.is_empty() {
        history.sort();
        let _ = writeln!(output);
        let _ = writeln!(output, "Status history:");
        for (_, _, status, at, by) in &history {
            if by.is_empty() {
                let _ = writeln!(output, "- {at} {status}");
            } else {
                let _ = writeln!(output, "- {at} {status} by {}", fmt_ids(by));
            }
        }
    }

    struct NoteRow {
        id: Id,
        text: String,
        sort_key: i128,
        at: String,
        by: Vec<Id>,
        tags: Vec<String>,
        references: Vec<String>,
        supersedes: Vec<Id>,
    }

    let mut notes: Vec<NoteRow> = Vec::new();
    for (note_id, handle, at) in find!(
        (note_id: Id, note_handle: TextHandle, at: IntervalValue),
        pattern!(&facts, [{
            ?note_id @
            metadata::tag: &KIND_NOTE_ID,
            board::task: &task_id,
            board::note: ?note_handle,
            metadata::created_at: ?at,
        }])
    ) {
        let (Some(sort_key), Some(at)) = (interval_key(at), format_interval(at)) else {
            continue;
        };
        notes.push(NoteRow {
            id: note_id,
            text: read::read_text(&reader, handle).map_err(|e| format!("{e:#}"))?,
            sort_key,
            at,
            by: event_actors(&facts, note_id),
            tags: note_tags(&reader, &facts, note_id)?,
            references: note_references(&reader, &facts, note_id)?,
            supersedes: note_supersedes(&facts, note_id),
        });
    }
    if !notes.is_empty() {
        notes.sort_by(|a, b| (a.sort_key, a.id, &a.text).cmp(&(b.sort_key, b.id, &b.text)));
        let _ = writeln!(output);
        let _ = writeln!(output, "Notes:");
        for note in &notes {
            if note.by.is_empty() {
                let _ = writeln!(output, "- [{:x}] {}", note.id, note.at);
            } else {
                let _ = writeln!(
                    output,
                    "- [{:x}] {} by {}",
                    note.id,
                    note.at,
                    fmt_ids(&note.by)
                );
            }
            if note.text.is_empty() {
                let _ = writeln!(output, "  (empty)");
            } else {
                for line in note.text.lines() {
                    let _ = writeln!(output, "  {line}");
                }
            }
            if !note.tags.is_empty() {
                let _ = writeln!(
                    output,
                    "  tags: {}",
                    note.tags
                        .iter()
                        .map(|tag| format!("#{tag}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                );
            }
            if !note.references.is_empty() {
                let _ = writeln!(output, "  refs: {}", note.references.join(", "));
            }
            if !note.supersedes.is_empty() {
                let _ = writeln!(output, "  supersedes: {}", fmt_ids(&note.supersedes));
            }
        }

        let mut all_refs = Vec::new();
        for note in &notes {
            all_refs.extend(extract_references(&note.text));
        }
        all_refs.sort();
        all_refs.dedup();
        if !all_refs.is_empty() {
            let _ = writeln!(output);
            let _ = writeln!(output, "References:");
            for (faculty, hex) in &all_refs {
                let _ = writeln!(output, "  ⇢ {faculty}:{hex}");
            }
        }
    }
    Ok(output)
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
    let persona = host.string("persona")?;

    let title_labels = relations::mention_labels(&title);
    let note_labels = note
        .as_deref()
        .map(relations::mention_labels)
        .unwrap_or_default();
    let needs_relations = persona.is_some() || !title_labels.is_empty() || !note_labels.is_empty();
    let (by_id, title_mentions, note_mentions) = if needs_relations {
        if !host.role_present(relations::RELATIONS_SCOPE_ID)? {
            return Err("Relations role is required to resolve persona or @mentions".to_owned());
        }
        let rel_facts = host.facts(relations::RELATIONS_SCOPE_ID);
        let reader = host.texts();
        let by = persona
            .as_deref()
            .map(|p| relations::resolve_person(&reader, &rel_facts, p))
            .transpose()?;
        let t_mentions = resolve_mentions(&reader, &rel_facts, &title_labels)?;
        let n_mentions = resolve_mentions(&reader, &rel_facts, &note_labels)?;
        (by, t_mentions, n_mentions)
    } else {
        (None, Vec::new(), Vec::new())
    };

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
    stage_mentions(host, goal_id, &title_mentions)?;

    let status_handle = host.put::<UTF8String, _>(status)?;
    let mut status_rows = Vec::with_capacity(5);
    status_rows.push((metadata::tag.id(), id_raw(KIND_STATUS_ID)));
    status_rows.push((board::status_of.id(), id_raw(goal_id)));
    status_rows.push((board::status.id(), status_handle.raw));
    if let Some(by) = by_id {
        status_rows.push((board::by.id(), id_raw(by)));
    }
    status_rows.push((metadata::created_at.id(), now.raw));
    host.stage_intrinsic(DEFAULT_SCOPE_ID, &status_rows)?;

    let mut out = String::new();
    let _ = writeln!(out, "Added goal {goal_id:x}");

    if let Some(body) = note {
        let references = extract_reference_values(&body);
        let body_handle = host.put::<UTF8String, _>(body)?;
        let mut note_rows: Vec<(Id, RawInline)> = Vec::with_capacity(5 + references.len());
        note_rows.push((metadata::tag.id(), id_raw(KIND_NOTE_ID)));
        note_rows.push((board::task.id(), id_raw(goal_id)));
        note_rows.push((board::note.id(), body_handle.raw));
        if let Some(by) = by_id {
            note_rows.push((board::by.id(), id_raw(by)));
        }
        note_rows.push((metadata::created_at.id(), now.raw));
        for reference in references {
            let ref_handle = host.put::<UTF8String, _>(reference)?;
            note_rows.push((board::reference.id(), ref_handle.raw));
        }
        let note_id = host.stage_intrinsic(DEFAULT_SCOPE_ID, &note_rows)?;
        stage_mentions(host, note_id, &note_mentions)?;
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
    let persona = host.string("persona")?;
    let status = canonical_status(status)?;

    let by_id = match persona.as_deref() {
        Some(p) => {
            if !host.role_present(relations::RELATIONS_SCOPE_ID)? {
                return Err("Relations role is required to resolve persona attribution".to_owned());
            }
            let rel_facts = host.facts(relations::RELATIONS_SCOPE_ID);
            Some(relations::resolve_person(&host.texts(), &rel_facts, p)?)
        }
        None => None,
    };

    let goal = resolve_goal_id(host, &id)?;
    let now = host.now_tai()?;

    stage_kind_catalog(host)?;

    let status_handle = host.put::<UTF8String, _>(status.clone())?;
    let mut rows = Vec::with_capacity(5);
    rows.push((metadata::tag.id(), id_raw(KIND_STATUS_ID)));
    rows.push((board::status_of.id(), id_raw(goal)));
    rows.push((board::status.id(), status_handle.raw));
    if let Some(by) = by_id {
        rows.push((board::by.id(), id_raw(by)));
    }
    rows.push((metadata::created_at.id(), now.raw));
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

fn note(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "note", "tags", "references", "supersedes", "persona"])?;
    let id = host
        .string("id")?
        .ok_or_else(|| "missing required argument `id`".to_owned())?;
    let body = host
        .string("note")?
        .ok_or_else(|| "missing required argument `note`".to_owned())?;
    let tags = canonical_tags(host.strings("tags")?)?;
    let mut references = host.strings("references")?;
    if let Some(reference) = references
        .iter()
        .find(|reference| reference.trim().is_empty())
    {
        return Err(format!("reference must not be empty: {reference:?}"));
    }
    references.extend(extract_reference_values(&body));
    references.sort();
    references.dedup();
    let supersedes_raw = host.strings("supersedes")?;
    let persona = host.string("persona")?;

    let mention_labels = relations::mention_labels(&body);
    let (by_id, note_mentions) = if persona.is_some() || !mention_labels.is_empty() {
        if !host.role_present(relations::RELATIONS_SCOPE_ID)? {
            return Err("Relations role is required to resolve persona or @mentions".to_owned());
        }
        let rel_facts = host.facts(relations::RELATIONS_SCOPE_ID);
        let reader = host.texts();
        let by = persona
            .as_deref()
            .map(|p| relations::resolve_person(&reader, &rel_facts, p))
            .transpose()?;
        let mentions = resolve_mentions(&reader, &rel_facts, &mention_labels)?;
        (by, mentions)
    } else {
        (None, Vec::new())
    };

    let goal = resolve_goal_id(host, &id)?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    let mut superseded_ids = Vec::with_capacity(supersedes_raw.len());
    if !supersedes_raw.is_empty() {
        let existing_notes = read::note_ids(&facts);
        for input in &supersedes_raw {
            let trimmed = input.trim();
            if trimmed.len() != 32 {
                return Err(format!(
                    "supersedes requires a full 32-char note id: '{trimmed}'"
                ));
            }
            let note_id =
                Id::from_hex(trimmed).ok_or_else(|| format!("invalid note id '{trimmed}'"))?;
            if !existing_notes.contains(&note_id) {
                return Err(format!(
                    "supersedes target is not an existing note: '{trimmed}'"
                ));
            }
            superseded_ids.push(note_id);
        }
        superseded_ids.sort_unstable();
        superseded_ids.dedup();
    }

    let now = host.now_tai()?;
    stage_kind_catalog(host)?;

    let body_handle = host.put::<UTF8String, _>(body)?;
    let mut note_rows: Vec<(Id, RawInline)> =
        Vec::with_capacity(5 + tags.len() + references.len() + superseded_ids.len());
    note_rows.push((metadata::tag.id(), id_raw(KIND_NOTE_ID)));
    note_rows.push((board::task.id(), id_raw(goal)));
    note_rows.push((board::note.id(), body_handle.raw));
    if let Some(by) = by_id {
        note_rows.push((board::by.id(), id_raw(by)));
    }
    for tag in &tags {
        let h = host.put::<UTF8String, _>(tag.clone())?;
        note_rows.push((board::tag.id(), h.raw));
    }
    for reference in &references {
        let h = host.put::<UTF8String, _>(reference.clone())?;
        note_rows.push((board::reference.id(), h.raw));
    }
    for pred in &superseded_ids {
        note_rows.push((metadata::supersedes.id(), id_raw(*pred)));
    }
    note_rows.push((metadata::created_at.id(), now.raw));

    let note_id = host.stage_intrinsic(DEFAULT_SCOPE_ID, &note_rows)?;
    stage_mentions(host, note_id, &note_mentions)?;
    Ok(format!("Added note {note_id:x} to goal {goal:x}\n"))
}

struct PriorityPlan {
    over: BTreeMap<Id, BTreeSet<Id>>,
}

fn priority_plan<P: TriblePattern>(
    space: &P,
    goal: Id,
    add: Option<Id>,
    remove: Option<Id>,
) -> PriorityPlan {
    let reading = read::priority_reading(space);
    let mut lowers: BTreeSet<Id> = reading
        .edges
        .iter()
        .filter(|(higher, lower)| *higher == goal && *lower != goal)
        .map(|(_, lower)| *lower)
        .collect();
    lowers.extend(add);
    if let Some(remove) = remove {
        lowers.remove(&remove);
    }
    PriorityPlan {
        over: lowers
            .into_iter()
            .map(|lower| {
                let current = reading.current.get(&lower).cloned().unwrap_or_default();
                (lower, current)
            })
            .collect(),
    }
}

/// Whether `to` is `from` or an ancestor of `from` along `board::parent` edges.
fn is_ancestor<P: TriblePattern>(space: &P, from: Id, to: Id) -> bool {
    if from == to {
        return true;
    }
    let mut visited = HashSet::from([from]);
    let mut pending = vec![from];
    while let Some(current) = pending.pop() {
        for parent in read::task_parents(space, current) {
            if parent == to {
                return true;
            }
            if visited.insert(parent) {
                pending.push(parent);
            }
        }
    }
    false
}

fn stage_priority(
    host: &Host,
    plan: PriorityPlan,
    goal: Id,
    at: IntervalValue,
    by: Option<Id>,
) -> Result<(), String> {
    let mut over = BTreeSet::new();
    for (lower, current) in plan.over {
        if current.is_empty() {
            let bottom_rows = [
                (metadata::tag.id(), id_raw(KIND_PRIORITY_ID)),
                (board::priority_of.id(), id_raw(lower)),
                (metadata::created_at.id(), at.raw),
            ];
            let snap = host.stage_intrinsic(DEFAULT_SCOPE_ID, &bottom_rows)?;
            if let Some(actor) = by {
                host.stage_rooted(DEFAULT_SCOPE_ID, snap, &[(board::by.id(), id_raw(actor))])?;
            }
            over.insert(snap);
        } else {
            over.extend(current);
        }
    }
    let mut rows = Vec::with_capacity(3 + over.len());
    rows.push((metadata::tag.id(), id_raw(KIND_PRIORITY_ID)));
    rows.push((board::priority_of.id(), id_raw(goal)));
    for pred in &over {
        rows.push((board::over.id(), id_raw(*pred)));
    }
    rows.push((metadata::created_at.id(), at.raw));
    let snapshot = host.stage_intrinsic(DEFAULT_SCOPE_ID, &rows)?;
    if let Some(actor) = by {
        host.stage_rooted(
            DEFAULT_SCOPE_ID,
            snapshot,
            &[(board::by.id(), id_raw(actor))],
        )?;
    }
    Ok(())
}

fn priority_inputs(host: &Host) -> Result<(Id, Id, Option<Id>), String> {
    host.only_arguments(&["higher", "over", "persona"])?;
    let higher_input = host
        .string("higher")?
        .ok_or_else(|| "missing required argument `higher`".to_owned())?;
    let lower_input = host
        .string("over")?
        .ok_or_else(|| "missing required argument `over`".to_owned())?;
    let persona = host.string("persona")?;

    // A replacement snapshot must see every selected foundation, including
    // the attribution source only when we actually resolve a persona.
    host.require_complete(DEFAULT_SCOPE_ID)?;
    let by_id = match persona.as_deref() {
        Some(p) => {
            if !host.role_present(relations::RELATIONS_SCOPE_ID)? {
                return Err("Relations role is required to resolve persona attribution".to_owned());
            }
            host.require_complete(relations::RELATIONS_SCOPE_ID)?;
            let rel_facts = host.facts(relations::RELATIONS_SCOPE_ID);
            Some(relations::resolve_person(&host.texts(), &rel_facts, p)?)
        }
        None => None,
    };

    let higher_id = resolve_goal_id(host, &higher_input)?;
    let lower_id = resolve_goal_id(host, &lower_input)?;
    Ok((higher_id, lower_id, by_id))
}

fn prioritize(host: &Host) -> Result<String, String> {
    let (higher_id, lower_id, by_id) = priority_inputs(host)?;
    if higher_id == lower_id {
        return Err("cannot prioritize a goal over itself".to_owned());
    }

    let facts = host.facts(DEFAULT_SCOPE_ID);
    let plan = priority_plan(&facts, higher_id, Some(lower_id), None);
    let edges = read::goal_priority_edges_after(&facts, higher_id, plan.over.keys().copied());
    let on_cycle = edges.iter().any(|&(from, to)| {
        from == higher_id && read::would_create_priority_cycle(&edges, higher_id, to)
    });
    if on_cycle {
        if is_ancestor(&facts, higher_id, lower_id) || is_ancestor(&facts, lower_id, higher_id) {
            return Err("children are implicitly prioritized over their parents".to_owned());
        }
        return Err("would create a priority cycle".to_owned());
    }

    let reader = host.texts();
    let higher_title =
        read::task_title(&reader, &facts, higher_id).map_err(|e| format!("{e:#}"))?;
    let lower_title = read::task_title(&reader, &facts, lower_id).map_err(|e| format!("{e:#}"))?;

    let now = host.now_tai()?;
    stage_kind_catalog(host)?;
    stage_priority(host, plan, higher_id, now, by_id)?;

    let h = if higher_title.is_empty() {
        "?"
    } else {
        &higher_title
    };
    let l = if lower_title.is_empty() {
        "?"
    } else {
        &lower_title
    };
    Ok(format!("{h} > {l}\n"))
}

fn deprioritize(host: &Host) -> Result<String, String> {
    let (higher_id, lower_id, by_id) = priority_inputs(host)?;
    let facts = host.facts(DEFAULT_SCOPE_ID);
    if !read::active_priority_edges(&facts).contains(&(higher_id, lower_id)) {
        return Err("no active priority relationship between these goals".to_owned());
    }

    let plan = priority_plan(&facts, higher_id, None, Some(lower_id));
    let reader = host.texts();
    let higher_title =
        read::task_title(&reader, &facts, higher_id).map_err(|e| format!("{e:#}"))?;
    let lower_title = read::task_title(&reader, &facts, lower_id).map_err(|e| format!("{e:#}"))?;

    let now = host.now_tai()?;
    stage_kind_catalog(host)?;
    stage_priority(host, plan, higher_id, now, by_id)?;

    let h = if higher_title.is_empty() {
        "?"
    } else {
        &higher_title
    };
    let l = if lower_title.is_empty() {
        "?"
    } else {
        &lower_title
    };
    Ok(format!("Removed: {h} > {l}\n"))
}

fn id_raw(id: Id) -> RawInline {
    let inline: triblespace::core::inline::Inline<GenId> = id.to_inline();
    inline.raw
}

fn fmt_ids(ids: &[Id]) -> String {
    ids.iter()
        .map(|id| format!("{id:x}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn event_actors<P: TriblePattern>(space: &P, event_id: Id) -> Vec<Id> {
    let mut actors: Vec<Id> =
        find!(by: Id, pattern!(space, [{ event_id @ board::by: ?by }])).collect();
    actors.sort();
    actors.dedup();
    actors
}

fn note_tags<P: TriblePattern>(
    reader: &impl BlobStoreGet,
    space: &P,
    note_id: Id,
) -> Result<Vec<String>, String> {
    let mut tags: Vec<String> =
        find!(tag: TextHandle, pattern!(space, [{ note_id @ board::tag: ?tag }]))
            .map(|tag| read::read_text(reader, tag).map_err(|e| format!("{e:#}")))
            .collect::<Result<_, _>>()?;
    tags.sort();
    tags.dedup();
    Ok(tags)
}

fn note_references<P: TriblePattern>(
    reader: &impl BlobStoreGet,
    space: &P,
    note_id: Id,
) -> Result<Vec<String>, String> {
    let mut references: Vec<String> = find!(
        handle: TextHandle,
        pattern!(space, [{ note_id @ board::reference: ?handle }])
    )
    .map(|handle| read::read_text(reader, handle).map_err(|e| format!("{e:#}")))
    .collect::<Result<_, _>>()?;
    references.sort();
    references.dedup();
    Ok(references)
}

fn note_supersedes<P: TriblePattern>(space: &P, note_id: Id) -> Vec<Id> {
    let mut predecessors: Vec<Id> = find!(
        predecessor: Id,
        pattern!(space, [{ note_id @ metadata::supersedes: ?predecessor }])
    )
    .collect();
    predecessors.sort();
    predecessors.dedup();
    predecessors
}

/// Format the lower bound of a TAI interval identically to `hifitime::Epoch` Display.
fn format_interval(interval: IntervalValue) -> Option<String> {
    let nanos = interval_key(interval)?;
    Some(format_tai_nanos(nanos))
}

fn format_tai_nanos(nanos: i128) -> String {
    const NS_PER_DAY: i128 = 86_400_000_000_000;
    const NS_PER_SEC: i128 = 1_000_000_000;
    let days_since_1900 = nanos.div_euclid(NS_PER_DAY);
    let rem_ns = nanos.rem_euclid(NS_PER_DAY);
    let unix_days = days_since_1900 - 25_567;
    let (year, month, day) = civil_from_unix_days(unix_days);
    let secs = (rem_ns / NS_PER_SEC) as u32;
    let sub_ns = (rem_ns % NS_PER_SEC) as u32;
    let hour = secs / 3600;
    let minute = (secs % 3600) / 60;
    let second = secs % 60;
    if sub_ns == 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02} TAI")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{sub_ns:09} TAI")
    }
}

fn civil_from_unix_days(z0: i128) -> (i128, u32, u32) {
    let z = z0 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i128 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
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

fn resolve_mentions<P: TriblePattern>(
    reader: &impl BlobStoreGet,
    rel_facts: &P,
    labels: &[String],
) -> Result<Vec<Id>, String> {
    let mut targets = BTreeSet::new();
    for label in labels {
        targets.extend(relations::mention_targets(reader, rel_facts, label)?);
    }
    Ok(targets.into_iter().collect())
}

fn stage_mentions(host: &Host, entity: Id, targets: &[Id]) -> Result<(), String> {
    if targets.is_empty() {
        return Ok(());
    }
    let rows: Vec<(Id, RawInline)> = targets
        .iter()
        .map(|&target| (board::mention.id(), id_raw(target)))
        .collect();
    host.stage_rooted(DEFAULT_SCOPE_ID, entity, &rows)
}

fn extract_references(text: &str) -> Vec<(String, String)> {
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
                refs.push((faculty.to_string(), hex));
            }
        }
        rest = &after[end + 1..];
    }
    refs.sort();
    refs.dedup();
    refs
}

fn extract_reference_values(text: &str) -> Vec<String> {
    extract_references(text)
        .into_iter()
        .map(|(faculty, hex)| format!("{faculty}:{hex}"))
        .collect()
}

/// Pure `TriblePattern` Relations resolution matching `faculties/src/relations.rs`
/// for `persona` attribution and `@mention` targets (both persons and groups).
mod relations {
    use std::collections::BTreeSet;

    use triblespace::core::id::Id;
    use triblespace::core::metadata;
    use triblespace::core::query::TriblePattern;
    use triblespace::core::repo::BlobStoreGet;
    use triblespace::macros::{attributes, find, id_hex, pattern};
    use triblespace::prelude::*;

    use crate::read;

    pub const RELATIONS_SCOPE_ID: Id = id_hex!("A36AB53B3F9B4D52AC6BD473C1F8C4F1");
    const KIND_PERSON_ID: Id = id_hex!("D8ADDE47121F4E7868017463EC860726");
    const KIND_PERSON_PROFILE: Id = id_hex!("BEFF639D71F2AF70BC01E0DBE99C0304");
    const KIND_PERSON_LIFECYCLE: Id = id_hex!("717DCED8539A871037AFFC7893F6FF9F");
    const KIND_GROUP: Id = id_hex!("2CEE877C6C996CE66B4572CE8863DF04");
    const KIND_GROUP_SNAPSHOT: Id = id_hex!("A42E379E89D2F3A52EEA7A40771B51BF");

    type TextHandle = Inline<inlineencodings::Handle<blobencodings::UTF8String>>;

    mod profile {
        use super::*;
        attributes! {
            "6BB0306AA13B62F7E5490AEB255430E3" unsafe as of: inlineencodings::GenId;
            "8663728605F1212E3B454D0E7F09FB76" unsafe as alias: inlineencodings::Handle<blobencodings::UTF8String>;
        }
    }

    mod lifecycle {
        use super::*;
        attributes! {
            "36E4966DA6704AA84C44A3E4E8DEB70F" unsafe as of: inlineencodings::GenId;
            "639BD621C86B6B6C39F08D6E97026988" unsafe as retired: inlineencodings::Boolean;
        }
    }

    mod group {
        use super::*;
        attributes! {
            "D944552B560826095BCEAFDAACE6DF66" unsafe as snapshot_of: inlineencodings::GenId;
        }
    }

    enum Head {
        Missing,
        Unique(Id),
        Forked(Vec<Id>),
    }

    impl Head {
        fn into_vec(self) -> Vec<Id> {
            match self {
                Self::Missing => Vec::new(),
                Self::Unique(id) => vec![id],
                Self::Forked(ids) => ids,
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

    pub fn lookup_key(value: &str) -> String {
        value.trim().to_ascii_lowercase()
    }

    pub fn mention_labels(text: &str) -> Vec<String> {
        let mut labels: Vec<String> = Vec::new();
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
            if !label.is_empty()
                && !labels
                    .iter()
                    .any(|seen| lookup_key(seen) == lookup_key(label))
            {
                labels.push(label.to_owned());
            }
        }
        labels
    }

    fn person_anchors<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
        find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: &KIND_PERSON_ID }])).collect()
    }

    fn group_anchors<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
        find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: &KIND_GROUP }])).collect()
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
        let (_, retired) = find!(
            (person: Id, retired: bool),
            pattern!(facts, [{ id @
                metadata::tag: &KIND_PERSON_LIFECYCLE,
                lifecycle::of: ?person,
                lifecycle::retired: ?retired,
            }])
        )
        .min_by(|l, r| l.cmp(r))
        .ok_or_else(|| format!("Relations entity {id:x} has no decodable lifecycle projection"))?;
        Ok(retired)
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
        let superseded: BTreeSet<Id> = find!(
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

    fn group_name<P: TriblePattern>(facts: &P, id: Id) -> Result<TextHandle, String> {
        let (_, name) = find!(
            (group: Id, name: TextHandle),
            pattern!(facts, [{ id @
                metadata::tag: &KIND_GROUP_SNAPSHOT,
                group::snapshot_of: ?group,
                metadata::name: ?name,
            }])
        )
        .min_by(|(lg, ln), (rg, rn)| lg.cmp(rg).then_with(|| ln.raw.cmp(&rn.raw)))
        .ok_or_else(|| format!("Relations entity {id:x} has no decodable group projection"))?;
        Ok(name)
    }

    fn load_text(reader: &impl BlobStoreGet, handle: TextHandle) -> Result<String, String> {
        read::read_text(reader, handle).map_err(|e| format!("{e:#}"))
    }

    fn profile_matches(
        reader: &impl BlobStoreGet,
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

    fn retired_verdict<P: TriblePattern>(
        facts: &P,
        person: Id,
        state: &Head,
    ) -> Result<Option<bool>, String> {
        match state {
            Head::Unique(id) => Ok(Some(lifecycle_retired(facts, *id)?)),
            Head::Forked(heads) => {
                let values: BTreeSet<bool> = heads
                    .iter()
                    .map(|id| lifecycle_retired(facts, *id))
                    .collect::<Result<_, _>>()?;
                Ok(match values.len() {
                    1 => values.into_iter().next(),
                    _ => None,
                })
            }
            Head::Missing => Err(format!("person {person:x} has no lifecycle snapshot")),
        }
    }

    pub fn resolve_person<P: TriblePattern>(
        reader: &impl BlobStoreGet,
        facts: &P,
        input: &str,
    ) -> Result<Id, String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err("invalid persona selector: empty selector".to_owned());
        }
        let anchors = person_anchors(facts);
        let normalized = trimmed.to_ascii_lowercase();
        let (exact_id, id_matches) = id_candidates(&normalized, &anchors);
        if exact_id && id_matches.is_empty() {
            return Err(format!("persona '{input}' not found"));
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
                    Head::Missing => {
                        return Err(format!("person {person:x} has no profile snapshot"));
                    }
                };
            if !id_matches.contains(&person) && (exact_id || !label_matches) {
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

        if !forked.is_empty() {
            return Err(format!(
                "persona '{input}' matches forked Relations state: {}",
                crate::fmt_ids(&forked.into_iter().collect::<Vec<_>>())
            ));
        }
        let settled: Vec<Id> = settled.into_iter().collect();
        match settled.as_slice() {
            [] if !retired.is_empty() => Err(format!(
                "the only match for persona '{input}' is retired: {}",
                crate::fmt_ids(&retired.into_iter().collect::<Vec<_>>())
            )),
            [] => Err(format!("persona '{input}' not found")),
            [one] => Ok(*one),
            many => Err(format!(
                "persona '{input}' is ambiguous: {}",
                crate::fmt_ids(many)
            )),
        }
    }

    pub fn mention_targets<P: TriblePattern>(
        reader: &impl BlobStoreGet,
        facts: &P,
        label: &str,
    ) -> Result<BTreeSet<Id>, String> {
        let key = lookup_key(label);
        let mut targets = BTreeSet::new();
        if key.is_empty() {
            return Ok(targets);
        }
        for person in person_anchors(facts) {
            let profiles = profile_head(facts, person).into_vec();
            let mut matched = false;
            for head in profiles {
                let Ok((name, aliases)) = profile_label_and_aliases(facts, head) else {
                    continue;
                };
                if profile_matches(reader, name, &aliases, &key)? {
                    matched = true;
                    break;
                }
            }
            if !matched {
                continue;
            }
            let retired = match lifecycle_head(facts, person) {
                Head::Missing => false,
                head => head
                    .into_vec()
                    .into_iter()
                    .all(|id| lifecycle_retired(facts, id).unwrap_or(false)),
            };
            if !retired {
                targets.insert(person);
            }
        }
        for group_id in group_anchors(facts) {
            let heads = group_head(facts, group_id).into_vec();
            for head in heads {
                let Ok(name) = group_name(facts, head) else {
                    continue;
                };
                if lookup_key(&load_text(reader, name)?) == key {
                    targets.insert(group_id);
                    break;
                }
            }
        }
        Ok(targets)
    }
}
