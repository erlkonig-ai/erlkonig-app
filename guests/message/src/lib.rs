//! Message tools (`message_send`, `message_list`, `message_ack`, `message_ack_all`)
//! as a native Rust guest — all 4 Message MCP tools.
//!
//! Uses the same open-world TribleSpace patterns, frozen group-snapshot delivery,
//! settled Relations identity equivalence, and graceful missing/undecodable blob
//! rendering (`OP_TRY_GET_BLOB`) as hosted `faculties::message`.

use std::collections::HashSet;
use std::fmt::Write as _;

use erlkonig_guest::{Host, HostTexts};
use triblespace::core::id::Id;
use triblespace::core::inline::RawInline;
use triblespace::core::metadata;
use triblespace::core::query::intersectionconstraint::{and, IntersectionConstraint};
use triblespace::core::query::sortedsliceconstraint::SortedSlice;
use triblespace::core::query::{Constraint, ContainsConstraint, TriblePattern, Variable};
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{exists, find, pattern};
use triblespace::prelude::{
    blobencodings::UTF8String,
    inlineencodings::{self, Handle, NsTAIInterval},
    temp, Inline, IntoInline,
};

#[allow(dead_code)]
#[path = "../../../../faculties/src/schemas/message.rs"]
mod message_schema;

use message_schema::{
    local, DEFAULT_SCOPE_ID as MESSAGE_SCOPE_ID, GROUP_SNAPSHOT_BASIS_WITNESSED, KIND_MESSAGE_ID,
    KIND_READ_ID,
};

type TextHandle = Inline<Handle<UTF8String>>;
type IntervalValue = Inline<NsTAIInterval>;

erlkonig_guest::export_faculty! {
    "erlkonig_message_send" => send,
    "erlkonig_message_list" => list,
    "erlkonig_message_ack" => ack,
    "erlkonig_message_ack_all" => ack_all,
}

fn id_raw(id: Id) -> RawInline {
    let inline: Inline<inlineencodings::GenId> = id.to_inline();
    inline.raw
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

fn fmt_id(id: Id) -> String {
    format!("{id:x}")
}

fn fmt_ids(ids: &[Id]) -> String {
    ids.iter().map(|id| fmt_id(*id)).collect::<Vec<_>>().join(", ")
}

fn sorted_ids(values: impl IntoIterator<Item = Id>) -> Vec<Id> {
    let mut values: Vec<Id> = values.into_iter().collect();
    values.sort_unstable();
    values.dedup();
    values
}

fn nonempty<'a>(value: &'a str, name: &str) -> Result<&'a str, String> {
    if value.trim().is_empty() {
        return Err(format!("{name} must not be empty"));
    }
    Ok(value)
}

fn interval_key(interval: IntervalValue) -> i128 {
    let (lower, _): (i128, i128) = interval
        .try_from_inline()
        .expect("stored Message timestamp is a valid interval");
    lower
}

fn format_age(now_key: i128, past_key: i128) -> String {
    let seconds = (now_key.saturating_sub(past_key) / 1_000_000_000).max(0);
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h", seconds / 3_600)
    } else {
        format!("{}d", seconds / 86_400)
    }
}

