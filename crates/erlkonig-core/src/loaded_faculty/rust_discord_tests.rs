//! Pure-pile Discord faculty tools (`discord_auth_status`, `discord_read`,
//! `discord_say`, `discord_exclusive_status`, `discord_exclusive_end`) as a
//! native Rust guest (`guests/discord`), verified byte-for-byte against hosted
//! `faculties::discord::mcp::Discord`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{Result, anyhow};
use faculties::discord::{self as discord_model, mcp as hosted_mcp};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::relations::{self as relations_model, ProfileInput};
use faculties::schemas::archive::archive;
use faculties::schemas::discord::{DEFAULT_SCOPE_ID as DISCORD, discord};
use faculties::schemas::files::{KIND_FILE, file as file_attrs};
use faculties::schemas::relations::{DEFAULT_SCOPE_ID as RELATIONS, KIND_PERSON_ID};
use faculties::storage::Storage;
use hifitime::{Duration as HifiDuration, Epoch};
use serde_json::{Value, json};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::{RawBytes, SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
use triblespace::prelude::{ExclusiveId, Fragment, Id, Inline, TryToInline, genid};

use super::*;
use crate::faculty_artifact::{FacultyExportSpec, LoadedFaculty, artifact_resource};
use crate::rust_faculty::{
    DEFAULT_RUST_GUEST_DIRECT_CRATES, DEFAULT_RUST_GUEST_PACKAGE, RustBuildSpec, RustDepKit,
    RustSourceFile, RustToolchain, build_input_resource as rust_build_input_resource,
    compile_verified_sources,
};

const SYM_AUTH_STATUS: &str = "erlkonig_discord_auth_status";
const SYM_READ: &str = "erlkonig_discord_read";
const SYM_SAY: &str = "erlkonig_discord_say";
const SYM_EXCLUSIVE_STATUS: &str = "erlkonig_discord_exclusive_status";
const SYM_EXCLUSIVE_END: &str = "erlkonig_discord_exclusive_end";

const SYM_SEARCH: &str = "erlkonig_discord_search";
const ALL_SYMBOLS: [&str; 6] = [
    SYM_AUTH_STATUS,
    SYM_READ,
    SYM_SEARCH,
    SYM_SAY,
    SYM_EXCLUSIVE_STATUS,
    SYM_EXCLUSIVE_END,
];

pub(super) static DISCORD_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-discord-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-discord-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_discord_guest.dylib"
    } else {
        "liberlkonig_discord_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

fn epoch_point(epoch: Epoch) -> Inline<NsTAIInterval> {
    (epoch, epoch).try_to_inline().unwrap()
}

fn id_from_byte(b: u8) -> Id {
    Id::new([b; 16]).unwrap()
}

struct DiscordFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    discord_source: Collection<SimpleArchive>,
    relations_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Discord,
    hosted_ops: discord_model::Discord,
    guest_host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

impl DiscordFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let (discord_source, relations_source) = storage
            .with_store(|store, signer, _| {
                let policy = private_policy(signer.verifying_key());
                let d = store
                    .collection("discord-guest", policy.clone())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let r = store
                    .collection("relations-guest", policy)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok((d, r))
            })
            .unwrap();

        let collections = BTreeMap::from([
            (DISCORD, discord_source.into()),
            (RELATIONS, relations_source.into()),
        ]);
        let scoped = storage.with_collections(collections);
        let hosted = hosted_mcp::Discord::with_storage(scoped.clone());
        let hosted_ops = discord_model::Discord::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xD5; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &DISCORD_IMAGE),
            &DISCORD_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: scoped.clone(),
            discord_source,
            relations_source,
            hosted,
            hosted_ops,
            guest_host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([DISCORD, RELATIONS]),
                allowed_write_roles: BTreeSet::from([DISCORD]),
                scoped_storage: scoped,
            },
            guest,
        }
    }

    fn commit_to(&self, collection: Collection<SimpleArchive>, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(collection, fragment)?;
                writer.ensure_downstream(collection)?;
                Ok(())
            })
            .unwrap();
    }

    fn commit_discord(&self, fragment: Fragment) {
        self.commit_to(self.discord_source, fragment);
    }

    fn commit_relations(&self, fragment: Fragment) {
        self.commit_to(self.relations_source, fragment);
    }

    fn raw_commit_discord(&self, fragment: Fragment) -> String {
        self.storage
            .with_store(|store, signer, _| {
                let handle = store
                    .commit(self.discord_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(hex::encode(handle.data().raw))
            })
            .unwrap()
    }

    fn discord_foundation_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot().map_err(|e| anyhow!("{e:?}"))?;
                let admitted = self
                    .discord_source
                    .admitted(&snap)
                    .map_err(|e| anyhow!("{e:?}"))?;
                Ok(admitted.len())
            })
            .unwrap()
    }

    fn add_person(&self, label: &str, alias: Option<&str>, retired: bool) -> Id {
        let mut input = ProfileInput {
            label: label.to_owned(),
            ..Default::default()
        };
        if let Some(a) = alias {
            input.aliases = vec![a.to_owned()];
        }
        let anchor = genid().id;
        let mut frag = entity! { ExclusiveId::force_ref(&anchor) @ metadata::tag: &KIND_PERSON_ID };
        frag += relations_model::profile_fragment(anchor, input, &[]).unwrap();
        frag += relations_model::lifecycle_fragment(anchor, retired, &[]);
        self.commit_relations(frag);
        anchor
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
                other => panic!("unexpected hosted Discord output part: {other:?}"),
            }
            Ok(())
        };
        self.hosted.call(
            tool,
            Bytes::from_source(serde_json::to_vec(args)?),
            &mut Out::new(&mut emit),
        )?;
        Ok(rendered)
    }

    fn call_guest_scoped(
        &self,
        symbol: &str,
        allowed_roles: BTreeSet<Id>,
        allowed_write_roles: BTreeSet<Id>,
        args: &Value,
    ) -> Result<Rendered> {
        let host = ScopedWorkspaceHost {
            workspace_id: self.guest_host.workspace_id,
            allowed_roles,
            allowed_write_roles,
            scoped_storage: self.guest_host.scoped_storage.clone(),
        };
        let mut rendered = Rendered {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut emit = |part| {
            match part {
                Part::Text { text } => rendered.text.push_str(&text),
                Part::Note { text } => rendered.notes.push(text),
                other => panic!("unexpected guest Discord output part: {other:?}"),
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

    fn call_guest(&self, symbol: &str, args: &Value) -> Result<Rendered> {
        self.call_guest_scoped(
            symbol,
            self.guest_host.allowed_roles.clone(),
            self.guest_host.allowed_write_roles.clone(),
            args,
        )
    }

    fn assert_parity(&self, symbol: &str, hosted_tool: &str, args: &Value) -> Rendered {
        let hosted = self
            .call_hosted(hosted_tool, args)
            .unwrap_or_else(|e| panic!("hosted {hosted_tool} failed on {args}: {e:#}"));
        let guest = self
            .call_guest(symbol, args)
            .unwrap_or_else(|e| panic!("guest {symbol} failed on {args}: {e:#}"));
        assert_eq!(
            guest, hosted,
            "parity mismatch for {hosted_tool}({args}):\n--- guest ---\n{}\n--- hosted ---\n{}",
            guest.text, hosted.text
        );
        guest
    }
}

#[test]
fn discord_guest_auth_status_and_read_match_hosted_byte_for_byte() {
    let fx = DiscordFixture::new();

    // 1. Auth status: unset -> settled -> unsettled (forked) -> reconciled settled.
    let unset = fx.assert_parity(SYM_AUTH_STATUS, "discord_auth_status", &json!({}));
    assert!(unset.text.contains("Discord authentication: unset"));

    let sec_a = id_from_byte(0xA1);
    let rev_a_frag = discord_model::auth_fragment(sec_a, []);
    let rev_a = rev_a_frag.root().unwrap();
    fx.commit_discord(rev_a_frag);
    let settled = fx.assert_parity(SYM_AUTH_STATUS, "discord_auth_status", &json!({}));
    assert!(settled.text.contains("Discord authentication: settled"));
    assert!(settled.text.contains(&format!("{sec_a:X}")));

    let sec_b = id_from_byte(0xB2);
    let rev_b_frag = discord_model::auth_fragment(sec_b, []);
    let rev_b = rev_b_frag.root().unwrap();
    fx.commit_discord(rev_b_frag);
    let forked = fx.assert_parity(SYM_AUTH_STATUS, "discord_auth_status", &json!({}));
    assert!(forked.text.contains("Discord authentication: unsettled"));

    let rev_c_frag = discord_model::auth_fragment(sec_b, [rev_a, rev_b]);
    fx.commit_discord(rev_c_frag);
    let reconciled = fx.assert_parity(SYM_AUTH_STATUS, "discord_auth_status", &json!({}));
    assert!(reconciled.text.contains("Discord authentication: settled"));

    // 2. Empty `discord_read` (global and channel-scoped).
    fx.assert_parity(SYM_READ, "discord_read", &json!({}));
    fx.assert_parity(SYM_READ, "discord_read", &json!({"channel_id": "1001"}));

    // 3. Seed messages:
    //    - msg1 in channel 1001 with long text (to test 60-char reply snippet truncation)
    //      and TWO attachments: one with stored content + name, and one with NO stored content
    //      and NO name (Pisib's `2247bd60` parity case!).
    //    - msg2 in channel 1001 replying to msg1, with an edit and two divergent latest
    //      observations + an unstored reply target.
    //    - msg3 in channel 2002 (voice presence joined) + exclusive voice message in 2002.
    let ch1_frag = discord_model::channel_fragment("1001").unwrap();
    let ch1 = ch1_frag.root().unwrap();
    let ch2_frag = discord_model::channel_fragment("2002").unwrap();
    let ch2 = ch2_frag.root().unwrap();

    let u1_frag = discord_model::user_fragment("7001").unwrap();
    let u1 = u1_frag.root().unwrap();
    let u2_frag = discord_model::user_fragment("7002").unwrap();
    let u2 = u2_frag.root().unwrap();

    let mut seed = Fragment::empty();
    seed += ch1_frag;
    seed += ch2_frag;
    seed += u1_frag;
    seed += u2_frag;
    // User 1 has two observed profile names -> must render joined "Alice / Ally".
    // User 2 has no profile name -> must render external id "7002".
    let n1a = seed.put("Alice".to_owned());
    let n1b = seed.put("Ally".to_owned());
    seed += entity! { _ @ metadata::tag: discord::kind_user_profile, discord::user: u1, archive::author_name: n1a };
    seed += entity! { _ @ metadata::tag: discord::kind_user_profile, discord::user: u1, archive::author_name: n1b };

    let t1 = Epoch::from_gregorian_str("2026-12-22T20:00:00Z").unwrap();
    let t2 = Epoch::from_gregorian_str("2026-12-22T20:05:00.125Z").unwrap();
    let t2_edit = Epoch::from_gregorian_str("2026-12-22T20:06:00Z").unwrap();
    let t3 = Epoch::from_gregorian_str("2026-12-22T20:10:00Z").unwrap();

    // Message 1 with two attachments (one stored, one missing name & stored content).
    let m1_anchor_frag = discord_model::message_anchor_fragment("9001").unwrap();
    let m1_anchor = m1_anchor_frag.root().unwrap();
    seed += m1_anchor_frag;

    let att1_bytes = seed.put::<RawBytes, _>(b"hello-attachment".to_vec());
    let att1_file = entity! { _ @ metadata::tag: &KIND_FILE, file_attrs::content: att1_bytes };
    let att1_file_id = att1_file.root().unwrap();
    let att1_name = seed.put("notes.txt".to_owned());
    let att1 = entity! { _ @
        metadata::tag: archive::kind_attachment,
        archive::attachment_name: att1_name,
        archive::attachment_file: att1_file_id,
    };
    let att1_id = att1.root().unwrap();

    let att2_id = id_from_byte(0x52);
    let att2 =
        entity! { ExclusiveId::force_ref(&att2_id) @ metadata::tag: archive::kind_attachment };

    let m1_text = seed.put(
        "A rather long first message with   multiple   spaces so that the reply snippet definitely truncates past sixty characters cleanly."
            .to_owned(),
    );
    let m1_obs = entity! { _ @
        metadata::tag: archive::kind_message,
        discord::message: m1_anchor,
        discord::channel: ch1,
        archive::author: u1,
        archive::content: m1_text,
        metadata::created_at: epoch_point(t1),
        archive::attachment: att1_id,
        archive::attachment: att2_id,
    };
    seed += att1_file;
    seed += att1;
    seed += att2;
    seed += m1_obs;

    // Message 2 replying to Message 1 + unstored Message 9999, with two divergent edits at t2_edit.
    let m2_anchor_frag = discord_model::message_anchor_fragment("9002").unwrap();
    let m2_anchor = m2_anchor_frag.root().unwrap();
    let m_missing_frag = discord_model::message_anchor_fragment("9999").unwrap();
    let m_missing = m_missing_frag.root().unwrap();
    seed += m2_anchor_frag;
    seed += m_missing_frag;

    let m2_v1 = seed.put("Edit version A".to_owned());
    let m2_v2 = seed.put("Edit version B".to_owned());
    seed += entity! { _ @
        metadata::tag: archive::kind_message,
        discord::message: m2_anchor,
        discord::channel: ch1,
        archive::author: u2,
        archive::content: m2_v1,
        metadata::created_at: epoch_point(t2),
        archive::edited_at: epoch_point(t2_edit),
        archive::reply_to: m1_anchor,
        archive::reply_to: m_missing,
    };
    seed += entity! { _ @
        metadata::tag: archive::kind_message,
        discord::message: m2_anchor,
        discord::channel: ch1,
        archive::author: u2,
        archive::content: m2_v2,
        metadata::created_at: epoch_point(t2),
        archive::edited_at: epoch_point(t2_edit),
        archive::reply_to: m1_anchor,
    };

    // Message 3: voice presence joined notice in channel 2002.
    let m3_anchor = id_from_byte(0x63);
    let empty_text = seed.put(String::new());
    seed +=
        entity! { ExclusiveId::force_ref(&m3_anchor) @ metadata::tag: discord::kind_voice_joined };
    seed += entity! { _ @
        metadata::tag: archive::kind_message,
        discord::message: m3_anchor,
        discord::channel: ch2,
        archive::author: u1,
        archive::content: empty_text,
        metadata::created_at: epoch_point(t3),
    };

    fx.commit_discord(seed);

    // Check global read, channel-filtered read, `since` (with offset & Z), `limit`, and `descending`.
    let all = fx.assert_parity(SYM_READ, "discord_read", &json!({"limit": 0}));
    assert!(all.text.contains("Alice / Ally"));
    assert!(all.text.contains("notes.txt"));
    assert!(all.text.contains("(no name); content (no stored content)"));
    assert!(all.text.contains("[DIVERGENT "));
    assert!(all.text.contains("reply to id=9001 by Alice / Ally:"));
    assert!(all.text.contains("reply to id=9999, not stored here"));
    assert!(all.text.contains("joined the voice channel"));

    fx.assert_parity(
        SYM_READ,
        "discord_read",
        &json!({"channel_id": "1001", "descending": true, "limit": 2}),
    );
    fx.assert_parity(
        SYM_READ,
        "discord_read",
        &json!({"since": "2026-12-22T20:05:00Z", "limit": 10}),
    );
    fx.assert_parity(
        SYM_READ,
        "discord_read",
        &json!({"since": "2026-12-22T21:05:00+01:00", "descending": true}),
    );
}

#[test]
fn discord_guest_say_stages_exact_request_visible_to_hosted_unsettled_speech() {
    let fx = DiscordFixture::new();

    // 1. Plain say with direction, cfg_scale, guild, and persona.
    let res1 = fx
        .call_guest(
            SYM_SAY,
            &json!({
                "channel_id": "3001",
                "guild": "4001",
                "text": "Good evening from Harbor @-",
                "persona": "speaker-one",
                "options": {
                    "direction": "Warm and unhurried",
                    "cfg_scale": 1.5
                }
            }),
        )
        .unwrap();
    assert!(res1.text.starts_with("queued say request "));
    assert!(res1.text.ends_with(" for voice channel 3001\n"));

    // 2. Say with `clear_direction: true` and `cfg_scale: 1.0`.
    let res2 = fx
        .call_guest(
            SYM_SAY,
            &json!({
                "channel_id": "3001",
                "text": "Clear direction test",
                "persona": "speaker-one",
                "options": {
                    "clear_direction": true,
                    "cfg_scale": 1.0
                }
            }),
        )
        .unwrap();
    assert!(res2.text.starts_with("queued say request "));

    // Verify both staged requests through hosted `unsettled_speech` (Astra's `52dd03b4` check!).
    let pending = fx
        .hosted_ops
        .unsettled_speech(&faculties::discord::SayPlace::channel("3001"))
        .unwrap();
    assert_eq!(
        pending.len(),
        2,
        "expected 2 unsettled say requests, got {pending:?}"
    );
    let first = pending
        .iter()
        .find(|p| p.text == "Good evening from Harbor @-")
        .expect("first say request visible to hosted unsettled_speech");
    assert_eq!(
        first.options.direction.as_deref(),
        Some("Warm and unhurried")
    );
    assert!(!first.options.clear_direction);
    assert_eq!(first.options.cfg_scale, Some(1.5));
    assert!(res1.text.contains(&format!("{:X}", first.request)));

    let second = pending
        .iter()
        .find(|p| p.text == "Clear direction test")
        .expect("second say request visible to hosted unsettled_speech");
    assert_eq!(second.options.direction, None);
    assert!(second.options.clear_direction);
    assert_eq!(second.options.cfg_scale, Some(1.0));
    assert!(res2.text.contains(&format!("{:X}", second.request)));
}

/// A say for a room stages a request the hosted room speaker reads, and no
/// voice channel's; a say at two places or none is refused like hosted
/// `SayPlace`.
#[test]
fn discord_guest_say_to_a_room_reaches_only_that_room() {
    let fx = DiscordFixture::new();
    let said = fx
        .call_guest(
            SYM_SAY,
            &json!({"room": "living-room", "text": "Tea is ready.", "persona": "speaker-one"}),
        )
        .unwrap();
    assert!(
        said.text.ends_with(" for room living-room\n"),
        "{}",
        said.text
    );
    let room = faculties::discord::SayPlace::Room("living-room".to_owned());
    let pending = fx.hosted_ops.unsettled_speech(&room).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].text, "Tea is ready.");
    assert!(said.text.contains(&format!("{:X}", pending[0].request)));
    assert!(
        fx.hosted_ops
            .unsettled_speech(&faculties::discord::SayPlace::channel("3001"))
            .unwrap()
            .is_empty()
    );
    for both_or_neither in [
        json!({"room": "living-room", "channel_id": "3001", "text": "x", "persona": "p"}),
        json!({"text": "x", "persona": "p"}),
        json!({"room": "living room", "text": "x", "persona": "p"}),
        json!({"room": "living-room", "guild": "4001", "text": "x", "persona": "p"}),
    ] {
        assert!(
            fx.call_guest(SYM_SAY, &both_or_neither).is_err(),
            "{both_or_neither}"
        );
    }
}

#[test]
fn discord_guest_exclusive_status_and_end_match_hosted_and_astra_semantics() {
    let fx = DiscordFixture::new();
    let alice = fx.add_person("Alice", Some("ali"), false);
    let bob = fx.add_person("Bob", None, false);
    let _retired = fx.add_person("Retired Voice", None, true);

    // Empty status matches hosted byte-for-byte.
    let empty = fx.assert_parity(SYM_EXCLUSIVE_STATUS, "discord_exclusive_status", &json!({}));
    assert_eq!(
        empty.text,
        "(no exclusive voice period: voice notifies everyone)\n"
    );

    // Seed four exclusive periods in channel 5001:
    //  1. Active applied period for Alice (started 10m ago, ends +1h) with 1 exclusive line
    //  2. Queued FUTURE period for Alice (starts +2h, ends +3h, not applied) -> must ALSO end on `exclusive_end`!
    //  3. Active applied period for Bob (started 5m ago, ends +1h) -> must stay INTACT when Alice ends hers!
    //  4. Already-ended unapplied period for Alice (started -2h, ended -1h)
    let now = Epoch::now().unwrap();
    let (p_alice_act_frag, p_alice_act) = discord_model::exclusive_request_fragment(
        "5001",
        alice,
        now - HifiDuration::from_seconds(600.0),
        now + HifiDuration::from_seconds(3600.0),
    )
    .unwrap();
    let publisher = discord_model::publisher_id(b"test-publisher-key");
    let (p_alice_app_frag, _) = discord_model::exclusive_applied_fragment(
        p_alice_act,
        "888001",
        publisher,
        now - HifiDuration::from_seconds(590.0),
    )
    .unwrap();
    let (p_alice_future_frag, p_alice_future) = discord_model::exclusive_request_fragment(
        "5002",
        alice,
        now + HifiDuration::from_seconds(7200.0),
        now + HifiDuration::from_seconds(10800.0),
    )
    .unwrap();
    let (p_bob_frag, p_bob) = discord_model::exclusive_request_fragment(
        "5001",
        bob,
        now - HifiDuration::from_seconds(300.0),
        now + HifiDuration::from_seconds(3600.0),
    )
    .unwrap();
    let (p_bob_app_frag, _) = discord_model::exclusive_applied_fragment(
        p_bob,
        "888001",
        publisher,
        now - HifiDuration::from_seconds(290.0),
    )
    .unwrap();
    let (p_alice_past_frag, _) = discord_model::exclusive_request_fragment(
        "5001",
        alice,
        now - HifiDuration::from_seconds(7200.0),
        now - HifiDuration::from_seconds(3600.0),
    )
    .unwrap();

    let mut frag = Fragment::empty();
    frag += p_alice_act_frag;
    frag += p_alice_app_frag;
    frag += p_alice_future_frag;
    frag += p_bob_frag;
    frag += p_bob_app_frag;
    frag += p_alice_past_frag;
    // One exclusive message line published inside `p_alice_act`.
    frag += entity! { _ @
        metadata::tag: discord::kind_exclusive_message,
        discord::exclusive_period: p_alice_act,
    };
    fx.commit_discord(frag);

    // Status before ending matches hosted byte-for-byte!
    let before = fx.assert_parity(SYM_EXCLUSIVE_STATUS, "discord_exclusive_status", &json!({}));
    assert!(
        before
            .text
            .contains("active: channel 5001 notifies only Alice")
    );
    assert!(before.text.contains("1 line(s) published in it"));
    assert!(before.text.contains("requested: channel 5002 for Alice"));
    assert!(before.text.contains("ended: channel 5001 for Alice"));

    // End Alice's active period in channel 5001 (using alias "ali"): `p_alice_act`
    // ends while Bob's `p_bob` stays active!
    let before_count = fx.discord_foundation_count();
    let ended = fx
        .call_guest(
            SYM_EXCLUSIVE_END,
            &json!({"channel_id": "5001", "persona": "ali"}),
        )
        .unwrap();
    assert!(ended.text.contains(&format!("period {p_alice_act:X}")));
    assert!(!ended.text.contains(&format!("period {p_bob:X}")));
    let after_first_end = fx.discord_foundation_count();
    assert_eq!(after_first_end, before_count + 1);

    // Repeat `exclusive_end` in channel 5001 for Alice: NO active period remains,
    // byte-for-byte identical to hosted, and ZERO new commits! (Astra `52dd03b4`)
    let repeat_guest = fx
        .call_guest(
            SYM_EXCLUSIVE_END,
            &json!({"channel_id": "5001", "persona": "ali"}),
        )
        .unwrap();
    let repeat_hosted = fx
        .call_hosted(
            "discord_exclusive_end",
            &json!({"channel_id": "5001", "persona": "ali"}),
        )
        .unwrap();
    assert_eq!(repeat_guest, repeat_hosted);
    assert_eq!(
        repeat_guest.text,
        "ali has no active exclusive voice period in channel 5001\n"
    );
    assert_eq!(fx.discord_foundation_count(), after_first_end);

    // End Alice's queued FUTURE period in channel 5002 (`start > now`, unapplied):
    // `exclusive_end` matches hosted `operations.rs:1334` (`end > now && recipient`),
    // recording an end record whose clamped effective end becomes `start`.
    let ended_future = fx
        .call_guest(
            SYM_EXCLUSIVE_END,
            &json!({"channel_id": "5002", "persona": "ali"}),
        )
        .unwrap();
    assert!(
        ended_future
            .text
            .contains(&format!("period {p_alice_future:X}"))
    );
    assert_eq!(fx.discord_foundation_count(), after_first_end + 1);

    // Status after ending matches hosted byte-for-byte across both channels;
    // Bob's period in 5001 stays active and `p_alice_future` carries `ended by`!
    let after = fx.assert_parity(SYM_EXCLUSIVE_STATUS, "discord_exclusive_status", &json!({}));
    assert!(
        after
            .text
            .contains("active: channel 5001 notifies only Bob")
    );
    assert!(
        after
            .text
            .contains("ended: channel 5001 notified only Alice")
    );
    assert!(
        after
            .text
            .contains(&format!("period {p_alice_future:X}, ended by "))
    );
}

#[test]
fn discord_guest_partial_cover_refusals_and_read_only_pin() {
    let fx = DiscordFixture::new();
    let _alice = fx.add_person("Alice", None, false);
    let _retired = fx.add_person("Retired", None, true);

    // Read-only invocation refuses `discord_say` and `discord_exclusive_end` with zero writes.
    let before = fx.discord_foundation_count();
    assert!(
        fx.call_guest_scoped(
            SYM_SAY,
            BTreeSet::from([DISCORD]),
            BTreeSet::new(),
            &json!({"channel_id": "3001", "text": "hi", "persona": "Alice"}),
        )
        .is_err()
    );
    assert_eq!(fx.discord_foundation_count(), before);

    // Invalid arguments: bad snowflakes, blank text/persona, conflicting options, unknown args, retired persona.
    assert!(
        fx.call_guest(SYM_AUTH_STATUS, &json!({"extra": 1}))
            .is_err()
    );
    assert!(
        fx.call_guest(SYM_READ, &json!({"channel_id": "0"}))
            .is_err()
    );
    assert!(
        fx.call_guest(SYM_READ, &json!({"channel_id": "abc"}))
            .is_err()
    );
    assert!(
        fx.call_guest(SYM_READ, &json!({"since": "not-a-date"}))
            .is_err()
    );
    assert!(fx.call_guest(SYM_READ, &json!({"limit": -1})).is_err());
    assert!(
        fx.call_guest(
            SYM_SAY,
            &json!({"channel_id": "3001", "text": "  ", "persona": "Alice"}),
        )
        .is_err()
    );
    assert!(
        fx.call_guest(
            SYM_SAY,
            &json!({
                "channel_id": "3001",
                "text": "hi",
                "persona": "Alice",
                "options": {"direction": "Warm", "clear_direction": true}
            }),
        )
        .is_err()
    );
    assert!(
        fx.call_guest(
            SYM_SAY,
            &json!({
                "channel_id": "3001",
                "text": "hi",
                "persona": "Alice",
                "options": {"clear_direction": true, "cfg_scale": 2.0}
            }),
        )
        .is_err()
    );
    assert!(
        fx.call_guest(
            SYM_SAY,
            &json!({
                "channel_id": "3001",
                "text": "hi",
                "persona": "Alice",
                "options": {"unknown": 1}
            }),
        )
        .is_err()
    );
    assert!(
        fx.call_guest(
            SYM_EXCLUSIVE_END,
            &json!({"channel_id": "5001", "persona": "Retired"}),
        )
        .is_err()
    );
    assert!(
        fx.call_guest_scoped(
            SYM_EXCLUSIVE_STATUS,
            BTreeSet::from([DISCORD]),
            BTreeSet::new(),
            &json!({}),
        )
        .is_err()
    );

    // Partial cover: raw-commit an un-maintained foundation to Discord.
    // Read tools stay tolerant and surface the unread foundation note;
    // strict `discord_exclusive_end` refuses!
    let mut extra = Fragment::empty();
    let extra_name = extra.put("unmaintained-discord".to_owned());
    extra += entity! { metadata::name: extra_name };
    faculties::discord::index::index(&fx.storage).unwrap();
    let unread_hash = fx.raw_commit_discord(extra);
    for literal in [true, false] {
        let result = fx.assert_parity(
            SYM_SEARCH,
            "discord_search",
            &json!({"query":"abcdef","literal":literal}),
        );
        assert_eq!(result.notes.len(), 2);
        assert!(result.notes.iter().all(|note| note.contains(&unread_hash)));
    }
    let prefix = &unread_hash[..12];

    for (sym, args) in [
        (SYM_AUTH_STATUS, json!({})),
        (SYM_READ, json!({})),
        (SYM_EXCLUSIVE_STATUS, json!({})),
    ] {
        let res = fx
            .call_guest(sym, &args)
            .unwrap_or_else(|e| panic!("partial-cover {sym} failed: {e:#}"));
        assert!(
            res.notes.iter().any(|n| n.contains(prefix)),
            "expected unread note containing {prefix} for {sym}, got {:?}",
            res.notes
        );
    }

    assert!(
        fx.call_guest(
            SYM_EXCLUSIVE_END,
            &json!({"channel_id": "5001", "persona": "Alice"}),
        )
        .is_err(),
        "strict discord_exclusive_end must refuse partial Discord cover"
    );
}

#[test]
fn discord_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = DiscordFixture::new();
    let _alice = fx.add_person("Alice", None, false);

    let rust_tc = RustToolchain::discover().unwrap();
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("discord-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let discord_src_dir = guests_dir.join("discord/src");
    let schemas_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let lib_src = std::fs::read_to_string(discord_src_dir.join("lib.rs"))
        .unwrap()
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/discord.rs"]"#,
            r#"#[path = "discord_schema.rs"]"#,
        )
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/blockdag.rs"]"#,
            r#"#[path = "blockdag_schema.rs"]"#,
        )
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/relations.rs"]"#,
            r#"#[path = "relations_schema.rs"]"#,
        );
    let discord_schema_src = std::fs::read_to_string(schemas_dir.join("discord.rs")).unwrap();
    let blockdag_schema_src = std::fs::read_to_string(schemas_dir.join("blockdag.rs")).unwrap();
    let relations_schema_src = std::fs::read_to_string(schemas_dir.join("relations.rs")).unwrap();

    let (h_lib, h_disc, h_bd, h_rel) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_disc: Inline<Handle<UTF8String>> = store
                .put(discord_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_bd: Inline<Handle<UTF8String>> = store
                .put(blockdag_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_rel: Inline<Handle<UTF8String>> = store
                .put(relations_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_disc, h_bd, h_rel))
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
                path: "discord_schema.rs",
                blob_handle: h_disc,
            },
            RustSourceFile {
                path: "blockdag_schema.rs",
                blob_handle: h_bd,
            },
            RustSourceFile {
                path: "relations_schema.rs",
                blob_handle: h_rel,
            },
        ],
        exports: ALL_SYMBOLS
            .iter()
            .map(|sym| FacultyExportSpec::host_bytes(*sym))
            .collect(),
        kit: Some(&kit),
    };
    let inputs =
        rust_build_input_resource(&rust_tc.version, &rust_tc.target_triple, &spec).unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let compiled = compile_verified_sources(
        &rust_tc,
        inputs,
        &spec,
        &[
            ("lib.rs", lib_src),
            ("discord_schema.rs", discord_schema_src),
            ("blockdag_schema.rs", blockdag_schema_src),
            ("relations_schema.rs", relations_schema_src),
        ],
        scratch.path(),
    )
    .expect("compile discord guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    fx.assert_parity(SYM_SEARCH, "discord_search", &json!({"query":"kit"}));
    let status = fx.call_guest(SYM_AUTH_STATUS, &json!({})).unwrap();
    assert!(status.text.contains("Discord authentication: unset"));
    let said = fx
        .call_guest(
            SYM_SAY,
            &json!({"channel_id": "3001", "text": "Compiled via RustDepKit", "persona": "Alice"}),
        )
        .unwrap();
    assert!(said.text.starts_with("queued say request "));
    assert_eq!(
        fx.hosted_ops
            .unsettled_speech(&faculties::discord::SayPlace::channel("3001"))
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn discord_search_distinguishes_unrestricted_from_no_candidates() {
    let fx = DiscordFixture::new();
    let mut seed = discord_model::channel_fragment("1001").unwrap();
    let channel = seed.root().unwrap();
    let user = discord_model::user_fragment("7001").unwrap();
    let author = user.root().unwrap();
    seed += user;
    for (id, body, second) in [
        ("9001", "CAT-dog a+b", 1),
        ("9002", "cat dog", 2),
        ("9003", "cat dog", 2),
    ] {
        let msg = discord_model::message_anchor_fragment(id).unwrap();
        let anchor = msg.root().unwrap();
        seed += msg;
        let created = Epoch::from_gregorian_utc(2026, 12, 22, 20, 0, second, 0);
        seed += entity! { _ @
            metadata::tag: archive::kind_message,
            discord::message: anchor,
            discord::channel: channel,
            archive::author: author,
            archive::content: body.to_owned(),
            metadata::created_at: epoch_point(created),
        };
    }
    fx.commit_discord(seed);
    let search = |args: Value| fx.assert_parity(SYM_SEARCH, "discord_search", &args);
    for query in ["a+", "a+b"] {
        let hit = search(json!({"query":query,"literal":true}));
        assert!(hit.text.contains("9001") && !hit.notes.is_empty());
    }
    let uncovered = search(json!({"query":"cat","literal":true}));
    assert_eq!(uncovered.text, "No matching Discord messages.\n");
    assert_eq!(uncovered.notes.len(), 1);
    faculties::discord::index::index(&fx.storage).unwrap();
    let ranked = search(json!({"query":"cat","limit":0,"channel_id":"1001"}));
    assert!(ranked.notes.is_empty());
    // Word tokenization keeps CAT-dog whole. The other two messages tie.
    assert_eq!(ranked.text.matches("score ").count(), 2);
    assert!(ranked.text.contains("9002") && ranked.text.contains("9003"));
    let one = search(json!({"query":"cat-dog","literal":true,"limit":1}));
    assert!(one.text.contains("9001") && !one.text.contains("9002"));
    for args in [
        json!({"query":"cat","limit":1}),
        json!({"query":"cat","channel_id":"2002"}),
        json!({"query":"a+b","literal":true}),
        json!({"query":"abcdef","literal":true}),
    ] {
        search(args);
    }

    // Move just the facts forward. The short query sees the new body,
    // while the empty postings for a usable term must stay empty.
    let mut extra = discord_model::message_anchor_fragment("9004").unwrap();
    let anchor = extra.root().unwrap();
    extra += entity! { _ @
        metadata::tag: archive::kind_message,
        discord::message: anchor,
        discord::channel: channel,
        archive::author: author,
        archive::content: "abcdef",
        metadata::created_at: epoch_point(Epoch::from_gregorian_utc(2026, 12, 22, 20, 0, 3, 0)),
    };
    let hash = fx.raw_commit_discord(extra);
    let progress = fx
        .storage
        .with_authored(|writer, _| {
            writer.prepare_fact_indexes(fx.discord_source, triblespace::core::budget::Budget::Full)
        })
        .unwrap();
    assert!(progress.is_complete());
    for (query, expected) in [("ab", true), ("abcdef", false)] {
        let result = search(json!({"query":query,"literal":true}));
        assert_eq!(result.text.contains("9004"), expected);
        assert_eq!(result.notes.len(), 1);
        assert!(result.notes[0].contains(&hash));
    }
}

#[test]
fn discord_guest_truncation_scope_matches_hosted_byte_for_byte() {
    let fx = DiscordFixture::new();
    let mut seed = Fragment::empty();
    let ch_frag = discord_model::channel_fragment("5001").unwrap();
    let ch = ch_frag.root().unwrap();
    seed += ch_frag;
    let u_frag = discord_model::user_fragment("7001").unwrap();
    let u = u_frag.root().unwrap();
    let u_name = seed.put("Alice".to_owned());
    seed += u_frag;
    seed += entity! { _ @
        metadata::tag: discord::kind_user_profile,
        discord::user: u,
        archive::author_name: u_name,
    };

    let t1 = Epoch::from_gregorian_utc(2026, 12, 31, 10, 0, 0, 0);
    let t2 = Epoch::from_gregorian_utc(2026, 12, 31, 10, 1, 0, 0);
    let t3 = Epoch::from_gregorian_utc(2026, 12, 31, 10, 2, 0, 0);
    let t3_edit = Epoch::from_gregorian_utc(2026, 12, 31, 10, 3, 0, 0);

    let m1_frag = discord_model::message_anchor_fragment("9101").unwrap();
    let m1 = m1_frag.root().unwrap();
    seed += m1_frag;
    seed += entity! { _ @
        metadata::tag: archive::kind_message,
        discord::message: m1,
        discord::channel: ch,
        archive::author: u,
        archive::content: "abcd older",
        metadata::created_at: epoch_point(t1),
    };

    // Real trigram false candidate for literal query "abcd".
    let m2_frag = discord_model::message_anchor_fragment("9102").unwrap();
    let m2 = m2_frag.root().unwrap();
    seed += m2_frag;
    seed += entity! { _ @
        metadata::tag: archive::kind_message,
        discord::message: m2,
        discord::channel: ch,
        archive::author: u,
        archive::content: "abc bcd",
        metadata::created_at: epoch_point(t2),
    };

    // Newest message replying to m1 with two divergent latest versions.
    let m3_frag = discord_model::message_anchor_fragment("9103").unwrap();
    let m3 = m3_frag.root().unwrap();
    seed += m3_frag;
    for body in ["abcd newest one", "abcd newest two"] {
        seed += entity! { _ @
            metadata::tag: archive::kind_message,
            discord::message: m3,
            discord::channel: ch,
            archive::author: u,
            archive::content: body.to_owned(),
            metadata::created_at: epoch_point(t3),
            archive::edited_at: epoch_point(t3_edit),
            archive::reply_to: m1,
        };
    }
    fx.commit_discord(seed);
    faculties::discord::index::index(&fx.storage).unwrap();

    // discord_read: capped (both directions), since-filtered divergent pair, exact fit, unlimited.
    for descending in [false, true] {
        let capped = fx.assert_parity(
            SYM_READ,
            "discord_read",
            &json!({"channel_id": "5001", "limit": 1, "descending": descending}),
        );
        assert!(capped.text.contains("reply to id=9101"));
        assert_eq!(
            capped.notes,
            vec!["showing newest 1 of 4 Discord message version(s); pass a larger limit or limit=0 for all".to_owned()]
        );
    }
    let only_divergent = fx.assert_parity(
        SYM_READ,
        "discord_read",
        &json!({"channel_id": "5001", "since": "2026-12-31T10:02:00Z", "limit": 1}),
    );
    assert_eq!(
        only_divergent.notes,
        vec!["showing newest 1 of 2 Discord message version(s); pass a larger limit or limit=0 for all".to_owned()]
    );
    for limit in [4, 0] {
        let full = fx.assert_parity(
            SYM_READ,
            "discord_read",
            &json!({"channel_id": "5001", "limit": limit}),
        );
        assert!(full.notes.is_empty(), "limit={limit}: {:?}", full.notes);
    }

    // discord_search: BM25 and literal "abcd" (excluding "abc bcd" false candidate -> 3 total).
    for (literal, order) in [(false, "top"), (true, "newest")] {
        let capped = fx.assert_parity(
            SYM_SEARCH,
            "discord_search",
            &json!({"query": "abcd", "channel_id": "5001", "literal": literal, "limit": 1}),
        );
        assert_eq!(
            capped.notes,
            vec![format!(
                "showing {order} 1 of 3 matching Discord message version(s); pass a larger limit or limit=0 for all"
            )]
        );
        for limit in [3, 0] {
            let full = fx.assert_parity(
                SYM_SEARCH,
                "discord_search",
                &json!({"query": "abcd", "channel_id": "5001", "literal": literal, "limit": limit}),
            );
            assert!(
                full.notes.is_empty(),
                "literal={literal} limit={limit}: {:?}",
                full.notes
            );
        }
    }

    // Partial cover + capped search: unread foundation notes and truncation note stay in exact order.
    let mut extra = Fragment::empty();
    let extra_name = extra.put("unmaintained-scope".to_owned());
    extra += entity! { metadata::name: extra_name };
    let unread_hash = fx.raw_commit_discord(extra);
    for (literal, order) in [(false, "top"), (true, "newest")] {
        let partial = fx.assert_parity(
            SYM_SEARCH,
            "discord_search",
            &json!({"query": "abcd", "channel_id": "5001", "literal": literal, "limit": 1}),
        );
        assert_eq!(partial.notes.len(), 3, "{:?}", partial.notes);
        assert!(partial.notes[0].contains(&unread_hash));
        assert!(partial.notes[1].contains(&unread_hash));
        assert_eq!(
            partial.notes[2],
            format!(
                "showing {order} 1 of 3 matching Discord message version(s); pass a larger limit or limit=0 for all"
            )
        );
    }
}
