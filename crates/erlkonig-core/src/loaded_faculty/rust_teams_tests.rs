//! Pure-pile Microsoft Teams faculty tools (`teams_read`, `teams_attachments_list`,
//! `teams_context_show`, `teams_context_set`, `teams_auth_status`) as a native
//! Rust guest (`guests/teams`), verified byte-for-byte against hosted
//! `faculties::teams::mcp::Teams`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{Result, anyhow};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::schemas::archive::archive;
use faculties::schemas::files::{KIND_FILE, KIND_MEDIA_TYPE, file as file_attrs};
use faculties::schemas::teams::{DEFAULT_SCOPE_ID as TEAMS, teams};
use faculties::secrets::DEFAULT_SCOPE_ID as SECRETS;
use faculties::storage::Storage;
use faculties::teams::{self as teams_model, mcp as hosted_mcp};
use hifitime::Epoch;
use serde_json::{Value, json};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::{SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
use triblespace::prelude::{Fragment, Id, Inline, TryToInline, genid};

use super::*;
use crate::faculty_artifact::{FacultyExportSpec, LoadedFaculty, artifact_resource};
use crate::rust_faculty::{
    DEFAULT_RUST_GUEST_DIRECT_CRATES, DEFAULT_RUST_GUEST_PACKAGE, RustBuildSpec, RustDepKit,
    RustSourceFile, RustToolchain, build_input_resource as rust_build_input_resource,
    compile_verified_sources,
};

const SYM_READ: &str = "erlkonig_teams_read";
const SYM_ATTACHMENTS_LIST: &str = "erlkonig_teams_attachments_list";
const SYM_CONTEXT_SHOW: &str = "erlkonig_teams_context_show";
const SYM_CONTEXT_SET: &str = "erlkonig_teams_context_set";
const SYM_AUTH_STATUS: &str = "erlkonig_teams_auth_status";

const SYM_SEARCH: &str = "erlkonig_teams_search";
const ALL_SYMBOLS: [&str; 6] = [
    SYM_READ,
    SYM_SEARCH,
    SYM_ATTACHMENTS_LIST,
    SYM_CONTEXT_SHOW,
    SYM_CONTEXT_SET,
    SYM_AUTH_STATUS,
];

static TEAMS_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-teams-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-teams-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_teams_guest.dylib"
    } else {
        "liberlkonig_teams_guest.so"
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

struct TeamsFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    teams_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Teams,
    guest_host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

impl TeamsFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let (teams_source, hosted_secrets) = storage
            .with_store(|store, signer, _| {
                let policy = private_policy(signer.verifying_key());
                let t: Collection<SimpleArchive> = store
                    .collection("teams-guest", policy.clone())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let s: Collection<SimpleArchive> = store
                    .collection("teams-hosted-secrets", policy)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok((t, s))
            })
            .unwrap();

        let hosted_scoped = storage.clone().with_collections(BTreeMap::from([
            (TEAMS, teams_source.into()),
            (SECRETS, hosted_secrets.into()),
        ]));
        // Guest gets ONLY `TEAMS` — zero `SECRETS` route!
        let guest_scoped = storage.with_collections(BTreeMap::from([(TEAMS, teams_source.into())]));
        let hosted = hosted_mcp::Teams::with_storage(hosted_scoped);
        let inputs = CapabilityResource::new([0xE4; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &TEAMS_IMAGE),
            &TEAMS_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: guest_scoped.clone(),
            teams_source,
            hosted,
            guest_host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([TEAMS]),
                allowed_write_roles: BTreeSet::from([TEAMS]),
                scoped_storage: guest_scoped,
            },
            guest,
        }
    }

    fn commit_teams(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.teams_source, fragment)?;
                writer.ensure_downstream(self.teams_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_teams(&self, fragment: Fragment) -> String {
        self.storage
            .with_store(|store, signer, _| {
                let handle = store
                    .commit(self.teams_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(hex::encode(handle.data().raw))
            })
            .unwrap()
    }

    fn teams_foundation_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot().map_err(|e| anyhow!("{e:?}"))?;
                let admitted = self
                    .teams_source
                    .admitted(&snap)
                    .map_err(|e| anyhow!("{e:?}"))?;
                Ok(admitted.len())
            })
            .unwrap()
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
                other => panic!("unexpected hosted Teams output part: {other:?}"),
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
                other => panic!("unexpected guest Teams output part: {other:?}"),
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
fn teams_guest_context_and_auth_status_match_hosted_byte_for_byte() {
    let fx = TeamsFixture::new();

    // 1. Unset auth status (zero sources).
    let unset = fx.assert_parity(SYM_AUTH_STATUS, "teams_auth_status", &json!({}));
    assert!(unset.text.contains("TEAMS · CONTEXT UNSET"));
    assert!(unset.text.contains("auth_profile: (unset)"));

    // 2. `teams_context_set` via guest, then verify `teams_context_show` matches hosted!
    let set1 = fx
        .call_guest(
            SYM_CONTEXT_SET,
            &json!({
                "tenant": "Tenant-Alpha.Example",
                "present_as": "Alex Work",
                "boundary": "Work chats only; keep personal notes private"
            }),
        )
        .unwrap();
    assert!(set1.text.starts_with("context_id: "));
    assert!(set1.text.contains("present_as: Alex Work\n"));
    assert!(set1.text.contains("context: professional/work-only\n"));
    assert!(
        set1.text
            .contains("boundary: Work chats only; keep personal notes private\n")
    );

    // Sole source allows omitting `tenant`.
    let shown1 = fx.assert_parity(SYM_CONTEXT_SHOW, "teams_context_show", &json!({}));
    assert!(shown1.text.contains("present_as: Alex Work"));
    fx.assert_parity(
        SYM_CONTEXT_SHOW,
        "teams_context_show",
        &json!({"tenant": "tenant-alpha.example"}),
    );

    // Supersede context with a second `teams_context_set` call; verify hosted sees the new head.
    let _set2 = fx
        .call_guest(
            SYM_CONTEXT_SET,
            &json!({
                "tenant": "tenant-alpha.example",
                "present_as": "Alex Updated",
                "boundary": "Updated boundary"
            }),
        )
        .unwrap();
    let shown2 = fx.assert_parity(SYM_CONTEXT_SHOW, "teams_context_show", &json!({}));
    assert!(shown2.text.contains("present_as: Alex Updated"));
    assert!(shown2.text.contains("boundary: Updated boundary"));

    // 3. Seed settled auth profile on tenant-alpha and FORKED auth profile on tenant-beta.
    let src_alpha = teams_model::source_fragment("tenant-alpha.example")
        .root()
        .unwrap();
    let (prof_alpha, _) = teams_model::auth_profile_fragment(
        src_alpha,
        "client-alpha-1",
        "user-alpha-1",
        "Chat.ReadWrite User.Read",
        Some(id_from_byte(0xA1)),
        Some(id_from_byte(0xA2)),
        [],
    )
    .unwrap();
    fx.commit_teams(prof_alpha);

    // Single auth source -> banner shows tenant-alpha's context + profile!
    let auth_one = fx.assert_parity(SYM_AUTH_STATUS, "teams_auth_status", &json!({}));
    assert!(auth_one.text.contains("TEAMS · PRESENT AS Alex Updated"));
    assert!(auth_one.text.contains("client_id: client-alpha-1"));
    assert!(auth_one.text.contains("delegated_token_version: a2a2a2a2"));

    let src_beta_frag = teams_model::source_fragment("tenant-beta.example");
    let src_beta = src_beta_frag.root().unwrap();
    let (prof_b1, _) = teams_model::auth_profile_fragment(
        src_beta,
        "client-beta-1",
        "user-beta-1",
        "User.Read",
        None,
        Some(id_from_byte(0xB1)),
        [],
    )
    .unwrap();
    let (prof_b2, _) = teams_model::auth_profile_fragment(
        src_beta,
        "client-beta-2",
        "user-beta-2",
        "User.Read",
        Some(id_from_byte(0xB2)),
        None,
        [],
    )
    .unwrap();
    let mut beta_frag = src_beta_frag;
    beta_frag += prof_b1;
    beta_frag += prof_b2;
    fx.commit_teams(beta_frag);

    // Two auth sources: global `teams_auth_status` shows both (settled + FORKED),
    // and tenant-scoped queries match hosted byte-for-byte!
    let auth_both = fx.assert_parity(SYM_AUTH_STATUS, "teams_auth_status", &json!({}));
    assert!(auth_both.text.contains("tenant: tenant-alpha.example"));
    assert!(auth_both.text.contains("tenant: tenant-beta.example"));
    assert!(auth_both.text.contains("auth_profile: FORKED "));

    fx.assert_parity(
        SYM_AUTH_STATUS,
        "teams_auth_status",
        &json!({"tenant": "tenant-alpha.example"}),
    );
    fx.assert_parity(
        SYM_AUTH_STATUS,
        "teams_auth_status",
        &json!({"tenant": "tenant-gamma.example"}),
    );
}