fn truncate_single_line(text: &str, max: usize) -> String {
    let mut output = String::with_capacity(max);
    for character in text.chars() {
        if output.len() >= max {
            output.push_str("...");
            break;
        }
        if matches!(character, '\n' | '\r') {
            output.push(' ');
        } else {
            output.push(character);
        }
    }
    output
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
// MCP tool entrypoints
// ---------------------------------------------------------------------------

fn send(host: &Host) -> Result<String, String> {
    host.only_arguments(&["from", "to", "text"])?;
    let from = host
        .string("from")?
        .ok_or_else(|| "missing required argument `from`".to_owned())?;
    let to = host
        .string("to")?
        .ok_or_else(|| "missing required argument `to`".to_owned())?;
    let text = host
        .string("text")?
        .ok_or_else(|| "missing required argument `text`".to_owned())?;
    if from.trim().is_empty() {
        return Err("message sender is empty".to_owned());
    }
    if to.trim().is_empty() {
        return Err("message recipient is empty".to_owned());
    }
    if text.trim().is_empty() {
        return Err("message text is empty".to_owned());
    }
    if !host.role_present(relations::RELATIONS_SCOPE_ID)? {
        return Err("Relations role is required to resolve sender and recipient".to_owned());
    }
    if !host.role_present(MESSAGE_SCOPE_ID)? {
        return Err("Message role is not present in this workspace".to_owned());
    }

    // Sending names no message, so it reads Relations only and never queries
    // Message facts (matching hosted `MessageRead::Skip`).
    let rel_facts = host.facts(relations::RELATIONS_SCOPE_ID);
    let texts = host.texts();
    let from_id = relations::resolve_person(&texts, &rel_facts, &from)?
        .require_unique("active person", &from)?;
    let recipient = resolve_recipient(&texts, &rel_facts, &to)?.require_unique(&to)?;

    let now = host.now_tai()?;
    let body_handle = host.put::<UTF8String, _>(text.clone())?;

    let mut rows = vec![
        (metadata::tag.id(), id_raw(KIND_MESSAGE_ID)),
        (local::from.id(), id_raw(from_id)),
        (local::to.id(), id_raw(recipient.anchor())),
        (local::body.id(), body_handle.raw),
        (metadata::created_at.id(), now.raw),
    ];
    if let Some(snapshot) = recipient.group_snapshot() {
        rows.push((local::group_snapshot.id(), id_raw(snapshot)));
    }
    if let Some(basis) = recipient.group_snapshot_basis() {
        rows.push((local::group_snapshot_basis.id(), id_raw(basis)));
    }
    let id = host.stage_intrinsic(MESSAGE_SCOPE_ID, &rows)?;

    Ok(format!(
        "[{id:x}] {from_id:x} -> {:x}: {}\n",
        recipient.anchor(),
        truncate_single_line(&text, 120),
    ))
}

fn list(host: &Host) -> Result<String, String> {
    host.only_arguments(&["reader", "unread", "limit"])?;
    let reader_arg = host
        .string("reader")?
        .ok_or_else(|| "missing required argument `reader`".to_owned())?;
    nonempty(&reader_arg, "reader")?;
    let unread = host.flag("unread")?.unwrap_or(false);
    let limit = match host.integer("limit")? {
        None => 20usize,
        Some(n) if n < 0 => return Err("limit must be non-negative".to_owned()),
        Some(n) => usize::try_from(n).map_err(|_| "limit out of range".to_owned())?,
    };
    if !host.role_present(relations::RELATIONS_SCOPE_ID)? {
        return Err("Relations role is required to resolve reader".to_owned());
    }
    if !host.role_present(MESSAGE_SCOPE_ID)? {
        return Err("Message role is not present in this workspace".to_owned());
    }

    let rel_facts = host.facts(relations::RELATIONS_SCOPE_ID);
    let msg_facts = host.facts(MESSAGE_SCOPE_ID);
    let texts = host.texts();

    let reader_id = relations::resolve_person(&texts, &rel_facts, &reader_arg)?
        .require_unique("active person", &reader_arg)?;
    let identities = relations::IdentityComponents::from_facts(&rel_facts)?;
    let mine = settled_identity(&identities, reader_id);

    let already_read = read_ids_by(&msg_facts, &mine);
    let sent = sent_ids_matching(&msg_facts, &mine, None);
    let my_snapshots = member_snapshots(&rel_facts, &mine);

    let mut ranked: Vec<(bool, Id, IntervalValue, Option<Id>)> = Vec::new();
    for (id, created_at) in find!(
        (id: Id, created_at: IntervalValue),
        temp!((to), and!(
            SortedSlice::new_unchecked(&mine).has(to),
            pattern!(&msg_facts, [{ ?id @
                metadata::tag: &KIND_MESSAGE_ID,
                local::to: ?to,
                metadata::created_at: ?created_at,
            }])
        ))
    ) {
        if !unread || !already_read.contains(&id) {
            ranked.push((true, id, created_at, None));
        }
    }
    if !my_snapshots.is_empty() {
        for (id, created_at, snapshot) in find!(
            (id: Id, created_at: IntervalValue, snapshot: Id),
            and!(
                SortedSlice::new_unchecked(&my_snapshots).has(snapshot),
                pattern!(&msg_facts, [{ ?id @
                    metadata::tag: &KIND_MESSAGE_ID,
                    local::group_snapshot: ?snapshot,
                    metadata::created_at: ?created_at,
                }])
            )
        ) {
            if !sent.contains(&id) && (!unread || !already_read.contains(&id)) {
                ranked.push((true, id, created_at, Some(snapshot)));
            }
        }
    }
    if !unread {
        for (id, created_at) in find!(
            (id: Id, created_at: IntervalValue),
            temp!((from), and!(
                SortedSlice::new_unchecked(&mine).has(from),
                pattern!(&msg_facts, [{ ?id @
                    metadata::tag: &KIND_MESSAGE_ID,
                    local::from: ?from,
                    metadata::created_at: ?created_at,
                }])
            ))
        ) {
            ranked.push((false, id, created_at, None));
        }
    }
    ranked.sort_by(|left, right| {
        interval_key(right.2)
            .cmp(&interval_key(left.2))
            .then_with(|| left.1.cmp(&right.1))
    });

    let observed_at = host.now_tai()?;
    let now_key = interval_key(observed_at);
    let mut seen_ids = HashSet::new();
    let mut out = String::new();
    let mut count = 0usize;
    let mut truncated = false;

    for (incoming, id, created_at, delivered_through) in ranked {
        // A direct candidate with a snapshot can only qualify through
        // the group or outbox arm. Check after ranking to bound lookups.
        if incoming && delivered_through.is_none() && delivery_snapshot(&msg_facts, id).is_some() {
            continue;
        }
        if !seen_ids.insert(id) {
            continue;
        }
        let read = already_read.contains(&id);
        if unread && !(incoming && !read) {
            continue;
        }
        let Some((from, to, body)) = find!(
            (from: Id, to: Id, body: TextHandle),
            pattern!(&msg_facts, [{ id @
                metadata::tag: &KIND_MESSAGE_ID,
                local::from: ?from,
                local::to: ?to,
                local::body: ?body,
                metadata::created_at: &created_at,
            }])
        )
        .find(|(from, to, _)| {
            (!sent.contains(&id) || mine.binary_search(from).is_ok())
                && (!incoming || delivered_through.is_some() || mine.binary_search(to).is_ok())
        }) else {
            seen_ids.remove(&id);
            continue;
        };
        if limit > 0 && count >= limit {
            truncated = true;
            break;
        }
        let delivered_through = if incoming {
            delivered_through
        } else {
            delivery_snapshot(&msg_facts, id)
        };
        let from_label = person_label(&texts, &rel_facts, from)?;
        let to_label = recipient_label(&texts, &rel_facts, id, to, delivered_through)?;
        let status = if incoming {
            if read {
                "read".to_owned()
            } else {
                "unread".to_owned()
            }
        } else if delivered_through.is_none()
            && read_by(&msg_facts, id, &settled_identity(&identities, to))
        {
            format!("read-by:{to_label}")
        } else {
            "sent".to_owned()
        };
        let body_text = observe_text(&texts, body)
            .map_err(|e| format!("read body of Message {id:x}: {e}"))?;
        let rendered_body = render_list_body(&body_text);
        let _ = writeln!(
            out,
            "[{id:x}] {} {from_label} -> {to_label} ({status}) {rendered_body}",
            format_age(now_key, interval_key(created_at)),
        );
        count += 1;
    }

    if count == 0 {
        Ok("No messages.\n".to_owned())
    } else {
        if truncated {
            let _ = writeln!(
                out,
                "(showing newest {count} matching message(s); more exist — pass a larger limit or limit=0 for all)",
            );
        }
        Ok(out)
    }
}

fn ack(host: &Host) -> Result<String, String> {
    host.only_arguments(&["id", "by"])?;
    let id_arg = host
        .string("id")?
        .ok_or_else(|| "missing required argument `id`".to_owned())?;
    let by_arg = host
        .string("by")?
        .ok_or_else(|| "missing required argument `by`".to_owned())?;
    nonempty(&id_arg, "id")?;
    nonempty(&by_arg, "by")?;
    if !host.role_present(relations::RELATIONS_SCOPE_ID)? {
        return Err("Relations role is required to resolve reader".to_owned());
    }
    if !host.role_present(MESSAGE_SCOPE_ID)? {
        return Err("Message role is not present in this workspace".to_owned());
    }

    let rel_facts = host.facts(relations::RELATIONS_SCOPE_ID);
    let msg_facts = host.facts(MESSAGE_SCOPE_ID);
    let texts = host.texts();

    let reader_id = relations::resolve_person(&texts, &rel_facts, &by_arg)?
        .require_unique("active person", &by_arg)?;
    let identities = relations::IdentityComponents::from_facts(&rel_facts)?;
    let mine = settled_identity(&identities, reader_id);

    let delivered = inbox_matching(&msg_facts, &rel_facts, &mine, Id::from_hex(id_arg.trim()));
    let message_id = resolve_id_prefix(&id_arg, delivered.iter().map(|e| e.0))?;
    if !delivered.iter().any(|e| e.0 == message_id) {
        return Err(format!(
            "message {} is not in {}'s inbox",
            fmt_id(message_id),
            fmt_id(reader_id)
        ));
    }

    let already_read = read_by(&msg_facts, message_id, &mine);
    if !already_read {
        let now = host.now_tai()?;
        stage_read(host, message_id, reader_id, now)?;
    }

    if already_read {
        Ok(format!(
            "Message {message_id:x} was already read by {reader_id:x}.\n"
        ))
    } else {
        Ok(format!("Marked {message_id:x} as read by {reader_id:x}.\n"))
    }
}

fn ack_all(host: &Host) -> Result<String, String> {
    host.only_arguments(&["by", "from"])?;
    let by_arg = host
        .string("by")?
        .ok_or_else(|| "missing required argument `by`".to_owned())?;
    nonempty(&by_arg, "by")?;
    let from_arg = host.string("from")?;
    if let Some(ref f) = from_arg {
        nonempty(f, "from")?;
    }
    if !host.role_present(relations::RELATIONS_SCOPE_ID)? {
        return Err("Relations role is required to resolve reader".to_owned());
    }
    if !host.role_present(MESSAGE_SCOPE_ID)? {
        return Err("Message role is not present in this workspace".to_owned());
    }

    let rel_facts = host.facts(relations::RELATIONS_SCOPE_ID);
    let msg_facts = host.facts(MESSAGE_SCOPE_ID);
    let texts = host.texts();

    let reader_id = relations::resolve_person(&texts, &rel_facts, &by_arg)?
        .require_unique("active person", &by_arg)?;
    let from_id = from_arg
        .as_deref()
        .map(|sel| {
            relations::resolve_person(&texts, &rel_facts, sel)?
                .require_unique("active person", sel)
        })
        .transpose()?;

    let identities = relations::IdentityComponents::from_facts(&rel_facts)?;
    let mine = settled_identity(&identities, reader_id);
    let senders = from_id.map(|sender| settled_identity(&identities, sender));
    let observed_at = host.now_tai()?;
    let already_read = read_ids_by(&msg_facts, &mine);

    let mut message_ids = Vec::new();
    for id in envelopes_from(
        inbox_matching(&msg_facts, &rel_facts, &mine, None),
        senders.as_deref(),
    ) {
        if already_read.contains(&id) {
            continue;
        }
        stage_read(host, id, reader_id, observed_at)?;
        message_ids.push(id);
    }

    if message_ids.is_empty() {
        Ok(format!("No unread messages for {reader_id:x}.\n"))
    } else {
        Ok(format!(
            "Marked {} message(s) as read by {reader_id:x}.\n",
            message_ids.len()
        ))
    }
}

fn stage_read(host: &Host, message: Id, reader: Id, observed_at: IntervalValue) -> Result<(), String> {
    let read_id = host.stage_intrinsic(
        MESSAGE_SCOPE_ID,
        &[
            (metadata::tag.id(), id_raw(KIND_READ_ID)),
            (local::about_message.id(), id_raw(message)),
            (local::reader.id(), id_raw(reader)),
        ],
    )?;
    host.stage_rooted(
        MESSAGE_SCOPE_ID,
        read_id,
        &[(local::read_at.id(), observed_at.raw)],
    )
}

// ---------------------------------------------------------------------------
// Message domain queries & text observation
// ---------------------------------------------------------------------------

enum MessageText {
    Text(String),
    Unavailable(TextHandle),
    Undecodable(TextHandle),
}

fn render_list_body(body: &MessageText) -> String {
    match body {
        MessageText::Text(text) => text.replace('\r', "").replace('\n', "\\n"),
        MessageText::Unavailable(handle) => {
            format!("[text not here yet: blake3:{}]", hex_encode(&handle.raw))
        }
        MessageText::Undecodable(handle) => {
            format!("[text is not UTF-8: blake3:{}]", hex_encode(&handle.raw))
        }
    }
}

fn observe_text(texts: &HostTexts<'_>, handle: TextHandle) -> Result<MessageText, String> {
    let Some(bytes) = texts
        .try_get_raw(handle.raw)
        .map_err(|e| format!("acquire Message text blake3:{}: {e}", hex_encode(&handle.raw)))?
    else {
        return Ok(MessageText::Unavailable(handle));
    };
    Ok(match std::str::from_utf8(bytes.as_ref()) {
        Ok(text) => MessageText::Text(text.to_owned()),
        Err(_) => MessageText::Undecodable(handle),
    })
}

fn person_label<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    person: Id,
) -> Result<String, String> {
    if matches!(relations::profile_head(facts, person), relations::Head::Missing) {
        return Ok(format!("{person:x} [profile unavailable]"));
    }
    let label = relations::current_profile_label(facts, person)?;
    let Some(bytes) = texts
        .try_get_raw(label.raw)
        .map_err(|e| format!("acquire Message person label: {e}"))?
    else {
        return Ok(format!("{person:x} [label unavailable]"));
    };
    Ok(match std::str::from_utf8(bytes.as_ref()) {
        Ok(label) => label.to_owned(),
        Err(_) => format!("{person:x} [label undecodable]"),
    })
}

