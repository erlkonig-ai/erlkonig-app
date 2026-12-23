//! Pure-pile Voice routing tools (`voice_route`, `voice_route_set`) as a native
//! Rust guest (`guests/voice`), verified byte-for-byte against hosted
//! `faculties::voice::mcp::Voice`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::schemas::voice::{
    route, CHANNEL_SAY, CHANNEL_SHOUT, COLLECTION_SCOPE_ID as VOICE, KIND_LIVE_RECORD, KIND_ROUTE,
};
use faculties::storage::Storage;
use faculties::voice::mcp as hosted_mcp;
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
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

const ALL_SYMBOLS: [&str; 2] = [SYM_ROUTE, SYM_ROUTE_SET];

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
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let voice_source: Collection<SimpleArchive> = storage
            .with_store(|store, signer, _| {
                let c = store
                    .collection("voice-test", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(c)
            })
            .unwrap();

        let scoped = storage.with_collections(BTreeMap::from([(VOICE, voice_source.into())]));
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
                allowed_roles: BTreeSet::from([VOICE]),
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

    let voice_src_dir = guests_dir.join("voice/src");
    let schemas_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let lib_src = std::fs::read_to_string(voice_src_dir.join("lib.rs"))
        .unwrap()
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/voice.rs"]"#,
            r#"#[path = "voice_schema.rs"]"#,
        );
    let voice_schema_src = std::fs::read_to_string(schemas_dir.join("voice.rs")).unwrap();

    let (h_lib, h_voice) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_voice: Inline<Handle<UTF8String>> = store
                .put(voice_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_voice))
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
                path: "voice_schema.rs",
                blob_handle: h_voice,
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
        &[("lib.rs", lib_src), ("voice_schema.rs", voice_schema_src)],
        scratch.path(),
    )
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
}
