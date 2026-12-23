//! Malleable Avalanche view faculty tools (`rules_view_seed`, `rules_view_list`,
//! `rules_view_show`, `rules_view_publish`, `rules_view_run`) as a native Rust
//! guest (`guests/rules_view`), verified byte-for-byte against hosted
//! `faculties::rules::mcp::Rules`, including:
//! - built-in `quota-summary` and `habit-due` seed views, register head
//!   marking on `rules_view_list`, editable `.rules` projection on
//!   `rules_view_show`, and superseding custom `rules_view_publish` revisions,
//! - `rules_view_run` ephemeral `reactive::Environment` evaluation with zero
//!   pile writes across `latest_quota`, `active_habits` (done + never-done
//!   `epoch_zero` + paused exclusion), and `open_decisions` snapshot seeds,
//! - Astra's parity cases: `seed` extending explicit `targets`, explicit
//!   `collection` winning over a seed's default collection, raw 32-hex scope
//!   IDs resolving through workspace routes, and both `rules` + `readings`
//!   roles on the exact same collection root with zero pile writes,
//! - static FKMP gating (`PotentialAvalanche`, `DynamicProgram`), missing-blob
//!   `<unnamed>` fallback via `OP_TRY_GET_BLOB`, read-only pin enforcement,
//!   argument validation, and compilation via the default `RustDepKit` with
//!   zero mirrored `unsafe as` pins.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::decisions::Decisions as DecisionsOps;
use faculties::habits::{DeclaredState, Habits as HabitsOps};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::quota::mcp::Quota as QuotaMcp;
use faculties::rules::mcp as hosted_mcp;
use faculties::schemas::compass::DEFAULT_SCOPE_ID as GOALS;
use faculties::schemas::decide::{decide, DEFAULT_SCOPE_ID as DECISIONS, KIND_RESOLUTION_SNAPSHOT};
use faculties::schemas::habit::DEFAULT_SCOPE_ID as HABITS;
use faculties::schemas::quota::DEFAULT_SCOPE_ID as QUOTA;
use faculties::schemas::rules::view::KIND_VIEW_REVISION;
use faculties::schemas::rules::DEFAULT_SCOPE_ID as RULES;
use faculties::storage::{CollectionRoutes, Storage};
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::{SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::{genid, Fragment, Id, Inline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_SEED: &str = "erlkonig_rules_view_seed";
const SYM_LIST: &str = "erlkonig_rules_view_list";
const SYM_SHOW: &str = "erlkonig_rules_view_show";
const SYM_PUBLISH: &str = "erlkonig_rules_view_publish";
const SYM_RUN: &str = "erlkonig_rules_view_run";

const ALL_SYMBOLS: [&str; 5] = [SYM_SEED, SYM_LIST, SYM_SHOW, SYM_PUBLISH, SYM_RUN];

/// Build the `erlkonig-rules-view-guest` cdylib once per test binary.
static RULES_VIEW_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-rules-view-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-rules-view-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_rules_view_guest.dylib"
    } else {
        "liberlkonig_rules_view_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct RulesViewFixture {
    _dir: tempfile::TempDir,
    pile_path: PathBuf,
    storage: Storage,
    rules_source: Collection<SimpleArchive>,
    quota_source: Collection<SimpleArchive>,
    habits_source: Collection<SimpleArchive>,
    decisions_source: Collection<SimpleArchive>,
    goals_source: Collection<SimpleArchive>,
    custom_scope: Id,
    custom_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Rules,
    habits_ops: HabitsOps,
    decisions_ops: DecisionsOps,
    workspace_id: Id,
    guest: Arc<LoadedFaculty>,
}

impl RulesViewFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path.clone(), Some(layout.default_key()));
        let custom_scope = genid().id;
        let (rules_source, quota_source, habits_source, decisions_source, goals_source, custom_source) =
            storage
                .with_store(|store, signer, _| {
                    let p = private_policy(signer.verifying_key());
                    let rules_source: Collection<SimpleArchive> = store
                        .collection("rules", p.clone())
                        .map_err(|e| anyhow!("{e:?}"))?;
                    let quota_source: Collection<SimpleArchive> = store
                        .collection("quota", p.clone())
                        .map_err(|e| anyhow!("{e:?}"))?;
                    let habits_source: Collection<SimpleArchive> = store
                        .collection("habits", p.clone())
                        .map_err(|e| anyhow!("{e:?}"))?;
                    let decisions_source: Collection<SimpleArchive> = store
                        .collection("decisions", p.clone())
                        .map_err(|e| anyhow!("{e:?}"))?;
                    let goals_source: Collection<SimpleArchive> = store
                        .collection("goals", p.clone())
                        .map_err(|e| anyhow!("{e:?}"))?;
                    let custom_source: Collection<SimpleArchive> = store
                        .collection("custom-readings", p)
                        .map_err(|e| anyhow!("{e:?}"))?;
                    store.flush().map_err(|e| anyhow!("{e:?}"))?;
                    Ok((
                        rules_source,
                        quota_source,
                        habits_source,
                        decisions_source,
                        goals_source,
                        custom_source,
                    ))
                })
                .unwrap();

        let routes = BTreeMap::from([
            (RULES, rules_source.into()),
            (QUOTA, quota_source.into()),
            (HABITS, habits_source.into()),
            (DECISIONS, decisions_source.into()),
            (GOALS, goals_source.into()),
            (custom_scope, custom_source.into()),
        ]);
        let scoped = storage.with_collections(routes);
        let hosted = hosted_mcp::Rules::with_storage(scoped.clone());
        let habits_ops = HabitsOps::with_storage(scoped.clone());
        let decisions_ops = DecisionsOps::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xAD; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &RULES_VIEW_IMAGE),
            &RULES_VIEW_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            pile_path,
            storage: scoped,
            rules_source,
            quota_source,
            habits_source,
            decisions_source,
            goals_source,
            custom_scope,
            custom_source,
            hosted,
            habits_ops,
            decisions_ops,
            workspace_id: genid().id,
            guest,
        }
    }

    fn all_routes(&self) -> CollectionRoutes {
        BTreeMap::from([
            (RULES, self.rules_source.into()),
            (QUOTA, self.quota_source.into()),
            (HABITS, self.habits_source.into()),
            (DECISIONS, self.decisions_source.into()),
            (GOALS, self.goals_source.into()),
            (self.custom_scope, self.custom_source.into()),
        ])
    }

    fn pile_len(&self) -> u64 {
        std::fs::metadata(&self.pile_path).unwrap().len()
    }

    fn rules_foundation_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot()?;
                Ok(self.rules_source.admitted(&snap)?.len())
            })
            .unwrap()
    }

    fn call_guest_with_routes(
        &self,
        symbol: &str,
        routes: CollectionRoutes,
        write_roles: BTreeSet<Id>,
        args: &Value,
    ) -> Result<Rendered> {
        let read_roles: BTreeSet<Id> = routes.keys().copied().collect();
        let host = ScopedWorkspaceHost {
            workspace_id: self.workspace_id,
            allowed_roles: read_roles,
            allowed_write_roles: write_roles,
            scoped_storage: self.storage.clone().with_collections(routes),
        };
        let mut rendered = Rendered {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut sink = |part: Part| -> Result<()> {
            match part {
                Part::Text { text } => rendered.text.push_str(&text),
                Part::Note { text } => rendered.notes.push(text),
                other => return Err(anyhow!("unexpected non-text part: {other:?}")),
            }
            Ok(())
        };
        host_abi::invoke_host_bytes(
            &self.guest,
            symbol,
            &host,
            args.as_object().unwrap(),
            &mut Out::new(&mut sink),
        )?;
        Ok(rendered)
    }

    fn call_guest(&self, symbol: &str, write: bool, args: &Value) -> Result<Rendered> {
        let write_roles = if write {
            BTreeSet::from([RULES])
        } else {
            BTreeSet::new()
        };
        self.call_guest_with_routes(symbol, self.all_routes(), write_roles, args)
    }

    fn call_hosted(&self, tool: &str, args: &Value) -> Result<Rendered> {
        self.call_hosted_on(&self.hosted, tool, args)
    }

    fn call_hosted_on(&self, faculty: &dyn Faculty, tool: &str, args: &Value) -> Result<Rendered> {
        let mut rendered = Rendered {
            text: String::new(),
            notes: Vec::new(),
        };
        let mut sink = |part: Part| -> Result<()> {
            match part {
                Part::Text { text } => rendered.text.push_str(&text),
                Part::Note { text } => rendered.notes.push(text),
                other => return Err(anyhow!("unexpected non-text part: {other:?}")),
            }
            Ok(())
        };
        let mut out = Out::new(&mut sink);
        faculty.call(tool, Bytes::from(args.to_string().into_bytes()), &mut out)?;
        Ok(rendered)
    }

    fn record_quota(
        &self,
        collection: Collection<SimpleArchive>,
        account: &str,
        window_secs: i64,
        used: f64,
        resets_at: i64,
        observed_at: i64,
    ) -> Id {
        let storage = self
            .storage
            .clone()
            .with_collections(BTreeMap::from([(QUOTA, collection.into())]));
        let quota_mcp = QuotaMcp::with_storage(storage);
        let out = self
            .call_hosted_on(
                &quota_mcp,
                "quota_record",
                &json!({
                    "provider": "claude",
                    "account": account,
                    "window_secs": window_secs,
                    "used": used,
                    "resets_at": resets_at,
                    "observed_at": observed_at,
                    "host": "stars"
                }),
            )
            .unwrap();
        let hex = out
            .text
            .split_whitespace()
            .nth(1)
            .unwrap()
            .trim_end_matches(":");
        Id::from_hex(hex).unwrap()
    }
}