#[test]
fn teams_guest_attachments_list_causal_state_and_alternatives_match_hosted() {
    let fx = TeamsFixture::new();

    // Configure context on `tenant-work`.
    fx.call_guest(
        SYM_CONTEXT_SET,
        &json!({
            "tenant": "tenant-work",
            "present_as": "Worker",
            "boundary": "Work only"
        }),
    )
    .unwrap();

    let src = teams_model::source_fragment("tenant-work").root().unwrap();
    let mut frag = Fragment::empty();

    // Two chats: chat-1 and chat-2.
    let c1_ext = frag.put("chat-1".to_owned());
    let chat1 =
        entity! { _ @ metadata::tag: teams::kind_chat, teams::source: src, teams::chat_id: c1_ext };
    let chat1_id = chat1.root().unwrap();
    let c2_ext = frag.put("chat-2".to_owned());
    let chat2 =
        entity! { _ @ metadata::tag: teams::kind_chat, teams::source: src, teams::chat_id: c2_ext };
    let chat2_id = chat2.root().unwrap();
    frag += chat1;
    frag += chat2;

    // Messages:
    //  - msg-1 in chat-1: LIVE with attachment `att1` having TWO occurrence names, TWO media types, size, pointer
    //  - msg-2 in chat-1: LIVE with hosted-content attachment `att2` whose name falls back to file::name
    //  - msg-3 in chat-2: DELETED in page 2 (its attachment must NOT appear in `teams_attachments_list`!)
    let make_msg = |frag: &mut Fragment, chat_id: Id, ext: &str| -> Id {
        let ext_h = frag.put(ext.to_owned());
        let ent = entity! { _ @
            metadata::tag: archive::kind_message,
            teams::chat: chat_id,
            teams::message_id: ext_h,
        };
        let id = ent.root().unwrap();
        *frag += ent;
        id
    };
    let msg1 = make_msg(&mut frag, chat1_id, "msg-1");
    let msg2 = make_msg(&mut frag, chat1_id, "msg-2");
    let msg3 = make_msg(&mut frag, chat2_id, "msg-3");

    // Materialized file 1 with TWO media types -> tests `(+1 other media type: ...)`.
    let mt_pdf_name = frag.put("application/pdf".to_owned());
    let mt_pdf = entity! { _ @ metadata::tag: &KIND_MEDIA_TYPE, metadata::name: mt_pdf_name };
    let mt_pdf_id = mt_pdf.root().unwrap();
    let mt_bin_name = frag.put("application/octet-stream".to_owned());
    let mt_bin = entity! { _ @ metadata::tag: &KIND_MEDIA_TYPE, metadata::name: mt_bin_name };
    let mt_bin_id = mt_bin.root().unwrap();
    let f1_name = frag.put("ignored-file-name.pdf".to_owned());
    let f1 = entity! { _ @
        metadata::tag: &KIND_FILE,
        file_attrs::name: f1_name,
        file_attrs::media_type: &mt_pdf_id,
        file_attrs::media_type: &mt_bin_id,
    };
    let f1_id = f1.root().unwrap();
    frag += mt_pdf;
    frag += mt_bin;
    frag += f1;

    let att1_sid = frag.put("a-100".to_owned());
    let att1_kind = frag.put("attachment".to_owned());
    let att1_n1 = frag.put("deck.pdf".to_owned());
    let att1_n2 = frag.put("deck-v2.pdf".to_owned());
    let att1_ptr1 = frag.put("https://share.example/deck.pdf".to_owned());
    let att1_ptr2 = frag.put("https://mirror.example/deck.pdf".to_owned());
    let att1 = entity! { _ @
        teams::attachment_message: msg1,
        archive::attachment_source_id: att1_sid,
        teams::attachment_kind: att1_kind,
        archive::attachment_name: att1_n1,
        archive::attachment_name: att1_n2,
        archive::attachment_file: f1_id,
        archive::attachment_size_bytes: 4096u64,
        archive::attachment_source_pointer: att1_ptr1,
        archive::attachment_source_pointer: att1_ptr2,
    };
    let att1_id = att1.root().unwrap();
    frag += att1;

    // Attachment 2: hosted-content, no occurrence name -> falls back to `file::name`, no size/pointer.
    let mt_png_name = frag.put("image/png".to_owned());
    let mt_png = entity! { _ @ metadata::tag: &KIND_MEDIA_TYPE, metadata::name: mt_png_name };
    let mt_png_id = mt_png.root().unwrap();
    let f2_name = frag.put("inline.png".to_owned());
    let f2 = entity! { _ @
        metadata::tag: &KIND_FILE,
        file_attrs::name: f2_name,
        file_attrs::media_type: &mt_png_id,
    };
    let f2_id = f2.root().unwrap();
    frag += mt_png;
    frag += f2;

    let att2_sid = frag.put("hc-200".to_owned());
    let att2_kind = frag.put("hosted-content".to_owned());
    let att2 = entity! { _ @
        teams::attachment_message: msg2,
        archive::attachment_source_id: att2_sid,
        teams::attachment_kind: att2_kind,
        archive::attachment_file: f2_id,
    };
    let att2_id = att2.root().unwrap();
    frag += att2;

    // Attachment 3 on msg3 (will be deleted by page 2 tombstone!).
    let att3_sid = frag.put("gone-300".to_owned());
    let att3 = entity! { _ @
        teams::attachment_message: msg3,
        archive::attachment_source_id: att3_sid,
    };
    let att3_id = att3.root().unwrap();
    frag += att3;

    let t1 = Epoch::from_gregorian_str("2026-12-22T18:00:00Z").unwrap();
    let t2 = Epoch::from_gregorian_str("2026-12-22T18:05:00.250Z").unwrap();
    let t3 = Epoch::from_gregorian_str("2026-12-22T18:10:00Z").unwrap();
    let present_h = frag.put("present".to_owned());
    let c1 = frag.put(r#"body 1 <attachment id="f" />"#.to_owned());
    let raw = frag.put(
        json!({
            "attachments": [{
                "id": "f",
                "contentType": "forwardedMessageReference",
                "content": json!({
                    "originalSender": {"user": {"displayName": "Marie"}},
                    "originalMessageContent": "<b>Café</b>"
                }).to_string()
            }, {
                "contentType": "forwardedMessageReference",
                "content": "plain"
            }]
        })
        .to_string(),
    );
    let alice = frag.put("Alice".to_owned());
    let bob = frag.put("Bob".to_owned());
    let c2 = frag.put("body 2".to_owned());
    let c3 = frag.put("body 3".to_owned());

    let obs1 = entity! { _ @
        metadata::tag: teams::kind_message_observation,
        teams::message: msg1,
        teams::modified_at: epoch_point(t1),
        metadata::created_at: epoch_point(t1),
        teams::message_state: present_h,
        archive::content: c1,
        teams::message_raw: raw,
        teams::author_name*: [bob, alice],
        archive::attachment: att1_id,
    };
    let obs1_id = obs1.root().unwrap();
    let obs2 = entity! { _ @
        metadata::tag: teams::kind_message_observation,
        teams::message: msg2,
        teams::modified_at: epoch_point(t2),
        metadata::created_at: epoch_point(t2),
        teams::message_state: present_h,
        archive::content: c2,
        archive::attachment: att2_id,
    };
    let obs2_id = obs2.root().unwrap();
    let obs3 = entity! { _ @
        metadata::tag: teams::kind_message_observation,
        teams::message: msg3,
        teams::modified_at: epoch_point(t3),
        metadata::created_at: epoch_point(t3),
        teams::message_state: present_h,
        archive::content: c3,
        archive::attachment: att3_id,
    };
    let obs3_id = obs3.root().unwrap();
    let tomb3 = entity! { _ @
        metadata::tag: teams::kind_message_tombstone,
        teams::message: msg3,
    };
    let tomb3_id = tomb3.root().unwrap();
    frag += obs1;
    frag += obs2;
    frag += obs3;
    frag += tomb3;

    // Causal page 1 observes obs1, obs2, obs3; page 2 supersedes page 1 and tombstones msg3.
    let page1 = teams_model::coverage_fragment(
        src,
        1,
        [],
        "https://graph.example/p1",
        "https://graph.example/p2",
        "next",
        [obs1_id, obs2_id, obs3_id],
    )
    .unwrap();
    let page1_id = page1.root().unwrap();
    let page2 = teams_model::coverage_fragment(
        src,
        2,
        [page1_id],
        "https://graph.example/p2",
        "https://graph.example/delta",
        "delta",
        [tomb3_id],
    )
    .unwrap();
    frag += page1;
    frag += page2;
    fx.commit_teams(frag);

    let search = |args: Value| fx.assert_parity(SYM_SEARCH, "teams_search", &args);
    let absent = search(json!({"query":"body","literal":true}));
    assert!(absent.text.is_empty() && !absent.notes.is_empty());
    assert!(
        search(json!({"query":"BO","literal":true}))
            .text
            .contains("body 2")
    );
    faculties::teams::index::index(&fx.storage).unwrap();
    let ranked = search(json!({"query":"body","limit":0}));
    assert!(ranked.notes.is_empty());
    assert!(ranked.text.contains("Café") && !ranked.text.contains("body 3"));
    for args in [
        json!({"query":"body","limit":1,"tenant":"tenant-work"}),
        json!({"query":"body","tenant":"other"}),
        json!({"query":"bo","literal":true}),
        json!({"query":"BODY 1","literal":true}),
        json!({"query":"body 3","literal":true}),
    ] {
        search(args);
    }

    let read = fx.assert_parity(SYM_READ, "teams_read", &json!({}));
    assert!(
        read.text.contains(
            "Alice / Bob: body 1 [forwarded from Marie: <b>Café</b>]\n[forwarded: plain]"
        )
    );
    assert!(read.text.contains("unknown: body 2"));
    assert!(!read.text.contains("body 3"));
    for args in [
        json!({"chat_id": "chat-1", "limit": 1}),
        json!({"tenant": "tenant-work", "limit": 0, "descending": true}),
        json!({"chat_id": "chat-2"}),
        json!({"since": "2026-12-22T19:05:00.250+01:00"}),
        json!({"since": "2026-12-22T18:05:00.2500001Z"}),
    ] {
        fx.assert_parity(SYM_READ, "teams_read", &args);
    }
    for args in [
        json!({"since": "nope"}),
        json!({"limit": -1}),
        json!({"tenant": "common"}),
        json!({"chat_id": "missing"}),
        json!({"unknown": true}),
    ] {
        assert!(fx.call_guest(SYM_READ, &args).is_err());
        assert!(fx.call_hosted("teams_read", &args).is_err());
    }

    let all = fx.assert_parity(SYM_ATTACHMENTS_LIST, "teams_attachments_list", &json!({}));
    assert!(all.text.contains("TEAMS · PRESENT AS Worker"));
    assert!(all.text.contains("attachment=attachment:a-100"));
    assert!(all.text.contains("(+1 other name:"));
    assert!(all.text.contains("(+1 other media type:"));
    assert!(all.text.contains("size=4096"));
    assert!(all.text.contains(
        "attachment=hosted-content:hc-200 name=inline.png mime=image/png size=- source=-"
    ));
    assert!(
        !all.text.contains("gone-300"),
        "tombstoned message's attachment must be excluded"
    );

    fx.assert_parity(
        SYM_ATTACHMENTS_LIST,
        "teams_attachments_list",
        &json!({"chat_id": "chat-1", "descending": true, "limit": 1}),
    );
    fx.assert_parity(
        SYM_ATTACHMENTS_LIST,
        "teams_attachments_list",
        &json!({"message_id": "msg-2"}),
    );

    // A concurrent page removed msg-2 without observing its live version.
    // The limit counts that message once and must show both readings.
    let tomb = entity! { _ @
        metadata::tag: teams::kind_message_tombstone,
        teams::message: msg2,
    };
    let other = teams_model::coverage_fragment(
        src,
        3,
        [],
        "https://graph.example/side",
        "https://graph.example/end",
        "delta",
        [tomb.root().unwrap()],
    )
    .unwrap();
    let mut branch = tomb;
    branch += other;
    fx.commit_teams(branch);
    let conflict = fx.assert_parity(SYM_READ, "teams_read", &json!({"limit": 1}));
    assert!(
        conflict.text.contains("CONFLICTING 1/2"),
        "{}",
        conflict.text
    );
    assert!(conflict.text.contains("CONFLICTING 2/2"));
    assert!(conflict.text.contains("(deleted)"));
    assert!(conflict.text.contains("body 2"));
    assert!(!conflict.text.contains("body 1"));
}

#[test]
fn teams_guest_partial_cover_refusals_and_read_only_pin() {
    let fx = TeamsFixture::new();
    fx.call_guest(
        SYM_CONTEXT_SET,
        &json!({
            "tenant": "tenant-one",
            "present_as": "Worker",
            "boundary": "Work only"
        }),
    )
    .unwrap();

    // Read-only invocation refuses `teams_context_set` with zero writes.
    let before = fx.teams_foundation_count();
    assert!(
        fx.call_guest_scoped(
            SYM_CONTEXT_SET,
            BTreeSet::from([TEAMS]),
            BTreeSet::new(),
            &json!({"tenant": "tenant-one", "present_as": "New", "boundary": "New"}),
        )
        .is_err()
    );
    assert_eq!(fx.teams_foundation_count(), before);

    // Invalid arguments: generic OAuth authorities (`common`, `organizations`, `consumers`),
    // blank required fields, negative limit, unknown args, missing role.
    for bad_tenant in ["common", "ORGANIZATIONS", "consumers", "  "] {
        assert!(
            fx.call_guest(SYM_CONTEXT_SHOW, &json!({"tenant": bad_tenant}))
                .is_err()
        );
        assert!(
            fx.call_guest(
                SYM_CONTEXT_SET,
                &json!({"tenant": bad_tenant, "present_as": "A", "boundary": "B"}),
            )
            .is_err()
        );
    }
    assert!(
        fx.call_guest(
            SYM_CONTEXT_SET,
            &json!({"tenant": "tenant-one", "present_as": " ", "boundary": "B"}),
        )
        .is_err()
    );
    assert!(
        fx.call_guest(SYM_ATTACHMENTS_LIST, &json!({"limit": -1}))
            .is_err()
    );
    assert!(
        fx.call_guest(SYM_AUTH_STATUS, &json!({"extra": 1}))
            .is_err()
    );
    assert!(
        fx.call_guest_scoped(
            SYM_AUTH_STATUS,
            BTreeSet::new(),
            BTreeSet::new(),
            &json!({})
        )
        .is_err()
    );

    // Partial cover: raw-commit an un-maintained foundation to Teams.
    // Read tools stay tolerant and surface the unread foundation note;
    // strict `teams_context_set` refuses!
    let mut extra = Fragment::empty();
    let extra_name = extra.put("unmaintained-teams".to_owned());
    extra += entity! { metadata::name: extra_name };
    faculties::teams::index::index(&fx.storage).unwrap();
    let unread_hash = fx.raw_commit_teams(extra);
    for literal in [true, false] {
        let result = fx.assert_parity(
            SYM_SEARCH,
            "teams_search",
            &json!({"query":"abcdef","literal":literal}),
        );
        assert_eq!(result.notes.len(), 2);
        assert!(result.notes.iter().all(|note| note.contains(&unread_hash)));
    }
    let prefix = &unread_hash[..12];

    for (sym, args) in [
        (SYM_READ, json!({})),
        (SYM_ATTACHMENTS_LIST, json!({})),
        (SYM_CONTEXT_SHOW, json!({})),
        (SYM_AUTH_STATUS, json!({})),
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
            SYM_CONTEXT_SET,
            &json!({"tenant": "tenant-one", "present_as": "Blocked", "boundary": "Blocked"}),
        )
        .is_err(),
        "strict teams_context_set must refuse partial Teams cover"
    );
}

