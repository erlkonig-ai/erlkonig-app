//! Message faculty (all 4 MCP tools) as a native Rust guest (`guests/message`),
//! verified byte-for-byte against hosted `faculties::message::mcp::Message`,
//! including direct and frozen-snapshot group delivery, settled Relations
//! identity equivalence, missing-beside-empty body hydration (`OP_TRY_GET_BLOB`),
//! missing label/group-name resilience, partial Message cover send, and
//! compilation through the default `RustDepKit` (`erlkonig-guest`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::mcp::{Bytes, Faculty};
use faculties::message::{self, mcp as hosted_mcp, Recipient};
use faculties::out::{Out, Part};
use faculties::relations::{self, ProfileInput};
use faculties::schemas::message::{
    DEFAULT_SCOPE_ID as MESSAGE, GROUP_SNAPSHOT_BASIS_WITNESSED,
};
use faculties::schemas::relations::{
    group as rel_group, profile as rel_profile, DEFAULT_SCOPE_ID as RELATIONS, KIND_GROUP,
    KIND_GROUP_SNAPSHOT, KIND_PERSON_ID, KIND_PERSON_PROFILE,
};
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::blob::Blob;
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::{RawBytes, SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::{genid, ExclusiveId, Fragment, Id, Inline, IntoBlob};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_SEND: &str = "erlkonig_message_send";
const SYM_LIST: &str = "erlkonig_message_list";
const SYM_ACK: &str = "erlkonig_message_ack";
const SYM_ACK_ALL: &str = "erlkonig_message_ack_all";

/// Build the `erlkonig-message-guest` cdylib once per test binary.
static MESSAGE_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-message-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-message-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_message_guest.dylib"
    } else {
        "liberlkonig_message_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct MessageFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    message_source: Collection<SimpleArchive>,
    relations_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Message,
    host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

impl MessageFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let (message_source, relations_source) = storage
            .with_store(|store, signer, _| {
                let message_source: Collection<SimpleArchive> = store
                    .collection("message", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                let relations_source: Collection<SimpleArchive> = store
                    .collection("relations", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok((message_source, relations_source))
            })
            .unwrap();
        let scoped = storage.with_collections(BTreeMap::from([
            (MESSAGE, message_source.into()),
            (RELATIONS, relations_source.into()),
        ]));
        let hosted = hosted_mcp::Message::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0x55; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &MESSAGE_IMAGE),
            &MESSAGE_IMAGE,
        )
        .unwrap();
        Self {
            _dir: dir,
            storage: scoped.clone(),
            message_source,
            relations_source,
            hosted,
            host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([MESSAGE, RELATIONS]),
                allowed_write_roles: BTreeSet::new(),
                scoped_storage: scoped,
            },
            guest,
        }
    }

    fn commit_relations(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.relations_source, fragment)?;
                writer.ensure_downstream(self.relations_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn commit_message(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.message_source, fragment)?;
                writer.ensure_downstream(self.message_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_message(&self, fragment: Fragment) -> String {
        self.storage
            .with_store(|store, signer, _| {
                let handle = store
                    .commit(self.message_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(hex::encode(handle.data().raw))
            })
            .unwrap()
    }

    fn message_foundation_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot()?;
                let admitted = self.message_source.admitted(&snap)?;
                Ok(admitted.len())
            })
            .unwrap()
    }

    fn put_raw_blob(&self, bytes: Vec<u8>) -> Inline<Handle<RawBytes>> {
        self.storage
            .with_store(|store, _, _| {
                let blob: Blob<RawBytes> = Blob::new(Bytes::from_source(bytes));
                let handle: Inline<Handle<RawBytes>> =
                    store.put(blob).map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(handle)
            })
            .unwrap()
    }

    fn put_text_blob(&self, text: &str) -> Inline<Handle<UTF8String>> {
        self.storage
            .with_store(|store, _, _| {
                let handle: Inline<Handle<UTF8String>> =
                    store.put(text.to_owned()).map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(handle)
            })
            .unwrap()
    }

    fn add_person(&self, label: &str, aliases: &[&str]) -> Id {
        let id = genid().id;
        let (fragment, _, _) = relations::person_fragment(
            id,
            ProfileInput {
                label: label.to_owned(),
                aliases: aliases.iter().map(|s| (*s).to_owned()).collect(),
                ..ProfileInput::default()
            },
        )
        .unwrap();
        self.commit_relations(fragment);
        id
    }

    fn add_group(&self, name: &str, members: &[Id]) -> (Id, Id) {
        let group_id = genid().id;
        let (mut fragment, snap0) = relations::group_create_fragment(group_id, name).unwrap();
        let snap = if members.is_empty() {
            snap0
        } else {
            let f =
                relations::group_snapshot_fragment(group_id, name, members, &[snap0]).unwrap();
            let snap1 = f.root().unwrap();
            fragment += f;
            snap1
        };
        self.commit_relations(fragment);
        (group_id, snap)
    }

    fn call_hosted(&self, tool: &str, args: &Value) -> Result<Rendered> {
        let mut rendered = Rendered {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut emit = |part| {
            match part {
                Part::Text { text } => rendered.text.push_str(&text),
                Part::Note { text } => rendered.notes.push(text),
                other => panic!("unexpected part: {other:?}"),
            }
            Ok(())
        };
        let bytes = Bytes::from(serde_json::to_vec(args).unwrap());
        self.hosted.call(tool, bytes, &mut Out::new(&mut emit))?;
        Ok(rendered)
    }

    fn call_guest(&self, symbol: &str, writable: bool, args: &Value) -> Result<Rendered> {
        let host = ScopedWorkspaceHost {
            workspace_id: self.host.workspace_id,
            allowed_roles: self.host.allowed_roles.clone(),
            allowed_write_roles: if writable {
                BTreeSet::from([MESSAGE])
            } else {
                BTreeSet::new()
            },
            scoped_storage: self.host.scoped_storage.clone(),
        };
        let mut rendered = Rendered {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut emit = |part| {
            match part {
                Part::Text { text } => rendered.text.push_str(&text),
                Part::Note { text } => rendered.notes.push(text),
                other => panic!("unexpected part: {other:?}"),
            }
            Ok(())
        };
        host_abi::invoke_host_bytes(
            &self.guest,
            symbol,
            &host,
            args.as_object().unwrap(),
            &mut Out::new(&mut emit),
        )?;
        Ok(rendered)
    }
}

fn point(seconds: f64) -> message::IntervalValue {
    let epoch = hifitime::Epoch::from_unix_seconds(seconds);
    (epoch, epoch).try_to_inline().unwrap()
}

fn parse_sent_id(text: &str) -> String {
    let trimmed = text.trim();
    assert!(trimmed.starts_with('['), "unexpected send output: {text:?}");
    let end = trimmed.find(']').expect("closing bracket");
    trimmed[1..end].to_owned()
}

#[test]
fn message_guest_matches_hosted_for_direct_group_ack_and_ack_all() {
    let fx = MessageFixture::new();
    let alice = fx.add_person("alice", &["ally"]);
    let bob = fx.add_person("bob", &[]);
    let carol = fx.add_person("carol", &[]);
    let (colony, snap0) = fx.add_group("colony", &[alice, bob]);

    // Seed two deterministic historical messages (direct + multiline, and group)
    // so age labels are days-old and immune to 1s boundary jitter.
    let (frag_direct, id_direct) = message::message_fragment(
        alice,
        &Recipient::Person(bob),
        "line one\r\nline two",
        point(1_700_000_100.0),
    );
    let (frag_group, id_group) = message::message_fragment(
        alice,
        &Recipient::Group {
            anchor: colony,
            snapshot: snap0,
            basis: GROUP_SNAPSHOT_BASIS_WITNESSED,
        },
        "@literal hello colony",
        point(1_700_000_200.0),
    );
    fx.commit_message(frag_direct);
    fx.commit_message(frag_group);

    // Mutate `colony` to remove Bob and add Carol; old group message must
    // still deliver to Bob and NOT Carol (frozen group snapshot).
    let snap1_frag =
        relations::group_snapshot_fragment(colony, "colony", &[alice, carol], &[snap0]).unwrap();
    fx.commit_relations(snap1_frag);

    for args in [
        json!({"reader": "bob"}),
        json!({"reader": "bob", "unread": true}),
        json!({"reader": "bob", "limit": 1}),
        json!({"reader": "bob", "limit": 0}),
        json!({"reader": "alice"}),
        json!({"reader": "ally", "unread": true}),
        json!({"reader": "carol"}),
    ] {
        assert_eq!(
            fx.call_guest(SYM_LIST, false, &args).unwrap(),
            fx.call_hosted("message_list", &args).unwrap(),
            "mismatch on message_list {args}"
        );
    }

    // Guest sends a new message to `colony` (now [alice, carol]) with >120 chars.
    let long_body = format!("{} tail\nline", "x".repeat(125));
    let sent_out = fx
        .call_guest(
            SYM_SEND,
            true,
            &json!({"from": "ally", "to": "colony", "text": long_body}),
        )
        .unwrap();
    let new_group_id = parse_sent_id(&sent_out.text);
    assert!(sent_out.text.contains(&format!("{alice:x} -> {colony:x}:")));
    assert!(sent_out.text.contains("..."));
    // Carol sees the new group message; Bob does not.
    let carol_list = fx.call_guest(SYM_LIST, false, &json!({"reader": "carol"})).unwrap();
    assert!(carol_list.text.contains(&new_group_id));
    assert!(!carol_list.text.contains(&format!("{id_group:x}")));
    let bob_list = fx.call_guest(SYM_LIST, false, &json!({"reader": "bob"})).unwrap();
    assert!(!bob_list.text.contains(&new_group_id));

    // Guest acknowledges `id_direct` by 8-char prefix.
    let prefix = format!("{id_direct:x}")[..8].to_owned();
    let ack1 = fx
        .call_guest(SYM_ACK, true, &json!({"id": prefix, "by": "bob"}))
        .unwrap();
    assert_eq!(ack1.text, format!("Marked {id_direct:x} as read by {bob:x}.\n"));

    // Idempotent second ack commits zero new foundations.
    let before_idem = fx.message_foundation_count();
    let ack2 = fx
        .call_guest(SYM_ACK, true, &json!({"id": prefix, "by": "bob"}))
        .unwrap();
    assert_eq!(
        ack2.text,
        format!("Message {id_direct:x} was already read by {bob:x}.\n")
    );
    assert_eq!(fx.message_foundation_count(), before_idem);

    // Outgoing direct message now shows `read-by:bob` for Alice, matching hosted.
    let alice_out = fx
        .call_guest(SYM_LIST, false, &json!({"reader": "alice", "limit": 20}))
        .unwrap();
    assert!(alice_out.text.contains("(read-by:bob)"), "{}", alice_out.text);

    // Refuses acknowledging a message not in Carol's inbox.
    let err = fx
        .call_guest(
            SYM_ACK,
            true,
            &json!({"id": format!("{id_direct:x}"), "by": "carol"}),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("is not in"), "{err}");

    // `message_ack_all` with `from` filter acknowledges Bob's remaining unread group msg.
    let ack_all_none = fx
        .call_guest(SYM_ACK_ALL, true, &json!({"by": "bob", "from": "carol"}))
        .unwrap();
    assert_eq!(ack_all_none.text, format!("No unread messages for {bob:x}.\n"));

    let ack_all_one = fx
        .call_guest(SYM_ACK_ALL, true, &json!({"by": "bob", "from": "alice"}))
        .unwrap();
    assert_eq!(
        ack_all_one.text,
        format!("Marked 1 message(s) as read by {bob:x}.\n")
    );
    let before_ack_all_idem = fx.message_foundation_count();
    let ack_all_again = fx
        .call_guest(SYM_ACK_ALL, true, &json!({"by": "bob"}))
        .unwrap();
    assert_eq!(ack_all_again.text, format!("No unread messages for {bob:x}.\n"));
    assert_eq!(fx.message_foundation_count(), before_ack_all_idem);

    // Hosted agrees that Bob has zero unread messages now.
    assert_eq!(
        fx.call_guest(SYM_LIST, false, &json!({"reader": "bob", "unread": true}))
            .unwrap(),
        fx.call_hosted("message_list", &json!({"reader": "bob", "unread": true}))
            .unwrap()
    );
}

#[test]
fn direct_self_mail_is_one_inbox_item_and_own_broadcasts_stay_sent() {
    use faculties::schemas::message::local;

    // Run each writer first on fresh facts, then read the result through both.
    for guest in [true, false] {
        let fx = MessageFixture::new();
        let me = fx.add_person("reader", &["mine"]);
        let alias = fx.add_person("earlier", &[]);
        let other = fx.add_person("peer", &[]);
        fx.commit_relations(relations::identity_verdict_fragment(me, alias, true, &[]).unwrap());
        let (group, snapshot) = fx.add_group("team", &[alias]);
        let (mut broadcast, group_id) = message::message_fragment(
            alias,
            &Recipient::Group {
                anchor: group,
                snapshot,
                basis: GROUP_SNAPSHOT_BASIS_WITNESSED,
            },
            "broadcast",
            point(1_700_000_100.0),
        );
        broadcast += entity! { ExclusiveId::force_ref(&group_id) @
            local::to: me,
            local::from: other,
        };
        fx.commit_message(broadcast);
        let (mut mixed, mixed_id) = message::message_fragment(
            alias,
            &Recipient::Person(me),
            "mixed",
            point(1_700_000_200.0),
        );
        mixed += entity! { ExclusiveId::force_ref(&mixed_id) @
            local::from: other,
            local::to: alias,
        };
        fx.commit_message(mixed);
        let (direct, direct_id) = message::message_fragment(
            me,
            &Recipient::Person(me),
            "reminder",
            point(1_700_000_300.0),
        );
        fx.commit_message(direct);

        let call = |symbol, name, args: Value| {
            if guest {
                fx.call_guest(symbol, true, &args)
            } else {
                fx.call_hosted(name, &args)
            }
        };
        let list = |unread, limit| {
            let args = json!({"reader": "mine", "unread": unread, "limit": limit});
            let result = fx.call_guest(SYM_LIST, false, &args).unwrap();
            assert_eq!(result, fx.call_hosted("message_list", &args).unwrap());
            result.text
        };
        let all = list(false, 3);
        assert_eq!(all.lines().count(), 3);
        assert!(all.contains("reader -> reader (unread) reminder"), "{all}");
        assert!(all.contains("earlier -> team (sent) broadcast"), "{all}");
        assert!(!all.contains("peer"));
        let unread = list(true, 10);
        assert_eq!(unread.lines().count(), 2);
        assert!(unread.contains(&format!("[{mixed_id:x}]")));
        assert!(!unread.contains("broadcast"));
        assert!(
            call(
                SYM_ACK,
                "message_ack",
                json!({"by":"mine","id":format!("{group_id:x}")})
            )
            .is_err()
        );
        let exact = json!({"by":"earlier","id":format!("{direct_id:x}")});
        assert!(
            call(SYM_ACK, "message_ack", exact.clone())
                .unwrap()
                .text
                .starts_with("Marked ")
        );
        assert!(
            call(SYM_ACK, "message_ack", exact)
                .unwrap()
                .text
                .contains("already read")
        );
        assert_eq!(list(true, 10).lines().count(), 1);
        let bulk = |from| {
            call(
                SYM_ACK_ALL,
                "message_ack_all",
                json!({"by":"mine","from":from}),
            )
            .unwrap()
            .text
        };
        assert!(bulk("peer").starts_with("No unread"));
        assert!(bulk("earlier").starts_with("Marked 1 message"));
        assert_eq!(list(true, 10), "No messages.\n");
        assert_eq!(list(false, 10).matches("(read)").count(), 2);
    }
}

#[test]
fn message_guest_respects_settled_identity_equivalence() {
    let fx = MessageFixture::new();
    let alice = fx.add_person("alice", &[]);
    let bob_old = fx.add_person("bob-old", &[]);
    let bob_new = fx.add_person("bob-new", &[]);

    let verdict_frag =
        relations::identity_verdict_fragment(bob_old, bob_new, true, &[]).unwrap();
    fx.commit_relations(verdict_frag);

    let (msg_frag, msg_id) = message::message_fragment(
        alice,
        &Recipient::Person(bob_old),
        "across anchors",
        point(1_700_000_500.0),
    );
    fx.commit_message(msg_frag);

    // `bob-new` sees the message addressed to `bob-old`, matching hosted.
    let args = json!({"reader": "bob-new", "unread": true});
    let guest_list = fx.call_guest(SYM_LIST, false, &args).unwrap();
    assert_eq!(guest_list, fx.call_hosted("message_list", &args).unwrap());
    assert!(guest_list.text.contains(&format!("{msg_id:x}")));

    // `bob-new` acknowledges it -> `bob-old` sees it as read and Alice sees `read-by:bob-old`.
    fx.call_guest(
        SYM_ACK,
        true,
        &json!({"id": format!("{msg_id:x}"), "by": "bob-new"}),
    )
    .unwrap();
    for reader in ["bob-old", "bob-new", "alice"] {
        let args = json!({"reader": reader});
        assert_eq!(
            fx.call_guest(SYM_LIST, false, &args).unwrap(),
            fx.call_hosted("message_list", &args).unwrap(),
            "settled identity mismatch for {reader}"
        );
    }
}

/// Pisib's hydration scenario (0425c14a): a projected missing body beside a
/// present empty body (plus an undecodable non-UTF-8 body) in the same
/// `message_list`, then letting ONLY the missing blob bytes arrive and re-reading
/// in a fresh call with no second send or acknowledgement.
#[test]
fn message_guest_handles_missing_beside_empty_body_and_hydrates_on_arrival() {
    let fx = MessageFixture::new();
    let alice = fx.add_person("alice", &[]);
    let bob = fx.add_person("bob", &[]);

    // 1. Present empty body (`""`, blob IS stored in the pile).
    let (frag_empty, id_empty) = message::message_fragment(
        alice,
        &Recipient::Person(bob),
        "",
        point(1_700_000_100.0),
    );
    fx.commit_message(frag_empty);

    // 2. Missing body (projected handle whose bytes are NOT in the pile yet).
    let delayed_text = "arrived later from peer";
    let delayed_blob = delayed_text.to_owned().to_blob();
    let missing_handle: Inline<Handle<UTF8String>> = delayed_blob.get_handle();
    let frag_missing = message::envelope_fragment(
        alice,
        bob,
        missing_handle,
        point(1_700_000_200.0),
        None,
        None,
    );
    let id_missing = frag_missing.root().unwrap();
    fx.commit_message(frag_missing);

    // 3. Present non-UTF-8 body (bytes ARE stored, not valid UTF-8).
    let raw_non_utf8 = fx.put_raw_blob(vec![0xff, 0xfe, 0x80]);
    let bad_handle: Inline<Handle<UTF8String>> = raw_non_utf8.transmute();
    let frag_bad = message::envelope_fragment(
        alice,
        bob,
        bad_handle,
        point(1_700_000_300.0),
        None,
        None,
    );
    let id_bad = frag_bad.root().unwrap();
    fx.commit_message(frag_bad);

    let list_args = json!({"reader": "bob"});
    let before_guest = fx.call_guest(SYM_LIST, false, &list_args).unwrap();
    let before_hosted = fx.call_hosted("message_list", &list_args).unwrap();
    assert_eq!(before_guest, before_hosted);

    let lines: Vec<&str> = before_guest.text.lines().collect();
    assert_eq!(lines.len(), 3, "{}", before_guest.text);
    assert!(
        lines[0].contains(&format!("{id_bad:x}"))
            && lines[0].contains(&format!(
                "[text is not UTF-8: blake3:{}]",
                hex::encode(bad_handle.raw)
            )),
        "line 0: {}",
        lines[0]
    );
    assert!(
        lines[1].contains(&format!("{id_missing:x}"))
            && lines[1].contains(&format!(
                "[text not here yet: blake3:{}]",
                hex::encode(missing_handle.raw)
            )),
        "line 1: {}",
        lines[1]
    );
    assert!(
        lines[2].contains(&format!("{id_empty:x}")) && lines[2].ends_with("(unread) "),
        "present empty body must render empty rather than unavailable: {:?}",
        lines[2]
    );

    // Acknowledge the missing-body message while its bytes are still away.
    fx.call_guest(
        SYM_ACK,
        true,
        &json!({"id": format!("{id_missing:x}"), "by": "bob"}),
    )
    .unwrap();
    let foundations_before_hydration = fx.message_foundation_count();

    // Now ONLY the missing blob bytes arrive in the pile (zero new commits/sends/acks).
    let stored_handle = fx.put_text_blob(delayed_text);
    assert_eq!(stored_handle, missing_handle);
    assert_eq!(fx.message_foundation_count(), foundations_before_hydration);

    let after_guest = fx.call_guest(SYM_LIST, false, &list_args).unwrap();
    let after_hosted = fx.call_hosted("message_list", &list_args).unwrap();
    assert_eq!(after_guest, after_hosted);

    let after_lines: Vec<&str> = after_guest.text.lines().collect();
    assert!(
        after_lines[1].contains(&format!("{id_missing:x}"))
            && after_lines[1].contains("(read) arrived later from peer"),
        "hydrated line 1: {}",
        after_lines[1]
    );
    assert!(
        after_lines[2].contains(&format!("{id_empty:x}")) && after_lines[2].ends_with("(unread) "),
        "empty body still distinct and unread: {:?}",
        after_lines[2]
    );
}

#[test]
fn message_guest_handles_missing_profile_label_and_group_name_blobs() {
    let fx = MessageFixture::new();
    let reader = fx.add_person("reader", &[]);

    // Sender 1: person anchor with NO profile at all -> `[profile unavailable]`.
    let no_profile = genid().id;
    let frag_no_profile = entity! { ExclusiveId::force_ref(&no_profile) @
        metadata::tag: &KIND_PERSON_ID,
    };
    fx.commit_relations(frag_no_profile);

    // Sender 2: person whose profile label blob is missing -> `[label unavailable]`.
    let missing_label_person = genid().id;
    let absent_label_handle: Inline<Handle<UTF8String>> =
        "missing sender label".to_owned().to_blob().get_handle();
    let mut frag_missing_label = entity! { ExclusiveId::force_ref(&missing_label_person) @
        metadata::tag: &KIND_PERSON_ID,
    };
    frag_missing_label += entity! { _ @
        metadata::tag: &KIND_PERSON_PROFILE,
        rel_profile::of: missing_label_person,
        metadata::name: absent_label_handle,
    };
    fx.commit_relations(frag_missing_label);

    // Group whose snapshot name blob is missing -> `[group name unavailable]`.
    let missing_group = genid().id;
    let absent_group_name: Inline<Handle<UTF8String>> =
        "missing group name".to_owned().to_blob().get_handle();
    let mut frag_missing_group = entity! { ExclusiveId::force_ref(&missing_group) @
        metadata::tag: &KIND_GROUP,
    };
    let group_snap = entity! { _ @
        metadata::tag: &KIND_GROUP_SNAPSHOT,
        rel_group::snapshot_of: missing_group,
        metadata::name: absent_group_name,
        rel_group::member: reader,
    };
    let group_snap_id = group_snap.root().unwrap();
    frag_missing_group += group_snap;
    fx.commit_relations(frag_missing_group);

    let (m1, _) = message::message_fragment(
        no_profile,
        &Recipient::Person(reader),
        "from ghost",
        point(1_700_000_100.0),
    );
    let (m2, _) = message::message_fragment(
        missing_label_person,
        &Recipient::Person(reader),
        "from absent label",
        point(1_700_000_200.0),
    );
    let (m3, _) = message::message_fragment(
        no_profile,
        &Recipient::Group {
            anchor: missing_group,
            snapshot: group_snap_id,
            basis: GROUP_SNAPSHOT_BASIS_WITNESSED,
        },
        "to absent group name",
        point(1_700_000_300.0),
    );
    fx.commit_message(m1);
    fx.commit_message(m2);
    fx.commit_message(m3);

    // Resolve by exact 32-hex ID so Relations selector resolution skips the
    // incomplete peer anchors and reaches `person_label` / `recipient_label`.
    let args = json!({"reader": format!("{reader:x}")});
    let guest_out = fx.call_guest(SYM_LIST, false, &args).unwrap();
    let hosted_out = fx.call_hosted("message_list", &args).unwrap();
    assert_eq!(guest_out, hosted_out);
    assert!(guest_out.text.contains("[profile unavailable]"));
    assert!(guest_out.text.contains("[label unavailable]"));
    assert!(guest_out.text.contains("[group name unavailable]"));
}

#[test]
fn message_guest_recipient_disambiguation_and_partial_message_cover() {
    let fx = MessageFixture::new();
    let alice = fx.add_person("alice", &[]);
    let bob = fx.add_person("bob", &[]);

    // Retired namesake with forked profile must NOT veto a live group.
    let legacy = genid().id;
    let (mut frag_legacy, prof0, life0) = relations::person_fragment(
        legacy,
        ProfileInput {
            label: "legacy shared".to_owned(),
            aliases: vec!["shared".to_owned()],
            ..ProfileInput::default()
        },
    )
    .unwrap();
    for note in ["left", "right"] {
        frag_legacy += relations::profile_fragment(
            legacy,
            ProfileInput {
                label: "legacy shared".to_owned(),
                aliases: vec!["shared".to_owned()],
                note: Some(note.to_owned()),
                ..ProfileInput::default()
            },
            &[prof0],
        )
        .unwrap();
    }
    frag_legacy += relations::lifecycle_fragment(legacy, true, &[life0]);
    fx.commit_relations(frag_legacy);
    let (shared_group, _) = fx.add_group("shared", &[alice, bob]);

    let sent = fx
        .call_guest(
            SYM_SEND,
            true,
            &json!({"from": "alice", "to": "shared", "text": "live group wins"}),
        )
        .unwrap();
    assert!(sent.text.contains(&format!("{alice:x} -> {shared_group:x}:")));

    // Live person + live group sharing a name is ambiguous.
    let _live_clash = fx.add_person("clash", &[]);
    let _group_clash = fx.add_group("clash", &[alice]);
    let err = fx
        .call_guest(
            SYM_SEND,
            true,
            &json!({"from": "alice", "to": "clash", "text": "ambiguous"}),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("multiple recipients match 'clash'"), "{err}");

    // Partial Message cover (un-indexed raw foundation in Message):
    // `message_send` succeeds without requiring Message completeness and
    // `host_abi` surfaces the unread-foundation lag note for the written role
    // (same contract as `decisions_propose`), while `message_list` also
    // succeeds over resident messages and surfaces the unread note.
    let (lagging_frag, _) = message::message_fragment(
        alice,
        &Recipient::Person(bob),
        "unindexed message",
        point(1_700_000_900.0),
    );
    let unread_handle = fx.raw_commit_message(lagging_frag);

    let list_while_lagging = fx.call_guest(SYM_LIST, false, &json!({"reader": "bob"})).unwrap();
    assert!(
        list_while_lagging
            .notes
            .iter()
            .any(|n| n.contains(&unread_handle)),
        "expected unread handle {unread_handle} in list notes: {:?}",
        list_while_lagging.notes
    );
    assert!(!list_while_lagging.text.contains("unindexed message"));

    let before_send = fx.message_foundation_count();
    let sent_while_lagging = fx
        .call_guest(
            SYM_SEND,
            true,
            &json!({"from": "alice", "to": "bob", "text": "send succeeds under partial cover"}),
        )
        .unwrap();
    assert_eq!(fx.message_foundation_count(), before_send + 1);
    assert!(
        sent_while_lagging
            .notes
            .iter()
            .any(|n| n.contains(&unread_handle)),
        "expected unread handle {unread_handle} in send notes: {:?}",
        sent_while_lagging.notes
    );

    // Committing `sent_while_lagging` maintained Message downstream, so both
    // the previously lagging message and the new message are now visible with
    // zero unread notes.
    let list_after = fx.call_guest(SYM_LIST, false, &json!({"reader": "bob"})).unwrap();
    assert!(list_after.notes.is_empty(), "{:?}", list_after.notes);
    assert!(list_after.text.contains("unindexed message"));
    assert!(list_after.text.contains("send succeeds under partial cover"));
}

#[test]
fn message_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let rust_tc = RustToolchain::discover().expect("Rust toolchain must be installed");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let guests_dir = manifest_dir.join("../../guests");
    let kit_target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("message-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &kit_target,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let raw_lib = std::fs::read_to_string(guests_dir.join("message/src/lib.rs")).unwrap();
    let lib_src = raw_lib.replace(
        "#[path = \"../../../../faculties/src/schemas/message.rs\"]\n",
        "",
    );
    assert_ne!(lib_src, raw_lib, "guest lib.rs #[path] line moved");
    let schema_src =
        std::fs::read_to_string(manifest_dir.join("../../../faculties/src/schemas/message.rs"))
            .unwrap();

    let mut fx = MessageFixture::new();
    let _alice = fx.add_person("alice", &[]);
    let _bob = fx.add_person("bob", &[]);

    let (h_lib, h_schema) = fx
        .storage
        .with_store(|store, _signer, _runtime| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_schema: Inline<Handle<UTF8String>> =
                store.put(schema_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_schema))
        })
        .unwrap();

    let spec = RustBuildSpec {
        crate_root: "lib.rs",
        files: vec![
            RustSourceFile {
                path: "lib.rs",
                blob_handle: h_lib,
            },
            RustSourceFile {
                path: "message_schema.rs",
                blob_handle: h_schema,
            },
        ],
        exports: vec![
            FacultyExportSpec::host_bytes(SYM_SEND),
            FacultyExportSpec::host_bytes(SYM_LIST),
            FacultyExportSpec::host_bytes(SYM_ACK),
            FacultyExportSpec::host_bytes(SYM_ACK_ALL),
        ],
        kit: Some(&kit),
    };
    let inputs =
        rust_build_input_resource(&rust_tc.version, &rust_tc.target_triple, &spec).unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let compiled = compile_verified_sources(
        &rust_tc,
        inputs,
        &spec,
        &[("lib.rs", lib_src), ("message_schema.rs", schema_src)],
        scratch.path(),
    )
    .expect("compile message guest via default erlkonig-guest RustDepKit");

    let loaded = LoadedFaculty::load_verified_bytes(
        inputs,
        compiled.artifact_resource,
        &compiled.bytes,
    )
    .unwrap();

    fx.guest = loaded;
    let sent = fx
        .call_guest(
            SYM_SEND,
            true,
            &json!({"from": "alice", "to": "bob", "text": "compiled from default kit"}),
        )
        .unwrap();
    let id = parse_sent_id(&sent.text);
    let listed = fx.call_guest(SYM_LIST, false, &json!({"reader": "bob"})).unwrap();
    assert!(listed.text.contains(&id));
    assert!(listed.text.contains("compiled from default kit"));
    let acked = fx
        .call_guest(SYM_ACK, true, &json!({"id": id, "by": "bob"}))
        .unwrap();
    assert!(acked.text.starts_with("Marked "));
}