fn recipient_label<P: TriblePattern>(
    texts: &HostTexts<'_>,
    facts: &P,
    message: Id,
    to: Id,
    delivered_through: Option<Id>,
) -> Result<String, String> {
    match delivered_through {
        None => person_label(texts, facts, to),
        Some(snapshot_id) => {
            let name_handle = relations::group_snapshot_name(facts, snapshot_id)?;
            let name = observe_text(texts, name_handle).map_err(|e| {
                format!(
                    "read name of group snapshot {snapshot_id:x} for Message {message:x}: {e}"
                )
            })?;
            Ok(match name {
                MessageText::Text(name) => name,
                MessageText::Unavailable(_) => {
                    format!("{snapshot_id:x} [group name unavailable]")
                }
                MessageText::Undecodable(_) => {
                    format!("{snapshot_id:x} [group name undecodable]")
                }
            })
        }
    }
}

type Envelope = (Id, Id, Id, TextHandle, IntervalValue, Option<Id>);

fn settled_identity(identities: &relations::IdentityComponents, person: Id) -> Vec<Id> {
    identities
        .component(person)
        .map(|component| component.into_iter().collect())
        .unwrap_or_else(|_| vec![person])
}

fn select_id(
    id: Variable<inlineencodings::GenId>,
    exact: Option<Id>,
) -> impl for<'a> Constraint<'a> {
    IntersectionConstraint::new(
        exact
            .into_iter()
            .map(|value| id.is(value.to_inline()))
            .collect(),
    )
}

