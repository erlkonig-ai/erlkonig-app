//! Pure-pile Mail faculty tools (`mail_account_list`, `mail_outbox`,
//! `mail_list`, `mail_read`, `mail_show`, `mail_attachments`, `mail_search`) as a native Rust
//! guest (`guests/mail`), verified byte-for-byte against hosted
//! `faculties::mail::mcp::Mail`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{Result, anyhow};
use faculties::mail::{self as mail_model, mcp as hosted_mcp};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::relations::{self as relations_model, ProfileInput};
use faculties::schemas::decide::DEFAULT_SCOPE_ID as DECISIONS;
use faculties::schemas::files::{
    DEFAULT_SCOPE_ID as FILES, KIND_FILE, KIND_MEDIA_TYPE, file as file_attrs,
};
use faculties::schemas::mail::{
    DEFAULT_SCOPE_ID as MAIL, IMPORT_RECEIVED, IMPORT_SENT, KIND_ATTACHMENT_OCCURRENCE,
    KIND_IMPORTED_OBSERVATION, KIND_MAIL_ACCOUNT, KIND_OUTGOING_OBSERVATION,
    KIND_PARSED_PROJECTION, KIND_POP_OBSERVATION, KIND_WIRE_MESSAGE, RECIPE_RFC5322_V1,
    attachment_occurrence, imported, observation, projection, wire,
};
use faculties::schemas::relations::{DEFAULT_SCOPE_ID as RELATIONS, KIND_PERSON_ID};
use faculties::secrets::DEFAULT_SCOPE_ID as SECRETS;
use faculties::storage::Storage;
use serde_json::{Value, json};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::{RawBytes, SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::{Blake3, Handle, Hash, NsTAIInterval};
use triblespace::prelude::{ExclusiveId, Fragment, Id, Inline, genid};

use super::*;
use crate::faculty_artifact::{FacultyExportSpec, LoadedFaculty, artifact_resource};
use crate::rust_faculty::{
    DEFAULT_RUST_GUEST_DIRECT_CRATES, DEFAULT_RUST_GUEST_PACKAGE, RustBuildSpec, RustDepKit,
    RustSourceFile, RustToolchain, build_input_resource as rust_build_input_resource,
    compile_verified_sources,
};

const SYM_ACCOUNT_LIST: &str = "erlkonig_mail_account_list";
const SYM_OUTBOX: &str = "erlkonig_mail_outbox";
const SYM_LIST: &str = "erlkonig_mail_list";
const SYM_READ: &str = "erlkonig_mail_read";
const SYM_SHOW: &str = "erlkonig_mail_show";
const SYM_ATTACHMENTS: &str = "erlkonig_mail_attachments";

const SYM_SEARCH: &str = "erlkonig_mail_search";

const ALL_SYMBOLS: [&str; 7] = [
    SYM_SEARCH,
    SYM_ACCOUNT_LIST,
    SYM_OUTBOX,
    SYM_LIST,
    SYM_READ,
    SYM_SHOW,
    SYM_ATTACHMENTS,
];

static MAIL_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-mail-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-mail-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_mail_guest.dylib"
    } else {
        "liberlkonig_mail_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

fn tai_point_secs(tai_secs_since_1900: i64) -> Inline<NsTAIInterval> {
    let ns = i128::from(tai_secs_since_1900) * 1_000_000_000;
    let be = ((ns as u128) ^ (1u128 << 127)).to_be_bytes();
    let mut raw = [0u8; 32];
    raw[0..16].copy_from_slice(&be);
    raw[16..32].copy_from_slice(&be);
    Inline::new(raw)
}

fn id_from_byte(b: u8) -> Id {
    Id::new([b; 16]).unwrap()
}

struct MailFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    mail_source: Collection<SimpleArchive>,
    files_source: Collection<SimpleArchive>,
    relations_source: Collection<SimpleArchive>,
    decisions_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Mail,
    guest_host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

impl MailFixture {
    fn new(include_secrets_for_hosted: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let (mail_source, files_source, relations_source, decisions_source, secrets_source) =
            storage
                .with_store(|store, signer, _| {
                    let policy = private_policy(signer.verifying_key());
                    let m = store
                        .collection("mail-guest", policy.clone())
                        .map_err(|e| anyhow!("{e:?}"))?;
                    let f = store
                        .collection("files-guest", policy.clone())
                        .map_err(|e| anyhow!("{e:?}"))?;
                    let r = store
                        .collection("relations-guest", policy.clone())
                        .map_err(|e| anyhow!("{e:?}"))?;
                    let d = store
                        .collection("decisions-guest", policy.clone())
                        .map_err(|e| anyhow!("{e:?}"))?;
                    let s = if include_secrets_for_hosted {
                        Some(
                            store
                                .collection("mail-hosted-secrets", policy)
                                .map_err(|e| anyhow!("{e:?}"))?,
                        )
                    } else {
                        None
                    };
                    store.flush().map_err(|e| anyhow!("{e:?}"))?;
                    Ok((m, f, r, d, s))
                })
                .unwrap();

        let mut hosted_collections = BTreeMap::from([
            (MAIL, mail_source.into()),
            (FILES, files_source.into()),
            (RELATIONS, relations_source.into()),
            (DECISIONS, decisions_source.into()),
        ]);
        if let Some(s) = secrets_source {
            hosted_collections.insert(SECRETS, s.into());
        }
        let guest_collections = BTreeMap::from([
            (MAIL, mail_source.into()),
            (FILES, files_source.into()),
            (RELATIONS, relations_source.into()),
        ]);
        let scoped = storage.clone().with_collections(hosted_collections);
        let guest_scoped = storage.with_collections(guest_collections);
        let hosted = hosted_mcp::Mail::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xC7; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &MAIL_IMAGE),
            &MAIL_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: scoped,
            mail_source,
            files_source,
            relations_source,
            decisions_source,
            hosted,
            guest_host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([MAIL, RELATIONS, FILES]),
                allowed_write_roles: BTreeSet::from([MAIL]),
                scoped_storage: guest_scoped,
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

    fn commit_mail(&self, fragment: Fragment) {
        self.commit_to(self.mail_source, fragment);
    }

    fn commit_files(&self, fragment: Fragment) {
        self.commit_to(self.files_source, fragment);
    }

    fn commit_relations(&self, fragment: Fragment) {
        self.commit_to(self.relations_source, fragment);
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

    fn raw_commit_mail(&self, fragment: Fragment) -> String {
        self.storage
            .with_store(|store, signer, _| {
                let handle = store
                    .commit(self.mail_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(hex::encode(handle.data().raw))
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
                other => panic!("unexpected hosted Mail output part: {other:?}"),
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
                other => panic!("unexpected guest Mail output part: {other:?}"),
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

    fn mail_foundation_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot().map_err(|e| anyhow!("{e:?}"))?;
                let admitted = self
                    .mail_source
                    .admitted(&snap)
                    .map_err(|e| anyhow!("{e:?}"))?;
                Ok(admitted.len())
            })
            .unwrap()
    }
}

/// Seed a rich fixture with accounts (missing, forked, enabled, disabled+quiet),
/// drafts (pending, uncertain, accepted, multiple attempts), IMAP/POP/imported/outgoing
/// messages, attachment residency states, and Relations personas + `same_as` link.
struct SeededMail {
    alice: Id,
    alice_alt: Id,
    retired: Id,
    wire_imap: Id,
    wire_pop_spam: Id,
    wire_imported: Id,
    wire_outgoing: Id,
}

fn seed_rich_mail(fx: &MailFixture) -> SeededMail {
    let alice = fx.add_person("Alice", Some("ali"), false);
    let alice_alt = fx.add_person("Alice Alt", None, false);
    let retired = fx.add_person("Retired Reader", None, true);

    // Settle `alice` and `alice_alt` as `same_as` so reading as `alice_alt`
    // marks the wire read for `alice` too.
    let verdict_frag =
        relations_model::identity_verdict_fragment(alice, alice_alt, true, &[]).unwrap();
    fx.commit_relations(verdict_frag);

    // 1. Accounts: MISSING, FORKED, enabled, disabled+quiet.
    let acct_missing = id_from_byte(0x11);
    fx.commit_mail(
        entity! { ExclusiveId::force_ref(&acct_missing) @ metadata::tag: &KIND_MAIL_ACCOUNT },
    );

    let acct_enabled = id_from_byte(0x12);
    let (frag, cfg_enabled) = mail_model::account_config_fragment(
        acct_enabled,
        mail_model::AccountConfigInput {
            address: "inbox@example.test".into(),
            display_name: "Inbox".into(),
            imap_endpoint: "imap.example.test:993".into(),
            smtp_endpoint: "smtp.example.test:465".into(),
            username: "inbox@example.test".into(),
            credential: id_from_byte(0x91),
            enabled: true,
            quiet: false,
            predecessors: vec![],
        },
    )
    .unwrap();
    fx.commit_mail(frag);

    let acct_quiet = id_from_byte(0x13);
    let (frag, _) = mail_model::account_config_fragment(
        acct_quiet,
        mail_model::AccountConfigInput {
            address: "archive@example.test".into(),
            display_name: "Archive".into(),
            imap_endpoint: "imap.example.test:993".into(),
            smtp_endpoint: "smtp.example.test:465".into(),
            username: "archive@example.test".into(),
            credential: id_from_byte(0x92),
            enabled: false,
            quiet: true,
            predecessors: vec![],
        },
    )
    .unwrap();
    fx.commit_mail(frag);

    let acct_forked = id_from_byte(0x14);
    let (frag_a, _) = mail_model::account_config_fragment(
        acct_forked,
        mail_model::AccountConfigInput {
            address: "fork-a@example.test".into(),
            display_name: "Fork A".into(),
            imap_endpoint: "imap.example.test:993".into(),
            smtp_endpoint: "smtp.example.test:465".into(),
            username: "fork-a@example.test".into(),
            credential: id_from_byte(0x93),
            enabled: true,
            quiet: false,
            predecessors: vec![],
        },
    )
    .unwrap();
    let (frag_b, _) = mail_model::account_config_fragment(
        acct_forked,
        mail_model::AccountConfigInput {
            address: "fork-b@example.test".into(),
            display_name: "Fork B".into(),
            imap_endpoint: "imap.example.test:993".into(),
            smtp_endpoint: "smtp.example.test:465".into(),
            username: "fork-b@example.test".into(),
            credential: id_from_byte(0x94),
            enabled: true,
            quiet: false,
            predecessors: vec![],
        },
    )
    .unwrap();
    fx.commit_mail(frag_a);
    fx.commit_mail(frag_b);

    // 2. Outbox drafts: pending, uncertain, accepted, multiple attempts.
    let make_draft = |nonce_byte: u8, subject: &str| {
        let pub_ = mail_model::draft_publication(mail_model::DraftInput {
            nonce: id_from_byte(nonce_byte),
            account: acct_enabled,
            envelope_from: "inbox@example.test".into(),
            to: vec!["peer@example.test".into()],
            cc: vec![],
            bcc: vec![],
            subject: subject.into(),
            body: "Draft body".into(),
            attachments: vec![],
            in_reply_to: vec![],
            references: vec![],
            created_at: tai_point_secs(3_900_000_000),
        })
        .unwrap();
        fx.commit_mail(pub_.mail);
        fx.commit_to(fx.decisions_source, pub_.decisions);
        (pub_.draft, pub_.decision)
    };
    let (_draft_pending, _) = make_draft(0x21, "Pending hello");
    let (draft_uncertain, dec_uncertain) = make_draft(0x22, "Uncertain hello");
    let (draft_accepted, dec_accepted) = make_draft(0x23, "Accepted hello");
    let (draft_multi, dec_multi) = make_draft(0x24, "Multi-attempt hello");

    let (att_unc, _) = mail_model::send_attempt_fragment(mail_model::SendAttemptInput {
        draft: draft_uncertain,
        config: cfg_enabled,
        decision: dec_uncertain,
        decision_heads: vec![id_from_byte(0x31)],
        raw: b"From: inbox@example.test\r\nSubject: Uncertain\r\n\r\nHi\r\n".to_vec(),
        envelope_from: "inbox@example.test".into(),
        to: vec!["peer@example.test".into()],
        cc: vec![],
        bcc: vec![],
    })
    .unwrap();
    fx.commit_mail(att_unc);

    let (att_acc, att_acc_id) = mail_model::send_attempt_fragment(mail_model::SendAttemptInput {
        draft: draft_accepted,
        config: cfg_enabled,
        decision: dec_accepted,
        decision_heads: vec![id_from_byte(0x32)],
        raw: b"From: inbox@example.test\r\nSubject: Accepted\r\n\r\nHi\r\n".to_vec(),
        envelope_from: "inbox@example.test".into(),
        to: vec!["peer@example.test".into()],
        cc: vec![],
        bcc: vec![],
    })
    .unwrap();
    fx.commit_mail(att_acc);
    let (acc_frag, _) = mail_model::smtp_acceptance_fragment(att_acc_id, 250, "2.0.0 OK").unwrap();
    fx.commit_mail(acc_frag);

    for (i, body) in [(0x33u8, b"body1".as_slice()), (0x34u8, b"body2".as_slice())] {
        let (att_m, _) = mail_model::send_attempt_fragment(mail_model::SendAttemptInput {
            draft: draft_multi,
            config: cfg_enabled,
            decision: dec_multi,
            decision_heads: vec![id_from_byte(i)],
            raw: body.to_vec(),
            envelope_from: "inbox@example.test".into(),
            to: vec!["peer@example.test".into()],
            cc: vec![],
            bcc: vec![],
        })
        .unwrap();
        fx.commit_mail(att_m);
    }

    // 3. Inbound IMAP message with claimed Message-ID, To, Cc, and mixed attachments:
    //    - ordinal 0: resident attachment from real RFC-5322 multipart
    //    - ordinal 1: occurrence pointing to a missing Files record
    //    - ordinal 2: occurrence pointing to a Files record whose content blob is absent
    //    - missing occurrence facts (unattached occurrence ID on projection)
    let raw_imap = concat!(
        "From: Bob <bob@example.test>\r\n",
        "To: Alice <alice@example.test>, Carol <carol@example.test>\r\n",
        "Cc: Dave <dave@example.test>\r\n",
        "Subject: Quarterly notes\r\n",
        "Message-ID: <imap-msg-01@example.test>\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"B1\"\r\n",
        "\r\n",
        "--B1\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n",
        "\r\n",
        "Hello from IMAP body.\r\n",
        "--B1\r\n",
        "Content-Type: text/plain; name=\"report.txt\"\r\n",
        "Content-Disposition: attachment; filename=\"report.txt\"\r\n",
        "\r\n",
        "Attachment payload bytes\r\n",
        "--B1--\r\n",
    );
    let imap_pub = mail_model::imap_publication(
        acct_enabled,
        cfg_enabled,
        "INBOX",
        42,
        1001,
        raw_imap.as_bytes(),
    )
    .unwrap();
    let wire_imap = imap_pub.wire;
    let proj_imap = imap_pub.projection;
    fx.commit_files(imap_pub.files);
    fx.commit_mail(imap_pub.mail);

    // Add extra attachment occurrences to `proj_imap` to exercise every
    // NotResident branch byte-for-byte.
    let missing_file_id = id_from_byte(0x41);
    let occ_missing_file = entity! {
        metadata::tag: &KIND_ATTACHMENT_OCCURRENCE,
        attachment_occurrence::source: &imap_pub.observation,
        attachment_occurrence::recipe: &RECIPE_RFC5322_V1,
        attachment_occurrence::ordinal: 1u64,
        attachment_occurrence::file: &missing_file_id,
    };
    let occ_missing_file_id = occ_missing_file.root().unwrap();

    // A Files record whose content blob handle is never written to the pile.
    let absent_content: Inline<Handle<RawBytes>> = Inline::new([0xEE; 32]);
    let mut partial_file_frag = Fragment::empty();
    let mt_name = partial_file_frag.put("application/octet-stream".to_owned());
    let mt_ent = entity! {
        metadata::tag: &KIND_MEDIA_TYPE,
        metadata::name: mt_name,
    };
    let mt_id = mt_ent.root().unwrap();
    let fname = partial_file_frag.put("missing-bytes.bin".to_owned());
    let file_ent = entity! {
        metadata::tag: &KIND_FILE,
        file_attrs::content: absent_content,
        file_attrs::name: fname,
        file_attrs::media_type: &mt_id,
    };
    let partial_file_id = file_ent.root().unwrap();
    partial_file_frag += mt_ent;
    partial_file_frag += file_ent;
    fx.commit_files(partial_file_frag);

    let occ_missing_blob = entity! {
        metadata::tag: &KIND_ATTACHMENT_OCCURRENCE,
        attachment_occurrence::source: &imap_pub.observation,
        attachment_occurrence::recipe: &RECIPE_RFC5322_V1,
        attachment_occurrence::ordinal: 2u64,
        attachment_occurrence::file: &partial_file_id,
    };
    let occ_missing_blob_id = occ_missing_blob.root().unwrap();
    let occ_no_facts_id = id_from_byte(0x42);

    let mut extra_occ = Fragment::empty();
    extra_occ += occ_missing_file;
    extra_occ += occ_missing_blob;
    extra_occ += entity! { ExclusiveId::force_ref(&proj_imap) @
        projection::attachment: &occ_missing_file_id,
        projection::attachment: &occ_missing_blob_id,
        projection::attachment: &occ_no_facts_id,
    };
    fx.commit_mail(extra_occ);

    // 4. Inbound POP message with raw-digest identity (no Message-ID), no From, spam=true, no attachments.
    let raw_digest_val: Inline<Hash<Blake3>> = Inline::new([0x55; 32]);
    let wire_pop_frag = entity! {
        metadata::tag: &KIND_WIRE_MESSAGE,
        wire::raw_digest: raw_digest_val,
    };
    let wire_pop_spam = wire_pop_frag.root().unwrap();
    let mut pop_frag = Fragment::empty();
    let pop_raw = pop_frag.put::<RawBytes, _>(b"Subject: Win prizes\r\n\r\nSpam body".to_vec());
    let pop_uidl = pop_frag.put("uidl-01".to_owned());
    let pop_obs = entity! {
        metadata::tag: &KIND_POP_OBSERVATION,
        observation::wire: &wire_pop_spam,
        observation::account: &acct_enabled,
        observation::config: &cfg_enabled,
        observation::uidl: pop_uidl,
        observation::raw: pop_raw,
    };
    let pop_obs_id = pop_obs.root().unwrap();
    let pop_subj = pop_frag.put("Win prizes".to_owned());
    let pop_body = pop_frag.put("Spam body".to_owned());
    let pop_proj = entity! {
        metadata::tag: &KIND_PARSED_PROJECTION,
        projection::source: &pop_obs_id,
        projection::recipe: &RECIPE_RFC5322_V1,
        projection::subject: pop_subj,
        projection::body: pop_body,
        projection::spam: true,
    };
    pop_frag += wire_pop_frag;
    pop_frag += pop_obs;
    pop_frag += pop_proj;
    fx.commit_mail(pop_frag);

    // 5. Imported RECEIVED message (must appear in inbox) + Imported SENT & Outgoing (must NOT appear in inbox).
    let mut imp_frag = Fragment::empty();
    let imp_mid = imp_frag.put("<imported-recv@example.test>".to_owned());
    let imp_wire = entity! {
        metadata::tag: &KIND_WIRE_MESSAGE,
        wire::claimed_message_id: imp_mid,
    };
    let wire_imported = imp_wire.root().unwrap();
    let imp_obs = entity! {
        metadata::tag: &KIND_IMPORTED_OBSERVATION,
        imported::direction: &IMPORT_RECEIVED,
        observation::wire: &wire_imported,
    };
    let imp_obs_id = imp_obs.root().unwrap();
    let imp_from = imp_frag.put("legacy@example.test".to_owned());
    let imp_subj = imp_frag.put("Imported letter".to_owned());
    let imp_body = imp_frag.put("Old archive body".to_owned());
    let imp_proj = entity! {
        metadata::tag: &KIND_PARSED_PROJECTION,
        projection::source: &imp_obs_id,
        projection::recipe: &RECIPE_RFC5322_V1,
        projection::from: imp_from,
        projection::subject: imp_subj,
        projection::body: imp_body,
        projection::spam: false,
    };
    imp_frag += imp_wire;
    imp_frag += imp_obs;
    imp_frag += imp_proj;
    fx.commit_mail(imp_frag);

    // Outgoing + Imported SENT (both excluded from inbox, readable via mail_show).
    let mut out_frag = Fragment::empty();
    let out_mid = out_frag.put("<outgoing-01@example.test>".to_owned());
    let out_wire = entity! {
        metadata::tag: &KIND_WIRE_MESSAGE,
        wire::claimed_message_id: out_mid,
    };
    let wire_outgoing = out_wire.root().unwrap();
    let out_obs = entity! {
        metadata::tag: &KIND_OUTGOING_OBSERVATION,
        observation::wire: &wire_outgoing,
        observation::attempt: &att_acc_id,
    };
    let out_obs_id = out_obs.root().unwrap();
    let out_from = out_frag.put("inbox@example.test".to_owned());
    let out_subj = out_frag.put("Sent note".to_owned());
    let out_body = out_frag.put("Outgoing body".to_owned());
    let out_proj = entity! {
        metadata::tag: &KIND_PARSED_PROJECTION,
        projection::source: &out_obs_id,
        projection::recipe: &RECIPE_RFC5322_V1,
        projection::from: out_from,
        projection::subject: out_subj,
        projection::body: out_body,
        projection::spam: false,
    };
    let sent_obs = entity! {
        metadata::tag: &KIND_IMPORTED_OBSERVATION,
        imported::direction: &IMPORT_SENT,
        observation::wire: &wire_outgoing,
    };
    let sent_obs_id = sent_obs.root().unwrap();
    let sent_proj = entity! {
        metadata::tag: &KIND_PARSED_PROJECTION,
        projection::source: &sent_obs_id,
        projection::recipe: &RECIPE_RFC5322_V1,
        projection::from: out_from,
        projection::subject: out_subj,
        projection::body: out_body,
        projection::spam: false,
    };
    out_frag += out_wire;
    out_frag += out_obs;
    out_frag += out_proj;
    out_frag += sent_obs;
    out_frag += sent_proj;
    fx.commit_mail(out_frag);

    SeededMail {
        alice,
        alice_alt,
        retired,
        wire_imap,
        wire_pop_spam,
        wire_imported,
        wire_outgoing,
    }
}

#[test]
fn mail_guest_all_6_tools_match_hosted_byte_for_byte() {
    let fx = MailFixture::new(true);
    let seeded = seed_rich_mail(&fx);

    // 1. `mail_account_list`: MISSING, FORKED, enabled, disabled+quiet.
    let accounts = fx.assert_parity(SYM_ACCOUNT_LIST, "mail_account_list", &json!({}));
    assert!(accounts.text.contains("MISSING"));
    assert!(accounts.text.contains("FORKED"));
    assert!(accounts.text.contains("inbox@example.test  enabled"));
    assert!(
        accounts
            .text
            .contains("archive@example.test  disabled  quiet")
    );

    // 2. `mail_outbox`: pending, UNCERTAIN, accepted, INVALID multiple attempts.
    let outbox = fx.assert_parity(SYM_OUTBOX, "mail_outbox", &json!({}));
    assert!(outbox.text.contains("pending  Pending hello"));
    assert!(outbox.text.contains("UNCERTAIN attempt="));
    assert!(outbox.text.contains("accepted attempt="));
    assert!(
        outbox
            .text
            .contains("INVALID multiple attempts  Multi-attempt hello")
    );

    // 3. `mail_list`: all combinations of unread/spam, using label and alias.
    //    Outgoing & imported-sent wires must be excluded.
    let before_list = fx.assert_parity(
        SYM_LIST,
        "mail_list",
        &json!({"persona": "Alice", "unread": false, "spam": false}),
    );
    assert!(before_list.text.contains("Quarterly notes"));
    assert!(
        before_list
            .text
            .contains("UNREAD/spam  (no From)  Win prizes")
    );
    assert!(before_list.text.contains("Imported letter"));
    assert!(!before_list.text.contains("Sent note"));

    fx.assert_parity(
        SYM_LIST,
        "mail_list",
        &json!({"persona": "ali", "unread": true, "spam": true}),
    );

    // 4. `mail_show` (claimed Message-ID with Cc + attachments, raw-digest `(not claimed)`,
    //    and multi-projection outgoing wire) MUST leave unread unchanged.
    let imap_prefix = format!("{:x}", seeded.wire_imap)[..8].to_owned();
    let shown_imap = fx.assert_parity(SYM_SHOW, "mail_show", &json!({"message": imap_prefix}));
    assert!(
        shown_imap
            .text
            .contains("Message-ID: imap-msg-01@example.test")
    );
    assert!(shown_imap.text.contains("Cc: Dave <dave@example.test>"));
    assert!(shown_imap.text.contains("Attachment occurrences:"));

    let shown_pop = fx.assert_parity(
        SYM_SHOW,
        "mail_show",
        &json!({"message": format!("{:x}", seeded.wire_pop_spam)}),
    );
    assert!(shown_pop.text.contains("Message-ID: (not claimed)"));

    fx.assert_parity(
        SYM_SHOW,
        "mail_show",
        &json!({"message": format!("{:x}", seeded.wire_outgoing)}),
    );

    // 5. `mail_attachments`: mixed resident + NotResident branches + empty message.
    //    MUST also leave unread unchanged.
    let att_imap = fx.assert_parity(
        SYM_ATTACHMENTS,
        "mail_attachments",
        &json!({"message": imap_prefix}),
    );
    assert!(att_imap.text.contains("0  \"report.txt\"  text/plain"));
    assert!(att_imap.text.contains("not resident (Files record "));
    assert!(att_imap.text.contains("not resident (content blob "));
    assert!(att_imap.text.contains("?  not resident (occurrence facts)"));

    let att_empty = fx.assert_parity(
        SYM_ATTACHMENTS,
        "mail_attachments",
        &json!({"message": format!("{:x}", seeded.wire_pop_spam)}),
    );
    assert_eq!(att_empty.text, "No attachments.\n");

    // Verify `mail_show` and `mail_attachments` did not mark anything read.
    let after_reads = fx.assert_parity(
        SYM_LIST,
        "mail_list",
        &json!({"persona": "Alice", "unread": true}),
    );
    assert_eq!(after_reads.text, before_list.text);

    // 6. `mail_read` as `alice_alt` (same_as `alice`) marks `wire_imap` read for BOTH,
    //    and repeating `mail_read` produces the exact same intrinsic observation ID.
    let read_guest = fx
        .call_guest(
            SYM_READ,
            &json!({"persona": format!("{:x}", seeded.alice_alt), "message": imap_prefix}),
        )
        .unwrap();
    let read_guest_repeat = fx
        .call_guest(
            SYM_READ,
            &json!({"persona": format!("{:x}", seeded.alice_alt), "message": format!("{:x}", seeded.wire_imap)}),
        )
        .unwrap();
    let read_hosted = fx
        .call_hosted(
            "mail_read",
            &json!({"persona": format!("{:x}", seeded.alice_alt), "message": imap_prefix}),
        )
        .unwrap();
    assert_eq!(read_guest, read_guest_repeat);
    assert_eq!(read_guest, read_hosted);

    // `wire_imap` is now `read` for `Alice` (via settled `same_as` identity component)!
    let unread_after = fx.assert_parity(
        SYM_LIST,
        "mail_list",
        &json!({"persona": "Alice", "unread": true}),
    );
    assert!(!unread_after.text.contains("Quarterly notes"));
    assert!(unread_after.text.contains("Win prizes"));
    assert!(unread_after.text.contains("Imported letter"));

    let all_after = fx.assert_parity(
        SYM_LIST,
        "mail_list",
        &json!({"persona": "Alice", "unread": false}),
    );
    assert!(
        all_after
            .text
            .contains(&format!("{:x}  read  ", seeded.wire_imap))
    );

    // Keep fields used.
    assert_ne!(seeded.alice, seeded.retired);
    assert_ne!(seeded.wire_imported, seeded.wire_outgoing);
}

#[test]
fn mail_guest_zero_secrets_and_zero_decisions_scoping() {
    // Notice `include_secrets_for_hosted: false`: NO Secrets collection exists
    // in the pile, and `DECISIONS` is NOT admitted to the guest invocation.
    let fx = MailFixture::new(false);
    let seeded = seed_rich_mail(&fx);

    // Mail-only tools succeed with ONLY `{MAIL}` admitted and empty write roles.
    let mail_only = BTreeSet::from([MAIL]);
    let no_writes = BTreeSet::new();
    let accounts = fx
        .call_guest_scoped(
            SYM_ACCOUNT_LIST,
            mail_only.clone(),
            no_writes.clone(),
            &json!({}),
        )
        .unwrap();
    assert!(accounts.text.contains("inbox@example.test"));

    let outbox = fx
        .call_guest_scoped(SYM_OUTBOX, mail_only.clone(), no_writes.clone(), &json!({}))
        .unwrap();
    assert!(outbox.text.contains("Pending hello"));

    let shown = fx
        .call_guest_scoped(
            SYM_SHOW,
            mail_only,
            no_writes.clone(),
            &json!({"message": format!("{:x}", seeded.wire_imap)}),
        )
        .unwrap();
    assert!(shown.text.contains("Hello from IMAP body."));

    // `mail_list` needs only `{MAIL, RELATIONS}`.
    let listed = fx
        .call_guest_scoped(
            SYM_LIST,
            BTreeSet::from([MAIL, RELATIONS]),
            no_writes.clone(),
            &json!({"persona": "Alice"}),
        )
        .unwrap();
    assert!(listed.text.contains("Quarterly notes"));

    // `mail_attachments` needs only `{MAIL, FILES}`.
    let att = fx
        .call_guest_scoped(
            SYM_ATTACHMENTS,
            BTreeSet::from([MAIL, FILES]),
            no_writes,
            &json!({"message": format!("{:x}", seeded.wire_imap)}),
        )
        .unwrap();
    assert!(att.text.contains("\"report.txt\""));

    // `mail_read` needs only `{MAIL, RELATIONS}` read and `{MAIL}` write.
    let read_res = fx
        .call_guest_scoped(
            SYM_READ,
            BTreeSet::from([MAIL, RELATIONS]),
            BTreeSet::from([MAIL]),
            &json!({"persona": "Alice", "message": format!("{:x}", seeded.wire_imap)}),
        )
        .unwrap();
    assert!(
        read_res
            .text
            .starts_with(&format!("Read {:x} (", seeded.wire_imap))
    );
}

#[test]
fn mail_guest_partial_cover_stays_tolerant_and_surfaces_unread_notes() {
    let fx = MailFixture::new(false);
    let seeded = seed_rich_mail(&fx);

    // Raw-commit an un-maintained foundation to `mail_source` so the Mail cover
    // is partial and unread-foundation notes are surfaced.
    let before_foundations = fx.mail_foundation_count();
    let mut extra = Fragment::empty();
    let extra_name = extra.put("unmaintained-mail".to_owned());
    extra += entity! { metadata::name: extra_name };
    let unread_hash = fx.raw_commit_mail(extra);
    assert_eq!(fx.mail_foundation_count(), before_foundations + 1);

    let stranded_prefix = &unread_hash[..12];
    for (sym, args) in [
        (SYM_ACCOUNT_LIST, json!({})),
        (SYM_OUTBOX, json!({})),
        (SYM_LIST, json!({"persona": "Alice"})),
        (
            SYM_SHOW,
            json!({"message": format!("{:x}", seeded.wire_imap)}),
        ),
        (
            SYM_ATTACHMENTS,
            json!({"message": format!("{:x}", seeded.wire_imap)}),
        ),
        // `mail_read` stays tolerant over partial covers (matching hosted
        // `with_read_operation` + `cmd_read`) and still publishes seen evidence.
        (
            SYM_READ,
            json!({"persona": "Alice", "message": format!("{:x}", seeded.wire_imap)}),
        ),
    ] {
        let res = fx
            .call_guest(sym, &args)
            .unwrap_or_else(|e| panic!("partial-cover {sym} failed: {e:#}"));
        assert!(
            res.notes.iter().any(|n| n.contains(&stranded_prefix)),
            "expected unread-foundation note containing {stranded_prefix} for {sym}, got {:?}",
            res.notes
        );
    }
    // Verify `mail_read` actually appended its foundation over the partial cover.
    assert_eq!(fx.mail_foundation_count(), before_foundations + 2);
}

#[test]
fn mail_guest_refuses_invalid_args_and_read_only_pin() {
    let fx = MailFixture::new(false);
    let seeded = seed_rich_mail(&fx);
    let before = fx.mail_foundation_count();

    // Read-only invocation (`allowed_write_roles` empty) refuses `mail_read` with zero writes.
    assert!(
        fx.call_guest_scoped(
            SYM_READ,
            BTreeSet::from([MAIL, RELATIONS]),
            BTreeSet::new(),
            &json!({"persona": "Alice", "message": format!("{:x}", seeded.wire_imap)}),
        )
        .is_err()
    );
    assert_eq!(fx.mail_foundation_count(), before);

    // Missing required role refusals.
    assert!(
        fx.call_guest_scoped(
            SYM_ACCOUNT_LIST,
            BTreeSet::new(),
            BTreeSet::new(),
            &json!({}),
        )
        .is_err()
    );
    assert!(
        fx.call_guest_scoped(
            SYM_LIST,
            BTreeSet::from([MAIL]),
            BTreeSet::new(),
            &json!({"persona": "Alice"}),
        )
        .is_err()
    );
    assert!(
        fx.call_guest_scoped(
            SYM_ATTACHMENTS,
            BTreeSet::from([MAIL]),
            BTreeSet::new(),
            &json!({"message": format!("{:x}", seeded.wire_imap)}),
        )
        .is_err()
    );

    // Unknown arguments, empty/NUL inputs, retired persona, missing projection.
    assert!(
        fx.call_guest(SYM_ACCOUNT_LIST, &json!({"extra": 1}))
            .is_err()
    );
    assert!(fx.call_guest(SYM_OUTBOX, &json!({"extra": 1})).is_err());
    assert!(fx.call_guest(SYM_LIST, &json!({"persona": "   "})).is_err());
    assert!(
        fx.call_guest(SYM_LIST, &json!({"persona": "a\0b"}))
            .is_err()
    );
    assert!(
        fx.call_guest(SYM_LIST, &json!({"persona": "Retired Reader"}))
            .is_err()
    );
    assert!(fx.call_guest(SYM_SHOW, &json!({"message": ""})).is_err());
    assert!(
        fx.call_guest(SYM_SHOW, &json!({"message": "deadbeef"}))
            .is_err()
    );
    assert!(
        fx.call_guest(
            SYM_SHOW,
            &json!({"message": format!("{:x}", id_from_byte(0xFE))}),
        )
        .is_err()
    );
    assert!(
        fx.call_guest(
            SYM_READ,
            &json!({"persona": "Retired Reader", "message": format!("{:x}", seeded.wire_imap)}),
        )
        .is_err()
    );

    // Contradictory Relations `IdentityComponents` triangle
    // (`alice == alice_alt`, `alice_alt == alice_third`, `alice != alice_third`)
    // fails closed in `mail_list`.
    let alice_third = fx.add_person("Alice Third", None, false);
    fx.commit_relations(
        relations_model::identity_verdict_fragment(seeded.alice_alt, alice_third, true, &[])
            .unwrap(),
    );
    fx.commit_relations(
        relations_model::identity_verdict_fragment(seeded.alice, alice_third, false, &[]).unwrap(),
    );
    assert!(
        fx.call_guest(SYM_LIST, &json!({"persona": "Alice"}))
            .is_err()
    );
}

#[test]
fn mail_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = MailFixture::new(false);
    let seeded = seed_rich_mail(&fx);

    let rust_tc = RustToolchain::discover().unwrap();
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("mail-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let mail_src_dir = guests_dir.join("mail/src");
    let schemas_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let lib_src = std::fs::read_to_string(mail_src_dir.join("lib.rs"))
        .unwrap()
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/mail.rs"]"#,
            r#"#[path = "mail_schema.rs"]"#,
        )
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/relations.rs"]"#,
            r#"#[path = "relations_schema.rs"]"#,
        );
    let mail_schema_src = std::fs::read_to_string(schemas_dir.join("mail.rs")).unwrap();
    let relations_schema_src = std::fs::read_to_string(schemas_dir.join("relations.rs")).unwrap();

    let (h_lib, h_mail, h_rel) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_mail: Inline<Handle<UTF8String>> = store
                .put(mail_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_rel: Inline<Handle<UTF8String>> = store
                .put(relations_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_mail, h_rel))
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
                path: "mail_schema.rs",
                blob_handle: h_mail,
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
            ("mail_schema.rs", mail_schema_src),
            ("relations_schema.rs", relations_schema_src),
        ],
        scratch.path(),
    )
    .expect("compile mail guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    let accounts = fx.call_guest(SYM_ACCOUNT_LIST, &json!({})).unwrap();
    assert!(accounts.text.contains("inbox@example.test"));
    mail_model::index::index(&fx.storage).unwrap();
    let result = fx.assert_parity(SYM_SEARCH, "mail_search", &json!({"query":"Quarterly"}));
    assert!(result.text.contains("Quarterly notes"));
    let listed = fx
        .call_guest(SYM_LIST, &json!({"persona": "Alice"}))
        .unwrap();
    assert!(listed.text.contains("Quarterly notes"));
    let read_res = fx
        .call_guest(
            SYM_READ,
            &json!({"persona": "Alice", "message": format!("{:x}", seeded.wire_imap)}),
        )
        .unwrap();
    assert!(
        read_res
            .text
            .starts_with(&format!("Read {:x} (", seeded.wire_imap))
    );
}