fn extract_view_revision(line: &str) -> String {
    line.split("view_revision=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned()
}

fn edited_quota_v2_source() -> String {
    let [r_metrics, r_under, r_over] = std::array::from_fn(|_| *genid());
    let c: [Id; 20] = std::array::from_fn(|_| *genid());
    let t: [Id; 16] = std::array::from_fn(|_| *genid());
    format!(
        r#"// quota-summary v2: adds elapsed_percent, pace_delta, and pace_state.
alias r_metrics = id"{r_metrics:x}";
alias r_under = id"{r_under:x}";
alias r_over = id"{r_over:x}";
alias c0 = id"{c0:x}"; alias c1 = id"{c1:x}"; alias c2 = id"{c2:x}"; alias c3 = id"{c3:x}";
alias c4 = id"{c4:x}"; alias c5 = id"{c5:x}"; alias c6 = id"{c6:x}"; alias c7 = id"{c7:x}";
alias c8 = id"{c8:x}"; alias c9 = id"{c9:x}"; alias c10 = id"{c10:x}"; alias c11 = id"{c11:x}";
alias c12 = id"{c12:x}"; alias c13 = id"{c13:x}"; alias c14 = id"{c14:x}"; alias c15 = id"{c15:x}";
alias c16 = id"{c16:x}"; alias c17 = id"{c17:x}"; alias c18 = id"{c18:x}"; alias c19 = id"{c19:x}";
alias t_dem = id"{t0:x}"; alias t_obs = id"{t1:x}"; alias t_now = id"{t2:x}";
alias t_used = id"{t3:x}"; alias t_win = id"{t4:x}"; alias t_res = id"{t5:x}";
alias t_rem = id"{t6:x}"; alias t_elap_ns = id"{t7:x}"; alias t_ratio = id"{t8:x}";
alias t_100 = id"{t9:x}"; alias t_elap_pct = id"{t10:x}"; alias t_delta = id"{t11:x}";
alias t_ans = id"{t12:x}"; alias t_zero = id"{t13:x}"; alias t_under = id"{t14:x}";
alias t_over = id"{t15:x}";

rule @r_metrics {{
  operation POSITIVE;
  matches @c0 (?t_dem @demand_target ?t_obs);
  matches @c1 (?t_dem @demand_as_of ?t_now);
  matches @c2 (?t_obs @quota_used_percent ?t_used);
  matches @c3 (?t_obs @quota_window ?t_win);
  matches @c4 (?t_obs @quota_resets_at ?t_res);
  literal ?t_100 f64(100.0);
  compute @c5 NS_TAI_DIFF(?t_res, ?t_now) -> ?t_rem;
  compute @c6 NS_DURATION_SUB(?t_win, ?t_rem) -> ?t_elap_ns;
  compute @c7 NS_DURATION_RATIO_F64(?t_elap_ns, ?t_win) -> ?t_ratio;
  compute @c8 F64_MUL(?t_ratio, ?t_100) -> ?t_elap_pct;
  compute @c9 F64_SUB(?t_used, ?t_elap_pct) -> ?t_delta;
  core @c10 (?t_ans @answers ?t_dem);
  emits @c11 (?t_ans @quota_used_percent ?t_used);
  emits @c12 (?t_ans @elapsed_percent ?t_elap_pct);
  emits @c13 (?t_ans @pace_delta ?t_delta);
}}

rule @r_under {{
  operation POSITIVE;
  matches @c14 (?t_ans @pace_delta ?t_delta);
  literal ?t_zero f64(0.0);
  literal ?t_under genid(@PACE_UNDER);
  constraint @c15 F64_LE(?t_delta, ?t_zero);
  emits @c16 (?t_ans @pace_state ?t_under);
}}

rule @r_over {{
  operation POSITIVE;
  matches @c17 (?t_ans @pace_delta ?t_delta);
  literal ?t_zero f64(0.0);
  literal ?t_over genid(@PACE_OVER);
  constraint @c18 F64_LT(?t_zero, ?t_delta);
  emits @c19 (?t_ans @pace_state ?t_over);
}}
"#,
        c0 = c[0],
        c1 = c[1],
        c2 = c[2],
        c3 = c[3],
        c4 = c[4],
        c5 = c[5],
        c6 = c[6],
        c7 = c[7],
        c8 = c[8],
        c9 = c[9],
        c10 = c[10],
        c11 = c[11],
        c12 = c[12],
        c13 = c[13],
        c14 = c[14],
        c15 = c[15],
        c16 = c[16],
        c17 = c[17],
        c18 = c[18],
        c19 = c[19],
        t0 = t[0],
        t1 = t[1],
        t2 = t[2],
        t3 = t[3],
        t4 = t[4],
        t5 = t[5],
        t6 = t[6],
        t7 = t[7],
        t8 = t[8],
        t9 = t[9],
        t10 = t[10],
        t11 = t[11],
        t12 = t[12],
        t13 = t[13],
        t14 = t[14],
        t15 = t[15],
    )
}

fn minimal_echo_view_source() -> String {
    let [rev, c0, c1, t_dem, t_tgt, t_ans] = std::array::from_fn(|_| *genid());
    format!(
        r#"alias rev_echo = id"{rev:x}";
alias c0 = id"{c0:x}";
alias c1 = id"{c1:x}";
alias t_dem = id"{t_dem:x}";
alias t_tgt = id"{t_tgt:x}";
alias t_ans = id"{t_ans:x}";

rule @rev_echo {{
  operation POSITIVE;
  matches @c0 (?t_dem @demand_target ?t_tgt);
  core @c1 (?t_ans @answers ?t_dem);
}}
"#
    )
}

#[test]
fn rules_view_seed_list_show_publish_and_quota_parity() {
    let fx = RulesViewFixture::new();

    // Empty rules_view_list parity.
    assert_eq!(
        fx.call_guest(SYM_LIST, false, &json!({})).unwrap(),
        fx.call_hosted("rules_view_list", &json!({})).unwrap()
    );

    // Seed default quota-summary and explicit habit-due through guest.
    let seed_q = fx.call_guest(SYM_SEED, true, &json!({})).unwrap();
    assert!(seed_q.text.starts_with("seeded quota-summary view_revision="));
    let v1 = extract_view_revision(&seed_q.text);

    let seed_h = fx
        .call_guest(SYM_SEED, true, &json!({"view": "habit-due"}))
        .unwrap();
    assert!(seed_h.text.starts_with("seeded habit-due view_revision="));
    let v_habit = extract_view_revision(&seed_h.text);

    assert_eq!(
        fx.call_guest(SYM_LIST, false, &json!({})).unwrap(),
        fx.call_hosted("rules_view_list", &json!({})).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"revision": v1})).unwrap(),
        fx.call_hosted("rules_view_show", &json!({"revision": v1})).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"revision": v_habit})).unwrap(),
        fx.call_hosted("rules_view_show", &json!({"revision": v_habit})).unwrap()
    );

    // Publish superseding quota-summary v2 through guest.
    let pub_v2 = fx
        .call_guest(
            SYM_PUBLISH,
            true,
            &json!({
                "name": "quota-summary",
                "source": edited_quota_v2_source(),
                "supersedes": v1
            }),
        )
        .unwrap();
    assert!(pub_v2
        .text
        .starts_with(r#"published "quota-summary" view_revision="#));
    let v2 = extract_view_revision(&pub_v2.text);

    let list_guest = fx.call_guest(SYM_LIST, false, &json!({})).unwrap();
    let list_hosted = fx.call_hosted("rules_view_list", &json!({})).unwrap();
    assert_eq!(list_guest, list_hosted);
    assert!(list_guest.text.contains(&format!("{v2}  quota-summary  (3 rule(s)) [head]")));
    assert!(!list_guest.text.contains(&format!("{v1}  quota-summary  (1 rule(s)) [head]")));
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"revision": v2})).unwrap(),
        fx.call_hosted("rules_view_show", &json!({"revision": v2})).unwrap()
    );

    // Record two Quota observations (earlier 41%, newer 72% on same account/window).
    let t0: i64 = 1_765_500_000;
    let obs1 = fx.record_quota(fx.quota_source, "test", 1000, 41.0, t0 + 1000, t0 + 330);
    let obs2 = fx.record_quota(fx.quota_source, "test", 1000, 72.0, t0 + 1000, t0 + 600);

    let len_before = fx.pile_len();
    let fnd_before = fx.rules_foundation_count();

    // Explicit target on v1 and v2.
    for args in [
        json!({"revision": v1, "targets": [format!("{obs1:x}")], "as_of": t0 + 330}),
        json!({"revision": v2, "targets": [format!("{obs1:x}")], "as_of": t0 + 330}),
        // Seed alone -> picks newer obs2 (72%).
        json!({"revision": v2, "seed": "latest_quota", "as_of": t0 + 600}),
        // Astra parity case: seed EXTENDS explicit targets (both obs1 and obs2!).
        json!({
            "revision": v2,
            "targets": [format!("{obs1:x}")],
            "seed": "latest_quota",
            "as_of": t0 + 600
        }),
    ] {
        let g = fx.call_guest(SYM_RUN, false, &args).unwrap();
        let h = fx.call_hosted("rules_view_run", &args).unwrap();
        assert_eq!(g, h, "mismatch for args {args}");
    }

    // Verify seed + explicit target actually produced both answers.
    let combined = fx
        .call_guest(
            SYM_RUN,
            false,
            &json!({
                "revision": v2,
                "targets": [format!("{obs1:x}")],
                "seed": "latest_quota",
                "as_of": t0 + 600
            }),
        )
        .unwrap();
    assert!(combined.text.contains("answers: 2"), "{}", combined.text);
    assert!(combined.text.contains(&format!("target {obs1:x}")), "{}", combined.text);
    assert!(combined.text.contains(&format!("target {obs2:x}")), "{}", combined.text);

    // Omitted as_of uses host clock point_now and writes zero bytes.
    let live_clock = fx
        .call_guest(
            SYM_RUN,
            false,
            &json!({"revision": v1, "targets": [format!("{obs1:x}")]}),
        )
        .unwrap();
    assert!(live_clock.text.contains("used=41.00%"), "{}", live_clock.text);

    assert_eq!(fx.pile_len(), len_before, "rules_view_run must write 0 bytes");
    assert_eq!(fx.rules_foundation_count(), fnd_before);
}

