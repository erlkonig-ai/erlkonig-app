//! Single-machine self-update, atomic swap, crash recovery, and automatic
//! rollback for the Erlkonig executable and desktop bundle.
//!
//! Design (goal `c74076e7`, JP 15 Dec 2026):
//! - A second short-lived invocation (`erlkonig update apply|recover|verify|status|sign`)
//!   performs handover with zero external scripts, terminals, network, or peers.
//! - Cryptographic verification (ML-DSA-44 / Ed25519 via `triblespace::core::signing`),
//!   target triple check, canonical BLAKE3 artifact-tree digest check, rollback-schema
//!   compatibility check, and rejected-digest loop suppression all run BEFORE draining
//!   the running owner.
//! - File and bundle replacement uses an atomic kernel exchange (`renameat2` with
//!   `RENAME_EXCHANGE` on Linux; `renamex_np` with `RENAME_SWAP` on macOS) so the
//!   installed path is never absent and the previous healthy artifact stays intact
//!   for immediate rollback.
//! - Any startup failure, crash, timeout, or workspace/identity mismatch rolls back
//!   automatically, restores and verifies the previous owner, and records the failed
//!   digest in `rejected-updates.toml` so the bad version is never retried in a loop.

use std::collections::BTreeMap;
use std::ffi::{CString, OsString};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use hifitime::Epoch;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use triblespace::core::blob::{Blob, Bytes, TryFromBlob};
use triblespace::core::signing::{PublicKey, Signer, SigningPublicKey, verify};

use crate::HOST_TARGET;
use crate::paths::{self, Layout};
use crate::transport::client::Client;

/// Current canonical update manifest format version.
pub const MANIFEST_FORMAT_VERSION: u32 = 1;

/// Current rollback-compatible on-disk data schema version.
/// Increment only when an upgrade writes data that the previous release cannot read.
pub const CURRENT_ROLLBACK_SCHEMA: u32 = 1;

const SIGNING_DOMAIN: &[u8] = b"erlkonig-update-v1\0";
const PENDING_HANDOVER_FILE: &str = "pending-handover.toml";
const REJECTED_UPDATES_FILE: &str = "rejected-updates.toml";
const DEFERRED_UPDATES_FILE: &str = "deferred-updates.toml";
const LAST_UPDATE_FILE: &str = "last-update.toml";
const STAGED_SUBDIR: &str = "staged";
const STAGING_TMP_PREFIX: &str = "staging-tmp-";

fn unique_staging_tmp_dir(state_dir: &Path) -> Result<PathBuf> {
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(|e| anyhow!("generate staging nonce: {e}"))?;
    Ok(state_dir.join(format!(
        "{STAGING_TMP_PREFIX}{}-{}",
        std::process::id(),
        hex::encode(nonce)
    )))
}
const STAGED_MANIFEST_FILE: &str = "manifest.toml";
const STAGED_CANDIDATE_NAME: &str = "candidate";
const TRUSTED_KEYS_FILE: &str = "trusted-keys.txt";
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
pub const DEFAULT_MAX_ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;
const EXCHANGE_DIR: &str = "exchange";
const EXCHANGE_SLOT_NAME: &str = "previous";

/// Signed update manifest written beside a candidate binary or bundle.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub manifest_version: u32,
    pub version: String,
    pub target: String,
    /// Relative path to the executable inside a directory bundle, or empty for a single-file binary.
    pub entrypoint: String,
    pub artifact_blake3: String,
    pub compatible_rollback_schema: u32,
    /// Hex-encoded `triblespace::core::signing::SigningPublicKey` blob (16-byte scheme ID + key bytes).
    pub public_key: String,
    /// Hex-encoded raw signature over [`UpdateManifest::signing_payload`].
    pub signature: String,
}

impl UpdateManifest {
    /// Canonical domain-separated bytes covered by `self.signature`.
    pub fn signing_payload(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(256);
        out.extend_from_slice(SIGNING_DOMAIN);
        out.extend_from_slice(&self.manifest_version.to_le_bytes());
        out.push(0);
        out.extend_from_slice(self.version.as_bytes());
        out.push(0);
        out.extend_from_slice(self.target.as_bytes());
        out.push(0);
        out.extend_from_slice(self.entrypoint.as_bytes());
        out.push(0);
        out.extend_from_slice(self.artifact_blake3.as_bytes());
        out.push(0);
        out.extend_from_slice(&self.compatible_rollback_schema.to_le_bytes());
        out
    }

    pub fn parse_toml(text: &str) -> Result<Self> {
        toml::from_str(text).context("parse update manifest TOML")
    }

    pub fn to_toml_string(&self) -> Result<String> {
        toml::to_string_pretty(self).context("encode update manifest TOML")
    }
}

/// Verified candidate metadata ready for handover.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedCandidate {
    pub version: String,
    pub target: String,
    pub entrypoint: String,
    pub artifact_blake3: String,
    pub compatible_rollback_schema: u32,
    pub signer_key_hex: String,
}

/// Snapshot of a healthy running Erlkonig owner used to confirm identity and
/// Observed configuration identity of a workspace across an update or rollback.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceSnapshot {
    pub label: String,
    /// Single-collection workspace destination root (e.g. `blake3:...`), when configured.
    pub destination: Option<String>,
    /// Sorted legacy `(role, root)` pairs; empty on single-collection workspaces.
    pub roles: Vec<(String, String)>,
}

/// workspace continuity across an update or rollback.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OwnerSnapshot {
    pub pid: u32,
    pub node_id: String,
    /// Map of `workspace_id -> WorkspaceSnapshot` (label, destination, sorted roles).
    pub workspaces: BTreeMap<String, WorkspaceSnapshot>,
    pub services_running: bool,
    /// Whether `runtime.zooid_placement_failed` was observed. Tracked separately from
    /// `services_running` so pre-existing invalid legacy declarations do not block updates,
    /// while a new regression (`!before && after`) fails verification and triggers rollback.
    pub placement_failed: bool,
}

/// Persistent record of a candidate that failed startup and must not be retried automatically.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RejectedUpdate {
    pub artifact_blake3: String,
    pub version: String,
    pub reason: String,
    pub recorded_at_tai: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RejectedUpdatesStore {
    #[serde(default)]
    pub rejected: Vec<RejectedUpdate>,
}

/// Persistent record of a verified candidate the user chose to defer.
/// Keyed by exact canonical BLAKE3 digest so deferring one version never hides a newer one.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DeferredUpdate {
    pub artifact_blake3: String,
    pub version: String,
    pub deferred_at_tai: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DeferredUpdatesStore {
    #[serde(default)]
    pub deferred: Vec<DeferredUpdate>,
}

/// A locally staged, signature-verified update candidate ready for user-confirmed install.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StagedCandidate {
    pub manifest_path: PathBuf,
    pub candidate_path: PathBuf,
    pub trusted_keys_hex: Vec<String>,
    pub verified: VerifiedCandidate,
}

/// Passive local self-update state inspected by the desktop app or CLI.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LocalUpdateState {
    None,
    PendingHandover(PendingHandover),
    Ready(StagedCandidate),
    Deferred {
        version: String,
        artifact_blake3: String,
    },
    Rejected {
        version: String,
        artifact_blake3: String,
        reason: String,
    },
}

/// Phase of an in-flight atomic handover, persisted to `<state_dir>/pending-handover.toml`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoverPhase {
    Staged,
    Swapped,
    Launching,
}

/// Crash-recovery journal for a single-machine handover.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PendingHandover {
    pub phase: HandoverPhase,
    pub installed_path: String,
    pub exchange_path: String,
    /// Relative entrypoint inside the *previous* installed artifact (used on rollback).
    #[serde(default)]
    pub old_entrypoint: String,
    /// Relative entrypoint inside the *new* candidate artifact.
    pub entrypoint: String,
    pub old_blake3: String,
    pub new_blake3: String,
    pub new_version: String,
    pub expected_node_id: String,
    pub rollback_compatible: bool,
    /// Preserve pre-existing `zooid_placement_failed` tolerance across interrupted recovery.
    #[serde(default)]
    pub allow_placement_failed: bool,
    pub started_at_tai: String,
}

/// Receipt recorded after a verified successful update.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LastUpdateReceipt {
    pub version: String,
    pub old_blake3: String,
    pub new_blake3: String,
    pub installed_path: String,
    pub previous_backup_path: String,
    pub node_id: String,
    pub completed_at_tai: String,
}

/// Configuration for [`apply_update`].
#[derive(Clone, Debug)]
pub struct ApplyOptions {
    pub installed_path: PathBuf,
    /// Relative entrypoint inside the currently installed artifact (used on rollback).
    pub old_entrypoint: String,
    pub candidate_path: PathBuf,
    pub manifest: UpdateManifest,
    pub trusted_keys: Vec<PublicKey>,
    pub state_dir: PathBuf,
    pub expected_target: String,
    pub current_rollback_schema: u32,
    pub allow_irreversible: bool,
    pub retry_rejected: bool,
    pub drain_timeout: Duration,
    pub startup_timeout: Duration,
    pub stability_hold: Duration,
    pub poll_interval: Duration,
}

/// Outcome returned by [`apply_update`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpdateOutcome {
    Updated {
        version: String,
        old_blake3: String,
        new_blake3: String,
        new_pid: u32,
        node_id: String,
    },
    RolledBack {
        version: String,
        rejected_blake3: String,
        reason: String,
        restored_pid: u32,
        node_id: String,
    },
}

/// Outcome returned by [`recover_handover`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RecoveryOutcome {
    NothingPending,
    RestoredPrevious {
        rejected_version: String,
        rejected_blake3: String,
        restored_pid: u32,
        node_id: String,
    },
    CleanedPreSwap {
        restored_pid: u32,
        node_id: String,
    },
}

/// Minimal seam controlling the local Erlkonig owner process during handover.
pub trait OwnerController {
    /// Inspect the currently running owner via local control transport.
    fn inspect_owner(&self) -> Result<OwnerSnapshot>;
    /// Cleanly drain the exact PID (never by process pattern) and wait until it exits.
    fn stop_owner(&self, pid: u32, timeout: Duration) -> Result<()>;
    /// Start the installed executable and return the spawned child PID.
    fn start_owner(&self, installed_entrypoint: &Path) -> Result<u32>;
    /// Non-blocking liveness check for a specific PID.
    fn is_pid_alive(&self, pid: u32) -> bool;
    /// Stop the managed owner if `pid` is still alive or the service manager has an
    /// active/restarting unit (e.g. systemd `auto-restart` after a candidate crash).
    fn stop_if_active(&self, pid: u32, timeout: Duration) -> Result<()> {
        if pid > 1 && self.is_pid_alive(pid) {
            self.stop_owner(pid, timeout)?;
        }
        Ok(())
    }
}

/// Parse a hex-encoded `SigningPublicKey` blob (16-byte scheme id + raw key bytes)
/// and validate it under `triblespace::core::signing`.
pub fn parse_public_key_hex(hex_str: &str) -> Result<PublicKey> {
    let raw = hex::decode(hex_str.trim()).context("decode hex signing public key")?;
    let blob: Blob<SigningPublicKey> = Blob::new(Bytes::from_source(raw));
    let key = PublicKey::try_from_blob(blob).map_err(|e| anyhow!("malformed public key: {e}"))?;
    key.validate()
        .map_err(|e| anyhow!("invalid signing public key: {e}"))?;
    Ok(key)
}

/// Encode a `SigningPublicKey` blob as lowercase hex.
pub fn encode_public_key_hex(blob: &Blob<SigningPublicKey>) -> String {
    hex::encode(blob.bytes.as_ref())
}

/// Deterministic canonical BLAKE3 digest of a single executable file or directory bundle.
/// Refuses symlinks escaping outside the root directory and non-regular special files.
pub fn hash_artifact_tree(root: &Path) -> Result<[u8; 32]> {
    let meta = fs::symlink_metadata(root)
        .with_context(|| format!("stat update artifact {}", root.display()))?;
    if meta.file_type().is_symlink() {
        bail!(
            "update artifact root {} must not be a symlink",
            root.display()
        );
    }
    let mut hasher = blake3::Hasher::new();
    if meta.is_file() {
        hash_regular_file(&mut hasher, b"", root, &meta)?;
        return Ok(*hasher.finalize().as_bytes());
    }
    if !meta.is_dir() {
        bail!(
            "update artifact {} must be a regular file or directory bundle",
            root.display()
        );
    }
    let mut entries = Vec::new();
    collect_tree_entries(root, Path::new(""), &mut entries)?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    hasher.update(b"DIR\0");
    for (rel, full, entry_meta) in entries {
        let rel_bytes = rel.as_os_str().as_bytes();
        let ft = entry_meta.file_type();
        if ft.is_dir() {
            hasher.update(b"D\0");
            hasher.update(rel_bytes);
            hasher.update(b"\0");
        } else if ft.is_file() {
            hash_regular_file(&mut hasher, rel_bytes, &full, &entry_meta)?;
        } else if ft.is_symlink() {
            let target = fs::read_link(&full)
                .with_context(|| format!("read symlink {}", full.display()))?;
            validate_internal_symlink(root, &rel, &target)?;
            hasher.update(b"L\0");
            hasher.update(rel_bytes);
            hasher.update(b"\0");
            hasher.update(target.as_os_str().as_bytes());
            hasher.update(b"\0");
        } else {
            bail!(
                "unsupported non-regular entry inside artifact bundle: {}",
                full.display()
            );
        }
    }
    Ok(*hasher.finalize().as_bytes())
}

fn hash_regular_file(
    hasher: &mut blake3::Hasher,
    rel_bytes: &[u8],
    path: &Path,
    meta: &fs::Metadata,
) -> Result<()> {
    hasher.update(b"F\0");
    hasher.update(rel_bytes);
    hasher.update(b"\0");
    let exec_bit: u8 = if (meta.permissions().mode() & 0o111) != 0 {
        1
    } else {
        0
    };
    hasher.update(&[exec_bit]);
    hasher.update(&meta.len().to_le_bytes());
    let mut file =
        File::open(path).with_context(|| format!("open artifact file {}", path.display()))?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("read artifact file {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(())
}

fn collect_tree_entries(
    root: &Path,
    rel: &Path,
    out: &mut Vec<(PathBuf, PathBuf, fs::Metadata)>,
) -> Result<()> {
    let dir_path = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let mut children = Vec::new();
    for entry in
        fs::read_dir(&dir_path).with_context(|| format!("read directory {}", dir_path.display()))?
    {
        let entry = entry?;
        children.push(entry.file_name());
    }
    children.sort();
    for name in children {
        let child_rel = rel.join(&name);
        let child_full = root.join(&child_rel);
        let meta = fs::symlink_metadata(&child_full)
            .with_context(|| format!("stat {}", child_full.display()))?;
        let is_dir = meta.file_type().is_dir();
        out.push((child_rel.clone(), child_full, meta));
        if is_dir {
            collect_tree_entries(root, &child_rel, out)?;
        }
    }
    Ok(())
}

fn validate_internal_symlink(root: &Path, rel: &Path, target: &Path) -> Result<()> {
    if target.is_absolute() {
        bail!(
            "refusing absolute symlink inside update bundle: {} -> {}",
            rel.display(),
            target.display()
        );
    }
    let parent = rel.parent().unwrap_or_else(|| Path::new(""));
    let mut depth: isize = 0;
    for comp in parent.components().chain(target.components()) {
        match comp {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    bail!(
                        "refusing symlink escaping update bundle {}: {} -> {}",
                        root.display(),
                        rel.display(),
                        target.display()
                    );
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!(
                    "refusing absolute symlink inside update bundle: {} -> {}",
                    rel.display(),
                    target.display()
                );
            }
        }
    }
    Ok(())
}

/// Resolve the executable entrypoint inside an installed file or directory bundle.
pub fn resolve_entrypoint(artifact_root: &Path, entrypoint: &str) -> Result<PathBuf> {
    if entrypoint.is_empty() {
        return Ok(artifact_root.to_path_buf());
    }
    let rel = Path::new(entrypoint);
    if rel.is_absolute()
        || rel
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
    {
        bail!("invalid relative update entrypoint: {entrypoint}");
    }
    Ok(artifact_root.join(rel))
}

fn reject_nul_bytes(field: &str, value: &str) -> Result<()> {
    if value.as_bytes().contains(&0) {
        bail!("update manifest field `{field}` must not contain NUL bytes");
    }
    Ok(())
}

/// Sign an update artifact file or bundle with a post-quantum ML-DSA-44 (or Ed25519) [`Signer`].
pub fn sign_artifact(
    artifact: &Path,
    version: &str,
    target: &str,
    entrypoint: &str,
    compatible_rollback_schema: u32,
    signer: &Signer,
) -> Result<UpdateManifest> {
    reject_nul_bytes("version", version)?;
    reject_nul_bytes("target", target)?;
    reject_nul_bytes("entrypoint", entrypoint)?;
    if version.trim().is_empty() {
        bail!("update version must not be empty");
    }
    if target.trim().is_empty() {
        bail!("update target must not be empty");
    }
    let entry_path = resolve_entrypoint(artifact, entrypoint)?;
    let entry_meta = fs::metadata(&entry_path)
        .with_context(|| format!("entrypoint {} missing", entry_path.display()))?;
    if !entry_meta.is_file() || (entry_meta.permissions().mode() & 0o111) == 0 {
        bail!(
            "entrypoint {} must be an executable regular file",
            entry_path.display()
        );
    }
    let digest = hash_artifact_tree(artifact)?;
    let pk_blob = signer.public_key();
    let mut manifest = UpdateManifest {
        manifest_version: MANIFEST_FORMAT_VERSION,
        version: version.to_owned(),
        target: target.to_owned(),
        entrypoint: entrypoint.to_owned(),
        artifact_blake3: hex::encode(digest),
        compatible_rollback_schema,
        public_key: encode_public_key_hex(&pk_blob),
        signature: String::new(),
    };
    let sig = signer
        .sign(&manifest.signing_payload())
        .map_err(|_| anyhow!("signing update manifest failed"))?;
    manifest.signature = hex::encode(sig.bytes.as_ref());
    Ok(manifest)
}

/// Verify an update candidate against trusted signing keys, target triple,
/// canonical BLAKE3 artifact tree, executable entrypoint, rollback-schema boundary,
/// and rejected-update history — strictly read-only, before draining any owner.
/// Verify a manifest's format, trusted publisher signature, target triple,
/// rollback schema, and rejected-update history before touching or downloading
/// any artifact bytes.
pub fn verify_manifest_pre_download(
    manifest: &UpdateManifest,
    trusted_keys: &[PublicKey],
    expected_target: &str,
    current_rollback_schema: u32,
    allow_irreversible: bool,
    rejected_store: Option<&RejectedUpdatesStore>,
    retry_rejected: bool,
) -> Result<()> {
    if manifest.manifest_version != MANIFEST_FORMAT_VERSION {
        bail!(
            "unsupported update manifest version {} (expected {})",
            manifest.manifest_version,
            MANIFEST_FORMAT_VERSION
        );
    }
    reject_nul_bytes("version", &manifest.version)?;
    reject_nul_bytes("target", &manifest.target)?;
    reject_nul_bytes("entrypoint", &manifest.entrypoint)?;
    reject_nul_bytes("artifact_blake3", &manifest.artifact_blake3)?;
    if trusted_keys.is_empty() {
        bail!("refusing update: no trusted publisher signing keys configured");
    }
    let manifest_key = parse_public_key_hex(&manifest.public_key)?;
    if !trusted_keys.iter().any(|k| k == &manifest_key) {
        bail!("refusing untrusted update: manifest signing key is not in trusted publisher keys");
    }
    let sig_bytes = hex::decode(manifest.signature.trim()).context("decode manifest signature")?;
    verify(&manifest_key, &manifest.signing_payload(), &sig_bytes)
        .map_err(|e| anyhow!("refusing update: invalid cryptographic signature ({e})"))?;

    if manifest.target != expected_target {
        bail!(
            "refusing update: candidate target '{}' does not match host target '{}'",
            manifest.target,
            expected_target
        );
    }
    if !allow_irreversible && manifest.compatible_rollback_schema != current_rollback_schema {
        bail!(
            "refusing update: candidate rollback schema {} is incompatible with current schema {} (pass --allow-irreversible only if automatic rollback is not required)",
            manifest.compatible_rollback_schema,
            current_rollback_schema
        );
    }
    if !retry_rejected
        && let Some(store) = rejected_store
        && let Some(prev) = store
            .rejected
            .iter()
            .find(|r| r.artifact_blake3.eq_ignore_ascii_case(&manifest.artifact_blake3))
    {
        bail!(
            "refusing previously failed update {} ({}): {} (recorded {}; pass --retry-rejected to override)",
            prev.version,
            &prev.artifact_blake3[..12.min(prev.artifact_blake3.len())],
            prev.reason,
            prev.recorded_at_tai
        );
    }
    Ok(())
}

