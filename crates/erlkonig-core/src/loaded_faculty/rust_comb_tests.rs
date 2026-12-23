//! Pure-pile Comb cursor lifecycle tools (`memory_consolidate_start`,
//! `memory_consolidate_stop`, `memory_replay_start`, `memory_replay_stop`,
//! `archive_replay_start`, `archive_replay_stop`) as a native Rust guest
//! (`guests/comb`), verified end-to-end against hosted `faculties::comb`,
//! `faculties::memory::mcp::Memory`, and `faculties::archive::mcp::Archive`:
//! - `COMB`-only role scoping (zero `MEMORY` or `ARCHIVE` route required),
//! - exact TAI timestamp & 1-ns inclusive-to-exclusive shift parity (incl.
//!   default `1970-01-01T00:00:00 TAI` on `memory_replay_start`),
//! - hosted `memory_consolidate` and `memory_replay` consuming guest-authored
//!   Comb cursors seamlessly,
//! - idempotent zero-write repeat no-ops on `archive_replay_start`/`stop`,
//! - multi-head fork reconciliation (superseding all live heads into a single
//!   `CursorResolution::Unique`),
//! - strict `OP_REQUIRE_COMPLETE` partial-cover refusal on all 6 tools,
//!   read-only pin enforcement, leap-year/grain/persona validation, and
//!   compilation via the default `RustDepKit`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, Result};
use faculties::archive::mcp as hosted_archive_mcp;
use faculties::comb::{self as comb_model, CursorDraft, CursorResolution};
use faculties::mcp::{Bytes, Faculty};
use faculties::memory::mcp as hosted_memory_mcp;
use faculties::out::{Out, Part};
use faculties::schemas::blockdag::DEFAULT_SCOPE_ID as ARCHIVE;
use faculties::schemas::memory::{
    DEFAULT_COMB_SCOPE_ID as COMB, DEFAULT_SCOPE_ID as MEMORY,
};
use faculties::storage::Storage;
use hifitime::{Duration, Epoch};
use serde_json::{json, Value};
use triblespace::core::capability::CapabilityResource;
use triblespace::core::collection::{private_policy, Collection, CollectionStoreExt};
use triblespace::core::repo::StorageFlush;
use triblespace::prelude::blobencodings::{SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
use triblespace::prelude::{genid, Fragment, Id, Inline, TryToInline};

use super::*;
use crate::faculty_artifact::{artifact_resource, FacultyExportSpec, LoadedFaculty};
use crate::rust_faculty::{
    build_input_resource as rust_build_input_resource, compile_verified_sources, RustBuildSpec,
    RustDepKit, RustSourceFile, RustToolchain, DEFAULT_RUST_GUEST_DIRECT_CRATES,
    DEFAULT_RUST_GUEST_PACKAGE,
};

const SYM_CONSOLIDATE_START: &str = "erlkonig_memory_consolidate_start";
const SYM_CONSOLIDATE_STOP: &str = "erlkonig_memory_consolidate_stop";
const SYM_MEM_REPLAY_START: &str = "erlkonig_memory_replay_start";
const SYM_MEM_REPLAY_STOP: &str = "erlkonig_memory_replay_stop";
const SYM_ARCH_REPLAY_START: &str = "erlkonig_archive_replay_start";
const SYM_ARCH_REPLAY_STOP: &str = "erlkonig_archive_replay_stop";

const ALL_SYMBOLS: [&str; 6] = [
    SYM_CONSOLIDATE_START,
    SYM_CONSOLIDATE_STOP,
    SYM_MEM_REPLAY_START,
    SYM_MEM_REPLAY_STOP,
    SYM_ARCH_REPLAY_START,
    SYM_ARCH_REPLAY_STOP,
];

/// Build the `erlkonig-comb-guest` cdylib once per test binary.
static COMB_IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let built = Command::new(env!("CARGO"))
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "erlkonig-comb-guest",
        ])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&guests)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "build erlkonig-comb-guest failed:\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let name = if cfg!(target_os = "macos") {
        "liberlkonig_comb_guest.dylib"
    } else {
        "liberlkonig_comb_guest.so"
    };
    std::fs::read(target.join("release").join(name)).unwrap()
});

#[derive(Debug, Eq, PartialEq)]
struct Rendered {
    text: String,
    notes: Vec<String>,
}

