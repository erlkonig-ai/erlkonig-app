use super::*;
use std::collections::BTreeSet;

fn id_list(ids: &[Id]) -> String {
    let names = ids.iter().map(|id| format!("{id:x}")).collect::<Vec<_>>();
    format!("[{}]", names.join(", "))
}

fn preset(name: &str) -> Answer<Vec<String>> {
    let mut cards = Vec::new();
    match name {
        "standard-52" | "standard-54" => {
            for suit in ["Clubs", "Diamonds", "Hearts", "Spades"] {
                for rank in [
                    "Ace", "2", "3", "4", "5", "6", "7", "8", "9", "10", "Jack", "Queen", "King",
                ] {
                    cards.push(format!("{rank} of {suit}"));
                }
            }
            if name == "standard-54" {
                cards.extend(["Black Joker".into(), "Red Joker".into()]);
            }
        }
        "tarot-78" => {
            cards.extend(
                [
                    "The Fool",
                    "The Magician",
                    "The High Priestess",
                    "The Empress",
                    "The Emperor",
                    "The Hierophant",
                    "The Lovers",
                    "The Chariot",
                    "Strength",
                    "The Hermit",
                    "Wheel of Fortune",
                    "Justice",
                    "The Hanged Man",
                    "Death",
                    "Temperance",
                    "The Devil",
                    "The Tower",
                    "The Star",
                    "The Moon",
                    "The Sun",
                    "Judgement",
                    "The World",
                ]
                .map(String::from),
            );
            for suit in ["Wands", "Cups", "Swords", "Pentacles"] {
                for rank in [
                    "Ace", "2", "3", "4", "5", "6", "7", "8", "9", "10", "Page", "Knight", "Queen",
                    "King",
                ] {
                    cards.push(format!("{rank} of {suit}"));
                }
            }
        }
        _ => return Err(format!("unknown preset {name:?}")),
    }
    Ok(cards)
}

fn order(cards: &[String], key: Seed) -> Vec<&str> {
    let mut result: Vec<_> = cards.iter().map(String::as_str).collect();
    let mut words = stream(key);
    for i in (1..result.len()).rev() {
        result.swap(i, sample(&mut words, i as u32 + 1) as usize);
    }
    result
}

fn shuffle(host: &Host, deck: Id, parents: Vec<Id>, label: Option<String>) -> Answer<Id> {
    let actor = arg(host, "actor")?;
    let key = seed(host)?;
    let at = host.now_tai()?;
    stage(
        host,
        entity! { _ @
            metadata::tag: KIND_SHUFFLE_ID,
            metadata::created_at: at,
            schema::deck: deck,
            schema::seed: key,
            metadata::supersedes*: parents,
            schema::actor?: actor,
            metadata::description?: label,
        },
    )
}

pub(super) fn deck_create(host: &Host) -> Answer {
    host.only_arguments(&["name", "cards", "preset", "actor"])?;
    let name = required(host, "name")?;
    let (cards, source) = match (host.optional_strings_at(&["cards"])?, arg(host, "preset")?) {
        (Some(_), Some(_)) => return Err("choose either cards or preset".into()),
        (Some(cards), None) => (cards, None),
        (None, p) => {
            let p = p.unwrap_or_else(|| "standard-52".into());
            (preset(&p)?, Some(p))
        }
    };
    if !(1..=512).contains(&cards.len()) || cards.iter().any(|s| !valid(s)) {
        return Err("expected 1–512 cards of 1–256 printable characters each".into());
    }
    let actor = arg(host, "actor")?;
    let at = host.now_tai()?;
    // Printable names exclude newline. The exact ordered input, including
    // duplicates, survives changes to the preset catalog.
    let id = stage(
        host,
        entity! { _ @
            metadata::tag: KIND_DECK_ID,
            metadata::name: name.as_str(),
            metadata::created_at: at,
            schema::cards: cards.join("\n"),
            schema::preset?: source,
            schema::actor?: actor,
        },
    )?;
    let first = shuffle(host, id, vec![], None)?;
    Ok(format!(
        "deck={id:x} shuffle={first:x} size={} name={name:?}\n",
        cards.len()
    ))
}

fn resolve(host: &Host) -> Answer<Id> {
    let selector = required(host, "deck")?;
    let f = host.facts(ROLE);
    if let Some(id) = exact(&selector) {
        if exists!(pattern!(&f, [{ id @ metadata::tag: &KIND_DECK_ID }])) {
            return Ok(id);
        }
    }
    let ids: Vec<_> = find!(
        id: Id,
        pattern!(&f, [{ ?id @
            metadata::tag: &KIND_DECK_ID,
            metadata::name: selector.as_str(),
        }])
    )
    .collect();
    match ids.as_slice() {
        [id] => Ok(*id),
        [] => Err(format!("unknown deck {selector:?}")),
        _ => Err(format!("ambiguous deck name, use an ID: {}", id_list(&ids))),
    }
}

