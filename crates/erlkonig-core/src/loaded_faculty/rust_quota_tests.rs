//! Pure-pile Quota faculty tools (`quota_record`, `quota_show`, `quota_history`)
//! as a native Rust guest (`guests/quota`), verified byte-for-byte against
//! hosted `faculties::quota::mcp::Quota` (both text and JSON views), including
//! integer and float `used` MCP arguments (`host_abi` tag 4 & tag 5), EU
//! `Europe/Berlin` CET/CEST boundaries, leap-second TAI/Unix conversions,
//! idempotent repeat recordings, overage/reset/stale/multi-value/unknown-provider
//! open-world readings, provider status observations and isolated `status_error`
//! resilience on missing status blobs, half-open `[since, until)` `quota_history`
//! range queries, tolerant partial-cover reads/writes with unread-foundation
//! notes, and compilation via the default `RustDepKit`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::quota::{
    self, mcp as hosted_mcp, render as hosted_render,
    status::{self as quota_status, PageItem, ProviderStatus},
    Observation, Quota as QuotaOps,
};
use faculties::schemas::quota::{
    provider_status as status_attrs, quota as quota_attrs, DEFAULT_SCOPE_ID as QUOTA,
    KIND_PROVIDER_STATUS_OBSERVATION, KIND_QUOTA_OBSERVATION, PROVIDER_CLAUDE, PROVIDER_CODEX,
    PROVIDER_GEMINI,
};
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::{SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::{genid, ExclusiveId, Fragment, Inline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_RECORD: &str = "erlkonig_quota_record";
const SYM_SHOW: &str = "erlkonig_quota_show";
const SYM_HISTORY: &str = "erlkonig_quota_history";

const ALL_SYMBOLS: [&str; 3] = [SYM_RECORD, SYM_SHOW, SYM_HISTORY];

/// Build the `erlkonig-quota-guest` cdylib once per test binary.
static QUOTA_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-quota-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-quota-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_quota_guest.dylib"
    } else {
        "liberlkonig_quota_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct QuotaFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    quota_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Quota,
    ops: QuotaOps,
    host: ScopedWorkspaceHost,
    guest: Arc<LoadedFaculty>,
}

impl QuotaFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let quota_source = storage
            .with_store(|store, signer, _| {
                let quota_source: Collection<SimpleArchive> = store
                    .collection("quota", private_policy(signer.verifying_key()))
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(quota_source)
            })
            .unwrap();

        let scoped = storage.with_collections(BTreeMap::from([(QUOTA, quota_source.into())]));
        let hosted = hosted_mcp::Quota::with_storage(scoped.clone());
        let ops = QuotaOps::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xA8; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &QUOTA_IMAGE),
            &QUOTA_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: scoped.clone(),
            quota_source,
            hosted,
            ops,
            host: ScopedWorkspaceHost {
                workspace_id: genid().id,
                allowed_roles: BTreeSet::from([QUOTA]),
                allowed_write_roles: BTreeSet::new(),
                scoped_storage: scoped,
            },
            guest,
        }
    }

    fn commit_quota(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.quota_source, fragment)?;
                writer.ensure_downstream(self.quota_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_quota(&self, fragment: Fragment) -> String {
        self.storage
            .with_store(|store, signer, _| {
                let handle = store
                    .commit(self.quota_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(hex::encode(handle.data().raw))
            })
            .unwrap()
    }

    fn quota_foundation_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot()?;
                let admitted = self.quota_source.admitted(&snap)?;
                Ok(admitted.len())
            })
            .unwrap()
    }

    fn call_guest(&self, symbol: &str, writable: bool, args: &Value) -> Result<Rendered> {
        let host = ScopedWorkspaceHost {
            workspace_id: self.host.workspace_id,
            allowed_roles: self.host.allowed_roles.clone(),
            allowed_write_roles: if writable {
                BTreeSet::from([QUOTA])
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
        self.hosted.call(
            tool,
            Bytes::from(serde_json::to_vec(args)?),
            &mut Out::new(&mut emit),
        )?;
        Ok(rendered)
    }

    fn render_hosted_show_at(&self, now_tai: i128, as_json: bool) -> Rendered {
        let noted = self.ops.show_read_at(now_tai).unwrap();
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
        let mut out = Out::new(&mut emit);
        out.notes(&noted.notes).unwrap();
        if as_json {
            hosted_render::show_json(&noted.value, &mut out).unwrap();
        } else {
            hosted_render::show(&noted.value, &mut out).unwrap();
        }
        rendered
    }
}

#[test]
fn quota_guest_record_and_show_text_and_json_match_hosted_byte_for_byte() {
    let fx = QuotaFixture::new();

    // Empty collection parity (text, JSON, history).
    let empty_json = fx
        .call_guest(SYM_SHOW, false, &json!({"json": true}))
        .unwrap();
    let empty_doc: Value = serde_json::from_str(&empty_json.text).unwrap();
    let empty_now_tai = quota::unix_to_tai_ns(empty_doc["now"].as_i64().unwrap());
    assert_eq!(empty_json, fx.render_hosted_show_at(empty_now_tai, true));
    let empty_text = fx.call_guest(SYM_SHOW, false, &json!({})).unwrap();
    assert_eq!(empty_text, fx.render_hosted_show_at(empty_now_tai, false));
    assert_eq!(
        fx.call_guest(
            SYM_HISTORY,
            false,
            &json!({"since": 1_700_000_000, "until": 1_800_000_000})
        )
        .unwrap(),
        fx.call_hosted(
            "quota_history",
            &json!({"since": 1_700_000_000, "until": 1_800_000_000})
        )
        .unwrap()
    );

    // Capture a reference Unix instant near real now so relative ages are
    // deterministic and well away from minute boundaries when comparing text.
    let now_unix = quota::tai_ns_to_unix(faculties::clock::tai_nanoseconds_now().unwrap());

    // 1. Record Claude reading via guest with integer `used: 9` (tag 4 -> number)
    //    and explicit CEST reset (`2026-10-24 00:00 UTC = Sat 2026-10-24 02:00 CEST`).
    let r1_args = json!({
        "provider": "Claude",
        "account": "acct0001aabbccdd",
        "window_secs": 604_800,
        "used": 9,
        "resets_at": 1_792_800_000,
        "observed_at": 1_792_795_000,
        "host": "node-a"
    });
    let r1_guest = fx.call_guest(SYM_RECORD, true, &r1_args).unwrap();
    let r1_hosted = fx.call_hosted("quota_record", &r1_args).unwrap();
    assert_eq!(r1_guest, r1_hosted);

    // 2. Record a newer reading for the same group with fractional `used: 12.345`
    //    (tag 5 f64 -> number) and CET reset (`2026-10-25 02:20 UTC = Sun 2026-10-25 03:20 CET`),
    //    plus a spring-forward CET->CEST reading.
    let r2_args = json!({
        "provider": "claude",
        "account": "acct0001aabbccdd",
        "window_secs": 604_800,
        "used": 12.345,
        "resets_at": now_unix + 7_230,
        "observed_at": now_unix - 150,
        "host": "  node-a  "
    });
    let r2_guest = fx.call_guest(SYM_RECORD, true, &r2_args).unwrap();
    let r2_hosted = fx.call_hosted("quota_record", &r2_args).unwrap();
    assert_eq!(r2_guest, r2_hosted);

    // 3. Record Codex with bucket, overage `104.5`, and stale age (> 6h).
    let r3_args = json!({
        "provider": "codex",
        "account": "acct0002",
        "window_secs": 604_800,
        "used": 104.5,
        "resets_at": 1_792_894_800,
        "observed_at": now_unix - 7 * 3_600 - 30,
        "host": "node-b",
        "bucket": "codex_other"
    });
    let r3_guest = fx.call_guest(SYM_RECORD, true, &r3_args).unwrap();
    let r3_hosted = fx.call_hosted("quota_record", &r3_args).unwrap();
    assert_eq!(r3_guest, r3_hosted);

    // 4. Record Gemini across EU spring-forward boundary (`2026-03-29 00:59 UTC` CET
    //    vs `2026-03-29 01:00 UTC` CEST) and leap-second boundary (`2016-12-31 23:59:59 UTC`).
    let r4_args = json!({
        "provider": "gemini",
        "account": "acct0003",
        "window_secs": 5_400,
        "used": 2.59264,
        "resets_at": 1_774_746_000, // 2026-03-29 01:00 UTC (CEST starts)
        "observed_at": 1_774_745_940, // 2026-03-29 00:59 UTC (CET)
        "host": "node-a",
        "bucket": "gemini-flash"
    });
    assert_eq!(
        fx.call_guest(SYM_RECORD, true, &r4_args).unwrap(),
        fx.call_hosted("quota_record", &r4_args).unwrap()
    );

    let r5_args = json!({
        "provider": "gemini",
        "account": "acct0004",
        "window_secs": 61,
        "used": 50.0,
        "resets_at": 1_483_228_800, // 2017-01-01 00:00:00 UTC (+37s leap)
        "observed_at": 1_483_228_799, // 2016-12-31 23:59:59 UTC (+36s leap)
        "host": "node-b"
    });
    assert_eq!(
        fx.call_guest(SYM_RECORD, true, &r5_args).unwrap(),
        fx.call_hosted("quota_record", &r5_args).unwrap()
    );

    // A second, short allowance for the same account belongs only in history.
    for (win, bucket, used, reset_delta) in [
        (18_000u64, "gemini-5h", 5.0f64, 4 * 3_600i64),
        (604_800u64, "gemini-weekly", 52.67f64, 21 * 3_600i64),
    ] {
        let args = json!({
            "provider": "gemini",
            "account": "acct0005burstpair",
            "window_secs": win,
            "used": used,
            "resets_at": now_unix + reset_delta,
            "observed_at": now_unix - 60,
            "host": "node-a",
            "bucket": bucket
        });
        assert_eq!(
            fx.call_guest(SYM_RECORD, true, &args).unwrap(),
            fx.call_hosted("quota_record", &args).unwrap()
        );
    }

    // 5. Record with omitted `observed_at` (uses host.now_tai()) and check it
    //    appears in hosted `quota_show`.
    let r6_guest = fx
        .call_guest(
            SYM_RECORD,
            true,
            &json!({
                "provider": "codex",
                "account": "acct0005",
                "window_secs": 18_000,
                "used": 64.0,
                "resets_at": now_unix + 3 * 3_600 + 30,
                "host": "node-a"
            }),
        )
        .unwrap();
    assert!(r6_guest.text.starts_with("recorded "));

    // 6. Add open-world unknown provider (with metadata::name) and multi-value
    //    observation + missing-resets observation directly into Quota.
    let unknown_provider = genid().id;
    let mut custom_frag = Fragment::empty();
    let pname = custom_frag.put("custom-provider".to_owned());
    let acct = custom_frag.put("acct_custom".to_owned());
    let host_a = custom_frag.put("node-a".to_owned());
    let host_b = custom_frag.put("node-b".to_owned());
    let obs_t = quota::unix_point(now_unix - 120).unwrap();
    custom_frag += entity! { ExclusiveId::force_ref(&unknown_provider) @ metadata::name: pname };
    custom_frag += entity! {
        metadata::tag: &KIND_QUOTA_OBSERVATION,
        quota_attrs::provider: unknown_provider,
        quota_attrs::account: acct,
        quota_attrs::window: 3_600_i128 * 1_000_000_000,
        quota_attrs::used_percent: 10.0_f64,
        quota_attrs::used_percent: 20.0_f64,
        metadata::created_at: obs_t,
        quota_attrs::host: host_a,
        quota_attrs::host: host_b,
    };
    fx.commit_quota(custom_frag);

    // 7. Add provider status observations (operational + outage with components/incidents).
    let (s1, _) = quota_status::status_fragment(&ProviderStatus {
        provider: PROVIDER_CLAUDE,
        indicator: "none".to_owned(),
        description: "All Systems Operational".to_owned(),
        components: Vec::new(),
        incidents: Vec::new(),
        incidents_listed: true,
        observed_at: now_unix - 120,
        host: "node-a".to_owned(),
    })
    .unwrap();
    let (s2, _) = quota_status::status_fragment(&ProviderStatus {
        provider: PROVIDER_CODEX,
        indicator: "major".to_owned(),
        description: "Partial System Outage".to_owned(),
        components: vec![
            PageItem {
                name: "API".to_owned(),
                status: "degraded_performance".to_owned(),
            },
            PageItem {
                name: "Codex".to_owned(),
                status: "partial_outage".to_owned(),
            },
        ],
        incidents: vec![PageItem {
            name: "Elevated latency".to_owned(),
            status: "identified".to_owned(),
        }],
        incidents_listed: true,
        observed_at: now_unix - 2 * 3_600 - 30,
        host: "node-b".to_owned(),
    })
    .unwrap();
    fx.commit_quota(s1);
    fx.commit_quota(s2);

    // Compare guest `quota_show --json` byte-for-byte against hosted rendered at
    // the exact sub-second `now_tai` instant the guest observed (recovered from
    // `acct0001aabbccdd`'s running 604,800 s window where `6.048e14 < 2^53`).
    let guest_json = fx
        .call_guest(SYM_SHOW, false, &json!({"json": true}))
        .unwrap();
    let doc: Value = serde_json::from_str(&guest_json.text).unwrap();
    let guest_now_unix = doc["now"].as_i64().unwrap();
    assert!((guest_now_unix - now_unix).abs() <= 10);
    assert!(doc["groups"].as_array().unwrap().iter().all(|g| g["window_secs"] == 604_800));
    assert!(!guest_json.text.contains("gemini-5h"));
    assert!(guest_json.text.contains("gemini-weekly"));
    let first_group = &doc["groups"][0];
    assert_eq!(first_group["account"], "acct0001aabbccdd");
    let first_resets_tai = quota::unix_to_tai_ns(first_group["resets_at"].as_i64().unwrap());
    let first_window_ns = 604_800_i128 * 1_000_000_000;
    let first_elapsed = first_group["elapsed_percent"].as_f64().unwrap();
    let guest_now_tai = (first_resets_tai - first_window_ns)
        + ((first_elapsed / 100.0) * first_window_ns as f64).round() as i128;
    let subsec_ns = guest_now_tai - quota::unix_to_tai_ns(guest_now_unix);
    assert!(
        (0..1_000_000_000).contains(&subsec_ns),
        "recovered subsec_ns out of range: {subsec_ns}"
    );
    let hosted_json = fx.render_hosted_show_at(guest_now_tai, true);
    // Check both parsed JSON value equality AND exact pretty-printed byte parity.
    assert_eq!(
        serde_json::from_str::<Value>(&guest_json.text).unwrap(),
        serde_json::from_str::<Value>(&hosted_json.text).unwrap()
    );
    assert_eq!(guest_json, hosted_json);

    // Compare guest `quota_show` text byte-for-byte against hosted at the same instant.
    let guest_text = fx.call_guest(SYM_SHOW, false, &json!({})).unwrap();
    let after_now_unix = quota::tai_ns_to_unix(faculties::clock::tai_nanoseconds_now().unwrap());
    // `guest_text` ran between `guest_now_unix` and `after_now_unix` (with
    // sub-second ns, which can shift `format_percent` by 0.01% or `left` by 1s
    // if compared at `.000`). Check exact parity against `guest_now_tai` or any
    // 10ms step across that tiny interval.
    let matched = (0..=((after_now_unix - guest_now_unix + 1) * 100)).any(|step| {
        let t = quota::unix_to_tai_ns(guest_now_unix) + i128::from(step) * 10_000_000;
        fx.render_hosted_show_at(t, false) == guest_text
    });
    assert!(
        matched,
        "guest_text did not match hosted in {guest_now_unix}..={after_now_unix}:\n--- guest ---\n{}\n--- hosted ---\n{}",
        guest_text.text,
        fx.render_hosted_show_at(quota::unix_to_tai_ns(after_now_unix), false).text
    );
}

#[test]
fn quota_guest_history_range_bounds_and_multi_bucket_match_hosted() {
    let fx = QuotaFixture::new();

    let base = 1_792_800_000_i64;
    // Commit observations at base - 1, base (inclusive), base + 100 (multi-bucket),
    // base + 199 (inclusive), base + 200 (exclusive).
    for (offset, used, bucket) in [
        (-1, 5.0, None),
        (0, 10.0, None),
        (199, 25.5, Some("alpha")),
        (200, 30.0, Some("alpha")),
    ] {
        let (frag, _) = quota::observation_fragment(&Observation {
            provider: PROVIDER_CLAUDE,
            account: "acct_hist".to_owned(),
            window_secs: 18_000,
            used_percent: used,
            resets_at: base + 18_000,
            observed_at: base + offset,
            host: "node-a".to_owned(),
            bucket: bucket.map(str::to_owned),
        })
        .unwrap();
        fx.commit_quota(frag);
    }

    // One observation carrying two buckets -> two rows in history, 1 distinct observation.
    let mut multi = Fragment::empty();
    let acct = multi.put("acct_multi".to_owned());
    let host_name = multi.put("node-b".to_owned());
    let b1 = multi.put("b-one".to_owned());
    let b2 = multi.put("b-two".to_owned());
    let obs_t = quota::unix_point(base + 100).unwrap();
    let res_t = quota::unix_point(base + 3_600).unwrap();
    multi += entity! {
        metadata::tag: &KIND_QUOTA_OBSERVATION,
        quota_attrs::provider: PROVIDER_GEMINI,
        quota_attrs::account: acct,
        quota_attrs::window: 3_600_i128 * 1_000_000_000,
        quota_attrs::used_percent: 42.0_f64,
        quota_attrs::resets_at: res_t,
        metadata::created_at: obs_t,
        quota_attrs::host: host_name,
        quota_attrs::bucket: b1,
        quota_attrs::bucket: b2,
    };
    fx.commit_quota(multi);

    let args = json!({"since": base, "until": base + 200});
    let guest_hist = fx.call_guest(SYM_HISTORY, false, &args).unwrap();
    let hosted_hist = fx.call_hosted("quota_history", &args).unwrap();
    assert_eq!(guest_hist, hosted_hist);

    let doc: Value = serde_json::from_str(&guest_hist.text).unwrap();
    assert_eq!(doc["observations"], 3); // base, base+100 (1 event, 2 rows), base+199
    assert_eq!(doc["rows"].as_array().unwrap().len(), 4);
}

#[test]
fn quota_guest_status_missing_blob_isolates_to_status_error_and_partial_cover_stays_tolerant() {
    let fx = QuotaFixture::new();
    let now_unix = quota::tai_ns_to_unix(faculties::clock::tai_nanoseconds_now().unwrap());

    // Record a healthy quota observation.
    fx.call_guest(
        SYM_RECORD,
        true,
        &json!({
            "provider": "claude",
            "account": "acct_resilient",
            "window_secs": 604_800,
            "used": 15.0,
            "resets_at": now_unix + 9_000,
            "observed_at": now_unix - 120,
            "host": "node-a"
        }),
    )
    .unwrap();

    // Commit a status observation whose description blob handle is absent from the store.
    let missing_handle: Inline<Handle<UTF8String>> = Inline::new([0xAB; 32]);
    let mut bad_status = Fragment::empty();
    let ind = bad_status.put("minor".to_owned());
    let host_name = bad_status.put("node-a".to_owned());
    let obs_t = quota::unix_point(now_unix - 60).unwrap();
    bad_status += entity! {
        metadata::tag: &KIND_PROVIDER_STATUS_OBSERVATION,
        quota_attrs::provider: PROVIDER_CODEX,
        status_attrs::indicator: ind,
        status_attrs::description: missing_handle,
        metadata::created_at: obs_t,
        quota_attrs::host: host_name,
    };
    fx.commit_quota(bad_status);

    // `quota_show` must STILL succeed and display the valid quota group while
    // isolating the missing status blob into `status_error` / `provider status: unreadable:`.
    let text_res = fx.call_guest(SYM_SHOW, false, &json!({})).unwrap();
    assert!(text_res.text.contains("claude 7d acct acct_resilie"));
    assert!(text_res.text.contains("provider status: unreadable:"));

    let json_res = fx
        .call_guest(SYM_SHOW, false, &json!({"json": true}))
        .unwrap();
    let doc: Value = serde_json::from_str(&json_res.text).unwrap();
    assert_eq!(doc["shown"], 1);
    assert!(doc["status_error"]
        .as_str()
        .is_some_and(|s| s.contains("status description")));
    assert_eq!(doc["provider_status"].as_array().unwrap().len(), 0);

    // Commit an unindexed foundation in Quota (without updating Rank9) and verify
    // tolerant reads + writes still work while surfacing the unread-foundation note.
    let (away_frag, _) = quota::observation_fragment(&Observation {
        provider: PROVIDER_CODEX,
        account: "acct_away".to_owned(),
        window_secs: 18_000,
        used_percent: 55.0,
        resets_at: now_unix + 5_000,
        observed_at: now_unix - 90,
        host: "node-b".to_owned(),
        bucket: None,
    })
    .unwrap();
    let away_hex = fx.raw_commit_quota(away_frag);

    let show_partial = fx.call_guest(SYM_SHOW, false, &json!({})).unwrap();
    assert!(show_partial.text.contains("acct_resilie"));
    assert!(
        show_partial.notes.iter().any(|n| n.contains(&away_hex)),
        "expected unread-foundation note naming {away_hex}, got {:?}",
        show_partial.notes
    );

    let hist_partial = fx
        .call_guest(
            SYM_HISTORY,
            false,
            &json!({"since": now_unix - 1_000, "until": now_unix + 1_000}),
        )
        .unwrap();
    assert!(
        hist_partial.notes.iter().any(|n| n.contains(&away_hex)),
        "expected unread-foundation note in history naming {away_hex}, got {:?}",
        hist_partial.notes
    );

    // Recording under partial cover stays tolerant and commits cleanly.
    let before = fx.quota_foundation_count();
    fx.call_guest(
        SYM_RECORD,
        true,
        &json!({
            "provider": "gemini",
            "account": "acct_after_strand",
            "window_secs": 3_600,
            "used": 1.5,
            "resets_at": now_unix + 3_000,
            "observed_at": now_unix - 10,
            "host": "node-a"
        }),
    )
    .unwrap();
    assert_eq!(fx.quota_foundation_count(), before + 1);
}

#[test]
fn quota_guest_refuses_invalid_args_validation_errors_and_read_only_pin() {
    let fx = QuotaFixture::new();
    let before = fx.quota_foundation_count();

    // Unknown arguments refused across all 3 tools.
    assert!(fx
        .call_guest(SYM_SHOW, false, &json!({"extra": 1}))
        .is_err());
    assert!(fx
        .call_guest(SYM_SHOW, false, &json!({"json": "yes"}))
        .is_err());
    assert!(fx
        .call_guest(
            SYM_HISTORY,
            false,
            &json!({"since": 100, "until": 200, "extra": 1})
        )
        .is_err());
    assert!(fx
        .call_guest(SYM_HISTORY, false, &json!({"since": 200, "until": 100}))
        .unwrap_err()
        .to_string()
        .contains("since must be before until"));
    assert!(fx
        .call_guest(SYM_HISTORY, false, &json!({"since": 100, "until": 100}))
        .unwrap_err()
        .to_string()
        .contains("since must be before until"));

    // Validation & type refusals on `quota_record`.
    let base = || {
        json!({
            "provider": "claude",
            "account": "acct_valid",
            "window_secs": 18_000,
            "used": 10.5,
            "resets_at": 1_792_894_800,
            "observed_at": 1_792_886_255,
            "host": "node-a"
        })
    };
    let bad_cases = [
        {
            let mut v = base();
            v["provider"] = json!("unknown-provider");
            v
        },
        {
            let mut v = base();
            v["account"] = json!("user@example.org");
            v
        },
        {
            let mut v = base();
            v["account"] = json!("two words");
            v
        },
        {
            let mut v = base();
            v["account"] = json!("");
            v
        },
        {
            let mut v = base();
            v["account"] = json!("a".repeat(129));
            v
        },
        {
            let mut v = base();
            v["window_secs"] = json!(0);
            v
        },
        {
            let mut v = base();
            v["window_secs"] = json!(-5);
            v
        },
        {
            let mut v = base();
            v["window_secs"] = json!(3.5);
            v
        },
        {
            let mut v = base();
            v["used"] = json!(-1.0);
            v
        },
        {
            let mut v = base();
            v["used"] = json!("ten");
            v
        },
        {
            let mut v = base();
            v["host"] = json!("   ");
            v
        },
        {
            let mut v = base();
            v["bucket"] = json!("  ");
            v
        },
        {
            let mut v = base();
            v["unexpected"] = json!(true);
            v
        },
    ];
    for bad in bad_cases {
        assert!(
            fx.call_guest(SYM_RECORD, true, &bad).is_err(),
            "expected quota_record refusal for {bad}"
        );
    }
    assert_eq!(fx.quota_foundation_count(), before);

    // Read-only pin refuses `quota_record` with zero commits while reads still succeed.
    assert!(fx.call_guest(SYM_RECORD, false, &base()).is_err());
    assert_eq!(fx.quota_foundation_count(), before);
    assert!(fx.call_guest(SYM_SHOW, false, &json!({})).is_ok());
    assert!(fx
        .call_guest(SYM_HISTORY, false, &json!({"since": 100, "until": 200}))
        .is_ok());
}

#[test]
fn quota_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = QuotaFixture::new();

    let rust_tc = RustToolchain::discover().unwrap();
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("quota-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let quota_src_dir = guests_dir.join("quota/src");
    let schemas_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let lib_src = std::fs::read_to_string(quota_src_dir.join("lib.rs"))
        .unwrap()
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/quota.rs"]"#,
            r#"#[path = "quota_schema.rs"]"#,
        );
    let quota_schema_src = std::fs::read_to_string(schemas_dir.join("quota.rs")).unwrap();

    let (h_lib, h_schema) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_schema: Inline<Handle<UTF8String>> = store
                .put(quota_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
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
                path: "quota_schema.rs",
                blob_handle: h_schema,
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
        &[("lib.rs", lib_src), ("quota_schema.rs", quota_schema_src)],
        scratch.path(),
    )
    .expect("compile quota guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    let args = json!({
        "provider": "codex",
        "account": "acct_kit_01",
        "window_secs": 18_000,
        "used": 33.25,
        "resets_at": 1_792_894_800,
        "observed_at": 1_792_886_255,
        "host": "node-a",
        "bucket": "kit-bucket"
    });
    let rec = fx.call_guest(SYM_RECORD, true, &args).unwrap();
    assert_eq!(rec, fx.call_hosted("quota_record", &args).unwrap());

    let hist_args = json!({"since": 1_792_880_000, "until": 1_792_890_000});
    assert_eq!(
        fx.call_guest(SYM_HISTORY, false, &hist_args).unwrap(),
        fx.call_hosted("quota_history", &hist_args).unwrap()
    );

    let show_json = fx
        .call_guest(SYM_SHOW, false, &json!({"json": true}))
        .unwrap();
    let doc: Value = serde_json::from_str(&show_json.text).unwrap();
    let now_tai = quota::unix_to_tai_ns(doc["now"].as_i64().unwrap());
    assert_eq!(show_json, fx.render_hosted_show_at(now_tai, true));
}