fn search_projection(wire: Id, subject: &str, body: &str) -> Fragment {
    let source = entity! { _ @ observation::wire: wire };
    let parsed = entity! { _ @
        metadata::tag: &KIND_PARSED_PROJECTION,
        projection::source: source.root().unwrap(),
        projection::subject: subject.to_owned(),
        projection::body: body.to_owned(),
        projection::spam: false,
    };
    source + parsed
}

#[test]
fn mail_search_ranks_projections_and_reports_both_residuals() {
    let fx = MailFixture::new(true);
    fx.commit_mail(
        search_projection(id_from_byte(1), "orchid", "CAT-dog a+b orchid")
            + search_projection(id_from_byte(2), "other", "cat dog orchid")
            + search_projection(id_from_byte(3), "other", "cat dog orchid")
            + search_projection(id_from_byte(4), "orchid", "quiet"),
    );
    let search = |query: &str, literal: bool| {
        fx.assert_parity(
            SYM_SEARCH,
            "mail_search",
            &json!({"query":query,"literal":literal}),
        )
    };
    let short = search("a+b", true);
    assert_eq!(short.text.lines().count(), 1);
    assert_eq!(short.notes.len(), 1);
    assert!(search("cat", true).text.is_empty());
    mail_model::index::index(&fx.storage).unwrap();
    let ranked = search("orchid", false);
    assert!(ranked.notes.is_empty());
    assert_eq!(ranked.text.lines().count(), 4);
    assert_eq!(search("cat", false).text.lines().count(), 2);
    // Both "cat dog" and "CAT-dog" have all the trigrams.
    let confirmed = search("cat-dog", true);
    assert_eq!(confirmed.text, short.text);
    assert!(confirmed.notes.is_empty());
    assert_eq!(search("a+b", true), confirmed);
    assert!(search("abcdef", true).text.is_empty());
    let hash = fx.raw_commit_mail(search_projection(id_from_byte(5), "late", "abcdef"));
    let missing = search("abcdef", true);
    assert!(missing.text.is_empty());
    assert_eq!(missing.notes.len(), 2);
    assert!(missing.notes.iter().all(|note| note.contains(&hash)));
    fx.storage
        .with_authored(|writer, _| {
            let progress = writer
                .prepare_fact_indexes(fx.mail_source, triblespace::core::budget::Budget::Full)?;
            assert!(progress.is_complete());
            Ok(())
        })
        .unwrap();
    for (query, literal, expected) in [
        ("ab", true, true),
        ("abcdef", true, false),
        ("abcdef", false, false),
    ] {
        let result = search(query, literal);
        assert_eq!(result.text.contains("late"), expected);
        assert_eq!(result.notes.len(), 1);
        assert!(result.notes[0].contains(&hash));
    }
    let args = json!({"query":"orchid"});
    assert_eq!(
        fx.call_guest_scoped(SYM_SEARCH, BTreeSet::from([MAIL]), BTreeSet::new(), &args)
            .unwrap(),
        search("orchid", false)
    );
    assert!(
        fx.call_guest_scoped(SYM_SEARCH, BTreeSet::new(), BTreeSet::new(), &args)
            .is_err()
    );
    for bad in [
        json!({"query":" "}),
        json!({"query":"a","limit":1}),
        json!({"query":"a\0b"}),
    ] {
        assert!(fx.call_guest(SYM_SEARCH, &bad).is_err());
        assert!(fx.call_hosted("mail_search", &bad).is_err());
    }
}