fn sent_ids_matching<M: TriblePattern>(
    message_facts: &M,
    mine: &[Id],
    exact: Option<Id>,
) -> HashSet<Id> {
    find!(
        id: Id,
        temp!((from), and!(
            select_id(id, exact),
            SortedSlice::new_unchecked(mine).has(from),
            pattern!(message_facts, [{ ?id @
                metadata::tag: &KIND_MESSAGE_ID,
                local::from: ?from,
            }])
        ))
    )
    .collect()
}

fn member_snapshots<R: TriblePattern>(relation_facts: &R, mine: &[Id]) -> Vec<Id> {
    let mut snapshots: Vec<Id> = find!(
        snapshot: Id,
        temp!((member), and!(
            SortedSlice::new_unchecked(mine).has(member),
            pattern!(relation_facts, [{ ?snapshot @ relations::group::member: ?member }])
        ))
    )
    .collect();
    snapshots.sort_unstable();
    snapshots.dedup();
    snapshots
}

fn inbox_matching<M: TriblePattern, R: TriblePattern>(
    message_facts: &M,
    relation_facts: &R,
    mine: &[Id],
    exact: Option<Id>,
) -> Vec<Envelope> {
    let sent = sent_ids_matching(message_facts, mine, exact);
    let direct = find!(
        (id: Id, from: Id, to: Id, body: TextHandle, created_at: IntervalValue),
        and!(
            select_id(id, exact),
            SortedSlice::new_unchecked(mine).has(to),
            pattern!(message_facts, [{ ?id @
                metadata::tag: &KIND_MESSAGE_ID,
                local::from: ?from,
                local::to: ?to,
                local::body: ?body,
                metadata::created_at: ?created_at,
            }])
        )
    )
    // A snapshot fixes the audience even with an extra to fact. For a
    // self-addressed envelope keep only the reader's sender witnesses.
    .filter(|(id, from, ..)| {
        (!sent.contains(id) || mine.binary_search(from).is_ok())
            && delivery_snapshot(message_facts, *id).is_none()
    })
    .map(|(id, from, to, body, created_at)| (id, from, to, body, created_at, None));

    let my_snapshots = member_snapshots(relation_facts, mine);
    let delivered: Vec<Envelope> = if my_snapshots.is_empty() {
        Vec::new()
    } else {
        find!(
            (
                id: Id,
                from: Id,
                to: Id,
                body: TextHandle,
                created_at: IntervalValue,
                snapshot: Id
            ),
            and!(
                select_id(id, exact),
                SortedSlice::new_unchecked(&my_snapshots).has(snapshot),
                pattern!(message_facts, [{ ?id @
                    metadata::tag: &KIND_MESSAGE_ID,
                    local::from: ?from,
                    local::to: ?to,
                    local::body: ?body,
                    metadata::created_at: ?created_at,
                    local::group_snapshot: ?snapshot,
                }])
            )
        )
        .filter(|(id, ..)| !sent.contains(id))
        .map(|(id, from, to, body, created_at, snapshot)| {
            (id, from, to, body, created_at, Some(snapshot))
        })
        .collect()
    };
    direct.chain(delivered).collect()
}

