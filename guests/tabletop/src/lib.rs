//! Campaign-scoped dice and decks. Replay establishes consistency, not secrecy
//! or proof that the author did not try multiple seeds. Actor names are player
//! labels. Authentication comes from the workspace commit, never from a label.
//!
//! Replay from the raw seed using `stream` and `sample` below. Rolls consume
//! one sample per unkept die, left to right. Add one to the sample for a
//! numbered die or subtract one for Fate. A shuffle consumes one sample per
//! Fisher–Yates swap in descending order over the deck's newline-separated
//! input. Draw ranges are zero-based and half-open in that permutation.
//! No tool prints the unplayed cards. A reader of the pile can derive them.
mod deck;
mod dice;
mod schema;
use deck::{deck_create, deck_draw, deck_list, deck_show, deck_shuffle};
use dice::{dice_history, dice_roll};
erlkonig_guest::export_faculty! {
    "erlkonig_dice_roll" => dice_roll,
    "erlkonig_dice_history" => dice_history,
    "erlkonig_deck_create" => deck_create,
    "erlkonig_deck_draw" => deck_draw,
    "erlkonig_deck_shuffle" => deck_shuffle,
    "erlkonig_deck_show" => deck_show,
    "erlkonig_deck_list" => deck_list,
}

use anybytes::View;
use blobencodings::UTF8String;
use erlkonig_guest::Host;
use inlineencodings::{Blake3, Handle, NsTAIInterval, U256BE};
use schema::{
    KIND_DECK_ID, KIND_DICE_ROLL_ID, KIND_DRAW_ID, KIND_SHUFFLE_ID, TABLETOP_SCOPE_ID as ROLE,
};
use std::fmt::Write as _;
use triblespace::core::{metadata, repo::BlobStoreGet};
use triblespace::prelude::*;

type Answer<T = String> = Result<T, String>;
type Text = Inline<Handle<UTF8String>>;
type Seed = Inline<U256BE>;
type Time = Inline<NsTAIInterval>;

fn text(host: &Host, handle: Text) -> Answer {
    let s: View<str> = host
        .texts()
        .get(handle)
        .map_err(|e| format!("read tabletop text: {e:?}"))?;
    Ok(s.to_string())
}

fn valid(s: &str) -> bool {
    !s.trim().is_empty() && s.chars().count() <= 256 && !s.chars().any(char::is_control)
}

fn arg(host: &Host, key: &str) -> Answer<Option<String>> {
    let value = host.string(key)?;
    if value.as_deref().is_some_and(|s| !valid(s)) {
        return Err(format!("{key} must be 1–256 printable characters"));
    }
    Ok(value)
}

fn required(host: &Host, key: &str) -> Answer {
    arg(host, key)?.ok_or_else(|| format!("missing {key}"))
}

fn exact(s: &str) -> Option<Id> {
    if s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        Id::from_hex(s)
    } else {
        None
    }
}

fn stage(host: &Host, event: Fragment) -> Answer<Id> {
    let id = event.root().ok_or("missing event root")?;
    host.stage_fragment(ROLE, &event)?;
    Ok(id)
}

fn optional<T>(mut rows: impl Iterator<Item = T>, field: &str) -> Answer<Option<T>> {
    let value = rows.next();
    if rows.next().is_some() {
        return Err(format!("conflicting {field} values"));
    }
    Ok(value)
}

fn one<T>(rows: impl Iterator<Item = T>, field: &str) -> Answer<T> {
    optional(rows, field)?.ok_or_else(|| format!("missing {field}"))
}

fn details(host: &Host, id: Id, at: Time) -> Answer {
    let facts = host.facts(ROLE);
    let (ns, _) = <(i128, i128)>::try_from_inline(&at).map_err(|_| "invalid event time")?;
    let mut out = format!("tai_ns={ns}");
    for (key, handle) in [
        (
            "actor",
            optional(
                find!(v: Text, pattern!(&facts, [{ id @ schema::actor: ?v }])),
                "actor",
            )?,
        ),
        (
            "label",
            optional(
                find!(v: Text, pattern!(&facts, [{ id @ metadata::description: ?v }])),
                "label",
            )?,
        ),
    ] {
        if let Some(h) = handle {
            write!(out, " {key}={:?}", text(host, h)?).unwrap();
        }
    }
    Ok(out)
}

fn seed(host: &Host) -> Answer<Seed> {
    let mut bytes = [0; 32];
    bytes[..16].copy_from_slice(&host.fresh_id()?[..]);
    bytes[16..].copy_from_slice(&host.fresh_id()?[..]);
    Ok(Inline::new(bytes))
}

fn hex(seed: Seed) -> String {
    seed.raw.iter().map(|b| format!("{b:02x}")).collect()
}

// Replay v1: BLAKE3(seed || counter_le64), starting at zero. Consume each
// digest as eight little-endian u32s. Discard the incomplete first cycle.
fn stream(seed: Seed) -> impl Iterator<Item = u32> {
    let mut input = [0; 40];
    input[..32].copy_from_slice(&seed.raw);
    (0u64..).flat_map(move |counter| {
        input[32..].copy_from_slice(&counter.to_le_bytes());
        let block = Blake3::digest(&input);
        (0..8).map(move |i| u32::from_le_bytes(block[i * 4..i * 4 + 4].try_into().unwrap()))
    })
}

fn sample(words: &mut impl Iterator<Item = u32>, n: u32) -> u32 {
    let skip = n.wrapping_neg() % n;
    words.find(|&word| word >= skip).unwrap() % n
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejection_and_balanced_residues() {
        for n in 2u32..=1000 {
            let skip = ((1u64 << 32) % u64::from(n)) as u32;
            let mut words = 0..;
            let mut seen = vec![0; n as usize];
            for _ in 0..n * 3 {
                seen[sample(&mut words, n) as usize] += 1;
            }
            assert_eq!(words.next(), Some(skip + n * 3));
            assert!(seen.iter().all(|&x| x == 3));
        }
    }
}
