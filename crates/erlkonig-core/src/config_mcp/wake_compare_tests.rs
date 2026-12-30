use super::*;

use std::sync::OnceLock;

use drive::archive::native::{Batch, Observation, Status, ToolCall, ToolResult};
use drive::content::{Content, ContentPart};
use faculties::archive_v3::{Model, WitnessAnnotations};
use faculties::schemas::archive_v3 as av3;
use faculties::schemas::compass::{KIND_GOAL_ID, KIND_NOTE_ID, KIND_STATUS_ID, board};
use faculties::schemas::memory::{KIND_CHUNK_ID, ctx as mem_ctx};
use faculties::schemas::relations::{
    KIND_PERSON_ID, KIND_PERSON_LIFECYCLE, KIND_PERSON_PROFILE, lifecycle as rel_lifecycle,
    profile as rel_profile,
};
use faculties::schemas::wiki::{
    DEFAULT_SCOPE_ID as WIKI_SCOPE, KIND_REVISION, attrs as wiki_attrs,
};
use faculties::schemas::{blockdag, compass, memory, relations};
use triblespace::core::collection::latest::latest_states;
use triblespace::core::collection::succinctarchive_union::{raw_to_rank9, simple_to_succinct};
use triblespace_search::text_bm25::{Bm25Tokenizer, TextAttributeToBm25};
use triblespace::core::collection::{
    AdmissionPolicy, Collection, CollectionPolicy, CollectionStoreExt,
};
use triblespace::core::metadata;
use triblespace::core::repo::pile::{Pile, PileFile};
use triblespace::core::repo::{BlobStorePut, StorageFlush};
use triblespace::macros::{entity, id_hex};

mod tok_ty {
    use super::*;
    pub const BPE: Id = id_hex!("71F4DAC1D6392375923D7A2A9FA53650");
    pub const BYTE_LEVEL: Id = id_hex!("4FDB5C7C0999B4DECA894AD75E5A94C6");
    pub const TIKTOKEN: Id = id_hex!("BB88D3A2CAFF2AAA7DC00CA78945CC2E");
    pub const TIKTOKEN_PRE_TOKENIZER: Id = id_hex!("AF6D6B71213E710F92E434D451540805");
}

mod tok_attrs {
    use triblespace::prelude::inlineencodings::{GenId, Handle, U256BE};
    use triblespace::prelude::*;

    attributes! {
        "33CE12B1B940B13E48D8E5B0ADFD2421" as index: U256BE;
        "E7014108A8F9512B19E3E8272E8A71F9" as tokenizer: GenId;
        "E839AA8F549C0D608FB86476A1EF3416" as vocab: GenId;
        "B2553118F4CAAF1D028619956DE7F145" as added: GenId;
        "6EEBF39CADD11B7CFBB624019AE21585" as pre_tokenizer: GenId;
        "F3AAA4CD8EE04E5592059564A21FE953" as decoder: GenId;
        "AE7FE29F2F38153F58C542D5CA4A9356" as piece: Handle<blobencodings::UTF8String>;
        "F0E2E782F7BB62F52B1186DDE0EB5388" as token_id: U256BE;
        "714AE13F801202EB27C83E3AB2290669" as piece_bytes: Handle<blobencodings::RawBytes>;
        "C8262D5668B8A1F541B3C35D54201BEC" as pattern: Handle<blobencodings::UTF8String>;
    }
}

struct SyntheticModels {
    _dir: tempfile::TempDir,
    pile_path: std::path::PathBuf,
    collection: String,
    mini_root: Id,
    nano_root: Id,
}

fn byte_level_chars() -> Vec<char> {
    let mut bs: Vec<u8> = (b'!'..=b'~')
        .chain(0xA1u8..=0xACu8)
        .chain(0xAEu8..=0xFFu8)
        .collect();
    let mut cs: Vec<u32> = bs.iter().map(|&b| b as u32).collect();
    let mut n = 0u32;
    for b in 0u8..=255 {
        if !bs.contains(&b) {
            bs.push(b);
            cs.push(256 + n);
            n += 1;
        }
    }
    let mut by_byte = vec!['\0'; 256];
    for (b, c) in bs.into_iter().zip(cs) {
        by_byte[b as usize] = char::from_u32(c).unwrap();
    }
    by_byte
}