pub fn verify_candidate(
    candidate: &Path,
    manifest: &UpdateManifest,
    trusted_keys: &[PublicKey],
    expected_target: &str,
    current_rollback_schema: u32,
    allow_irreversible: bool,
    rejected_store: Option<&RejectedUpdatesStore>,
    retry_rejected: bool,
) -> Result<VerifiedCandidate> {
    verify_manifest_pre_download(
        manifest,
        trusted_keys,
        expected_target,
        current_rollback_schema,
        allow_irreversible,
        rejected_store,
        retry_rejected,
    )?;
    let actual_blake3 = hex::encode(hash_artifact_tree(candidate)?);
    if actual_blake3 != manifest.artifact_blake3.to_ascii_lowercase() {
        bail!(
            "refusing tampered update: artifact BLAKE3 {} does not match signed manifest {}",
            actual_blake3,
            manifest.artifact_blake3
        );
    }
    let entry_path = resolve_entrypoint(candidate, &manifest.entrypoint)?;
    let entry_meta = fs::metadata(&entry_path)
        .with_context(|| format!("candidate entrypoint {} missing", entry_path.display()))?;
    if !entry_meta.is_file() || (entry_meta.permissions().mode() & 0o111) == 0 {
        bail!(
            "refusing update: candidate entrypoint {} is not executable",
            entry_path.display()
        );
    }
    Ok(VerifiedCandidate {
        version: manifest.version.clone(),
        target: manifest.target.clone(),
        entrypoint: manifest.entrypoint.clone(),
        artifact_blake3: actual_blake3,
        compatible_rollback_schema: manifest.compatible_rollback_schema,
        signer_key_hex: manifest.public_key.clone(),
    })
}

/// Recursively copy an executable file or directory bundle without following
/// symlinks outside the bundle.
pub fn copy_artifact_tree(src: &Path, dst: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(src)
        .with_context(|| format!("stat source artifact {}", src.display()))?;
    if meta.file_type().is_symlink() {
        bail!("source artifact root {} must not be a symlink", src.display());
    }
    if dst.exists() || fs::symlink_metadata(dst).is_ok() {
        remove_path_any(dst)?;
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create staging parent {}", parent.display()))?;
    }
    if meta.is_file() {
        fs::copy(src, dst)
            .with_context(|| format!("copy {} -> {}", src.display(), dst.display()))?;
        fs::set_permissions(dst, meta.permissions())?;
        return Ok(());
    }
    if !meta.is_dir() {
        bail!("unsupported artifact type at {}", src.display());
    }
    fs::create_dir_all(dst)?;
    fs::set_permissions(dst, meta.permissions())?;
    let mut entries = Vec::new();
    collect_tree_entries(src, Path::new(""), &mut entries)?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (rel, full, entry_meta) in entries {
        let target_dst = dst.join(&rel);
        let ft = entry_meta.file_type();
        if ft.is_dir() {
            fs::create_dir_all(&target_dst)?;
            fs::set_permissions(&target_dst, entry_meta.permissions())?;
        } else if ft.is_file() {
            if let Some(p) = target_dst.parent() {
                fs::create_dir_all(p)?;
            }
            fs::copy(&full, &target_dst)?;
            fs::set_permissions(&target_dst, entry_meta.permissions())?;
        } else if ft.is_symlink() {
            let link_target = fs::read_link(&full)?;
            validate_internal_symlink(src, &rel, &link_target)?;
            if let Some(p) = target_dst.parent() {
                fs::create_dir_all(p)?;
            }
            std::os::unix::fs::symlink(&link_target, &target_dst)?;
        } else {
            bail!("unsupported non-regular entry {}", full.display());
        }
    }
    Ok(())
}

fn remove_path_any(path: &Path) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if meta.file_type().is_dir() {
        fs::remove_dir_all(path).with_context(|| format!("remove directory {}", path.display()))?;
    } else {
        fs::remove_file(path).with_context(|| format!("remove file {}", path.display()))?;
    }
    Ok(())
}

/// Atomically exchange two files or two directory bundles on the same filesystem.
/// Neither path is ever absent during the swap.
pub fn atomic_exchange(a: &Path, b: &Path) -> Result<()> {
    let ma = fs::symlink_metadata(a).with_context(|| format!("stat {}", a.display()))?;
    let mb = fs::symlink_metadata(b).with_context(|| format!("stat {}", b.display()))?;
    if ma.dev() != mb.dev() {
        bail!(
            "cannot atomically exchange across different filesystems ({} dev={} vs {} dev={})",
            a.display(),
            ma.dev(),
            b.display(),
            mb.dev()
        );
    }
    let ca = CString::new(a.as_os_str().as_bytes()).context("nul byte in path a")?;
    let cb = CString::new(b.as_os_str().as_bytes()).context("nul byte in path b")?;

    #[cfg(target_os = "linux")]
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            ca.as_ptr(),
            libc::AT_FDCWD,
            cb.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };

    #[cfg(target_os = "macos")]
    let rc = {
        unsafe extern "C" {
            fn renamex_np(
                from: *const libc::c_char,
                to: *const libc::c_char,
                flags: libc::c_uint,
            ) -> libc::c_int;
        }
        const RENAME_SWAP: libc::c_uint = 2;
        unsafe { renamex_np(ca.as_ptr(), cb.as_ptr(), RENAME_SWAP) as libc::c_long }
    };

    if rc != 0 {
        let err = std::io::Error::last_os_error();
        bail!(
            "atomic exchange {} <-> {} failed: {err}",
            a.display(),
            b.display()
        );
    }
    sync_parent_dir(a);
    sync_parent_dir(b);
    Ok(())
}

fn sync_parent_dir(path: &Path) {
    if let Some(parent) = path.parent()
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    paths::ensure_private_dir(dir)
        .with_context(|| format!("ensure private directory {}", dir.display()))
}

fn write_atomic_toml<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let text = toml::to_string_pretty(value).context("serialize TOML state")?;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    {
        let mut f = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    sync_parent_dir(path);
    Ok(())
}

pub fn load_rejected_store(state_dir: &Path) -> Result<RejectedUpdatesStore> {
    let path = state_dir.join(REJECTED_UPDATES_FILE);
    if !path.exists() {
        return Ok(RejectedUpdatesStore::default());
    }
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

fn record_rejected_update(
    state_dir: &Path,
    artifact_blake3: &str,
    version: &str,
    reason: &str,
) -> Result<()> {
    let mut store = load_rejected_store(state_dir)?;
    store
        .rejected
        .retain(|entry| entry.artifact_blake3 != artifact_blake3);
    store.rejected.push(RejectedUpdate {
        artifact_blake3: artifact_blake3.to_owned(),
        version: version.to_owned(),
        reason: reason.to_owned(),
        recorded_at_tai: now_tai_string(),
    });
    write_atomic_toml(&state_dir.join(REJECTED_UPDATES_FILE), &store)
}

pub fn load_pending_handover(state_dir: &Path) -> Result<Option<PendingHandover>> {
    let path = state_dir.join(PENDING_HANDOVER_FILE);
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let parsed: PendingHandover =
        toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    Ok(Some(parsed))
}

pub fn load_last_update(state_dir: &Path) -> Result<Option<LastUpdateReceipt>> {
    let path = state_dir.join(LAST_UPDATE_FILE);
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let parsed: LastUpdateReceipt =
        toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    Ok(Some(parsed))
}

/// Canonical self-update state directory inside an Erlkonig `data_dir`.
pub fn default_state_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("self-update")
}

/// Directory holding a locally staged candidate (`manifest.toml` + `candidate`).
pub fn staged_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(STAGED_SUBDIR)
}

/// Path to the optional per-line hex trusted publisher keys file inside `state_dir`.
pub fn trusted_keys_path(state_dir: &Path) -> PathBuf {
    state_dir.join(TRUSTED_KEYS_FILE)
}

pub fn load_deferred_store(state_dir: &Path) -> Result<DeferredUpdatesStore> {
    let path = state_dir.join(DEFERRED_UPDATES_FILE);
    if !path.exists() {
        return Ok(DeferredUpdatesStore::default());
    }
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

pub fn defer_candidate(state_dir: &Path, artifact_blake3: &str, version: &str) -> Result<()> {
    paths::ensure_private_dir(state_dir)
        .with_context(|| format!("ensure private state_dir {}", state_dir.display()))?;
    let mut store = load_deferred_store(state_dir)?;
    store
        .deferred
        .retain(|entry| entry.artifact_blake3 != artifact_blake3);
    store.deferred.push(DeferredUpdate {
        artifact_blake3: artifact_blake3.to_owned(),
        version: version.to_owned(),
        deferred_at_tai: now_tai_string(),
    });
    write_atomic_toml(&state_dir.join(DEFERRED_UPDATES_FILE), &store)
}

pub fn clear_deferred(state_dir: &Path, artifact_blake3: Option<&str>) -> Result<()> {
    let path = state_dir.join(DEFERRED_UPDATES_FILE);
    if !path.exists() {
        return Ok(());
    }
    let mut store = load_deferred_store(state_dir)?;
    match artifact_blake3 {
        Some(hex) => store.deferred.retain(|entry| entry.artifact_blake3 != hex),
        None => store.deferred.clear(),
    }
    write_atomic_toml(&path, &store)
}

pub fn load_trusted_keys_file(path: &Path) -> Result<Vec<(String, PublicKey)>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut out = Vec::new();
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let pk = parse_public_key_hex(trimmed)?;
        out.push((trimmed.to_owned(), pk));
    }
    Ok(out)
}

/// Inspect `state_dir` passively without network I/O or mutating disk state.
/// Fails closed to [`LocalUpdateState::None`] when trusted keys are absent or
/// the staged candidate fails cryptographic, target, or schema verification.
pub fn inspect_local_update(state_dir: &Path, current_blake3: Option<&str>) -> LocalUpdateState {
    if !state_dir.exists() {
        return LocalUpdateState::None;
    }
    if let Ok(Some(pending)) = load_pending_handover(state_dir) {
        return LocalUpdateState::PendingHandover(pending);
    }
    let staged = staged_dir(state_dir);
    let manifest_path = staged.join(STAGED_MANIFEST_FILE);
    let candidate_path = staged.join(STAGED_CANDIDATE_NAME);
    if !manifest_path.exists() || !candidate_path.exists() {
        return LocalUpdateState::None;
    }
    let Ok(key_pairs) = load_trusted_keys_file(&trusted_keys_path(state_dir)) else {
        return LocalUpdateState::None;
    };
    if key_pairs.is_empty() {
        return LocalUpdateState::None;
    }
    let Ok(manifest_text) = fs::read_to_string(&manifest_path) else {
        return LocalUpdateState::None;
    };
    let Ok(manifest) = UpdateManifest::parse_toml(&manifest_text) else {
        return LocalUpdateState::None;
    };
    if current_blake3.is_some_and(|cur| cur.eq_ignore_ascii_case(&manifest.artifact_blake3)) {
        return LocalUpdateState::None;
    }
    if let Ok(Some(last)) = load_last_update(state_dir)
        && last
            .new_blake3
            .eq_ignore_ascii_case(&manifest.artifact_blake3)
    {
        return LocalUpdateState::None;
    }
    let trusted_keys: Vec<PublicKey> = key_pairs.iter().map(|(_, pk)| pk.clone()).collect();
    let trusted_keys_hex: Vec<String> = key_pairs.into_iter().map(|(h, _)| h).collect();
    let Ok(rejected) = load_rejected_store(state_dir) else {
        return LocalUpdateState::None;
    };
    // Verify the small manifest signature/target/schema BEFORE hashing the full
    // candidate tree, so rejected or deferred bundles never trigger repeated disk hashing.
    if verify_manifest_pre_download(
        &manifest,
        &trusted_keys,
        HOST_TARGET,
        CURRENT_ROLLBACK_SCHEMA,
        false,
        None,
        true,
    )
    .is_err()
    {
        return LocalUpdateState::None;
    }
    if let Some(rej) = rejected
        .rejected
        .iter()
        .find(|entry| entry.artifact_blake3.eq_ignore_ascii_case(&manifest.artifact_blake3))
    {
        return LocalUpdateState::Rejected {
            version: rej.version.clone(),
            artifact_blake3: rej.artifact_blake3.clone(),
            reason: rej.reason.clone(),
        };
    }
    if let Ok(deferred) = load_deferred_store(state_dir)
        && deferred
            .deferred
            .iter()
            .any(|entry| entry.artifact_blake3.eq_ignore_ascii_case(&manifest.artifact_blake3))
    {
        return LocalUpdateState::Deferred {
            version: manifest.version,
            artifact_blake3: manifest.artifact_blake3,
        };
    }
    let Ok(verified) = verify_candidate(
        &candidate_path,
        &manifest,
        &trusted_keys,
        HOST_TARGET,
        CURRENT_ROLLBACK_SCHEMA,
        false,
        Some(&rejected),
        false,
    ) else {
        return LocalUpdateState::None;
    };
    LocalUpdateState::Ready(StagedCandidate {
        manifest_path,
        candidate_path,
        trusted_keys_hex,
        verified,
    })
}

/// Detect the installed artifact root and relative entrypoint from the running executable.
/// For macOS `.app` bundles (`.../Erlkonig.app/Contents/MacOS/<bin>`), returns the `.app`
/// directory and `Contents/MacOS/<bin>`. For single executables/AppImages, returns `(exe, "")`.
pub fn detect_installed_target(executable: &Path) -> (PathBuf, String) {
    if let Some(bin_name) = executable.file_name().and_then(|n| n.to_str())
        && let Some(macos_dir) = executable.parent()
        && macos_dir.file_name().and_then(|n| n.to_str()) == Some("MacOS")
        && let Some(contents_dir) = macos_dir.parent()
        && contents_dir.file_name().and_then(|n| n.to_str()) == Some("Contents")
        && let Some(app_bundle) = contents_dir.parent()
        && app_bundle
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
    {
        return (
            app_bundle.to_path_buf(),
            format!("Contents/MacOS/{bin_name}"),
        );
    }
    (executable.to_path_buf(), String::new())
}

/// Build the exact `erlkonig update apply ...` argument vector for a verified staged candidate.
pub fn build_apply_args(
    state_dir: &Path,
    installed_path: &Path,
    old_entrypoint: &str,
    staged: &StagedCandidate,
    data_dir: &Path,
    mcp_url: &str,
    launch_args: &[String],
) -> Vec<String> {
    let mut args = vec![
        "update".to_owned(),
        "apply".to_owned(),
        "--installed".to_owned(),
        installed_path.to_string_lossy().into_owned(),
        "--old-entrypoint".to_owned(),
        old_entrypoint.to_owned(),
        "--artifact".to_owned(),
        staged.candidate_path.to_string_lossy().into_owned(),
        "--manifest".to_owned(),
        staged.manifest_path.to_string_lossy().into_owned(),
    ];
    for key_hex in &staged.trusted_keys_hex {
        args.push("--trust-key".to_owned());
        args.push(key_hex.clone());
    }
    args.extend([
        "--state-dir".to_owned(),
        state_dir.to_string_lossy().into_owned(),
        "--data-dir".to_owned(),
        data_dir.to_string_lossy().into_owned(),
        "--url".to_owned(),
        mcp_url.to_owned(),
        "--".to_owned(),
    ]);
    args.extend(launch_args.iter().cloned());
    args
}

/// Build the exact `erlkonig update recover ...` argument vector for an interrupted handover.
pub fn build_recover_args(
    state_dir: &Path,
    data_dir: &Path,
    mcp_url: &str,
    launch_args: &[String],
) -> Vec<String> {
    let mut args = vec![
        "update".to_owned(),
        "recover".to_owned(),
        "--state-dir".to_owned(),
        state_dir.to_string_lossy().into_owned(),
        "--data-dir".to_owned(),
        data_dir.to_string_lossy().into_owned(),
        "--url".to_owned(),
        mcp_url.to_owned(),
        "--".to_owned(),
    ];
    args.extend(launch_args.iter().cloned());
    args
}

/// Atomically publish a complete verified staging directory into `<state_dir>/staged`,
/// leaving zero half-written window where `manifest.toml` and `candidate` can disagree.
fn publish_staged_dir(staging_tmp: &Path, final_staged: &Path) -> Result<()> {
    if final_staged.exists() {
        atomic_exchange(staging_tmp, final_staged)?;
        let _ = fs::remove_dir_all(staging_tmp);
    } else {
        fs::rename(staging_tmp, final_staged).with_context(|| {
            format!(
                "rename {} -> {}",
                staging_tmp.display(),
                final_staged.display()
            )
        })?;
        sync_parent_dir(final_staged);
    }
    Ok(())
}

/// Verify and atomically stage a local signed update artifact (single executable or
/// directory bundle such as `.app`) into `<state_dir>/staged/{manifest.toml, candidate}`.
pub fn stage_local_candidate(
    state_dir: &Path,
    candidate_src: &Path,
    manifest: &UpdateManifest,
    trusted_keys: &[PublicKey],
    expected_target: &str,
    current_rollback_schema: u32,
    allow_irreversible: bool,
    retry_rejected: bool,
) -> Result<VerifiedCandidate> {
    paths::ensure_private_dir(state_dir)
        .with_context(|| format!("ensure private state_dir {}", state_dir.display()))?;
    let rejected = load_rejected_store(state_dir)?;
    let _pre = verify_candidate(
        candidate_src,
        manifest,
        trusted_keys,
        expected_target,
        current_rollback_schema,
        allow_irreversible,
        Some(&rejected),
        retry_rejected,
    )?;

    let tmp_dir = unique_staging_tmp_dir(state_dir)?;
    paths::ensure_private_dir(&tmp_dir)
        .with_context(|| format!("create private staging dir {}", tmp_dir.display()))?;

    let staged_result = (|| -> Result<VerifiedCandidate> {
        let tmp_candidate = tmp_dir.join(STAGED_CANDIDATE_NAME);
        copy_artifact_tree(candidate_src, &tmp_candidate)?;
        let verified = verify_candidate(
            &tmp_candidate,
            manifest,
            trusted_keys,
            expected_target,
            current_rollback_schema,
            allow_irreversible,
            Some(&rejected),
            retry_rejected,
        )?;
        let tmp_manifest = tmp_dir.join(STAGED_MANIFEST_FILE);
        write_atomic_toml(&tmp_manifest, manifest)?;
        publish_staged_dir(&tmp_dir, &staged_dir(state_dir))?;
        Ok(verified)
    })();

    if staged_result.is_err() {
        let _ = fs::remove_dir_all(&tmp_dir);
    }
    staged_result
}

/// Options for bounded, signature-first HTTPS download and atomic staging of a release.
#[derive(Clone, Debug)]
pub struct FetchStageOptions {
    pub state_dir: PathBuf,
    pub manifest_url: String,
    pub artifact_url: String,
    pub trusted_keys: Vec<PublicKey>,
    pub expected_target: String,
    pub current_rollback_schema: u32,
    pub current_blake3: Option<String>,
    pub allow_irreversible: bool,
    pub retry_rejected: bool,
    pub max_artifact_bytes: u64,
    pub connect_timeout: Duration,
    pub transfer_timeout: Duration,
    /// Only for tests against a local loopback server; non-loopback HTTP is always refused.
    pub allow_loopback_http: bool,
}

fn validate_fetch_url(url: &str, allow_loopback_http: bool) -> Result<()> {
    if url.starts_with("https://") {
        return Ok(());
    }
    if allow_loopback_http
        && (url.starts_with("http://127.0.0.1:") || url.starts_with("http://[::1]:"))
    {
        return Ok(());
    }
    bail!("refusing non-HTTPS update URL `{url}`");
}