fn delivery_snapshot<M: TriblePattern>(message_facts: &M, message: Id) -> Option<Id> {
    find!(
        snapshot: Id,
        pattern!(message_facts, [{ message @ local::group_snapshot: ?snapshot }])
    )
    .next()
}

fn envelopes_from(envelopes: Vec<Envelope>, senders: Option<&[Id]>) -> Vec<Id> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (id, sender, ..) in envelopes {
        if senders.map_or(true, |s| s.binary_search(&sender).is_ok()) && seen.insert(id) {
            out.push(id);
        }
    }
    out
}

fn read_ids_by<M: TriblePattern>(message_facts: &M, readers: &[Id]) -> HashSet<Id> {
    find!(
        message: Id,
        temp!((reader), and!(
            SortedSlice::new_unchecked(readers).has(reader),
            pattern!(message_facts, [{ _?marker @
                metadata::tag: &KIND_READ_ID,
                local::about_message: ?message,
                local::reader: ?reader,
            }])
        ))
    )
    .collect()
}

fn read_by<M: TriblePattern>(message_facts: &M, message: Id, readers: &[Id]) -> bool {
    exists!(
        (reader: Id),
        and!(
            SortedSlice::new_unchecked(readers).has(reader),
            pattern!(message_facts, [{ _?marker @
                metadata::tag: &KIND_READ_ID,
                local::about_message: &message,
                local::reader: ?reader,
            }])
        )
    )
}