fn synthetic_models() -> &'static SyntheticModels {
    static MODELS: OnceLock<SyntheticModels> = OnceLock::new();
    MODELS.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let pile_path = dir.path().join("synthetic-models.pile");
        std::fs::File::create(&pile_path).unwrap();
        let file = PileFile::open(&pile_path).unwrap();
        let mut pile = Pile::new(file);
        let key = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let col = pile
            .collection(
                "synthetic-preview-models",
                CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open),
            )
            .unwrap();

        // 1. Synthetic Mini BPE tokenizer graph (200,000 base vocab + 55 added tokens with
        //    all 12 Inkling markers at exact IDs 200000..=200054).
        let mini_root = *genid();
        let mut mini_facts = Fragment::empty();
        let byte_chars = byte_level_chars();
        let mut mini_vocab_ids = Vec::with_capacity(200_000);
        for (b, ch) in byte_chars.into_iter().enumerate() {
            let ph = pile.put::<blobencodings::UTF8String, _>(ch.to_string()).unwrap();
            let e = entity! { _ @ tok_attrs::piece: ph, tok_attrs::token_id: b as u64 };
            mini_vocab_ids.push(e.root().unwrap());
            mini_facts += e;
        }
        for id in 256u64..200_000 {
            let ph = pile
                .put::<blobencodings::UTF8String, _>(format!("\u{E000}{id}"))
                .unwrap();
            let e = entity! { _ @ tok_attrs::piece: ph, tok_attrs::token_id: id };
            mini_vocab_ids.push(e.root().unwrap());
            mini_facts += e;
        }
        let mini_markers: &[(u64, &str)] = &[
            (200000, "<|message_user|>"),
            (200001, "<|message_model|>"),
            (200002, "<|message_system|>"),
            (200003, "<|message_tool|>"),
            (200004, "<|content_text|>"),
            (200005, "<|content_image|>"),
            (200006, "<|content_model_end_sampling|>"),
            (200008, "<|content_thinking|>"),
            (200010, "<|end_message|>"),
            (200024, "<|content_xml|>"),
            (200049, "<|content_invoke_tool_json|>"),
            (200054, "<|unused_200054|>"),
        ];
        let mut mini_added_ids = Vec::with_capacity(55);
        for (order, id) in (200_000u64..=200_054).enumerate() {
            let spelling = mini_markers
                .iter()
                .find(|(m_id, _)| *m_id == id)
                .map(|(_, s)| (*s).to_owned())
                .unwrap_or_else(|| format!("<|mini_pad_{id}|>"));
            let ph = pile.put::<blobencodings::UTF8String, _>(spelling).unwrap();
            let e = entity! { _ @
                tok_attrs::piece: ph,
                tok_attrs::token_id: id,
                tok_attrs::index: order as u64,
            };
            mini_added_ids.push(e.root().unwrap());
            mini_facts += e;
        }
        let bl_pre = entity! { _ @ metadata::tag: tok_ty::BYTE_LEVEL };
        let bl_pre_id = bl_pre.root().unwrap();
        mini_facts += bl_pre;
        let bl_dec = entity! { _ @ metadata::tag: tok_ty::BYTE_LEVEL };
        let bl_dec_id = bl_dec.root().unwrap();
        mini_facts += bl_dec;
        let mini_tok = entity! { _ @
            metadata::tag: tok_ty::BPE,
            tok_attrs::pre_tokenizer: bl_pre_id,
            tok_attrs::decoder: bl_dec_id,
            tok_attrs::vocab*: mini_vocab_ids.iter(),
            tok_attrs::added*: mini_added_ids.iter(),
        };
        let mini_tok_id = mini_tok.root().unwrap();
        mini_facts += mini_tok;
        mini_facts += entity! { ExclusiveId::force_ref(&mini_root) @ tok_attrs::tokenizer: mini_tok_id };
        pile.commit(col, &key, mini_facts).unwrap();

        // 2. Synthetic Nano Tekken v15 tokenizer graph (1,000 specials in 0..1000 with
        //    all 19 Nano markers at exact IDs + 261,144 ranks in 1000..262_144 = VOCAB).
        let nano_root = *genid();
        let mut nano_facts = Fragment::empty();
        let nano_markers: &[(u64, &str)] = &[
            (1, "<s>"),
            (2, "</s>"),
            (3, "[INST]"),
            (4, "[/INST]"),
            (5, "[AVAILABLE_TOOLS]"),
            (6, "[/AVAILABLE_TOOLS]"),
            (7, "[TOOL_RESULTS]"),
            (8, "[/TOOL_RESULTS]"),
            (9, "[TOOL_CALLS]"),
            (10, "[IMG]"),
            (12, "[IMG_BREAK]"),
            (13, "[IMG_END]"),
            (17, "[SYSTEM_PROMPT]"),
            (18, "[/SYSTEM_PROMPT]"),
            (32, "[ARGS]"),
            (34, "[THINK]"),
            (35, "[/THINK]"),
            (36, "[MODEL_SETTINGS]"),
            (37, "[/MODEL_SETTINGS]"),
        ];
        let mut nano_added_ids = Vec::with_capacity(1000);
        for id in 0u64..1000 {
            let spelling = nano_markers
                .iter()
                .find(|(m_id, _)| *m_id == id)
                .map(|(_, s)| (*s).to_owned())
                .unwrap_or_else(|| format!("<|nano_special_{id}|>"));
            let ph = pile.put::<blobencodings::UTF8String, _>(spelling).unwrap();
            let e = entity! { _ @
                tok_attrs::piece: ph,
                tok_attrs::token_id: id,
                tok_attrs::index: id,
            };
            nano_added_ids.push(e.root().unwrap());
            nano_facts += e;
        }
        let mut nano_vocab_ids = Vec::with_capacity(261_144);
        for b in 0u32..256 {
            let bh = pile
                .put::<blobencodings::RawBytes, _>(vec![b as u8])
                .unwrap();
            let e = entity! { _ @
                tok_attrs::piece_bytes: bh,
                tok_attrs::token_id: (1000 + b) as u64,
            };
            nano_vocab_ids.push(e.root().unwrap());
            nano_facts += e;
        }
        for i in 256u32..261_144 {
            let bytes = vec![0xFF, 0xFE, (i >> 16) as u8, (i >> 8) as u8, i as u8];
            let bh = pile.put::<blobencodings::RawBytes, _>(bytes).unwrap();
            let e = entity! { _ @
                tok_attrs::piece_bytes: bh,
                tok_attrs::token_id: (1000 + i) as u64,
            };
            nano_vocab_ids.push(e.root().unwrap());
            nano_facts += e;
        }
        let pat_h = pile
            .put::<blobencodings::UTF8String, _>(r"[\s\S]".to_owned())
            .unwrap();
        let pretok = entity! { _ @
            metadata::tag: tok_ty::TIKTOKEN_PRE_TOKENIZER,
            tok_attrs::pattern: pat_h,
        };
        let pretok_id = pretok.root().unwrap();
        nano_facts += pretok;
        let nano_tok = entity! { _ @
            metadata::tag: tok_ty::TIKTOKEN,
            tok_attrs::pre_tokenizer: pretok_id,
            tok_attrs::vocab*: nano_vocab_ids.iter(),
            tok_attrs::added*: nano_added_ids.iter(),
        };
        let nano_tok_id = nano_tok.root().unwrap();
        nano_facts += nano_tok;
        nano_facts += entity! { ExclusiveId::force_ref(&nano_root) @ tok_attrs::tokenizer: nano_tok_id };
        pile.commit(col, &key, nano_facts).unwrap();
        pile.flush().unwrap();
        let collection = format!("blake3:{}", hex::encode(col.handle().raw));
        pile.close().unwrap();

        SyntheticModels {
            _dir: dir,
            pile_path,
            collection,
            mini_root,
            nano_root,
        }
    })
}

fn maintain_collection(f: &Fixture, handle: CollectionHandle) -> Result<()> {
    let mut guard = f.config.node.lock().unwrap();
    let n = guard.as_mut().unwrap();
    let col = Collection::<blobencodings::SimpleArchive>::open(&n.pile.snapshot()?, handle)?;
    let succinct = n.pile.attach(col, simple_to_succinct())?;
    let rank9 = n.pile.attach(col, raw_to_rank9(succinct))?;
    let latest = n
        .pile
        .attach(col, latest_states(metadata::supersedes.id()))?;
    let topic_bm25 = n.pile.attach(
        col,
        TextAttributeToBm25 {
            attribute: wiki_attrs::content.id(),
            tokenizer: Bm25Tokenizer::Word,
        },
    )?;
    n.pile.flush()?;
    let driver = crate::runtime::maintenance_driver([
        trible::maintenance::Target::Handle(handle),
        trible::maintenance::Target::Handle(succinct.handle()),
        trible::maintenance::Target::Handle(rank9.handle()),
        trible::maintenance::Target::Handle(latest.handle()),
        trible::maintenance::Target::Handle(topic_bm25.handle()),
    ])?;
    let settled = crate::node_store::run_attached_view_upkeep(
        &mut n.pile,
        &n.writer,
        driver,
        64,
        true,
        &hex::encode(handle.raw),
        "wake-compare test upkeep",
    )?;
    assert!(settled, "test upkeep must settle");
    let (_, unread) = faculties::storage::stored_facts_read(&n.pile.snapshot()?, col)?;
    assert!(
        unread.is_empty(),
        "Rank9 upkeep must cover all foundations (unread={})",
        unread.len()
    );
    Ok(())
}

fn call_synthetic(f: &Fixture, payload: Value) -> Result<Value> {
    let req: wake_compare::Request = serde_json::from_value(payload)?;
    let mut guard = f.config.node.lock().unwrap();
    let view = guard.as_mut().unwrap().config()?;
    drop(guard);
    wake_compare::inspect_with_synthetic_codecs(&view, req)
}