/// Download a signed manifest (bounded to `MAX_MANIFEST_BYTES`), verify its publisher
/// signature, target triple, rollback schema, and rejected-update history *before*
/// fetching the artifact, stream the artifact directly to disk under `max_artifact_bytes`,
/// verify its exact canonical BLAKE3 digest, and atomically publish `<state_dir>/staged/`.
pub fn fetch_and_stage_candidate(opts: &FetchStageOptions) -> Result<VerifiedCandidate> {
    validate_fetch_url(&opts.manifest_url, opts.allow_loopback_http)?;
    validate_fetch_url(&opts.artifact_url, opts.allow_loopback_http)?;
    paths::ensure_private_dir(&opts.state_dir)
        .with_context(|| format!("ensure private state_dir {}", opts.state_dir.display()))?;
    let rejected = load_rejected_store(&opts.state_dir)?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("create tokio runtime for update fetch")?;

    let client = reqwest::Client::builder()
        .https_only(!opts.allow_loopback_http)
        .redirect(reqwest::redirect::Policy::limited(5))
        .no_proxy()
        .connect_timeout(opts.connect_timeout)
        .timeout(opts.transfer_timeout)
        .build()
        .context("build HTTP client for update fetch")?;

    // Step 1: fetch and strictly bound manifest BEFORE touching artifact_url.
    let manifest_bytes: Vec<u8> = runtime.block_on(async {
        let mut resp = client
            .get(&opts.manifest_url)
            .send()
            .await
            .with_context(|| format!("fetch manifest {}", opts.manifest_url))?;
        if resp.status() != reqwest::StatusCode::OK {
            bail!(
                "manifest fetch {} returned HTTP {}",
                opts.manifest_url,
                resp.status()
            );
        }
        if resp
            .content_length()
            .is_some_and(|n| n > MAX_MANIFEST_BYTES as u64)
        {
            bail!(
                "manifest {} exceeds maximum allowed size of {} bytes",
                opts.manifest_url,
                MAX_MANIFEST_BYTES
            );
        }
        let mut buf = Vec::new();
        while let Some(chunk) = resp.chunk().await.context("read manifest chunk")? {
            if buf
                .len()
                .checked_add(chunk.len())
                .is_none_or(|n| n > MAX_MANIFEST_BYTES)
            {
                bail!(
                    "manifest {} exceeded maximum allowed size of {} bytes",
                    opts.manifest_url,
                    MAX_MANIFEST_BYTES
                );
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    })?;

    let manifest_text =
        String::from_utf8(manifest_bytes).context("manifest body is not valid UTF-8")?;
    let manifest = UpdateManifest::parse_toml(&manifest_text)?;

    // Verify signature, target, schema, and rejected history BEFORE requesting artifact_url.
    verify_manifest_pre_download(
        &manifest,
        &opts.trusted_keys,
        &opts.expected_target,
        opts.current_rollback_schema,
        opts.allow_irreversible,
        Some(&rejected),
        opts.retry_rejected,
    )?;
    if let Some(current) = &opts.current_blake3
        && current.eq_ignore_ascii_case(&manifest.artifact_blake3)
    {
        bail!(
            "candidate {} ({}) matches the currently installed digest; skipping download",
            manifest.version,
            &manifest.artifact_blake3[..12.min(manifest.artifact_blake3.len())]
        );
    }
    if !manifest.entrypoint.is_empty() {
        bail!(
            "direct single-file HTTP fetch requires empty manifest entrypoint (got `{}`); stage directory bundles with `erlkonig update stage`",
            manifest.entrypoint
        );
    }

    // Step 2: stream artifact directly to a private temporary file under max_artifact_bytes.
    let tmp_dir = unique_staging_tmp_dir(&opts.state_dir)?;
    paths::ensure_private_dir(&tmp_dir)
        .with_context(|| format!("create private staging dir {}", tmp_dir.display()))?;

    let staged_result = (|| -> Result<VerifiedCandidate> {
        let tmp_candidate = tmp_dir.join(STAGED_CANDIDATE_NAME);
        runtime.block_on(async {
            let mut resp = client
                .get(&opts.artifact_url)
                .send()
                .await
                .with_context(|| format!("fetch artifact {}", opts.artifact_url))?;
            if resp.status() != reqwest::StatusCode::OK {
                bail!(
                    "artifact fetch {} returned HTTP {}",
                    opts.artifact_url,
                    resp.status()
                );
            }
            if resp
                .content_length()
                .is_some_and(|n| n > opts.max_artifact_bytes)
            {
                bail!(
                    "artifact {} exceeds maximum allowed size of {} bytes",
                    opts.artifact_url,
                    opts.max_artifact_bytes
                );
            }
            let mut file = fs::File::create(&tmp_candidate)
                .with_context(|| format!("create {}", tmp_candidate.display()))?;
            let mut written: u64 = 0;
            while let Some(chunk) = resp.chunk().await.context("read artifact chunk")? {
                written = written
                    .checked_add(chunk.len() as u64)
                    .filter(|&n| n <= opts.max_artifact_bytes)
                    .ok_or_else(|| {
                        anyhow!(
                            "artifact {} exceeded maximum allowed size of {} bytes",
                            opts.artifact_url,
                            opts.max_artifact_bytes
                        )
                    })?;
                use std::io::Write;
                file.write_all(&chunk)
                    .with_context(|| format!("write {}", tmp_candidate.display()))?;
            }
            file.sync_all()
                .with_context(|| format!("fsync {}", tmp_candidate.display()))?;
            Ok::<(), anyhow::Error>(())
        })?;
        fs::set_permissions(&tmp_candidate, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("chmod 0755 {}", tmp_candidate.display()))?;

        // Step 3: full cryptographic + canonical BLAKE3 + entrypoint check BEFORE publishing staged/.
        let verified = verify_candidate(
            &tmp_candidate,
            &manifest,
            &opts.trusted_keys,
            &opts.expected_target,
            opts.current_rollback_schema,
            opts.allow_irreversible,
            Some(&rejected),
            opts.retry_rejected,
        )?;
        let tmp_manifest = tmp_dir.join(STAGED_MANIFEST_FILE);
        write_atomic_toml(&tmp_manifest, &manifest)?;
        publish_staged_dir(&tmp_dir, &staged_dir(&opts.state_dir))?;
        Ok(verified)
    })();

    runtime.shutdown_background();
    if staged_result.is_err() {
        let _ = fs::remove_dir_all(&tmp_dir);
    }
    staged_result
}

fn now_tai_string() -> String {
    Epoch::now()
        .map(|e| format!("{e}"))
        .unwrap_or_else(|_| "unknown".to_owned())
}

fn wait_owner_healthy<C: OwnerController>(
    controller: &C,
    expected_pid: u32,
    expected_node_id: &str,
    expected_workspaces: Option<&BTreeMap<String, WorkspaceSnapshot>>,
    allow_placement_failed: bool,
    timeout: Duration,
    stability_hold: Duration,
    poll_interval: Duration,
) -> Result<OwnerSnapshot> {
    let deadline = Instant::now() + timeout;
    let mut last_err;
    loop {
        if !controller.is_pid_alive(expected_pid) {
            bail!("owner process {expected_pid} exited before becoming healthy");
        }
        match controller.inspect_owner() {
            Ok(snap) => {
                if snap.pid != expected_pid {
                    last_err = format!(
                        "owner PID mismatch (expected {}, observed {})",
                        expected_pid, snap.pid
                    );
                } else if !snap.services_running {
                    last_err = "owner services are not yet running".to_owned();
                } else if !allow_placement_failed && snap.placement_failed {
                    last_err = "owner reported zooid_placement_failed regression".to_owned();
                } else if snap.node_id != expected_node_id {
                    bail!(
                        "owner identity mismatch after start (expected node {}, observed {})",
                        expected_node_id,
                        snap.node_id
                    );
                } else if let Some(exp_ws) = expected_workspaces
                    && &snap.workspaces != exp_ws
                {
                    bail!("owner workspace/destination/role set changed unexpectedly across handover");
                } else {
                    if !stability_hold.is_zero() {
                        std::thread::sleep(stability_hold);
                    }
                    if !controller.is_pid_alive(expected_pid) {
                        bail!("owner process {expected_pid} exited during stability hold");
                    }
                    let snap2 = controller
                        .inspect_owner()
                        .context("re-verify owner after stability hold")?;
                    if snap2.pid != expected_pid
                        || !snap2.services_running
                        || (!allow_placement_failed && snap2.placement_failed)
                        || snap2.node_id != expected_node_id
                        || expected_workspaces.is_some_and(|exp| &snap2.workspaces != exp)
                    {
                        bail!("owner failed stability re-verification");
                    }
                    return Ok(snap2);
                }
            }
            Err(e) => {
                last_err = format!("{e:#}");
            }
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for healthy owner: {last_err}");
        }
        std::thread::sleep(poll_interval);
    }
}

/// Execute a verified, crash-safe, single-machine self-update with automatic
/// rollback and rejected-digest loop suppression.
pub fn apply_update<C: OwnerController>(
    opts: &ApplyOptions,
    controller: &C,
) -> Result<UpdateOutcome> {
    ensure_private_dir(&opts.state_dir)?;
    if let Some(pending) = load_pending_handover(&opts.state_dir)? {
        bail!(
            "refusing update: unfinished handover ({:?}, version {}) is pending in {}; run `erlkonig update recover` first",
            pending.phase,
            pending.new_version,
            opts.state_dir.display()
        );
    }
    let rejected_store = load_rejected_store(&opts.state_dir)?;
    let verified = verify_candidate(
        &opts.candidate_path,
        &opts.manifest,
        &opts.trusted_keys,
        &opts.expected_target,
        opts.current_rollback_schema,
        opts.allow_irreversible,
        Some(&rejected_store),
        opts.retry_rejected,
    )?;

    // Confirm live owner is healthy BEFORE staging or draining anything.
    let before = controller
        .inspect_owner()
        .context("inspect live owner before update")?;
    if !before.services_running {
        bail!("refusing update: current owner is not healthy (`services_running == false`)");
    }

    let exchange_dir = opts.state_dir.join(EXCHANGE_DIR);
    ensure_private_dir(&exchange_dir)?;
    let installed_meta = fs::symlink_metadata(&opts.installed_path)
        .with_context(|| format!("stat installed artifact {}", opts.installed_path.display()))?;
    let exchange_dir_meta = fs::metadata(&exchange_dir)?;
    if installed_meta.dev() != exchange_dir_meta.dev() {
        bail!(
            "state-dir {} must reside on the same filesystem as installed path {} for atomic swap",
            opts.state_dir.display(),
            opts.installed_path.display()
        );
    }
    let old_blake3 = hex::encode(hash_artifact_tree(&opts.installed_path)?);
    if old_blake3 == verified.artifact_blake3 {
        bail!(
            "refusing no-op update: candidate {} matches currently installed artifact ({})",
            verified.version,
            &old_blake3[..12]
        );
    }
    let old_entrypoint_check = resolve_entrypoint(&opts.installed_path, &opts.old_entrypoint)?;
    if !fs::metadata(&old_entrypoint_check)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
    {
        bail!(
            "refusing update: current installed entrypoint {} is missing or not executable",
            old_entrypoint_check.display()
        );
    }
    let exchange_slot = exchange_dir.join(EXCHANGE_SLOT_NAME);

    // Stage candidate copy into exchange slot on same filesystem and re-verify its digest.
    copy_artifact_tree(&opts.candidate_path, &exchange_slot)?;
    let staged_blake3 = hex::encode(hash_artifact_tree(&exchange_slot)?);
    if staged_blake3 != verified.artifact_blake3 {
        let _ = remove_path_any(&exchange_slot);
        bail!(
            "staged candidate digest changed during copy ({} vs {})",
            staged_blake3,
            verified.artifact_blake3
        );
    }

    let pending_path = opts.state_dir.join(PENDING_HANDOVER_FILE);
    let mut journal = PendingHandover {
        phase: HandoverPhase::Staged,
        installed_path: opts.installed_path.to_string_lossy().into_owned(),
        exchange_path: exchange_slot.to_string_lossy().into_owned(),
        old_entrypoint: opts.old_entrypoint.clone(),
        entrypoint: verified.entrypoint.clone(),
        old_blake3: old_blake3.clone(),
        new_blake3: verified.artifact_blake3.clone(),
        new_version: verified.version.clone(),
        expected_node_id: before.node_id.clone(),
        rollback_compatible: verified.compatible_rollback_schema == opts.current_rollback_schema,
        allow_placement_failed: before.placement_failed,
        started_at_tai: now_tai_string(),
    };
    write_atomic_toml(&pending_path, &journal)?;

    // Drain running owner cleanly.
    if let Err(drain_err) = controller.stop_owner(before.pid, opts.drain_timeout) {
        let _ = remove_path_any(&exchange_slot);
        let _ = fs::remove_file(&pending_path);
        return Err(drain_err).context("drain current owner before swap (no swap performed)");
    }

    // Atomic exchange: installed now holds new_blake3; exchange_slot holds intact old_blake3.
    journal.phase = HandoverPhase::Swapped;
    write_atomic_toml(&pending_path, &journal)?;
    if let Err(swap_err) = atomic_exchange(&opts.installed_path, &exchange_slot) {
        let _ = remove_path_any(&exchange_slot);
        let _ = fs::remove_file(&pending_path);
        let old_entry = resolve_entrypoint(&opts.installed_path, &opts.old_entrypoint)?;
        let _ = controller.start_owner(&old_entry);
        return Err(swap_err).context("atomic swap failed; attempted restart of previous owner");
    }

    // Launch new candidate and verify health + identity + workspaces + stability.
    journal.phase = HandoverPhase::Launching;
    write_atomic_toml(&pending_path, &journal)?;
    let new_entry = resolve_entrypoint(&opts.installed_path, &verified.entrypoint)?;
    let mut started_new_pid: Option<u32> = None;
    let launch_result: Result<OwnerSnapshot> = (|| {
        let pid = controller
            .start_owner(&new_entry)
            .context("start updated owner")?;
        started_new_pid = Some(pid);
        wait_owner_healthy(
            controller,
            pid,
            &before.node_id,
            Some(&before.workspaces),
            before.placement_failed,
            opts.startup_timeout,
            opts.stability_hold,
            opts.poll_interval,
        )
    })();

    match launch_result {
        Ok(after) => {
            let receipt = LastUpdateReceipt {
                version: verified.version.clone(),
                old_blake3: old_blake3.clone(),
                new_blake3: verified.artifact_blake3.clone(),
                installed_path: opts.installed_path.to_string_lossy().into_owned(),
                previous_backup_path: exchange_slot.to_string_lossy().into_owned(),
                node_id: after.node_id.clone(),
                completed_at_tai: now_tai_string(),
            };
            write_atomic_toml(&opts.state_dir.join(LAST_UPDATE_FILE), &receipt)?;
            let _ = fs::remove_file(&pending_path);
            let staged = staged_dir(&opts.state_dir);
            if let Ok(text) = fs::read_to_string(staged.join(STAGED_MANIFEST_FILE))
                && let Ok(staged_manifest) = UpdateManifest::parse_toml(&text)
                && staged_manifest
                    .artifact_blake3
                    .eq_ignore_ascii_case(&verified.artifact_blake3)
            {
                let _ = fs::remove_dir_all(&staged);
            }
            Ok(UpdateOutcome::Updated {
                version: verified.version,
                old_blake3,
                new_blake3: verified.artifact_blake3,
                new_pid: after.pid,
                node_id: after.node_id,
            })
        }
        Err(fail_err) => {
            let reason = format!("{fail_err:#}");
            let _ = controller.stop_if_active(started_new_pid.unwrap_or(0), opts.drain_timeout);
            if !journal.rollback_compatible {
                let _ = record_rejected_update(
                    &opts.state_dir,
                    &verified.artifact_blake3,
                    &verified.version,
                    &reason,
                );
                bail!(
                    "updated owner failed ({reason}) and automatic rollback was disabled by --allow-irreversible"
                );
            }
            let backup_blake3 = hex::encode(hash_artifact_tree(&exchange_slot)?);
            if backup_blake3 != old_blake3 {
                bail!(
                    "automatic rollback aborted: preserved backup digest mismatch ({} vs {})",
                    backup_blake3,
                    old_blake3
                );
            }
            atomic_exchange(&opts.installed_path, &exchange_slot)
                .context("atomic rollback exchange failed")?;
            let _ = remove_path_any(&exchange_slot);
            record_rejected_update(
                &opts.state_dir,
                &verified.artifact_blake3,
                &verified.version,
                &reason,
            )?;

            let old_entry = resolve_entrypoint(&opts.installed_path, &opts.old_entrypoint)?;
            let restored_pid = controller
                .start_owner(&old_entry)
                .context("restart previous healthy owner after rollback")?;
            let restored = wait_owner_healthy(
                controller,
                restored_pid,
                &before.node_id,
                Some(&before.workspaces),
                before.placement_failed,
                opts.startup_timeout,
                opts.stability_hold,
                opts.poll_interval,
            )
            .context("verify restored owner after automatic rollback")?;
            let _ = fs::remove_file(&pending_path);
            Ok(UpdateOutcome::RolledBack {
                version: verified.version,
                rejected_blake3: verified.artifact_blake3,
                reason,
                restored_pid: restored.pid,
                node_id: restored.node_id,
            })
        }
    }
}

/// Recover a single machine after a crash or power loss during an in-flight handover.
/// Requires no terminal interaction, network, or peer.
pub fn recover_handover<C: OwnerController>(
    state_dir: &Path,
    controller: &C,
    drain_timeout: Duration,
    startup_timeout: Duration,
    stability_hold: Duration,
    poll_interval: Duration,
) -> Result<RecoveryOutcome> {
    let Some(journal) = load_pending_handover(state_dir)? else {
        return Ok(RecoveryOutcome::NothingPending);
    };
    let pending_path = state_dir.join(PENDING_HANDOVER_FILE);
    let installed = PathBuf::from(&journal.installed_path);
    let exchange = PathBuf::from(&journal.exchange_path);

    // If an owner happens to be running during recovery, inspect or drain it safely.
    let running_pid = controller.inspect_owner().ok().map(|s| s.pid);
    let installed_blake3 = hex::encode(hash_artifact_tree(&installed)?);

    if installed_blake3 == journal.new_blake3 {
        if !journal.rollback_compatible {
            bail!(
                "pending handover for {} was marked irreversible; refusing automatic rollback",
                journal.new_version
            );
        }
        let backup_blake3 = hex::encode(hash_artifact_tree(&exchange)?);
        if backup_blake3 != journal.old_blake3 {
            bail!(
                "cannot recover pending handover: backup digest {} != expected old digest {}",
                backup_blake3,
                journal.old_blake3
            );
        }
        if let Some(pid) = running_pid {
            controller.stop_owner(pid, drain_timeout)?;
        } else {
            controller.stop_if_active(0, drain_timeout)?;
        }
        atomic_exchange(&installed, &exchange).context("swap back during crash recovery")?;
        let _ = remove_path_any(&exchange);
        record_rejected_update(
            state_dir,
            &journal.new_blake3,
            &journal.new_version,
            "interrupted handover recovered by automatic rollback",
        )?;
        let entry = resolve_entrypoint(&installed, &journal.old_entrypoint)?;
        let restored_pid = controller.start_owner(&entry)?;
        let snap = wait_owner_healthy(
            controller,
            restored_pid,
            &journal.expected_node_id,
            None,
            journal.allow_placement_failed,
            startup_timeout,
            stability_hold,
            poll_interval,
        )?;
        let _ = fs::remove_file(&pending_path);
        return Ok(RecoveryOutcome::RestoredPrevious {
            rejected_version: journal.new_version,
            rejected_blake3: journal.new_blake3,
            restored_pid: snap.pid,
            node_id: snap.node_id,
        });
    }

    if installed_blake3 == journal.old_blake3 {
        let _ = remove_path_any(&exchange);
        let snap = match controller.inspect_owner() {
            Ok(s) if s.services_running && s.node_id == journal.expected_node_id => s,
            _ => {
                let entry = resolve_entrypoint(&installed, &journal.old_entrypoint)?;
                let pid = controller.start_owner(&entry)?;
                wait_owner_healthy(
                    controller,
                    pid,
                    &journal.expected_node_id,
                    None,
                    journal.allow_placement_failed,
                    startup_timeout,
                    stability_hold,
                    poll_interval,
                )?
            }
        };
        let _ = fs::remove_file(&pending_path);
        return Ok(RecoveryOutcome::CleanedPreSwap {
            restored_pid: snap.pid,
            node_id: snap.node_id,
        });
    }

    bail!(
        "cannot recover pending handover: installed digest {} matches neither old ({}) nor new ({})",
        installed_blake3,
        journal.old_blake3,
        journal.new_blake3
    )
}

/// Real local OS + local HTTP MCP controller for production single-machine handovers.
///
/// Requires an explicit fixed local control `--url` (non-ephemeral `mcp_port`).
/// Retains spawned child handles so a crashing candidate is reaped immediately
/// instead of lingering as a zombie that fools `kill(pid, 0)`.
#[derive(Debug)]
pub struct LocalMcpOwnerController {
    pub data_dir: PathBuf,
    pub url: String,
    pub launch_args: Vec<OsString>,
    pub owner_pid_file: Option<PathBuf>,
    spawned_children: Mutex<Vec<Child>>,
}

impl LocalMcpOwnerController {
    pub fn new(
        data_dir: PathBuf,
        url: String,
        launch_args: Vec<OsString>,
        owner_pid_file: Option<PathBuf>,
    ) -> Self {
        Self {
            data_dir,
            url,
            launch_args,
            owner_pid_file,
            spawned_children: Mutex::new(Vec::new()),
        }
    }

    /// Resolve loopback candidate URLs in priority order: live `<data_dir>/mcp.url`
    /// first (so restarted ephemeral-port `mcp_port == 0` owners are discovered immediately),
    /// followed by any explicit `--url` fallback.
    pub(crate) fn candidate_urls(&self, layout: &Layout) -> Vec<String> {
        resolve_candidate_urls(layout, &self.url)
    }

    fn read_pid_hint(&self) -> Result<u32> {
        let Some(path) = &self.owner_pid_file else {
            bail!(
                "owner config_inspect did not report `owner_pid` and no --pid-file fallback was provided"
            );
        };
        let text = fs::read_to_string(path)
            .with_context(|| format!("read owner pid file {}", path.display()))?;
        let pid: u32 = text.trim().parse().context("parse owner pid")?;
        if pid <= 1 {
            bail!("refusing invalid owner pid {pid}");
        }
        Ok(pid)
    }

    fn write_pid_hint(&self, pid: u32) -> Result<()> {
        let Some(path) = &self.owner_pid_file else {
            return Ok(());
        };
        // Never chmod arbitrary parent directories (such as /tmp or $HOME); only ensure they exist.
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .with_context(|| format!("create pid-file parent {}", parent.display()))?;
        }
        fs::write(path, format!("{pid}\n"))
            .with_context(|| format!("write owner pid file {}", path.display()))?;
        Ok(())
    }

    /// Reap any exited direct child owned by this controller; returns `Some(alive)`
    /// when `pid` is tracked in `spawned_children`.
    fn poll_tracked_child_alive(&self, pid: u32) -> Option<bool> {
        let mut list = self
            .spawned_children
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut idx = 0;
        while idx < list.len() {
            if list[idx].id() == pid {
                return match list[idx].try_wait() {
                    Ok(Some(_status)) => {
                        list.swap_remove(idx);
                        Some(false)
                    }
                    Ok(None) => Some(true),
                    Err(_) => Some(false),
                };
            }
            idx += 1;
        }
        None
    }
}

/// Parse a `config_inspect` JSON payload into an [`OwnerSnapshot`].
/// Prefers the serving owner's live `owner_pid` field over any fallback PID file,
/// and keys workspace roles by opaque `role_id` when present (falling back to `role`).
pub fn parse_config_inspect_snapshot(doc: &Value, fallback_pid: Option<u32>) -> Result<OwnerSnapshot> {
    let node_id = doc["node_id"]
        .as_str()
        .context("missing node_id in config_inspect")?
        .to_owned();
    let pid = match doc.get("owner_pid").and_then(Value::as_u64) {
        Some(raw) => {
            let p = u32::try_from(raw).context("owner_pid out of u32 range")?;
            if p <= 1 {
                bail!("refusing invalid owner_pid {p} from config_inspect");
            }
            p
        }
        None => fallback_pid.ok_or_else(|| {
            anyhow!("config_inspect omitted `owner_pid` and no fallback PID was supplied")
        })?,
    };
    let rt = &doc["runtime"];
    let maintenance_expected = doc["settings"]["maintenance_enabled"]
        .as_bool()
        .unwrap_or(true);
    let placement_failed = rt["zooid_placement_failed"].as_bool() == Some(true);
    let services_running = rt["services"].as_str() == Some("running")
        && rt["sync_running"].as_bool() == Some(true)
        && (!maintenance_expected || rt["maintenance_running"].as_bool() == Some(true))
        && rt["session_failed"].as_bool() != Some(true)
        && rt["zooid_placement_provision_lost"].as_bool() != Some(true)
        && rt["zooid_placement_lost_runs"].as_u64().unwrap_or(0) == 0;
    let mut workspaces = BTreeMap::new();
    if let Some(ws_list) = doc["workspaces"].as_array() {
        for ws in ws_list {
            let id = ws["workspace"].as_str().unwrap_or_default().to_owned();
            let label = ws["label"].as_str().unwrap_or_default().to_owned();
            let destination = ws
                .get("destination")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let mut roles = Vec::new();
            if let Some(role_list) = ws["roles"].as_array() {
                for r in role_list {
                    let role = r
                        .get("role_id")
                        .and_then(Value::as_str)
                        .or_else(|| r.get("role").and_then(Value::as_str))
                        .unwrap_or_default()
                        .to_owned();
                    let root = r["root"].as_str().unwrap_or_default().to_owned();
                    roles.push((role, root));
                }
            }
            roles.sort();
            workspaces.insert(
                id,
                WorkspaceSnapshot {
                    label,
                    destination,
                    roles,
                },
            );
        }
    }
    Ok(OwnerSnapshot {
        pid,
        node_id,
        workspaces,
        services_running,
        placement_failed,
    })
}

fn resolve_candidate_urls(layout: &Layout, fallback_url: &str) -> Vec<String> {
    let mut urls = Vec::with_capacity(2);
    if let Some(live) = crate::paths::read_loopback_endpoint(&layout.endpoint()) {
        urls.push(live);
    }
    let explicit = fallback_url.trim();
    if !explicit.is_empty() && !urls.iter().any(|u| u == explicit) {
        urls.push(explicit.to_owned());
    }
    urls
}

fn fetch_config_inspect_json(data_dir: &Path, fallback_url: &str) -> Result<Value> {
    let layout = Layout::new(data_dir.to_path_buf());
    let candidates = resolve_candidate_urls(&layout, fallback_url);
    if candidates.is_empty() {
        bail!(
            "no live loopback MCP endpoint found in {} and no --url fallback provided",
            layout.endpoint().display()
        );
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut last_err = None;
    for candidate in &candidates {
        let attempt: Result<Value> = runtime.block_on(async {
            let mut client = Client::connect(&layout, candidate).await?;
            let result = client.call("config_inspect", json!({})).await?;
            client.close().await;
            if result.get("isError").and_then(Value::as_bool) == Some(true) {
                bail!("config_inspect returned error");
            }
            let text = result
                .get("content")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|item| item.get("text"))
                .and_then(Value::as_str)
                .context("missing text body in config_inspect response")?;
            serde_json::from_str(text).context("parse config_inspect JSON")
        });
        match attempt {
            Ok(parsed) => return Ok(parsed),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("failed to inspect owner")))
}

fn pid_exists(pid: u32) -> bool {
    if pid <= 1 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    matches!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EPERM)
    )
}