fn cards(host: &Host, id: Id) -> Answer<Vec<String>> {
    let f = host.facts(ROLE);
    let h = one(
        find!(v: Text, pattern!(&f, [{ id @ schema::cards: ?v }])),
        "cards",
    )?;
    Ok(text(host, h)?.split('\n').map(String::from).collect())
}

// A merge exposes all sibling events. Only explicit edges remove a head.
// Never use wall time or iteration order to settle concurrent claims.
fn shuffles(host: &Host, deck: Id) -> (Vec<Id>, Vec<Id>) {
    let f = host.facts(ROLE);
    let all: Vec<_> = find!(
        id: Id,
        pattern!(&f, [{ ?id @
            metadata::tag: &KIND_SHUFFLE_ID,
            schema::deck: &deck,
        }])
    )
    .collect();
    let retired: BTreeSet<_> = find!(
        id: Id,
        pattern!(&f, [{ _?next @
            metadata::tag: &KIND_SHUFFLE_ID,
            schema::deck: &deck,
            metadata::supersedes: ?id,
        }])
    )
    .collect();
    let active = all
        .iter()
        .copied()
        .filter(|id| !retired.contains(id))
        .collect();
    (all, active)
}

pub(super) fn deck_shuffle(host: &Host) -> Answer {
    host.only_arguments(&["deck", "actor", "label"])?;
    host.require_complete(ROLE)?;
    let deck = resolve(host)?;
    let (_, heads) = shuffles(host, deck);
    let id = shuffle(host, deck, heads.clone(), arg(host, "label")?)?;
    Ok(format!(
        "deck={deck:x} shuffle={id:x} supersedes={}\n",
        id_list(&heads)
    ))
}

// A draw takes a consecutive range starting at the first free index.
// By induction the union is a prefix even when offline draws overlap.
// Check the prefix while reading rather than silently skipping a gap.
fn draws<'a>(
    host: &Host,
    shuffle: Id,
    cards: &'a [String],
    mut history: Option<&mut String>,
) -> Answer<(usize, Vec<Id>, Vec<&'a str>)> {
    let f = host.facts(ROLE);
    let (key, at) = one(
        find!(
            (k: Seed, t: Time),
            pattern!(&f, [{ shuffle @
                schema::seed: ?k,
                metadata::created_at: ?t,
            }])
        ),
        "shuffle data",
    )?;
    let order = order(cards, key);
    let mut rows: Vec<_> = find!(
        (start: u64, id: Id, count: u64, t: Time),
        pattern!(&f, [{ ?id @
            metadata::tag: &KIND_DRAW_ID,
            schema::shuffle: &shuffle,
            schema::start: ?start,
            schema::count: ?count,
            metadata::created_at: ?t,
        }])
    )
    .collect();
    rows.sort_unstable_by_key(|&(start, id, _, _)| (start, id));
    let retired: BTreeSet<_> = find!(
        id: Id,
        pattern!(&f, [{ _?next @
            metadata::tag: &KIND_DRAW_ID,
            schema::shuffle: &shuffle,
            schema::previous_draw: ?id,
        }])
    )
    .collect();
    let mut heads = vec![];
    let mut used = 0;
    if let Some(out) = &mut history {
        let parents: Vec<_> =
            find!(p: Id, pattern!(&f, [{ shuffle @ metadata::supersedes: ?p }])).collect();
        writeln!(
            out,
            "shuffle={shuffle:x} supersedes={} {}",
            id_list(&parents),
            details(host, shuffle, at)?
        )
        .unwrap();
    }
    for (start, id, count, t) in rows {
        if start > used as u64 || count == 0 || count > cards.len() as u64 - start {
            return Err(format!("incomplete or invalid range on draw {id:x}"));
        }
        let start = start as usize;
        let end = start + count as usize;
        if !retired.contains(&id) {
            heads.push(id)
        }
        if let Some(out) = &mut history {
            if start < used {
                writeln!(
                    out,
                    "concurrent draw overlap indices={start}..{}",
                    end.min(used)
                )
                .unwrap();
            }
            let parents: Vec<_> =
                find!(p: Id, pattern!(&f, [{ id @ schema::previous_draw: ?p }])).collect();
            writeln!(
                out,
                "draw={id:x} indices={start}..{end} cards={:?} previous_draw={} {}",
                &order[start..end],
                id_list(&parents),
                details(host, id, t)?
            )
            .unwrap();
        }
        used = used.max(end);
    }
    Ok((used, heads, order.into_iter().skip(used).collect()))
}

