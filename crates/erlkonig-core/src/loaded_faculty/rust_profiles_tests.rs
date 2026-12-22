//! Pure-pile, Secrets-independent Profiles faculty tools (`profiles_list`,
//! `profiles_use`, `profiles_set`, `profiles_unset`, `profiles_secret_unset`,
//! `profiles_reconcile`) as a native Rust guest (`guests/profiles`), verified
//! byte-for-byte against hosted `faculties::profiles::mcp::Profiles`.
//!
//! Boundary note: hosted `faculties::profiles` opens and observes
//! `secrets::DEFAULT_SCOPE_ID` globally in `views_in()` / `required_roles()`,
//! so parity tests give the hosted side a scratch Secrets collection while the
//! guest runs with ONLY `headspace::DEFAULT_SCOPE_ID` (zero `SECRETS_ROLE`
//! route). A dedicated test also verifies guest-only operation with no Secrets
//! route present anywhere in `scoped_storage` and proves unsetting one secret
//! reference preserves all other secret references intact.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{Result, anyhow};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::profiles::{
    add_profile_fragment, config_snapshot_fragment, default_config, default_profile,
    mcp as hosted_mcp, profile_snapshot_fragment,
};
use faculties::schemas::headspace::{
    DEFAULT_SCOPE_ID as PROFILES, KIND_CONFIG_ID, KIND_LIVE_RECORD, KIND_MODEL_PROFILE_ID,
    playground_config,
};
use faculties::secrets::DEFAULT_SCOPE_ID as SECRETS;
use faculties::storage::Storage;
use serde_json::{Value, json};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{Collection, CollectionStoreExt, private_policy};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::{SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::{ExclusiveId, Fragment, Id, Inline, genid};

use super::*;
use crate::faculty_artifact::{FacultyExportSpec, LoadedFaculty, artifact_resource};
use crate::rust_faculty::{
    DEFAULT_RUST_GUEST_DIRECT_CRATES, DEFAULT_RUST_GUEST_PACKAGE, RustBuildSpec, RustDepKit,
    RustSourceFile, RustToolchain, build_input_resource as rust_build_input_resource,
    compile_verified_sources,
};

const SYM_LIST: &str = "erlkonig_profiles_list";
const SYM_USE: &str = "erlkonig_profiles_use";
const SYM_SET: &str = "erlkonig_profiles_set";
const SYM_UNSET: &str = "erlkonig_profiles_unset";
const SYM_SECRET_UNSET: &str = "erlkonig_profiles_secret_unset";
const SYM_RECONCILE: &str = "erlkonig_profiles_reconcile";

const ALL_SYMBOLS: [&str; 6] = [
    SYM_LIST,
    SYM_USE,
    SYM_SET,
    SYM_UNSET,
    SYM_SECRET_UNSET,
    SYM_RECONCILE,
];

/// Build the `erlkonig-profiles-guest` cdylib once per test binary.
static PROFILES_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-profiles-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-profiles-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_profiles_guest.dylib"
    } else {
        "liberlkonig_profiles_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct ProfilesFixture {
    _dir: tempfile::TempDir,
    pile_path: PathBuf,
    storage: Storage,
    guest_source: Collection<SimpleArchive>,
    hosted_source: Collection<SimpleArchive>,
    hosted_on_hosted: hosted_mcp::Profiles,
    hosted_on_guest: hosted_mcp::Profiles,
    guest_host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

impl ProfilesFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path.clone(), Some(layout.default_key()));
        let (guest_source, hosted_source, hosted_secrets) = storage
            .with_store(|store, signer, _| {
                let g: Collection<SimpleArchive> = store
                    .collection("profiles-guest", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                let h: Collection<SimpleArchive> = store
                    .collection("profiles-hosted", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                let s: Collection<SimpleArchive> = store
                    .collection(
                        "profiles-hosted-secrets",
                        private_policy(signer.verifying_key()),
                    )
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok((g, h, s))
            })
            .unwrap();

        // Guest gets ONLY `PROFILES` — zero `SECRETS` route!
        let guest_scoped = storage
            .clone()
            .with_collections(BTreeMap::from([(PROFILES, guest_source.into())]));
        // Hosted `faculties::profiles` requires `SECRETS` in `views_in()` and `required_roles()`.
        let hosted_scoped = storage.clone().with_collections(BTreeMap::from([
            (PROFILES, hosted_source.into()),
            (SECRETS, hosted_secrets.into()),
        ]));
        let hosted_reading_guest_scoped = storage.with_collections(BTreeMap::from([
            (PROFILES, guest_source.into()),
            (SECRETS, hosted_secrets.into()),
        ]));

        let hosted_on_hosted = hosted_mcp::Profiles::with_storage(hosted_scoped);
        let hosted_on_guest = hosted_mcp::Profiles::with_storage(hosted_reading_guest_scoped);
        let inputs = CapabilityResource::new([0xA9; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &PROFILES_IMAGE),
            &PROFILES_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            pile_path,
            storage: guest_scoped.clone(),
            guest_source,
            hosted_source,
            hosted_on_hosted,
            hosted_on_guest,
            guest_host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([PROFILES]),
                allowed_write_roles: BTreeSet::new(),
                scoped_storage: guest_scoped,
            },
            guest,
        }
    }

    fn commit_both(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.guest_source, fragment.clone())?;
                writer.ensure_downstream(self.guest_source)?;
                writer.commit(self.hosted_source, fragment)?;
                writer.ensure_downstream(self.hosted_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_guest(&self, fragment: Fragment) -> String {
        self.storage
            .with_store(|store, signer, _| {
                let handle = store
                    .commit(self.guest_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(hex::encode(handle.data().raw))
            })
            .unwrap()
    }

    fn guest_foundation_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot()?;
                let admitted = self.guest_source.admitted(&snap)?;
                Ok(admitted.len())
            })
            .unwrap()
    }

    fn pile_len(&self) -> u64 {
        std::fs::metadata(&self.pile_path).unwrap().len()
    }

    fn call_guest(&self, symbol: &str, writable: bool, args: &Value) -> Result<Rendered> {
        let host = ScopedWorkspaceHost {
            workspace_id: self.guest_host.workspace_id,
            allowed_roles: self.guest_host.allowed_roles.clone(),
            allowed_write_roles: if writable {
                BTreeSet::from([PROFILES])
            } else {
                BTreeSet::new()
            },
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

    fn call_hosted_on(hosted: &hosted_mcp::Profiles, tool: &str, args: &Value) -> Result<Rendered> {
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
        hosted.call(
            tool,
            Bytes::from(serde_json::to_vec(args)?),
            &mut Out::new(&mut emit),
        )?;
        Ok(rendered)
    }

    fn call_hosted(&self, tool: &str, args: &Value) -> Result<Rendered> {
        Self::call_hosted_on(&self.hosted_on_hosted, tool, args)
    }

    fn assert_lockstep(&self, symbol: &str, tool: &str, writable: bool, args: &Value) -> Rendered {
        let g = self
            .call_guest(symbol, writable, args)
            .unwrap_or_else(|e| panic!("guest {tool}({args}) failed: {e:#}"));
        let h = self
            .call_hosted(tool, args)
            .unwrap_or_else(|e| panic!("hosted {tool}({args}) failed: {e:#}"));
        assert_eq!(g, h, "byte-for-byte mismatch for {tool}({args})");

        // Verify hosted readback over the guest-mutated pile matches hosted's own pile!
        let guest_pile_list =
            Self::call_hosted_on(&self.hosted_on_guest, "profiles_list", &json!({})).unwrap();
        let hosted_pile_list =
            Self::call_hosted_on(&self.hosted_on_hosted, "profiles_list", &json!({})).unwrap();
        assert_eq!(
            guest_pile_list, hosted_pile_list,
            "stored profiles_list diverged after {tool}({args})"
        );
        let guest_pile_show = Self::call_hosted_on(
            &self.hosted_on_guest,
            "profiles_show",
            &json!({"show_secrets": false}),
        );
        let hosted_pile_show = Self::call_hosted_on(
            &self.hosted_on_hosted,
            "profiles_show",
            &json!({"show_secrets": false}),
        );
        assert_eq!(
            guest_pile_show.is_ok(),
            hosted_pile_show.is_ok(),
            "profiles_show ok/err diverged after {tool}({args})"
        );
        if let (Ok(gs), Ok(hs)) = (guest_pile_show, hosted_pile_show) {
            assert_eq!(
                gs, hs,
                "stored profiles_show(false) diverged after {tool}({args})"
            );
        }
        g
    }
}

#[test]
fn profiles_guest_empty_use_set_unset_and_secret_unset_match_hosted_byte_for_byte() {
    let fx = ProfilesFixture::new();

    // Empty collection parity.
    let empty = fx.assert_lockstep(SYM_LIST, "profiles_list", false, &json!({}));
    assert_eq!(empty.text, "config\t<missing>\n");
    assert!(
        fx.call_guest(SYM_SET, true, &json!({"field": "model", "value": "m"}))
            .is_err()
    );
    assert!(
        fx.call_hosted("profiles_set", &json!({"field": "model", "value": "m"}))
            .is_err()
    );

    // Seed two profiles + exact secret version references into both twin collections.
    let anchor_fast = Id::new([0x11; 16]).unwrap();
    let anchor_deep = Id::new([0x22; 16]).unwrap();
    let fake_model_secret = Id::new([0xAA; 16]).unwrap();
    let fake_tavily_secret = Id::new([0xBB; 16]).unwrap();
    let fake_exa_secret = Id::new([0xCC; 16]).unwrap();

    let mut p_fast = default_profile(anchor_fast, "Fast");
    p_fast.model = "fast-v1".into();
    p_fast.model_secret_version = Some(fake_model_secret);
    p_fast.reasoning_effort = Some("low".into());

    let mut cfg1 = default_config(anchor_fast);
    cfg1.tavily_secret_version = Some(fake_tavily_secret);
    cfg1.exa_secret_version = Some(fake_exa_secret);
    let (frag1, _, cfg1_id) = add_profile_fragment(&p_fast, &cfg1, &[]).unwrap();

    let mut p_deep = default_profile(anchor_deep, "Deep");
    p_deep.model = "deep-v1".into();
    p_deep.stream = true;
    p_deep.context_window_tokens = 131_072;
    let mut cfg2 = cfg1.clone();
    cfg2.active_profile = anchor_deep;
    let (frag2, _, _) = add_profile_fragment(&p_deep, &cfg2, &[cfg1_id]).unwrap();

    fx.commit_both(frag1);
    fx.commit_both(frag2);

    fx.assert_lockstep(SYM_LIST, "profiles_list", false, &json!({}));

    // `profiles_use` by case-insensitive name, idempotent repeat, and exact 32-hex anchor ID.
    fx.assert_lockstep(SYM_USE, "profiles_use", true, &json!({"profile": "fast"}));
    let before_noop = fx.guest_foundation_count();
    fx.assert_lockstep(SYM_USE, "profiles_use", true, &json!({"profile": "FAST"}));
    assert_eq!(
        fx.guest_foundation_count(),
        before_noop,
        "idempotent profiles_use must not append a commit"
    );
    fx.assert_lockstep(
        SYM_USE,
        "profiles_use",
        true,
        &json!({"profile": format!("{anchor_deep:x}")}),
    );
    fx.assert_lockstep(SYM_USE, "profiles_use", true, &json!({"profile": "Fast"}));

    // `profiles_set` across all 8 typed fields + idempotent repeat.
    fx.assert_lockstep(
        SYM_SET,
        "profiles_set",
        true,
        &json!({"field": "model", "value": "fast-v2"}),
    );
    let before_set_noop = fx.guest_foundation_count();
    fx.assert_lockstep(
        SYM_SET,
        "profiles_set",
        true,
        &json!({"field": "model", "value": "fast-v2"}),
    );
    assert_eq!(
        fx.guest_foundation_count(),
        before_set_noop,
        "idempotent profiles_set must not append a commit"
    );
    fx.assert_lockstep(
        SYM_SET,
        "profiles_set",
        true,
        &json!({"field": "base-url", "value": "http://127.0.0.1:8080/v1"}),
    );
    fx.assert_lockstep(
        SYM_SET,
        "profiles_set",
        true,
        &json!({"field": "reasoning-effort", "value": "  high  "}),
    );
    fx.assert_lockstep(
        SYM_SET,
        "profiles_set",
        true,
        &json!({"field": "stream", "value": true}),
    );
    fx.assert_lockstep(
        SYM_SET,
        "profiles_set",
        true,
        &json!({"field": "context-window-tokens", "value": 65_536}),
    );
    fx.assert_lockstep(
        SYM_SET,
        "profiles_set",
        true,
        &json!({"field": "max-output-tokens", "value": 4_096}),
    );
    fx.assert_lockstep(
        SYM_SET,
        "profiles_set",
        true,
        &json!({"field": "prompt-safety-margin-tokens", "value": 1_024}),
    );
    fx.assert_lockstep(
        SYM_SET,
        "profiles_set",
        true,
        &json!({"field": "prompt-chars-per-token", "value": 3}),
    );

    // `profiles_unset` + idempotent repeat.
    fx.assert_lockstep(
        SYM_UNSET,
        "profiles_unset",
        true,
        &json!({"field": "reasoning-effort"}),
    );
    let before_unset_noop = fx.guest_foundation_count();
    fx.assert_lockstep(
        SYM_UNSET,
        "profiles_unset",
        true,
        &json!({"field": "reasoning-effort"}),
    );
    assert_eq!(
        fx.guest_foundation_count(),
        before_unset_noop,
        "idempotent profiles_unset must not append a commit"
    );

    // `profiles_secret_unset` across all 3 roles + already-unset parity,
    // verifying each unset preserves the other two secret references intact.
    let first_model = fx.assert_lockstep(
        SYM_SECRET_UNSET,
        "profiles_secret_unset",
        true,
        &json!({"role": "model"}),
    );
    assert_eq!(first_model.text, "Model credential unset\n");
    // Verify tavily & exa are still present after unsetting model!
    let show_after_model = ProfilesFixture::call_hosted_on(
        &fx.hosted_on_guest,
        "profiles_show",
        &json!({"show_secrets": false}),
    )
    .unwrap();
    assert!(
        show_after_model
            .text
            .contains("  model_secret_version = null\n")
    );
    assert!(show_after_model.text.contains(&format!(
        "  tavily_secret_version = \"{fake_tavily_secret:x}\"\n"
    )));
    assert!(
        show_after_model
            .text
            .contains(&format!("  exa_secret_version = \"{fake_exa_secret:x}\"\n"))
    );

    let repeat_model = fx.assert_lockstep(
        SYM_SECRET_UNSET,
        "profiles_secret_unset",
        true,
        &json!({"role": "model"}),
    );
    assert_eq!(repeat_model.text, "Model credential is already unset\n");

    let first_tavily = fx.assert_lockstep(
        SYM_SECRET_UNSET,
        "profiles_secret_unset",
        true,
        &json!({"role": "tavily"}),
    );
    assert_eq!(first_tavily.text, "Tavily credential unset\n");
    let show_after_tavily = ProfilesFixture::call_hosted_on(
        &fx.hosted_on_guest,
        "profiles_show",
        &json!({"show_secrets": false}),
    )
    .unwrap();
    assert!(
        show_after_tavily
            .text
            .contains("  tavily_secret_version = null\n")
    );
    assert!(
        show_after_tavily
            .text
            .contains(&format!("  exa_secret_version = \"{fake_exa_secret:x}\"\n"))
    );

    let repeat_tavily = fx.assert_lockstep(
        SYM_SECRET_UNSET,
        "profiles_secret_unset",
        true,
        &json!({"role": "tavily"}),
    );
    assert_eq!(repeat_tavily.text, "Tavily credential is already unset\n");

    let first_exa = fx.assert_lockstep(
        SYM_SECRET_UNSET,
        "profiles_secret_unset",
        true,
        &json!({"role": "exa"}),
    );
    assert_eq!(first_exa.text, "Exa credential unset\n");
    let repeat_exa = fx.assert_lockstep(
        SYM_SECRET_UNSET,
        "profiles_secret_unset",
        true,
        &json!({"role": "exa"}),
    );
    assert_eq!(repeat_exa.text, "Exa credential is already unset\n");
}

#[test]
fn profiles_guest_forks_agreement_reconcile_and_open_world_match_hosted() {
    let fx = ProfilesFixture::new();

    let anchor_fast = Id::new([0x31; 16]).unwrap();
    let anchor_deep = Id::new([0x32; 16]).unwrap();

    // Seed historical plaintext row without KIND_LIVE_RECORD + incomplete live row;
    // both must stay semantically inert.
    let legacy_subject = Id::new([0x61; 16]).unwrap();
    let mut inert = Fragment::empty();
    let legacy_key = inert.put("do-not-activate".to_owned());
    inert += entity! { ExclusiveId::force_ref(&legacy_subject) @
        metadata::tag: &KIND_MODEL_PROFILE_ID,
        playground_config::model_api_key: legacy_key,
    };
    let incomplete_cfg = Id::new([0x62; 16]).unwrap();
    inert += entity! { ExclusiveId::force_ref(&incomplete_cfg) @
        metadata::tag: &KIND_LIVE_RECORD,
        metadata::tag: &KIND_CONFIG_ID,
        playground_config::active_model_profile_id: &anchor_fast,
    };
    fx.commit_both(inert);

    let p_fast = default_profile(anchor_fast, "Fast");
    let cfg1 = default_config(anchor_fast);
    let (frag1, _, cfg1_id) = add_profile_fragment(&p_fast, &cfg1, &[]).unwrap();
    let mut p_deep = default_profile(anchor_deep, "Deep");
    p_deep.model = "deep-v1".into();
    let mut cfg2 = cfg1.clone();
    cfg2.active_profile = anchor_deep;
    let (frag2, _, cfg2_id) = add_profile_fragment(&p_deep, &cfg2, &[cfg1_id]).unwrap();
    fx.commit_both(frag1);
    fx.commit_both(frag2);

    // Switch back to Fast first so Deep can be forked independently of active config.
    fx.assert_lockstep(SYM_USE, "profiles_use", true, &json!({"profile": "Fast"}));

    // Fork Deep into two distinct heads.
    let mut p_deep_a = p_deep.clone();
    p_deep_a.model = "deep-fork-a".into();
    let (f_da, da_id) = profile_snapshot_fragment(&p_deep_a, &[]).unwrap();
    let mut p_deep_b = p_deep.clone();
    p_deep_b.model = "deep-fork-b".into();
    let (f_db, _) = profile_snapshot_fragment(&p_deep_b, &[]).unwrap();
    fx.commit_both(f_da);
    fx.commit_both(f_db);

    let forked_list = fx.assert_lockstep(SYM_LIST, "profiles_list", false, &json!({}));
    assert!(
        forked_list.text.contains("<forked:"),
        "{}",
        forked_list.text
    );

    // Forked Deep refuses `profiles_use` in both guest and hosted.
    assert!(
        fx.call_guest(
            SYM_USE,
            true,
            &json!({"profile": format!("{anchor_deep:x}")})
        )
        .is_err()
    );
    assert!(
        fx.call_hosted(
            "profiles_use",
            &json!({"profile": format!("{anchor_deep:x}")})
        )
        .is_err()
    );

    // Reconcile forked Deep by 8-char prefix + idempotent no-op repeat.
    let da_prefix = format!("{da_id:x}")[..8].to_owned();
    let rec = fx.assert_lockstep(
        SYM_RECONCILE,
        "profiles_reconcile",
        true,
        &json!({"snapshot": da_prefix}),
    );
    assert!(!rec.text.contains("<forked:"), "{}", rec.text);
    let before_noop = fx.guest_foundation_count();
    fx.assert_lockstep(
        SYM_RECONCILE,
        "profiles_reconcile",
        true,
        &json!({"snapshot": format!("{da_id:x}")}),
    );
    assert_eq!(
        fx.guest_foundation_count(),
        before_noop,
        "no-op reconcile must not append a commit"
    );

    // Fork config into two distinct heads.
    let mut cfg_fa = cfg2.clone();
    cfg_fa.poll_ms = 11;
    let (f_ca, ca_id) = config_snapshot_fragment(&cfg_fa, &[cfg2_id]).unwrap();
    let mut cfg_fb = cfg2.clone();
    cfg_fb.poll_ms = 22;
    let (f_cb, _) = config_snapshot_fragment(&cfg_fb, &[cfg2_id]).unwrap();
    fx.commit_both(f_ca);
    fx.commit_both(f_cb);

    let forked_cfg = fx.assert_lockstep(SYM_LIST, "profiles_list", false, &json!({}));
    assert!(
        forked_cfg.text.contains("config\t<forked:"),
        "{}",
        forked_cfg.text
    );
    assert!(
        fx.call_guest(SYM_SET, true, &json!({"field": "model", "value": "nope"}))
            .is_err()
    );
    assert!(
        fx.call_hosted("profiles_set", &json!({"field": "model", "value": "nope"}))
            .is_err()
    );

    // Reconcile forked config by 8-char prefix (activates Deep with deep-fork-a).
    let ca_prefix = format!("{ca_id:x}")[..8].to_owned();
    let rec_cfg = fx.assert_lockstep(
        SYM_RECONCILE,
        "profiles_reconcile",
        true,
        &json!({"snapshot": ca_prefix}),
    );
    assert!(rec_cfg.text.contains("deep-fork-a"), "{}", rec_cfg.text);

    // Agreed heads (`[agreed:2]`) collapse into one unique head on `profiles_reconcile`.
    let (f_ag1, ag1_id) = profile_snapshot_fragment(&p_deep_a, &[cfg1_id]).unwrap();
    let (f_ag2, _) = profile_snapshot_fragment(&p_deep_a, &[cfg2_id]).unwrap();
    fx.commit_both(f_ag1);
    fx.commit_both(f_ag2);
    let agreed = fx.assert_lockstep(SYM_LIST, "profiles_list", false, &json!({}));
    assert!(agreed.text.contains("[agreed:"), "{}", agreed.text);
    let joined = fx.assert_lockstep(
        SYM_RECONCILE,
        "profiles_reconcile",
        true,
        &json!({"snapshot": &format!("{ag1_id:x}")[..10]}),
    );
    assert!(!joined.text.contains("[agreed:"), "{}", joined.text);

    // Open-world multi-valued field on one snapshot yields multiple readings
    // and refuses `profiles_reconcile` in both guest and hosted.
    let mut multi = Fragment::empty();
    let alt_model = multi.put("alt-reading".to_owned());
    multi += entity! { ExclusiveId::force_ref(&ag1_id) @
        playground_config::model_name: alt_model,
    };
    fx.commit_both(multi);
    assert!(
        fx.call_guest(
            SYM_RECONCILE,
            true,
            &json!({"snapshot": format!("{ag1_id:x}")})
        )
        .is_err()
    );
    assert!(
        fx.call_hosted(
            "profiles_reconcile",
            &json!({"snapshot": format!("{ag1_id:x}")})
        )
        .is_err()
    );
}

#[test]
fn profiles_guest_partial_cover_strict_writes_refuse_and_list_stays_tolerant() {
    let fx = ProfilesFixture::new();

    // Seed one settled profile & config, fully maintained.
    let anchor = Id::new([0x41; 16]).unwrap();
    let mut p = default_profile(anchor, "Primary");
    p.model_secret_version = Some(Id::new([0xDD; 16]).unwrap());
    p.reasoning_effort = Some("medium".into());
    let cfg = default_config(anchor);
    let (genesis, prof_id, _) = add_profile_fragment(&p, &cfg, &[]).unwrap();
    fx.commit_both(genesis);

    // Raw-commit an un-maintained foundation to create an unread partial cover on guest_source.
    let mut extra = Fragment::empty();
    let extra_name = extra.put("unmaintained-note".to_owned());
    extra += entity! { metadata::name: extra_name };
    let unread_hash = fx.raw_commit_guest(extra);

    // `profiles_list` stays tolerant and surfaces the unread-foundation note.
    let listed = fx.call_guest(SYM_LIST, false, &json!({})).unwrap();
    assert!(
        listed.notes.iter().any(|n| n.contains(&unread_hash)),
        "expected unread foundation {unread_hash} in notes: {:?}",
        listed.notes
    );
    assert!(listed.text.contains("Primary"), "{}", listed.text);

    // All 5 strict write tools must refuse with 0 foundations and 0 pile bytes appended.
    let before_foundations = fx.guest_foundation_count();
    let before_bytes = fx.pile_len();
    for (sym, args) in [
        (SYM_USE, json!({"profile": "Primary"})),
        (SYM_SET, json!({"field": "model", "value": "blocked"})),
        (SYM_UNSET, json!({"field": "reasoning-effort"})),
        (SYM_SECRET_UNSET, json!({"role": "model"})),
        (SYM_RECONCILE, json!({"snapshot": format!("{prof_id:x}")})),
    ] {
        let err = fx
            .call_guest(sym, true, &args)
            .expect_err(&format!("{sym} must refuse on partial cover"));
        assert!(
            format!("{err:#}").contains(&unread_hash)
                || format!("{err:#}").contains("incomplete")
                || format!("{err:#}").contains("unread"),
            "unexpected partial-cover refusal for {sym}: {err:#}"
        );
    }
    assert_eq!(fx.guest_foundation_count(), before_foundations);
    assert_eq!(fx.pile_len(), before_bytes);
}

#[test]
fn profiles_guest_works_without_secrets_route_and_refuses_invalid_args_and_ro_pin() {
    let fx = ProfilesFixture::new();

    // Explicitly prove `guest_host.scoped_storage` has NO `SECRETS` route at all.
    assert!(!fx.guest_host.allowed_roles.contains(&SECRETS));

    let anchor_a = Id::new([0x51; 16]).unwrap();
    let anchor_b = Id::new([0x52; 16]).unwrap();
    let keep_tavily = Id::new([0xE1; 16]).unwrap();
    let keep_exa = Id::new([0xE2; 16]).unwrap();
    let drop_model = Id::new([0xE3; 16]).unwrap();

    let mut pa = default_profile(anchor_a, "Same");
    pa.model_secret_version = Some(drop_model);
    let pb = default_profile(anchor_b, "Same");
    let mut cfg = default_config(anchor_a);
    cfg.tavily_secret_version = Some(keep_tavily);
    cfg.exa_secret_version = Some(keep_exa);

    let mut cfg_b = cfg.clone();
    cfg_b.active_profile = anchor_b;

    let (frag_a, _, cfg_id) = add_profile_fragment(&pa, &cfg, &[]).unwrap();
    let (frag_b, _, _) = add_profile_fragment(&pb, &cfg_b, &[cfg_id]).unwrap();
    // Commit ONLY on guest_source (never touching any Secrets collection).
    fx.storage
        .with_authored(|writer, _| {
            writer.commit(fx.guest_source, frag_a)?;
            writer.ensure_downstream(fx.guest_source)?;
            writer.commit(fx.guest_source, frag_b)?;
            writer.ensure_downstream(fx.guest_source)?;
            Ok(())
        })
        .unwrap();

    // Guest-only operations succeed with zero Secrets route: switch to anchor_a
    // by exact id, unset `model`, and verify `tavily` and `exa` remain intact.
    fx.call_guest(SYM_USE, true, &json!({"profile": format!("{anchor_a:x}")}))
        .unwrap();
    assert_eq!(
        fx.call_guest(SYM_SECRET_UNSET, true, &json!({"role": "model"}))
            .unwrap()
            .text,
        "Model credential unset\n"
    );
    let after_use = fx
        .call_guest(SYM_USE, true, &json!({"profile": format!("{anchor_b:x}")}))
        .unwrap();
    assert!(
        after_use
            .text
            .contains(&format!("  tavily_secret_version = \"{keep_tavily:x}\"\n"))
    );
    assert!(
        after_use
            .text
            .contains(&format!("  exa_secret_version = \"{keep_exa:x}\"\n"))
    );

    let before = fx.guest_foundation_count();
    let bad_calls: &[(&str, Value)] = &[
        (SYM_LIST, json!({"bogus": 1})),
        (SYM_USE, json!({"profile": "Same"})), // ambiguous name across anchor_a & anchor_b
        (SYM_USE, json!({"profile": "does-not-exist"})),
        (SYM_USE, json!({"profile": "Same", "bogus": 1})),
        (SYM_SET, json!({"field": "model", "value": " bad "})),
        (SYM_SET, json!({"field": "model", "value": ""})),
        (
            SYM_SET,
            json!({"field": "reasoning-effort", "value": "   "}),
        ),
        (SYM_SET, json!({"field": "stream", "value": "true"})),
        (
            SYM_SET,
            json!({"field": "context-window-tokens", "value": -1}),
        ),
        (SYM_SET, json!({"field": "unknown-field", "value": "x"})),
        (
            SYM_SET,
            json!({"field": "model", "value": "ok", "bogus": 1}),
        ),
        (SYM_UNSET, json!({"field": "model"})),
        (SYM_UNSET, json!({"field": "reasoning-effort", "bogus": 1})),
        (SYM_SECRET_UNSET, json!({"role": "openai"})),
        (SYM_SECRET_UNSET, json!({"role": "model", "bogus": 1})),
        (SYM_RECONCILE, json!({"snapshot": ""})),
        (SYM_RECONCILE, json!({"snapshot": "deadbeef"})),
        (
            SYM_RECONCILE,
            json!({"snapshot": format!("{cfg_id:x}"), "bogus": 1}),
        ),
    ];
    for (sym, args) in bad_calls {
        assert!(
            fx.call_guest(sym, true, args).is_err(),
            "expected refusal for {sym}({args})"
        );
    }
    assert_eq!(fx.guest_foundation_count(), before);

    // Read-only pin (`writable = false`) refuses writes with zero commits while reads succeed.
    assert!(
        fx.call_guest(
            SYM_SET,
            false,
            &json!({"field": "model", "value": "ro-blocked"})
        )
        .is_err()
    );
    assert!(
        fx.call_guest(SYM_SECRET_UNSET, false, &json!({"role": "tavily"}))
            .is_err()
    );
    assert_eq!(fx.guest_foundation_count(), before);
    assert!(fx.call_guest(SYM_LIST, false, &json!({})).is_ok());
}

#[test]
fn profiles_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = ProfilesFixture::new();

    let rust_tc = RustToolchain::discover().unwrap();
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("profiles-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let profiles_src_dir = guests_dir.join("profiles/src");
    let schemas_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let lib_src = std::fs::read_to_string(profiles_src_dir.join("lib.rs"))
        .unwrap()
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/headspace.rs"]"#,
            r#"#[path = "headspace_schema.rs"]"#,
        )
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/cognition.rs"]"#,
            r#"#[path = "cognition_schema.rs"]"#,
        );
    let headspace_src = std::fs::read_to_string(schemas_dir.join("headspace.rs")).unwrap();
    let cognition_src = std::fs::read_to_string(schemas_dir.join("cognition.rs")).unwrap();

    let (h_lib, h_headspace, h_cognition) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_headspace: Inline<Handle<UTF8String>> = store
                .put(headspace_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_cognition: Inline<Handle<UTF8String>> = store
                .put(cognition_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_headspace, h_cognition))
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
                path: "headspace_schema.rs",
                blob_handle: h_headspace,
            },
            RustSourceFile {
                path: "cognition_schema.rs",
                blob_handle: h_cognition,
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
            ("headspace_schema.rs", headspace_src),
            ("cognition_schema.rs", cognition_src),
        ],
        scratch.path(),
    )
    .expect("compile profiles guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    // Seed one profile and run all 6 tools through the default-kit compiled artifact!
    let anchor = Id::new([0x71; 16]).unwrap();
    let mut p = default_profile(anchor, "KitProfile");
    p.model_secret_version = Some(Id::new([0x72; 16]).unwrap());
    let cfg = default_config(anchor);
    let (frag, prof_id, _) = add_profile_fragment(&p, &cfg, &[]).unwrap();
    fx.commit_both(frag);

    fx.assert_lockstep(SYM_LIST, "profiles_list", false, &json!({}));
    fx.assert_lockstep(
        SYM_SET,
        "profiles_set",
        true,
        &json!({"field": "reasoning-effort", "value": "low"}),
    );
    fx.assert_lockstep(
        SYM_UNSET,
        "profiles_unset",
        true,
        &json!({"field": "reasoning-effort"}),
    );
    fx.assert_lockstep(
        SYM_SECRET_UNSET,
        "profiles_secret_unset",
        true,
        &json!({"role": "model"}),
    );
    fx.assert_lockstep(
        SYM_RECONCILE,
        "profiles_reconcile",
        true,
        &json!({"snapshot": &format!("{prof_id:x}")[..8]}),
    );
    fx.assert_lockstep(
        SYM_USE,
        "profiles_use",
        true,
        &json!({"profile": "kitprofile"}),
    );
}