// ---------------------------------------------------------------------------
// Recipient resolution (matching faculties/src/message.rs)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
enum Recipient {
    Person(Id),
    Group { anchor: Id, snapshot: Id, basis: Id },
}

impl Recipient {
    fn anchor(&self) -> Id {
        match self {
            Self::Person(id) => *id,
            Self::Group { anchor, .. } => *anchor,
        }
    }

    fn group_snapshot(&self) -> Option<Id> {
        match self {
            Self::Person(_) => None,
            Self::Group { snapshot, .. } => Some(*snapshot),
        }
    }

    fn group_snapshot_basis(&self) -> Option<Id> {
        match self {
            Self::Person(_) => None,
            Self::Group { basis, .. } => Some(*basis),
        }
    }
}

enum RecipientOutcome {
    Missing,
    Unique(Recipient),
    Ambiguous(Vec<Id>),
    Forked { people: Vec<Id>, groups: Vec<Id> },
    Invalid(String),
}

impl RecipientOutcome {
    fn require_unique(self, input: &str) -> Result<Recipient, String> {
        match self {
            Self::Unique(recipient) => Ok(recipient),
            Self::Missing => Err(format!("no person or group matches '{input}'")),
            Self::Ambiguous(ids) => Err(format!(
                "multiple recipients match '{input}': {}",
                fmt_ids(&ids)
            )),
            Self::Forked { people, groups } => {
                let mut blockers = Vec::new();
                if !people.is_empty() {
                    blockers.push(format!(
                        "person {} (reconcile with `relations reconcile`)",
                        fmt_ids(&people)
                    ));
                }
                if !groups.is_empty() {
                    blockers.push(format!(
                        "group {} (reconcile with `relations group reconcile`)",
                        fmt_ids(&groups)
                    ));
                }
                Err(format!(
                    "cannot resolve recipient '{input}': unreconciled state on {}",
                    blockers.join("; ")
                ))
            }
            Self::Invalid(reason) => Err(format!("invalid recipient selector '{input}': {reason}")),
        }
    }
}

fn blocking_ids(outcome: &relations::SelectorOutcome) -> Vec<Id> {
    match outcome {
        relations::SelectorOutcome::Forked { forked, .. } => forked.clone(),
        _ => Vec::new(),
    }
}

