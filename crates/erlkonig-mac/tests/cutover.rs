#![cfg(target_os = "macos")]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, anyhow};
use erlkonig_core::{
    config_projection::{Manifest, ManifestCollection, MintSpec},
    init,
    node_keys::NodeWriter,
    node_schema as attrs,
    node_store::{NodeSettings, NodeStore},
    paths::Layout,
    workspace::selected_sync_roots,
};
use faculties::schemas::config::config;
use faculties::storage::{NodeId, SharedPile};
use triblespace::core::blob::{Blob, IntoBlob};
use triblespace::core::capability::capability_action;
use triblespace::core::capability::policy::resource_policy;
use triblespace::core::collection::records as descriptor_attrs;
use triblespace::core::collection::selection::{self, Selection};
use triblespace::core::collection::successor::quorum_binding;
use triblespace::core::collection::{
    ACTION_READ, ACTION_WRITE, Collection, CollectionHandle, CollectionStoreExt, descriptor,
};
use triblespace::core::metadata::{self, MetaDescribe};
use triblespace::core::repo::pile::{Pile, PileFile, PileSnapshot};
use triblespace::core::repo::{BlobStoreGet, SnapshotSource, StorageClose, StorageFlush};
use triblespace::core::signing::{SCHEME_ML_DSA_44, SigningPublicKey};
use triblespace::core::signing_key_file::{self, switch};
use triblespace::prelude::*;

const COMPASS: Id = faculties::schemas::compass::DEFAULT_SCOPE_ID;
const MESSAGE: Id = faculties::schemas::message::DEFAULT_SCOPE_ID;
const FILES: Id = faculties::schemas::files::DEFAULT_SCOPE_ID;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("erlkonig-mac-{prefix}-{}-{n}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn hex_h(h: CollectionHandle) -> String {
    format!("blake3:{}", hex::encode(h.raw))
}

fn open_ro_snapshot(
    pile_path: &Path,
    legacy_pub: ed25519_dalek::VerifyingKey,
    typed_pub: &Blob<SigningPublicKey>,
) -> Result<PileSnapshot> {
    let inner = PileFile::open_read_only(pile_path)
        .map_err(|e| anyhow!("open_read_only {}: {e:?}", pile_path.display()))?;
    let mut pile = Pile::with_switched_hosts(inner, legacy_pub, typed_pub.get_handle());
    let snap = pile
        .snapshot()
        .map_err(|e| anyhow!("snapshot {}: {e:?}", pile_path.display()))?;
    pile.close()
        .map_err(|e| anyhow!("close ro {}: {e:?}", pile_path.display()))?;
    Ok(snap)
}

fn successor_handle_for(
    snapshot: &PileSnapshot,
    legacy: CollectionHandle,
    typed_pub: &Blob<SigningPublicKey>,
) -> Result<CollectionHandle> {
    let facts: TribleSet = snapshot
        .get(legacy)
        .map_err(|e| anyhow!("get descriptor {}: {e:?}", hex_h(legacy)))?;
    let root = descriptor::entity(&facts).map_err(|e| anyhow!("{e:?}"))?;
    let name_handle = descriptor::name(&facts)
        .map_err(|e| anyhow!("{e:?}"))?
        .context("missing descriptor name")?;
    let name: View<str> = snapshot
        .get(name_handle)
        .map_err(|e| anyhow!("get name: {e:?}"))?;
    let tags: BTreeSet<Id> =
        find!(tag: Id, pattern!(&facts, [{ root @ metadata::tag: ?tag }])).collect();
    let role = find!(r: Id, pattern!(&facts, [{ root @ attrs::collection_role: ?r }])).next();
    let simple = <blobencodings::SimpleArchive as MetaDescribe>::describe();
    let bind = |def: Fragment| {
        quorum_binding(def, [typed_pub.clone()], 1).map_err(|e| anyhow!("quorum_binding: {e}"))
    };
    let bindings = bind(entity! { capability_action: ACTION_READ })?
        + bind(entity! { capability_action: ACTION_WRITE })?;
    let fragment = entity! {
        metadata::tag*: tags,
        descriptor_attrs::collection_name: name.to_string(),
        attrs::collection_role?: role,
        resource_policy*: bindings,
        descriptor_attrs::collection_representation*: simple,
    };
    Ok(IntoBlob::<blobencodings::SimpleArchive>::to_blob(fragment.facts().clone()).get_handle())
}