#[test]
fn message_guest_list_truncation_and_zero_limit_match_hosted() {
    let fx = MessageFixture::new();
    let alice = fx.add_person("alice", &[]);
    let bob = fx.add_person("bob", &[]);

    // Empty inbox: limit=0 reports "No messages.\n" with no truncation footer.
    for args in [
        json!({"reader": "bob", "limit": 0}),
        json!({"reader": "bob", "unread": true, "limit": 0}),
    ] {
        let g = fx.call_guest(SYM_LIST, false, &args).unwrap();
        let h = fx.call_hosted("message_list", &args).unwrap();
        assert_eq!(g, h, "{args}");
        assert_eq!(g.text, "No messages.\n");
    }

    // Three messages to Bob: m1 (will be read), m2 (unread), m3 (unread self-mail).
    let (m1_frag, m1_id) = message::message_fragment(
        alice,
        &Recipient::Person(bob),
        "first",
        point(1_700_000_100.0),
    );
    fx.commit_message(m1_frag);
    let (m2_frag, _) = message::message_fragment(
        alice,
        &Recipient::Person(bob),
        "second",
        point(1_700_000_200.0),
    );
    fx.commit_message(m2_frag);
    let (m3_frag, _) = message::message_fragment(
        bob,
        &Recipient::Person(bob),
        "self-note",
        point(1_700_000_300.0),
    );
    fx.commit_message(m3_frag);
    fx.call_guest(
        SYM_ACK,
        true,
        &json!({"id": format!("{m1_id:x}"), "by": "bob"}),
    )
    .unwrap();

    for args in [
        json!({"reader": "bob", "unread": false, "limit": 1}),
        json!({"reader": "bob", "unread": false, "limit": 2}),
        json!({"reader": "bob", "unread": false, "limit": 3}),
        json!({"reader": "bob", "unread": false, "limit": 0}),
        json!({"reader": "bob", "unread": true, "limit": 1}),
        json!({"reader": "bob", "unread": true, "limit": 2}),
        json!({"reader": "bob", "unread": true, "limit": 0}),
    ] {
        let g = fx.call_guest(SYM_LIST, false, &args).unwrap();
        let h = fx.call_hosted("message_list", &args).unwrap();
        assert_eq!(g, h, "mismatch for {args}");
    }

    let capped = fx
        .call_guest(SYM_LIST, false, &json!({"reader": "bob", "limit": 2}))
        .unwrap();
    assert_eq!(capped.text.lines().count(), 3, "{}", capped.text);
    assert!(
        capped.text.ends_with(
            "(showing newest 2 matching message(s); more exist — pass a larger limit or limit=0 for all)\n"
        ),
        "{}",
        capped.text
    );

    // Exact fit on unread=true (2 unread, 1 older read) must not emit truncation.
    let unread_exact = fx
        .call_guest(
            SYM_LIST,
            false,
            &json!({"reader": "bob", "unread": true, "limit": 2}),
        )
        .unwrap();
    assert_eq!(unread_exact.text.lines().count(), 2, "{}", unread_exact.text);
    assert!(!unread_exact.text.contains("(showing "), "{}", unread_exact.text);

    // limit=0 returns all 3 matching messages with no truncation footer.
    let all_zero = fx
        .call_guest(SYM_LIST, false, &json!({"reader": "bob", "limit": 0}))
        .unwrap();
    assert_eq!(all_zero.text.lines().count(), 3, "{}", all_zero.text);
    assert!(!all_zero.text.contains("(showing "), "{}", all_zero.text);

    // Partial cover (un-indexed foundation) + limit=1 surfaces BOTH the missing-foundation note
    // and the truncation footer, matching hosted byte-for-byte.
    let (lagging_frag, _) = message::message_fragment(
        alice,
        &Recipient::Person(bob),
        "lagging",
        point(1_700_000_400.0),
    );
    let unread_handle = fx.raw_commit_message(lagging_frag);
    for args in [
        json!({"reader": "bob", "unread": true, "limit": 1}),
        json!({"reader": "bob", "unread": true, "limit": 2}),
        json!({"reader": "bob", "unread": true, "limit": 0}),
    ] {
        let g = fx.call_guest(SYM_LIST, false, &args).unwrap();
        let h = fx.call_hosted("message_list", &args).unwrap();
        assert_eq!(g.text, h.text, "partial-cover text mismatch for {args}");
        assert!(
            g.notes.iter().any(|n| n.contains(&unread_handle)),
            "expected missing foundation {unread_handle} in guest {:?}",
            g.notes
        );
        assert!(
            h.notes.iter().any(|n| n.contains(&unread_handle)),
            "expected missing foundation {unread_handle} in hosted {:?}",
            h.notes
        );
    }
    let partial_capped = fx
        .call_guest(
            SYM_LIST,
            false,
            &json!({"reader": "bob", "unread": true, "limit": 1}),
        )
        .unwrap();
    assert!(
        partial_capped.text.ends_with(
            "(showing newest 1 matching message(s); more exist — pass a larger limit or limit=0 for all)\n"
        ),
        "{}",
        partial_capped.text
    );
}

