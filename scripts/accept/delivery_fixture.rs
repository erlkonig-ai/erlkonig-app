//! Prepares a pair of disposable messages, one already recorded by the old owner.
use anyhow::Result;
use erlkonig_core::{config::Bootstrap, node_store::NodeStore};
use faculties::schemas;
use serde_json::{Value, json};
use triblespace::{
    core::{
        collection::{CollectionSnapshotExt, CollectionStoreExt},
        repo::{SnapshotSource, pile::Pile},
    },
    prelude::*,
};

pub fn seed(bootstrap: &Bootstrap, first: Id, habit_only: bool, peer: bool) -> Result<Value> {
    let signer = triblespace::core::signing_key_file::load_existing(&bootstrap.key)?;
    let mut node = NodeStore::open(&bootstrap.pile, signer.clone())?;
    let view = node.config()?;
    let mut workspace = view.workspace(first)?.unwrap();
    node.close()?;
    let mut pile = Pile::open_as(&bootstrap.pile, signer.verifying_key())?;
    let receipts = pile.collection(
        if peer {
            "scratch-peer-orient-receipts"
        } else {
            schemas::orient::RECEIPT_COLLECTION_NAME
        },
        faculties::collection_names::private_policy(signer.verifying_key()),
    )?;
    workspace
        .routes
        .insert(schemas::orient::RECEIPTS_SCOPE_ID, receipts.handle());
    let person = *genid();
    let sender = *genid();
    let snapshot = pile.snapshot()?;
    let people = Collection::<blobencodings::SimpleArchive>::open(
        &snapshot,
        workspace.routes[&schemas::relations::DEFAULT_SCOPE_ID],
    )?;
    let messages = Collection::<blobencodings::SimpleArchive>::open(
        &snapshot,
        workspace.routes[&schemas::message::DEFAULT_SCOPE_ID],
    )?;
    for (anchor, label) in [(person, "scratch recipient"), (sender, "scratch sender")] {
        let (facts, _, _) = faculties::relations::person_fragment(
            anchor,
            faculties::relations::ProfileInput {
                label: label.into(),
                ..Default::default()
            },
        )?;
        pile.commit(people, &signer, facts)?;
    }
    let mut new_event = None;
    for (text, old) in [
        ("ALREADY PRESENTED SYNTHETIC", true),
        (
            if peer {
                "NEW SYNTHETIC PEER DELIVERY"
            } else {
                "NEW SYNTHETIC IDLE DELIVERY"
            },
            false,
        ),
    ] {
        let (facts, event) = faculties::message::message_fragment(
            sender,
            &faculties::message::Recipient::Person(person),
            text,
            faculties::clock::point_now()?,
        );
        pile.commit(messages, &signer, facts)?;
        if old || habit_only {
            pile.commit(
                receipts,
                &signer,
                faculties::orient::receipt_fragment(
                    person,
                    [event],
                    faculties::clock::point_now()?,
                ),
            )?;
        } else {
            new_event = Some(event);
        }
    }
    let habit_root = workspace.routes[&schemas::habit::DEFAULT_SCOPE_ID];
    let habit = if habit_only {
        let habits = Collection::<blobencodings::SimpleArchive>::open(&snapshot, habit_root)?;
        let (mut fragment, habit) = faculties::habits::habit_fragment(
            "scratch-stretch",
            "every 2s",
            "SYNTHETIC TWO-OCCURRENCE STRETCH",
            None,
            &[],
            &[person],
        )?;
        fragment +=
            faculties::habits::completion_fragment(habit, faculties::clock::point_now()?)?.0;
        pile.commit(habits, &signer, fragment)?;
        Some(format!("{habit:x}"))
    } else {
        None
    };
    pile.close()?;
    let mut node = NodeStore::open(&bootstrap.pile, signer)?;
    let view = node.config()?;
    let revision = node.put_workspace(&view, &workspace)?;
    node.close()?;
    Ok(
        json!({"workspace":format!("{revision:x}"),"persona":format!("{person:x}"),
        "receipt_root":hex::encode(receipts.handle().raw), "event":new_event.map(|id|format!("{id:x}")),
        "habit_root":hex::encode(habit_root.raw), "habit":habit}),
    )
}

/// Read a fixed prefix with an OS read-only descriptor, without opening any key,
/// selecting collections, running an owner or writing attachment state.
pub fn receipts(path: &std::path::Path, root: &str, persona: &str) -> Result<Value> {
    use anyhow::Context;
    use schemas::orient::presentation;
    use triblespace::{
        core::collection::records::CollectionHandle,
        macros::{find, pattern},
    };
    let person = Id::from_hex(persona).context("invalid persona ID")?;
    let mut raw = [0; 32];
    hex::decode_to_slice(root, &mut raw)?;
    let bytes = std::fs::metadata(path)?.len();
    let mut pile = Pile::open_prefix(path, bytes)?;
    let snapshot = pile.snapshot()?;
    let selected =
        Collection::<blobencodings::SimpleArchive>::open(&snapshot, CollectionHandle::new(raw))?;
    let facts: TribleSet = snapshot.collection(selected)?.view()?;
    let events: Vec<_> = find!(event:Id, pattern!(&facts, [{ presentation::persona: &person, presentation::event: ?event }]))
        .map(|event|format!("{event:x}")).collect();
    let habits: Vec<_> = find!((habit:Id, due:Inline<inlineencodings::NsTAIInterval>),
        pattern!(&facts, [{presentation::persona: &person, presentation::habit: ?habit,presentation::due_at: ?due}]))
        .map(|(habit,due)| json!({"habit":format!("{habit:x}"),"due_interval":hex::encode(due.raw)})).collect();
    drop(snapshot);
    pile.close()?;
    Ok(
        json!({"receipt_root":root,"persona":persona,"prefix_bytes":bytes,"events":events,"habits":habits}),
    )
}