#[test]
fn teams_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = TeamsFixture::new();

    let rust_tc = RustToolchain::discover().unwrap();
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("teams-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let teams_src_dir = guests_dir.join("teams/src");
    let schemas_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let lib_src = std::fs::read_to_string(teams_src_dir.join("lib.rs"))
        .unwrap()
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/teams.rs"]"#,
            r#"#[path = "teams_schema.rs"]"#,
        );
    let teams_schema_src = std::fs::read_to_string(schemas_dir.join("teams.rs")).unwrap();

    let (h_lib, h_teams) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_teams: Inline<Handle<UTF8String>> = store
                .put(teams_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_teams))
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
                path: "teams_schema.rs",
                blob_handle: h_teams,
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
        &[("lib.rs", lib_src), ("teams_schema.rs", teams_schema_src)],
        scratch.path(),
    )
    .expect("compile teams guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    let set = fx
        .call_guest(
            SYM_CONTEXT_SET,
            &json!({
                "tenant": "kit-tenant",
                "present_as": "Kit Worker",
                "boundary": "Kit boundary"
            }),
        )
        .unwrap();
    assert!(set.text.contains("present_as: Kit Worker"));
    let shown = fx.call_guest(SYM_CONTEXT_SHOW, &json!({})).unwrap();
    assert!(shown.text.contains("boundary: Kit boundary"));
    fx.assert_parity(SYM_READ, "teams_read", &json!({}));
    fx.assert_parity(SYM_SEARCH, "teams_search", &json!({"query":"kit"}));
}