#[test]
fn message_guest_truncation_lookahead_edge_cases_match_hosted() {
    use faculties::schemas::message::{local, KIND_MESSAGE_ID};

    let fx = MessageFixture::new();
    let alice = fx.add_person("alice", &[]);
    let bob = fx.add_person("bob", &[]);

    // 1. Single direct self-mail appears twice in `ranked` (inbox + outbox),
    //    yet at limit=1, unread=false it is an exact fit with NO truncation footer.
    let (self_frag, _self_id) = message::message_fragment(
        bob,
        &Recipient::Person(bob),
        "only self-mail",
        point(1_700_000_300.0),
    );
    fx.commit_message(self_frag);

    let solo_args = json!({"reader": "bob", "unread": false, "limit": 1});
    let solo_g = fx.call_guest(SYM_LIST, false, &solo_args).unwrap();
    let solo_h = fx.call_hosted("message_list", &solo_args).unwrap();
    assert_eq!(solo_g, solo_h);
    assert_eq!(solo_g.text.lines().count(), 1, "{}", solo_g.text);
    assert!(solo_g.text.contains("(unread) only self-mail"), "{}", solo_g.text);
    assert!(!solo_g.text.contains("(showing "), "{}", solo_g.text);

    // 2. An older malformed envelope lacking a typed `body` fact must NOT trigger
    //    the truncation footer at limit=1.
    let bodyless_id = genid().id;
    let bodyless = entity! { ExclusiveId::force_ref(&bodyless_id) @
        metadata::tag: &KIND_MESSAGE_ID,
        local::from: alice,
        local::to: bob,
        metadata::created_at: point(1_700_000_250.0),
    };
    fx.commit_message(bodyless);

    let bodyless_g = fx.call_guest(SYM_LIST, false, &solo_args).unwrap();
    let bodyless_h = fx.call_hosted("message_list", &solo_args).unwrap();
    assert_eq!(bodyless_g, bodyless_h);
    assert_eq!(bodyless_g.text.lines().count(), 1, "{}", bodyless_g.text);
    assert!(!bodyless_g.text.contains("(showing "), "{}", bodyless_g.text);

    // 3. Adding an older qualifying envelope whose body bytes are unavailable
    //    DOES trigger the truncation footer at limit=1 (even though the next
    //    raw candidate in `ranked` is the duplicate self-mail witness, and
    //    without fetching/failing on the missing blob).
    let missing_handle: Inline<Handle<UTF8String>> =
        "never arrived".to_owned().to_blob().get_handle();
    let missing_frag = message::envelope_fragment(
        alice,
        bob,
        missing_handle,
        point(1_700_000_200.0),
        None,
        None,
    );
    let older_id = missing_frag.root().unwrap();
    fx.commit_message(missing_frag);

    for args in [
        json!({"reader": "bob", "unread": false, "limit": 1}),
        json!({"reader": "bob", "unread": true, "limit": 1}),
    ] {
        let g = fx.call_guest(SYM_LIST, false, &args).unwrap();
        let h = fx.call_hosted("message_list", &args).unwrap();
        assert_eq!(g, h, "{args}");
        assert_eq!(g.text.lines().count(), 2, "{}", g.text);
        assert!(
            g.text.ends_with(
                "(showing newest 1 matching message(s); more exist — pass a larger limit or limit=0 for all)\n"
            ),
            "{}",
            g.text
        );
    }

    // 4. Acknowledging only the older incoming message removes the footer for
    //    unread=true, limit=1 while keeping it for unread=false, limit=1.
    fx.call_guest(
        SYM_ACK,
        true,
        &json!({"id": format!("{older_id:x}"), "by": "bob"}),
    )
    .unwrap();

    let unread_after_g = fx
        .call_guest(
            SYM_LIST,
            false,
            &json!({"reader": "bob", "unread": true, "limit": 1}),
        )
        .unwrap();
    let unread_after_h = fx
        .call_hosted(
            "message_list",
            &json!({"reader": "bob", "unread": true, "limit": 1}),
        )
        .unwrap();
    assert_eq!(unread_after_g, unread_after_h);
    assert_eq!(unread_after_g.text.lines().count(), 1, "{}", unread_after_g.text);
    assert!(!unread_after_g.text.contains("(showing "), "{}", unread_after_g.text);

    let all_after_g = fx.call_guest(SYM_LIST, false, &solo_args).unwrap();
    let all_after_h = fx.call_hosted("message_list", &solo_args).unwrap();
    assert_eq!(all_after_g, all_after_h);
    assert!(
        all_after_g.text.ends_with(
            "(showing newest 1 matching message(s); more exist — pass a larger limit or limit=0 for all)\n"
        ),
        "{}",
        all_after_g.text
    );
}