struct CombFixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    comb_source: Collection<SimpleArchive>,
    hosted_memory: hosted_memory_mcp::Memory,
    hosted_archive: hosted_archive_mcp::Archive,
    workspace_id: Id,
    guest: Arc<LoadedFaculty>,
}

impl CombFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir).unwrap();
        crate::init::prepare(&layout.bootstrap()).unwrap();
        let pile_path = layout.default_pile();
        let storage = Storage::shared_local(pile_path, Some(layout.default_key()));
        let (comb_source, memory_source, archive_source) = storage
            .with_store(|store, signer, _| {
                let p = private_policy(signer.verifying_key());
                let comb_source: Collection<SimpleArchive> = store
                    .collection("comb", p.clone())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let memory_source: Collection<SimpleArchive> = store
                    .collection("memory", p.clone())
                    .map_err(|e| anyhow!("{e:?}"))?;
                let archive_source: Collection<SimpleArchive> = store
                    .collection("archive", p)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok((comb_source, memory_source, archive_source))
            })
            .unwrap();

        let scoped = storage.with_collections(BTreeMap::from([
            (COMB, comb_source.into()),
            (MEMORY, memory_source.into()),
            (ARCHIVE, archive_source.into()),
        ]));
        let hosted_memory = hosted_memory_mcp::Memory::with_storage(scoped.clone());
        let hosted_archive = hosted_archive_mcp::Archive::with_storage(scoped.clone());
        let inputs = CapabilityResource::new([0xAF; 32]);
        let guest = LoadedFaculty::load_verified_bytes(
            inputs,
            artifact_resource(inputs, &COMB_IMAGE),
            &COMB_IMAGE,
        )
        .unwrap();

        Self {
            _dir: dir,
            storage: scoped,
            comb_source,
            hosted_memory,
            hosted_archive,
            workspace_id: genid().id,
            guest,
        }
    }

    fn commit_comb(&self, fragment: Fragment) {
        self.storage
            .with_authored(|writer, _| {
                writer.commit(self.comb_source, fragment)?;
                writer.ensure_downstream(self.comb_source)?;
                Ok(())
            })
            .unwrap();
    }

    fn raw_commit_comb(&self, fragment: Fragment) {
        self.storage
            .with_store(|store, signer, _| {
                store
                    .commit(self.comb_source, signer, fragment)
                    .map_err(|e| anyhow!("{e:?}"))?;
                store.flush().map_err(|e| anyhow!("{e:?}"))?;
                Ok(())
            })
            .unwrap();
    }

    fn comb_foundation_count(&self) -> usize {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot()?;
                Ok(self.comb_source.admitted(&snap)?.len())
            })
            .unwrap()
    }

    fn comb_resolution(&self, stream: &str, persona: &str) -> Option<CursorResolution> {
        self.storage
            .with_store(|store, _, _| {
                let snap = store.snapshot()?;
                let facts = faculties::storage::stored_facts_complete(&snap, self.comb_source)?;
                comb_model::resolution(&facts, stream, persona)
            })
            .unwrap()
    }

    fn call_guest(&self, symbol: &str, writable: bool, args: &Value) -> Result<Rendered> {
        // Deliberately expose ONLY COMB (never MEMORY or ARCHIVE) to prove single-role scoping.
        let comb_only = self
            .storage
            .clone()
            .with_collections(BTreeMap::from([(COMB, self.comb_source.into())]));
        let host = ScopedWorkspaceHost {
            workspace_id: self.workspace_id,
            allowed_roles: BTreeSet::from([COMB]),
            allowed_write_roles: if writable {
                BTreeSet::from([COMB])
            } else {
                BTreeSet::new()
            },
            scoped_storage: comb_only,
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

    fn call_hosted(&self, faculty: &dyn Faculty, tool: &str, args: &Value) -> Result<Rendered> {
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
}

fn tai_point(y: i32, m: u8, d: u8, hh: u8, mm: u8, ss: u8, shift_ns: i128) -> Inline<NsTAIInterval> {
    let ep = Epoch::maybe_from_gregorian_tai(y, m, d, hh, mm, ss, 0).unwrap()
        + Duration::from_total_nanoseconds(shift_ns);
    (ep, ep).try_to_inline().unwrap()
}

#[test]
fn comb_guest_all_6_tools_match_hosted_and_interoperate() {
    let fx = CombFixture::new();

    // 1. memory_consolidate_start / stop -> exact text, exact TAI point, hosted memory_consolidate interop.
    let cs = fx
        .call_guest(
            SYM_CONSOLIDATE_START,
            true,
            &json!({"persona": "sol", "timestamp": "2026-12-23T01:00:00"}),
        )
        .unwrap();
    assert_eq!(
        cs.text,
        "consolidation edge set to 2026-12-23T01:00:00 (persona sol)\n"
    );
    let res = fx.comb_resolution("consolidate-edge", "sol").unwrap();
    let st = res.settled_state().unwrap();
    assert_eq!(st.position, Some(tai_point(2026, 12, 23, 1, 0, 0, 0)));
    assert_eq!(st.grain, None);

    // Hosted memory_consolidate consumes the guest-set edge and creates the chunk cleanly.
    let cons = fx
        .call_hosted(
            &fx.hosted_memory,
            "memory_consolidate",
            &json!({
                "persona": "sol",
                "until": "2026-12-23T02:00:00",
                "summary": "first consolidated hour"
            }),
        )
        .unwrap();
    assert!(cons.text.contains("edge → 2026-12-23T02:00:00"), "{}", cons.text);

    let cstop = fx
        .call_guest(SYM_CONSOLIDATE_STOP, true, &json!({"persona": "sol"}))
        .unwrap();
    assert_eq!(cstop.text, "consolidation stopped (persona sol)\n");
    let res = fx.comb_resolution("consolidate-edge", "sol").unwrap();
    assert_eq!(res.settled_state().unwrap().position, None);

    // 2. memory_replay_start (explicit from + default 1970-01-01) / stop -> hosted memory_replay interop.
    let mrs = fx
        .call_guest(
            SYM_MEM_REPLAY_START,
            true,
            &json!({"persona": "sol", "grain": "2h", "from": "2026-12-23T01:00:00"}),
        )
        .unwrap();
    assert_eq!(
        mrs.text,
        "memory replay started at grain 2h (persona sol)\n"
    );
    let res = fx.comb_resolution("memory-replay", "sol").unwrap();
    assert_eq!(
        res.settled_state().unwrap().position,
        Some(tai_point(2026, 12, 23, 1, 0, 0, -1))
    );

    let replay_out = fx
        .call_hosted(
            &fx.hosted_memory,
            "memory_replay",
            &json!({"persona": "sol", "count": 5}),
        )
        .unwrap();
    assert!(
        replay_out.text.contains("first consolidated hour"),
        "{}",
        replay_out.text
    );

    // Default `from` omitted -> 1970-01-01T00:00:00 TAI - 1ns.
    let mrs_def = fx
        .call_guest(
            SYM_MEM_REPLAY_START,
            true,
            &json!({"persona": "sol", "grain": "1d"}),
        )
        .unwrap();
    assert_eq!(
        mrs_def.text,
        "memory replay started at grain 1d (persona sol)\n"
    );
    let res_def = fx.comb_resolution("memory-replay", "sol").unwrap();
    assert_eq!(
        res_def.settled_state().unwrap().position,
        Some(tai_point(1970, 1, 1, 0, 0, 0, -1))
    );

    let mrstop = fx
        .call_guest(SYM_MEM_REPLAY_STOP, true, &json!({"persona": "sol"}))
        .unwrap();
    assert_eq!(mrstop.text, "memory replay stopped (persona sol)\n");
    assert!(fx
        .call_hosted(
            &fx.hosted_memory,
            "memory_replay",
            &json!({"persona": "sol", "count": 5}),
        )
        .is_err());

    // 3. archive_replay_start / stop -> exact hosted text + idempotent zero-write repeats.
    let ars = fx
        .call_guest(
            SYM_ARCH_REPLAY_START,
            true,
            &json!({"persona": "sol", "from": "2024-02-29T12:30:45"}),
        )
        .unwrap();
    assert_eq!(ars.text, "replay started at 2024-02-29T12:30:45 (persona sol)\n");
    let res_a = fx.comb_resolution("archive-replay", "sol").unwrap();
    assert_eq!(
        res_a.settled_state().unwrap().position,
        Some(tai_point(2024, 2, 29, 12, 30, 45, -1))
    );

    // Exact repeat is a genuine zero-write no-op (matching hosted plan_cursor_update).
    let fnd_before = fx.comb_foundation_count();
    let ars_again = fx
        .call_guest(
            SYM_ARCH_REPLAY_START,
            true,
            &json!({"persona": "sol", "from": "2024-02-29T12:30:45"}),
        )
        .unwrap();
    assert_eq!(ars_again.text, ars.text);
    assert_eq!(fx.comb_foundation_count(), fnd_before);

    // Hosted archive_replay_start on a fresh persona matches text byte-for-byte.
    let ars_hosted = fx
        .call_hosted(
            &fx.hosted_archive,
            "archive_replay_start",
            &json!({"persona": "other", "from": "2024-02-29T12:30:45"}),
        )
        .unwrap();
    assert_eq!(
        ars_hosted.text,
        "replay started at 2024-02-29T12:30:45 (persona other)\n"
    );

    let arstop = fx
        .call_guest(SYM_ARCH_REPLAY_STOP, true, &json!({"persona": "sol"}))
        .unwrap();
    assert_eq!(arstop.text, "replay stopped (persona sol)\n");
    let fnd_after_stop = fx.comb_foundation_count();
    let arstop_again = fx
        .call_guest(SYM_ARCH_REPLAY_STOP, true, &json!({"persona": "sol"}))
        .unwrap();
    assert_eq!(arstop_again.text, arstop.text);
    assert_eq!(fx.comb_foundation_count(), fnd_after_stop);

    // 4. Fork reconciliation: two concurrent heads -> guest supersedes both into Unique!
    let (fork1, _) = comb_model::cursor_fragment(CursorDraft {
        stream: "archive-replay".to_owned(),
        persona: "forked-p".to_owned(),
        position: Some(tai_point(2026, 1, 1, 0, 0, 0, 0)),
        anchor: None,
        grain: None,
        predecessors: BTreeSet::new(),
        observed_at: BTreeSet::new(),
    })
    .unwrap();
    let (fork2, _) = comb_model::cursor_fragment(CursorDraft {
        stream: "archive-replay".to_owned(),
        persona: "forked-p".to_owned(),
        position: Some(tai_point(2026, 1, 2, 0, 0, 0, 0)),
        anchor: None,
        grain: None,
        predecessors: BTreeSet::new(),
        observed_at: BTreeSet::new(),
    })
    .unwrap();
    fx.commit_comb(fork1);
    fx.commit_comb(fork2);
    assert!(matches!(
        fx.comb_resolution("archive-replay", "forked-p"),
        Some(CursorResolution::Forked(_))
    ));
    fx.call_guest(
        SYM_ARCH_REPLAY_START,
        true,
        &json!({"persona": "forked-p", "from": "2026-01-03T00:00:00"}),
    )
    .unwrap();
    assert!(matches!(
        fx.comb_resolution("archive-replay", "forked-p"),
        Some(CursorResolution::Unique(_))
    ));
}

#[test]
fn comb_guest_partial_cover_strict_refusal_read_only_and_arg_guards() {
    let fx = CombFixture::new();

    // Validation refusals (non-leap Feb 29, bad grain, blank/whitespace persona, extra arg).
    assert!(fx
        .call_guest(
            SYM_CONSOLIDATE_START,
            true,
            &json!({"persona": "sol", "timestamp": "2026-02-29T00:00:00"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_MEM_REPLAY_START,
            true,
            &json!({"persona": "sol", "grain": "0h"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_MEM_REPLAY_START,
            true,
            &json!({"persona": "sol", "grain": "5x"})
        )
        .is_err());
    assert!(fx
        .call_guest(SYM_CONSOLIDATE_STOP, true, &json!({"persona": " sol "}))
        .is_err());
    assert!(fx
        .call_guest(SYM_ARCH_REPLAY_STOP, true, &json!({"persona": "   "}))
        .is_err());
    assert!(fx
        .call_guest(SYM_MEM_REPLAY_STOP, true, &json!({"persona": "sol", "extra": 1}))
        .is_err());

    // Read-only pin refuses writes.
    assert!(fx
        .call_guest(
            SYM_CONSOLIDATE_START,
            false,
            &json!({"persona": "sol", "timestamp": "2026-12-23T01:00:00"})
        )
        .is_err());
    assert!(fx
        .call_guest(
            SYM_ARCH_REPLAY_START,
            false,
            &json!({"persona": "sol", "from": "2026-12-23T01:00:00"})
        )
        .is_err());

    // Partial cover on COMB: raw commit without ensure_downstream -> ALL 6 tools refuse via OP_REQUIRE_COMPLETE!
    let (raw_frag, _) = comb_model::cursor_fragment(CursorDraft {
        stream: "consolidate-edge".to_owned(),
        persona: "other".to_owned(),
        position: Some(tai_point(2026, 6, 1, 0, 0, 0, 0)),
        anchor: None,
        grain: None,
        predecessors: BTreeSet::new(),
        observed_at: BTreeSet::new(),
    })
    .unwrap();
    fx.raw_commit_comb(raw_frag);

    for (sym, args) in [
        (
            SYM_CONSOLIDATE_START,
            json!({"persona": "sol", "timestamp": "2026-12-23T01:00:00"}),
        ),
        (SYM_CONSOLIDATE_STOP, json!({"persona": "sol"})),
        (
            SYM_MEM_REPLAY_START,
            json!({"persona": "sol", "grain": "1h"}),
        ),
        (SYM_MEM_REPLAY_STOP, json!({"persona": "sol"})),
        (
            SYM_ARCH_REPLAY_START,
            json!({"persona": "sol", "from": "2026-12-23T01:00:00"}),
        ),
        (SYM_ARCH_REPLAY_STOP, json!({"persona": "sol"})),
    ] {
        assert!(
            fx.call_guest(sym, true, &args).is_err(),
            "{sym} must fail closed on partial COMB cover"
        );
    }
}

#[test]
fn comb_guest_compiles_with_default_rust_dep_kit_and_runs() {
    let mut fx = CombFixture::new();
    let rust_tc = RustToolchain::discover().expect("discover rustc toolchain");
    let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from)
        .join("comb-kit");
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        &target_dir,
    )
    .expect("build default erlkonig-guest RustDepKit");

    let lib_src = std::fs::read_to_string(guests_dir.join("comb/src/lib.rs")).unwrap();
    let h_lib = fx
        .storage
        .with_store(|store, _, _| {
            let h: Inline<Handle<UTF8String>> =
                store.put(lib_src.clone()).map_err(|e| anyhow!("{e:?}"))?;
            store.flush().map_err(|e| anyhow!("{e:?}"))?;
            Ok(h)
        })
        .unwrap();

    let spec = RustBuildSpec {
        crate_root: "lib.rs",
        files: vec![RustSourceFile {
            path: "lib.rs",
            blob_handle: h_lib,
        }],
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
        &[("lib.rs", lib_src)],
        scratch.path(),
    )
    .expect("compile comb guest via default erlkonig-guest RustDepKit");

    fx.guest =
        LoadedFaculty::load_verified_bytes(inputs, compiled.artifact_resource, &compiled.bytes)
            .unwrap();

    // Exercise all 6 tools on the kit-compiled guest.
    assert_eq!(
        fx.call_guest(
            SYM_CONSOLIDATE_START,
            true,
            &json!({"persona": "kit", "timestamp": "2026-12-23T03:00:00"})
        )
        .unwrap()
        .text,
        "consolidation edge set to 2026-12-23T03:00:00 (persona kit)\n"
    );
    assert_eq!(
        fx.call_guest(SYM_CONSOLIDATE_STOP, true, &json!({"persona": "kit"}))
            .unwrap()
            .text,
        "consolidation stopped (persona kit)\n"
    );
    assert_eq!(
        fx.call_guest(
            SYM_MEM_REPLAY_START,
            true,
            &json!({"persona": "kit", "grain": "30m"})
        )
        .unwrap()
        .text,
        "memory replay started at grain 30m (persona kit)\n"
    );
    assert_eq!(
        fx.call_guest(SYM_MEM_REPLAY_STOP, true, &json!({"persona": "kit"}))
            .unwrap()
            .text,
        "memory replay stopped (persona kit)\n"
    );
    assert_eq!(
        fx.call_guest(
            SYM_ARCH_REPLAY_START,
            true,
            &json!({"persona": "kit", "from": "2026-12-23T03:00:00"})
        )
        .unwrap()
        .text,
        "replay started at 2026-12-23T03:00:00 (persona kit)\n"
    );
    assert_eq!(
        fx.call_guest(SYM_ARCH_REPLAY_STOP, true, &json!({"persona": "kit"}))
            .unwrap()
            .text,
        "replay stopped (persona kit)\n"
    );
}