#[test]
fn search_teams_read_and_files_list_need_no_builtins() -> Result<()> {
    check_guest_dispatch(false)?;
    check_guest_dispatch(true)
}

fn check_guest_dispatch(keyed: bool) -> Result<()> {
    use crate::config::NodeBinding;
    use crate::node_store::NodeStore;
    use crate::workspace::Workspace;
    use crate::workspace_dispatch::WorkspaceDispatch;
    use faculties::schemas::discord::{DEFAULT_SCOPE_ID as DISCORD, discord};
    use faculties::schemas::feed::DEFAULT_SCOPE_ID as FEED;
    use faculties::schemas::files::DEFAULT_SCOPE_ID as FILES;
    use triblespace::core::{signing::SCHEME_ML_DSA_44, signing_key_file};

    let dir = tempfile::tempdir()?;
    let layout = crate::paths::Layout::new(dir.path().join("data"));
    std::fs::create_dir_all(&layout.dir)?;
    let signer = crate::init::prepare(&layout.bootstrap()).map_err(anyhow::Error::msg)?;
    let binding = NodeBinding {
        pile: layout.default_pile(),
        key: layout.default_key(),
        signer: signer.verifying_key().to_bytes(),
    };
    let storage = Storage::shared_local(binding.pile.clone(), Some(binding.key.clone()));
    if keyed {
        std::fs::rename(
            &binding.key,
            binding
                .key
                .with_file_name(signing_key_file::switch::RETIRED_NAME),
        )?;
        signing_key_file::init_typed(&binding.key, SCHEME_ML_DSA_44)?;
    }
    let mut node = NodeStore::open_node(&binding.pile, &binding.key)?;
    let faculty = node.writer.private_collection(&mut node.pile, "faculty")?;
    let teams = node.writer.private_collection(&mut node.pile, "teams")?;
    let feed = node.writer.private_collection(&mut node.pile, "feed")?;
    let discord_source = node.writer.private_collection(&mut node.pile, "discord")?;
    let files = node.writer.private_collection(&mut node.pile, "files")?;
    let secrets = node.writer.private_collection(&mut node.pile, "secrets")?;
    let mut ws = Workspace::new("Reader parity");
    ws.routes = BTreeMap::from([
        (FACULTY_SCOPE_ID, faculty.handle()),
        (TEAMS, teams.handle()),
        (FEED, feed.handle()),
        (DISCORD, discord_source.handle()),
        (FILES, files.handle()),
        (SECRETS, secrets.handle()),
    ]);
    let view = node.config()?;
    let id = node.put_workspace(&view, &ws)?;
    node.close()?;

    // Exercise the same three nonempty covers under both signing schemes.
    let scoped = storage.clone().with_collections(ws.routes.clone());
    let at = epoch_point(Epoch::from_gregorian_str("2026-12-22T18:00:00Z")?);
    let source = teams_model::source_fragment("reader");
    let src = source.root().unwrap();
    let chat = entity! { _ @ metadata::tag: teams::kind_chat, teams::source: src,
        teams::chat_id: "chat-1" };
    let msg = entity! { _ @ metadata::tag: archive::kind_message,
        teams::chat: chat.root().unwrap(), teams::message_id: "msg-1" };
    let obs = entity! { _ @ metadata::tag: teams::kind_message_observation,
        teams::message: msg.root().unwrap(), teams::modified_at: at, metadata::created_at: at,
        teams::message_state: "present", archive::content: "orchid" };
    let page = teams_model::coverage_fragment(
        src,
        1,
        [],
        "https://graph.example/p1",
        "https://graph.example/p2",
        "next",
        [obs.root().unwrap()],
    )?;
    let channel = faculties::discord::channel_fragment("1001")?;
    let author = faculties::discord::user_fragment("7001")?;
    let anchor = faculties::discord::message_anchor_fragment("9001")?;
    let body = entity! { _ @ metadata::tag: archive::kind_message,
        discord::message: anchor.root().unwrap(), discord::channel: channel.root().unwrap(),
        archive::author: author.root().unwrap(), archive::content: "orchid", metadata::created_at: at };
    let (story, _) = faculties::feed::version_fragment(
        faculties::feed::HACKER_NEWS,
        &faculties::feed::MappedItem {
            external_id: "1".into(),
            title: Some("orchid".into()),
            ..Default::default()
        },
    )?;
    scoped.with_authored(|writer, _| {
        for (collection, fragment) in [
            (teams, source + chat + msg + obs + page),
            (discord_source, channel + author + anchor + body),
            (feed, story),
        ] {
            writer.commit(collection, fragment)?;
            writer.ensure_downstream(collection)?;
        }
        Ok(())
    })?;
    faculties::teams::index::index(&scoped)?;
    faculties::discord::index::index(&scoped)?;
    faculties::feed::Feed::new(scoped).index()?;

    let dispatch = || {
        let node = binding.clone();
        WorkspaceDispatch::with_shared_storage(binding.clone(), storage.clone(), move || {
            let mut store = NodeStore::open_node(&node.pile, &node.key)?;
            let view = store.config()?;
            store.close()?;
            Ok(view)
        })
    };
    let native = dispatch()?;
    let loaded = dispatch()?
        .with_excluded_builtin_tools([
            "teams_read",
            "files_list",
            "feed_search",
            "discord_search",
            "teams_search",
        ])
        .with_loaded_faculty_runtime(Arc::new(
            WorkspaceFacultyRuntime::with_host_trusted_collections([faculty.handle()]),
        ));
    let schemas = guest_manifest::builtin_tool_schemas()?;
    let search = json!({"workspace": format!("{id:X}"), "query":"orchid"});
    for (name, role, image, args) in [
        (
            "feed_search",
            FEED,
            &*super::rust_feed_tests::FEED_IMAGE,
            search.clone(),
        ),
        (
            "discord_search",
            DISCORD,
            &*super::rust_discord_tests::DISCORD_IMAGE,
            json!({"workspace":format!("{id:X}"), "query":"ORCHID", "literal":true}),
        ),
        ("teams_search", TEAMS, &*TEAMS_IMAGE, search),
        (
            "teams_read",
            TEAMS,
            &*TEAMS_IMAGE,
            json!({"workspace": format!("{id:X}"), "tenant": "reader"}),
        ),
        (
            "files_list",
            FILES,
            &*super::rust_files_tests::FILES_IMAGE,
            json!({"workspace": format!("{id:X}"), "limit": 1}),
        ),
    ] {
        let call = |dispatch: &WorkspaceDispatch| -> Result<String> {
            let mut text = String::new();
            let mut emit = |part| {
                if let Part::Text { text: part } = part {
                    text.push_str(&part);
                }
                Ok(())
            };
            dispatch.call(
                name,
                Bytes::from_source(serde_json::to_vec(&args)?),
                &mut Out::new(&mut emit),
            )?;
            Ok(text)
        };
        let expected = call(&native)?;
        assert!(!expected.is_empty());
        if name.ends_with("_search") {
            assert!(
                expected.contains("orchid") && !expected.contains("no items"),
                "{expected}"
            );
        }
        assert!(
            call(&loaded)
                .unwrap_err()
                .to_string()
                .contains("not enabled")
        );
        let tool = &schemas[name];
        let input = CapabilityResource::new([0xE4; 32]);
        publish_tool_revision(
            &storage,
            faculty,
            name,
            &tool.description,
            &tool.input_schema,
            &[role],
            &format!("erlkonig_{name}"),
            None,
            Some(&ArtifactPublish {
                bytes: image,
                build_input_digest: &hex::encode(input.as_bytes()),
                artifact_digest: &hex::encode(artifact_resource(input, image).as_bytes()),
                target: crate::HOST_TARGET,
                toolchain: None,
            }),
            &[],
        )?;
        assert_eq!(call(&loaded)?, expected);
    }
    Ok(())
}

