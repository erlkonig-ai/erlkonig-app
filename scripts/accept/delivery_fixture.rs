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

pub fn seed(bootstrap: &Bootstrap, first: Id) -> Result<Value> {
    let signer = triblespace::core::signing_key_file::load_existing(&bootstrap.key)?;
    let mut node = NodeStore::open(&bootstrap.pile, signer.clone())?;
    let view = node.config()?;
    let mut workspace = view.workspace(first)?.unwrap();
    node.close()?;
    let mut pile = Pile::open_as(&bootstrap.pile, signer.verifying_key())?;
    let receipts = pile.collection(
        schemas::orient::RECEIPT_COLLECTION_NAME,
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
        ("NEW SYNTHETIC IDLE DELIVERY", false),
    ] {
        let (facts, event) = faculties::message::message_fragment(
            sender,
            &faculties::message::Recipient::Person(person),
            text,
            faculties::clock::point_now()?,
        );
        pile.commit(messages, &signer, facts)?;
        if old {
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
    pile.close()?;
    let mut node = NodeStore::open(&bootstrap.pile, signer)?;
    let view = node.config()?;
    let revision = node.put_workspace(&view, &workspace)?;
    node.close()?;
    Ok(
        json!({"workspace":format!("{revision:x}"),"persona":format!("{person:x}"),
        "receipt_root":hex::encode(receipts.handle().raw), "event":format!("{:x}",new_event.unwrap())}),
    )
}