#[test]
fn rules_view_habit_due_open_decisions_collection_override_and_same_root() {
    let fx = RulesViewFixture::new();

    let seed_q = fx.call_guest(SYM_SEED, true, &json!({})).unwrap();
    let v_quota = extract_view_revision(&seed_q.text);
    let seed_h = fx
        .call_guest(SYM_SEED, true, &json!({"view": "habit-due"}))
        .unwrap();
    let v_habit = extract_view_revision(&seed_h.text);
    let pub_echo = fx
        .call_guest(
            SYM_PUBLISH,
            true,
            &json!({"name": "echo", "source": minimal_echo_view_source()}),
        )
        .unwrap();
    let v_echo = extract_view_revision(&pub_echo.text);

    // 1. active_habits seed: active done (cooling), active never-done (due_now), paused (excluded).
    let h_cool = fx
        .habits_ops
        .add("cooling-habit", "every 1h", "nudge", None, &[], &[])
        .unwrap();
    fx.habits_ops.done(&format!("{:x}", h_cool.id)).unwrap();
    let h_due = fx
        .habits_ops
        .add("never-done-habit", "every 1h", "nudge", None, &[], &[])
        .unwrap();
    let h_paused = fx
        .habits_ops
        .add("paused-habit", "every 1h", "nudge", None, &[], &[])
        .unwrap();
    fx.habits_ops
        .set_state(&format!("{:x}", h_paused.id), DeclaredState::Paused)
        .unwrap();

    // Choose as_of ~20m after h_cool.done (i.e. now + 1200s) so h_cool is cooling and h_due is due_now.
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let habit_args = json!({
        "revision": v_habit,
        "seed": "active_habits",
        "as_of": now_secs + 1200
    });
    let g_hab = fx.call_guest(SYM_RUN, false, &habit_args).unwrap();
    let h_hab = fx.call_hosted("rules_view_run", &habit_args).unwrap();
    assert_eq!(g_hab, h_hab);
    assert!(g_hab.text.contains("answers: 2"), "{}", g_hab.text);
    assert!(g_hab.text.contains(&format!("target {:x}", h_cool.id)));
    assert!(g_hab.text.contains("due=cooling("));
    assert!(g_hab.text.contains(&format!("target {:x}", h_due.id)));
    assert!(g_hab.text.contains("due=due_now("));
    assert!(!g_hab.text.contains(&format!("target {:x}", h_paused.id)));

    // 2. open_decisions seed: only unresolved decision returned.
    let d_open = fx
        .decisions_ops
        .propose("open choice", None, None)
        .unwrap();
    let d_closed = fx
        .decisions_ops
        .propose("closed choice", None, None)
        .unwrap();
    // Hosted rules::view::seed_snapshot_demands(OpenDecisions) matches KIND_RESOLUTION_SNAPSHOT + decide::of.
    let res_frag: Fragment = entity! {
        metadata::tag: &KIND_RESOLUTION_SNAPSHOT,
        decide::of: d_closed.value.decision,
    };
    fx.storage
        .with_authored(|writer, _| {
            writer.commit(fx.decisions_source, res_frag)?;
            writer.ensure_downstream(fx.decisions_source)?;
            Ok(())
        })
        .unwrap();
    let dec_args = json!({"revision": v_echo, "seed": "open_decisions", "as_of": now_secs});
    let g_dec = fx.call_guest(SYM_RUN, false, &dec_args).unwrap();
    let h_dec = fx.call_hosted("rules_view_run", &dec_args).unwrap();
    assert_eq!(g_dec, h_dec);
    assert!(g_dec.text.contains("answers: 1"), "{}", g_dec.text);
    assert!(g_dec.text.contains(&format!("target {:x}", d_open.value.decision)));
    assert!(!g_dec.text.contains(&format!("target {:x}", d_closed.value.decision)));

    // 3. Explicit `collection` wins over seed default AND raw 32-hex scope ID resolves via workspace routes.
    let t0: i64 = 1_765_500_000;
    let obs_in_goals = fx.record_quota(fx.goals_source, "alt-goals", 1000, 19.5, t0 + 1000, t0 + 200);
    let obs_in_custom = fx.record_quota(fx.custom_source, "alt-custom", 1000, 88.25, t0 + 1000, t0 + 400);
    let _obs_in_quota = fx.record_quota(fx.quota_source, "default-q", 1000, 55.0, t0 + 1000, t0 + 300);

    let goals_override = json!({
        "revision": v_quota,
        "seed": "latest_quota",
        "collection": "goals",
        "as_of": t0 + 200
    });
    let g_go = fx.call_guest(SYM_RUN, false, &goals_override).unwrap();
    let h_go = fx.call_hosted("rules_view_run", &goals_override).unwrap();
    assert_eq!(g_go, h_go);
    assert!(g_go.text.contains(&format!("target {obs_in_goals:x}")));
    assert!(g_go.text.contains("used=19.50%"));

    let custom_hex = format!("{:x}", fx.custom_scope);
    let custom_override = json!({
        "revision": v_quota,
        "seed": "latest_quota",
        "collection": custom_hex,
        "as_of": t0 + 400
    });
    let g_cu = fx.call_guest(SYM_RUN, false, &custom_override).unwrap();
    let h_cu = fx.call_hosted("rules_view_run", &custom_override).unwrap();
    assert_eq!(g_cu, h_cu);
    assert!(g_cu.text.contains(&format!("target {obs_in_custom:x}")));
    assert!(g_cu.text.contains("used=88.25%"));

    // 4. Astra parity case: BOTH `rules` and `readings` on the EXACT SAME collection root, zero writes.
    let obs_in_rules = fx.record_quota(fx.rules_source, "same-root", 1000, 63.75, t0 + 1000, t0 + 500);
    let len_before = fx.pile_len();
    let fnd_before = fx.rules_foundation_count();

    let same_root_args = json!({
        "revision": v_quota,
        "seed": "latest_quota",
        "collection": "rules",
        "as_of": t0 + 500
    });
    let g_sr = fx.call_guest(SYM_RUN, false, &same_root_args).unwrap();
    let h_sr = fx.call_hosted("rules_view_run", &same_root_args).unwrap();
    assert_eq!(g_sr, h_sr);
    assert!(g_sr.text.contains(&format!("target {obs_in_rules:x}")));
    assert!(g_sr.text.contains("used=63.75%"));

    // Also route QUOTA and RULES to the exact same collection root and evaluate default collection.
    let same_root_routes = BTreeMap::from([
        (RULES, fx.rules_source.into()),
        (QUOTA, fx.rules_source.into()),
    ]);
    let same_root_default = json!({
        "revision": v_quota,
        "seed": "latest_quota",
        "as_of": t0 + 500
    });
    let g_srd = fx
        .call_guest_with_routes(SYM_RUN, same_root_routes.clone(), BTreeSet::new(), &same_root_default)
        .unwrap();
    let hosted_same_root =
        hosted_mcp::Rules::with_storage(fx.storage.clone().with_collections(same_root_routes));
    let h_srd = fx
        .call_hosted_on(&hosted_same_root, "rules_view_run", &same_root_default)
        .unwrap();
    assert_eq!(g_srd, h_srd);
    assert_eq!(fx.pile_len(), len_before, "same-root run must write 0 bytes");
    assert_eq!(fx.rules_foundation_count(), fnd_before);
}