#[test]
fn teams_guest_truncation_scope_matches_hosted_byte_for_byte() {
    let fx = TeamsFixture::new();
    let mut phase1 = Fragment::empty();
    let src_frag = teams_model::source_fragment("tenant-scope");
    let src = src_frag.root().unwrap();
    phase1 += src_frag;

    let chat_h = phase1.put("chat-scope".to_owned());
    let chat_frag = entity! {
        metadata::tag: teams::kind_chat,
        teams::source: src,
        teams::chat_id: chat_h,
    };
    let chat = chat_frag.root().unwrap();
    phase1 += chat_frag;

    let msg_new_h = phase1.put("msg-new".to_owned());
    let msg_new_frag = entity! {
        metadata::tag: archive::kind_message,
        teams::chat: chat,
        teams::message_id: msg_new_h,
    };
    let msg_new = msg_new_frag.root().unwrap();
    phase1 += msg_new_frag;

    // Shared attachment referenced by BOTH unordered live versions of msg-new.
    let att_shared_sid = phase1.put("shared-1".to_owned());
    let att_shared_kind = phase1.put("attachment".to_owned());
    let att_shared_name = phase1.put("shared.pdf".to_owned());
    let att_shared_frag = entity! {
        teams::attachment_message: msg_new,
        archive::attachment_source_id: att_shared_sid,
        teams::attachment_kind: att_shared_kind,
        archive::attachment_name: att_shared_name,
    };
    let att_shared = att_shared_frag.root().unwrap();
    phase1 += att_shared_frag;

    let t_new = Epoch::from_gregorian_str("2026-12-31T10:10:00Z").unwrap();
    let present = phase1.put("present".to_owned());
    let author = phase1.put("Tester".to_owned());
    let c_new_a = phase1.put("abcd newest alpha".to_owned());
    let c_new_b = phase1.put("abcd newest beta".to_owned());
    let obs_a = entity! { _ @
        metadata::tag: teams::kind_message_observation,
        teams::message: msg_new,
        metadata::created_at: epoch_point(t_new),
        teams::modified_at: epoch_point(t_new),
        teams::message_state: present,
        archive::content: c_new_a,
        teams::author_name: author,
        archive::attachment: att_shared,
    };
    let obs_a_id = obs_a.root().unwrap();
    let obs_b = entity! { _ @
        metadata::tag: teams::kind_message_observation,
        teams::message: msg_new,
        metadata::created_at: epoch_point(t_new),
        teams::modified_at: epoch_point(t_new),
        teams::message_state: present,
        archive::content: c_new_b,
        teams::author_name: author,
        archive::attachment: att_shared,
    };
    let obs_b_id = obs_b.root().unwrap();
    let page1 = teams_model::coverage_fragment(
        src,
        1,
        [],
        "https://graph.example/p1",
        "https://graph.example/p2",
        "delta",
        [obs_a_id, obs_b_id],
    )
    .unwrap();
    let page1_id = page1.root().unwrap();
    phase1 += obs_a;
    phase1 += obs_b;
    phase1 += page1;
    fx.commit_teams(phase1);
    faculties::teams::index::index(&fx.storage).unwrap();

    // Phase 1: single conflicting logical message with 2 live versions sharing 1 attachment.
    let read1 = fx.assert_parity(SYM_READ, "teams_read", &json!({"limit": 1}));
    assert!(read1.text.contains("abcd newest alpha") && read1.text.contains("abcd newest beta"));
    assert!(read1.notes.is_empty(), "{:?}", read1.notes);

    let att1 = fx.assert_parity(
        SYM_ATTACHMENTS_LIST,
        "teams_attachments_list",
        &json!({"limit": 1}),
    );
    assert!(att1.text.contains("attachment=attachment:shared-1"));
    assert!(att1.notes.is_empty(), "{:?}", att1.notes);

    for (literal, order) in [(false, "top"), (true, "newest")] {
        let search1 = fx.assert_parity(
            SYM_SEARCH,
            "teams_search",
            &json!({"query": "abcd", "literal": literal, "limit": 1}),
        );
        assert_eq!(
            search1.notes,
            vec![format!(
                "showing {order} 1 of 2 matching Teams message version(s); pass a larger limit or limit=0 for all"
            )]
        );
    }

    // Phase 2: add one older matching message with its own attachment, plus a real trigram
    // false candidate ("abc bcd") for literal query "abcd".
    let mut phase2 = Fragment::empty();
    let msg_old_h = phase2.put("msg-old".to_owned());
    let msg_old_frag = entity! {
        metadata::tag: archive::kind_message,
        teams::chat: chat,
        teams::message_id: msg_old_h,
    };
    let msg_old = msg_old_frag.root().unwrap();
    phase2 += msg_old_frag;

    let att_old_sid = phase2.put("old-2".to_owned());
    let att_old_kind = phase2.put("attachment".to_owned());
    let att_old_name = phase2.put("old.pdf".to_owned());
    let att_old_frag = entity! {
        teams::attachment_message: msg_old,
        archive::attachment_source_id: att_old_sid,
        teams::attachment_kind: att_old_kind,
        archive::attachment_name: att_old_name,
    };
    let att_old = att_old_frag.root().unwrap();
    phase2 += att_old_frag;

    let msg_false_h = phase2.put("msg-false".to_owned());
    let msg_false_frag = entity! {
        metadata::tag: archive::kind_message,
        teams::chat: chat,
        teams::message_id: msg_false_h,
    };
    let msg_false = msg_false_frag.root().unwrap();
    phase2 += msg_false_frag;

    let t_old = Epoch::from_gregorian_str("2026-12-31T10:05:00Z").unwrap();
    let t_false = Epoch::from_gregorian_str("2026-12-31T10:01:00Z").unwrap();
    let present2 = phase2.put("present".to_owned());
    let author2 = phase2.put("Tester".to_owned());
    let c_old = phase2.put("abcd older match".to_owned());
    let c_false = phase2.put("abc bcd".to_owned());
    let obs_old = entity! { _ @
        metadata::tag: teams::kind_message_observation,
        teams::message: msg_old,
        metadata::created_at: epoch_point(t_old),
        teams::modified_at: epoch_point(t_old),
        teams::message_state: present2,
        archive::content: c_old,
        teams::author_name: author2,
        archive::attachment: att_old,
    };
    let obs_old_id = obs_old.root().unwrap();
    let obs_false = entity! { _ @
        metadata::tag: teams::kind_message_observation,
        teams::message: msg_false,
        metadata::created_at: epoch_point(t_false),
        teams::modified_at: epoch_point(t_false),
        teams::message_state: present2,
        archive::content: c_false,
        teams::author_name: author2,
    };
    let obs_false_id = obs_false.root().unwrap();
    let page2 = teams_model::coverage_fragment(
        src,
        2,
        [page1_id],
        "https://graph.example/p2",
        "https://graph.example/p3",
        "delta",
        [obs_old_id, obs_false_id],
    )
    .unwrap();
    phase2 += obs_old;
    phase2 += obs_false;
    phase2 += page2;
    fx.commit_teams(phase2);
    faculties::teams::index::index(&fx.storage).unwrap();

    // teams_read: at limit=1 (both directions) with since=10:05:00Z, renders both versions of
    // msg-new and reports 1 of 2 messages; exact fit at 2 and unlimited at 0 are quiet.
    for descending in [false, true] {
        let capped = fx.assert_parity(
            SYM_READ,
            "teams_read",
            &json!({"since": "2026-12-31T10:05:00Z", "limit": 1, "descending": descending}),
        );
        assert!(capped.text.contains("abcd newest alpha") && capped.text.contains("abcd newest beta"));
        assert!(!capped.text.contains("abcd older match"));
        assert_eq!(
            capped.notes,
            vec!["showing newest 1 of 2 Teams message(s); pass a larger limit or limit=0 for all".to_owned()]
        );
    }
    for limit in [2, 0] {
        let full = fx.assert_parity(
            SYM_READ,
            "teams_read",
            &json!({"since": "2026-12-31T10:05:00Z", "limit": limit}),
        );
        assert!(full.notes.is_empty(), "limit={limit}: {:?}", full.notes);
    }

    // teams_attachments_list: 1 of 2 occurrences at limit=1; exact fit at 2 and unlimited at 0 quiet.
    let att_capped = fx.assert_parity(
        SYM_ATTACHMENTS_LIST,
        "teams_attachments_list",
        &json!({"limit": 1}),
    );
    assert_eq!(
        att_capped.notes,
        vec!["showing newest 1 of 2 Teams attachment(s); pass a larger limit or limit=0 for all".to_owned()]
    );
    for limit in [2, 0] {
        let full = fx.assert_parity(
            SYM_ATTACHMENTS_LIST,
            "teams_attachments_list",
            &json!({"limit": limit}),
        );
        assert!(full.notes.is_empty(), "limit={limit}: {:?}", full.notes);
    }

    // teams_search: 3 matching versions (excluding "abc bcd" trigram false candidate).
    for (literal, order) in [(false, "top"), (true, "newest")] {
        let capped = fx.assert_parity(
            SYM_SEARCH,
            "teams_search",
            &json!({"query": "abcd", "literal": literal, "limit": 1}),
        );
        assert_eq!(
            capped.notes,
            vec![format!(
                "showing {order} 1 of 3 matching Teams message version(s); pass a larger limit or limit=0 for all"
            )]
        );
        for limit in [3, 0] {
            let full = fx.assert_parity(
                SYM_SEARCH,
                "teams_search",
                &json!({"query": "abcd", "literal": literal, "limit": limit}),
            );
            assert!(
                full.notes.is_empty(),
                "literal={literal} limit={limit}: {:?}",
                full.notes
            );
        }
    }

    // Partial cover + capped search: unread foundation notes and truncation note match in order.
    let mut extra = Fragment::empty();
    let extra_name = extra.put("unmaintained-scope".to_owned());
    extra += entity! { metadata::name: extra_name };
    let unread_hash = fx.raw_commit_teams(extra);
    for (literal, order) in [(false, "top"), (true, "newest")] {
        let partial = fx.assert_parity(
            SYM_SEARCH,
            "teams_search",
            &json!({"query": "abcd", "literal": literal, "limit": 1}),
        );
        assert_eq!(partial.notes.len(), 3, "{:?}", partial.notes);
        assert!(partial.notes[0].contains(&unread_hash));
        assert!(partial.notes[1].contains(&unread_hash));
        assert_eq!(
            partial.notes[2],
            format!(
                "showing {order} 1 of 3 matching Teams message version(s); pass a larger limit or limit=0 for all"
            )
        );
    }
}