fn resolve_recipient<Store, P>(
    reader: &Store,
    facts: &P,
    input: &str,
) -> Result<RecipientOutcome, String>
where
    Store: BlobStoreGet + ?Sized,
    P: TriblePattern,
{
    let person = relations::resolve_person(reader, facts, input)?;
    let group = relations::resolve_group(reader, facts, input)?;

    let forked_people = blocking_ids(&person);
    let forked_groups = blocking_ids(&group);
    if !forked_people.is_empty() || !forked_groups.is_empty() {
        return Ok(RecipientOutcome::Forked {
            people: forked_people,
            groups: forked_groups,
        });
    }

    if let relations::SelectorOutcome::Unique(group_id) = group {
        match &person {
            relations::SelectorOutcome::Unique(person_id) => {
                return Ok(RecipientOutcome::Ambiguous(sorted_ids([
                    *person_id, group_id,
                ])));
            }
            relations::SelectorOutcome::Ambiguous(person_ids) => {
                let mut candidates = person_ids.clone();
                candidates.push(group_id);
                return Ok(RecipientOutcome::Ambiguous(sorted_ids(candidates)));
            }
            relations::SelectorOutcome::Missing | relations::SelectorOutcome::Invalid(_) => {}
            relations::SelectorOutcome::Forked { .. } => unreachable!("handled above"),
        }
        let snapshot = relations::current_group_id(facts, group_id)?;
        return Ok(RecipientOutcome::Unique(Recipient::Group {
            anchor: group_id,
            snapshot,
            basis: GROUP_SNAPSHOT_BASIS_WITNESSED,
        }));
    }

    if matches!(group, relations::SelectorOutcome::Ambiguous(_)) {
        let mut candidates = group.candidates();
        candidates.extend(person.candidates());
        return Ok(RecipientOutcome::Ambiguous(sorted_ids(candidates)));
    }

    match person {
        relations::SelectorOutcome::Unique(id) => Ok(RecipientOutcome::Unique(Recipient::Person(id))),
        relations::SelectorOutcome::Ambiguous(ids) => Ok(RecipientOutcome::Ambiguous(ids)),
        relations::SelectorOutcome::Missing => match group {
            relations::SelectorOutcome::Missing => Ok(RecipientOutcome::Missing),
            relations::SelectorOutcome::Invalid(reason) => Ok(RecipientOutcome::Invalid(reason)),
            relations::SelectorOutcome::Ambiguous(_)
            | relations::SelectorOutcome::Forked { .. }
            | relations::SelectorOutcome::Unique(_) => unreachable!("handled above"),
        },
        relations::SelectorOutcome::Invalid(reason) => match group {
            relations::SelectorOutcome::Missing | relations::SelectorOutcome::Invalid(_) => {
                Ok(RecipientOutcome::Invalid(reason))
            }
            relations::SelectorOutcome::Ambiguous(_)
            | relations::SelectorOutcome::Forked { .. }
            | relations::SelectorOutcome::Unique(_) => unreachable!("handled above"),
        },
        relations::SelectorOutcome::Forked { .. } => unreachable!("handled above"),
    }
}

// ---------------------------------------------------------------------------
// Relations queries (matching faculties/src/relations.rs)
// ---------------------------------------------------------------------------

mod relations {
    use super::{fmt_ids, hex_encode, sorted_ids, TextHandle};
    use anybytes::View;
    use std::collections::{BTreeSet, HashMap};
    use triblespace::core::id::Id;
    use triblespace::core::metadata;
    use triblespace::core::query::TriblePattern;
    use triblespace::core::repo::BlobStoreGet;
    use triblespace::macros::{attributes, find, id_hex, pattern};
    use triblespace::prelude::*;

    pub const RELATIONS_SCOPE_ID: Id = id_hex!("A36AB53B3F9B4D52AC6BD473C1F8C4F1");
    const KIND_PERSON_ID: Id = id_hex!("D8ADDE47121F4E7868017463EC860726");
    const KIND_PERSON_PROFILE: Id = id_hex!("BEFF639D71F2AF70BC01E0DBE99C0304");
    const KIND_PERSON_LIFECYCLE: Id = id_hex!("717DCED8539A871037AFFC7893F6FF9F");
    const KIND_GROUP: Id = id_hex!("2CEE877C6C996CE66B4572CE8863DF04");
    const KIND_GROUP_SNAPSHOT: Id = id_hex!("A42E379E89D2F3A52EEA7A40771B51BF");
    const KIND_IDENTITY_VERDICT: Id = id_hex!("4BEAD16C2FDBBDEB7BA37B464594E1CE");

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

    pub mod group {
        use super::*;
        attributes! {
            "EF5B6F8429FA30D503BA8B8F3ABD5FD9" unsafe as member: inlineencodings::GenId;
            "D944552B560826095BCEAFDAACE6DF66" unsafe as snapshot_of: inlineencodings::GenId;
        }
    }

    mod identity {
        use super::*;
        attributes! {
            "31B34A0C3B2129DA19ECEF84961E92EC" unsafe as low: inlineencodings::GenId;
            "86B8EF9DA613C443C27A1A9519222CBE" unsafe as high: inlineencodings::GenId;
            "EFBE40002918177DCBAAEC2D20D223FD" unsafe as same: inlineencodings::Boolean;
        }
    }

    pub enum Head {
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
        pub fn candidates(&self) -> Vec<Id> {
            match self {
                Self::Unique(id) => vec![*id],
                Self::Ambiguous(ids) => ids.clone(),
                Self::Forked { forked, settled } => {
                    sorted_ids(forked.iter().copied().chain(settled.iter().copied()))
                }
                Self::Missing | Self::Invalid(_) => Vec::new(),
            }
        }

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

    fn group_anchors<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
        find!(id: Id, pattern!(facts, [{ ?id @ metadata::tag: &KIND_GROUP }])).collect()
    }