#[test]
fn rules_view_static_gating_errors_missing_blobs_and_read_only_guards() {
    let fx = RulesViewFixture::new();

    // 1. PotentialAvalanche refused on publish.
    let [r_bad, b0, b1, b2, bx, bn, b1lit, bnext] = std::array::from_fn(|_| *genid());
    let runaway_src = format!(
        r#"
alias r_bad = id"{r_bad:x}";
alias b0 = id"{b0:x}"; alias b1 = id"{b1:x}"; alias b2 = id"{b2:x}";
alias bx = id"{bx:x}"; alias bn = id"{bn:x}"; alias b1lit = id"{b1lit:x}"; alias bnext = id"{bnext:x}";
rule @r_bad {{
  operation POSITIVE;
  matches @b0 (?bx @quota_used_percent ?bn);
  literal ?b1lit f64(1.0);
  compute @b1 F64_ADD(?bn, ?b1lit) -> ?bnext;
  emits @b2 (?bx @quota_used_percent ?bnext);
}}
"#
    );
    let err = fx
        .call_guest(
            SYM_PUBLISH,
            true,
            &json!({"name": "runaway", "source": runaway_src}),
        )
        .unwrap_err();
    assert!(format!("{err:#}").contains("PotentialAvalanche"), "{err:#}");

    // 2. DynamicProgram refused on publish (writes reactive::schema::operation).
    let [r_dyn, c0, c1, tx, ty] = std::array::from_fn(|_| *genid());
    let op_id = triblespace::core::reactive::schema::operation.id();
    let dyn_src = format!(
        r#"
alias r_dyn = id"{r_dyn:x}";
alias c0 = id"{c0:x}"; alias c1 = id"{c1:x}";
alias tx = id"{tx:x}"; alias ty = id"{ty:x}";
alias op_attr = id"{op_id:x}";
rule @r_dyn {{
  operation POSITIVE;
  matches @c0 (?tx @demand_target ?ty);
  emits @c1 (?tx @op_attr ?ty);
}}
"#
    );
    let err = fx
        .call_guest(
            SYM_PUBLISH,
            true,
            &json!({"name": "dyn-prog", "source": dyn_src}),
        )
        .unwrap_err();
    assert!(format!("{err:#}").contains("DynamicProgram"), "{err:#}");

    // 3. Invalid arguments / validation refusals.
    assert!(fx
        .call_guest(SYM_SEED, true, &json!({"view": "bogus"}))
        .is_err());
    assert!(fx
        .call_guest(SYM_PUBLISH, true, &json!({"name": "   ", "source": minimal_echo_view_source()}))
        .is_err());
    assert!(fx
        .call_guest(SYM_LIST, false, &json!({"unexpected": 1}))
        .is_err());

    let seeded = fx.call_guest(SYM_SEED, true, &json!({})).unwrap();
    let v1 = extract_view_revision(&seeded.text);

    assert!(fx
        .call_guest(SYM_RUN, false, &json!({"revision": v1}))
        .is_err());
    assert!(fx
        .call_guest(SYM_RUN, false, &json!({"revision": v1, "seed": "latest_quota", "budget": 0}))
        .is_err());
    assert!(fx
        .call_guest(SYM_RUN, false, &json!({"revision": v1, "seed": "latest_quota", "collection": "no_such_col"}))
        .is_err());

    // 4. Read-only enforcement: writes fail when write_roles is empty; reads succeed.
    assert!(fx.call_guest(SYM_SEED, false, &json!({})).is_err());
    assert!(fx
        .call_guest(
            SYM_PUBLISH,
            false,
            &json!({"name": "ro-test", "source": minimal_echo_view_source()})
        )
        .is_err());
    assert!(fx.call_guest(SYM_LIST, false, &json!({})).is_ok());
    assert!(fx
        .call_guest(SYM_SHOW, false, &json!({"revision": v1}))
        .is_ok());

    // 5. Missing metadata::name blob in partial cover falls back non-fatally to "<unnamed>".
    let missing_handle = Inline::<Handle<UTF8String>>::new([0x5A; 32]);
    let orphan_view: Fragment = entity! {
        metadata::tag: &KIND_VIEW_REVISION,
        metadata::name: missing_handle,
    };
    let orphan_id = orphan_view.root().unwrap();
    fx.storage
        .with_authored(|writer, _| {
            writer.commit(fx.rules_source, orphan_view)?;
            writer.ensure_downstream(fx.rules_source)?;
            Ok(())
        })
        .unwrap();

    let list_g = fx.call_guest(SYM_LIST, false, &json!({})).unwrap();
    let list_h = fx.call_hosted("rules_view_list", &json!({})).unwrap();
    assert_eq!(list_g, list_h);
    assert!(
        list_g
            .text
            .contains(&format!("{orphan_id:x}  <unnamed>  (0 rule(s)) [head]")),
        "{}",
        list_g.text
    );
}