#[test]
fn mail_search_needs_no_builtin_on_legacy_or_switched_keys() -> Result<()> {
    check_guest_dispatch(false)?;
    check_guest_dispatch(true)
}

fn check_guest_dispatch(keyed: bool) -> Result<()> {
    use crate::config::NodeBinding;
    use crate::node_store::NodeStore;
    use crate::workspace::Workspace;
    use crate::workspace_dispatch::WorkspaceDispatch;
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
    let mail = node.writer.private_collection(&mut node.pile, "mail")?;
    let mut ws = Workspace::new("Mail search");
    ws.routes = BTreeMap::from([(FACULTY_SCOPE_ID, faculty.handle()), (MAIL, mail.handle())]);
    let view = node.config()?;
    let id = node.put_workspace(&view, &ws)?;
    node.close()?;

    let scoped = storage.clone().with_collections(ws.routes.clone());
    scoped.with_authored(|writer, _| {
        writer.commit(mail, search_projection(genid().id, "orchid", "a+b"))?;
        writer.ensure_downstream(mail)?;
        Ok(())
    })?;
    mail_model::index::index(&scoped)?;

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
        .with_excluded_builtin_tools(["mail_search"])
        .with_loaded_faculty_runtime(Arc::new(
            WorkspaceFacultyRuntime::with_host_trusted_collections([faculty.handle()]),
        ));
    let name = "mail_search";
    let args = json!({"workspace": format!("{id:X}"), "query":"orchid"});
    let call = |dispatch: &WorkspaceDispatch| -> Result<String> {
        let mut text = String::new();
        let mut emit = |part| {
            match part {
                Part::Text { text: part } => text.push_str(&part),
                other => panic!("unexpected Mail output part: {other:?}"),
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
    assert!(expected.contains("orchid"));
    assert!(
        call(&loaded)
            .unwrap_err()
            .to_string()
            .contains("not enabled")
    );
    let schemas = guest_manifest::builtin_tool_schemas()?;
    let tool = &schemas[name];
    let input = CapabilityResource::new([0xE4; 32]);
    publish_tool_revision(
        &storage,
        faculty,
        name,
        &tool.description,
        &tool.input_schema,
        &[MAIL],
        SYM_SEARCH,
        None,
        Some(&ArtifactPublish {
            bytes: &MAIL_IMAGE,
            build_input_digest: &hex::encode(input.as_bytes()),
            artifact_digest: &hex::encode(artifact_resource(input, &MAIL_IMAGE).as_bytes()),
            target: crate::HOST_TARGET,
            toolchain: None,
        }),
        &[],
    )?;
    assert_eq!(call(&loaded)?, expected);
    Ok(())
}