#[test]
fn wake_compare_equal_allowance_hypothetical_controls_dedup_and_redaction() -> Result<()> {
    let f = Fixture::new();

    // Build ONE unified single-collection workspace (`D_private` shape) holding Memory
    // (including a missing-body entry), Knowledge belief, Goals item, Relations person,
    // and completed Archive turns with BOTH Mini JSON (including literal `[ARGS]`) and
    // Nano `[ARGS]` calls.
    let shared_root = {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let col = node
            .pile
            .collection(
                "unified-preview-workspace",
                CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open),
            )?;
        let ts = |s: f64| {
            let t = hifitime::Epoch::from_tai_seconds(s);
            (t, t).try_to_inline().unwrap()
        };
        let s1 = node
            .pile
            .put::<blobencodings::UTF8String, _>("First lived morning memory.".to_owned())?;
        let s2 = node
            .pile
            .put::<blobencodings::UTF8String, _>("Second afternoon memory.".to_owned())?;
        // A dangling handle whose blob was never put (simulates nonresident blob).
        let missing_summary: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
            "nonresident-body-never-written".to_owned().to_blob().get_handle();

        let mut facts = Fragment::empty();
        facts += entity! {
            metadata::tag: &KIND_CHUNK_ID,
            mem_ctx::summary: s1,
            mem_ctx::start_at: ts(1_000.0),
            mem_ctx::end_at: ts(1_000.0),
            metadata::created_at: ts(1_000.0),
        };
        facts += entity! {
            metadata::tag: &KIND_CHUNK_ID,
            mem_ctx::summary: s2,
            mem_ctx::start_at: ts(2_000.0),
            mem_ctx::end_at: ts(2_000.0),
            metadata::created_at: ts(2_000.0),
        };
        facts += entity! {
            metadata::tag: &KIND_CHUNK_ID,
            mem_ctx::summary: missing_summary,
            mem_ctx::start_at: ts(3_000.0),
            mem_ctx::end_at: ts(3_000.0),
            metadata::created_at: ts(3_000.0),
        };

        // Relations person (profile + active lifecycle snapshot) for `preferred_author`.
        let person = entity! { _ @
            metadata::tag: &KIND_PERSON_ID,
        };
        let person_id = person.root().unwrap();
        facts += person;
        let p_label = node
            .pile
            .put::<blobencodings::UTF8String, _>("preview-resident".to_owned())?;
        facts += entity! { _ @
            metadata::tag: &KIND_PERSON_PROFILE,
            rel_profile::of: person_id,
            metadata::name: p_label,
        };
        facts += entity! { _ @
            metadata::tag: &KIND_PERSON_LIFECYCLE,
            rel_lifecycle::of: person_id,
            rel_lifecycle::retired: false,
        };

        // Knowledge standing belief tagged `cover` + separate topic-matched reading.
        let cover_tag_name = node
            .pile
            .put::<blobencodings::UTF8String, _>("cover".to_owned())?;
        let cover_tag = entity! { _ @
            metadata::name: cover_tag_name,
        };
        let cover_tag_id = cover_tag.root().unwrap();
        facts += cover_tag;
        let b_title = node
            .pile
            .put::<blobencodings::UTF8String, _>("Standing preview belief".to_owned())?;
        let b_content = node
            .pile
            .put::<blobencodings::UTF8String, _>("Keep equal budgets isolated from codec diffs.".to_owned())?;
        facts += entity! { _ @
            metadata::tag: &KIND_REVISION,
            wiki_attrs::title: b_title,
            wiki_attrs::content: b_content,
            wiki_attrs::author: person_id,
            metadata::tag: cover_tag_id,
            metadata::created_at: ts(1_500.0),
        };
        let topic_title = node
            .pile
            .put::<blobencodings::UTF8String, _>("Quasar orbital mechanics".to_owned())?;
        let topic_content = node
            .pile
            .put::<blobencodings::UTF8String, _>("TOPIC_QUASAR_CANARY_8821 orbital dynamics note.".to_owned())?;
        facts += entity! { _ @
            metadata::tag: &KIND_REVISION,
            wiki_attrs::title: topic_title,
            wiki_attrs::content: topic_content,
            wiki_attrs::author: person_id,
            metadata::created_at: ts(1_520.0),
        };

        // Astra f4b5f7c3 Goals fixture:
        // - 1 active `doing` goal
        // - 6 `todo` goals
        // - 1 goal that starts `doing` at t=1601 and moves to `todo` at t=1605, the
        //   later legacy state linked to the earlier by metadata::supersedes, as the
        //   one-off legacy status migration links it. Its one status head is `todo`,
        //   bringing total `todo` count to 7 so todo_limit=5 caps it to 5 of 7!
        // - 1 `blocked` goal (must NOT appear in Doing or Todo)
        // - 1 `horizon`-tagged goal with a unique note ("HORIZON_UNIQUE_NOTE_7744")
        let s_doing = node.pile.put::<blobencodings::UTF8String, _>("doing".to_owned())?;
        let s_todo = node.pile.put::<blobencodings::UTF8String, _>("todo".to_owned())?;
        let s_blocked = node.pile.put::<blobencodings::UTF8String, _>("blocked".to_owned())?;
        let h_tag = node.pile.put::<blobencodings::UTF8String, _>("horizon".to_owned())?;

        // Active doing goal.
        let g_doing_t = node.pile.put::<blobencodings::UTF8String, _>("ACTIVE_DOING_GOAL".to_owned())?;
        let g_doing = entity! { _ @
            metadata::tag: &KIND_GOAL_ID,
            board::title: g_doing_t,
            metadata::created_at: ts(1_600.0),
        };
        let g_doing_id = g_doing.root().unwrap();
        facts += g_doing;
        facts += entity! { _ @
            metadata::tag: &KIND_STATUS_ID,
            board::task: g_doing_id,
            board::status_of: g_doing_id,
            board::status: s_doing,
            metadata::created_at: ts(1_601.0),
        };

        // Migrated legacy transition: doing at 1601 -> todo at 1605, linked.
        let g_lww_t = node.pile.put::<blobencodings::UTF8String, _>("LWW_TRANSITION_GOAL".to_owned())?;
        let g_lww = entity! { _ @
            metadata::tag: &KIND_GOAL_ID,
            board::title: g_lww_t,
            metadata::created_at: ts(1_600.0),
        };
        let g_lww_id = g_lww.root().unwrap();
        facts += g_lww;
        let lww_doing = entity! { _ @
            metadata::tag: &KIND_STATUS_ID,
            board::task: g_lww_id,
            board::status_of: g_lww_id,
            board::status: s_doing,
            metadata::created_at: ts(1_601.0),
        };
        let lww_doing_id = lww_doing.root().unwrap();
        facts += lww_doing;
        let lww_todo = entity! { _ @
            metadata::tag: &KIND_STATUS_ID,
            board::task: g_lww_id,
            board::status_of: g_lww_id,
            board::status: s_todo,
            metadata::created_at: ts(1_605.0),
        };
        let lww_todo_id = lww_todo.root().unwrap();
        facts += lww_todo;
        // The migration's link is an annotation outside the legacy event's core.
        facts += entity! { ExclusiveId::force_ref(&lww_todo_id) @ metadata::supersedes: lww_doing_id };

        // 6 ordinary todo goals (plus LWW_TRANSITION_GOAL = 7 todo goals total -> capped at 5).
        for idx in 1..=6u32 {
            let gt = node.pile.put::<blobencodings::UTF8String, _>(format!("TODO_GOAL_{idx}"))?;
            let g = entity! { _ @
                metadata::tag: &KIND_GOAL_ID,
                board::title: gt,
                metadata::created_at: ts(1_610.0 + idx as f64),
            };
            let gid = g.root().unwrap();
            facts += g;
            facts += entity! { _ @
                metadata::tag: &KIND_STATUS_ID,
                board::task: gid,
                board::status_of: gid,
                board::status: s_todo,
                metadata::created_at: ts(1_610.0 + idx as f64),
            };
        }

        // Blocked goal (must not appear in Doing or Todo).
        let g_blk_t = node.pile.put::<blobencodings::UTF8String, _>("BLOCKED_GOAL_HIDDEN".to_owned())?;
        let g_blk = entity! { _ @
            metadata::tag: &KIND_GOAL_ID,
            board::title: g_blk_t,
            metadata::created_at: ts(1_620.0),
        };
        let g_blk_id = g_blk.root().unwrap();
        facts += g_blk;
        facts += entity! { _ @
            metadata::tag: &KIND_STATUS_ID,
            board::task: g_blk_id,
            board::status_of: g_blk_id,
            board::status: s_blocked,
            metadata::created_at: ts(1_621.0),
        };

        // Horizon goal (todo) with a unique note.
        let g_hor_t = node.pile.put::<blobencodings::UTF8String, _>("HORIZON_GOAL_TITLE".to_owned())?;
        let g_hor = entity! { _ @
            metadata::tag: &KIND_GOAL_ID,
            board::title: g_hor_t,
            board::tag: h_tag,
            metadata::created_at: ts(1_630.0),
        };
        let g_hor_id = g_hor.root().unwrap();
        facts += g_hor;
        facts += entity! { _ @
            metadata::tag: &KIND_STATUS_ID,
            board::task: g_hor_id,
            board::status_of: g_hor_id,
            board::status: s_todo,
            metadata::created_at: ts(1_631.0),
        };
        let h_note = node.pile.put::<blobencodings::UTF8String, _>("HORIZON_UNIQUE_NOTE_7744".to_owned())?;
        facts += entity! { _ @
            metadata::tag: &KIND_NOTE_ID,
            board::task: g_hor_id,
            board::note: h_note,
            metadata::created_at: ts(1_632.0),
        };



        node.writer.commit(&mut node.pile, col, facts)?;
        node.pile.flush()?;
        col.handle()
    };

    // Record two completed turns in Archive on the SAME unified collection using public
    // `drive::archive::native::Batch`: turn 1 uses Mini JSON containing literal `[ARGS]`,
    // turn 2 uses Nano `[ARGS]`, and a separate turn 3 adds an image + private canary.
    let (archive_tip, visual_tip) = {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let col = Collection::<blobencodings::SimpleArchive>::open(&node.pile.snapshot()?, shared_root)?;
        let context = *genid();
        let mut batch = Batch::new(None);
        let zooid_name = node
            .pile
            .put::<blobencodings::UTF8String, _>("preview-resident".to_owned())?;
        batch.annotate(entity! { ExclusiveId::force_ref(&context) @ av3::context::zooid: zooid_name });
        let at = |s: f64| {
            let t = hifitime::Epoch::from_tai_seconds(s);
            (t, t).try_to_inline().unwrap()
        };
        let obs = |s: f64, ends: Option<Id>| Observation {
            at: Some(at(s)),
            context: Some(context),
            source_locator: None,
            ends,
        };
        let sys_item = batch.system("raw system", obs(1_700_000_000.0, None))?;
        let model = Model::vendor("wake-compare-model")?;
        batch.window(sys_item.node, "fixture", "fixture", "fixture", &model)?;

        // Turn 1: Mini JSON body containing literal "[ARGS]" inside argument string.
        let d1 = *genid();
        let args1 = serde_json::json!({"id": "literal [ARGS] inside json"})
            .as_object()
            .unwrap()
            .clone();
        let mini_body = r#"{"name":"memory_raw","args":{"id":"literal [ARGS] inside json"}}"#;
        let call1 = batch.call(
            ToolCall {
                name: "memory_raw",
                namespace: None,
                arguments: &args1,
                original_body: mini_body,
            },
            Some(&model),
            Some(d1),
            obs(1_700_000_001.0, Some(av3::node::ends::TOOL_USE)),
        )?;
        let res1 = Content::text("first result payload ".repeat(12));
        batch.result(
            &call1,
            ToolResult {
                content: &res1,
                status: Status::Ok,
                exit_code: Some(0),
            },
            obs(1_700_000_002.0, None),
            WitnessAnnotations::default(),
            |_, _, _| Ok(Fragment::empty()),
        )?;

        // Turn 2: Nano `[ARGS]` body.
        let d2 = *genid();
        let empty_args = serde_json::Map::new();
        let call2 = batch.call(
            ToolCall {
                name: "goals_list",
                namespace: None,
                arguments: &empty_args,
                original_body: "goals_list[ARGS]{}",
            },
            Some(&model),
            Some(d2),
            obs(1_700_000_003.0, Some(av3::node::ends::TOOL_USE)),
        )?;
        let res2 = Content::text("second result payload ".repeat(12));
        batch.result(
            &call2,
            ToolResult {
                content: &res2,
                status: Status::Ok,
                exit_code: Some(0),
            },
            obs(1_700_000_004.0, None),
            WitnessAnnotations::default(),
            |_, _, _| Ok(Fragment::empty()),
        )?;
        let tip = batch.tail().expect("closed text archive tip");

        // Turn 3 (separate later tip): visual image content + secret canary text so we prove
        // visual inputs fail loudly AND PreviewFailure never leaks private_cause.
        let d3 = *genid();
        batch.speech(
            "PRIVATE_SECRET_CANARY_9911",
            &model,
            d3,
            obs(1_700_000_005.0, None),
        )?;
        let call3 = batch.call(
            ToolCall {
                name: "memory_raw",
                namespace: None,
                arguments: &empty_args,
                original_body: r#"{"name":"memory_raw","args":{}}"#,
            },
            Some(&model),
            Some(d3),
            obs(1_700_000_005.5, Some(av3::node::ends::TOOL_USE)),
        )?;
        let img = Content::new(vec![ContentPart::Image {
            mime_type: "image/png".into(),
            bytes: triblespace::core::blob::Bytes::from_source(vec![0x89u8, b'P', b'N', b'G']).into(),
        }]);
        batch.result(
            &call3,
            ToolResult {
                content: &img,
                status: Status::Ok,
                exit_code: Some(0),
            },
            obs(1_700_000_006.0, None),
            WitnessAnnotations::default(),
            |_, _, _| Ok(Fragment::empty()),
        )?;
        let v_tip = batch.tail().expect("visual archive tip");
        let archive_frag = batch.fragment().clone();
        node.writer.commit(&mut node.pile, col, archive_frag)?;
        node.pile.flush()?;
        (tip, v_tip)
    };

    maintain_collection(&f, shared_root)?;

    let workspace = f.put_local_workspace(
        "unified",
        BTreeMap::from([
            (memory::DEFAULT_SCOPE_ID, shared_root),
            (WIKI_SCOPE, shared_root),
            (compass::DEFAULT_SCOPE_ID, shared_root),
            (blockdag::DEFAULT_SCOPE_ID, shared_root),
            (relations::DEFAULT_SCOPE_ID, shared_root),
        ]),
    );

    let dummy_col = format!("blake3:{}", hex::encode([0x11u8; 32]));
    let dummy_root = format!("{:X}", *genid());
    let mini_ref = json!({
        "collection": dummy_col,
        "root": dummy_root,
    });
    let nano_ref = json!({
        "collection": dummy_col,
        "root": dummy_root,
    });

    // 0. Astra f4b5f7c3 exact Goals + Horizons + status heads + Knowledge topic parity check.
    {
        let req_with_topic: wake_compare::Request = serde_json::from_value(json!({
            "workspace": format!("{workspace:X}"),
            "persona": "preview-resident",
            "system_prompt": "You exist.",
            "memory_chars": 8_000,
            "about": "quasar orbital dynamics",
            "mini_model": mini_ref,
            "nano_model": nano_ref,
        }))?;
        let mut guard = f.config.node.lock().unwrap();
        let view = guard.as_mut().unwrap().config()?;
        drop(guard);
        let pairs = wake_compare::preview_knowledge_and_goals_pairs(&view, &req_with_topic)?;
        // Standing belief + topic-matched Knowledge reading + canonical Orient Goals pair.
        assert!(
            pairs.iter().any(|(_, out)| out.contains("Standing preview belief")),
            "missing standing cover belief in supplemental pairs"
        );
        assert!(
            pairs.iter().any(|(_, out)| out.contains("TOPIC_QUASAR_CANARY_8821")),
            "missing topic-matched Knowledge reading when `about` matches"
        );
        let (_, goals_out) = pairs
            .iter()
            .find(|(cmd, _)| cmd == "orient goals --doing-limit 5 --todo-limit 5")
            .expect("missing orient goals pair");
        assert!(goals_out.contains("Committed (1 of 1):"), "goals_out:
{goals_out}");
        assert!(goals_out.contains("ACTIVE_DOING_GOAL"), "goals_out:
{goals_out}");
        assert!(goals_out.contains("Curious (5 of 8):"), "goals_out:
{goals_out}");
        assert!(
            !goals_out.contains("BLOCKED_GOAL_HIDDEN"),
            "legacy blocked goal must not appear in Committed/Curious:
{goals_out}"
        );
        // LWW_TRANSITION_GOAL moved doing -> todo (linked by the legacy migration):
        // legacy facts a writer would now refuse (committed -> curious) still read
        // as written, so Committed has only 1 goal.
        let doing_section = goals_out
            .split("Curious (")
            .next()
            .unwrap();
        assert!(
            !doing_section.contains("LWW_TRANSITION_GOAL"),
            "the linked legacy history must leave LWW_TRANSITION_GOAL's one head curious, out of Committed:
{doing_section}"
        );
        assert!(
            goals_out.contains("Horizons (1,") && goals_out.contains("HORIZON_UNIQUE_NOTE_7744"),
            "Horizons section with newest note must be rendered:
{goals_out}"
        );
    }

    let pile_bytes_before = std::fs::metadata(&f.config.binding.pile)?.len();

    // 1. Default Summary-only equal-allowance comparison (include_private_recall=false).
    let base = call_synthetic(
        &f,
        json!({
            "workspace": format!("{workspace:X}"),
            "persona": "preview-resident",
            "system_prompt": "You exist.",
            "memory_chars": 8_000,
            "mini_model": mini_ref,
            "nano_model": nano_ref,
            "archive_tip": format!("{archive_tip:X}"),
        }),
    )?;
    assert_eq!(
        std::fs::metadata(&f.config.binding.pile)?.len(),
        pile_bytes_before,
        "wake compare must be strictly read-only"
    );
    assert_eq!(base["include_private_recall"], false);
    assert_eq!(base["private_recall_omitted"], true);
    assert!(base["hypothetical_nano_allowance"].is_null());
    let eq = &base["equal_allowance"];
    assert!(eq.get("private_recall").is_none());
    assert!(eq.get("diagnostics").is_none());
    assert_eq!(eq["mini"]["memory_chars"], 8_000);
    assert_eq!(eq["nano"]["memory_chars"], 8_000);
    assert_eq!(eq["mini"]["fits"], true);
    assert_eq!(eq["nano"]["fits"], true);
    assert_eq!(eq["mini"]["restored_items"], 4);
    assert_eq!(eq["nano"]["restored_items"], 4);
    assert_eq!(eq["mini"]["omitted_items"], 0);
    assert_eq!(eq["nano"]["omitted_items"], 0);
    assert_eq!(eq["selected_journal_entries"]["kept"], 2);
    assert_eq!(eq["selected_journal_entries"]["dropped"], 0);
    assert_eq!(eq["selected_journal_entries"]["introduced"], 0);
    assert_eq!(eq["source_gaps"]["uncovered_foundations"], 0);
    assert_eq!(eq["source_gaps"]["missing_blobs"], 0);
    assert_eq!(eq["source_gaps"]["unavailable_attachments"], 0);
    assert_eq!(
        eq["source_gaps"]["unavailable_journal_summaries"], 1,
        "skipped nonresident journal summary must be visible in Summary-only source_gaps"
    );

    // 2. Private mode exposes exact recall IDs and selector diagnostics.
    let priv_res = call_synthetic(
        &f,
        json!({
            "workspace": format!("{workspace:X}"),
            "persona": "preview-resident",
            "system_prompt": "You exist.",
            "memory_chars": 8_000,
            "mini_model": mini_ref,
            "nano_model": nano_ref,
            "archive_tip": format!("{archive_tip:X}"),
            "include_private_recall": true,
        }),
    )?;
    assert_eq!(priv_res["private_recall_omitted"], false);
    assert_eq!(
        priv_res["equal_allowance"]["private_recall"]["kept"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(
        priv_res["equal_allowance"]["diagnostics"]["mini"]
            .as_array()
            .unwrap()
            .iter()
            .chain(
                priv_res["equal_allowance"]["diagnostics"]["nano"]
                    .as_array()
                    .unwrap()
                    .iter()
            )
            .any(|line| {
                line.as_str()
                    .is_some_and(|s| s.contains("text not resident in this snapshot"))
            })
    );

    // 3. Astra 6a9896e2 control: tighter nano_initial_token_limit trims whole turn(s) while fits=true.
    let nano_full_tokens = eq["nano"]["prompt_tokens"].as_u64().unwrap() as usize;
    let nano_floor = eq["nano"]["response_floor"].as_u64().unwrap() as usize;
    let trimmed = call_synthetic(
        &f,
        json!({
            "workspace": format!("{workspace:X}"),
            "persona": "preview-resident",
            "system_prompt": "You exist.",
            "memory_chars": 8_000,
            "mini_model": mini_ref,
            "nano_model": nano_ref,
            "archive_tip": format!("{archive_tip:X}"),
            "nano_initial_token_limit": nano_full_tokens + nano_floor - 1,
        }),
    )?;
    assert_eq!(trimmed["equal_allowance"]["nano"]["fits"], true);
    assert!(trimmed["equal_allowance"]["nano"]["omitted_items"].as_u64().unwrap() > 0);
    assert!(trimmed["equal_allowance"]["nano"]["omitted_chars"].as_u64().unwrap() > 0);
    assert!(
        trimmed["equal_allowance"]["nano"]["policy_headroom_tokens"]
            .as_i64()
            .unwrap()
            >= 0
    );
    assert_eq!(trimmed["equal_allowance"]["mini"]["omitted_items"], 0);

    // 4. Pisib aef8f3c0 control: tighter initial limit on empty moment -> remaining_window_tokens > 0,
    //    fits == false, policy_headroom_tokens == -1; AND effective_limit < response_floor -> null ceiling.
    let fresh = call_synthetic(
        &f,
        json!({
            "workspace": format!("{workspace:X}"),
            "persona": "preview-resident",
            "system_prompt": "You exist.",
            "memory_chars": 8_000,
            "mini_model": mini_ref,
            "nano_model": nano_ref,
        }),
    )?;
    let fresh_nano = fresh["equal_allowance"]["nano"]["prompt_tokens"].as_u64().unwrap() as usize;
    let fresh_floor = fresh["equal_allowance"]["nano"]["response_floor"].as_u64().unwrap() as usize;
    let over = call_synthetic(
        &f,
        json!({
            "workspace": format!("{workspace:X}"),
            "persona": "preview-resident",
            "system_prompt": "You exist.",
            "memory_chars": 8_000,
            "mini_model": mini_ref,
            "nano_model": nano_ref,
            "nano_initial_token_limit": fresh_nano + fresh_floor - 1,
        }),
    )?;
    assert_eq!(over["equal_allowance"]["nano"]["fits"], false);
    assert!(
        over["equal_allowance"]["nano"]["remaining_window_tokens"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(over["equal_allowance"]["nano"]["policy_headroom_tokens"], -1);

    let impossible = call_synthetic(
        &f,
        json!({
            "workspace": format!("{workspace:X}"),
            "persona": "preview-resident",
            "system_prompt": "You exist.",
            "memory_chars": 8_000,
            "mini_model": mini_ref,
            "nano_model": nano_ref,
            "nano_initial_token_limit": 100,
            "response_floor_tokens": 256,
        }),
    )?;
    assert_eq!(impossible["equal_allowance"]["nano"]["fits"], false);
    assert!(impossible["equal_allowance"]["nano"]["max_prompt_tokens"].is_null());
    assert!(impossible["equal_allowance"]["nano"]["policy_headroom_tokens"].is_null());

    // 5. Separate hypothetical Nano allowance reported beside unchanged equal_allowance.
    let hyp = call_synthetic(
        &f,
        json!({
            "workspace": format!("{workspace:X}"),
            "persona": "preview-resident",
            "system_prompt": "You exist.",
            "memory_chars": 8_000,
            "compare_nano_memory_chars": 0,
            "mini_model": mini_ref,
            "nano_model": nano_ref,
        }),
    )?;
    assert_eq!(hyp["equal_allowance"]["nano"]["memory_chars"], 8_000);
    assert_eq!(hyp["equal_allowance"]["selected_journal_entries"]["kept"], 2);
    assert_eq!(hyp["hypothetical_nano_allowance"]["mini"]["memory_chars"], 8_000);
    assert_eq!(hyp["hypothetical_nano_allowance"]["nano"]["memory_chars"], 0);
    assert_eq!(hyp["hypothetical_nano_allowance"]["selected_journal_entries"]["dropped"], 2);
    assert_eq!(
        hyp["hypothetical_nano_allowance"]["knowledge_and_goals_fixed_at_primary_allowance"],
        true
    );
    assert_eq!(
        hyp["hypothetical_nano_allowance"]["primary_topic_allowance_chars"],
        4_000
    );
    assert_eq!(
        hyp["hypothetical_nano_allowance"]["hypothetical_topic_allowance_chars"],
        0
    );

    // 6. Visual input in Archive fails loudly AND never leaks PreviewFailure::private_cause.
    let vis_err = call_synthetic(
            &f,
            json!({
                "workspace": format!("{workspace:X}"),
                "persona": "preview-resident",
                "system_prompt": "You exist.",
                "memory_chars": 8_000,
                "mini_model": mini_ref,
                "nano_model": nano_ref,
                "archive_tip": format!("{visual_tip:X}"),
            }),
        )
        .expect_err("visual moment must fail text preview")
        .to_string();
    assert!(
        vis_err == "Mini preview failed" || vis_err == "Nano preview failed",
        "unexpected preview error: {vis_err}"
    );
    assert!(!vis_err.contains("PRIVATE_SECRET_CANARY_9911"));

    // 7. One unmaintained commit on unified D_private reports uncovered_foundations == 1 (NOT 5!).
    {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let col = Collection::<blobencodings::SimpleArchive>::open(&node.pile.snapshot()?, shared_root)?;
        let extra = node
            .pile
            .put::<blobencodings::UTF8String, _>("Unmaintained memory".to_owned())?;
        let t = hifitime::Epoch::from_tai_seconds(4_000.0);
        let iv = (t, t).try_to_inline().unwrap();
        node.writer.commit(
            &mut node.pile,
            col,
            entity! {
                metadata::tag: &KIND_CHUNK_ID,
                mem_ctx::summary: extra,
                mem_ctx::start_at: iv,
                mem_ctx::end_at: iv,
                metadata::created_at: iv,
            },
        )?;
        node.pile.flush()?;
    }
    let gapped = call_synthetic(
        &f,
        json!({
            "workspace": format!("{workspace:X}"),
            "persona": "preview-resident",
            "system_prompt": "You exist.",
            "memory_chars": 8_000,
            "mini_model": mini_ref,
            "nano_model": nano_ref,
            "archive_tip": format!("{archive_tip:X}"),
        }),
    )?;
    assert_eq!(
        gapped["equal_allowance"]["source_gaps"]["uncovered_foundations"],
        1,
        "unified single-collection workspace must deduplicate uncovered foundations across roles"
    );

    // 8. Argument validation checks.
    assert!(
        f.call(
            "config_local_wake_compare",
            json!({
                "workspace": format!("{workspace:X}"),
                "persona": "preview-resident",
                "system_prompt": "You exist.",
                "memory_chars": 8_000,
                "mini_model": {"collection": dummy_col, "root": dummy_root, "pile": "relative.pile"},
                "nano_model": nano_ref,
            }),
        )
        .is_err()
    );
    assert!(
        f.call(
            "config_local_wake_compare",
            json!({
                "workspace": format!("{workspace:X}"),
                "persona": "preview-resident",
                "system_prompt": "You exist.",
                "memory_chars": 8_000,
                "mini_model": mini_ref,
                "nano_model": nano_ref,
                "reasoning_effort": "bogus",
            }),
        )
        .is_err()
    );
    Ok(())
}


#[test]
#[ignore = "builds full 331K-token Mini+Nano model pile (~5s in release, ~5m in debug)"]
fn wake_compare_end_to_end_full_vocab_model_pile() -> Result<()> {
    let models = synthetic_models();
    let f = Fixture::new();
    let shared_root = {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let col = node.pile.collection(
            "full-vocab-e2e",
            CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open),
        )?;
        let ts = |s: f64| {
            let t = hifitime::Epoch::from_tai_seconds(s);
            (t, t).try_to_inline().unwrap()
        };
        let s1 = node
            .pile
            .put::<blobencodings::UTF8String, _>("Full vocab real-pile smoke memory.".to_owned())?;
        node.writer.commit(
            &mut node.pile,
            col,
            entity! {
                metadata::tag: &KIND_CHUNK_ID,
                mem_ctx::summary: s1,
                mem_ctx::start_at: ts(1_000.0),
                mem_ctx::end_at: ts(1_000.0),
                metadata::created_at: ts(1_000.0),
            },
        )?;
        node.pile.flush()?;
        col.handle()
    };
    maintain_collection(&f, shared_root)?;
    let workspace = f.put_local_workspace(
        "full-vocab",
        BTreeMap::from([
            (memory::DEFAULT_SCOPE_ID, shared_root),
            (compass::DEFAULT_SCOPE_ID, shared_root),
        ]),
    );
    let out = f.call(
        "config_local_wake_compare",
        json!({
            "workspace": format!("{workspace:X}"),
            "persona": "preview-resident",
            "system_prompt": "You exist.",
            "memory_chars": 4_000,
            "mini_model": {
                "collection": models.collection,
                "root": format!("{:X}", models.mini_root),
                "pile": models.pile_path.to_str().unwrap(),
            },
            "nano_model": {
                "collection": models.collection,
                "root": format!("{:X}", models.nano_root),
                "pile": models.pile_path.to_str().unwrap(),
            },
        }),
    )?;
    assert_eq!(out["equal_allowance"]["mini"]["fits"], true);
    assert_eq!(out["equal_allowance"]["nano"]["fits"], true);
    assert_eq!(out["equal_allowance"]["selected_journal_entries"]["kept"], 1);
    Ok(())
}

/// Fast debug-safe discriminating test for Astra `015aae1f` and Pisib `29b8e82f`:
/// exercises real `wake_compare::inspect` (never `inspect_with_synthetic_codecs`)
/// to prove:
/// 1. Explicit `model.pile` pointing at the owner's own pile is refused.
/// 2. Explicit `model.pile` naming a workspace destination collection is refused.
/// 3. Omitted `model.pile` on a workspace destination selects `load_indexed_mini_codec`
///    and `load_indexed_nano_codec` strictly from Rank9 (ignoring an unindexed pending
///    foundation that would otherwise conflict or fail raw archive union).
#[test]
fn wake_compare_routing_enforces_indexed_workspace_and_refuses_owner_pile_bypass() -> Result<()> {
    let f = Fixture::with_keyed(true);
    let created = f.call(
        "config_create_workspace",
        json!({
            "observation": f.inspect()["observation"],
            "label": "d-private-routing",
            "destination": "new",
        }),
    )?;
    let ws_id = created["workspace"].as_str().unwrap().to_owned();
    let dest_str = f.inspect()["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"].as_str() == Some(ws_id.as_str()))
        .unwrap()["destination"]
        .as_str()
        .unwrap()
        .to_owned();
    let dest_handle = parse_handle(&dest_str)?;
    let mini_root = *genid();
    let nano_root = *genid();
    {
        let mut g = f.config.node.lock().unwrap();
        let n = g.as_mut().unwrap();
        let col = Collection::<blobencodings::SimpleArchive>::open(&n.pile.snapshot()?, dest_handle)?;
        let ts = |s: f64| {
            let t = hifitime::Epoch::from_tai_seconds(s);
            (t, t).try_to_inline().unwrap()
        };
        let s1 = n
            .pile
            .put::<blobencodings::UTF8String, _>("Routing check memory.".to_owned())?;
        // Commit a marker tokenizer root into D_private BEFORE Rank9 upkeep.
        let tok_entity = entity! { _ @ metadata::tag: tok_ty::BPE };
        let tok_id = tok_entity.root().unwrap();
        let mut frag = entity! {
            metadata::tag: &KIND_CHUNK_ID,
            mem_ctx::summary: s1,
            mem_ctx::start_at: ts(1_000.0),
            mem_ctx::end_at: ts(1_000.0),
            metadata::created_at: ts(1_000.0),
        };
        frag += tok_entity;
        frag += entity! { ExclusiveId::force_ref(&mini_root) @ tok_attrs::tokenizer: tok_id };
        n.writer.commit(&mut n.pile, col, frag)?;
        n.pile.flush()?;
    }

    // 1. Explicit `pile` pointing to the owner's own pile MUST be refused.
    let err_owner = f
        .call(
            "config_local_wake_compare",
            json!({
                "workspace": ws_id,
                "persona": "preview-resident",
                "system_prompt": "You exist.",
                "memory_chars": 4_000,
                "mini_model": {
                    "collection": dest_str,
                    "root": format!("{mini_root:X}"),
                    "pile": f.config.binding.pile.to_str().unwrap(),
                },
                "nano_model": {
                    "collection": dest_str,
                    "root": format!("{nano_root:X}"),
                },
            }),
        )
        .expect_err("explicit pile pointing to owner pile must be refused");
    assert!(
        format!("{err_owner:#}").contains("owner's frozen snapshot"),
        "{err_owner:#}"
    );

    // 2. Explicit `pile` pointing to a separate file while naming a workspace collection
    //    MUST be refused so no caller can sneak into the legacy union reader.
    let decoy_dir = tempfile::tempdir()?;
    let decoy_pile = decoy_dir.path().join("decoy.pile");
    std::fs::File::create(&decoy_pile)?;
    let err_ws_explicit = f
        .call(
            "config_local_wake_compare",
            json!({
                "workspace": ws_id,
                "persona": "preview-resident",
                "system_prompt": "You exist.",
                "memory_chars": 4_000,
                "mini_model": {
                    "collection": dest_str,
                    "root": format!("{mini_root:X}"),
                    "pile": decoy_pile.to_str().unwrap(),
                },
                "nano_model": {
                    "collection": dest_str,
                    "root": format!("{nano_root:X}"),
                },
            }),
        )
        .expect_err("explicit pile naming workspace destination must be refused");
    assert!(
        format!("{err_ws_explicit:#}").contains("workspace collection cannot be opened"),
        "{err_ws_explicit:#}"
    );

    // 3. Before Rank9 is built on D_private, omitted `pile` MUST fail on missing stored
    //    fact index (proving it routes through `load_indexed_mini_codec` rather than
    //    falling back to `load_mini_codec` whole-collection union!).
    let err_unindexed = f
        .call(
            "config_local_wake_compare",
            json!({
                "workspace": ws_id,
                "persona": "preview-resident",
                "system_prompt": "You exist.",
                "memory_chars": 4_000,
                "mini_model": {
                    "collection": dest_str,
                    "root": format!("{mini_root:X}"),
                },
                "nano_model": {
                    "collection": dest_str,
                    "root": format!("{nano_root:X}"),
                },
            }),
        )
        .expect_err("unindexed workspace destination must not fall back to union reader");
    let unindexed_msg = format!("{err_unindexed:#}");
    assert!(
        unindexed_msg.contains("stored fact index") || unindexed_msg.contains("Rank9"),
        "expected missing stored fact index error, got: {unindexed_msg}"
    );

    // 4. After Rank9 upkeep, append an UNINDEXED pending foundation to D_private:
    //    `drive::nano::indexed_model_facts` fails closed on uncovered foundations
    //    ("cannot read 1 selected foundation(s)") rather than silently using a stale
    //    model or building a transient union of the workspace.
    maintain_collection(&f, dest_handle)?;
    {
        let mut g = f.config.node.lock().unwrap();
        let n = g.as_mut().unwrap();
        let col = Collection::<blobencodings::SimpleArchive>::open(&n.pile.snapshot()?, dest_handle)?;
        let pending_id = genid();
        n.writer.commit(
            &mut n.pile,
            col,
            entity! { &pending_id @ metadata::name: "unindexed-pending-foundation" },
        )?;
        n.pile.flush()?;
    }
    let err_pending = f
        .call(
            "config_local_wake_compare",
            json!({
                "workspace": ws_id,
                "persona": "preview-resident",
                "system_prompt": "You exist.",
                "memory_chars": 4_000,
                "mini_model": {
                    "collection": dest_str,
                    "root": format!("{mini_root:X}"),
                },
                "nano_model": {
                    "collection": dest_str,
                    "root": format!("{nano_root:X}"),
                },
            }),
        )
        .expect_err("pending unindexed foundation must be refused by indexed_model_facts");
    let pending_msg = format!("{err_pending:#}");
    assert!(
        pending_msg.contains("cannot read 1 selected foundation"),
        "expected fail-closed uncovered foundation refusal from indexed reader, got: {pending_msg}"
    );
    Ok(())
}

/// Full 200K+262K-token end-to-end test (run with `--release --ignored`) proving:
/// - `config_import_external_collection` imports real Mini + Nano tokenizers into `D_private`,
/// - With a pending unindexed foundation on `D_private`, `config_local_wake_compare` (pile
///   omitted) fails closed via `load_indexed_*_codec` ("cannot read 1 selected foundation(s)")
///   rather than falling back to the legacy whole-collection union reader,
/// - Once Rank9 covers the pending foundation, `config_local_wake_compare` (pile omitted)
///   loads BOTH full codecs through `load_indexed_mini_codec` + `load_indexed_nano_codec`,
/// - And an unindexed dedicated Models collection inside the owner's pile (`a741de5e` shape)
///   with `pile` omitted continues to load Mini cleanly beside indexed Nano in `D_private`.
#[test]
#[ignore = "builds full 462K-token Mini+Nano model pile (~10s in release)"]
fn wake_compare_end_to_end_indexed_workspace_destination_with_pending_foundation() -> Result<()> {
    let models = synthetic_models();
    let f = Fixture::with_keyed(true);
    let created = f.call(
        "config_create_workspace",
        json!({
            "observation": f.inspect()["observation"],
            "label": "d-private-full-indexed",
            "destination": "new",
        }),
    )?;
    let ws_id = created["workspace"].as_str().unwrap().to_owned();
    let dest_str = f.inspect()["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"].as_str() == Some(ws_id.as_str()))
        .unwrap()["destination"]
        .as_str()
        .unwrap()
        .to_owned();
    let dest_handle = parse_handle(&dest_str)?;

    // Import full real Mini+Nano tokenizer graphs into D_private via our owner-mediated tool!
    let imported = f.call(
        "config_import_external_collection",
        json!({
            "observation": f.inspect()["observation"],
            "source_pile": models.pile_path.to_str().unwrap(),
            "source_collection": models.collection,
            "destination": dest_str,
            "apply": true,
        }),
    )?;
    assert_eq!(imported["applied"], true);
    assert_eq!(imported["missing_after"], 0);
    assert_eq!(imported["missing_blobs_after"], 0);

    // Add an ordinary memory to D_private and settle Rank9 + BM25 + LWW views.
    let ts = |s: f64| {
        let t = hifitime::Epoch::from_tai_seconds(s);
        (t, t).try_to_inline().unwrap()
    };
    {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let col = Collection::<blobencodings::SimpleArchive>::open(
            &node.pile.snapshot()?,
            dest_handle,
        )?;
        let s1 = node
            .pile
            .put::<blobencodings::UTF8String, _>("Indexed D_private real-vocab memory.".to_owned())?;
        node.writer.commit(
            &mut node.pile,
            col,
            entity! {
                metadata::tag: &KIND_CHUNK_ID,
                mem_ctx::summary: s1,
                mem_ctx::start_at: ts(1_000.0),
                mem_ctx::end_at: ts(1_000.0),
                metadata::created_at: ts(1_000.0),
            },
        )?;
        node.pile.flush()?;
    }
    maintain_collection(&f, dest_handle)?;

    // Append ONE benign UNINDEXED pending foundation to D_private.
    // If wake_compare accidentally called `load_mini_codec` / `load_nano_codec` instead of
    // `load_indexed_*_codec`, this call would silently succeed via whole-collection union!
    // Instead, `indexed_model_facts` must refuse with "cannot read 1 selected foundation(s)".
    {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let col = Collection::<blobencodings::SimpleArchive>::open(
            &node.pile.snapshot()?,
            dest_handle,
        )?;
        let s2 = node
            .pile
            .put::<blobencodings::UTF8String, _>("Pending memory before Rank9 tick.".to_owned())?;
        node.writer.commit(
            &mut node.pile,
            col,
            entity! {
                metadata::tag: &KIND_CHUNK_ID,
                mem_ctx::summary: s2,
                mem_ctx::start_at: ts(2_000.0),
                mem_ctx::end_at: ts(2_000.0),
                metadata::created_at: ts(2_000.0),
            },
        )?;
        node.pile.flush()?;
    }
    let pending_err = f
        .call(
            "config_local_wake_compare",
            json!({
                "workspace": ws_id,
                "persona": "preview-resident",
                "system_prompt": "You exist.",
                "memory_chars": 4_000,
                "mini_model": {
                    "collection": dest_str,
                    "root": format!("{:X}", models.mini_root),
                },
                "nano_model": {
                    "collection": dest_str,
                    "root": format!("{:X}", models.nano_root),
                },
            }),
        )
        .expect_err("pending foundation on D_private must refuse indexed codec read");
    assert!(
        format!("{pending_err:#}").contains("cannot read 1 selected foundation"),
        "{pending_err:#}"
    );

    // Once Rank9 indexes the pending foundation, BOTH indexed codecs load cleanly!
    maintain_collection(&f, dest_handle)?;
    let out = f.call(
        "config_local_wake_compare",
        json!({
            "workspace": ws_id,
            "persona": "preview-resident",
            "system_prompt": "You exist.",
            "memory_chars": 4_000,
            "mini_model": {
                "collection": dest_str,
                "root": format!("{:X}", models.mini_root),
            },
            "nano_model": {
                "collection": dest_str,
                "root": format!("{:X}", models.nano_root),
            },
        }),
    )?;
    assert_eq!(out["equal_allowance"]["mini"]["fits"], true);
    assert_eq!(out["equal_allowance"]["nano"]["fits"], true);
    assert_eq!(out["equal_allowance"]["selected_journal_entries"]["kept"], 2);
    assert_eq!(out["equal_allowance"]["source_gaps"]["uncovered_foundations"], 0);

    // Also verify Astra `015aae1f` nuance: a separate unindexed dedicated Models collection
    // inside the owner's pile (`a741de5e` shape) with `pile` omitted still loads Mini cleanly
    // beside indexed Nano in `D_private`!
    let dedicated_models_str = {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let col = node.pile.collection(
            "dedicated-models-unindexed",
            CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open),
        )?;
        node.pile.flush()?;
        format!("blake3:{}", hex::encode(col.handle().raw))
    };
    let ext_snap = drive::comparison::read_model_pile_snapshot_read_only(&models.pile_path)?;
    {
        let mut guard = f.config.node.lock().unwrap();
        let node = guard.as_mut().unwrap();
        let ded_handle = parse_handle(&dedicated_models_str)?;
        let src_col = parse_handle(&models.collection)?;
        let survey = triblespace::core::collection::migration::survey_keyed(
            &ext_snap,
            &[src_col],
            CollectionHandle::new([0xAA; 32]),
            None,
        )
        .map_err(|error| anyhow::anyhow!("survey dedicated models source: {error}"))?;
        let pairs = survey.carried(triblespace::core::collection::migration::Scope::Admitted);
        let ded_col = Collection::<blobencodings::SimpleArchive>::open(
            &node.pile.snapshot()?,
            ded_handle,
        )?;
        // All blobs are already resident in node.pile from the D_private import above;
        // append only the commit claims into `dedicated-models-unindexed` with NO Rank9 upkeep.
        let key = ed25519_dalek::SigningKey::from_bytes(&[0x77; 32]);
        triblespace::core::collection::migration::carry(&mut node.pile, ded_col.handle(), &key, &pairs)?;
        node.pile.flush()?;
    }
    let mixed = f.call(
        "config_local_wake_compare",
        json!({
            "workspace": ws_id,
            "persona": "preview-resident",
            "system_prompt": "You exist.",
            "memory_chars": 4_000,
            "mini_model": {
                "collection": dedicated_models_str,
                "root": format!("{:X}", models.mini_root),
            },
            "nano_model": {
                "collection": dest_str,
                "root": format!("{:X}", models.nano_root),
            },
        }),
    )?;
    assert_eq!(mixed["equal_allowance"]["mini"]["fits"], true);
    assert_eq!(mixed["equal_allowance"]["nano"]["fits"], true);
    assert_eq!(
        mixed["equal_allowance"]["mini"]["prompt_tokens"],
        out["equal_allowance"]["mini"]["prompt_tokens"]
    );
    Ok(())
}
