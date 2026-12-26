//! Pure-pile Voice routing and voiceprint tools as a native
//! Rust guest (`guests/voice`), verified byte-for-byte against hosted
//! `faculties::voice::mcp::Voice`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS;
use faculties::schemas::voice::{
    route, CHANNEL_SAY, CHANNEL_SHOUT, COLLECTION_SCOPE_ID as VOICE, KIND_LIVE_RECORD, KIND_ROUTE,
};
use faculties::storage::Storage;
use faculties::voice::mcp as hosted_mcp;
use faculties::voice::{voiceprint_fragment, voiceprint_head_ids, voiceprint_retire_fragment};
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::{entity, find, pattern};
use triblespace::prelude::blobencodings::{SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval, U256BE};
use triblespace::prelude::{genid, Fragment, Id, Inline, IntoInline, TryToInline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_ROUTE: &str = "erlkonig_voice_route";
const SYM_ROUTE_SET: &str = "erlkonig_voice_route_set";

const SYM_LIST: &str = "erlkonig_voice_voiceprint_list";
const SYM_RETIRE: &str = "erlkonig_voice_voiceprint_retire";
const ALL_SYMBOLS: [&str; 4] = [SYM_ROUTE, SYM_ROUTE_SET, SYM_LIST, SYM_RETIRE];

static VOICE_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-voice-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-voice-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_voice_guest.dylib"
    } else {
        "liberlkonig_voice_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct VoiceFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    voice_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Voice,
    guest_host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

impl VoiceFixture {
    fn new() -> Self {
        Self::with_relations(false)
    }

    fn with_relations(include: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let collection = |name: &str| -> Collection<SimpleArchive> {
            storage
                .with_store(|store, signer, _| {
                    let c = store
                        .collection(name, private_policy(signer.verifying_key()))
                        .map_err(|e| anyhow!("{e:?}"))?;
                    store.flush().map_err(|e| anyhow!("{e:?}"))?;
                    Ok(c)
                })
                .unwrap()
        };
        let voice_source = collection("voice-test");
        let mut routes = BTreeMap::from([(VOICE, voice_source.into())]);
        if include {
            routes.insert(RELATIONS, collection("relations-test").into());
        }
        let allowed_roles = routes.keys().copied().collect();
        let scoped = storage.with_collections(routes);
        let hosted = hosted_mcp::Voice::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xF2; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &VOICE_IMAGE),
            &VOICE_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: scoped.clone(),
            voice_source,
            hosted,
            guest_host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles,
                allowed_write_roles: BTreeSet::from([VOICE]),
                scoped_storage: scoped,
            },
            guest,
        }
    }

    fn commit_voice(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.voice_source, fragment)?;
                writer.ensure_downstream(self.voice_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_voice(&self, fragment: Fragment) -> String {
        self.storage
            .with_store(|store, signer, _| {
                let handle = store
                    .commit(self.voice_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(hex::encode(handle.data().raw))
            })
            .unwrap()
    }

    fn voice_foundation_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot().map_err(|e| anyhow!("{e:?}"))?;
                let admitted = self
                    .voice_source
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
                other => panic!("unexpected hosted Voice output part: {other:?}"),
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
                other => panic!("unexpected guest Voice output part: {other:?}"),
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

fn tai_point(ns: i128) -> Inline<NsTAIInterval> {
    (ns, ns).try_to_inline().unwrap()
}

#[test]
fn voice_guest_routes_and_set_match_hosted_byte_for_byte() {
    let fx = VoiceFixture::new();

    // Empty pile falls back to built-in say + shout defaults byte-for-byte.
    let defaults = fx.assert_parity(SYM_ROUTE, "voice_route", &json!({}));
    assert!(defaults
        .text
        .contains("say policy (priority order): AirPods Max → AirPods Pro → AirPods → Headphones"));
    assert!(
        defaults.text.contains(
            "shout policy (priority order): Reachy Mini Audio → Studio Display Speakers → MacBook Pro Speakers"
        )
    );

    // Marker-free historical route row (without KIND_LIVE_RECORD) is inert!
    let mut legacy = Fragment::empty();
    let prio0: Inline<U256BE> = 0u64.to_inline();
    legacy += entity! {
        metadata::tag: &KIND_ROUTE,
        metadata::updated_at: tai_point(9_000_000_000_000_000_000),
        route::channel: CHANNEL_SAY,
        route::device: "Legacy Headphones",
        route::priority: prio0,
    };
    fx.commit_voice(legacy);
    fx.assert_parity(SYM_ROUTE, "voice_route", &json!({}));

    // Exact-timestamp tie union + missing device blob non-fatal skip (OP_TRY_GET_BLOB):
    // Two valid rows at the same timestamp + one row whose device text blob was never put.
    let missing_handle: Inline<Handle<UTF8String>> =
        faculties::voice::text_handle("never-stored-device");
    let t1 = tai_point(1_000_000_000_000_000_000);
    let prio1: Inline<U256BE> = 1u64.to_inline();
    let mut tied = Fragment::empty();
    tied += entity! {
        metadata::tag: &KIND_LIVE_RECORD,
        metadata::tag: &KIND_ROUTE,
        metadata::updated_at: t1,
        route::channel: CHANNEL_SHOUT,
        route::device: "Zeta Speaker",
        route::priority: prio0,
    };
    tied += entity! {
        metadata::tag: &KIND_LIVE_RECORD,
        metadata::tag: &KIND_ROUTE,
        metadata::updated_at: t1,
        route::channel: CHANNEL_SHOUT,
        route::device: "Alpha Speaker",
        route::priority: prio0,
    };
    tied += entity! {
        metadata::tag: &KIND_LIVE_RECORD,
        metadata::tag: &KIND_ROUTE,
        metadata::updated_at: t1,
        route::channel: CHANNEL_SHOUT,
        route::device: missing_handle,
        route::priority: prio1,
    };
    fx.commit_voice(tied);
    let tied_out = fx.assert_parity(SYM_ROUTE, "voice_route", &json!({}));
    assert!(tied_out
        .text
        .contains("shout policy (priority order): Alpha Speaker → Zeta Speaker"));

    // `voice_route_set` on `say` with speaker-marker-beats-brand ("Beats Pill") + speaker + private:
    // Both guest and hosted emit the exact same warnings and policy line.
    let say_args = json!({
        "channel": "say",
        "devices": ["AirPods Pro", "Beats Pill", "MacBook Pro Speakers", "Sony WH-1000XM5"]
    });
    let say_guest = fx.call_guest(SYM_ROUTE_SET, &say_args).unwrap();
    let say_hosted = fx.call_hosted("voice_route_set", &say_args).unwrap();
    assert_eq!(say_guest, say_hosted);
    assert!(say_guest
        .text
        .contains("warning: \"Beats Pill\" is not classified private"));
    assert!(say_guest
        .text
        .contains("warning: \"MacBook Pro Speakers\" is not classified private"));
    assert!(
        !say_guest
            .text
            .contains("Sony WH-1000XM5\" is not classified"),
        "WH- headphone hint must stay private: {}",
        say_guest.text
    );
    fx.assert_parity(SYM_ROUTE, "voice_route", &json!({}));

    // Newer `shout` generation via guest replaces the older tied generation cleanly.
    let shout_args = json!({
        "channel": "shout",
        "devices": ["Reachy Mini Audio", "Studio Display Speakers"]
    });
    let shout_guest = fx.call_guest(SYM_ROUTE_SET, &shout_args).unwrap();
    assert_eq!(
        shout_guest.text,
        "shout policy set: Reachy Mini Audio → Studio Display Speakers\n"
    );
    let after_shout = fx.assert_parity(SYM_ROUTE, "voice_route", &json!({}));
    assert!(after_shout
        .text
        .contains("shout policy (priority order): Reachy Mini Audio → Studio Display Speakers"));
}

#[test]
fn voice_guest_partial_cover_refusals_and_read_only_pin() {
    let fx = VoiceFixture::new();

    // Read-only invocation refuses `voice_route_set` with zero writes.
    let before = fx.voice_foundation_count();
    assert!(fx
        .call_guest_scoped(
            SYM_ROUTE_SET,
            BTreeSet::from([VOICE]),
            BTreeSet::new(),
            &json!({"channel": "say", "devices": ["AirPods"]}),
        )
        .is_err());
    assert_eq!(fx.voice_foundation_count(), before);

    // Invalid arguments: unknown channel, uppercase channel, empty devices, blank device, extra arg, missing role.
    assert!(fx.call_guest(SYM_ROUTE, &json!({"extra": true})).is_err());
    assert!(fx
        .call_guest(
            SYM_ROUTE_SET,
            &json!({"channel": "whisper", "devices": ["AirPods"]}),
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_ROUTE_SET,
            &json!({"channel": "SAY", "devices": ["AirPods"]}),
        )
        .is_err());
    assert!(fx
        .call_guest(SYM_ROUTE_SET, &json!({"channel": "say", "devices": []}))
        .is_err());
    assert!(fx
        .call_guest(
            SYM_ROUTE_SET,
            &json!({"channel": "say", "devices": ["   "]}),
        )
        .is_err());
    assert!(fx
        .call_guest_scoped(SYM_ROUTE, BTreeSet::new(), BTreeSet::new(), &json!({}))
        .is_err());

    // Partial cover: raw-commit an unmaintained foundation to Voice.
    // `voice_route` stays tolerant and surfaces unread notes;
    // `voice_route_set` stays tolerant and succeeds with zero spurious unread notes.
    let mut extra = Fragment::empty();
    let extra_name = extra.put("unmaintained-voice".to_owned());
    extra += entity! { metadata::name: extra_name };
    let unread_hash = fx.raw_commit_voice(extra);
    let prefix = &unread_hash[..12];

    // Even a seemingly empty bank cannot justify a retirement decision
    // when an unindexed foundation might hold a concurrent enrollment.
    let before_retire = fx.voice_foundation_count();
    let args = json!({"person": format!("{:x}", genid().id)});
    assert!(fx.call_guest(SYM_RETIRE, &args).is_err());
    assert!(fx.call_hosted("voice_voiceprint_retire", &args).is_err());
    assert_eq!(fx.voice_foundation_count(), before_retire);

    let rev = fx.call_guest(SYM_ROUTE, &json!({})).unwrap();
    assert!(
        rev.notes.iter().any(|n| n.contains(prefix)),
        "expected unread note containing {prefix}, got {:?}",
        rev.notes
    );
    let before_set = fx.voice_foundation_count();
    let set_res = fx
        .call_guest(
            SYM_ROUTE_SET,
            &json!({"channel": "shout", "devices": ["Desk Speakers"]}),
        )
        .unwrap();
    assert_eq!(set_res.text, "shout policy set: Desk Speakers\n");
    assert_eq!(fx.voice_foundation_count(), before_set + 1);
    assert!(
        set_res.notes.iter().any(|n| n.contains(prefix)),
        "expected tolerant voice_route_set to surface unread note containing {prefix}, got {:?}",
        set_res.notes
    );
}

#[test]
fn voice_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = VoiceFixture::new();

    let rust_tc = RustToolchain::discover().unwrap();
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("voice-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let schemas_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let sources = [
        (
            "erlkonig_app/guests/voice/src/lib.rs",
            std::fs::read_to_string(guests_dir.join("voice/src/lib.rs")).unwrap(),
        ),
        (
            "faculties/src/schemas/voice.rs",
            std::fs::read_to_string(schemas_dir.join("voice.rs")).unwrap(),
        ),
        (
            "faculties/src/schemas/relations.rs",
            std::fs::read_to_string(schemas_dir.join("relations.rs")).unwrap(),
        ),
    ];
    let spec = RustBuildSpec {
        crate_root: sources[0].0,
        files: sources
            .iter()
            .map(|(path, text)| RustSourceFile {
                path,
                blob_handle: triblespace::prelude::IntoBlob::<UTF8String>::to_blob(text.clone())
                    .get_handle(),
            })
            .collect(),
        exports: ALL_SYMBOLS
            .iter()
            .map(|sym| FacultyExportSpec::host_bytes(*sym))
            .collect(),
        kit: Some(&kit),
    };
    let inputs =
        rust_build_input_resource(&rust_tc.version, &rust_tc.target_triple, &spec).unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let compiled = compile_verified_sources(&rust_tc, inputs, &spec, &sources, scratch.path())
        .expect("compile voice guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    let set_out = fx
        .call_guest(
            SYM_ROUTE_SET,
            &json!({"channel": "say", "devices": ["AirPods Max", "Headphones"]}),
        )
        .unwrap();
    assert_eq!(set_out.text, "say policy set: AirPods Max → Headphones\n");
    let route_out = fx.call_guest(SYM_ROUTE, &json!({})).unwrap();
    assert!(route_out
        .text
        .contains("say policy (priority order): AirPods Max → Headphones"));
    fx.assert_parity(SYM_LIST, "voice_voiceprint_list", &json!({}));
    fx.assert_parity(
        SYM_RETIRE,
        "voice_voiceprint_retire",
        &json!({"person":format!("{:x}",genid().id)}),
    );
}

fn seed_voiceprint(fx: &VoiceFixture, person: Id, seed: u8, parents: &[Id]) -> Id {
    let fragment = voiceprint_fragment(
        person,
        vec![seed; 13],
        0.1196,
        "test",
        parents,
        tai_point(3_900_000_037_123_456_789 + seed as i128),
    )
    .unwrap();
    let id = fragment.root().unwrap();
    fx.commit_voice(fragment);
    id
}

#[test]
fn voiceprint_concurrent_heads_retire_and_repeat_match_hosted() {
    let person = genid().id;
    let other = genid().id;
    for selector in ["Robin".into(), "  FiNcH ".into(), format!("{person:X}")] {
        let args = json!({"person":selector});
        let mut replies = Vec::new();
        for guest in [true, false] {
            let fx = VoiceFixture::with_relations(true);
            let relations = faculties::relations::Relations::with_storage(fx.storage.clone());
            relations
                .add(
                    faculties::relations::ProfileInput {
                        label: "Robin".into(),
                        aliases: vec!["Finch".into()],
                        ..Default::default()
                    },
                    Some(person),
                    &[],
                )
                .unwrap();
            assert_eq!(
                fx.assert_parity(SYM_LIST, "voice_voiceprint_list", &json!({}))
                    .text,
                "No active voiceprints enrolled.\n"
            );
            let first = seed_voiceprint(&fx, person, 1, &[]);
            let single = fx.assert_parity(SYM_LIST, "voice_voiceprint_list", &json!({}));
            assert!(single
                .text
                .contains("(Robin)  format=test  min_score=0.1196  bytes=13  created_at="));
            let left = seed_voiceprint(&fx, person, 2, &[first]);
            let right = seed_voiceprint(&fx, person, 3, &[first]);
            let retired = voiceprint_retire_fragment(person, &[first], tai_point(100)).unwrap();
            let marker = retired.root().unwrap();
            fx.commit_voice(retired);
            let survivor = seed_voiceprint(&fx, other, 4, &[]);
            let list = fx.assert_parity(SYM_LIST, "voice_voiceprint_list", &json!({}));
            assert_eq!(list.text.lines().count(), 3);
            assert!(!list.text.contains(&format!("{first:x}")));
            if selector == "Robin" {
                relations.retire("Robin").unwrap();
            }
            let before = fx.voice_foundation_count();
            let mut reply = if guest {
                fx.call_guest(SYM_RETIRE, &args)
            } else {
                fx.call_hosted("voice_voiceprint_retire", &args)
            }
            .unwrap();
            assert_eq!(fx.voice_foundation_count(), before + 1);
            let facts = fx.guest_host.read_role_facts(VOICE).unwrap();
            let ids = voiceprint_head_ids(&facts, person);
            assert_eq!(ids.len(), 1);
            let id = ids[0];
            let parents: BTreeSet<_> =
                find!(p: Id, pattern!(&facts, [{ id @ metadata::supersedes: ?p }])).collect();
            assert_eq!(parents, BTreeSet::from([left, right, marker]));
            let timestamp = find!(
                t: Inline<NsTAIInterval>,
                pattern!(&facts, [{ id @ metadata::created_at: ?t }])
            )
            .next()
            .unwrap();
            let canonical =
                voiceprint_retire_fragment(person, &[left, right, marker], timestamp).unwrap();
            assert_eq!(canonical.root(), Some(id));
            // Each invocation has its own clock. Validate the complete receipt
            // against its persisted head before comparing with the other call.
            assert_eq!(
                reply.text,
                format!("Retired voiceprint heads for {person:x} (Robin) via {id:x}\n")
            );
            reply.text = reply.text.replace(&format!("{id:x}"), "<head>");
            replies.push(reply);
            let remaining = fx.assert_parity(SYM_LIST, "voice_voiceprint_list", &json!({}));
            assert_eq!(remaining.text.lines().count(), 1);
            assert!(remaining.text.starts_with(&format!("{survivor:x} ")));
            let repeat = fx.assert_parity(SYM_RETIRE, "voice_voiceprint_retire", &args);
            assert!(repeat.text.starts_with("No active voiceprint found"));
            assert_eq!(fx.voice_foundation_count(), before + 1);
        }
        assert_eq!(replies[0], replies[1]);
    }
}

#[test]
fn voiceprint_without_relations_refusals_and_id_fallback() {
    let fx = VoiceFixture::new();
    let person = genid().id;
    let mut vp = b"VP03".to_vec();
    vp.extend_from_slice(&1u32.to_le_bytes());
    vp.extend_from_slice(&[0; 16]);
    faculties::voice::Voice::with_storage(fx.storage.clone())
        .enroll_voiceprint(person, vp, 0.35, faculties::voice::VOICEPRINT_FORMAT_VP03)
        .unwrap();
    let list = fx.assert_parity(SYM_LIST, "voice_voiceprint_list", &json!({}));
    assert!(list
        .text
        .contains(&format!("person={person:x} ({person:x})")));
    let args = json!({"person":format!("{person:x}")});
    let before = fx.voice_foundation_count();
    for invalid in [
        json!({}),
        json!({"person":false}),
        json!({"person":" "}),
        json!({"person":"Robin"}),
        json!({"person":format!("{person:x}"),"other":true}),
    ] {
        assert!(fx.call_guest(SYM_RETIRE, &invalid).is_err());
        assert!(fx.call_hosted("voice_voiceprint_retire", &invalid).is_err());
    }
    assert!(fx.call_guest(SYM_LIST, &args).is_err());
    assert!(fx.call_hosted("voice_voiceprint_list", &args).is_err());
    assert!(fx
        .call_guest_scoped(SYM_RETIRE, BTreeSet::from([VOICE]), BTreeSet::new(), &args)
        .is_err());
    assert_eq!(fx.voice_foundation_count(), before);
    assert!(fx
        .call_guest(SYM_RETIRE, &args)
        .unwrap()
        .text
        .contains(&format!("for {person:x} ({person:x}) via ")));
    fx.assert_parity(SYM_RETIRE, "voice_voiceprint_retire", &args);
    assert_eq!(fx.voice_foundation_count(), before + 1);
}

#[test]
fn voiceprint_missing_blobs_are_noted_and_do_not_hide_other_heads() {
    use faculties::schemas::voice::{voiceprint, KIND_VOICEPRINT};
    use triblespace::prelude::{blobencodings::RawBytes, IntoBlob};
    let fx = VoiceFixture::new();
    let person = genid().id;
    let valid = seed_voiceprint(&fx, person, 1, &[]);
    let data = IntoBlob::<RawBytes>::to_blob(vec![1u8; 13]).get_handle();
    let missing = IntoBlob::<RawBytes>::to_blob(vec![2u8; 13]).get_handle();
    let mut invalid = Fragment::empty();
    let raw = invalid.put::<RawBytes, _>(vec![0xffu8]);
    let invalid_format = Inline::<Handle<UTF8String>>::new(raw.raw);
    // Publish the raw bytes under their real type. The voiceprint below
    // references them as UTF-8 to exercise a decoding error.
    invalid += entity! { voiceprint::data: raw };
    fx.commit_voice(invalid);
    for (payload, format) in [
        (data, faculties::voice::text_handle("missing-format")),
        (missing, faculties::voice::text_handle("test")),
        (data, invalid_format),
    ] {
        fx.commit_voice(entity! {
            metadata::tag: &KIND_LIVE_RECORD,
            metadata::tag: &KIND_VOICEPRINT,
            voiceprint::person: &person,
            voiceprint::data: payload,
            voiceprint::format: format,
            voiceprint::min_score: 0.1f64,
            metadata::created_at: tai_point(100),
        });
    }
    let out = fx.assert_parity(SYM_LIST, "voice_voiceprint_list", &json!({}));
    assert_eq!(out.notes.len(), 3);
    assert!(out.text.starts_with(&format!("{valid:x} ")));
}

#[test]
fn voiceprint_ambiguous_or_missing_person_refuses_without_writing() {
    let fx = VoiceFixture::with_relations(true);
    let rel = faculties::relations::Relations::with_storage(fx.storage.clone());
    for label in ["Robin", "Wren"] {
        let person = rel
            .add(
                faculties::relations::ProfileInput {
                    label: label.into(),
                    aliases: vec!["Bird".into()],
                    ..Default::default()
                },
                None,
                &[],
            )
            .unwrap()
            .person;
        seed_voiceprint(&fx, person, 1, &[]);
    }
    let before = fx.voice_foundation_count();
    for selector in ["bird".into(), "missing".into(), format!("{:x}", genid().id)] {
        let args = json!({"person":selector});
        assert!(fx.call_hosted("voice_voiceprint_retire", &args).is_err());
        assert!(fx.call_guest(SYM_RETIRE, &args).is_err());
    }
    assert_eq!(fx.voice_foundation_count(), before);
}