/// Validate a `systemd --user` service unit name before passing it to `systemctl`.
pub fn validate_systemd_unit_name(unit: &str) -> Result<()> {
    if unit.is_empty()
        || !unit.ends_with(".service")
        || unit.starts_with('-')
        || unit.contains("..")
        || !unit
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@' | b':'))
    {
        bail!("invalid systemd user service unit name `{unit}` (expected `<name>.service`)");
    }
    Ok(())
}

/// Service-manager [`OwnerController`] for `systemd --user` units (e.g. `erlkonig-owner.service`).
///
/// Honors the unit's configured `KillSignal`, environment, cgroups, and journald wiring by
/// delegating lifecycle control to `systemctl --user stop/start`, while refusing to stop a
/// unit whose live `MainPID` does not match the inspected owner PID.
#[derive(Debug)]
pub struct SystemdUserOwnerController {
    pub data_dir: PathBuf,
    pub url: String,
    pub unit: String,
    systemctl_bin: PathBuf,
    poll_interval: Duration,
}

impl SystemdUserOwnerController {
    pub fn new(data_dir: PathBuf, url: String, unit: String) -> Result<Self> {
        validate_systemd_unit_name(&unit)?;
        Ok(Self {
            data_dir,
            url,
            unit,
            systemctl_bin: PathBuf::from("systemctl"),
            poll_interval: Duration::from_millis(100),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_systemctl(
        data_dir: PathBuf,
        url: String,
        unit: String,
        systemctl_bin: PathBuf,
    ) -> Result<Self> {
        let mut ctl = Self::new(data_dir, url, unit)?;
        ctl.systemctl_bin = systemctl_bin;
        ctl.poll_interval = Duration::from_millis(20);
        Ok(ctl)
    }

    fn query_unit(&self) -> Result<(String, u32)> {
        let out = Command::new(&self.systemctl_bin)
            .args([
                "--user",
                "show",
                "--property=ActiveState",
                "--property=MainPID",
                "--",
                &self.unit,
            ])
            .output()
            .with_context(|| {
                format!(
                    "run {} --user show {}",
                    self.systemctl_bin.display(),
                    self.unit
                )
            })?;
        if !out.status.success() {
            bail!(
                "systemctl --user show {} failed ({}): {}",
                self.unit,
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut active_state: Option<String> = None;
        let mut main_pid: Option<u32> = None;
        for line in stdout.lines() {
            if let Some(val) = line.strip_prefix("ActiveState=") {
                active_state = Some(val.trim().to_owned());
            } else if let Some(val) = line.strip_prefix("MainPID=") {
                main_pid = Some(
                    val.trim()
                        .parse::<u32>()
                        .with_context(|| format!("parse MainPID from `{line}`"))?,
                );
            }
        }
        Ok((
            active_state.context("systemctl show omitted ActiveState")?,
            main_pid.context("systemctl show omitted MainPID")?,
        ))
    }

    fn run_systemctl_action(&self, action: &str) -> Result<()> {
        let out = Command::new(&self.systemctl_bin)
            .args(["--user", action, "--", &self.unit])
            .output()
            .with_context(|| {
                format!(
                    "run {} --user {action} {}",
                    self.systemctl_bin.display(),
                    self.unit
                )
            })?;
        if !out.status.success() {
            bail!(
                "systemctl --user {action} {} failed ({}): {}",
                self.unit,
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    fn stop_unit_checked(&self, expected_pid: Option<u32>, timeout: Duration) -> Result<()> {
        let (state, main_pid) = self.query_unit()?;
        let is_stopped = |s: &str| matches!(s, "inactive" | "failed");
        if is_stopped(&state) && expected_pid.is_none_or(|p| !pid_exists(p)) {
            return Ok(());
        }
        if let Some(pid) = expected_pid
            && main_pid > 1
            && main_pid != pid
        {
            bail!(
                "systemd unit {} owns MainPID {}, refusing to stop mismatched pid {}",
                self.unit,
                main_pid,
                pid
            );
        }
        self.run_systemctl_action("stop")?;
        let deadline = Instant::now() + timeout;
        loop {
            let (cur_state, cur_pid) = self.query_unit()?;
            let pid_gone = expected_pid.is_none_or(|p| !pid_exists(p)) && cur_pid == 0;
            if is_stopped(&cur_state) && pid_gone {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!(
                    "timed out waiting for systemd unit {} to stop (state={cur_state}, MainPID={cur_pid})",
                    self.unit
                );
            }
            std::thread::sleep(self.poll_interval);
        }
    }
}

impl OwnerController for SystemdUserOwnerController {
    fn inspect_owner(&self) -> Result<OwnerSnapshot> {
        let doc = fetch_config_inspect_json(&self.data_dir, &self.url)?;
        let fallback_pid = if doc.get("owner_pid").and_then(Value::as_u64).is_some() {
            None
        } else {
            let (_, main_pid) = self.query_unit()?;
            if main_pid <= 1 {
                bail!(
                    "config_inspect omitted owner_pid and systemd unit {} has MainPID {main_pid}",
                    self.unit
                );
            }
            Some(main_pid)
        };
        parse_config_inspect_snapshot(&doc, fallback_pid)
    }

    fn stop_owner(&self, pid: u32, timeout: Duration) -> Result<()> {
        if pid <= 1 {
            bail!("refusing to stop pid {pid}");
        }
        self.stop_unit_checked(Some(pid), timeout)
    }

    fn stop_if_active(&self, pid: u32, timeout: Duration) -> Result<()> {
        let (state, main_pid) = self.query_unit()?;
        if matches!(state.as_str(), "inactive" | "failed")
            && (pid <= 1 || !pid_exists(pid))
        {
            return Ok(());
        }
        let expected = if pid > 1 && state == "active" && main_pid > 1 {
            Some(pid)
        } else {
            None
        };
        self.stop_unit_checked(expected, timeout)
    }

    fn start_owner(&self, _installed_entrypoint: &Path) -> Result<u32> {
        // A deliberate start by the updater, not a crash loop. A candidate that
        // crash-looped under Restart=on-failure can leave the unit `failed` with its
        // start rate limit hit (StartLimitBurst, 5 in 10 s by default), and systemd
        // then refuses the rollback's start with "Start request repeated too
        // quickly", leaving the machine with no owner. reset-failed clears both; it is
        // issued only for a failed unit, because on a cleanly stopped one the manager
        // may already have unloaded it and answers "Unit ... not loaded".
        if self.query_unit()?.0 == "failed" {
            self.run_systemctl_action("reset-failed")?;
        }
        self.run_systemctl_action("start")?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (state, main_pid) = self.query_unit()?;
            if state == "active" && main_pid > 1 {
                return Ok(main_pid);
            }
            if matches!(state.as_str(), "failed" | "inactive") {
                bail!(
                    "systemd unit {} entered `{state}` (MainPID={main_pid}) immediately after start",
                    self.unit
                );
            }
            if Instant::now() >= deadline {
                bail!(
                    "timed out waiting for systemd unit {} to report active MainPID (state={state}, MainPID={main_pid})",
                    self.unit
                );
            }
            std::thread::sleep(self.poll_interval);
        }
    }

    fn is_pid_alive(&self, pid: u32) -> bool {
        if !pid_exists(pid) {
            return false;
        }
        match self.query_unit() {
            Ok((state, main_pid)) => {
                matches!(state.as_str(), "active" | "activating" | "reloading")
                    && main_pid == pid
            }
            Err(_) => false,
        }
    }
}

impl OwnerController for LocalMcpOwnerController {
    fn inspect_owner(&self) -> Result<OwnerSnapshot> {
        let doc = fetch_config_inspect_json(&self.data_dir, &self.url)?;
        let fallback_pid = if doc.get("owner_pid").and_then(Value::as_u64).is_some() {
            None
        } else {
            Some(self.read_pid_hint()?)
        };
        parse_config_inspect_snapshot(&doc, fallback_pid)
    }

    fn stop_owner(&self, pid: u32, timeout: Duration) -> Result<()> {
        if pid <= 1 {
            bail!("refusing to stop pid {pid}");
        }
        if !self.is_pid_alive(pid) {
            return Ok(());
        }
        let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                bail!("SIGTERM pid {pid} failed: {err}");
            }
            return Ok(());
        }
        let deadline = Instant::now() + timeout;
        while self.is_pid_alive(pid) {
            if Instant::now() >= deadline {
                bail!("timed out draining owner pid {pid} (no forced kill)");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    fn start_owner(&self, installed_entrypoint: &Path) -> Result<u32> {
        let mut cmd = Command::new(installed_entrypoint);
        cmd.args(&self.launch_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: `setsid()` is async-signal-safe and detaches the spawned owner into its
        // own session/process group so it survives after the short-lived updater exits,
        // while keeping the parent-child handle intact for immediate crash reaping.
        unsafe {
            cmd.pre_exec(|| {
                let _ = libc::setsid();
                Ok(())
            });
        }
        let child = cmd
            .spawn()
            .with_context(|| format!("spawn updated owner {}", installed_entrypoint.display()))?;
        let pid = child.id();
        self.spawned_children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(child);
        self.write_pid_hint(pid)?;
        Ok(pid)
    }

    fn is_pid_alive(&self, pid: u32) -> bool {
        if pid <= 1 {
            return false;
        }
        if let Some(alive) = self.poll_tracked_child_alive(pid) {
            return alive;
        }
        // Also reap any untracked direct child so zombies never read alive.
        let mut status: libc::c_int = 0;
        let waited = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
        if waited == pid as libc::pid_t {
            return false;
        }
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        matches!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EPERM)
        )
    }
}

const UPDATE_HELP: &str = "\
usage: erlkonig update <command> [options]

Commands:
  sign     --artifact PATH --version VER [--target TRIPLE] [--entrypoint REL]
           [--schema N] --seed-file PATH --out MANIFEST.toml
  verify   --artifact PATH --manifest MANIFEST.toml --trust-key HEX...
           [--target TRIPLE] [--schema N] [--state-dir DIR]
           [--allow-irreversible] [--retry-rejected]
  status   --state-dir DIR
  apply    --installed PATH --artifact PATH --manifest MANIFEST.toml
           --trust-key HEX... --state-dir DIR --data-dir PATH [--url URL]
           [--old-entrypoint REL] [--pid-file PATH | --systemd-user-unit UNIT]
           [--allow-irreversible] [--retry-rejected]
           [-- <launch-args...>]
  recover  --state-dir DIR --data-dir PATH [--url URL]
           [--pid-file PATH | --systemd-user-unit UNIT]
           [-- <launch-args...>]
  defer    --state-dir DIR (--blake3 HEX --version VER | --clear [--blake3 HEX])
  stage    --state-dir DIR --artifact PATH --manifest MANIFEST.toml --trust-key HEX...
           [--target TRIPLE] [--schema N] [--allow-irreversible] [--retry-rejected]
  fetch    --state-dir DIR --manifest-url HTTPS_URL --artifact-url HTTPS_URL --trust-key HEX...
           [--target TRIPLE] [--schema N] [--max-bytes N]
           [--allow-irreversible] [--retry-rejected]
";

/// CLI entrypoint shared by `erlkonig-cli`, `erlkonig-linux`, and `erlkonig-mac`.
pub fn run_update_command<I>(args: I) -> Result<()>
where
    I: IntoIterator<Item = OsString>,
{
    let mut it = args.into_iter();
    let Some(sub) = it.next() else {
        print!("{UPDATE_HELP}");
        return Ok(());
    };
    let sub_str = sub.to_string_lossy();
    if sub_str == "--help" || sub_str == "-h" || sub_str == "help" {
        print!("{UPDATE_HELP}");
        return Ok(());
    }
    let rest: Vec<OsString> = it.collect();
    match sub_str.as_ref() {
        "sign" => cli_sign(&rest),
        "verify" => cli_verify(&rest),
        "status" => cli_status(&rest),
        "apply" => cli_apply(&rest),
        "recover" => cli_recover(&rest),
        "defer" => cli_defer(&rest),
        "stage" => cli_stage(&rest),
        "fetch" => cli_fetch(&rest),
        other => bail!("unknown update command `{other}`; run `erlkonig update --help`"),
    }
}

fn next_val(args: &[OsString], idx: &mut usize, flag: &str) -> Result<OsString> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| anyhow!("missing value for {flag}"))
}

fn next_str(args: &[OsString], idx: &mut usize, flag: &str) -> Result<String> {
    Ok(next_val(args, idx, flag)?.to_string_lossy().into_owned())
}

fn load_seed_signer(path: &Path) -> Result<Signer> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("read 32-byte hex ML-DSA-44 seed {}", path.display()))?;
    let bytes = hex::decode(raw.trim()).context("decode hex ML-DSA-44 seed")?;
    let seed: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow!("ML-DSA-44 seed file must hold exactly 32 bytes (64 hex chars)"))?;
    Signer::ml_dsa_44_from_seed(&seed).map_err(|_| anyhow!("derive ML-DSA-44 signer from seed"))
}

fn cli_sign(args: &[OsString]) -> Result<()> {
    let mut artifact: Option<PathBuf> = None;
    let mut version: Option<String> = None;
    let mut target = HOST_TARGET.to_owned();
    let mut entrypoint = String::new();
    let mut schema = CURRENT_ROLLBACK_SCHEMA;
    let mut seed_file: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].to_string_lossy().as_ref() {
            "--artifact" => artifact = Some(PathBuf::from(next_val(args, &mut i, "--artifact")?)),
            "--version" => version = Some(next_str(args, &mut i, "--version")?),
            "--target" => target = next_str(args, &mut i, "--target")?,
            "--entrypoint" => entrypoint = next_str(args, &mut i, "--entrypoint")?,
            "--schema" => schema = next_str(args, &mut i, "--schema")?.parse()?,
            "--seed-file" => {
                seed_file = Some(PathBuf::from(next_val(args, &mut i, "--seed-file")?))
            }
            "--out" => out_path = Some(PathBuf::from(next_val(args, &mut i, "--out")?)),
            other => bail!("unknown flag `{other}` for `erlkonig update sign`"),
        }
        i += 1;
    }

