//! Pure-pile Zooid tools (`zooid_list`, `zooid_show`, `zooid_brief`,
//! `zooid_despawn`) as a native Rust guest (`guests/zooid`), verified
//! byte-for-byte against hosted `faculties::spawn::mcp::Zooid`, including:
//! - empty Spawn collection (`No spawns.`),
//! - `zooid_list` and `zooid_show` (default latest-3 runs/requests, `--all`,
//!   `--run <id>`, `--brief`, missing-run and `all+run` refusals) running with
//!   ONLY `SPAWN` in `read_roles` (zero `RELATIONS` access),
//! - full rendering parity across run end states (active, exit, signal,
//!   timeout, agy/hosted context limits, stopped_unexited + hook/task flags,
//!   parent_stopped), run metadata, declarations (host/any/rest, model, launch,
//!   cover, forks), occurrences (pending/superseded/started), past requests &
//!   outcomes, name conflicts, and missing-blob tolerance via `OP_TRY_GET_BLOB`,
//! - `zooid_brief` and `zooid_despawn` write parity: active Relations persona
//!   resolution (including retired/missing refusals & agreed forked lifecycle
//!   heads), brief/declaration fork-joining, idempotent zero-commit repeats,
//!   spawner-via-placement (`placed_by`) despawn on a never-run zooid, own
//!   persona despawn with report, and third-party plain rest vs report refusal,
//! - tolerant partial-cover reads (`zooid_list`/`zooid_show` with unread notes)
//!   vs strict complete-view refusals on `zooid_brief`/`zooid_despawn` (for
//!   both incomplete `SPAWN` and incomplete `RELATIONS`), read-only pin
//!   enforcement, invalid-argument refusals, and default `RustDepKit`
//!   compilation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::mcp::{Bytes, Faculty};
use faculties::out::{Out, Part};
use faculties::relations::{operations::Relations as RelationsOps, ProfileInput};
use faculties::schemas::archive::archive as archive_attrs;
use faculties::schemas::blockdag::source_projection;
use faculties::schemas::imagine::imagine as imagine_attrs;
use faculties::schemas::quota::quota as quota_attrs;
use faculties::schemas::relations::{
    lifecycle, DEFAULT_SCOPE_ID as RELATIONS, KIND_PERSON_LIFECYCLE,
};
use faculties::schemas::spawn::{
    spawn as spawn_attrs, DEFAULT_SCOPE_ID as SPAWN, KIND_BRIEF, KIND_DECLARATION,
    KIND_OCCURRENCE, KIND_OUTCOME, KIND_REQUEST, KIND_RUN, KIND_SPAWN, OUTCOME_ACCEPTED,
    OUTCOME_REFUSED, OUTCOME_RUNNING, OUTCOME_TERMINAL, PLACE_ANY_HOST, PLACE_AT_REST,
    TAG_COMPACTED_RUN, TAG_CONTEXT_FULL_RUN, TAG_DESPAWN, TAG_HOOK_ENDED_TURN_RUN,
    TAG_LIMIT_ENDED_RUN, TAG_PARENT_STOPPED_RUN, TAG_RESIDENT_RUN, TAG_SCHEDULED,
    TAG_STOPPED_UNEXITED_RUN, TAG_TASK_UNFINISHED_RUN,
};
use faculties::spawn::{mcp as hosted_mcp, HostKey, TextHandle};
use faculties::storage::Storage;
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;
use triblespace::macros::entity;
use triblespace::prelude::blobencodings::{SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
use triblespace::prelude::{genid, ExclusiveId, Fragment, Id, Inline, TryToInline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_LIST: &str = "erlkonig_zooid_list";
const SYM_SHOW: &str = "erlkonig_zooid_show";
const SYM_BRIEF: &str = "erlkonig_zooid_brief";
const SYM_DESPAWN: &str = "erlkonig_zooid_despawn";

const ALL_SYMBOLS: [&str; 4] = [SYM_LIST, SYM_SHOW, SYM_BRIEF, SYM_DESPAWN];

static ZOOID_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-zooid-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-zooid-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_zooid_guest.dylib"
    } else {
        "liberlkonig_zooid_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

fn utc_point(y: i32, m: u8, d: u8, hh: u8, mm: u8, ss: u8) -> Inline<NsTAIInterval> {
    let epoch = hifitime::Epoch::maybe_from_gregorian_utc(y, m, d, hh, mm, ss, 0).unwrap();
    (epoch, epoch).try_to_inline().unwrap()
}

fn host_key(byte: u8) -> HostKey {
    Inline::new([byte; 32])
}

struct ZooidFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    spawn_source: Collection<SimpleArchive>,
    relations_source: Collection<SimpleArchive>,
    hosted: hosted_mcp::Spawn,
    relations: RelationsOps,
    workspace_id: Id,
    guest: Arc<LoadedFaculty>,
}

impl ZooidFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let (spawn_source, relations_source) = storage
            .with_store(|store, signer, _| {
                let policy = private_policy(signer.verifying_key());
                let spawn_source: Collection<SimpleArchive> = store
                    .collection("spawn", policy.clone())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let relations_source: Collection<SimpleArchive> = store
                    .collection("relations", policy)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok((spawn_source, relations_source))
            })
            .unwrap();

        let scoped = storage.with_collections(BTreeMap::from([
            (SPAWN, spawn_source.into()),
            (RELATIONS, relations_source.into()),
        ]));
        let hosted = hosted_mcp::Spawn::with_storage(scoped.clone());
        let relations = RelationsOps::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xC7; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &ZOOID_IMAGE),
            &ZOOID_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: scoped,
            spawn_source,
            relations_source,
            hosted,
            relations,
            workspace_id: genid().id,
            guest,
        }
    }

    fn commit_spawn(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.spawn_source, fragment)?;
                writer.ensure_downstream(self.spawn_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn spawn_foundation_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot().map_err(|e| anyhow!("{e:?}"))?;
                let admitted = self
                    .spawn_source
                    .admitted(&snap)
                    .map_err(|e| anyhow!("{e:?}"))?;
                Ok(admitted.len())
            })
            .unwrap()
    }

    fn raw_commit_spawn(&self, fragment: Fragment) {
        self.storage
            .with_store(|store, signer, _| {
                store
                    .commit(self.spawn_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_relations(&self, fragment: Fragment) {
        self.storage
            .with_store(|store, signer, _| {
                store
                    .commit(self.relations_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(())
            })
            .unwrap();
    }

    fn add_person(&self, label: &str) -> Id {
        self.relations
            .add(
                ProfileInput {
                    label: label.to_owned(),
                    ..Default::default()
                },
                None,
                &[],
            )
            .unwrap()
            .person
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
                other => return Err(anyhow!("unexpected part from hosted {tool}: {other:?}")),
            }
            Ok(())
        };
        let payload = Bytes::from_source(serde_json::to_vec(args)?);
        self.hosted.call(tool, payload, &mut Out::new(&mut emit))?;
        Ok(rendered)
    }

    fn call_guest_roles(
        &self,
        symbol: &str,
        read_roles: BTreeSet<Id>,
        write_roles: BTreeSet<Id>,
        args: &Value,
    ) -> Result<Rendered> {
        let mut routes = BTreeMap::new();
        if read_roles.contains(&SPAWN) || write_roles.contains(&SPAWN) {
            routes.insert(SPAWN, self.spawn_source.into());
        }
        if read_roles.contains(&RELATIONS) || write_roles.contains(&RELATIONS) {
            routes.insert(RELATIONS, self.relations_source.into());
        }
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
        let mut emit = |part| {
            match part {
                Part::Text { text } => rendered.text.push_str(&text),
                Part::Note { text } => rendered.notes.push(text),
                other => return Err(anyhow!("unexpected part from guest {symbol}: {other:?}")),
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

    fn call_guest(&self, symbol: &str, writable: bool, args: &Value) -> Result<Rendered> {
        let (read_roles, write_roles) = match symbol {
            SYM_LIST | SYM_SHOW => (BTreeSet::from([SPAWN]), BTreeSet::new()),
            SYM_BRIEF | SYM_DESPAWN => (
                BTreeSet::from([SPAWN, RELATIONS]),
                if writable {
                    BTreeSet::from([SPAWN])
                } else {
                    BTreeSet::new()
                },
            ),
            other => panic!("unexpected symbol {other}"),
        };
        self.call_guest_roles(symbol, read_roles, write_roles, args)
    }

    fn assert_read_parity(&self, tool: &str, symbol: &str, args: &Value) {
        let h = self.call_hosted(tool, args);
        let g = self.call_guest(symbol, false, args);
        match (h, g) {
            (Ok(hv), Ok(gv)) => {
                assert_eq!(gv.text, hv.text, "text mismatch for {tool} args={args}");
                assert_eq!(gv.notes, hv.notes, "notes mismatch for {tool} args={args}");
            }
            (Err(_), Err(_)) => {}
            (hr, gr) => panic!("parity divergence for {tool} args={args}:\nhosted={hr:?}\nguest={gr:?}"),
        }
    }

    fn seed_spawn(&self, name: &str, brief: &str, goal: Option<(Id, Id)>) -> (Id, TextHandle) {
        let (mut frag, id, brief_handle) = faculties::spawn::spawn_core(brief).unwrap();
        let name_h = frag.put::<UTF8String, _>(name.to_owned());
        frag += entity! { ExclusiveId::force_ref(&id) @
            spawn_attrs::name: name_h,
            spawn_attrs::goal?: goal.map(|(g, _)| g),
            spawn_attrs::goal_revision?: goal.map(|(_, r)| r),
        };
        self.commit_spawn(frag);
        (id, brief_handle)
    }
}

#[test]
fn zooid_list_and_show_parity_across_runs_declarations_occurrences_requests_and_conflicts() {
    let fx = ZooidFixture::new();

    // 1. Empty Spawn collection parity (SPAWN-only read role).
    fx.assert_read_parity("zooid_list", SYM_LIST, &json!({}));
    assert!(fx
        .call_guest(SYM_SHOW, false, &json!({"name": "missing-zooid"}))
        .is_err());

    let spawner = fx.add_person("SpawningPersona");
    let worker = fx.add_person("WorkerPersona");
    let goal_id = genid().id;
    let goal_rev = genid().id;
    let (zooid_id, brief_handle) = fx.seed_spawn(
        "alpha-worker",
        "First line of alpha brief\nSecond detail line",
        Some((goal_id, goal_rev)),
    );

    // Seed an earlier declaration, then two concurrent head declarations (forked!).
    let mut d_frag = Fragment::empty();
    let host_label = d_frag.put::<UTF8String, _>("sky".to_owned());
    let model_label = d_frag.put::<UTF8String, _>("nano".to_owned());
    let provider_h = d_frag.put::<UTF8String, _>("codex".to_owned());
    let effort_h = d_frag.put::<UTF8String, _>("high".to_owned());
    let workdir_h = d_frag.put::<UTF8String, _>("lanes/work".to_owned());
    let why0 = d_frag.put::<UTF8String, _>("initial placement".to_owned());
    let model_spec = genid().id;
    let decl0_core = entity! { _ @
        metadata::tag: KIND_DECLARATION,
        spawn_attrs::zooid: zooid_id,
        spawn_attrs::place: PLACE_ANY_HOST,
    };
    let decl0 = decl0_core.root().unwrap();
    d_frag += decl0_core;
    d_frag += entity! { ExclusiveId::force_ref(&decl0) @
        archive_attrs::author: spawner,
        metadata::created_at: utc_point(2026, 12, 22, 10, 0, 0),
        spawn_attrs::reason: why0,
    };
    let decl1_core = entity! { _ @
        metadata::tag: KIND_DECLARATION,
        metadata::tag: TAG_SCHEDULED,
        spawn_attrs::zooid: zooid_id,
        spawn_attrs::host: host_key(0x11),
        spawn_attrs::model_spec: model_spec,
        spawn_attrs::follows: decl0,
        spawn_attrs::provider: provider_h,
        spawn_attrs::effort: effort_h,
        spawn_attrs::relative_workdir: workdir_h,
        spawn_attrs::cover_percent: 75.0_f64,
        spawn_attrs::window: 1_048_576_u64,
    };
    let decl1 = decl1_core.root().unwrap();
    d_frag += decl1_core;
    d_frag += entity! { ExclusiveId::force_ref(&decl1) @
        archive_attrs::author: spawner,
        metadata::created_at: utc_point(2026, 12, 22, 11, 15, 30),
        spawn_attrs::host_label: host_label,
        spawn_attrs::model: model_label,
    };
    let decl2_core = entity! { _ @
        metadata::tag: KIND_DECLARATION,
        spawn_attrs::zooid: zooid_id,
        spawn_attrs::place: PLACE_AT_REST,
        spawn_attrs::follows: decl0,
    };
    let decl2 = decl2_core.root().unwrap();
    d_frag += decl2_core;
    let report_d2 = d_frag.put::<UTF8String, _>("Finished my part\nLine two".to_owned());
    d_frag += entity! { ExclusiveId::force_ref(&decl2) @
        archive_attrs::author: worker,
        metadata::created_at: utc_point(2026, 12, 22, 12, 0, 0),
        metadata::tag: TAG_DESPAWN,
        spawn_attrs::report: report_d2,
    };
    fx.commit_spawn(d_frag);

    // Seed 4 runs covering rich metadata and distinct end states.
    let mut run_ids = Vec::new();
    for i in 0..4u8 {
        let mut r_frag = Fragment::empty();
        let started = utc_point(2026, 12, 22, 13 + i, 5, i * 10);
        let run_core = entity! { _ @
            metadata::tag: KIND_RUN,
            spawn_attrs::of: zooid_id,
            metadata::started_at: started,
        };
        let run_id = run_core.root().unwrap();
        r_frag += run_core;
        let unit = r_frag.put::<UTF8String, _>(format!("spawn-alpha-worker-{i}"));
        let workdir = r_frag.put::<UTF8String, _>("/srv/work/alpha".to_owned());
        let effort = r_frag.put::<UTF8String, _>("high".to_owned());
        let prompt = r_frag.put::<UTF8String, _>(format!("prompt-{i}"));
        let provider_name = match i {
            0 => "claude",
            1 => "agy",
            2 => "mistral",
            _ => "codex",
        };
        let provider = r_frag.put::<UTF8String, _>(provider_name.to_owned());
        let report_h = r_frag.put::<UTF8String, _>(format!("Report line A for run {i}\nLine B"));
        let locator = r_frag.put::<UTF8String, _>(format!("session/sess-{i}"));
        let finished = utc_point(2026, 12, 22, 13 + i, 25, 0);
        r_frag += entity! { ExclusiveId::force_ref(&run_id) @
            spawn_attrs::unit: unit,
            spawn_attrs::workdir: workdir,
            spawn_attrs::effort: effort,
            spawn_attrs::brief: brief_handle,
            spawn_attrs::provider: provider,
            spawn_attrs::persona: worker,
            archive_attrs::author: spawner,
            spawn_attrs::prompt: prompt,
            spawn_attrs::realises: decl1,
            source_projection::source_locator: locator,
            imagine_attrs::input_tokens: 1000 + u64::from(i) * 500,
            spawn_attrs::cached_input_tokens: 400_u64,
            imagine_attrs::output_tokens: 250_u64,
            spawn_attrs::cost_usd: 0.1234_f64,
        };
        match i {
            0 => {
                // Hosted claude exhausted context with archived predecessor.
                let acct = r_frag.put::<UTF8String, _>("acct-hash-0".to_owned());
                let outcome = r_frag.put::<UTF8String, _>("archived cleanly".to_owned());
                r_frag += entity! { ExclusiveId::force_ref(&run_id) @
                    metadata::finished_at: finished,
                    metadata::tag: TAG_RESIDENT_RUN,
                    metadata::tag: TAG_LIMIT_ENDED_RUN,
                    spawn_attrs::exit_code: 0_u64,
                    quota_attrs::account: acct,
                    spawn_attrs::archive_end: 4096_u64,
                    spawn_attrs::archive_imported: 4096_u64,
                    spawn_attrs::archive_outcome: outcome,
                    spawn_attrs::report: report_h,
                };
            }
            1 => {
                // Agy stopped_unexited with hook_ended_turn + task_unfinished + compacted.
                let res = r_frag.put::<UTF8String, _>("success".to_owned());
                r_frag += entity! { ExclusiveId::force_ref(&run_id) @
                    metadata::finished_at: finished,
                    metadata::tag: TAG_STOPPED_UNEXITED_RUN,
                    metadata::tag: TAG_HOOK_ENDED_TURN_RUN,
                    metadata::tag: TAG_TASK_UNFINISHED_RUN,
                    metadata::tag: TAG_COMPACTED_RUN,
                    metadata::tag: TAG_PARENT_STOPPED_RUN,
                    spawn_attrs::exit_code: 143_u64,
                    spawn_attrs::result: res,
                    spawn_attrs::report: report_h,
                };
            }
            2 => {
                // Mistral timeout run with Vibe archive_end + context_full.
                let res = r_frag.put::<UTF8String, _>("timeout".to_owned());
                let sizing = r_frag.put::<UTF8String, _>("240k chars".to_owned());
                r_frag += entity! { ExclusiveId::force_ref(&run_id) @
                    metadata::finished_at: finished,
                    metadata::tag: TAG_CONTEXT_FULL_RUN,
                    spawn_attrs::exit_code: 124_u64,
                    spawn_attrs::result: res,
                    spawn_attrs::archive_end: 8192_u64,
                    spawn_attrs::archive_withheld: 12_u64,
                    spawn_attrs::cover_sizing: sizing,
                    spawn_attrs::context_window: 262_144_u64,
                    spawn_attrs::first_call_input_tokens: 180_000_u64,
                    spawn_attrs::report: report_h,
                };
            }
            _ => {
                // Still running (not ended yet) with wake handle and model label.
                let wake = r_frag.put::<UTF8String, _>("wake-text".to_owned());
                let model = r_frag.put::<UTF8String, _>("gpt-5.4".to_owned());
                r_frag += entity! { ExclusiveId::force_ref(&run_id) @
                    spawn_attrs::wake: wake,
                    spawn_attrs::model: model,
                    spawn_attrs::report: report_h,
                };
            }
        }
        fx.commit_spawn(r_frag);
        run_ids.push(run_id);
    }

    // Seed 4 occurrences (started+ended, superseded, started+unsettled, pending) -> latest 3 shown.
    for i in 0..4u8 {
        let mut o_frag = Fragment::empty();
        let slot = o_frag.put::<UTF8String, _>(format!("2026-12-22/slot-{i}"));
        let occ_core = entity! { _ @
            metadata::tag: KIND_OCCURRENCE,
            spawn_attrs::zooid: zooid_id,
            spawn_attrs::slot: slot,
        };
        let occ_id = occ_core.root().unwrap();
        o_frag += occ_core;
        let wd = if i == 3 {
            Some(o_frag.put::<UTF8String, _>("/tmp/slot-3".to_owned()))
        } else {
            None
        };
        o_frag += entity! { ExclusiveId::force_ref(&occ_id) @
            metadata::created_at: utc_point(2026, 12, 22, 18, i * 10, 0),
            spawn_attrs::under: decl1,
            spawn_attrs::host?: (i == 3).then_some(host_key(0x22)),
            spawn_attrs::workdir?: wd,
        };
        if i == 0 {
            o_frag += entity! { ExclusiveId::force_ref(&run_ids[0]) @ spawn_attrs::occurrence: occ_id };
        } else if i == 2 {
            o_frag += entity! { ExclusiveId::force_ref(&run_ids[3]) @ spawn_attrs::occurrence: occ_id };
        }
        fx.commit_spawn(o_frag);
    }

    // Seed 4 past requests with outcomes (exercises latest-3 request slicing + all outcomes).
    for i in 0..4u8 {
        let mut q_frag = Fragment::empty();
        let prov = q_frag.put::<UTF8String, _>("claude".to_owned());
        let eff = q_frag.put::<UTF8String, _>("medium".to_owned());
        let hlabel = q_frag.put::<UTF8String, _>("stars".to_owned());
        let handoff = q_frag.put::<UTF8String, _>(format!("handoff-{i}"));
        let req_core = entity! { _ @
            metadata::tag: KIND_REQUEST,
            spawn_attrs::zooid: zooid_id,
            spawn_attrs::host: host_key(0x33 + i),
            metadata::created_at: utc_point(2026, 12, 20, 9 + i, 0, 0),
        };
        let req_id = req_core.root().unwrap();
        q_frag += req_core;
        q_frag += entity! { ExclusiveId::force_ref(&req_id) @
            spawn_attrs::host_label: hlabel,
            spawn_attrs::provider: prov,
            spawn_attrs::effort: eff,
            spawn_attrs::handoff: handoff,
            spawn_attrs::cover_percent: 60.0_f64,
            archive_attrs::author: spawner,
        };
        if i > 0 {
            let kind = match i {
                1 => OUTCOME_ACCEPTED,
                2 => OUTCOME_RUNNING,
                _ => OUTCOME_REFUSED,
            };
            let out_core = entity! { _ @
                metadata::tag: KIND_OUTCOME,
                spawn_attrs::request: req_id,
                spawn_attrs::outcome: kind,
            };
            let out_id = out_core.root().unwrap();
            q_frag += out_core;
            let why = q_frag.put::<UTF8String, _>(format!("outcome reason {i}"));
            q_frag += entity! { ExclusiveId::force_ref(&out_id) @
                metadata::created_at: utc_point(2026, 12, 20, 9 + i, 1, 0),
                spawn_attrs::outcome_run: run_ids[0],
                spawn_attrs::reason: why,
            };
        } else {
            let out_core = entity! { _ @
                metadata::tag: KIND_OUTCOME,
                spawn_attrs::request: req_id,
                spawn_attrs::outcome: OUTCOME_TERMINAL,
            };
            q_frag += out_core;
        }
        fx.commit_spawn(q_frag);
    }

    // Seed a second spawn with a name conflict AND a third spawn whose brief blob is absent.
    let (conflict_id, _) = fx.seed_spawn("beta-a", "Beta conflicting names brief", None);
    {
        let mut c_frag = Fragment::empty();
        let alias_name = c_frag.put::<UTF8String, _>("beta-b".to_owned());
        c_frag += entity! { ExclusiveId::force_ref(&conflict_id) @ spawn_attrs::name: alias_name };
        fx.commit_spawn(c_frag);
    }
    {
        // Spawn whose brief handle points to an unstored blob (tests OP_TRY_GET_BLOB non-poisoning).
        let ghost_brief = faculties::spawn::text_handle("never stored brief bytes");
        let mut g_frag = Fragment::empty();
        let g_name = g_frag.put::<UTF8String, _>("gamma-missing-blob".to_owned());
        let g_core = entity! { _ @
            metadata::tag: KIND_SPAWN,
            spawn_attrs::brief: ghost_brief,
        };
        let g_id = g_core.root().unwrap();
        g_frag += g_core;
        g_frag += entity! { ExclusiveId::force_ref(&g_id) @ spawn_attrs::name: g_name };
        fx.commit_spawn(g_frag);
    }

    // Verify exact byte-for-byte parity across every read mode!
    fx.assert_read_parity("zooid_list", SYM_LIST, &json!({}));
    fx.assert_read_parity("zooid_show", SYM_SHOW, &json!({"name": "alpha-worker"}));
    fx.assert_read_parity(
        "zooid_show",
        SYM_SHOW,
        &json!({"name": "alpha-worker", "brief": true}),
    );
    fx.assert_read_parity(
        "zooid_show",
        SYM_SHOW,
        &json!({"name": "alpha-worker", "all": true}),
    );
    fx.assert_read_parity(
        "zooid_show",
        SYM_SHOW,
        &json!({"name": "alpha-worker", "run": format!("{:x}", run_ids[0]), "brief": true}),
    );
    fx.assert_read_parity("zooid_show", SYM_SHOW, &json!({"name": "beta-a"}));
    fx.assert_read_parity(
        "zooid_show",
        SYM_SHOW,
        &json!({"name": "gamma-missing-blob", "brief": true}),
    );

    // Verify error parity on invalid show flags / missing run.
    fx.assert_read_parity(
        "zooid_show",
        SYM_SHOW,
        &json!({"name": "alpha-worker", "all": true, "run": format!("{:x}", run_ids[0])}),
    );
    fx.assert_read_parity(
        "zooid_show",
        SYM_SHOW,
        &json!({"name": "alpha-worker", "run": "not-hex"}),
    );
    fx.assert_read_parity(
        "zooid_show",
        SYM_SHOW,
        &json!({"name": "alpha-worker", "run": format!("{:x}", genid().id)}),
    );
}

#[test]
fn zooid_brief_and_despawn_write_parity_forks_idempotency_and_authorization() {
    let fx = ZooidFixture::new();
    let spawner = fx.add_person("Spawner");
    let worker = fx.add_person("Worker");
    let bystander = fx.add_person("Bystander");
    let retired_person = fx.add_person("RetiredOne");
    fx.relations.retire("RetiredOne").unwrap();

    // Create a persona with an AGREED forked lifecycle head (both heads active/retired=false)
    // to confirm active_persona accepts agreed forks just like hosted `Relations::person_state`.
    let agreed_fork = fx.add_person("AgreedFork");
    {
        let mut l_frag = Fragment::empty();
        let l1 = entity! { _ @
            metadata::tag: KIND_PERSON_LIFECYCLE,
            lifecycle::of: agreed_fork,
            lifecycle::retired: false,
            metadata::created_at: utc_point(2026, 12, 22, 1, 0, 0),
        };
        let l2 = entity! { _ @
            metadata::tag: KIND_PERSON_LIFECYCLE,
            lifecycle::of: agreed_fork,
            lifecycle::retired: false,
            metadata::created_at: utc_point(2026, 12, 22, 2, 0, 0),
        };
        l_frag += l1;
        l_frag += l2;
        fx.storage
            .with_authored(|writer, _| {
                writer.commit(fx.relations_source, l_frag)?;
                writer.ensure_downstream(fx.relations_source)?;
                Ok(())
            })
            .unwrap();
    }

    let (zooid_id, _) = fx.seed_spawn("delta-zooid", "Original delta brief", None);

    // Seed a placement declaration by `spawner` (and NO runs yet!) so `placed_by` is exercised.
    {
        let mut p_frag = Fragment::empty();
        let d_core = entity! { _ @
            metadata::tag: KIND_DECLARATION,
            spawn_attrs::zooid: zooid_id,
            spawn_attrs::host: host_key(0x55),
            metadata::tag: faculties::schemas::spawn::TAG_SCOPED,
            spawn_attrs::may_read: fx.spawn_source.handle(),
        };
        let d_id = d_core.root().unwrap();
        p_frag += d_core;
        p_frag += entity! { ExclusiveId::force_ref(&d_id) @
            archive_attrs::author: spawner,
            metadata::created_at: utc_point(2026, 12, 22, 8, 0, 0),
        };
        fx.commit_spawn(p_frag);
    }

    // 1. zooid_brief refusals: empty brief, unknown persona, retired persona.
    assert!(fx
        .call_guest(
            SYM_BRIEF,
            true,
            &json!({"name": "delta-zooid", "brief": "   ", "persona": "Spawner"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_BRIEF,
            true,
            &json!({"name": "delta-zooid", "brief": "New brief", "persona": "Nobody"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_BRIEF,
            true,
            &json!({"name": "delta-zooid", "brief": "New brief", "persona": "RetiredOne"})
        )
        .is_err());
    let _ = retired_person;

    // 2. zooid_brief with active persona + agreed forked lifecycle persona.
    let b1 = fx
        .call_guest(
            SYM_BRIEF,
            true,
            &json!({
                "name": "delta-zooid",
                "brief": "Updated delta brief v2",
                "persona": "AgreedFork",
                "why": "sharper scope"
            }),
        )
        .unwrap();
    assert!(b1.text.contains("delta-zooid's brief is now blake3:"));
    assert!(b1.text.contains("its first"));
    fx.assert_read_parity(
        "zooid_show",
        SYM_SHOW,
        &json!({"name": "delta-zooid", "brief": true}),
    );

    // 3. Idempotent no-op rebrief writes ZERO new foundations!
    let before = fx.spawn_foundation_count();
    let noop = fx
        .call_guest(
            SYM_BRIEF,
            true,
            &json!({
                "name": "delta-zooid",
                "brief": "Updated delta brief v2",
                "persona": "Spawner"
            }),
        )
        .unwrap();
    assert!(noop.text.contains("already is delta-zooid's brief; nothing written"));
    assert_eq!(fx.spawn_foundation_count(), before);

    // 4. Forked brief revisions: seed two concurrent brief heads, check show parity, then join!
    {
        let mut f_frag = Fragment::empty();
        let bh_a = f_frag.put::<UTF8String, _>("Fork A brief".to_owned());
        let bh_b = f_frag.put::<UTF8String, _>("Fork B brief".to_owned());
        let ra_core = entity! { _ @
            metadata::tag: KIND_BRIEF,
            spawn_attrs::zooid: zooid_id,
            spawn_attrs::brief: bh_a,
        };
        let ra = ra_core.root().unwrap();
        f_frag += ra_core;
        f_frag += entity! { ExclusiveId::force_ref(&ra) @
            archive_attrs::author: spawner,
            metadata::created_at: utc_point(2026, 12, 22, 9, 0, 0),
        };
        let rb_core = entity! { _ @
            metadata::tag: KIND_BRIEF,
            spawn_attrs::zooid: zooid_id,
            spawn_attrs::brief: bh_b,
        };
        let rb = rb_core.root().unwrap();
        f_frag += rb_core;
        f_frag += entity! { ExclusiveId::force_ref(&rb) @
            archive_attrs::author: worker,
            metadata::created_at: utc_point(2026, 12, 22, 9, 30, 0),
        };
        fx.commit_spawn(f_frag);
    }
    fx.assert_read_parity(
        "zooid_show",
        SYM_SHOW,
        &json!({"name": "delta-zooid", "brief": true}),
    );
    // Even passing the winning brief ("Fork B brief") MUST write a join revision when >1 heads stand!
    let before_join = fx.spawn_foundation_count();
    let joined = fx
        .call_guest(
            SYM_BRIEF,
            true,
            &json!({
                "name": "delta-zooid",
                "brief": "Fork B brief",
                "persona": "Spawner"
            }),
        )
        .unwrap();
    assert!(joined.text.contains("following "));
    assert_eq!(fx.spawn_foundation_count(), before_join + 1);
    fx.assert_read_parity(
        "zooid_show",
        SYM_SHOW,
        &json!({"name": "delta-zooid", "brief": true}),
    );

    // 5. zooid_despawn authorization & parity:
    // 5a. Third-party `Bystander` passing a report is refused.
    let err = fx
        .call_guest(
            SYM_DESPAWN,
            true,
            &json!({
                "name": "delta-zooid",
                "persona": "Bystander",
                "report": "Not allowed"
            }),
        )
        .unwrap_err();
    assert!(err.to_string().contains("neither delta-zooid nor the spawner"));

    // 5b. Third-party `Bystander` with `why` records a plain rest (no TAG_DESPAWN).
    let rest = fx
        .call_guest(
            SYM_DESPAWN,
            true,
            &json!({
                "name": "delta-zooid",
                "persona": "Bystander",
                "why": "pausing while host upgrades"
            }),
        )
        .unwrap();
    assert!(rest.text.contains("put there by someone who is neither it nor its spawner"));
    fx.assert_read_parity("zooid_show", SYM_SHOW, &json!({"name": "delta-zooid"}));

    let after_rest = fx.call_hosted("zooid_show", &json!({"name":"delta-zooid"})).unwrap();
    assert!(after_rest.text.contains("workspace roots: 1 read, 0 write, 0 delegate"));

    // 5c. Repeat plain rest with no reason/report -> idempotent zero-commit no-op!
    let before_rest_noop = fx.spawn_foundation_count();
    let rest_noop = fx
        .call_guest(
            SYM_DESPAWN,
            true,
            &json!({"name": "delta-zooid", "persona": "Bystander"}),
        )
        .unwrap();
    assert!(rest_noop.text.contains("is already at rest"));
    assert_eq!(fx.spawn_foundation_count(), before_rest_noop);

    // 5d. `Spawner` (via earlier placement declaration, ZERO runs!) CAN despawn with a report!
    let despawned = fx
        .call_guest(
            SYM_DESPAWN,
            true,
            &json!({
                "name": "delta-zooid",
                "persona": "Spawner",
                "report": "All done before first run"
            }),
        )
        .unwrap();
    assert!(despawned.text.contains("delta-zooid despawned (declaration "));
    assert!(despawned.text.contains("with its report"));
    fx.assert_read_parity("zooid_show", SYM_SHOW, &json!({"name": "delta-zooid"}));

    // 5e. Repeat despawn with no report/why -> idempotent zero-commit no-op!
    let before_despawn_noop = fx.spawn_foundation_count();
    let despawn_noop = fx
        .call_guest(
            SYM_DESPAWN,
            true,
            &json!({"name": "delta-zooid", "persona": "Spawner"}),
        )
        .unwrap();
    assert!(despawn_noop.text.contains("has already despawned"));
    assert_eq!(fx.spawn_foundation_count(), before_despawn_noop);

    // 5f. Worker persona (recorded on a run) despawns cleanly without report ("no report").
    let (eps_id, _) = fx.seed_spawn("epsilon-zooid", "Epsilon brief", None);
    {
        let mut r_frag = Fragment::empty();
        let r_core = entity! { _ @
            metadata::tag: KIND_RUN,
            spawn_attrs::of: eps_id,
            metadata::started_at: utc_point(2026, 12, 22, 20, 0, 0),
        };
        let r_id = r_core.root().unwrap();
        r_frag += r_core;
        r_frag += entity! { ExclusiveId::force_ref(&r_id) @ spawn_attrs::persona: worker };
        fx.commit_spawn(r_frag);
    }
    let own_despawn = fx
        .call_guest(
            SYM_DESPAWN,
            true,
            &json!({"name": "epsilon-zooid", "persona": "Worker"}),
        )
        .unwrap();
    assert!(own_despawn.text.contains("epsilon-zooid despawned"));
    assert!(own_despawn.text.contains("no report"));
    fx.assert_read_parity("zooid_show", SYM_SHOW, &json!({"name": "epsilon-zooid"}));
    let _ = bystander;
}

#[test]
fn zooid_partial_cover_tolerance_strict_write_gating_and_read_only_pin() {
    let fx = ZooidFixture::new();
    let _spawner = fx.add_person("Fern");
    let _ = fx.seed_spawn("zeta-one", "First zeta brief", None);

    // Commit one unmaintained raw Spawn foundation so Spawn's Rank9 cover is partial.
    {
        let (mut extra, extra_id, _) = faculties::spawn::spawn_core("Unmaintained zeta brief").unwrap();
        let extra_name = extra.put::<UTF8String, _>("zeta-unmaintained".to_owned());
        extra += entity! { ExclusiveId::force_ref(&extra_id) @ spawn_attrs::name: extra_name };
        fx.raw_commit_spawn(extra);
    }

    // Tolerant reads succeed on the covered Rank9 foundation, omit the unmaintained foundation,
    // and emit unread-foundation notes naming it.
    let list_guest = fx.call_guest(SYM_LIST, false, &json!({})).unwrap();
    assert!(
        list_guest.text.contains("zeta-one") && !list_guest.text.contains("zeta-unmaintained"),
        "expected covered zeta-one without unmaintained zeta-unmaintained, got:\n{}",
        list_guest.text
    );
    assert!(!list_guest.notes.is_empty());

    let show_guest = fx
        .call_guest(SYM_SHOW, false, &json!({"name": "zeta-one"}))
        .unwrap();
    assert!(show_guest.text.contains("spawn: zeta-one"));
    assert!(!show_guest.notes.is_empty());

    // Strict `zooid_brief` and `zooid_despawn` refuse while Spawn's cover is incomplete.
    // (Must run BEFORE calling `call_hosted`, because hosted `observe_scope_read` maintains Rank9!)
    assert!(fx
        .call_guest(
            SYM_BRIEF,
            true,
            &json!({"name": "zeta-one", "brief": "Blocked by partial spawn", "persona": "Fern"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_DESPAWN,
            true,
            &json!({"name": "zeta-one", "persona": "Fern", "why": "blocked"})
        )
        .is_err());

    // Calling hosted `zooid_show` maintains Rank9; guest `show` already matched its text byte-for-byte.
    let show_hosted = fx
        .call_hosted("zooid_show", &json!({"name": "zeta-one"}))
        .unwrap();
    assert_eq!(show_guest.text, show_hosted.text);

    // Maintain Spawn so Spawn is complete again, then make Relations partial!
    fx.storage
        .with_authored(|writer, _| {
            writer.ensure_downstream(fx.spawn_source)?;
            Ok(())
        })
        .unwrap();
    {
        let mut extra_rel = Fragment::empty();
        let note = extra_rel.put::<UTF8String, _>("unmaintained-rel-marker".to_owned());
        extra_rel += entity! { _ @ metadata::name: note };
        fx.raw_commit_relations(extra_rel);
    }
    // Strict `zooid_brief` and `zooid_despawn` refuse while Relations' cover is incomplete.
    assert!(fx
        .call_guest(
            SYM_BRIEF,
            true,
            &json!({"name": "zeta-one", "brief": "Blocked by partial relations", "persona": "Fern"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_DESPAWN,
            true,
            &json!({"name": "zeta-one", "persona": "Fern", "why": "blocked"})
        )
        .is_err());

    // Maintain Relations so both collections are complete again.
    fx.storage
        .with_authored(|writer, _| {
            writer.ensure_downstream(fx.relations_source)?;
            Ok(())
        })
        .unwrap();

    // Read-only pin enforcement: writable=false rejects both write tools.
    assert!(fx
        .call_guest(
            SYM_BRIEF,
            false,
            &json!({"name": "zeta-one", "brief": "Denied", "persona": "Fern"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_DESPAWN,
            false,
            &json!({"name": "zeta-one", "persona": "Fern"})
        )
        .is_err());

    // Unknown argument and missing-role refusals.
    assert!(fx
        .call_guest(SYM_LIST, false, &json!({"extra": 1}))
        .is_err());
    assert!(fx
        .call_guest(SYM_SHOW, false, &json!({"name": "zeta-one", "bogus": true}))
        .is_err());
    assert!(fx
        .call_guest_roles(SYM_LIST, BTreeSet::new(), BTreeSet::new(), &json!({}))
        .is_err());
    // Write tools missing RELATIONS role refuse cleanly.
    assert!(fx
        .call_guest_roles(
            SYM_BRIEF,
            BTreeSet::from([SPAWN]),
            BTreeSet::from([SPAWN]),
            &json!({"name": "zeta-one", "brief": "No rel", "persona": "Fern"}),
        )
        .is_err());
}

#[test]
fn zooid_guest_compiles_via_default_rust_dep_kit_and_runs() {
    let mut fx = ZooidFixture::new();
    let _fern = fx.add_person("Fern");
    let _ = fx.seed_spawn("kit-zooid", "Kit compiled zooid brief", None);

    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("zooid-kit");
    let rust_tc = RustToolchain::discover().expect("discover rustc toolchain");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let zooid_src_dir = guests_dir.join("zooid/src");
    let schemas_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
    let lib_src = std::fs::read_to_string(zooid_src_dir.join("lib.rs"))
        .unwrap()
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/spawn.rs"]"#,
            r#"#[path = "spawn_schema.rs"]"#,
        )
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/relations.rs"]"#,
            r#"#[path = "relations_schema.rs"]"#,
        )
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/blockdag.rs"]"#,
            r#"#[path = "blockdag_schema.rs"]"#,
        )
        .replace(
            r#"#[path = "../../../../faculties/src/schemas/quota.rs"]"#,
            r#"#[path = "quota_schema.rs"]"#,
        );
    let spawn_schema_src = std::fs::read_to_string(schemas_dir.join("spawn.rs")).unwrap();
    let relations_schema_src = std::fs::read_to_string(schemas_dir.join("relations.rs")).unwrap();
    let blockdag_schema_src = std::fs::read_to_string(schemas_dir.join("blockdag.rs")).unwrap();
    let quota_schema_src = std::fs::read_to_string(schemas_dir.join("quota.rs")).unwrap();

    let (h_lib, h_spawn, h_rel, h_bd, h_quota) = fx
        .storage
        .with_store(|store, _, _| {
            let h_lib: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            let h_spawn: Inline<Handle<UTF8String>> = store
                .put(spawn_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_rel: Inline<Handle<UTF8String>> = store
                .put(relations_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_bd: Inline<Handle<UTF8String>> = store
                .put(blockdag_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            let h_quota: Inline<Handle<UTF8String>> = store
                .put(quota_schema_src.clone())
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok((h_lib, h_spawn, h_rel, h_bd, h_quota))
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
                path: "spawn_schema.rs",
                blob_handle: h_spawn,
            },
            RustSourceFile {
                path: "relations_schema.rs",
                blob_handle: h_rel,
            },
            RustSourceFile {
                path: "blockdag_schema.rs",
                blob_handle: h_bd,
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
            ("spawn_schema.rs", spawn_schema_src),
            ("relations_schema.rs", relations_schema_src),
            ("blockdag_schema.rs", blockdag_schema_src),
            ("quota_schema.rs", quota_schema_src),
        ],
        scratch.path(),
    )
    .expect("compile zooid guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    fx.assert_read_parity("zooid_list", SYM_LIST, &json!({}));
    fx.assert_read_parity("zooid_show", SYM_SHOW, &json!({"name": "kit-zooid", "brief": true}));
    let briefed = fx
        .call_guest(
            SYM_BRIEF,
            true,
            &json!({"name": "kit-zooid", "brief": "Updated via kit", "persona": "Fern"}),
        )
        .unwrap();
    assert!(briefed.text.contains("kit-zooid's brief is now"));
    let rested = fx
        .call_guest(
            SYM_DESPAWN,
            true,
            &json!({"name": "kit-zooid", "persona": "Fern", "why": "kit test done"}),
        )
        .unwrap();
    assert!(rested.text.contains("kit-zooid is at rest"));
    fx.assert_read_parity("zooid_show", SYM_SHOW, &json!({"name": "kit-zooid", "brief": true}));
}