#[test]
fn rules_view_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = RulesViewFixture::new();
    let rust_tc = RustToolchain::discover().expect("discover rustc toolchain");
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("rules-view-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let faculties_schemas = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let raw_lib = std::fs::read_to_string(guests_dir.join("rules_view/src/lib.rs")).unwrap();
    let lib_src = raw_lib
        .replace(
            "#[path = \"../../../../faculties/src/schemas/rules.rs\"]\nmod rules_schema;",
            "mod rules_schema;",
        )
        .replace(
            "#[path = \"../../../../faculties/src/schemas/decide.rs\"]\nmod decide_schema;",
            "mod decide_schema;",
        )
        .replace(
            "#[path = \"../../../../faculties/src/schemas/habit.rs\"]\nmod habit_schema;",
            "mod habit_schema;",
        )
        .replace(
            "#[path = \"../../../../faculties/src/schemas/quota.rs\"]\nmod quota_schema;",
            "mod quota_schema;",
        );
    assert!(
        !lib_src.contains("#[path ="),
        "expected all four schema #[path] directives rewritten for RustDepKit"
    );

    let rules_schema_src = std::fs::read_to_string(faculties_schemas.join("rules.rs")).unwrap();
    let decide_schema_src = std::fs::read_to_string(faculties_schemas.join("decide.rs")).unwrap();
    let habit_schema_src = std::fs::read_to_string(faculties_schemas.join("habit.rs")).unwrap();
    let quota_schema_src = std::fs::read_to_string(faculties_schemas.join("quota.rs")).unwrap();

    let (h_lib, h_rules, h_decide, h_habit, h_quota) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_rules: Inline<Handle<UTF8String>> = store
                .put(rules_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_decide: Inline<Handle<UTF8String>> = store
                .put(decide_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_habit: Inline<Handle<UTF8String>> = store
                .put(habit_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_quota: Inline<Handle<UTF8String>> = store
                .put(quota_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_rules, h_decide, h_habit, h_quota))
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
                path: "rules_schema.rs",
                blob_handle: h_rules,
            },
            RustSourceFile {
                path: "decide_schema.rs",
                blob_handle: h_decide,
            },
            RustSourceFile {
                path: "habit_schema.rs",
                blob_handle: h_habit,
            },
            RustSourceFile {
                path: "quota_schema.rs",
                blob_handle: h_quota,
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
            ("rules_schema.rs", rules_schema_src),
            ("decide_schema.rs", decide_schema_src),
            ("habit_schema.rs", habit_schema_src),
            ("quota_schema.rs", quota_schema_src),
        ],
        scratch.path(),
    )
    .expect("compile rules_view guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    // Exercise all 5 tools on the kit-compiled guest against hosted.
    let seeded = fx.call_guest(SYM_SEED, true, &json!({})).unwrap();
    let v1 = extract_view_revision(&seeded.text);
    assert_eq!(
        fx.call_guest(SYM_LIST, false, &json!({})).unwrap(),
        fx.call_hosted("rules_view_list", &json!({})).unwrap()
    );
    assert_eq!(
        fx.call_guest(SYM_SHOW, false, &json!({"revision": v1})).unwrap(),
        fx.call_hosted("rules_view_show", &json!({"revision": v1})).unwrap()
    );
    let published = fx
        .call_guest(
            SYM_PUBLISH,
            true,
            &json!({
                "name": "quota-summary",
                "source": edited_quota_v2_source(),
                "supersedes": v1
            }),
        )
        .unwrap();
    let v2 = extract_view_revision(&published.text);
    let t0: i64 = 1_765_500_000;
    let obs = fx.record_quota(fx.quota_source, "kit-acct", 1000, 41.0, t0 + 1000, t0 + 330);
    let run_args = json!({
        "revision": v2,
        "targets": [format!("{obs:x}")],
        "as_of": t0 + 330
    });
    assert_eq!(
        fx.call_guest(SYM_RUN, false, &run_args).unwrap(),
        fx.call_hosted("rules_view_run", &run_args).unwrap()
    );
}