fn run_mac_bin(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_erlkonig-mac"))
        .args(args)
        .env("HOME", home)
        .env_remove("PILE")
        .env_remove("PERSONA")
        .env_remove("CODEX_PERSONA")
        .output()
        .expect("spawn erlkonig-mac")
}

#[test]
fn mac_executable_dispatches_cutover_help_error_refusal_and_projection() -> Result<()> {
    let scratch = TempDir::new("cutover")?;
    let scratch_home = scratch.path().join("home");
    let custody_dir = scratch_home.join(".local/share/triblespace/custody");
    let data_dir = scratch.path().join("data");
    std::fs::create_dir_all(&custody_dir)?;
    std::fs::create_dir_all(&data_dir)?;

    // 1. Help exits 0 with usage on stdout and empty stderr.
    let help = run_mac_bin(&scratch_home, &["cutover", "--help"]);
    assert_eq!(
        help.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&help.stderr)
    );
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    assert!(help_stdout.contains("project-config"), "{help_stdout}");
    assert!(
        help.stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&help.stderr)
    );

    // 2. Hard argument error exits 1 with diagnostic on stderr.
    let bogus = run_mac_bin(&scratch_home, &["cutover", "bogus"]);
    assert_eq!(bogus.status.code(), Some(1));
    let bogus_stderr = String::from_utf8_lossy(&bogus.stderr);
    assert!(
        bogus_stderr.contains("Erlkonig transport:")
            && bogus_stderr.contains("unknown cutover command"),
        "{bogus_stderr}"
    );

    // 3. Seed an isolated scratch node under scratch_home (never touching the real HOME).
    let layout = Layout::new(data_dir.clone())
        .with_node(custody_dir.join("self.pile"), custody_dir.join("self.key"));
    assert!(layout.default_pile().starts_with(scratch.path()));
    assert!(layout.default_key().starts_with(scratch.path()));

    let legacy = init::prepare(&layout.bootstrap()).map_err(|e| anyhow!("init::prepare: {e}"))?;
    let legacy_pub = legacy.verifying_key();
    {
        let mut node = NodeStore::open(&layout.default_pile(), legacy.clone())?;
        let view = node.config()?;
        node.put_settings(
            &view,
            &NodeSettings {
                mcp_port: 0,
                sync_enabled: true,
                maintenance_enabled: true,
            },
        )?;
        node.close()?;
    }

    let (leg_sel, leg_unset, leg_unsel) = {
        let inner = PileFile::open(&layout.default_pile()).map_err(|e| anyhow!("open: {e:?}"))?;
        let mut pile = SharedPile::new(Pile::with_host(inner, Some(legacy_pub)));
        let snap_init = pile.snapshot().map_err(|e| anyhow!("snap: {e:?}"))?;
        let leg_cfg = Collection::<blobencodings::SimpleArchive>::open(
            &snap_init,
            faculties::config::handle(legacy_pub),
        )
        .map_err(|e| anyhow!("open leg_cfg: {e:?}"))?;
        let writer = NodeWriter::Legacy(legacy.clone());
        let leg_sel = writer
            .private_collection(&mut pile, "mac cutover selected")?
            .handle();
        let leg_unset = writer
            .private_collection(&mut pile, "mac cutover unset")?
            .handle();
        let leg_unsel = writer
            .private_collection(&mut pile, "mac cutover unselected")?
            .handle();

        let mut routes = Fragment::empty();
        for (role, root) in [(COMPASS, leg_sel), (MESSAGE, leg_unset), (FILES, leg_unsel)] {
            routes += entity! { config::anchor: role, config::selects: root };
        }
        let ws_rev = entity! {
            metadata::tag: attrs::WORKSPACE,
            config::anchor: genid().id,
            attrs::enrolled: true,
            metadata::name: "rehearsal",
            attrs::workspace_route*: routes,
        };
        pile.commit(leg_cfg, &legacy, ws_rev)
            .map_err(|e| anyhow!("commit ws: {e:?}"))?;
        selection::write_sync_selection(&mut pile, leg_cfg, &legacy, leg_sel, true)
            .map_err(|e| anyhow!("select: {e:?}"))?;
        selection::write_sync_selection(&mut pile, leg_cfg, &legacy, leg_unsel, false)
            .map_err(|e| anyhow!("unselect: {e:?}"))?;
        pile.flush().map_err(|e| anyhow!("flush: {e:?}"))?;
        pile.close().map_err(|e| anyhow!("close: {e:?}"))?;
        (leg_sel, leg_unset, leg_unsel)
    };

    // Real State-5 key switch in custody_dir.
    let next_path = custody_dir.join(switch::NEXT_NAME);
    let next_signer = signing_key_file::init_typed(&next_path, SCHEME_ML_DSA_44)
        .map_err(|e| anyhow!("init_typed: {e:?}"))?;
    let next_pub = next_signer.public_key();
    let next_handle = next_pub.get_handle();
    let legacy_pub_hex = hex::encode(legacy_pub.to_bytes());
    let next_handle_hex = hex::encode(next_handle.raw);
    let switch_manifest_text = format!(
        "{}\ncoordinator sol\nhost mac-test dir {} old-ed25519 {} new-handle {}\n",
        switch::MANIFEST_VERSION_LINE,
        custody_dir.display(),
        legacy_pub_hex,
        next_handle_hex,
    );
    let switch_manifest = switch::Manifest::parse(switch_manifest_text.as_bytes(), "mac-test")
        .map_err(|e| anyhow!("parse switch manifest: {e:?}"))?;
    switch::init(&custody_dir, &switch_manifest).map_err(|e| anyhow!("switch::init: {e:?}"))?;
    switch::intend(&custody_dir, &switch_manifest, &switch::Intent::Forward)
        .map_err(|e| anyhow!("switch::intend: {e:?}"))?;
    let state =
        switch::run(&custody_dir, &switch_manifest).map_err(|e| anyhow!("switch::run: {e:?}"))?;
    assert_eq!(state, switch::State::Five);

    let snap_sw = open_ro_snapshot(&layout.default_pile(), legacy_pub, &next_pub)?;
    let succ_sel = successor_handle_for(&snap_sw, leg_sel, &next_pub)?;
    let succ_unset = successor_handle_for(&snap_sw, leg_unset, &next_pub)?;
    let succ_unsel = successor_handle_for(&snap_sw, leg_unsel, &next_pub)?;

    // 4. Refusal path (Ok(false)): omit leg_sel from manifest so projection hits stop conditions.
    let refusal_manifest = Manifest {
        host: Some("mac-test".into()),
        legacy_public: legacy_pub_hex.clone(),
        typed_handle: next_handle_hex.clone(),
        collections: vec![
            ManifestCollection {
                legacy: hex_h(leg_unset),
                successor: hex_h(succ_unset),
                mint: Some(MintSpec {
                    roots: vec!["self".into()],
                    threshold: 1,
                }),
                adopt: true,
            },
            ManifestCollection {
                legacy: hex_h(leg_unsel),
                successor: hex_h(succ_unsel),
                mint: Some(MintSpec {
                    roots: vec!["self".into()],
                    threshold: 1,
                }),
                adopt: true,
            },
        ],
        expected_selections: vec![],
        consumers: vec![],
    };
    let refusal_manifest_path = scratch.path().join("refusal-manifest.json");
    std::fs::write(
        &refusal_manifest_path,
        serde_json::to_string_pretty(&refusal_manifest)?,
    )?;
    let pile_before_refusal = std::fs::read(layout.default_pile())?;
    let refusal = run_mac_bin(
        &scratch_home,
        &[
            "cutover",
            "project-config",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--manifest",
            refusal_manifest_path.to_str().unwrap(),
            "--mint",
            "--apply",
        ],
    );
    let refusal_stdout = String::from_utf8_lossy(&refusal.stdout);
    let refusal_stderr = String::from_utf8_lossy(&refusal.stderr);
    assert_eq!(
        refusal.status.code(),
        Some(1),
        "stdout={refusal_stdout}\nstderr={refusal_stderr}"
    );
    assert!(refusal_stdout.contains("STOP (2):"), "{refusal_stdout}");
    assert!(
        refusal_stdout.contains("nothing was written: resolve every stop condition first"),
        "{refusal_stdout}"
    );
    assert!(
        refusal_stderr.is_empty(),
        "Ok(false) refusal must exit 1 without extra transport error stderr: {refusal_stderr}"
    );
    assert_eq!(
        std::fs::read(layout.default_pile())?,
        pile_before_refusal,
        "refusal wrote bytes to self.pile"
    );

    // 5. Complete scratch projection: dry-run (0 bytes), apply #1, idempotent apply #2 (0 bytes).
    let manifest = Manifest {
        host: Some("mac-test".into()),
        legacy_public: legacy_pub_hex,
        typed_handle: next_handle_hex,
        collections: vec![
            ManifestCollection {
                legacy: hex_h(leg_sel),
                successor: hex_h(succ_sel),
                mint: Some(MintSpec {
                    roots: vec!["self".into()],
                    threshold: 1,
                }),
                adopt: true,
            },
            ManifestCollection {
                legacy: hex_h(leg_unset),
                successor: hex_h(succ_unset),
                mint: Some(MintSpec {
                    roots: vec!["self".into()],
                    threshold: 1,
                }),
                adopt: true,
            },
            ManifestCollection {
                legacy: hex_h(leg_unsel),
                successor: hex_h(succ_unsel),
                mint: Some(MintSpec {
                    roots: vec!["self".into()],
                    threshold: 1,
                }),
                adopt: true,
            },
        ],
        expected_selections: vec![hex_h(succ_sel)],
        consumers: vec![],
    };
    let manifest_path = scratch.path().join("manifest.json");
    std::fs::write(&manifest_path, serde_json::to_string_pretty(&manifest)?)?;

    let dry = run_mac_bin(
        &scratch_home,
        &[
            "cutover",
            "project-config",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--mint",
        ],
    );
    let dry_stdout = String::from_utf8_lossy(&dry.stdout);
    assert_eq!(
        dry.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(dry.stderr.is_empty());
    assert!(
        dry_stdout.contains("dry run: nothing was written"),
        "{dry_stdout}"
    );
    assert_eq!(std::fs::read(layout.default_pile())?, pile_before_refusal);

    let apply1 = run_mac_bin(
        &scratch_home,
        &[
            "cutover",
            "project-config",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--mint",
            "--apply",
        ],
    );
    let apply1_stdout = String::from_utf8_lossy(&apply1.stdout);
    assert_eq!(
        apply1.status.code(),
        Some(0),
        "stdout={apply1_stdout}\nstderr={}",
        String::from_utf8_lossy(&apply1.stderr)
    );
    assert!(apply1.stderr.is_empty());
    assert!(
        apply1_stdout.contains("verified: a cold re-read plans nothing new"),
        "{apply1_stdout}"
    );
    let pile_after_apply1 = std::fs::read(layout.default_pile())?;
    assert!(pile_after_apply1.len() > pile_before_refusal.len());

    let apply2 = run_mac_bin(
        &scratch_home,
        &[
            "cutover",
            "project-config",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--mint",
            "--apply",
        ],
    );
    assert_eq!(
        apply2.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&apply2.stderr)
    );
    assert!(apply2.stderr.is_empty());
    assert_eq!(
        std::fs::read(layout.default_pile())?,
        pile_after_apply1,
        "second apply appended bytes"
    );

    // Verify projected keyed selections directly from the reopened scratch pile.
    let snap_post = open_ro_snapshot(&layout.default_pile(), legacy_pub, &next_pub)?;
    let node_id = NodeId::Keyed {
        public: next_pub.clone(),
        place: Some(legacy_pub),
    };
    let keyed_facts = erlkonig_core::node_keys::config_facts(&node_id, &snap_post)?;
    assert_eq!(
        selection::sync_selection(&keyed_facts, succ_sel),
        Selection::Selected
    );
    assert_eq!(
        selection::sync_selection(&keyed_facts, succ_unset),
        Selection::Unset
    );
    assert_eq!(
        selection::sync_selection(&keyed_facts, succ_unsel),
        Selection::Unselected
    );
    assert_eq!(selected_sync_roots(&snap_post, node_id)?, vec![succ_sel]);
    Ok(())
}