    let artifact = artifact.context("--artifact is required")?;
    let version = version.context("--version is required")?;
    let seed_file = seed_file.context("--seed-file is required")?;
    let out_path = out_path.context("--out is required")?;
    let signer = load_seed_signer(&seed_file)?;
    let manifest = sign_artifact(&artifact, &version, &target, &entrypoint, schema, &signer)?;
    let toml_text = manifest.to_toml_string()?;
    fs::write(&out_path, toml_text)
        .with_context(|| format!("write manifest {}", out_path.display()))?;
    println!(
        "signed {} ({}) blake3={} key={}",
        manifest.version, manifest.target, manifest.artifact_blake3, manifest.public_key
    );
    Ok(())
}

fn cli_verify(args: &[OsString]) -> Result<()> {
    let mut artifact: Option<PathBuf> = None;
    let mut manifest_path: Option<PathBuf> = None;
    let mut trusted_keys = Vec::new();
    let mut target = HOST_TARGET.to_owned();
    let mut schema = CURRENT_ROLLBACK_SCHEMA;
    let mut state_dir: Option<PathBuf> = None;
    let mut allow_irreversible = false;
    let mut retry_rejected = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].to_string_lossy().as_ref() {
            "--artifact" => artifact = Some(PathBuf::from(next_val(args, &mut i, "--artifact")?)),
            "--manifest" => {
                manifest_path = Some(PathBuf::from(next_val(args, &mut i, "--manifest")?))
            }
            "--trust-key" => {
                trusted_keys.push(parse_public_key_hex(&next_str(
                    args,
                    &mut i,
                    "--trust-key",
                )?)?)
            }
            "--target" => target = next_str(args, &mut i, "--target")?,
            "--schema" => schema = next_str(args, &mut i, "--schema")?.parse()?,
            "--state-dir" => {
                state_dir = Some(PathBuf::from(next_val(args, &mut i, "--state-dir")?))
            }
            "--allow-irreversible" => allow_irreversible = true,
            "--retry-rejected" => retry_rejected = true,
            other => bail!("unknown flag `{other}` for `erlkonig update verify`"),
        }
        i += 1;
    }

    let artifact = artifact.context("--artifact is required")?;
    let manifest_path = manifest_path.context("--manifest is required")?;
    let manifest = UpdateManifest::parse_toml(&fs::read_to_string(&manifest_path)?)?;
    let rejected = match &state_dir {
        Some(dir) => Some(load_rejected_store(dir)?),
        None => None,
    };
    let verified = verify_candidate(
        &artifact,
        &manifest,
        &trusted_keys,
        &target,
        schema,
        allow_irreversible,
        rejected.as_ref(),
        retry_rejected,
    )?;
    println!(
        "verified {} ({}) blake3={}",
        verified.version, verified.target, verified.artifact_blake3
    );
    Ok(())
}

fn cli_status(args: &[OsString]) -> Result<()> {
    let mut state_dir: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].to_string_lossy().as_ref() {
            "--state-dir" => {
                state_dir = Some(PathBuf::from(next_val(args, &mut i, "--state-dir")?))
            }
            other => bail!("unknown flag `{other}` for `erlkonig update status`"),
        }
        i += 1;
    }
    let state_dir = state_dir.context("--state-dir is required")?;
    match load_pending_handover(&state_dir)? {
        Some(p) => println!(
            "pending: phase={:?} version={} new={} old={}",
            p.phase,
            p.new_version,
            &p.new_blake3[..12.min(p.new_blake3.len())],
            &p.old_blake3[..12.min(p.old_blake3.len())]
        ),
        None => println!("pending: none"),
    }
    match load_last_update(&state_dir)? {
        Some(last) => println!(
            "last_update: version={} blake3={} completed_at={}",
            last.version,
            &last.new_blake3[..12.min(last.new_blake3.len())],
            last.completed_at_tai
        ),
        None => println!("last_update: none"),
    }
    let rejected = load_rejected_store(&state_dir)?;
    if rejected.rejected.is_empty() {
        println!("rejected: none");
    } else {
        for r in rejected.rejected {
            println!(
                "rejected: version={} blake3={} at={} reason={}",
                r.version,
                &r.artifact_blake3[..12.min(r.artifact_blake3.len())],
                r.recorded_at_tai,
                r.reason
            );
        }
    }
    let deferred = load_deferred_store(&state_dir)?;
    if deferred.deferred.is_empty() {
        println!("deferred: none");
    } else {
        for d in deferred.deferred {
            println!(
                "deferred: version={} blake3={} at={}",
                d.version,
                &d.artifact_blake3[..12.min(d.artifact_blake3.len())],
                d.deferred_at_tai
            );
        }
    }
    Ok(())
}

fn cli_defer(args: &[OsString]) -> Result<()> {
    let mut state_dir: Option<PathBuf> = None;
    let mut blake3: Option<String> = None;
    let mut version: Option<String> = None;
    let mut clear = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].to_string_lossy().as_ref() {
            "--state-dir" => {
                state_dir = Some(PathBuf::from(next_val(args, &mut i, "--state-dir")?))
            }
            "--blake3" => blake3 = Some(next_str(args, &mut i, "--blake3")?),
            "--version" => version = Some(next_str(args, &mut i, "--version")?),
            "--clear" => clear = true,
            other => bail!("unknown flag `{other}` for `erlkonig update defer`"),
        }
        i += 1;
    }
    let state_dir = state_dir.context("--state-dir is required")?;
    if clear {
        clear_deferred(&state_dir, blake3.as_deref())?;
        println!("deferred: cleared");
        return Ok(());
    }
    let blake3 = blake3.context("--blake3 is required unless --clear is set")?;
    let version = version.context("--version is required unless --clear is set")?;
    defer_candidate(&state_dir, &blake3, &version)?;
    println!("deferred: version={version} blake3={}", &blake3[..12.min(blake3.len())]);
    Ok(())
}

fn cli_stage(args: &[OsString]) -> Result<()> {
    let mut state_dir: Option<PathBuf> = None;
    let mut artifact: Option<PathBuf> = None;
    let mut manifest_path: Option<PathBuf> = None;
    let mut trusted_keys = Vec::new();
    let mut target = HOST_TARGET.to_owned();
    let mut schema = CURRENT_ROLLBACK_SCHEMA;
    let mut allow_irreversible = false;
    let mut retry_rejected = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].to_string_lossy().as_ref() {
            "--state-dir" => {
                state_dir = Some(PathBuf::from(next_val(args, &mut i, "--state-dir")?))
            }
            "--artifact" => artifact = Some(PathBuf::from(next_val(args, &mut i, "--artifact")?)),
            "--manifest" => {
                manifest_path = Some(PathBuf::from(next_val(args, &mut i, "--manifest")?))
            }
            "--trust-key" => {
                trusted_keys.push(parse_public_key_hex(&next_str(
                    args,
                    &mut i,
                    "--trust-key",
                )?)?)
            }
            "--target" => target = next_str(args, &mut i, "--target")?,
            "--schema" => schema = next_str(args, &mut i, "--schema")?.parse()?,
            "--allow-irreversible" => allow_irreversible = true,
            "--retry-rejected" => retry_rejected = true,
            other => bail!("unknown flag `{other}` for `erlkonig update stage`"),
        }
        i += 1;
    }

    let state_dir = state_dir.context("--state-dir is required")?;
    let artifact = artifact.context("--artifact is required")?;
    let manifest_path = manifest_path.context("--manifest is required")?;
    let manifest = UpdateManifest::parse_toml(&fs::read_to_string(&manifest_path)?)?;
    let verified = stage_local_candidate(
        &state_dir,
        &artifact,
        &manifest,
        &trusted_keys,
        &target,
        schema,
        allow_irreversible,
        retry_rejected,
    )?;
    println!(
        "staged: version={} target={} blake3={}",
        verified.version,
        verified.target,
        &verified.artifact_blake3[..12.min(verified.artifact_blake3.len())]
    );
    Ok(())
}

fn cli_fetch(args: &[OsString]) -> Result<()> {
    let mut state_dir: Option<PathBuf> = None;
    let mut manifest_url: Option<String> = None;
    let mut artifact_url: Option<String> = None;
    let mut trusted_keys = Vec::new();
    let mut target = HOST_TARGET.to_owned();
    let mut schema = CURRENT_ROLLBACK_SCHEMA;
    let mut max_artifact_bytes = DEFAULT_MAX_ARTIFACT_BYTES;
    let mut allow_irreversible = false;
    let mut retry_rejected = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].to_string_lossy().as_ref() {
            "--state-dir" => {
                state_dir = Some(PathBuf::from(next_val(args, &mut i, "--state-dir")?))
            }
            "--manifest-url" => manifest_url = Some(next_str(args, &mut i, "--manifest-url")?),
            "--artifact-url" => artifact_url = Some(next_str(args, &mut i, "--artifact-url")?),
            "--trust-key" => {
                trusted_keys.push(parse_public_key_hex(&next_str(
                    args,
                    &mut i,
                    "--trust-key",
                )?)?)
            }
            "--target" => target = next_str(args, &mut i, "--target")?,
            "--schema" => schema = next_str(args, &mut i, "--schema")?.parse()?,
            "--max-bytes" => max_artifact_bytes = next_str(args, &mut i, "--max-bytes")?.parse()?,
            "--allow-irreversible" => allow_irreversible = true,
            "--retry-rejected" => retry_rejected = true,
            other => bail!("unknown flag `{other}` for `erlkonig update fetch`"),
        }
        i += 1;
    }

    let opts = FetchStageOptions {
        state_dir: state_dir.context("--state-dir is required")?,
        manifest_url: manifest_url.context("--manifest-url is required")?,
        artifact_url: artifact_url.context("--artifact-url is required")?,
        trusted_keys,
        expected_target: target,
        current_rollback_schema: schema,
        current_blake3: None,
        allow_irreversible,
        retry_rejected,
        max_artifact_bytes,
        connect_timeout: Duration::from_secs(10),
        transfer_timeout: Duration::from_secs(300),
        allow_loopback_http: false,
    };
    let verified = fetch_and_stage_candidate(&opts)?;
    println!(
        "fetched_and_staged: version={} target={} blake3={}",
        verified.version,
        verified.target,
        &verified.artifact_blake3[..12.min(verified.artifact_blake3.len())]
    );
    Ok(())
}

fn cli_apply(args: &[OsString]) -> Result<()> {
    let mut installed: Option<PathBuf> = None;
    let mut old_entrypoint: Option<String> = None;
    let mut artifact: Option<PathBuf> = None;
    let mut manifest_path: Option<PathBuf> = None;
    let mut trusted_keys = Vec::new();
    let mut state_dir: Option<PathBuf> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut url: Option<String> = None;
    let mut pid_file: Option<PathBuf> = None;
    let mut systemd_user_unit: Option<String> = None;
    let mut allow_irreversible = false;
    let mut retry_rejected = false;
    let mut launch_args = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let tok = args[i].to_string_lossy();
        if tok == "--" {
            launch_args.extend_from_slice(&args[i + 1..]);
            break;
        }
        match tok.as_ref() {
            "--installed" => {
                installed = Some(PathBuf::from(next_val(args, &mut i, "--installed")?))
            }
            "--old-entrypoint" => {
                old_entrypoint = Some(next_str(args, &mut i, "--old-entrypoint")?)
            }
            "--artifact" => artifact = Some(PathBuf::from(next_val(args, &mut i, "--artifact")?)),
            "--manifest" => {
                manifest_path = Some(PathBuf::from(next_val(args, &mut i, "--manifest")?))
            }
            "--trust-key" => {
                trusted_keys.push(parse_public_key_hex(&next_str(
                    args,
                    &mut i,
                    "--trust-key",
                )?)?)
            }
            "--state-dir" => {
                state_dir = Some(PathBuf::from(next_val(args, &mut i, "--state-dir")?))
            }
            "--data-dir" => data_dir = Some(PathBuf::from(next_val(args, &mut i, "--data-dir")?)),
            "--url" => url = Some(next_str(args, &mut i, "--url")?),
            "--pid-file" => pid_file = Some(PathBuf::from(next_val(args, &mut i, "--pid-file")?)),
            "--systemd-user-unit" => {
                systemd_user_unit = Some(next_str(args, &mut i, "--systemd-user-unit")?)
            }
            "--allow-irreversible" => allow_irreversible = true,
            "--retry-rejected" => retry_rejected = true,
            other => bail!("unknown flag `{other}` for `erlkonig update apply`"),
        }
        i += 1;
    }

    if systemd_user_unit.is_some() && (pid_file.is_some() || !launch_args.is_empty()) {
        bail!("--systemd-user-unit cannot be combined with --pid-file or launch args after `--`");
    }
    let manifest =
        UpdateManifest::parse_toml(&fs::read_to_string(manifest_path.context("--manifest")?)?)?;
    let resolved_old_entrypoint = old_entrypoint.unwrap_or_else(|| manifest.entrypoint.clone());
    let opts = ApplyOptions {
        installed_path: installed.context("--installed")?,
        old_entrypoint: resolved_old_entrypoint,
        candidate_path: artifact.context("--artifact")?,
        manifest,
        trusted_keys,
        state_dir: state_dir.context("--state-dir")?,
        expected_target: HOST_TARGET.to_owned(),
        current_rollback_schema: CURRENT_ROLLBACK_SCHEMA,
        allow_irreversible,
        retry_rejected,
        drain_timeout: Duration::from_secs(600),
        startup_timeout: Duration::from_secs(600),
        stability_hold: Duration::from_secs(10),
        poll_interval: Duration::from_millis(250),
    };
    let outcome = if let Some(unit) = systemd_user_unit {
        if pid_file.is_some() || !launch_args.is_empty() {
            bail!("--systemd-user-unit cannot be combined with --pid-file or launch args after `--`");
        }
        let controller = SystemdUserOwnerController::new(
            data_dir.context("--data-dir")?,
            url.unwrap_or_default(),
            unit,
        )?;
        apply_update(&opts, &controller)?
    } else {
        let controller = LocalMcpOwnerController::new(
            data_dir.context("--data-dir")?,
            url.unwrap_or_default(),
            launch_args,
            pid_file,
        );
        apply_update(&opts, &controller)?
    };
    match outcome {
        UpdateOutcome::Updated {
            version,
            new_blake3,
            new_pid,
            node_id,
            ..
        } => {
            println!(
                "updated: version={version} pid={new_pid} node={node_id} blake3={}",
                &new_blake3[..12]
            );
            Ok(())
        }
        UpdateOutcome::RolledBack {
            version,
            rejected_blake3,
            reason,
            restored_pid,
            node_id,
        } => {
            bail!(
                "update {version} ({}) failed and rolled back cleanly to pid={restored_pid} node={node_id}: {reason}",
                &rejected_blake3[..12]
            )
        }
    }
}