    pub fn profile_head<P: TriblePattern>(facts: &P, person: Id) -> Head {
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

    pub fn current_profile_label<P: TriblePattern>(
        facts: &P,
        person: Id,
    ) -> Result<TextHandle, String> {
        match profile_head(facts, person) {
            Head::Unique(id) => Ok(profile_label_and_aliases(facts, id)?.0),
            Head::Missing => Err(format!("person {person:x} has no profile")),
            Head::Forked(heads) => Err(format!(
                "person {person:x} profile is forked across {} heads: {}",
                heads.len(),
                fmt_ids(&heads)
            )),
        }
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

    pub fn group_snapshot_name<P: TriblePattern>(facts: &P, id: Id) -> Result<TextHandle, String> {
        find!(
            (group: Id, name: TextHandle),
            pattern!(facts, [{ id @
                metadata::tag: &KIND_GROUP_SNAPSHOT,
                group::snapshot_of: ?group,
                metadata::name: ?name,
            }])
        )
        .min_by(|(lg, ln), (rg, rn)| lg.cmp(rg).then_with(|| ln.raw.cmp(&rn.raw)))
        .map(|(_, name)| name)
        .ok_or_else(|| format!("Relations entity {id:x} has no decodable group projection"))
    }

    pub fn current_group_id<P: TriblePattern>(facts: &P, group_id: Id) -> Result<Id, String> {
        match group_head(facts, group_id) {
            Head::Unique(id) => {
                let _ = group_snapshot_name(facts, id)?;
                Ok(id)
            }
            Head::Missing => Err(format!("group {group_id:x} has no snapshot")),
            Head::Forked(heads) => Err(format!(
                "group {group_id:x} is forked across {} heads: {}",
                heads.len(),
                fmt_ids(&heads)
            )),
        }
    }

    fn load_text<Store: BlobStoreGet + ?Sized>(
        reader: &Store,
        handle: TextHandle,
    ) -> Result<String, String> {
        let view: View<str> = reader
            .get(handle)
            .map_err(|e| format!("read Relations text payload {}: {e}", hex_encode(&handle.raw)))?;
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
    ) -> Result<SelectorOutcome, String>
    where
        Store: BlobStoreGet + ?Sized,
        P: TriblePattern,
    {
        let input = input.trim();
        if input.is_empty() {
            return Ok(SelectorOutcome::Invalid("empty selector".to_owned()));
        }
        let anchors = person_anchors(facts);
        let normalized = input.to_ascii_lowercase();
        let (exact_id, id_matches) = id_candidates(&normalized, &anchors);
        if exact_id && id_matches.is_empty() {
            return Ok(SelectorOutcome::Missing);
        }
        let key = lookup_key(input);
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
        Ok(selector_outcome(settled, forked, retired))
    }

    pub fn resolve_group<Store, P>(
        reader: &Store,
        facts: &P,
        input: &str,
    ) -> Result<SelectorOutcome, String>
    where
        Store: BlobStoreGet + ?Sized,
        P: TriblePattern,
    {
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
                        let name = group_snapshot_name(facts, *id)?;
                        lookup_key(&load_text(reader, name)?) == key
                    }
                    Head::Forked(heads) => {
                        let mut matched = false;
                        for &head in heads {
                            let name = group_snapshot_name(facts, head)?;
                            if lookup_key(&load_text(reader, name)?) == key {
                                matched = true;
                                break;
                            }
                        }
                        matched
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

    fn identity_head<P: TriblePattern>(facts: &P, low: Id, high: Id) -> Head {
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
        let superseded: BTreeSet<Id> = find!(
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
        head_from(ids, superseded)
    }

    fn identity_same<P: TriblePattern>(facts: &P, id: Id) -> Result<bool, String> {
        find!(
            (low: Id, high: Id, same: bool),
            pattern!(facts, [{ id @
                metadata::tag: &KIND_IDENTITY_VERDICT,
                identity::low: ?low,
                identity::high: ?high,
                identity::same: ?same,
            }])
        )
        .min_by(|(ll, lh, ls), (rl, rh, rs)| {
            ll.cmp(rl)
                .then_with(|| lh.cmp(rh))
                .then_with(|| ls.cmp(rs))
        })
        .map(|(_, _, same)| same)
        .ok_or_else(|| format!("Relations entity {id:x} has no decodable identity verdict"))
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

    pub struct IdentityComponents {
        parent: HashMap<Id, Id>,
        contradictions: BTreeSet<Id>,
        poisoned_components: BTreeSet<Id>,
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
                match identity_head(facts, low, high) {
                    Head::Unique(id) => {
                        if identity_same(facts, id)? {
                            same.push((low, high));
                        } else {
                            distinct.push((low, high));
                        }
                    }
                    Head::Forked(heads) => {
                        let mut values = BTreeSet::new();
                        for id in heads {
                            values.insert(identity_same(facts, id)?);
                        }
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