pub(super) fn deck_draw(host: &Host) -> Answer {
    host.only_arguments(&["deck", "count", "actor", "label"])?;
    let count = host.integer("count")?.unwrap_or(1);
    if !(1..=512).contains(&count) {
        return Err("count must be 1..=512".into());
    }
    host.require_complete(ROLE)?;
    let deck = resolve(host)?;
    let (_, active) = shuffles(host, deck);
    let shuffle = match active.as_slice() {
        [id] => *id,
        [] => return Err("no active shuffle".into()),
        _ => {
            return Err(format!(
                "concurrent shuffles {}, reconcile with deck_shuffle",
                id_list(&active)
            ))
        }
    };
    let input = cards(host, deck)?;
    let (used, heads, remaining) = draws(host, shuffle, &input, None)?;
    let Some(taken) = remaining.get(..count as usize) else {
        return Err(format!("only {} cards remaining", remaining.len()));
    };
    let actor = arg(host, "actor")?;
    let label = arg(host, "label")?;
    let at = host.now_tai()?;
    let id = stage(
        host,
        entity! { _ @
            metadata::tag: KIND_DRAW_ID,
            metadata::created_at: at,
            schema::shuffle: shuffle,
            schema::start: used as u64,
            schema::count: count as u64,
            schema::previous_draw*: heads,
            schema::actor?: actor,
            metadata::description?: label,
        },
    )?;
    // A rejected output (e.g. response budget) must not consume cards.
    host.emit_before_commit(&format!(
        "draw={id:x} deck={deck:x} shuffle={shuffle:x} remaining={} cards={taken:?}\n",
        remaining.len() - taken.len()
    ))?;
    Ok(String::new())
}

fn describe(host: &Host, id: Id, full: bool, out: &mut String) -> Answer<()> {
    let f = host.facts(ROLE);
    let (h, at) = one(
        find!(
            (h: Text, at: Time),
            pattern!(&f, [{ id @
                metadata::name: ?h,
                metadata::created_at: ?at,
            }])
        ),
        "deck metadata",
    )?;
    let cards = cards(host, id)?;
    let (all, heads) = shuffles(host, id);
    writeln!(
        out,
        "deck={id:x} name={:?} size={} active={} heads={}",
        text(host, h)?,
        cards.len(),
        heads.len(),
        id_list(&heads)
    )
    .unwrap();
    if heads.len() > 1 {
        writeln!(out, "concurrent shuffles {}", id_list(&heads)).unwrap();
    }
    if full {
        let p = optional(
            find!(p: Text, pattern!(&f, [{ id @ schema::preset: ?p }])),
            "preset",
        )?
        .map(|h| text(host, h))
        .transpose()?;
        writeln!(
            out,
            "preset={} {}",
            p.as_deref().unwrap_or("custom"),
            details(host, id, at)?
        )
        .unwrap();
    }
    for shuffle in all {
        let active = heads.contains(&shuffle);
        if !full && !active {
            continue;
        }
        let (used, _, _) = draws(host, shuffle, &cards, full.then_some(&mut *out))?;
        writeln!(
            out,
            "{} shuffle={shuffle:x} remaining={}",
            if active { "active" } else { "retired" },
            cards.len() - used
        )
        .unwrap();
    }
    Ok(())
}

pub(super) fn deck_show(host: &Host) -> Answer {
    host.only_arguments(&["deck"])?;
    let mut out = String::new();
    describe(host, resolve(host)?, true, &mut out)?;
    Ok(out)
}

pub(super) fn deck_list(host: &Host) -> Answer {
    host.only_arguments(&[])?;
    let f = host.facts(ROLE);
    let mut out = String::new();
    for id in find!(id: Id, pattern!(&f, [{ ?id @ metadata::tag: &KIND_DECK_ID }])) {
        describe(host, id, false, &mut out)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn presets_are_complete() {
        for (name, n) in [("standard-52", 52), ("standard-54", 54), ("tarot-78", 78)] {
            let cards = preset(name).unwrap();
            assert_eq!(cards.len(), n);
            assert_eq!(
                order(&cards, Inline::new([2; 32]))
                    .into_iter()
                    .collect::<BTreeSet<_>>()
                    .len(),
                n
            );
        }
    }
}