fn cli_recover(args: &[OsString]) -> Result<()> {
    let mut state_dir: Option<PathBuf> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut url: Option<String> = None;
    let mut pid_file: Option<PathBuf> = None;
    let mut systemd_user_unit: Option<String> = None;
    let mut launch_args = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let tok = args[i].to_string_lossy();
        if tok == "--" {
            launch_args.extend_from_slice(&args[i + 1..]);
            break;
        }
        match tok.as_ref() {
            "--state-dir" => {
                state_dir = Some(PathBuf::from(next_val(args, &mut i, "--state-dir")?))
            }
            "--data-dir" => data_dir = Some(PathBuf::from(next_val(args, &mut i, "--data-dir")?)),
            "--url" => url = Some(next_str(args, &mut i, "--url")?),
            "--pid-file" => pid_file = Some(PathBuf::from(next_val(args, &mut i, "--pid-file")?)),
            "--systemd-user-unit" => {
                systemd_user_unit = Some(next_str(args, &mut i, "--systemd-user-unit")?)
            }
            other => bail!("unknown flag `{other}` for `erlkonig update recover`"),
        }
        i += 1;
    }

    let outcome = if let Some(unit) = systemd_user_unit {
        if pid_file.is_some() || !launch_args.is_empty() {
            bail!("--systemd-user-unit cannot be combined with --pid-file or launch args after `--`");
        }
        let controller = SystemdUserOwnerController::new(
            data_dir.context("--data-dir")?,
            url.unwrap_or_default(),
            unit,
        )?;
        recover_handover(
            &state_dir.context("--state-dir")?,
            &controller,
            Duration::from_secs(600),
            Duration::from_secs(600),
            Duration::from_secs(10),
            Duration::from_millis(250),
        )?
    } else {
        let controller = LocalMcpOwnerController::new(
            data_dir.context("--data-dir")?,
            url.unwrap_or_default(),
            launch_args,
            pid_file,
        );
        recover_handover(
            &state_dir.context("--state-dir")?,
            &controller,
            Duration::from_secs(600),
            Duration::from_secs(600),
            Duration::from_secs(10),
            Duration::from_millis(250),
        )?
    };
    println!("recover: {outcome:?}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use tempfile::tempdir;
    use triblespace::core::repo::pile::Pile;
    use triblespace::prelude::{BlobStorePut, blobencodings::UTF8String};

    fn make_exec(path: &Path, body: &str) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn pq_signer(seed: u8) -> (Signer, PublicKey) {
        let signer = Signer::ml_dsa_44_from_seed(&[seed; 32]).unwrap();
        let pk = parse_public_key_hex(&encode_public_key_hex(&signer.public_key())).unwrap();
        (signer, pk)
    }

    fn sample_workspaces() -> BTreeMap<String, WorkspaceSnapshot> {
        let mut m = BTreeMap::new();
        m.insert(
            "27869C87".to_owned(),
            WorkspaceSnapshot {
                label: "private".to_owned(),
                destination: Some("blake3:1111aaaa".to_owned()),
                roles: vec![("goals".to_owned(), "blake3:aaaa".to_owned())],
            },
        );
        m
    }

    struct MockController {
        running_pid: RefCell<Option<u32>>,
        next_pid: RefCell<u32>,
        node_id: String,
        workspaces: BTreeMap<String, WorkspaceSnapshot>,
        placement_failed: RefCell<bool>,
        stop_count: RefCell<usize>,
        start_count: RefCell<usize>,
        /// Predicate on installed file bytes: returns true if started binary stays healthy.
        healthy_if: Box<dyn Fn(&[u8]) -> bool>,
    }

    impl MockController {
        fn new(healthy_if: impl Fn(&[u8]) -> bool + 'static) -> Self {
            Self {
                running_pid: RefCell::new(Some(100)),
                next_pid: RefCell::new(200),
                node_id: "node-single-machine".to_owned(),
                workspaces: sample_workspaces(),
                placement_failed: RefCell::new(false),
                stop_count: RefCell::new(0),
                start_count: RefCell::new(0),
                healthy_if: Box::new(healthy_if),
            }
        }
    }

    impl OwnerController for MockController {
        fn inspect_owner(&self) -> Result<OwnerSnapshot> {
            let pid = self
                .running_pid
                .borrow()
                .ok_or_else(|| anyhow!("no owner running"))?;
            Ok(OwnerSnapshot {
                pid,
                node_id: self.node_id.clone(),
                workspaces: self.workspaces.clone(),
                services_running: true,
                placement_failed: *self.placement_failed.borrow(),
            })
        }

        fn stop_owner(&self, pid: u32, _timeout: Duration) -> Result<()> {
            assert_eq!(*self.running_pid.borrow(), Some(pid));
            *self.stop_count.borrow_mut() += 1;
            *self.running_pid.borrow_mut() = None;
            Ok(())
        }

        fn start_owner(&self, installed_entrypoint: &Path) -> Result<u32> {
            *self.start_count.borrow_mut() += 1;
            let bytes = fs::read(installed_entrypoint)?;
            let pid = *self.next_pid.borrow();
            *self.next_pid.borrow_mut() += 1;
            if (self.healthy_if)(&bytes) {
                *self.running_pid.borrow_mut() = Some(pid);
            } else {
                // Simulates an unhealthy candidate crashing immediately on first start.
                *self.running_pid.borrow_mut() = None;
            }
            Ok(pid)
        }

        fn is_pid_alive(&self, pid: u32) -> bool {
            *self.running_pid.borrow() == Some(pid)
        }
    }

    #[test]
    fn untrusted_or_tampered_candidate_is_refused_before_draining_owner() {
        let tmp = tempdir().unwrap();
        let installed = tmp.path().join("bin/erlkonig");
        let candidate = tmp.path().join("stage/erlkonig-v2");
        let state_dir = tmp.path().join("state");
        make_exec(&installed, "#!/bin/sh\necho v1\n");
        make_exec(&candidate, "#!/bin/sh\necho v2\n");

        let (trusted_signer, trusted_pk) = pq_signer(11);
        let (untrusted_signer, _) = pq_signer(22);

        // 1. Untrusted publisher key -> refused before drain.
        let untrusted_manifest = sign_artifact(
            &candidate,
            "0.2.0",
            HOST_TARGET,
            "",
            CURRENT_ROLLBACK_SCHEMA,
            &untrusted_signer,
        )
        .unwrap();
        let ctl = MockController::new(|_| true);
        let err = apply_update(
            &ApplyOptions {
                installed_path: installed.clone(),
                old_entrypoint: String::new(),
                candidate_path: candidate.clone(),
                manifest: untrusted_manifest,
                trusted_keys: vec![trusted_pk.clone()],
                state_dir: state_dir.clone(),
                expected_target: HOST_TARGET.to_owned(),
                current_rollback_schema: CURRENT_ROLLBACK_SCHEMA,
                allow_irreversible: false,
                retry_rejected: false,
                drain_timeout: Duration::from_secs(2),
                startup_timeout: Duration::from_secs(2),
                stability_hold: Duration::ZERO,
                poll_interval: Duration::from_millis(5),
            },
            &ctl,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("untrusted"), "{err:#}");
        assert_eq!(*ctl.stop_count.borrow(), 0, "owner must never be drained");

        // 2. Valid ML-DSA-44 signature, then 1-byte tamper -> refused before drain.
        let valid_manifest = sign_artifact(
            &candidate,
            "0.2.0",
            HOST_TARGET,
            "",
            CURRENT_ROLLBACK_SCHEMA,
            &trusted_signer,
        )
        .unwrap();
        make_exec(&candidate, "#!/bin/sh\necho v2-tampered\n");
        let err = apply_update(
            &ApplyOptions {
                installed_path: installed.clone(),
                old_entrypoint: String::new(),
                candidate_path: candidate.clone(),
                manifest: valid_manifest,
                trusted_keys: vec![trusted_pk.clone()],
                state_dir: state_dir.clone(),
                expected_target: HOST_TARGET.to_owned(),
                current_rollback_schema: CURRENT_ROLLBACK_SCHEMA,
                allow_irreversible: false,
                retry_rejected: false,
                drain_timeout: Duration::from_secs(2),
                startup_timeout: Duration::from_secs(2),
                stability_hold: Duration::ZERO,
                poll_interval: Duration::from_millis(5),
            },
            &ctl,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("tampered"), "{err:#}");
        assert_eq!(*ctl.stop_count.borrow(), 0);

        // 3. Incompatible rollback schema -> refused before drain.
        make_exec(&candidate, "#!/bin/sh\necho v2\n");
        let incompatible_manifest = sign_artifact(
            &candidate,
            "0.3.0",
            HOST_TARGET,
            "",
            CURRENT_ROLLBACK_SCHEMA + 1,
            &trusted_signer,
        )
        .unwrap();
        let err = apply_update(
            &ApplyOptions {
                installed_path: installed.clone(),
                old_entrypoint: String::new(),
                candidate_path: candidate.clone(),
                manifest: incompatible_manifest,
                trusted_keys: vec![trusted_pk],
                state_dir,
                expected_target: HOST_TARGET.to_owned(),
                current_rollback_schema: CURRENT_ROLLBACK_SCHEMA,
                allow_irreversible: false,
                retry_rejected: false,
                drain_timeout: Duration::from_secs(2),
                startup_timeout: Duration::from_secs(2),
                stability_hold: Duration::ZERO,
                poll_interval: Duration::from_millis(5),
            },
            &ctl,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("rollback schema"), "{err:#}");
        assert_eq!(*ctl.stop_count.borrow(), 0);
        assert_eq!(fs::read_to_string(&installed).unwrap(), "#!/bin/sh\necho v1\n");
    }

    #[test]
    fn unhealthy_signed_candidate_rolls_back_and_blocks_retry_loop() {
        let tmp = tempdir().unwrap();
        let installed = tmp.path().join("bin/erlkonig");
        let candidate = tmp.path().join("stage/erlkonig-bad");
        let state_dir = tmp.path().join("state");
        make_exec(&installed, "#!/bin/sh\necho GOOD_V1\n");
        make_exec(&candidate, "#!/bin/sh\necho BAD_V2\n");

        let (signer, pk) = pq_signer(33);
        let manifest = sign_artifact(
            &candidate,
            "0.2.0-bad",
            HOST_TARGET,
            "",
            CURRENT_ROLLBACK_SCHEMA,
            &signer,
        )
        .unwrap();

        let ctl = MockController::new(|bytes| bytes.windows(7).any(|w| w == b"GOOD_V1"));
        let opts = ApplyOptions {
            installed_path: installed.clone(),
            old_entrypoint: String::new(),
            candidate_path: candidate.clone(),
            manifest: manifest.clone(),
            trusted_keys: vec![pk],
            state_dir: state_dir.clone(),
            expected_target: HOST_TARGET.to_owned(),
            current_rollback_schema: CURRENT_ROLLBACK_SCHEMA,
            allow_irreversible: false,
            retry_rejected: false,
            drain_timeout: Duration::from_secs(2),
            startup_timeout: Duration::from_secs(2),
            stability_hold: Duration::ZERO,
            poll_interval: Duration::from_millis(5),
        };

        let outcome = apply_update(&opts, &ctl).unwrap();
        match outcome {
            UpdateOutcome::RolledBack {
                version,
                rejected_blake3,
                restored_pid,
                node_id,
                ..
            } => {
                assert_eq!(version, "0.2.0-bad");
                assert_eq!(rejected_blake3, manifest.artifact_blake3);
                assert_eq!(restored_pid, 201);
                assert_eq!(node_id, "node-single-machine");
            }
            other => panic!("expected RolledBack, got {other:?}"),
        }
        assert_eq!(fs::read_to_string(&installed).unwrap(), "#!/bin/sh\necho GOOD_V1\n");
        assert!(load_pending_handover(&state_dir).unwrap().is_none());

        // Second attempt with exact same bad candidate must refuse BEFORE draining!
        let stops_before = *ctl.stop_count.borrow();
        let err = apply_update(&opts, &ctl).unwrap_err();
        assert!(format!("{err:#}").contains("previously failed update"), "{err:#}");
        assert_eq!(*ctl.stop_count.borrow(), stops_before);
    }

    #[test]
    fn interrupted_handover_after_swap_recovers_single_machine_without_peer() {
        let tmp = tempdir().unwrap();
        let installed = tmp.path().join("bin/erlkonig");
        let state_dir = tmp.path().join("state");
        ensure_private_dir(&state_dir).unwrap();
        let exchange_slot = state_dir.join(EXCHANGE_DIR).join(EXCHANGE_SLOT_NAME);
        // Simulate crash right after atomic swap: BAD_V2 sits at installed, GOOD_V1 sits in exchange_slot.
        make_exec(&installed, "#!/bin/sh\necho BAD_V2\n");
        make_exec(&exchange_slot, "#!/bin/sh\necho GOOD_V1\n");
        let old_blake3 = hex::encode(hash_artifact_tree(&exchange_slot).unwrap());
        let new_blake3 = hex::encode(hash_artifact_tree(&installed).unwrap());

        let journal = PendingHandover {
            phase: HandoverPhase::Swapped,
            installed_path: installed.to_string_lossy().into_owned(),
            exchange_path: exchange_slot.to_string_lossy().into_owned(),
            old_entrypoint: String::new(),
            entrypoint: String::new(),
            old_blake3,
            new_blake3: new_blake3.clone(),
            new_version: "0.2.0-interrupted".to_owned(),
            expected_node_id: "node-single-machine".to_owned(),
            rollback_compatible: true,
            allow_placement_failed: false,
            started_at_tai: now_tai_string(),
        };
        write_atomic_toml(&state_dir.join(PENDING_HANDOVER_FILE), &journal).unwrap();

        let ctl = MockController::new(|bytes| bytes.windows(7).any(|w| w == b"GOOD_V1"));
        *ctl.running_pid.borrow_mut() = None; // crashed with no owner alive

        let outcome = recover_handover(
            &state_dir,
            &ctl,
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::ZERO,
            Duration::from_millis(5),
        )
        .unwrap();
        match outcome {
            RecoveryOutcome::RestoredPrevious {
                rejected_version,
                rejected_blake3,
                restored_pid,
                node_id,
            } => {
                assert_eq!(rejected_version, "0.2.0-interrupted");
                assert_eq!(rejected_blake3, new_blake3);
                assert_eq!(restored_pid, 200);
                assert_eq!(node_id, "node-single-machine");
            }
            other => panic!("expected RestoredPrevious, got {other:?}"),
        }
        assert_eq!(fs::read_to_string(&installed).unwrap(), "#!/bin/sh\necho GOOD_V1\n");
        assert!(load_pending_handover(&state_dir).unwrap().is_none());
        let rejected = load_rejected_store(&state_dir).unwrap();
        assert_eq!(rejected.rejected.len(), 1);
        assert_eq!(rejected.rejected[0].artifact_blake3, new_blake3);
    }

    #[test]
    fn directory_bundle_swaps_atomically_and_refuses_escaping_symlink() {
        let tmp = tempdir().unwrap();
        let bad_bundle = tmp.path().join("Bad.app");
        fs::create_dir_all(bad_bundle.join("Contents/MacOS")).unwrap();
        make_exec(&bad_bundle.join("Contents/MacOS/erlkonig"), "#!/bin/sh\necho ok\n");
        std::os::unix::fs::symlink("../../../etc/passwd", bad_bundle.join("Contents/MacOS/escape"))
            .unwrap();
        let err = hash_artifact_tree(&bad_bundle).unwrap_err();
        assert!(format!("{err:#}").contains("escaping update bundle"), "{err:#}");

        // Valid bundle with internal relative symlink swaps atomically and updates cleanly.
        let installed = tmp.path().join("Erlkonig.app");
        let candidate = tmp.path().join("Candidate.app");
        let state_dir = tmp.path().join("state");
        make_exec(&installed.join("Contents/MacOS/erlkonig"), "#!/bin/sh\necho BUNDLE_V1\n");
        make_exec(&candidate.join("Contents/MacOS/erlkonig"), "#!/bin/sh\necho BUNDLE_V2\n");
        std::os::unix::fs::symlink("erlkonig", candidate.join("Contents/MacOS/erlkonig-link"))
            .unwrap();

        let (signer, pk) = pq_signer(44);
        let manifest = sign_artifact(
            &candidate,
            "0.2.0-bundle",
            HOST_TARGET,
            "Contents/MacOS/erlkonig",
            CURRENT_ROLLBACK_SCHEMA,
            &signer,
        )
        .unwrap();

        let ctl = MockController::new(|_| true);
        let outcome = apply_update(
            &ApplyOptions {
                installed_path: installed.clone(),
                old_entrypoint: "Contents/MacOS/erlkonig".to_owned(),
                candidate_path: candidate,
                manifest,
                trusted_keys: vec![pk],
                state_dir: state_dir.clone(),
                expected_target: HOST_TARGET.to_owned(),
                current_rollback_schema: CURRENT_ROLLBACK_SCHEMA,
                allow_irreversible: false,
                retry_rejected: false,
                drain_timeout: Duration::from_secs(2),
                startup_timeout: Duration::from_secs(2),
                stability_hold: Duration::ZERO,
                poll_interval: Duration::from_millis(5),
            },
            &ctl,
        )
        .unwrap();
        assert!(matches!(outcome, UpdateOutcome::Updated { version, .. } if version == "0.2.0-bundle"));
        assert_eq!(
            fs::read_to_string(installed.join("Contents/MacOS/erlkonig")).unwrap(),
            "#!/bin/sh\necho BUNDLE_V2\n"
        );
        // Retained rollback bundle holds exact v1.
        assert_eq!(
            fs::read_to_string(
                state_dir
                    .join(EXCHANGE_DIR)
                    .join(EXCHANGE_SLOT_NAME)
                    .join("Contents/MacOS/erlkonig")
            )
            .unwrap(),
            "#!/bin/sh\necho BUNDLE_V1\n"
        );
    }

    /// Real-process single-machine end-to-end test: spawns actual child OS processes
    /// serving a live loopback status socket over a real TribleSpace `self.pile`,
    /// proves automatic rollback of a signed crashing v2 without touching the pile,
    /// blocks retry of the bad digest, then proves clean v1 -> v2 handover with preserved data.
    #[test]
    fn real_os_process_self_update_and_rollback_preserves_pile() {
        let tmp = tempdir().unwrap();
        let pile_path = tmp.path().join("self.pile");
        {
            File::create(&pile_path).unwrap();
            let mut pile = Pile::open(&pile_path).unwrap();
            let blob: Blob<UTF8String> =
                Blob::new(Bytes::from_source(b"preserved-customer-note".to_vec()));
            let _ = pile.put::<UTF8String, _>(blob).unwrap();
            pile.flush().unwrap();
            pile.close().unwrap();
        }
        let pile_len_before = fs::metadata(&pile_path).unwrap().len();
        assert!(pile_len_before > 0);

        // Allocate an ephemeral free loopback port.
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };

        let installed = tmp.path().join("app/erlkonig");
        let bad_v2 = tmp.path().join("stage/erlkonig-bad");
        let good_v2 = tmp.path().join("stage/erlkonig-good");
        let state_dir = tmp.path().join("state");

        // Real executable scripts that bind the TCP port, verify the pile exists and is non-empty,
        // print `PID NODE VERSION PILE_LEN`, and exit cleanly on SIGTERM.
        let server_script = |ver: &str| {
            r#"#!/usr/bin/env python3
import os, signal, socket, sys
port = int(sys.argv[1])
pile = sys.argv[2]
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(('127.0.0.1', port))
s.listen(8)
s.settimeout(0.1)
stop = False
def on_term(*_):
    global stop
    stop = True
signal.signal(signal.SIGTERM, on_term)
while not stop:
    try:
        c, _ = s.accept()
        sz = os.path.getsize(pile)
        c.sendall(f'{os.getpid()} node-real __VER__ {sz}\n'.encode())
        c.close()
    except socket.timeout:
        pass
s.close()
"#
            .replace("__VER__", ver)
        };
        make_exec(&installed, &server_script("v1"));
        make_exec(&bad_v2, "#!/bin/sh\nexit 42\n");
        make_exec(&good_v2, &server_script("v2"));

        struct RealProcessController {
            port: u16,
            pile_path: PathBuf,
            children: RefCell<Vec<std::process::Child>>,
        }
        impl Drop for RealProcessController {
            fn drop(&mut self) {
                for child in self.children.borrow_mut().iter_mut() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        impl OwnerController for RealProcessController {
            fn inspect_owner(&self) -> Result<OwnerSnapshot> {
                let stream = std::net::TcpStream::connect(("127.0.0.1", self.port))?;
                stream.set_read_timeout(Some(Duration::from_secs(1)))?;
                let mut line = String::new();
                BufReader::new(stream).read_line(&mut line)?;
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() != 4 {
                    bail!("unexpected status line: {line:?}");
                }
                let pid: u32 = parts[0].parse()?;
                let node_id = parts[1].to_owned();
                let pile_sz = parts[3].to_owned();
                let mut workspaces = BTreeMap::new();
                workspaces.insert(
                    "ws-customer".to_owned(),
                    WorkspaceSnapshot {
                        label: "private".to_owned(),
                        destination: None,
                        roles: vec![("pile_bytes".to_owned(), pile_sz)],
                    },
                );
                Ok(OwnerSnapshot {
                    pid,
                    node_id,
                    workspaces,
                    services_running: true,
                    placement_failed: false,
                })
            }
            fn stop_owner(&self, pid: u32, timeout: Duration) -> Result<()> {
                let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
                if rc != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
                    bail!("SIGTERM failed");
                }
                let deadline = Instant::now() + timeout;
                loop {
                    let exited = {
                        let mut list = self.children.borrow_mut();
                        let mut done = false;
                        for child in list.iter_mut() {
                            if child.id() == pid && child.try_wait()?.is_some() {
                                done = true;
                            }
                        }
                        done
                    };
                    if exited || !self.is_pid_alive(pid) {
                        return Ok(());
                    }
                    if Instant::now() >= deadline {
                        bail!("timed out stopping pid {pid}");
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
            fn start_owner(&self, installed_entrypoint: &Path) -> Result<u32> {
                let child = Command::new(installed_entrypoint)
                    .arg(self.port.to_string())
                    .arg(&self.pile_path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::inherit())
                    .spawn()?;
                let pid = child.id();
                self.children.borrow_mut().push(child);
                Ok(pid)
            }
            fn is_pid_alive(&self, pid: u32) -> bool {
                for child in self.children.borrow_mut().iter_mut() {
                    if child.id() == pid {
                        return matches!(child.try_wait(), Ok(None));
                    }
                }
                unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
            }
        }

        let ctl = RealProcessController {
            port,
            pile_path: pile_path.clone(),
            children: RefCell::new(Vec::new()),
        };
        let v1_pid = ctl.start_owner(&installed).unwrap();
        let before = wait_owner_healthy(
            &ctl,
            v1_pid,
            "node-real",
            None,
            false,
            Duration::from_secs(5),
            Duration::from_millis(50),
            Duration::from_millis(25),
        )
        .unwrap();
        assert_eq!(before.pid, v1_pid);

        let (signer, pk) = pq_signer(55);
        let bad_manifest = sign_artifact(
            &bad_v2,
            "0.2.0-crash",
            HOST_TARGET,
            "",
            CURRENT_ROLLBACK_SCHEMA,
            &signer,
        )
        .unwrap();
        let good_manifest = sign_artifact(
            &good_v2,
            "0.2.1-good",
            HOST_TARGET,
            "",
            CURRENT_ROLLBACK_SCHEMA,
            &signer,
        )
        .unwrap();

        // Step A: Signed crashing v2 rolls back automatically to v1 with pile preserved.
        let bad_opts = ApplyOptions {
            installed_path: installed.clone(),
            old_entrypoint: String::new(),
            candidate_path: bad_v2,
            manifest: bad_manifest,
            trusted_keys: vec![pk.clone()],
            state_dir: state_dir.clone(),
            expected_target: HOST_TARGET.to_owned(),
            current_rollback_schema: CURRENT_ROLLBACK_SCHEMA,
            allow_irreversible: false,
            retry_rejected: false,
            drain_timeout: Duration::from_secs(5),
            startup_timeout: Duration::from_secs(5),
            stability_hold: Duration::from_millis(100),
            poll_interval: Duration::from_millis(25),
        };
        let rolled = apply_update(&bad_opts, &ctl).unwrap();
        assert!(matches!(rolled, UpdateOutcome::RolledBack { version, .. } if version == "0.2.0-crash"));
        assert_eq!(fs::metadata(&pile_path).unwrap().len(), pile_len_before);
        // Retry of exact same bad digest is blocked before draining.
        assert!(apply_update(&bad_opts, &ctl).is_err());

        // Step B: Signed healthy v2 updates cleanly, preserves pile, and retains v1 backup.
        let good_opts = ApplyOptions {
            installed_path: installed.clone(),
            old_entrypoint: String::new(),
            candidate_path: good_v2,
            manifest: good_manifest,
            trusted_keys: vec![pk],
            state_dir: state_dir.clone(),
            expected_target: HOST_TARGET.to_owned(),
            current_rollback_schema: CURRENT_ROLLBACK_SCHEMA,
            allow_irreversible: false,
            retry_rejected: false,
            drain_timeout: Duration::from_secs(5),
            startup_timeout: Duration::from_secs(5),
            stability_hold: Duration::from_millis(100),
            poll_interval: Duration::from_millis(25),
        };
        let updated = apply_update(&good_opts, &ctl).unwrap();
        match updated {
            UpdateOutcome::Updated {
                version,
                new_pid,
                node_id,
                ..
            } => {
                assert_eq!(version, "0.2.1-good");
                assert_eq!(node_id, "node-real");
                assert!(ctl.is_pid_alive(new_pid));
            }
            other => panic!("expected Updated, got {other:?}"),
        }
        assert_eq!(fs::metadata(&pile_path).unwrap().len(), pile_len_before);
        let receipt = load_last_update(&state_dir).unwrap().unwrap();
        assert_eq!(receipt.version, "0.2.1-good");
        assert!(Path::new(&receipt.previous_backup_path).exists());
    }

    #[test]
    fn cli_sign_verify_and_status_round_trip() {
        let tmp = tempdir().unwrap();
        let seed_file = tmp.path().join("pub.seed");
        fs::write(&seed_file, hex::encode([0x42u8; 32])).unwrap();
        let bin = tmp.path().join("erlkonig-cand");
        make_exec(&bin, "#!/bin/sh\necho ok\n");
        let manifest_path = tmp.path().join("manifest.toml");
        let state_dir = tmp.path().join("state");

        let os = |xs: &[&str]| xs.iter().map(OsString::from).collect::<Vec<_>>();
        run_update_command(os(&[
            "sign",
            "--artifact",
            bin.to_str().unwrap(),
            "--version",
            "0.2.5",
            "--seed-file",
            seed_file.to_str().unwrap(),
            "--out",
            manifest_path.to_str().unwrap(),
        ]))
        .unwrap();

        let manifest = UpdateManifest::parse_toml(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        run_update_command(os(&[
            "verify",
            "--artifact",
            bin.to_str().unwrap(),
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--trust-key",
            &manifest.public_key,
            "--state-dir",
            state_dir.to_str().unwrap(),
        ]))
        .unwrap();

        // Tamper 1 byte -> CLI verify refuses loudly.
        make_exec(&bin, "#!/bin/sh\necho tampered\n");
        let err = run_update_command(os(&[
            "verify",
            "--artifact",
            bin.to_str().unwrap(),
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--trust-key",
            &manifest.public_key,
        ]))
        .unwrap_err();
        assert!(format!("{err:#}").contains("tampered"), "{err:#}");

        run_update_command(os(&["status", "--state-dir", state_dir.to_str().unwrap()])).unwrap();
    }

    #[test]
    fn local_mcp_controller_reaps_crashed_child_immediately() {
        let tmp = tempdir().unwrap();
        let crash_bin = tmp.path().join("crash-fast");
        make_exec(&crash_bin, "#!/bin/sh\nexit 17\n");
        let pid_dir = tmp.path().join("shared-dir");
        fs::create_dir_all(&pid_dir).unwrap();
        fs::set_permissions(&pid_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let pid_file = pid_dir.join("owner.pid");

        let ctl = LocalMcpOwnerController::new(
            tmp.path().join("data"),
            "http://127.0.0.1:41773/".to_owned(),
            vec![],
            Some(pid_file.clone()),
        );
        let pid = ctl.start_owner(&crash_bin).unwrap();
        // F4: parent directory mode of owner_pid_file must never be mutated to 0700.
        assert_eq!(fs::metadata(&pid_dir).unwrap().permissions().mode() & 0o777, 0o755);

        // F1: crashed direct child is reaped promptly instead of lingering as a zombie.
        let deadline = Instant::now() + Duration::from_secs(2);
        while ctl.is_pid_alive(pid) {
            assert!(
                Instant::now() < deadline,
                "crashed child {pid} lingered as unreaped zombie"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // stop_owner on an already-reaped crashed child returns Ok immediately.
        ctl.stop_owner(pid, Duration::from_millis(200)).unwrap();
    }

    #[test]
    fn parse_config_inspect_respects_maintenance_enabled_setting() {
        let maint_off_doc = json!({
            "node_id": "node-maint-off",
            "owner_pid": 4242,
            "settings": { "maintenance_enabled": false },
            "runtime": {
                "services": "running",
                "sync_running": true,
                "maintenance_running": false,
                "session_failed": false,
                "zooid_placement_failed": false,
                "zooid_placement_provision_lost": false,
                "zooid_placement_lost_runs": 0
            },
            "workspaces": []
        });
        let snap_off = parse_config_inspect_snapshot(&maint_off_doc, None).unwrap();
        assert!(
            snap_off.services_running,
            "maintenance_enabled=false must allow maintenance_running=false"
        );

        let maint_on_stopped_doc = json!({
            "node_id": "node-maint-on",
            "owner_pid": 4242,
            "settings": { "maintenance_enabled": true },
            "runtime": {
                "services": "running",
                "sync_running": true,
                "maintenance_running": false,
                "session_failed": false,
                "zooid_placement_failed": false,
                "zooid_placement_provision_lost": false,
                "zooid_placement_lost_runs": 0
            },
            "workspaces": []
        });
        let snap_on = parse_config_inspect_snapshot(&maint_on_stopped_doc, None).unwrap();
        assert!(
            !snap_on.services_running,
            "maintenance_enabled=true must require maintenance_running=true"
        );
    }

    #[test]
    fn local_mcp_controller_detaches_child_into_own_session_while_reaping() {
        let dir = tempdir().unwrap();
        let ctrl = LocalMcpOwnerController::new(
            dir.path().to_path_buf(),
            "http://127.0.0.1:1/".to_owned(),
            vec![OsString::from("-c"), OsString::from("sleep 10")],
            None,
        );
        let pid = ctrl.start_owner(Path::new("/bin/sh")).unwrap();
        assert!(ctrl.is_pid_alive(pid));
        let sid = unsafe { libc::getsid(pid as libc::pid_t) };
        assert_eq!(
            sid, pid as libc::pid_t,
            "spawned owner must be its own session leader (setsid)"
        );
        ctrl.stop_owner(pid, Duration::from_secs(5)).unwrap();
        assert!(!ctrl.is_pid_alive(pid));
    }

    #[test]
    fn parse_config_inspect_prefers_owner_pid_and_uses_role_id() {
        let doc = json!({
            "node_id": "node-abc",
            "owner_pid": 4242,
            "runtime": {
                "services": "running",
                "sync_running": true,
                "maintenance_running": true,
                "session_failed": false,
                "zooid_placement_failed": false,
                "zooid_placement_provision_lost": false,
                "zooid_placement_lost_runs": 0
            },
            "workspaces": [{
                "workspace": "WS1",
                "label": "private",
                "roles": [
                    {"role": "goals", "role_id": "ROLE_GOALS_HEX", "root": "blake3:1111"},
                    {"role": null, "role_id": "CUSTOM_OPAQUE_A", "root": "blake3:2222"},
                    {"role": null, "role_id": "CUSTOM_OPAQUE_B", "root": "blake3:3333"}
                ]
            }]
        });
        // F2: live owner_pid (4242) beats stale fallback_pid (9999).
        let snap = parse_config_inspect_snapshot(&doc, Some(9999)).unwrap();
        assert_eq!(snap.pid, 4242);
        // F5: opaque role_id keeps custom null-named roles distinct.
        let ws = &snap.workspaces["WS1"];
        assert_eq!(
            &ws.roles,
            &vec![
                ("CUSTOM_OPAQUE_A".to_owned(), "blake3:2222".to_owned()),
                ("CUSTOM_OPAQUE_B".to_owned(), "blake3:3333".to_owned()),
                ("ROLE_GOALS_HEX".to_owned(), "blake3:1111".to_owned()),
            ]
        );
    }

    #[test]
    fn rollback_restarts_old_entrypoint_and_refuses_identical_digest_and_nul() {
        let tmp = tempdir().unwrap();
        let installed = tmp.path().join("Old.app");
        let candidate = tmp.path().join("New.app");
        let state_dir = tmp.path().join("state");
        make_exec(&installed.join("bin/old-erlkonig"), "#!/bin/sh\necho OLD_OK\n");
        make_exec(&candidate.join("bin/new-erlkonig"), "#!/bin/sh\necho NEW_BAD\n");

        let (signer, pk) = pq_signer(66);

        // F5: NUL byte in version/entrypoint is rejected on sign and verify.
        let nul_err = sign_artifact(
            &candidate,
            "0.2\0evil",
            HOST_TARGET,
            "bin/new-erlkonig",
            CURRENT_ROLLBACK_SCHEMA,
            &signer,
        )
        .unwrap_err();
        assert!(format!("{nul_err:#}").contains("NUL"), "{nul_err:#}");

        // F3a: Identical digest update is refused BEFORE staging or draining.
        let same_manifest = sign_artifact(
            &installed,
            "0.1.0-same",
            HOST_TARGET,
            "bin/old-erlkonig",
            CURRENT_ROLLBACK_SCHEMA,
            &signer,
        )
        .unwrap();
        let ctl = MockController::new(|bytes| bytes.windows(6).any(|w| w == b"OLD_OK"));
        let err = apply_update(
            &ApplyOptions {
                installed_path: installed.clone(),
                old_entrypoint: "bin/old-erlkonig".to_owned(),
                candidate_path: installed.clone(),
                manifest: same_manifest,
                trusted_keys: vec![pk.clone()],
                state_dir: state_dir.clone(),
                expected_target: HOST_TARGET.to_owned(),
                current_rollback_schema: CURRENT_ROLLBACK_SCHEMA,
                allow_irreversible: false,
                retry_rejected: false,
                drain_timeout: Duration::from_secs(2),
                startup_timeout: Duration::from_secs(2),
                stability_hold: Duration::ZERO,
                poll_interval: Duration::from_millis(5),
            },
            &ctl,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("no-op update"), "{err:#}");
        assert_eq!(*ctl.stop_count.borrow(), 0);

        // F3b: Unhealthy bundle with CHANGED relative entrypoint rolls back and restarts `bin/old-erlkonig`.
        let bad_new_manifest = sign_artifact(
            &candidate,
            "0.2.0-new-layout",
            HOST_TARGET,
            "bin/new-erlkonig",
            CURRENT_ROLLBACK_SCHEMA,
            &signer,
        )
        .unwrap();
        let outcome = apply_update(
            &ApplyOptions {
                installed_path: installed.clone(),
                old_entrypoint: "bin/old-erlkonig".to_owned(),
                candidate_path: candidate,
                manifest: bad_new_manifest,
                trusted_keys: vec![pk],
                state_dir,
                expected_target: HOST_TARGET.to_owned(),
                current_rollback_schema: CURRENT_ROLLBACK_SCHEMA,
                allow_irreversible: false,
                retry_rejected: false,
                drain_timeout: Duration::from_secs(2),
                startup_timeout: Duration::from_secs(2),
                stability_hold: Duration::ZERO,
                poll_interval: Duration::from_millis(5),
            },
            &ctl,
        )
        .unwrap();
        assert!(matches!(outcome, UpdateOutcome::RolledBack { version, .. } if version == "0.2.0-new-layout"));
        assert!(installed.join("bin/old-erlkonig").exists());
    }

    #[test]
    fn local_update_inspection_verifies_defers_rejects_and_detects_pending_handover() {
        let dir = tempdir().unwrap();
        let state_dir = default_state_dir(dir.path());
        assert_eq!(inspect_local_update(&state_dir, None), LocalUpdateState::None);

        let (signer, _pk) = pq_signer(11);
        let key_hex = encode_public_key_hex(&signer.public_key());
        paths::ensure_private_dir(&state_dir).unwrap();
        let staged = staged_dir(&state_dir);
        fs::create_dir_all(&staged).unwrap();
        let cand_path = staged.join(STAGED_CANDIDATE_NAME);
        make_exec(&cand_path, "#!/bin/sh\necho v2\n");
        let manifest = sign_artifact(
            &cand_path,
            "0.9.0",
            HOST_TARGET,
            "",
            CURRENT_ROLLBACK_SCHEMA,
            &signer,
        )
        .unwrap();
        fs::write(staged.join(STAGED_MANIFEST_FILE), manifest.to_toml_string().unwrap()).unwrap();

        // Missing trusted-keys.txt -> fail closed.
        assert_eq!(inspect_local_update(&state_dir, None), LocalUpdateState::None);

        // Wrong trusted key -> fail closed.
        let (other_signer, _) = pq_signer(22);
        fs::write(
            trusted_keys_path(&state_dir),
            format!("# comment
{}
", encode_public_key_hex(&other_signer.public_key())),
        )
        .unwrap();
        assert_eq!(inspect_local_update(&state_dir, None), LocalUpdateState::None);

        // Matching trusted key -> Ready.
        fs::write(trusted_keys_path(&state_dir), format!("{key_hex}\n")).unwrap();
        match inspect_local_update(&state_dir, None) {
            LocalUpdateState::Ready(s) => {
                assert_eq!(s.verified.version, "0.9.0");
                assert_eq!(s.verified.artifact_blake3, manifest.artifact_blake3);
                assert_eq!(s.trusted_keys_hex, vec![key_hex.clone()]);
            }
            other => panic!("expected Ready, got {other:?}"),
        }

        // Same current digest -> None (already installed).
        assert_eq!(
            inspect_local_update(&state_dir, Some(&manifest.artifact_blake3)),
            LocalUpdateState::None
        );

        // Defer exact digest -> Deferred.
        defer_candidate(&state_dir, &manifest.artifact_blake3, "0.9.0").unwrap();
        assert_eq!(
            inspect_local_update(&state_dir, None),
            LocalUpdateState::Deferred {
                version: "0.9.0".to_owned(),
                artifact_blake3: manifest.artifact_blake3.clone(),
            }
        );

        // A newer candidate digest is immediately Ready even though 0.9.0 is deferred.
        make_exec(&cand_path, "#!/bin/sh
echo v2.1
");
        let manifest2 = sign_artifact(
            &cand_path,
            "0.9.1",
            HOST_TARGET,
            "",
            CURRENT_ROLLBACK_SCHEMA,
            &signer,
        )
        .unwrap();
        fs::write(staged.join(STAGED_MANIFEST_FILE), manifest2.to_toml_string().unwrap()).unwrap();
        assert!(matches!(
            inspect_local_update(&state_dir, None),
            LocalUpdateState::Ready(s) if s.verified.version == "0.9.1"
        ));

        // Rejected digest -> Rejected.
        record_rejected_update(&state_dir, &manifest2.artifact_blake3, "0.9.1", "crashed on boot")
            .unwrap();
        assert_eq!(
            inspect_local_update(&state_dir, None),
            LocalUpdateState::Rejected {
                version: "0.9.1".to_owned(),
                artifact_blake3: manifest2.artifact_blake3.clone(),
                reason: "crashed on boot".to_owned(),
            }
        );

        // Already-installed last_update receipt suppresses the matching staged candidate (F1).
        write_atomic_toml(
            &state_dir.join(LAST_UPDATE_FILE),
            &LastUpdateReceipt {
                version: "0.9.1".into(),
                old_blake3: "aa".repeat(32),
                new_blake3: manifest2.artifact_blake3.clone(),
                installed_path: "/opt/erlkonig".into(),
                previous_backup_path: "/tmp/prev".into(),
                node_id: "node1".into(),
                completed_at_tai: now_tai_string(),
            },
        )
        .unwrap();
        assert_eq!(inspect_local_update(&state_dir, None), LocalUpdateState::None);
        let _ = fs::remove_file(state_dir.join(LAST_UPDATE_FILE));

        // Pending handover takes priority over everything else.
        let pending = PendingHandover {
            phase: HandoverPhase::Swapped,
            installed_path: "/opt/erlkonig".into(),
            exchange_path: "/tmp/prev".into(),
            old_entrypoint: String::new(),
            entrypoint: String::new(),
            old_blake3: "aa".repeat(32),
            new_blake3: manifest2.artifact_blake3.clone(),
            new_version: "0.9.1".into(),
            expected_node_id: "node1".into(),
            rollback_compatible: true,
            allow_placement_failed: false,
            started_at_tai: now_tai_string(),
        };
        write_atomic_toml(&state_dir.join(PENDING_HANDOVER_FILE), &pending).unwrap();
        assert_eq!(
            inspect_local_update(&state_dir, None),
            LocalUpdateState::PendingHandover(pending)
        );
    }

    #[test]
    fn detect_installed_target_handles_macos_app_bundle_and_single_binary() {
        let mac_exe = Path::new("/Applications/Erlkonig.app/Contents/MacOS/erlkonig");
        let (installed, ep) = detect_installed_target(mac_exe);
        assert_eq!(installed, PathBuf::from("/Applications/Erlkonig.app"));
        assert_eq!(ep, "Contents/MacOS/erlkonig");

        let linux_exe = Path::new("/usr/local/bin/erlkonig");
        let (installed, ep) = detect_installed_target(linux_exe);
        assert_eq!(installed, PathBuf::from("/usr/local/bin/erlkonig"));
        assert_eq!(ep, "");

        let dir = tempdir().unwrap();
        let staged = StagedCandidate {
            manifest_path: dir.path().join("manifest.toml"),
            candidate_path: dir.path().join("candidate"),
            trusted_keys_hex: vec!["deadbeef".into()],
            verified: VerifiedCandidate {
                version: "0.9.0".into(),
                target: HOST_TARGET.into(),
                entrypoint: "Contents/MacOS/erlkonig".into(),
                artifact_blake3: "11".repeat(32),
                compatible_rollback_schema: CURRENT_ROLLBACK_SCHEMA,
                signer_key_hex: "deadbeef".into(),
            },
        };
        let extra = vec!["gui".to_owned(), "--data-dir".to_owned(), "/tmp/data".to_owned()];
        let apply = build_apply_args(
            dir.path(),
            Path::new("/Applications/Erlkonig.app"),
            "Contents/MacOS/erlkonig",
            &staged,
            Path::new("/tmp/data"),
            "http://127.0.0.1:41234/",
            &extra,
        );
        assert_eq!(&apply[..2], &["update", "apply"]);
        assert!(apply.windows(2).any(|w| w == ["--old-entrypoint", "Contents/MacOS/erlkonig"]));
        assert!(apply.windows(2).any(|w| w == ["--trust-key", "deadbeef"]));
        assert!(apply.windows(2).any(|w| w == ["--url", "http://127.0.0.1:41234/"]));
        assert_eq!(&apply[apply.len() - 4..], &["--", "gui", "--data-dir", "/tmp/data"]);

        let recover = build_recover_args(
            dir.path(),
            Path::new("/tmp/data"),
            "http://127.0.0.1:41234/",
            &extra,
        );
        assert_eq!(&recover[..2], &["update", "recover"]);
        assert_eq!(&recover[recover.len() - 4..], &["--", "gui", "--data-dir", "/tmp/data"]);
    }

    #[test]
    fn stage_local_candidate_copies_and_atomically_replaces_bundle_preserving_verification() {
        let dir = tempdir().unwrap();
        let state_dir = default_state_dir(dir.path());
        let (signer, pk) = pq_signer(31);
        let key_hex = encode_public_key_hex(&signer.public_key());

        // Stage a directory bundle (.app style) v1, then replace atomically with v2.
        let bundle_v1 = dir.path().join("Erlkonig-v1.app");
        make_exec(&bundle_v1.join("Contents/MacOS/erlkonig"), "#!/bin/sh\necho v1\n");
        fs::write(bundle_v1.join("Contents/Info.plist"), "<plist>v1</plist>").unwrap();
        let m1 = sign_artifact(
            &bundle_v1,
            "0.8.0",
            HOST_TARGET,
            "Contents/MacOS/erlkonig",
            CURRENT_ROLLBACK_SCHEMA,
            &signer,
        )
        .unwrap();
        let v1 = stage_local_candidate(
            &state_dir,
            &bundle_v1,
            &m1,
            &[pk.clone()],
            HOST_TARGET,
            CURRENT_ROLLBACK_SCHEMA,
            false,
            false,
        )
        .unwrap();
        assert_eq!(v1.version, "0.8.0");
        fs::write(trusted_keys_path(&state_dir), format!("{key_hex}\n")).unwrap();
        assert!(matches!(
            inspect_local_update(&state_dir, None),
            LocalUpdateState::Ready(s) if s.verified.version == "0.8.0"
        ));

        // Now atomically replace with v2 bundle and verify staging-tmp is cleaned up.
        let bundle_v2 = dir.path().join("Erlkonig-v2.app");
        make_exec(&bundle_v2.join("Contents/MacOS/erlkonig"), "#!/bin/sh\necho v2\n");
        fs::write(bundle_v2.join("Contents/Info.plist"), "<plist>v2</plist>").unwrap();
        let m2 = sign_artifact(
            &bundle_v2,
            "0.9.0",
            HOST_TARGET,
            "Contents/MacOS/erlkonig",
            CURRENT_ROLLBACK_SCHEMA,
            &signer,
        )
        .unwrap();
        stage_local_candidate(
            &state_dir,
            &bundle_v2,
            &m2,
            &[pk],
            HOST_TARGET,
            CURRENT_ROLLBACK_SCHEMA,
            false,
            false,
        )
        .unwrap();
        assert!(fs::read_dir(&state_dir).unwrap().filter_map(Result::ok).all(|e| !e.file_name().to_string_lossy().starts_with(STAGING_TMP_PREFIX)));
        assert!(matches!(
            inspect_local_update(&state_dir, None),
            LocalUpdateState::Ready(s) if s.verified.version == "0.9.0" && s.verified.artifact_blake3 == m2.artifact_blake3
        ));
    }

    #[test]
    fn fetch_and_stage_verifies_manifest_before_download_bounds_size_rejects_tamper_and_stages_valid() {
        use std::io::Write;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        let dir = tempdir().unwrap();
        let state_dir = default_state_dir(dir.path());
        let (signer, pk) = pq_signer(41);
        let (untrusted_signer, _) = pq_signer(42);
        let key_hex = encode_public_key_hex(&signer.public_key());

        let good_bin = dir.path().join("good_bin");
        let good_bytes = b"#!/bin/sh\necho signed-v0.9.5\n".to_vec();
        make_exec(&good_bin, std::str::from_utf8(&good_bytes).unwrap());

        let good_manifest = sign_artifact(
            &good_bin,
            "0.9.5",
            HOST_TARGET,
            "",
            CURRENT_ROLLBACK_SCHEMA,
            &signer,
        )
        .unwrap();
        let untrusted_manifest = sign_artifact(
            &good_bin,
            "0.9.5",
            HOST_TARGET,
            "",
            CURRENT_ROLLBACK_SCHEMA,
            &untrusted_signer,
        )
        .unwrap();

        let good_manifest_bytes = good_manifest.to_toml_string().unwrap().into_bytes();
        let untrusted_manifest_bytes = untrusted_manifest.to_toml_string().unwrap().into_bytes();
        let tampered_bytes = b"#!/bin/sh\necho TAMPERED\n".to_vec();
        let big_bytes = vec![b'A'; 2048];

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let artifact_hits = Arc::new(AtomicUsize::new(0));
        let stop_s = Arc::clone(&stop);
        let hits_s = Arc::clone(&artifact_hits);
        let gm = good_manifest_bytes.clone();
        let um = untrusted_manifest_bytes.clone();
        let gb = good_bytes.clone();
        let tb = tampered_bytes.clone();
        let bb = big_bytes.clone();

        let server = std::thread::spawn(move || {
            while !stop_s.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut reader = BufReader::new(&mut stream);
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                            continue;
                        }
                        let mut hdr = String::new();
                        while reader.read_line(&mut hdr).unwrap_or(0) > 0 {
                            if hdr == "\r\n" || hdr == "\n" {
                                break;
                            }
                            hdr.clear();
                        }
                        let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                        let (status, body): (&str, &[u8]) = match path {
                            "/manifest-good.toml" => ("200 OK", &gm),
                            "/manifest-untrusted.toml" => ("200 OK", &um),
                            "/artifact-good" => {
                                hits_s.fetch_add(1, Ordering::SeqCst);
                                ("200 OK", &gb)
                            }
                            "/artifact-tampered" => {
                                hits_s.fetch_add(1, Ordering::SeqCst);
                                ("200 OK", &tb)
                            }
                            "/artifact-big" => {
                                hits_s.fetch_add(1, Ordering::SeqCst);
                                ("200 OK", &bb)
                            }
                            "/redirect-good" => {
                                let redir = format!(
                                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/artifact-good\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                );
                                let _ = stream.write_all(redir.as_bytes());
                                let _ = stream.flush();
                                continue;
                            }
                            _ => ("404 Not Found", b"not found"),
                        };
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let base_opts = |m_path: &str, a_path: &str, max_bytes: u64| FetchStageOptions {
            state_dir: state_dir.clone(),
            manifest_url: format!("http://{addr}{m_path}"),
            artifact_url: format!("http://{addr}{a_path}"),
            trusted_keys: vec![pk.clone()],
            expected_target: HOST_TARGET.to_owned(),
            current_rollback_schema: CURRENT_ROLLBACK_SCHEMA,
            current_blake3: None,
            allow_irreversible: false,
            retry_rejected: false,
            max_artifact_bytes: max_bytes,
            connect_timeout: Duration::from_secs(5),
            transfer_timeout: Duration::from_secs(10),
            allow_loopback_http: true,
        };

        // 0. Production HTTPS-only guard refuses HTTP URLs (even loopback when flag is false).
        let mut https_only = base_opts("/manifest-good.toml", "/artifact-good", 64 * 1024);
        https_only.allow_loopback_http = false;
        assert!(fetch_and_stage_candidate(&https_only).is_err());
        assert_eq!(artifact_hits.load(Ordering::SeqCst), 0);

        // 1. Untrusted manifest -> refused BEFORE touching artifact_url (0 artifact hits).
        let err = fetch_and_stage_candidate(&base_opts(
            "/manifest-untrusted.toml",
            "/artifact-good",
            64 * 1024,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("untrusted"), "{err}");
        assert_eq!(artifact_hits.load(Ordering::SeqCst), 0);
        assert!(!staged_dir(&state_dir).exists());

        // 2. Oversize artifact -> aborted cleanly, staged/ untouched, staging-tmp removed.
        let err = fetch_and_stage_candidate(&base_opts(
            "/manifest-good.toml",
            "/artifact-big",
            512,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("maximum allowed size"), "{err}");
        assert!(!staged_dir(&state_dir).exists());
        assert!(fs::read_dir(&state_dir).unwrap().filter_map(Result::ok).all(|e| !e.file_name().to_string_lossy().starts_with(STAGING_TMP_PREFIX)));

        // 3. Tampered artifact bytes -> BLAKE3 mismatch refused, staged/ untouched.
        let err = fetch_and_stage_candidate(&base_opts(
            "/manifest-good.toml",
            "/artifact-tampered",
            64 * 1024,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("tampered"), "{err}");
        assert!(!staged_dir(&state_dir).exists());
        assert!(fs::read_dir(&state_dir).unwrap().filter_map(Result::ok).all(|e| !e.file_name().to_string_lossy().starts_with(STAGING_TMP_PREFIX)));

        // 4. Valid signed manifest + matching artifact via 302 redirect (GitHub Releases pattern) -> atomically staged & Ready!
        let verified = fetch_and_stage_candidate(&base_opts(
            "/manifest-good.toml",
            "/redirect-good",
            64 * 1024,
        ))
        .unwrap();
        assert_eq!(verified.version, "0.9.5");
        assert_eq!(verified.artifact_blake3, good_manifest.artifact_blake3);
        assert!(fs::read_dir(&state_dir).unwrap().filter_map(Result::ok).all(|e| !e.file_name().to_string_lossy().starts_with(STAGING_TMP_PREFIX)));

        fs::write(trusted_keys_path(&state_dir), format!("{key_hex}\n")).unwrap();
        assert!(matches!(
            inspect_local_update(&state_dir, None),
            LocalUpdateState::Ready(s) if s.verified.version == "0.9.5" && s.verified.artifact_blake3 == good_manifest.artifact_blake3
        ));

        // 5. Rejected digest -> refused BEFORE requesting artifact_url on repeat fetch!
        record_rejected_update(&state_dir, &good_manifest.artifact_blake3, "0.9.5", "boot fail")
            .unwrap();
        let hits_before = artifact_hits.load(Ordering::SeqCst);
        let err = fetch_and_stage_candidate(&base_opts(
            "/manifest-good.toml",
            "/artifact-good",
            64 * 1024,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("previously failed update"), "{err}");
        assert_eq!(artifact_hits.load(Ordering::SeqCst), hits_before);

        stop.store(true, Ordering::Release);
        let _ = server.join();
    }

    #[test]
    fn local_mcp_controller_prefers_live_loopback_mcp_url_and_rejects_non_loopback() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().to_path_buf());
        let controller = LocalMcpOwnerController::new(
            dir.path().to_path_buf(),
            "http://127.0.0.1:41001/".to_owned(),
            vec![],
            None,
        );
        // Without mcp.url, explicit fallback is used.
        assert_eq!(
            controller.candidate_urls(&layout),
            vec!["http://127.0.0.1:41001/".to_owned()]
        );
        // Valid live loopback mcp.url takes priority ahead of stale explicit fallback.
        crate::paths::write_loopback_endpoint(&layout.endpoint(), "http://127.0.0.1:52345/")
            .unwrap();
        assert_eq!(
            controller.candidate_urls(&layout),
            vec![
                "http://127.0.0.1:52345/".to_owned(),
                "http://127.0.0.1:41001/".to_owned(),
            ]
        );
        // Empty --url discovers live mcp.url alone.
        let discovery_only =
            LocalMcpOwnerController::new(dir.path().to_path_buf(), String::new(), vec![], None);
        assert_eq!(
            discovery_only.candidate_urls(&layout),
            vec!["http://127.0.0.1:52345/".to_owned()]
        );
        // Non-loopback or tampered mcp.url is ignored cleanly.
        fs::write(layout.endpoint(), "http://192.168.1.50:41773/\n").unwrap();
        assert_eq!(
            controller.candidate_urls(&layout),
            vec!["http://127.0.0.1:41001/".to_owned()]
        );
        assert!(discovery_only.candidate_urls(&layout).is_empty());
        assert!(crate::paths::write_loopback_endpoint(
            &layout.endpoint(),
            "http://example.com:41773/"
        )
        .is_err());
        assert_eq!(
            crate::paths::parse_loopback_http_url("http://[::1]:54321"),
            Some("http://[::1]:54321/".to_owned())
        );
    }

    #[test]
    fn dprivate_destination_drift_rolls_back_and_preexisting_placement_failed_is_non_regression() {
        let dir = tempdir().unwrap();
        let installed = dir.path().join("erlkonig");
        let candidate = dir.path().join("erlkonig-new");
        let state_dir = dir.path().join("state");
        make_exec(&installed, "#!/bin/sh\necho v1\n");
        make_exec(&candidate, "#!/bin/sh\necho v2\n");
        let (signer, pk) = pq_signer(77);
        let manifest = sign_artifact(
            &candidate,
            "0.2.0",
            HOST_TARGET,
            "",
            CURRENT_ROLLBACK_SCHEMA,
            &signer,
        )
        .unwrap();

        let dprivate_doc = json!({
            "node_id": "node-single",
            "owner_pid": 4242,
            "settings": {"maintenance_enabled": true},
            "runtime": {
                "services": "running",
                "sync_running": true,
                "maintenance_running": true,
                "session_failed": false,
                "zooid_placement_failed": true,
                "zooid_placement_provision_lost": false,
                "zooid_placement_lost_runs": 0
            },
            "workspaces": [{
                "workspace": "WS_SINGLE",
                "label": "private",
                "destination": "blake3:1111aaaa",
                "roles": []
            }]
        });
        let snap = parse_config_inspect_snapshot(&dprivate_doc, None).unwrap();
        assert!(snap.services_running);
        assert!(snap.placement_failed);
        assert_eq!(
            snap.workspaces["WS_SINGLE"].destination.as_deref(),
            Some("blake3:1111aaaa")
        );
        assert!(snap.workspaces["WS_SINGLE"].roles.is_empty());

        let mut lost_doc = dprivate_doc.clone();
        lost_doc["runtime"]["zooid_placement_provision_lost"] = json!(true);
        assert!(!parse_config_inspect_snapshot(&lost_doc, None).unwrap().services_running);
        let mut lost_runs_doc = dprivate_doc.clone();
        lost_runs_doc["runtime"]["zooid_placement_lost_runs"] = json!(1);
        assert!(!parse_config_inspect_snapshot(&lost_runs_doc, None).unwrap().services_running);

        struct DriftController {
            running_pid: RefCell<Option<u32>>,
            next_pid: RefCell<u32>,
            drifted: RefCell<bool>,
            placement_failed: RefCell<bool>,
            regress_placement: bool,
            drift_destination: bool,
        }
        impl OwnerController for DriftController {
            fn inspect_owner(&self) -> Result<OwnerSnapshot> {
                let pid = self
                    .running_pid
                    .borrow()
                    .ok_or_else(|| anyhow!("no owner running"))?;
                let mut workspaces = BTreeMap::new();
                workspaces.insert(
                    "WS_SINGLE".to_owned(),
                    WorkspaceSnapshot {
                        label: "private".to_owned(),
                        destination: Some(if *self.drifted.borrow() {
                            "blake3:WRONG_DEST".to_owned()
                        } else {
                            "blake3:1111aaaa".to_owned()
                        }),
                        roles: vec![],
                    },
                );
                Ok(OwnerSnapshot {
                    pid,
                    node_id: "node-single".to_owned(),
                    workspaces,
                    services_running: true,
                    placement_failed: *self.placement_failed.borrow(),
                })
            }
            fn stop_owner(&self, pid: u32, _timeout: Duration) -> Result<()> {
                assert_eq!(*self.running_pid.borrow(), Some(pid));
                *self.running_pid.borrow_mut() = None;
                Ok(())
            }
            fn start_owner(&self, installed_entrypoint: &Path) -> Result<u32> {
                let bytes = fs::read(installed_entrypoint)?;
                let is_v2 = String::from_utf8_lossy(&bytes).contains("v2");
                *self.drifted.borrow_mut() = is_v2 && self.drift_destination;
                if self.regress_placement {
                    *self.placement_failed.borrow_mut() = is_v2;
                }
                let mut next = self.next_pid.borrow_mut();
                let pid = *next;
                *next += 1;
                *self.running_pid.borrow_mut() = Some(pid);
                Ok(pid)
            }
            fn is_pid_alive(&self, pid: u32) -> bool {
                *self.running_pid.borrow() == Some(pid)
            }
        }

        let opts = ApplyOptions {
            installed_path: installed.clone(),
            old_entrypoint: String::new(),
            candidate_path: candidate.clone(),
            manifest: manifest.clone(),
            trusted_keys: vec![pk.clone()],
            state_dir: state_dir.clone(),
            expected_target: HOST_TARGET.to_owned(),
            current_rollback_schema: CURRENT_ROLLBACK_SCHEMA,
            allow_irreversible: false,
            retry_rejected: true,
            drain_timeout: Duration::from_secs(2),
            startup_timeout: Duration::from_millis(120),
            stability_hold: Duration::from_millis(10),
            poll_interval: Duration::from_millis(10),
        };

        let drift_ctl = DriftController {
            running_pid: RefCell::new(Some(100)),
            next_pid: RefCell::new(200),
            drifted: RefCell::new(false),
            placement_failed: RefCell::new(false),
            regress_placement: false,
            drift_destination: true,
        };
        let out = apply_update(&opts, &drift_ctl).unwrap();
        assert!(matches!(out, UpdateOutcome::RolledBack { .. }), "{out:?}");
        assert!(fs::read_to_string(&installed).unwrap().contains("v1"));

        let regress_ctl = DriftController {
            running_pid: RefCell::new(Some(100)),
            next_pid: RefCell::new(300),
            drifted: RefCell::new(false),
            placement_failed: RefCell::new(false),
            regress_placement: true,
            drift_destination: false,
        };
        let out = apply_update(&opts, &regress_ctl).unwrap();
        assert!(matches!(out, UpdateOutcome::RolledBack { .. }), "{out:?}");
        assert!(fs::read_to_string(&installed).unwrap().contains("v1"));

        let preexisting_ctl = DriftController {
            running_pid: RefCell::new(Some(100)),
            next_pid: RefCell::new(400),
            drifted: RefCell::new(false),
            placement_failed: RefCell::new(true),
            regress_placement: false,
            drift_destination: false,
        };
        let out = apply_update(&opts, &preexisting_ctl).unwrap();
        assert!(matches!(out, UpdateOutcome::Updated { .. }), "{out:?}");
        assert!(fs::read_to_string(&installed).unwrap().contains("v2"));
    }

    #[test]
    fn systemd_user_controller_validates_unit_stops_exact_pid_and_cancels_auto_restart() {
        assert!(validate_systemd_unit_name("erlkonig-owner.service").is_ok());
        assert!(validate_systemd_unit_name("erlkonig-owner@test.service").is_ok());
        assert!(validate_systemd_unit_name("not-a-service").is_err());
        assert!(validate_systemd_unit_name("../evil.service").is_err());
        assert!(validate_systemd_unit_name("-bad.service").is_err());
        assert!(validate_systemd_unit_name("").is_err());

        let conflict = cli_apply(&[
            OsString::from("--systemd-user-unit"),
            OsString::from("erlkonig-owner.service"),
            OsString::from("--pid-file"),
            OsString::from("/tmp/x.pid"),
            OsString::from("--installed"),
            OsString::from("/tmp/x"),
            OsString::from("--artifact"),
            OsString::from("/tmp/y"),
            OsString::from("--manifest"),
            OsString::from("/tmp/missing.toml"),
            OsString::from("--state-dir"),
            OsString::from("/tmp/s"),
            OsString::from("--data-dir"),
            OsString::from("/tmp/d"),
        ])
        .unwrap_err();
        assert!(conflict.to_string().contains("cannot be combined"), "{conflict:#}");

        let dir = tempdir().unwrap();
        let state_file = dir.path().join("unit.state");
        let log_file = dir.path().join("systemctl.log");
        let fake_systemctl = dir.path().join("fake-systemctl");

        // Spawn detached so the subreaper/init reaps the process on SIGTERM,
        // matching real systemd unit ownership rather than a direct child zombie.
        let pid_out = Command::new("/bin/sh")
            .args(["-c", "/bin/sleep 30 >/dev/null 2>&1 & echo $!"])
            .output()
            .expect("spawn detached sleep");
        assert!(pid_out.status.success());
        let live_pid: u32 = String::from_utf8_lossy(&pid_out.stdout)
            .trim()
            .parse()
            .expect("parse sleeper pid");
        fs::write(&state_file, format!("active {live_pid}\n")).unwrap();

        make_exec(
            &fake_systemctl,
            &format!(
                r#"#!/bin/sh
set -eu
STATE="{state}"
LOG="{log}"
echo "$*" >> "$LOG"
if [ "$2" = "show" ]; then
    read -r ST PID < "$STATE"
    echo "ActiveState=$ST"
    echo "MainPID=$PID"
    exit 0
fi
if [ "$2" = "stop" ]; then
    read -r ST PID < "$STATE"
    if [ "$PID" -gt 1 ] 2>/dev/null; then
        kill -TERM "$PID" 2>/dev/null || true
    fi
    echo "inactive 0" > "$STATE"
    exit 0
fi
if [ "$2" = "reset-failed" ]; then
    read -r ST PID < "$STATE"
    # Real systemd: a cleanly stopped unit may already be unloaded.
    if [ "$ST" != "failed" ]; then echo "Unit not loaded." >&2; exit 1; fi
    rm -f "$STATE.limit"
    exit 0
fi
if [ "$2" = "start" ]; then
    if [ -e "$STATE.limit" ]; then
        echo "Start request repeated too quickly" >&2
        exit 1
    fi
    /bin/sleep 30 >/dev/null 2>&1 &
    NEWPID=$!
    echo "active $NEWPID" > "$STATE"
    exit 0
fi
exit 1
"#,
                state = state_file.display(),
                log = log_file.display()
            ),
        );

        let ctl = SystemdUserOwnerController::with_systemctl(
            dir.path().to_path_buf(),
            String::new(),
            "erlkonig-test.service".to_owned(),
            fake_systemctl.clone(),
        )
        .unwrap();

        assert!(ctl.is_pid_alive(live_pid));
        let mismatch_err = ctl.stop_owner(live_pid + 1, Duration::from_secs(2)).unwrap_err();
        assert!(mismatch_err.to_string().contains("refusing to stop mismatched pid"));
        assert!(!fs::read_to_string(&log_file).unwrap().contains("--user stop"));

        ctl.stop_owner(live_pid, Duration::from_secs(2)).unwrap();
        assert!(!ctl.is_pid_alive(live_pid));

        let started_pid = ctl.start_owner(Path::new("/unused")).unwrap();
        assert!(started_pid > 1 && started_pid != live_pid);
        assert!(ctl.is_pid_alive(started_pid));

        let _ = unsafe { libc::kill(started_pid as libc::pid_t, libc::SIGTERM) };
        fs::write(&state_file, "activating 0\n").unwrap();
        assert!(!ctl.is_pid_alive(started_pid));
        ctl.stop_if_active(started_pid, Duration::from_secs(2)).unwrap();
        assert_eq!(fs::read_to_string(&state_file).unwrap().trim(), "inactive 0");

        // A candidate that crash-looped under Restart=on-failure leaves the unit failed
        // with its start rate limit hit; the rollback's start must still succeed.
        fs::write(&state_file, "failed 0\n").unwrap();
        fs::write(state_file.with_extension("state.limit"), "").unwrap();
        let restored_pid = ctl.start_owner(Path::new("/unused")).unwrap();
        assert!(ctl.is_pid_alive(restored_pid));
        let log = fs::read_to_string(&log_file).unwrap();
        let last_reset = log
            .rfind("--user reset-failed -- erlkonig-test.service")
            .unwrap();
        let last_start = log.rfind("--user start -- erlkonig-test.service").unwrap();
        assert!(
            last_reset < last_start,
            "reset-failed must precede start:\n{log}"
        );
        let _ = unsafe { libc::kill(restored_pid as libc::pid_t, libc::SIGTERM) };

        // Backward compatibility: an older pending-handover.toml without allow_placement_failed parses cleanly.
        let legacy_toml = r#"
phase = "swapped"
installed_path = "/tmp/erlkonig"
exchange_path = "/tmp/exchange"
entrypoint = ""
old_blake3 = "aaaa"
new_blake3 = "bbbb"
new_version = "0.2.0"
expected_node_id = "node-1"
rollback_compatible = true
started_at_tai = "2026-12-27T07:00:00Z"
"#;
        let parsed: PendingHandover = toml::from_str(legacy_toml).unwrap();
        assert!(!parsed.allow_placement_failed);
    }
}
