//! Capability-gated Rust "guest" faculty build step (Goal `b246c8b1`).
//!
//! The Rust sibling of the compile half of [`crate::lean_faculty`]: it compiles
//! a single-crate Rust faculty from content-addressed `UTF8String` source blobs
//! into a native shared library (`.dylib` on macOS, `.so` on Linux) that the
//! existing faculty loader can stage and `dlopen`.
//!
//! The guest crate itself exports the plain `erlkonig_faculty_*` C ABI symbols;
//! this module only produces artifact bytes plus the same `build_inputs` and
//! `artifact_resource` digests the loader verifies.
//!
//! Every build runs the real compiler binary `<sysroot>/bin/rustc` (resolved
//! once through `--print sysroot`, so rustup shims and directory overrides
//! cannot swap the compiler), with a fixed flag set ([`CODEGEN_FLAGS`]) that is
//! itself bound into the build-input digest, no ambient `-L` search paths, and
//! with `RUSTFLAGS` / `CARGO_ENCODED_RUSTFLAGS` / `RUSTC_WRAPPER` cleared.
//!
//! A guest crate may optionally depend on a content-pinned [`RustDepKit`]:
//! every direct `--extern` binding and every transitive `.rlib` / `.rmeta` /
//! proc-macro artifact is hashed into [`build_input_resource`] and verified
//! byte-for-byte into a private `<scratch>/deps` directory before `rustc` runs.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::process::Command;

use ed25519_dalek::VerifyingKey;
use serde::{Deserialize, Serialize};
use triblespace::core::blob::IntoBlob;
use triblespace::core::capability::{CapabilityResource, QuorumOutcome};
use triblespace::core::repo::CapabilityProofRead;
use faculties::mcp::Bytes;
use triblespace::prelude::blobencodings::{RawBytes, UTF8String};
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::{BlobStoreGet, Inline, View};

use crate::faculty_artifact::{
    ACTION_FACULTY_COMPILE, CompiledArtifact, FacultyError, FacultyExportKind, FacultyExportSpec,
    artifact_resource, decide_capability_quorum,
};

const BUILD_INPUT_DOMAIN: &[u8] = b"rust-faculty-build-inputs-v1\0";
const DEP_KIT_DOMAIN: &[u8] = b"rust-faculty-dep-kit-v1\0";
const DEP_KIT_SOURCE_DOMAIN: &[u8] = b"rust-faculty-dep-kit-source-v1\0";
/// Magic and version of an encoded [`OwnedRustSourceBundle`].
pub const SOURCE_BUNDLE_MAGIC: &[u8; 5] = b"ERSB\x01";
pub const DEP_KIT_MANIFEST_MAGIC: &[u8; 5] = b"ERDK\x01";
const LOCAL_CACHE_KEY_DOMAIN: &[u8] = b"erlkonig-rust-local-cache-v1\0";
const RUST_KIT_MANIFEST_FILE: &str = "kit.json";
const RUST_KIT_MANIFEST_SCHEMA_VERSION: u32 = 1;
const RUST_KITS_SUBDIR: &str = "rust-kits";

/// Canonical host-registered kit name built from this release's `guests/` workspace.
pub const DEFAULT_RUST_GUEST_KIT_NAME: &str = "erlkonig-guest";
/// Package inside `guests/` whose dependency closure defines [`DEFAULT_RUST_GUEST_KIT_NAME`].
pub const DEFAULT_RUST_GUEST_PACKAGE: &str = "erlkonig-goals-guest";
/// Direct `--extern` crates exposed by [`DEFAULT_RUST_GUEST_KIT_NAME`].
pub const DEFAULT_RUST_GUEST_DIRECT_CRATES: &[&str] =
    &["anybytes", "anyhow", "erlkonig_guest", "triblespace"];

/// Cargo build arguments used by [`RustDepKit::from_cargo_build`] and bound
/// into the kit's target-independent `source_digest`.
///
/// Ambient rustflags from `RUSTFLAGS`, `~/.cargo/config.toml`, and parent
/// directories (including `target.<...>.rustflags`) are neutralized via
/// `CARGO_ENCODED_RUSTFLAGS=""` in [`clear_cargo_build_env`].
const CARGO_KIT_BUILD_ARGS: &[&str] = &["build", "--release", "--locked"];

/// Rust edition every guest faculty is compiled with.
pub const RUST_FACULTY_EDITION: &str = "2021";

/// Crate name of every guest faculty (output `liberlkonig_faculty.{dylib,so}`).
pub const RUST_FACULTY_CRATE_NAME: &str = "erlkonig_faculty";

/// Prefix that `<scratch>` is remapped to in any path embedded in the artifact.
const REMAP_TARGET: &str = "/erlkonig-faculty";

/// Target-independent guest rustc arguments, bound into both [`CODEGEN_FLAGS`]
/// and [`RustDepKit::source_digest`].
const RUSTC_PORTABLE_ARGS: &[&str] = &[
    "--edition",
    RUST_FACULTY_EDITION,
    "--crate-type",
    "cdylib",
    "--crate-name",
    RUST_FACULTY_CRATE_NAME,
    "-C",
    "opt-level=2",
    "-C",
    "panic=unwind",
    "-C",
    "codegen-units=1",
    "-C",
    "metadata=erlkonig-faculty",
    // dep-info is read back to prove rustc read nothing outside the spec.
    "--emit=dep-info,link",
];

/// Platform-specific guest rustc arguments (not hashed into target-independent
/// kit source identities, still bound into [`CODEGEN_FLAGS`] and
/// [`build_input_resource`]).
#[cfg(target_os = "macos")]
const RUSTC_PLATFORM_ARGS: &[&str] = &[
    // macOS ld writes the output path into the install name (and from there
    // into the UUID and ad-hoc signature); a fixed name makes identical build
    // inputs give identical bytes.
    "-C",
    "link-arg=-Wl,-install_name,@rpath/liberlkonig_faculty.dylib",
];
#[cfg(not(target_os = "macos"))]
const RUSTC_PLATFORM_ARGS: &[&str] = &[];

/// Canonical description of the exact rustc command line. Hashed into every
/// build-input digest, so any flag change rebinds (and re-requires
/// authorization for) every build. Must stay in sync with
/// [`RUSTC_PORTABLE_ARGS`], [`RUSTC_PLATFORM_ARGS`], and
/// [`compile_verified_sources`] (checked by a test).
#[cfg(target_os = "macos")]
pub const CODEGEN_FLAGS: &str = "--edition 2021 --crate-type cdylib --crate-name erlkonig_faculty \
-C opt-level=2 -C panic=unwind -C codegen-units=1 -C metadata=erlkonig-faculty \
--emit=dep-info,link -C link-arg=-Wl,-install_name,@rpath/liberlkonig_faculty.dylib \
--remap-path-prefix <scratch>=/erlkonig-faculty --out-dir <scratch>/out <scratch>/src/<crate_root>";
#[cfg(not(target_os = "macos"))]
pub const CODEGEN_FLAGS: &str = "--edition 2021 --crate-type cdylib --crate-name erlkonig_faculty \
-C opt-level=2 -C panic=unwind -C codegen-units=1 -C metadata=erlkonig-faculty \
--emit=dep-info,link \
--remap-path-prefix <scratch>=/erlkonig-faculty --out-dir <scratch>/out <scratch>/src/<crate_root>";

const MAX_FILES: usize = 1024;
const MAX_EXPORTS: usize = 1024;
const MAX_KIT_FILES: usize = 2048;

/// Errors produced while discovering rustc, verifying capabilities, or
/// compiling a Rust guest faculty.
#[derive(Debug)]
pub enum RustFacultyError {
    ToolchainUnavailable(String),
    InvalidSpec(String),
    CapabilityRead(String),
    CompileRefused(QuorumOutcome),
    SourceRead { path: String, detail: String },
    KitRead { file_name: String, detail: String },
    KitDigestMismatch { file_name: String },
    RustcFailed { diagnostics: String },
    Io(std::io::Error),
}

impl fmt::Display for RustFacultyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ToolchainUnavailable(msg) => write!(f, "rust toolchain unavailable: {msg}"),
            Self::InvalidSpec(msg) => write!(f, "invalid rust faculty spec: {msg}"),
            Self::CapabilityRead(msg) => write!(f, "capability proof read failed: {msg}"),
            Self::CompileRefused(outcome) => write!(f, "COMPILE_REFUSED({outcome:?})"),
            Self::SourceRead { path, detail } => {
                write!(f, "failed to read source blob for {path}: {detail}")
            }
            Self::KitRead { file_name, detail } => {
                write!(
                    f,
                    "failed to read dependency kit file {file_name}: {detail}"
                )
            }
            Self::KitDigestMismatch { file_name } => {
                write!(f, "KIT_DIGEST_MISMATCH({file_name})")
            }
            Self::RustcFailed { diagnostics } => write!(f, "RUSTC_FAILED: {diagnostics}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
        }
    }
}

impl std::error::Error for RustFacultyError {}

impl From<std::io::Error> for RustFacultyError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// One Rust source file of a guest crate, stored in a pile as a `UTF8String` blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RustSourceFile<'a> {
    /// Crate-relative path (`/`-separated, e.g. `lib.rs`, `ops/mod.rs`).
    pub path: &'a str,
    pub blob_handle: Inline<Handle<UTF8String>>,
}

/// Backing storage for one [`RustKitFile`] before it is staged into `<scratch>/deps`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RustKitSource {
    /// Host filesystem path (e.g. from `cargo build` or a host-staged kit directory).
    Disk(PathBuf),
    /// Content-addressed bytes already read from a TribleSpace pile blob.
    Bytes(Arc<[u8]>),
}

/// One prebuilt dependency artifact (`.rlib`, `.rmeta`, `.dylib`, or `.so`)
/// in a pinned [`RustDepKit`], bound by its flat filename and exact BLAKE3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustKitFile {
    /// Flat filename inside the staged `<scratch>/deps` directory.
    pub file_name: String,
    /// Where the file's bytes live; never hashed into the kit digest.
    pub source: RustKitSource,
    /// Exact BLAKE3 digest of the file's bytes, verified before `rustc` runs.
    pub blake3: [u8; 32],
}

impl RustKitFile {
    /// Construct a file entry backed by a host filesystem path.
    pub fn from_disk(file_name: impl Into<String>, path: PathBuf, blake3: [u8; 32]) -> Self {
        Self {
            file_name: file_name.into(),
            source: RustKitSource::Disk(path),
            blake3,
        }
    }

    /// Construct a file entry backed by in-memory bytes (e.g. read from a pile blob).
    pub fn from_bytes(
        file_name: impl Into<String>,
        bytes: impl Into<Arc<[u8]>>,
        blake3: [u8; 32],
    ) -> Self {
        Self {
            file_name: file_name.into(),
            source: RustKitSource::Bytes(bytes.into()),
            blake3,
        }
    }

    /// Host filesystem path when this entry is disk-backed.
    pub fn disk_path(&self) -> Option<&Path> {
        match &self.source {
            RustKitSource::Disk(path) => Some(path.as_path()),
            RustKitSource::Bytes(_) => None,
        }
    }

    /// Read the file's bytes from disk or memory and verify their exact BLAKE3
    /// digest against [`Self::blake3`].
    pub fn read_verified_bytes(&self) -> Result<Vec<u8>, RustFacultyError> {
        let bytes = match &self.source {
            RustKitSource::Disk(path) => fs::read(path).map_err(|e| RustFacultyError::KitRead {
                file_name: self.file_name.clone(),
                detail: e.to_string(),
            })?,
            RustKitSource::Bytes(buf) => buf.as_ref().to_vec(),
        };
        if *blake3::hash(&bytes).as_bytes() != self.blake3 {
            return Err(RustFacultyError::KitDigestMismatch {
                file_name: self.file_name.clone(),
            });
        }
        Ok(bytes)
    }
}

/// Content-pinned dependency kit supplied to a Rust guest faculty build.
///
/// Every direct `--extern <name>=<file_name>` and every transitive artifact
/// exposed via `-L dependency=<scratch>/deps` is hashed into
/// [`build_input_resource`] (via [`Self::digest`]) and verified byte-for-byte
/// into `<scratch>/deps` before `rustc` runs, isolating the guest from ambient
/// files on disk.
///
/// Across targets (e.g. macOS -> Linux), each host compiles its own `.rlib` /
/// `.dylib` / `.so` files, so [`Self::digest`] differs by target and toolchain.
/// [`Self::source_digest`] carries the target-independent identity of the kit's
/// sources, lockfile, and build configuration (features, profile, portable
/// codegen flags, edition), which [`OwnedRustSourceBundle`] replicates so a
/// rebuilding host matches its own compiled build of the same kit.
///
/// Known limits of [`Self::source_digest`] as computed by
/// [`Self::from_cargo_build`]:
/// - Files pulled by a path dependency via `include_str!`/`include_bytes!`
///   from outside its `src/` tree and `build.rs` are not hashed.
/// - A kit assembled directly via [`Self::from_cargo_json`] (without a
///   workspace on disk) sets `source_digest` to its compiled [`Self::digest`],
///   so it matches only that exact compiled kit rather than another target's
///   build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustDepKit {
    /// Target-independent identity of the kit's sources, lockfile, and build
    /// configuration (replicated in `ERSB\x01`).
    pub source_digest: [u8; 32],
    /// Direct `--extern` bindings: Rust crate name -> `file_name` in `files`.
    pub direct: BTreeMap<String, String>,
    /// Complete set of staged artifacts (direct + transitive + proc-macros).
    pub files: Vec<RustKitFile>,
}

impl RustDepKit {
    /// Target-independent BLAKE3 digest of this kit's sources, lockfile, and
    /// build configuration, after validating the kit structure.
    pub fn source_digest(&self) -> Result<[u8; 32], RustFacultyError> {
        validate_dep_kit(self)?;
        Ok(self.source_digest)
    }

    /// Canonical BLAKE3 digest binding every direct extern binding and every
    /// staged compiled file's filename and content hash (independent of `files`
    /// order and host paths). Used for local `build_input_resource` and
    /// `local_cache_key`.
    pub fn digest(&self) -> Result<[u8; 32], RustFacultyError> {
        validate_dep_kit(self)?;
        let mut h = blake3::Hasher::new();
        h.update(DEP_KIT_DOMAIN);
        for (crate_name, file_name) in &self.direct {
            h.update(b"D\0");
            h.update(crate_name.as_bytes());
            h.update(b"\0");
            h.update(file_name.as_bytes());
            h.update(b"\0");
        }
        let mut sorted: Vec<&RustKitFile> = self.files.iter().collect();
        sorted.sort_by(|a, b| a.file_name.cmp(&b.file_name));
        for kf in sorted {
            h.update(b"A\0");
            h.update(kf.file_name.as_bytes());
            h.update(b"\0");
            h.update(&kf.blake3);
        }
        Ok(*h.finalize().as_bytes())
    }

    /// Parse `cargo build --release --locked --message-format=json` stdout
    /// into a content-pinned kit, excluding `exclude_crate` (and build-script
    /// host libraries) and hashing every selected artifact file on disk.
    ///
    /// Because no workspace manifests or path-dependency sources are inspected
    /// here, `source_digest` defaults to the compiled [`Self::digest`] (so a
    /// kit built solely through this helper matches only that exact compiled
    /// kit across hosts). [`Self::from_cargo_build`] replaces it with the
    /// target-independent source/config digest.
    pub fn from_cargo_json(
        messages: &str,
        exclude_crate: &str,
        direct_crates: &[&str],
    ) -> Result<Self, RustFacultyError> {
        let exclude = exclude_crate.replace('-', "_");
        let wanted: BTreeSet<String> = direct_crates.iter().map(|c| c.replace('-', "_")).collect();
        if wanted.is_empty() {
            return Err(RustFacultyError::InvalidSpec(
                "dep kit requires at least one direct crate".into(),
            ));
        }

        let mut files_by_name: BTreeMap<String, RustKitFile> = BTreeMap::new();
        let mut direct: BTreeMap<String, String> = BTreeMap::new();

        for line in messages.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || !trimmed.starts_with('{') {
                continue;
            }
            let msg: serde_json::Value = serde_json::from_str(trimmed).map_err(|e| {
                RustFacultyError::InvalidSpec(format!("invalid cargo json message: {e}"))
            })?;
            if msg.get("reason").and_then(|v| v.as_str()) != Some("compiler-artifact") {
                continue;
            }
            let Some(target) = msg.get("target") else {
                continue;
            };
            let crate_name = target
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .replace('-', "_");
            if crate_name.is_empty() || crate_name == exclude {
                continue;
            }
            let kinds: Vec<&str> = target
                .get("kind")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            let is_proc_macro = kinds.iter().any(|&k| k == "proc-macro");
            let is_lib = kinds.iter().any(|&k| k == "lib" || k == "rlib");
            if !is_proc_macro && !is_lib {
                continue;
            }
            // Skip build-script-only host dependencies (compiled at opt-level 0).
            let opt_level = msg
                .get("profile")
                .and_then(|p| p.get("opt_level"))
                .and_then(|v| v.as_str())
                .unwrap_or("0");
            if !is_proc_macro && opt_level == "0" {
                continue;
            }

            let Some(filenames) = msg.get("filenames").and_then(|v| v.as_array()) else {
                continue;
            };
            for path_str in filenames.iter().filter_map(|v| v.as_str()) {
                if !(path_str.ends_with(".rlib")
                    || path_str.ends_with(".dylib")
                    || path_str.ends_with(".so"))
                {
                    continue;
                }
                let path = PathBuf::from(path_str);
                let file_name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| {
                        RustFacultyError::InvalidSpec(format!(
                            "non-UTF-8 kit artifact filename: {}",
                            path.display()
                        ))
                    })?
                    .to_owned();
                let bytes = fs::read(&path).map_err(|e| RustFacultyError::KitRead {
                    file_name: file_name.clone(),
                    detail: e.to_string(),
                })?;
                let blake3 = *blake3::hash(&bytes).as_bytes();
                if let Some(existing) = files_by_name.get(&file_name) {
                    if existing.blake3 != blake3 {
                        return Err(RustFacultyError::InvalidSpec(format!(
                            "conflicting kit artifacts named {file_name:?}"
                        )));
                    }
                } else {
                    files_by_name.insert(
                        file_name.clone(),
                        RustKitFile {
                            file_name: file_name.clone(),
                            source: RustKitSource::Disk(path),
                            blake3,
                        },
                    );
                }

                let usable_direct = if is_proc_macro {
                    file_name.ends_with(".dylib") || file_name.ends_with(".so")
                } else {
                    file_name.ends_with(".rlib")
                };
                if usable_direct && wanted.contains(&crate_name) {
                    if let Some(prev) = direct.get(&crate_name) {
                        if prev != &file_name {
                            return Err(RustFacultyError::InvalidSpec(format!(
                                "ambiguous direct crate {crate_name:?}: {prev:?} vs {file_name:?}"
                            )));
                        }
                    } else {
                        direct.insert(crate_name.clone(), file_name);
                    }
                }
            }
        }

        for req in &wanted {
            if !direct.contains_key(req) {
                return Err(RustFacultyError::InvalidSpec(format!(
                    "requested direct crate {req:?} not found in cargo build output"
                )));
            }
        }

        let mut kit = Self {
            source_digest: [0u8; 32],
            direct,
            files: files_by_name.into_values().collect(),
        };
        kit.source_digest = kit.digest()?;
        Ok(kit)
    }

    /// Build `package` in `manifest_dir` with Cargo (`--release --locked`) into
    /// `target_dir` and assemble a pinned [`RustDepKit`] from its dependency
    /// closure (excluding `package` itself), computing both its local compiled
    /// artifact digest and its target-independent [`Self::source_digest`].
    pub fn from_cargo_build(
        manifest_dir: &Path,
        package: &str,
        direct_crates: &[&str],
        target_dir: &Path,
    ) -> Result<Self, RustFacultyError> {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut cmd = Command::new(&cargo);
        clear_cargo_build_env(&mut cmd);
        let out = cmd
            .args(CARGO_KIT_BUILD_ARGS)
            .args(["-p", package, "--message-format=json"])
            .arg("--target-dir")
            .arg(target_dir)
            .current_dir(manifest_dir)
            .output()?;
        if !out.status.success() {
            let diagnostics = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stderr),
                String::from_utf8_lossy(&out.stdout)
            )
            .trim()
            .to_owned();
            return Err(RustFacultyError::RustcFailed { diagnostics });
        }
        let stdout = String::from_utf8(out.stdout).map_err(|_| {
            RustFacultyError::InvalidSpec("cargo --message-format=json printed non-UTF-8".into())
        })?;
        let mut kit = Self::from_cargo_json(&stdout, package, direct_crates)?;
        kit.source_digest =
            compute_kit_source_digest(&cargo, manifest_dir, package, direct_crates, &stdout)?;
        Ok(kit)
    }

    /// Export this kit into a self-contained host directory (`kit.json` plus
    /// verified copies of every `.rlib`/`.so`/`.dylib` file).
    ///
    /// Every source file is re-hashed on copy; any mismatch fails with
    /// [`RustFacultyError::KitDigestMismatch`] before writing `kit.json`.
    pub fn save_to_dir(
        &self,
        dir: &Path,
        name: &str,
        target: &str,
    ) -> Result<(), RustFacultyError> {
        validate_kit_dir_name(name)?;
        if target.trim().is_empty() {
            return Err(RustFacultyError::InvalidSpec(
                "kit target triple must be non-empty".into(),
            ));
        }
        let digest = self.digest()?;
        let source_digest = self.source_digest()?;

        fs::create_dir_all(dir)?;
        let mut sorted: Vec<&RustKitFile> = self.files.iter().collect();
        sorted.sort_by(|a, b| a.file_name.cmp(&b.file_name));

        let mut manifest_files = Vec::with_capacity(sorted.len());
        for kf in sorted {
            let bytes = kf.read_verified_bytes()?;
            let dest = dir.join(&kf.file_name);
            fs::write(&dest, &bytes)?;
            manifest_files.push(RustKitManifestFile {
                file_name: kf.file_name.clone(),
                blake3: hex::encode(kf.blake3),
            });
        }

        let manifest = RustKitManifest {
            schema_version: RUST_KIT_MANIFEST_SCHEMA_VERSION,
            name: name.to_owned(),
            target: target.to_owned(),
            source_digest: hex::encode(source_digest),
            digest: hex::encode(digest),
            direct: self.direct.clone(),
            files: manifest_files,
        };
        let encoded = serde_json::to_vec_pretty(&manifest).map_err(|e| {
            RustFacultyError::InvalidSpec(format!("serialize rust kit manifest: {e}"))
        })?;
        let tmp = dir.join(format!("{RUST_KIT_MANIFEST_FILE}.tmp"));
        fs::write(&tmp, &encoded)?;
        fs::rename(&tmp, dir.join(RUST_KIT_MANIFEST_FILE))?;
        Ok(())
    }

    /// Load and verify a self-contained host kit directory written by
    /// [`Self::save_to_dir`].
    ///
    /// Enforces that `dir` itself is a real directory (not a symlink),
    /// `schema_version == 1`, `target == crate::HOST_TARGET`, regular
    /// non-symlink files inside `dir`, zero unexpected extra files, dotfiles,
    /// subdirectories, or symlinks, exact per-file BLAKE3 verification, and
    /// canonical `digest` equality before returning `(name, kit)`.
    pub fn load_from_dir(dir: &Path) -> Result<(String, Self), RustFacultyError> {
        let dir_meta = fs::symlink_metadata(dir).map_err(|e| {
            RustFacultyError::InvalidSpec(format!(
                "cannot read rust kit directory {}: {e}",
                dir.display()
            ))
        })?;
        if !dir_meta.file_type().is_dir() {
            return Err(RustFacultyError::InvalidSpec(format!(
                "rust kit path {} must be a real directory, not a symlink or file",
                dir.display()
            )));
        }
        let manifest_path = dir.join(RUST_KIT_MANIFEST_FILE);
        let manifest_meta = fs::symlink_metadata(&manifest_path).map_err(|e| {
            RustFacultyError::InvalidSpec(format!(
                "missing rust kit manifest {}: {e}",
                manifest_path.display()
            ))
        })?;
        if !manifest_meta.file_type().is_file() {
            return Err(RustFacultyError::InvalidSpec(format!(
                "rust kit manifest {} must be a regular file",
                manifest_path.display()
            )));
        }
        let manifest_bytes = fs::read(&manifest_path)?;
        let manifest: RustKitManifest = serde_json::from_slice(&manifest_bytes).map_err(|e| {
            RustFacultyError::InvalidSpec(format!(
                "invalid rust kit manifest {}: {e}",
                manifest_path.display()
            ))
        })?;
        if manifest.schema_version != RUST_KIT_MANIFEST_SCHEMA_VERSION {
            return Err(RustFacultyError::InvalidSpec(format!(
                "unsupported rust kit manifest schema_version {} in {} (expected {})",
                manifest.schema_version,
                manifest_path.display(),
                RUST_KIT_MANIFEST_SCHEMA_VERSION
            )));
        }
        validate_kit_dir_name(&manifest.name)?;
        if manifest.target != crate::HOST_TARGET {
            return Err(RustFacultyError::InvalidSpec(format!(
                "rust dependency kit {:?} targets {:?}, but this host is {:?}",
                manifest.name,
                manifest.target,
                crate::HOST_TARGET
            )));
        }
        let source_digest = parse_hex32(&manifest.source_digest, "source_digest")?;
        let expected_digest = parse_hex32(&manifest.digest, "digest")?;

        let mut declared_names = BTreeSet::new();
        let mut files = Vec::with_capacity(manifest.files.len());
        for entry in manifest.files {
            validate_kit_file_name(&entry.file_name)?;
            if !declared_names.insert(entry.file_name.clone()) {
                return Err(RustFacultyError::InvalidSpec(format!(
                    "duplicate file {:?} in rust kit manifest {}",
                    entry.file_name,
                    manifest_path.display()
                )));
            }
            let expected_blake3 = parse_hex32(&entry.blake3, &entry.file_name)?;
            let file_path = dir.join(&entry.file_name);
            let meta = fs::symlink_metadata(&file_path).map_err(|e| RustFacultyError::KitRead {
                file_name: entry.file_name.clone(),
                detail: e.to_string(),
            })?;
            if !meta.file_type().is_file() {
                return Err(RustFacultyError::KitRead {
                    file_name: entry.file_name,
                    detail: "kit artifact must be a regular file, not a symlink or directory"
                        .into(),
                });
            }
            let bytes = fs::read(&file_path).map_err(|e| RustFacultyError::KitRead {
                file_name: entry.file_name.clone(),
                detail: e.to_string(),
            })?;
            if *blake3::hash(&bytes).as_bytes() != expected_blake3 {
                return Err(RustFacultyError::KitDigestMismatch {
                    file_name: entry.file_name,
                });
            }
            files.push(RustKitFile {
                file_name: entry.file_name,
                source: RustKitSource::Disk(file_path),
                blake3: expected_blake3,
            });
        }

        // Strict directory inventory: reject any extra files, dotfiles,
        // subdirectories, or symlinks inside the kit directory.
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let raw_name = entry.file_name();
            let Some(name) = raw_name.to_str() else {
                return Err(RustFacultyError::InvalidSpec(format!(
                    "non-UTF-8 entry {:?} inside rust kit directory {}",
                    raw_name,
                    dir.display()
                )));
            };
            let child_meta = fs::symlink_metadata(entry.path())?;
            if !child_meta.file_type().is_file() {
                return Err(RustFacultyError::InvalidSpec(format!(
                    "unexpected non-file entry {:?} inside rust kit directory {}",
                    name,
                    dir.display()
                )));
            }
            if name != RUST_KIT_MANIFEST_FILE && !declared_names.contains(name) {
                return Err(RustFacultyError::InvalidSpec(format!(
                    "unexpected extra file {:?} inside rust kit directory {}",
                    name,
                    dir.display()
                )));
            }
        }

        let kit = Self {
            source_digest,
            direct: manifest.direct,
            files,
        };
        let actual_digest = kit.digest()?;
        if actual_digest != expected_digest {
            return Err(RustFacultyError::InvalidSpec(format!(
                "rust dependency kit {:?} digest mismatch: manifest {}, computed {}",
                manifest.name,
                hex::encode(expected_digest),
                hex::encode(actual_digest)
            )));
        }
        Ok((manifest.name, kit))
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RustKitManifest {
    schema_version: u32,
    name: String,
    target: String,
    source_digest: String,
    digest: String,
    direct: BTreeMap<String, String>,
    files: Vec<RustKitManifestFile>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RustKitManifestFile {
    file_name: String,
    blake3: String,
}

fn validate_kit_dir_name(name: &str) -> Result<(), RustFacultyError> {
    if name.is_empty() || name.len() > 128 {
        return Err(RustFacultyError::InvalidSpec(format!(
            "invalid rust kit name {name:?}"
        )));
    }
    if name == "." || name == ".." {
        return Err(RustFacultyError::InvalidSpec(format!(
            "invalid rust kit name {name:?}"
        )));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(RustFacultyError::InvalidSpec(format!(
            "invalid rust kit name {name:?}: only ASCII letters, digits, '-' and '_' are allowed"
        )));
    }
    Ok(())
}

fn parse_hex32(text: &str, label: &str) -> Result<[u8; 32], RustFacultyError> {
    if text.len() != 64 {
        return Err(RustFacultyError::InvalidSpec(format!(
            "expected 64-char hex digest for {label}, got {} bytes",
            text.len()
        )));
    }
    let decoded = hex::decode(text).map_err(|e| {
        RustFacultyError::InvalidSpec(format!("invalid hex digest for {label}: {e}"))
    })?;
    decoded
        .try_into()
        .map_err(|_| RustFacultyError::InvalidSpec(format!("invalid 32-byte digest for {label}")))
}

/// Load every host-owned Rust dependency kit under `kits_root`.
///
/// `kits_root` itself must be a real directory (not a symlink), and every entry
/// inside `kits_root` must be a regular (non-symlink) subdirectory holding a
/// valid kit directory targeting [`crate::HOST_TARGET`] with `name` matching
/// the subdirectory name. Any symlink, dotfile, stray file, corrupted,
/// wrong-target, or malformed kit fails loudly rather than being skipped.
pub fn load_rust_dep_kits_dir(
    kits_root: &Path,
) -> Result<BTreeMap<String, RustDepKit>, RustFacultyError> {
    let meta = fs::symlink_metadata(kits_root).map_err(|e| {
        RustFacultyError::InvalidSpec(format!(
            "cannot read rust kits directory {}: {e}",
            kits_root.display()
        ))
    })?;
    if !meta.file_type().is_dir() {
        return Err(RustFacultyError::InvalidSpec(format!(
            "rust kits path {} must be a real directory, not a symlink or file",
            kits_root.display()
        )));
    }
    let mut subdirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(kits_root)? {
        let entry = entry?;
        let raw_name = entry.file_name();
        let Some(name) = raw_name.to_str() else {
            return Err(RustFacultyError::InvalidSpec(format!(
                "non-UTF-8 entry {:?} inside rust kits directory {}",
                raw_name,
                kits_root.display()
            )));
        };
        let path = entry.path();
        let child_meta = fs::symlink_metadata(&path)?;
        if !child_meta.file_type().is_dir() {
            return Err(RustFacultyError::InvalidSpec(format!(
                "unexpected non-directory entry {:?} inside rust kits directory {}",
                name,
                kits_root.display()
            )));
        }
        validate_kit_dir_name(name)?;
        subdirs.push((name.to_owned(), path));
    }
    subdirs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut kits = BTreeMap::new();
    for (dir_name, subdir) in subdirs {
        let (kit_name, kit) = RustDepKit::load_from_dir(&subdir)?;
        if kit_name != dir_name {
            return Err(RustFacultyError::InvalidSpec(format!(
                "rust kit directory {:?} contains manifest for {:?}",
                dir_name, kit_name
            )));
        }
        if kits.insert(kit_name.clone(), kit).is_some() {
            return Err(RustFacultyError::InvalidSpec(format!(
                "duplicate rust kit name {kit_name:?}"
            )));
        }
    }
    Ok(kits)
}

/// Verify a host-owned `rust-kits/` directory using [`load_rust_dep_kits_dir`],
/// additionally refusing an empty directory so verification cannot pass
/// vacuously.
pub fn verify_rust_dep_kits_dir(
    kits_root: &Path,
) -> Result<BTreeMap<String, RustDepKit>, RustFacultyError> {
    let kits = load_rust_dep_kits_dir(kits_root)?;
    if kits.is_empty() {
        return Err(RustFacultyError::InvalidSpec(format!(
            "rust kits directory {} contains no kits",
            kits_root.display()
        )));
    }
    Ok(kits)
}

/// Sign every `.dylib` inside every verified kit under `from_kits_dir` into a
/// fresh destination `out_kits_dir` on macOS, refreshing each signed `.dylib`'s
/// BLAKE3 digest and the kit's compiled `digest` while keeping `source_digest`
/// untouched.
///
/// Every input file in `from_kits_dir` is strictly verified via
/// [`verify_rust_dep_kits_dir`] before any code-signing tool runs. `out_kits_dir`
/// must not already exist; callers discard `out_kits_dir` on error.
pub fn sign_rust_dep_kits_dir(
    from_kits_dir: &Path,
    out_kits_dir: &Path,
    identity: &str,
    options_runtime: bool,
    timestamp: bool,
) -> Result<BTreeMap<String, (RustDepKit, usize)>, RustFacultyError> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (
            from_kits_dir,
            out_kits_dir,
            identity,
            options_runtime,
            timestamp,
        );
        Err(RustFacultyError::InvalidSpec(
            "rust-kit sign is supported on macOS only".into(),
        ))
    }
    #[cfg(target_os = "macos")]
    {
        if identity.is_empty()
            || identity.contains('\0')
            || identity.contains('\n')
            || identity.contains('\r')
        {
            return Err(RustFacultyError::InvalidSpec(
                "codesign identity must be non-empty and single-line".into(),
            ));
        }
        let existing_kits = verify_rust_dep_kits_dir(from_kits_dir)?;
        if fs::symlink_metadata(out_kits_dir).is_ok() {
            return Err(RustFacultyError::InvalidSpec(format!(
                "rust-kit sign destination {} must not already exist",
                out_kits_dir.display()
            )));
        }
        let canon_from = fs::canonicalize(from_kits_dir)?;
        if let Some(parent) = out_kits_dir.parent()
            && parent.exists()
            && let Ok(canon_parent) = fs::canonicalize(parent)
            && (canon_parent == canon_from || canon_parent.starts_with(&canon_from))
        {
            return Err(RustFacultyError::InvalidSpec(format!(
                "rust-kit sign destination {} must not be inside source {}",
                out_kits_dir.display(),
                from_kits_dir.display()
            )));
        }

        fs::create_dir_all(out_kits_dir)?;
        let result = (|| -> Result<BTreeMap<String, (RustDepKit, usize)>, RustFacultyError> {
            let mut signed_kits = BTreeMap::new();
            for (kit_name, existing) in &existing_kits {
                let kit_out = out_kits_dir.join(kit_name);
                fs::create_dir_all(&kit_out)?;

                let mut updated_files = Vec::with_capacity(existing.files.len());
                let mut signed_dylibs = 0usize;
                for kf in &existing.files {
                    let bytes = kf.read_verified_bytes()?;
                    let dest = kit_out.join(&kf.file_name);
                    fs::write(&dest, &bytes)?;

                    let new_blake3 = if kf.file_name.ends_with(".dylib") {
                        let mut cmd = Command::new("/usr/bin/codesign");
                        cmd.args(["--force", "--sign", identity]);
                        if options_runtime {
                            cmd.args(["--options", "runtime"]);
                        }
                        if timestamp {
                            cmd.arg("--timestamp");
                        } else {
                            cmd.arg("--timestamp=none");
                        }
                        cmd.arg(&dest);
                        let output = cmd.output().map_err(|e| {
                            RustFacultyError::InvalidSpec(format!(
                                "failed to run /usr/bin/codesign on {}: {e}",
                                dest.display()
                            ))
                        })?;
                        if !output.status.success() {
                            return Err(RustFacultyError::InvalidSpec(format!(
                                "codesign failed on {} ({}): {}",
                                kf.file_name,
                                output.status,
                                String::from_utf8_lossy(&output.stderr).trim()
                            )));
                        }
                        let verify = Command::new("/usr/bin/codesign")
                            .args(["--verify", "--strict"])
                            .arg(&dest)
                            .output()
                            .map_err(|e| {
                                RustFacultyError::InvalidSpec(format!(
                                    "failed to verify signature on {}: {e}",
                                    dest.display()
                                ))
                            })?;
                        if !verify.status.success() {
                            return Err(RustFacultyError::InvalidSpec(format!(
                                "codesign --verify failed on {} ({}): {}",
                                kf.file_name,
                                verify.status,
                                String::from_utf8_lossy(&verify.stderr).trim()
                            )));
                        }
                        signed_dylibs += 1;
                        let signed_bytes = fs::read(&dest)?;
                        *blake3::hash(&signed_bytes).as_bytes()
                    } else {
                        kf.blake3
                    };

                    updated_files.push(RustKitFile {
                        file_name: kf.file_name.clone(),
                        source: RustKitSource::Disk(dest),
                        blake3: new_blake3,
                    });
                }

                let updated_kit = RustDepKit {
                    source_digest: existing.source_digest,
                    direct: existing.direct.clone(),
                    files: updated_files,
                };
                let digest = updated_kit.digest()?;
                let source_digest = updated_kit.source_digest()?;
                let mut sorted: Vec<&RustKitFile> = updated_kit.files.iter().collect();
                sorted.sort_by(|a, b| a.file_name.cmp(&b.file_name));
                let manifest_files = sorted
                    .into_iter()
                    .map(|kf| RustKitManifestFile {
                        file_name: kf.file_name.clone(),
                        blake3: hex::encode(kf.blake3),
                    })
                    .collect();
                let manifest = RustKitManifest {
                    schema_version: RUST_KIT_MANIFEST_SCHEMA_VERSION,
                    name: kit_name.clone(),
                    target: crate::HOST_TARGET.to_owned(),
                    source_digest: hex::encode(source_digest),
                    digest: hex::encode(digest),
                    direct: updated_kit.direct.clone(),
                    files: manifest_files,
                };
                let encoded = serde_json::to_vec_pretty(&manifest).map_err(|e| {
                    RustFacultyError::InvalidSpec(format!("serialize rust kit manifest: {e}"))
                })?;
                let tmp_manifest = kit_out.join(format!("{RUST_KIT_MANIFEST_FILE}.tmp"));
                fs::write(&tmp_manifest, &encoded)?;
                fs::rename(&tmp_manifest, kit_out.join(RUST_KIT_MANIFEST_FILE))?;

                let (reloaded_name, reloaded) = RustDepKit::load_from_dir(&kit_out)?;
                if reloaded_name != *kit_name {
                    return Err(RustFacultyError::InvalidSpec(format!(
                        "reloaded rust kit name mismatch: expected {kit_name:?}, got {reloaded_name:?}"
                    )));
                }
                if reloaded.source_digest != existing.source_digest {
                    return Err(RustFacultyError::InvalidSpec(format!(
                        "rust-kit sign unexpectedly changed source_digest for {kit_name:?}"
                    )));
                }
                signed_kits.insert(kit_name.clone(), (reloaded, signed_dylibs));
            }
            let verified = verify_rust_dep_kits_dir(out_kits_dir)?;
            if verified.len() != signed_kits.len() {
                return Err(RustFacultyError::InvalidSpec(format!(
                    "rust-kit sign verification count mismatch: expected {}, got {}",
                    signed_kits.len(),
                    verified.len()
                )));
            }
            Ok(signed_kits)
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(out_kits_dir);
        }
        result
    }
}

/// Locate a release-bundled `rust-kits/` directory adjacent to `exe`, checking:
/// 1. `<exe_dir>/rust-kits` (flat staged release directory)
/// 2. `<exe_dir>/../Resources/rust-kits` (macOS `.app/Contents/Resources/rust-kits`)
/// 3. `<exe_dir>/../lib/erlkonig/rust-kits` (Linux FHS user install
///    `~/.local/bin/erlkonig` and AppImage `AppDir/usr/bin/erlkonig`)
pub fn discover_bundled_rust_kits_dir_from(exe: &Path) -> Option<PathBuf> {
    let exe_dir = exe.parent()?;
    let adjacent = exe_dir.join(RUST_KITS_SUBDIR);
    if adjacent.is_dir() {
        return Some(adjacent);
    }
    let parent = exe_dir.parent()?;
    let resources = parent.join("Resources").join(RUST_KITS_SUBDIR);
    if resources.is_dir() {
        return Some(resources);
    }
    let linux_lib = parent.join("lib").join("erlkonig").join(RUST_KITS_SUBDIR);
    if linux_lib.is_dir() {
        return Some(linux_lib);
    }
    None
}

/// Locate a release-bundled `rust-kits/` directory adjacent to the running
/// `erlkonig` executable. Returns `None` if no bundled kit directory exists.
pub fn discover_bundled_rust_kits_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    discover_bundled_rust_kits_dir_from(&exe)
}

/// Build the release's default [`DEFAULT_RUST_GUEST_KIT_NAME`] kit from the
/// release's own `guests/` workspace into `target_dir`.
pub fn build_default_guest_kit(
    guests_workspace: &Path,
    target_dir: &Path,
) -> Result<RustDepKit, RustFacultyError> {
    RustDepKit::from_cargo_build(
        guests_workspace,
        DEFAULT_RUST_GUEST_PACKAGE,
        DEFAULT_RUST_GUEST_DIRECT_CRATES,
        target_dir,
    )
}

/// Build [`DEFAULT_RUST_GUEST_KIT_NAME`] from `guests_workspace` and atomically
/// stage it as a self-contained host kit directory under
/// `out_kits_dir/<DEFAULT_RUST_GUEST_KIT_NAME>/`.
pub fn stage_rust_guest_kit(
    guests_workspace: &Path,
    target_dir: &Path,
    out_kits_dir: &Path,
) -> Result<RustDepKit, RustFacultyError> {
    let kit = build_default_guest_kit(guests_workspace, target_dir)?;
    fs::create_dir_all(out_kits_dir)?;
    let dest = out_kits_dir.join(DEFAULT_RUST_GUEST_KIT_NAME);
    let staging = out_kits_dir.join(format!(
        ".{DEFAULT_RUST_GUEST_KIT_NAME}.tmp-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&staging);
    kit.save_to_dir(&staging, DEFAULT_RUST_GUEST_KIT_NAME, crate::HOST_TARGET)?;
    if dest.exists() {
        fs::remove_dir_all(&dest)?;
    }
    fs::rename(&staging, &dest)?;
    let (_, reloaded) = RustDepKit::load_from_dir(&dest)?;
    Ok(reloaded)
}

const RUST_KIT_HELP: &str = "Usage:
  erlkonig rust-kit stage --guests-dir ABSOLUTE_PATH --out-dir ABSOLUTE_PATH [--target-dir ABSOLUTE_PATH]
  erlkonig rust-kit sign --from ABSOLUTE_PATH --out-dir ABSOLUTE_PATH --identity IDENTITY [--options-runtime] [--timestamp | --timestamp=none]
  erlkonig rust-kit verify --dir ABSOLUTE_PATH

Manage this release's host-owned Rust guest dependency kits:
- `stage`: build `erlkonig-guest` from `guests/` and stage a BLAKE3-verified kit
  directory under `<out-dir>/erlkonig-guest/`.
- `sign` (macOS): strictly verify every kit in `--from`, sign every `.dylib`
  into fresh `--out-dir` with `/usr/bin/codesign`, refresh `.dylib` BLAKE3 and
  compiled `digest` (preserving `source_digest`), and reload.
- `verify`: strictly load and verify every kit under `--dir` through
  `RustDepKit::load_from_dir` and print the verified JSON receipt.";

/// Host-side CLI entrypoint for `erlkonig rust-kit ...`.
pub fn run_rust_kit_command(
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> anyhow::Result<()> {
    let raw: Vec<std::ffi::OsString> = args.into_iter().collect();
    if raw.is_empty()
        || raw
            .first()
            .and_then(|s| s.to_str())
            .is_some_and(|s| matches!(s, "-h" | "--help" | "help"))
    {
        println!("{RUST_KIT_HELP}");
        return Ok(());
    }
    let sub = raw[0]
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("rust-kit subcommand must be UTF-8"))?;
    match sub {
        "stage" => {
            let mut iter = raw.into_iter().skip(1);
            let mut guests_dir: Option<PathBuf> = None;
            let mut out_dir: Option<PathBuf> = None;
            let mut target_dir: Option<PathBuf> = None;
            while let Some(arg) = iter.next() {
                let flag = arg
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("rust-kit option must be UTF-8"))?;
                if flag == "-h" || flag == "--help" {
                    println!("{RUST_KIT_HELP}");
                    return Ok(());
                }
                let value = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("option {flag} requires a value"))?;
                let path = PathBuf::from(value);
                if !path.is_absolute() {
                    anyhow::bail!("{flag} must be an absolute path");
                }
                match flag {
                    "--guests-dir" => {
                        if guests_dir.replace(path).is_some() {
                            anyhow::bail!("duplicate option --guests-dir");
                        }
                    }
                    "--out-dir" => {
                        if out_dir.replace(path).is_some() {
                            anyhow::bail!("duplicate option --out-dir");
                        }
                    }
                    "--target-dir" => {
                        if target_dir.replace(path).is_some() {
                            anyhow::bail!("duplicate option --target-dir");
                        }
                    }
                    _ => anyhow::bail!("unknown option {flag}; use `erlkonig rust-kit --help`"),
                }
            }
            let guests_dir = guests_dir
                .ok_or_else(|| anyhow::anyhow!("rust-kit stage requires --guests-dir"))?;
            let out_dir =
                out_dir.ok_or_else(|| anyhow::anyhow!("rust-kit stage requires --out-dir"))?;
            let target_dir = target_dir.unwrap_or_else(|| guests_dir.join("target"));
            let kit = stage_rust_guest_kit(&guests_dir, &target_dir, &out_dir)?;
            let receipt = serde_json::json!({
                "name": DEFAULT_RUST_GUEST_KIT_NAME,
                "target": crate::HOST_TARGET,
                "source_digest": hex::encode(kit.source_digest()?),
                "digest": hex::encode(kit.digest()?),
                "file_count": kit.files.len(),
                "dir": out_dir.join(DEFAULT_RUST_GUEST_KIT_NAME).display().to_string(),
            });
            println!("{}", serde_json::to_string_pretty(&receipt)?);
            Ok(())
        }
        "sign" => {
            let mut iter = raw.into_iter().skip(1);
            let mut from_dir: Option<PathBuf> = None;
            let mut out_dir: Option<PathBuf> = None;
            let mut identity: Option<String> = None;
            let mut options_runtime = false;
            let mut timestamp: Option<bool> = None;
            while let Some(arg) = iter.next() {
                let flag = arg
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("rust-kit option must be UTF-8"))?;
                match flag {
                    "-h" | "--help" => {
                        println!("{RUST_KIT_HELP}");
                        return Ok(());
                    }
                    "--options-runtime" => {
                        options_runtime = true;
                    }
                    "--timestamp" => {
                        if timestamp.replace(true).is_some() {
                            anyhow::bail!("duplicate timestamp option");
                        }
                    }
                    "--timestamp=none" => {
                        if timestamp.replace(false).is_some() {
                            anyhow::bail!("duplicate timestamp option");
                        }
                    }
                    "--from" | "--out-dir" => {
                        let value = iter
                            .next()
                            .ok_or_else(|| anyhow::anyhow!("option {flag} requires a value"))?;
                        let path = PathBuf::from(value);
                        if !path.is_absolute() {
                            anyhow::bail!("{flag} must be an absolute path");
                        }
                        if flag == "--from" {
                            if from_dir.replace(path).is_some() {
                                anyhow::bail!("duplicate option --from");
                            }
                        } else if out_dir.replace(path).is_some() {
                            anyhow::bail!("duplicate option --out-dir");
                        }
                    }
                    "--identity" => {
                        let value = iter
                            .next()
                            .ok_or_else(|| anyhow::anyhow!("option --identity requires a value"))?;
                        let text = value
                            .into_string()
                            .map_err(|_| anyhow::anyhow!("--identity must be UTF-8"))?;
                        if identity.replace(text).is_some() {
                            anyhow::bail!("duplicate option --identity");
                        }
                    }
                    _ => anyhow::bail!("unknown option {flag}; use `erlkonig rust-kit --help`"),
                }
            }
            let from_dir =
                from_dir.ok_or_else(|| anyhow::anyhow!("rust-kit sign requires --from"))?;
            let out_dir =
                out_dir.ok_or_else(|| anyhow::anyhow!("rust-kit sign requires --out-dir"))?;
            let identity =
                identity.ok_or_else(|| anyhow::anyhow!("rust-kit sign requires --identity"))?;
            let timestamp = timestamp.unwrap_or(identity != "-");
            let signed =
                sign_rust_dep_kits_dir(&from_dir, &out_dir, &identity, options_runtime, timestamp)?;
            let mut kits_json = Vec::with_capacity(signed.len());
            for (name, (kit, signed_dylibs)) in &signed {
                kits_json.push(serde_json::json!({
                    "name": name,
                    "target": crate::HOST_TARGET,
                    "source_digest": hex::encode(kit.source_digest()?),
                    "digest": hex::encode(kit.digest()?),
                    "file_count": kit.files.len(),
                    "signed_dylibs": signed_dylibs,
                    "dir": out_dir.join(name).display().to_string(),
                }));
            }
            let receipt = serde_json::json!({ "kits": kits_json });
            println!("{}", serde_json::to_string_pretty(&receipt)?);
            Ok(())
        }
        "verify" => {
            let mut iter = raw.into_iter().skip(1);
            let mut dir: Option<PathBuf> = None;
            while let Some(arg) = iter.next() {
                let flag = arg
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("rust-kit option must be UTF-8"))?;
                if flag == "-h" || flag == "--help" {
                    println!("{RUST_KIT_HELP}");
                    return Ok(());
                }
                match flag {
                    "--dir" => {
                        let value = iter
                            .next()
                            .ok_or_else(|| anyhow::anyhow!("option --dir requires a value"))?;
                        let path = PathBuf::from(value);
                        if !path.is_absolute() {
                            anyhow::bail!("--dir must be an absolute path");
                        }
                        if dir.replace(path).is_some() {
                            anyhow::bail!("duplicate option --dir");
                        }
                    }
                    _ => anyhow::bail!("unknown option {flag}; use `erlkonig rust-kit --help`"),
                }
            }
            let dir = dir.ok_or_else(|| anyhow::anyhow!("rust-kit verify requires --dir"))?;
            let kits = verify_rust_dep_kits_dir(&dir)?;
            let mut kits_json = Vec::with_capacity(kits.len());
            for (name, kit) in &kits {
                kits_json.push(serde_json::json!({
                    "name": name,
                    "target": crate::HOST_TARGET,
                    "source_digest": hex::encode(kit.source_digest()?),
                    "digest": hex::encode(kit.digest()?),
                    "file_count": kit.files.len(),
                    "dir": dir.join(name).display().to_string(),
                }));
            }
            let receipt = serde_json::json!({ "kits": kits_json });
            println!("{}", serde_json::to_string_pretty(&receipt)?);
            Ok(())
        }
        other => {
            anyhow::bail!("unknown rust-kit subcommand {other:?}; use `erlkonig rust-kit --help`")
        }
    }
}

/// Remove ambient Cargo/Rust build-flag environment variables so two hosts
/// building the same kit cannot silently diverge via environment overrides or
/// inherited `.cargo/config.toml` rustflags.
///
/// Setting `CARGO_ENCODED_RUSTFLAGS=""` takes highest precedence in Cargo's
/// rustflags resolution order, neutralizing `RUSTFLAGS`, `build.rustflags`, and
/// `target.<...>.rustflags` from `~/.cargo/config.toml` or parent directories
/// while keeping Cargo's local registry cache usable offline.
/// `CARGO_BUILD_JOBS` is preserved because it caps build parallelism rather
/// than changing codegen or features.
fn clear_cargo_build_env(cmd: &mut Command) {
    cmd.env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTFLAGS")
        .env("CARGO_ENCODED_RUSTFLAGS", "")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER");
    for (k, _) in std::env::vars_os() {
        let Some(name) = k.to_str() else {
            continue;
        };
        // Preserve `CARGO_BUILD_JOBS` (resource cap, not a codegen or feature setting).
        if (name.starts_with("CARGO_BUILD_") && name != "CARGO_BUILD_JOBS")
            || name.starts_with("CARGO_PROFILE_")
            || name.starts_with("CARGO_TARGET_")
        {
            cmd.env_remove(name);
        }
    }
}

fn parse_path_dep_version(package_id: &str) -> Option<String> {
    if let Some((_, frag)) = package_id
        .strip_prefix("path+file://")
        .and_then(|rest| rest.rsplit_once('#'))
    {
        let ver = frag.rsplit_once('@').map_or(frag, |(_, v)| v);
        return Some(ver.to_owned());
    }
    // Legacy Cargo package_id form: "<name> <version> (path+file://...)"
    if package_id.contains("(path+file://") {
        let mut parts = package_id.split_whitespace();
        let _name = parts.next()?;
        let ver = parts.next()?;
        return Some(ver.to_owned());
    }
    None
}

fn collect_src_tree_files(
    pkg_dir: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, PathBuf>,
) -> Result<(), RustFacultyError> {
    let entries = fs::read_dir(dir)?;
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        if file_name.to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            collect_src_tree_files(pkg_dir, &path, out)?;
        } else if meta.is_file() {
            let rel = path.strip_prefix(pkg_dir).map_err(|_| {
                RustFacultyError::InvalidSpec(format!(
                    "kit source {} escaped package root {}",
                    path.display(),
                    pkg_dir.display()
                ))
            })?;
            let rel_posix = rel.to_string_lossy().replace('\\', "/");
            out.insert(rel_posix, path);
        }
    }
    Ok(())
}

fn hash_tagged_bytes(h: &mut blake3::Hasher, tag: &[u8], bytes: &[u8]) {
    h.update(tag);
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

fn compute_kit_source_digest(
    cargo: &std::ffi::OsStr,
    manifest_dir: &Path,
    package: &str,
    direct_crates: &[&str],
    cargo_json: &str,
) -> Result<[u8; 32], RustFacultyError> {
    // `--no-deps` never touches the network or external registries; it gives us
    // exact workspace_root and `package`'s manifest path offline.
    let mut meta_cmd = Command::new(cargo);
    clear_cargo_build_env(&mut meta_cmd);
    let meta_out = meta_cmd
        .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
        .current_dir(manifest_dir)
        .output()?;
    if !meta_out.status.success() {
        let diagnostics = String::from_utf8_lossy(&meta_out.stderr).trim().to_owned();
        return Err(RustFacultyError::RustcFailed { diagnostics });
    }
    let meta: serde_json::Value = serde_json::from_slice(&meta_out.stdout).map_err(|e| {
        RustFacultyError::InvalidSpec(format!("invalid cargo metadata output: {e}"))
    })?;
    let workspace_root = meta
        .get("workspace_root")
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .ok_or_else(|| {
            RustFacultyError::InvalidSpec("cargo metadata missing workspace_root".into())
        })?;
    let package_manifest = meta
        .get("packages")
        .and_then(|v| v.as_array())
        .and_then(|pkgs| {
            pkgs.iter().find_map(|p| {
                (p.get("name").and_then(|v| v.as_str()) == Some(package))
                    .then(|| p.get("manifest_path").and_then(|v| v.as_str()))
                    .flatten()
                    .map(PathBuf::from)
            })
        })
        .ok_or_else(|| {
            RustFacultyError::InvalidSpec(format!(
                "package {package:?} not found in cargo metadata for {}",
                manifest_dir.display()
            ))
        })?;

    let ws_manifest_bytes = fs::read(workspace_root.join("Cargo.toml"))?;
    let ws_lock_bytes = fs::read(workspace_root.join("Cargo.lock"))?;
    let pkg_manifest_bytes = fs::read(&package_manifest)?;

    // Hash every non-registry (`path+file://`) dependency compiled into the kit
    // along with its resolved edition, features, profile, Cargo.toml, build.rs,
    // and src/ tree — keyed by `(crate_name, version)` with zero host paths.
    struct PathDepRecord {
        manifest_path: PathBuf,
        edition: String,
        features: BTreeSet<String>,
        profile: (String, String, bool, bool),
        extra_src_paths: BTreeSet<PathBuf>,
    }
    let exclude = package.replace('-', "_");
    let mut path_deps: BTreeMap<(String, String), PathDepRecord> = BTreeMap::new();
    for line in cargo_json.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let msg: serde_json::Value = serde_json::from_str(trimmed).map_err(|e| {
            RustFacultyError::InvalidSpec(format!("invalid cargo json message: {e}"))
        })?;
        if msg.get("reason").and_then(|v| v.as_str()) != Some("compiler-artifact") {
            continue;
        }
        let Some(pkg_id) = msg.get("package_id").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(version) = parse_path_dep_version(pkg_id) else {
            continue;
        };
        let Some(target) = msg.get("target") else {
            continue;
        };
        let crate_name = target
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .replace('-', "_");
        if crate_name.is_empty() || crate_name == exclude {
            continue;
        }
        let kinds: Vec<&str> = target
            .get("kind")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        let is_proc_macro = kinds.iter().any(|&k| k == "proc-macro");
        let is_lib = kinds.iter().any(|&k| k == "lib" || k == "rlib");
        if !is_proc_macro && !is_lib {
            continue;
        }
        let profile_val = msg.get("profile");
        let opt_level = profile_val
            .and_then(|p| p.get("opt_level"))
            .and_then(|v| v.as_str())
            .unwrap_or("0")
            .to_owned();
        if !is_proc_macro && opt_level == "0" {
            continue;
        }
        let debuginfo = profile_val
            .and_then(|p| p.get("debuginfo"))
            .map(|v| v.to_string())
            .unwrap_or_default();
        let debug_assertions = profile_val
            .and_then(|p| p.get("debug_assertions"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let overflow_checks = profile_val
            .and_then(|p| p.get("overflow_checks"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let Some(manifest_path) = msg
            .get("manifest_path")
            .and_then(|v| v.as_str())
            .map(PathBuf::from)
        else {
            continue;
        };
        let edition = target
            .get("edition")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let entry = path_deps
            .entry((crate_name, version))
            .or_insert_with(|| PathDepRecord {
                manifest_path,
                edition,
                features: BTreeSet::new(),
                profile: (opt_level, debuginfo, debug_assertions, overflow_checks),
                extra_src_paths: BTreeSet::new(),
            });
        if let Some(feats) = msg.get("features").and_then(|v| v.as_array()) {
            for f in feats.iter().filter_map(|v| v.as_str()) {
                entry.features.insert(f.to_owned());
            }
        }
        if let Some(src_path) = target.get("src_path").and_then(|v| v.as_str()) {
            entry.extra_src_paths.insert(PathBuf::from(src_path));
        }
    }

    let mut h = blake3::Hasher::new();
    h.update(DEP_KIT_SOURCE_DOMAIN);
    hash_tagged_bytes(&mut h, b"P\0", package.as_bytes());
    let mut sorted_direct: Vec<String> =
        direct_crates.iter().map(|c| c.replace('-', "_")).collect();
    sorted_direct.sort();
    sorted_direct.dedup();
    h.update(b"DC\0");
    h.update(&(sorted_direct.len() as u64).to_le_bytes());
    for dc in &sorted_direct {
        hash_tagged_bytes(&mut h, b"d\0", dc.as_bytes());
    }
    h.update(b"CA\0");
    h.update(&(CARGO_KIT_BUILD_ARGS.len() as u64).to_le_bytes());
    for arg in CARGO_KIT_BUILD_ARGS {
        hash_tagged_bytes(&mut h, b"a\0", arg.as_bytes());
    }
    h.update(b"RA\0");
    h.update(&(RUSTC_PORTABLE_ARGS.len() as u64).to_le_bytes());
    for arg in RUSTC_PORTABLE_ARGS {
        hash_tagged_bytes(&mut h, b"r\0", arg.as_bytes());
    }
    hash_tagged_bytes(&mut h, b"WM\0", &ws_manifest_bytes);
    hash_tagged_bytes(&mut h, b"WL\0", &ws_lock_bytes);
    hash_tagged_bytes(&mut h, b"PM\0", &pkg_manifest_bytes);

    for rel_cfg in [".cargo/config.toml", ".cargo/config"] {
        let cfg_path = workspace_root.join(rel_cfg);
        if cfg_path.is_file() {
            h.update(b"CFG1\0");
            hash_tagged_bytes(&mut h, b"c\0", rel_cfg.as_bytes());
            hash_tagged_bytes(&mut h, b"b\0", &fs::read(&cfg_path)?);
        } else {
            h.update(b"CFG0\0");
        }
    }

    h.update(b"PD\0");
    h.update(&(path_deps.len() as u64).to_le_bytes());
    for ((crate_name, version), rec) in &path_deps {
        hash_tagged_bytes(&mut h, b"N\0", crate_name.as_bytes());
        hash_tagged_bytes(&mut h, b"V\0", version.as_bytes());
        hash_tagged_bytes(&mut h, b"ED\0", rec.edition.as_bytes());
        h.update(b"FT\0");
        h.update(&(rec.features.len() as u64).to_le_bytes());
        for f in &rec.features {
            hash_tagged_bytes(&mut h, b"f\0", f.as_bytes());
        }
        hash_tagged_bytes(&mut h, b"PO\0", rec.profile.0.as_bytes());
        hash_tagged_bytes(&mut h, b"PDi\0", rec.profile.1.as_bytes());
        h.update(&[rec.profile.2 as u8, rec.profile.3 as u8]);
        hash_tagged_bytes(&mut h, b"M\0", &fs::read(&rec.manifest_path)?);

        let pkg_dir = rec.manifest_path.parent().ok_or_else(|| {
            RustFacultyError::InvalidSpec(format!(
                "path dep manifest has no parent dir: {}",
                rec.manifest_path.display()
            ))
        })?;
        let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
        let build_rs = pkg_dir.join("build.rs");
        if build_rs.is_file() {
            files.insert("build.rs".to_owned(), build_rs);
        }
        let src_dir = pkg_dir.join("src");
        if src_dir.is_dir() {
            collect_src_tree_files(pkg_dir, &src_dir, &mut files)?;
        }
        for extra in &rec.extra_src_paths {
            if extra.is_file()
                && let Ok(rel) = extra.strip_prefix(pkg_dir)
            {
                let rel_posix = rel.to_string_lossy().replace('\\', "/");
                files.entry(rel_posix).or_insert_with(|| extra.clone());
            }
        }
        h.update(b"SF\0");
        h.update(&(files.len() as u64).to_le_bytes());
        for (rel_posix, path) in &files {
            let bytes = fs::read(path)?;
            hash_tagged_bytes(&mut h, b"sp\0", rel_posix.as_bytes());
            h.update(blake3::hash(&bytes).as_bytes());
        }
    }

    Ok(*h.finalize().as_bytes())
}

/// Canonical specification of a Rust guest faculty build from content-addressed
/// source blobs. `crate_root` must be one of `files`.
#[derive(Debug, Clone)]
pub struct RustBuildSpec<'a> {
    pub crate_root: &'a str,
    pub files: Vec<RustSourceFile<'a>>,
    pub exports: Vec<FacultyExportSpec>,
    /// Optional content-pinned dependency kit (`-L dependency=...` + `--extern`).
    pub kit: Option<&'a RustDepKit>,
}

/// A dependency kit as a source bundle names it. A rebuilding host matches its
/// registered kits by `digest` ([`RustDepKit::source_digest`], the
/// target-independent source/config identity); `name` is the publisher's
/// registration name, kept for messages only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustKitIdentity {
    pub name: String,
    pub digest: [u8; 32],
}

/// Owned entry of an [`OwnedRustSourceBundle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedRustSourceFile {
    pub path: String,
    pub blob_handle: Inline<Handle<UTF8String>>,
}

/// Platform-independent Rust guest source bundle replicated in the pile, so a
/// host with another target can rebuild the revision with its own rustc.
///
/// Canonical binary encoding (all integers little-endian):
///
/// ```text
/// "ERSB\x01"
/// crate_root:  u32 len, UTF-8 bytes
/// file count:  u32, then per file: path (u32 len, UTF-8), 32-byte blob handle
/// export count: u32, then per export: symbol (u32 len, UTF-8), kind u8
///               (1 = utf8, 2 = bytes, 3 = host_bytes)
/// kit:         u8 0 = none, or 1 then name (u32 len, UTF-8), 32-byte digest
/// ```
///
/// Files keep the spec order, which is the order [`build_input_resource`]
/// hashes them in. Nothing may follow the kit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedRustSourceBundle {
    pub crate_root: String,
    pub files: Vec<OwnedRustSourceFile>,
    pub exports: Vec<FacultyExportSpec>,
    pub kit: Option<RustKitIdentity>,
}

impl OwnedRustSourceBundle {
    /// Bundle `spec`. `kit_name` is the host registration name of
    /// `spec.kit`, and must be given exactly when the spec has a kit.
    pub fn from_spec(
        spec: &RustBuildSpec<'_>,
        kit_name: Option<&str>,
    ) -> Result<Self, RustFacultyError> {
        validate_build_spec(spec)?;
        let kit = match (spec.kit, kit_name) {
            (None, None) => None,
            (Some(kit), Some(name)) => {
                validate_kit_name(name)?;
                Some(RustKitIdentity {
                    name: name.to_owned(),
                    digest: kit.source_digest()?,
                })
            }
            _ => {
                return Err(RustFacultyError::InvalidSpec(
                    "a kit name is given exactly when the spec has a kit".into(),
                ));
            }
        };
        Ok(Self {
            crate_root: spec.crate_root.to_owned(),
            files: spec
                .files
                .iter()
                .map(|f| OwnedRustSourceFile {
                    path: f.path.to_owned(),
                    blob_handle: f.blob_handle,
                })
                .collect(),
            exports: spec.exports.clone(),
            kit,
        })
    }

    /// The build spec this bundle describes, linked against `kit`, which must
    /// be a host kit whose target-independent [`RustDepKit::source_digest`]
    /// matches what the bundle names (or `None` when it names none).
    pub fn as_spec<'a>(
        &'a self,
        kit: Option<&'a RustDepKit>,
    ) -> Result<RustBuildSpec<'a>, RustFacultyError> {
        match (&self.kit, kit) {
            (None, None) => {}
            (Some(wanted), Some(kit)) if kit.source_digest()? == wanted.digest => {}
            (Some(wanted), _) => {
                return Err(RustFacultyError::InvalidSpec(format!(
                    "bundle needs Rust dependency kit {:?} with source digest {}",
                    wanted.name,
                    hex::encode(wanted.digest)
                )));
            }
            (None, Some(_)) => {
                return Err(RustFacultyError::InvalidSpec(
                    "bundle names no Rust dependency kit".into(),
                ));
            }
        }
        Ok(RustBuildSpec {
            kit,
            ..self.as_spec_unlinked()
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        fn push_str(out: &mut Vec<u8>, s: &str) {
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        let mut out = Vec::new();
        out.extend_from_slice(SOURCE_BUNDLE_MAGIC);
        push_str(&mut out, &self.crate_root);
        out.extend_from_slice(&(self.files.len() as u32).to_le_bytes());
        for f in &self.files {
            push_str(&mut out, &f.path);
            out.extend_from_slice(&f.blob_handle.raw);
        }
        out.extend_from_slice(&(self.exports.len() as u32).to_le_bytes());
        for e in &self.exports {
            push_str(&mut out, &e.symbol);
            out.push(match e.kind {
                FacultyExportKind::Utf8 => 1,
                FacultyExportKind::Bytes => 2,
                FacultyExportKind::HostBytes => 3,
            });
        }
        match &self.kit {
            None => out.push(0),
            Some(kit) => {
                out.push(1);
                push_str(&mut out, &kit.name);
                out.extend_from_slice(&kit.digest);
            }
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, RustFacultyError> {
        let bad = |msg: String| RustFacultyError::InvalidSpec(msg);
        let mut pos = 0usize;
        let take = |pos: &mut usize, n: usize| -> Result<&[u8], RustFacultyError> {
            let end = pos
                .checked_add(n)
                .filter(|end| *end <= bytes.len())
                .ok_or_else(|| bad("truncated Rust source bundle".into()))?;
            let slice = &bytes[*pos..end];
            *pos = end;
            Ok(slice)
        };
        let take_u32 = |pos: &mut usize| -> Result<usize, RustFacultyError> {
            let raw = take(pos, 4)?;
            Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize)
        };
        let take_str = |pos: &mut usize| -> Result<String, RustFacultyError> {
            let len = take_u32(pos)?;
            std::str::from_utf8(take(pos, len)?)
                .map(str::to_owned)
                .map_err(|_| bad("invalid UTF-8 in Rust source bundle".into()))
        };
        let take_digest = |pos: &mut usize| -> Result<[u8; 32], RustFacultyError> {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(take(pos, 32)?);
            Ok(arr)
        };

        if take(&mut pos, SOURCE_BUNDLE_MAGIC.len())? != SOURCE_BUNDLE_MAGIC {
            return Err(bad(
                "not a Rust source bundle (magic is not ERSB\\x01)".into()
            ));
        }
        let crate_root = take_str(&mut pos)?;
        let file_count = take_u32(&mut pos)?;
        if file_count == 0 || file_count > MAX_FILES {
            return Err(bad(format!(
                "invalid Rust source bundle file count {file_count}"
            )));
        }
        let mut files = Vec::with_capacity(file_count);
        for _ in 0..file_count {
            let path = take_str(&mut pos)?;
            let blob_handle = Inline::new(take_digest(&mut pos)?);
            files.push(OwnedRustSourceFile { path, blob_handle });
        }
        let export_count = take_u32(&mut pos)?;
        if export_count == 0 || export_count > MAX_EXPORTS {
            return Err(bad(format!(
                "invalid Rust source bundle export count {export_count}"
            )));
        }
        let mut exports = Vec::with_capacity(export_count);
        for _ in 0..export_count {
            let symbol = take_str(&mut pos)?;
            let kind = match take(&mut pos, 1)?[0] {
                1 => FacultyExportKind::Utf8,
                2 => FacultyExportKind::Bytes,
                3 => FacultyExportKind::HostBytes,
                other => {
                    return Err(bad(format!(
                        "unknown Rust source bundle export kind {other}"
                    )));
                }
            };
            exports.push(FacultyExportSpec { symbol, kind });
        }
        let kit = match take(&mut pos, 1)?[0] {
            0 => None,
            1 => {
                let name = take_str(&mut pos)?;
                validate_kit_name(&name)?;
                let digest = take_digest(&mut pos)?;
                Some(RustKitIdentity { name, digest })
            }
            other => return Err(bad(format!("unknown Rust source bundle kit flag {other}"))),
        };
        if pos != bytes.len() {
            return Err(bad("trailing bytes after Rust source bundle".into()));
        }
        let bundle = Self {
            crate_root,
            files,
            exports,
            kit,
        };
        // The kit is checked by digest when the bundle is linked (`as_spec`).
        validate_build_spec(&bundle.as_spec_unlinked())?;
        Ok(bundle)
    }

    fn as_spec_unlinked(&self) -> RustBuildSpec<'_> {
        RustBuildSpec {
            crate_root: &self.crate_root,
            files: self
                .files
                .iter()
                .map(|f| RustSourceFile {
                    path: &f.path,
                    blob_handle: f.blob_handle,
                })
                .collect(),
            exports: self.exports.clone(),
            kit: None,
        }
    }
}

fn validate_kit_name(name: &str) -> Result<(), RustFacultyError> {
    if name.trim().is_empty() {
        return Err(RustFacultyError::InvalidSpec(
            "Rust dependency kit name must be non-empty".into(),
        ));
    }
    Ok(())
}

/// Canonical zero-JSON binary manifest (`ERDK\x01`) for a compiled [`RustDepKit`]
/// stored as content-addressed blobs inside a TribleSpace `faculty` collection.
///
/// Each `.rlib` / `.rmeta` / `.so` / `.dylib` file is referenced by its flat
/// `file_name` and exact `RawBytes` blob handle (equal to its BLAKE3 digest).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedRustDepKitManifest {
    pub source_digest: [u8; 32],
    pub direct: BTreeMap<String, String>,
    pub files: Vec<(String, [u8; 32])>,
}

impl OwnedRustDepKitManifest {
    /// Build a canonical manifest from a validated [`RustDepKit`].
    pub fn from_dep_kit(kit: &RustDepKit) -> Result<Self, RustFacultyError> {
        validate_dep_kit(kit)?;
        let mut files: Vec<(String, [u8; 32])> = kit
            .files
            .iter()
            .map(|kf| (kf.file_name.clone(), kf.blake3))
            .collect();
        files.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(Self {
            source_digest: kit.source_digest,
            direct: kit.direct.clone(),
            files,
        })
    }

    /// Encode into canonical `ERDK\x01` bytes (zero JSON).
    pub fn encode(&self) -> Vec<u8> {
        fn push_str(out: &mut Vec<u8>, s: &str) {
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        let mut out = Vec::new();
        out.extend_from_slice(DEP_KIT_MANIFEST_MAGIC);
        out.extend_from_slice(&self.source_digest);
        out.extend_from_slice(&(self.direct.len() as u32).to_le_bytes());
        for (crate_name, file_name) in &self.direct {
            push_str(&mut out, crate_name);
            push_str(&mut out, file_name);
        }
        let mut sorted_files = self.files.clone();
        sorted_files.sort_by(|a, b| a.0.cmp(&b.0));
        out.extend_from_slice(&(sorted_files.len() as u32).to_le_bytes());
        for (file_name, digest) in &sorted_files {
            push_str(&mut out, file_name);
            out.extend_from_slice(digest);
        }
        out
    }

    /// Decode and structurally validate a canonical `ERDK\x01` manifest.
    pub fn decode(bytes: &[u8]) -> Result<Self, RustFacultyError> {
        let bad = |msg: String| RustFacultyError::InvalidSpec(msg);
        let mut pos = 0usize;
        let take = |pos: &mut usize, n: usize| -> Result<&[u8], RustFacultyError> {
            let end = pos
                .checked_add(n)
                .filter(|end| *end <= bytes.len())
                .ok_or_else(|| bad("truncated Rust dependency kit manifest".into()))?;
            let slice = &bytes[*pos..end];
            *pos = end;
            Ok(slice)
        };
        let take_u32 = |pos: &mut usize| -> Result<usize, RustFacultyError> {
            let raw = take(pos, 4)?;
            Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize)
        };
        let take_str = |pos: &mut usize| -> Result<String, RustFacultyError> {
            let len = take_u32(pos)?;
            std::str::from_utf8(take(pos, len)?)
                .map(str::to_owned)
                .map_err(|_| bad("invalid UTF-8 in Rust dependency kit manifest".into()))
        };
        let take_digest = |pos: &mut usize| -> Result<[u8; 32], RustFacultyError> {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(take(pos, 32)?);
            Ok(arr)
        };

        if take(&mut pos, DEP_KIT_MANIFEST_MAGIC.len())? != DEP_KIT_MANIFEST_MAGIC {
            return Err(bad(
                "not a Rust dependency kit manifest (magic is not ERDK\x01)".into(),
            ));
        }
        let source_digest = take_digest(&mut pos)?;

        let direct_count = take_u32(&mut pos)?;
        if direct_count == 0 || direct_count > MAX_KIT_FILES {
            return Err(bad(format!(
                "Rust dependency kit manifest has invalid direct count {direct_count}"
            )));
        }
        let mut direct = BTreeMap::new();
        for _ in 0..direct_count {
            let crate_name = take_str(&mut pos)?;
            let file_name = take_str(&mut pos)?;
            if direct.insert(crate_name.clone(), file_name).is_some() {
                return Err(bad(format!(
                    "duplicate direct crate {crate_name:?} in Rust dependency kit manifest"
                )));
            }
        }

        let file_count = take_u32(&mut pos)?;
        if file_count == 0 || file_count > MAX_KIT_FILES {
            return Err(bad(format!(
                "Rust dependency kit manifest has invalid file count {file_count}"
            )));
        }
        let mut files = Vec::with_capacity(file_count);
        for _ in 0..file_count {
            let file_name = take_str(&mut pos)?;
            let digest = take_digest(&mut pos)?;
            files.push((file_name, digest));
        }

        if pos != bytes.len() {
            return Err(bad(format!(
                "trailing {} byte(s) in Rust dependency kit manifest",
                bytes.len() - pos
            )));
        }

        let probe_kit = RustDepKit {
            source_digest,
            direct: direct.clone(),
            files: files
                .iter()
                .map(|(name, digest)| RustKitFile::from_bytes(name.clone(), Vec::new(), *digest))
                .collect(),
        };
        validate_dep_kit(&probe_kit)?;
        Ok(Self {
            source_digest,
            direct,
            files,
        })
    }

    /// Materialize a verified in-memory [`RustDepKit`] by fetching every file
    /// blob directly from `reader` and checking its BLAKE3 digest.
    pub fn materialize_from_pile<R: BlobStoreGet>(
        &self,
        reader: &R,
    ) -> Result<RustDepKit, RustFacultyError> {
        let mut files = Vec::with_capacity(self.files.len());
        for (file_name, digest) in &self.files {
            let handle = Inline::<Handle<RawBytes>>::new(*digest);
            let bytes: Bytes = BlobStoreGet::get(reader, handle).map_err(|e| {
                RustFacultyError::KitRead {
                    file_name: file_name.clone(),
                    detail: format!("read pile blob {}: {e:?}", hex::encode(digest)),
                }
            })?;
            if *blake3::hash(bytes.as_ref()).as_bytes() != *digest {
                return Err(RustFacultyError::KitDigestMismatch {
                    file_name: file_name.clone(),
                });
            }
            files.push(RustKitFile::from_bytes(
                file_name.clone(),
                bytes.as_ref().to_vec(),
                *digest,
            ));
        }
        let kit = RustDepKit {
            source_digest: self.source_digest,
            direct: self.direct.clone(),
            files,
        };
        validate_dep_kit(&kit)?;
        Ok(kit)
    }
}

/// Host-local cache key binding a Rust source bundle digest to this host's
/// exact rustc version, target triple, codegen flags, and local compiled
/// dependency kit digest (if any).
pub fn local_cache_key(
    source_bundle_digest: [u8; 32],
    toolchain_version: &str,
    target_triple: &str,
    kit_compiled_digest: Option<&[u8; 32]>,
) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(LOCAL_CACHE_KEY_DOMAIN);
    hasher.update(&source_bundle_digest);
    hasher.update(&(toolchain_version.len() as u64).to_le_bytes());
    hasher.update(toolchain_version.as_bytes());
    hasher.update(&(target_triple.len() as u64).to_le_bytes());
    hasher.update(target_triple.as_bytes());
    hasher.update(&(CODEGEN_FLAGS.len() as u64).to_le_bytes());
    hasher.update(CODEGEN_FLAGS.as_bytes());
    match kit_compiled_digest {
        None => {
            hasher.update(&[0]);
        }
        Some(digest) => {
            hasher.update(&[1]);
            hasher.update(digest);
        }
    }
    *hasher.finalize().as_bytes()
}

/// Discovered host Rust toolchain used to compile guest faculties.
#[derive(Debug, Clone)]
pub struct RustToolchain {
    /// The real compiler, `<sysroot>/bin/rustc` (never a rustup shim).
    pub rustc_bin: PathBuf,
    pub sysroot: PathBuf,
    /// Full trimmed `rustc -vV` output (release, commit-hash, LLVM version, host).
    pub version: String,
    /// The `host:` line of `rustc -vV`.
    pub target_triple: String,
}

impl RustToolchain {
    /// Discover rustc as [`Self::discover`] does, and require that it builds
    /// for this host ([`crate::HOST_TARGET`]): a faculty it compiled for any
    /// other target (an x86 rustc under Rosetta, say) could not load here.
    pub fn discover_for_host() -> Result<Self, RustFacultyError> {
        let tc = Self::discover()?;
        tc.require_target(crate::HOST_TARGET)?;
        Ok(tc)
    }

    /// Refuse a toolchain whose host triple is not `host_target`.
    pub fn require_target(&self, host_target: &str) -> Result<(), RustFacultyError> {
        if self.target_triple == host_target {
            return Ok(());
        }
        Err(RustFacultyError::ToolchainUnavailable(format!(
            "rustc {} builds for {}, but this host is {host_target}; a faculty built with it could not load here",
            self.rustc_bin.display(),
            self.target_triple
        )))
    }

    /// Discover rustc from `RUSTC`, `PATH`, or `$HOME/.cargo/bin/rustc`.
    pub fn discover() -> Result<Self, RustFacultyError> {
        let mut candidates = Vec::new();
        if let Ok(explicit) = std::env::var("RUSTC")
            && !explicit.trim().is_empty()
        {
            candidates.push(PathBuf::from(explicit));
        }
        candidates.push(PathBuf::from("rustc"));
        if let Ok(home) = std::env::var("HOME") {
            candidates.push(PathBuf::from(home).join(".cargo/bin/rustc"));
        }

        let mut last_err = String::from("no rustc executable found");
        for bin in candidates {
            match Self::from_rustc_bin(&bin) {
                Ok(tc) => return Ok(tc),
                Err(err) => last_err = err.to_string(),
            }
        }
        Err(RustFacultyError::ToolchainUnavailable(last_err))
    }

    /// Resolve the real compiler behind `candidate` (which may be a rustup shim).
    pub fn from_rustc_bin(candidate: &Path) -> Result<Self, RustFacultyError> {
        let sysroot_out = run_tool(candidate, &["--print", "sysroot"])?;
        let sysroot = PathBuf::from(sysroot_out.trim());
        if sysroot.as_os_str().is_empty() {
            return Err(RustFacultyError::ToolchainUnavailable(format!(
                "{} --print sysroot returned an empty path",
                candidate.display()
            )));
        }
        let rustc_bin = sysroot.join("bin").join("rustc");
        if !rustc_bin.is_file() {
            return Err(RustFacultyError::ToolchainUnavailable(format!(
                "{} is not a file",
                rustc_bin.display()
            )));
        }
        let version = run_tool(&rustc_bin, &["-vV"])?.trim().to_owned();
        let target_triple = version
            .lines()
            .find_map(|l| l.strip_prefix("host:"))
            .map(|h| h.trim().to_owned())
            .filter(|h| !h.is_empty())
            .ok_or_else(|| {
                RustFacultyError::ToolchainUnavailable(format!(
                    "{} -vV has no host: line",
                    rustc_bin.display()
                ))
            })?;
        Ok(Self {
            rustc_bin,
            sysroot,
            version,
            target_triple,
        })
    }
}

fn run_tool(bin: &Path, args: &[&str]) -> Result<String, RustFacultyError> {
    let out = Command::new(bin)
        .args(args)
        .env_remove("RUSTC_WRAPPER")
        .output()
        .map_err(|e| {
            RustFacultyError::ToolchainUnavailable(format!("failed to run {}: {e}", bin.display()))
        })?;
    if !out.status.success() {
        return Err(RustFacultyError::ToolchainUnavailable(format!(
            "{} {} exited {}: {}",
            bin.display(),
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    String::from_utf8(out.stdout).map_err(|_| {
        RustFacultyError::ToolchainUnavailable(format!(
            "{} {} printed non-UTF-8 output",
            bin.display(),
            args.join(" ")
        ))
    })
}

fn export_kind_tag(kind: FacultyExportKind) -> &'static [u8] {
    match kind {
        FacultyExportKind::Utf8 => b"utf8",
        FacultyExportKind::Bytes => b"bytes",
        FacultyExportKind::HostBytes => b"host_bytes",
    }
}

fn is_rust_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn validate_source_path(path: &str) -> Result<(), RustFacultyError> {
    let bad = |why: &str| {
        Err(RustFacultyError::InvalidSpec(format!(
            "invalid source path {path:?}: {why}"
        )))
    };
    if path.is_empty() {
        return bad("empty");
    }
    if path.contains('\0') {
        return bad("contains NUL");
    }
    if path.contains('\\') {
        return bad("backslash separator");
    }
    if path.starts_with('/') {
        return bad("absolute path");
    }
    let Some(stem_path) = path.strip_suffix(".rs") else {
        return bad("must end in .rs");
    };
    for component in stem_path.split('/') {
        if component.is_empty() {
            return bad("empty path component");
        }
        if !is_rust_identifier(component) {
            return bad("components must be ASCII Rust identifiers (no '.', '..', '-')");
        }
    }
    Ok(())
}

fn validate_c_identifier(sym: &str) -> Result<(), RustFacultyError> {
    if !is_rust_identifier(sym) {
        return Err(RustFacultyError::InvalidSpec(format!(
            "invalid C export symbol {sym:?}"
        )));
    }
    Ok(())
}

fn validate_kit_file_name(name: &str) -> Result<(), RustFacultyError> {
    let bad = |why: &str| {
        Err(RustFacultyError::InvalidSpec(format!(
            "invalid kit filename {name:?}: {why}"
        )))
    };
    if name.is_empty() {
        return bad("empty");
    }
    if name.contains('\0') || name.contains('/') || name.contains('\\') {
        return bad("must be a flat filename");
    }
    if name == "." || name == ".." {
        return bad("path traversal");
    }
    if !(name.ends_with(".rlib")
        || name.ends_with(".rmeta")
        || name.ends_with(".dylib")
        || name.ends_with(".so"))
    {
        return bad("must end in .rlib, .rmeta, .dylib, or .so");
    }
    Ok(())
}

/// Validate a dependency kit. Never panics.
pub fn validate_dep_kit(kit: &RustDepKit) -> Result<(), RustFacultyError> {
    if kit.files.is_empty() {
        return Err(RustFacultyError::InvalidSpec(
            "dep kit must contain at least one artifact file".into(),
        ));
    }
    if kit.files.len() > MAX_KIT_FILES {
        return Err(RustFacultyError::InvalidSpec(format!(
            "dep kit has {} files (max {MAX_KIT_FILES})",
            kit.files.len()
        )));
    }
    let mut seen = BTreeSet::new();
    for kf in &kit.files {
        validate_kit_file_name(&kf.file_name)?;
        if !seen.insert(kf.file_name.as_str()) {
            return Err(RustFacultyError::InvalidSpec(format!(
                "duplicate kit filename {:?}",
                kf.file_name
            )));
        }
    }
    if kit.direct.is_empty() {
        return Err(RustFacultyError::InvalidSpec(
            "dep kit must declare at least one direct --extern crate".into(),
        ));
    }
    for (crate_name, file_name) in &kit.direct {
        if !is_rust_identifier(crate_name) {
            return Err(RustFacultyError::InvalidSpec(format!(
                "invalid direct crate name {crate_name:?}"
            )));
        }
        if !seen.contains(file_name.as_str()) {
            return Err(RustFacultyError::InvalidSpec(format!(
                "direct crate {crate_name:?} names {file_name:?}, which is not in kit.files"
            )));
        }
    }
    Ok(())
}

/// Validate a build spec. Never panics.
pub fn validate_build_spec(spec: &RustBuildSpec<'_>) -> Result<(), RustFacultyError> {
    if spec.files.is_empty() {
        return Err(RustFacultyError::InvalidSpec(
            "build spec must contain at least one source file".into(),
        ));
    }
    if spec.files.len() > MAX_FILES {
        return Err(RustFacultyError::InvalidSpec(format!(
            "build spec has {} files (max {MAX_FILES})",
            spec.files.len()
        )));
    }
    let mut seen_paths = BTreeSet::new();
    for f in &spec.files {
        validate_source_path(f.path)?;
        if !seen_paths.insert(f.path) {
            return Err(RustFacultyError::InvalidSpec(format!(
                "duplicate source path {:?}",
                f.path
            )));
        }
    }
    if !seen_paths.contains(spec.crate_root) {
        return Err(RustFacultyError::InvalidSpec(format!(
            "crate root {:?} not listed in build spec files",
            spec.crate_root
        )));
    }
    if spec.exports.is_empty() {
        return Err(RustFacultyError::InvalidSpec(
            "build spec must declare at least one export".into(),
        ));
    }
    if spec.exports.len() > MAX_EXPORTS {
        return Err(RustFacultyError::InvalidSpec(format!(
            "build spec has {} exports (max {MAX_EXPORTS})",
            spec.exports.len()
        )));
    }
    let mut seen_exports = BTreeSet::new();
    for e in &spec.exports {
        validate_c_identifier(&e.symbol)?;
        if !seen_exports.insert(e.symbol.as_str()) {
            return Err(RustFacultyError::InvalidSpec(format!(
                "duplicate export symbol {:?}",
                e.symbol
            )));
        }
    }
    if let Some(kit) = spec.kit {
        validate_dep_kit(kit)?;
    }
    Ok(())
}

/// Compute the content-addressed `CapabilityResource` binding the exact rustc
/// version, host target, edition, codegen flags, crate root, every file's path
/// and source blob handle, and every declared export.
pub fn build_input_resource(
    toolchain_version: &str,
    target_triple: &str,
    spec: &RustBuildSpec<'_>,
) -> Result<CapabilityResource, RustFacultyError> {
    validate_build_spec(spec)?;
    let mut h = blake3::Hasher::new();
    h.update(BUILD_INPUT_DOMAIN);
    h.update(b"V\0");
    h.update(toolchain_version.as_bytes());
    h.update(b"\0T\0");
    h.update(target_triple.as_bytes());
    h.update(b"\0ED\0");
    h.update(RUST_FACULTY_EDITION.as_bytes());
    h.update(b"\0CG\0");
    h.update(CODEGEN_FLAGS.as_bytes());
    h.update(b"\0R\0");
    h.update(spec.crate_root.as_bytes());
    h.update(b"\0");
    for f in &spec.files {
        h.update(b"F\0");
        h.update(f.path.as_bytes());
        h.update(b"\0");
        h.update(&f.blob_handle.raw);
    }
    for e in &spec.exports {
        h.update(b"E\0");
        h.update(e.symbol.as_bytes());
        h.update(b"\0");
        h.update(export_kind_tag(e.kind));
        h.update(b"\0");
    }
    if let Some(kit) = spec.kit {
        let kit_digest = kit.digest()?;
        h.update(b"K\0");
        h.update(&kit_digest);
    }
    Ok(CapabilityResource::new(*h.finalize().as_bytes()))
}

/// Capability-gated compilation of a Rust guest crate read straight from a pile.
///
/// Verifies `ACTION_FACULTY_COMPILE` against the exact [`build_input_resource`]
/// before reading sources or invoking rustc.
#[allow(clippy::too_many_arguments)]
pub fn compile_authorized<R>(
    reader: &R,
    toolchain: &RustToolchain,
    trust_roots: &[VerifyingKey],
    builder: VerifyingKey,
    threshold: NonZeroUsize,
    spec: &RustBuildSpec<'_>,
    scratch_dir: &Path,
) -> Result<CompiledArtifact, RustFacultyError>
where
    R: CapabilityProofRead + BlobStoreGet,
{
    let build_inputs = build_input_resource(&toolchain.version, &toolchain.target_triple, spec)?;
    let decision = decide_capability_quorum(
        reader,
        trust_roots,
        builder,
        build_inputs,
        ACTION_FACULTY_COMPILE,
        threshold,
    )
    .map_err(|e| match e {
        FacultyError::CapabilityRead(msg) => RustFacultyError::CapabilityRead(msg),
        other => RustFacultyError::CapabilityRead(other.to_string()),
    })?;
    if decision != QuorumOutcome::Met {
        return Err(RustFacultyError::CompileRefused(decision));
    }

    let mut files: Vec<(&str, String)> = Vec::with_capacity(spec.files.len());
    for f in &spec.files {
        let view: View<str> =
            reader
                .get(f.blob_handle)
                .map_err(|e| RustFacultyError::SourceRead {
                    path: f.path.to_owned(),
                    detail: e.to_string(),
                })?;
        files.push((f.path, (*view).to_owned()));
    }

    compile_verified_sources(toolchain, build_inputs, spec, &files, scratch_dir)
}

fn source_handle(text: &str) -> Inline<Handle<UTF8String>> {
    IntoBlob::<UTF8String>::to_blob(text.to_owned()).get_handle()
}

/// Path of the shared library rustc writes for the guest crate.
fn artifact_file_name() -> String {
    let ext = if cfg!(target_os = "macos") {
        "dylib"
    } else {
        "so"
    };
    format!("lib{RUST_FACULTY_CRATE_NAME}.{ext}")
}

/// Compile pre-verified Rust sources into a `cdylib`. Callers using
/// pile-backed capabilities should prefer [`compile_authorized`].
///
/// `files` must contain exactly the spec's paths, each with text whose
/// `UTF8String` blob handle equals the spec's handle, and `build_inputs` must
/// equal [`build_input_resource`] for this toolchain and spec. `scratch_dir`
/// may exist but must not yet contain `src/` or `out/`, so no stale file can
/// leak into the build.
pub fn compile_verified_sources(
    toolchain: &RustToolchain,
    build_inputs: CapabilityResource,
    spec: &RustBuildSpec<'_>,
    files: &[(&str, String)],
    scratch_dir: &Path,
) -> Result<CompiledArtifact, RustFacultyError> {
    let expected_inputs = build_input_resource(&toolchain.version, &toolchain.target_triple, spec)?;
    if expected_inputs != build_inputs {
        return Err(RustFacultyError::InvalidSpec(
            "build_inputs do not match this toolchain and spec".into(),
        ));
    }
    if files.len() != spec.files.len() {
        return Err(RustFacultyError::InvalidSpec(format!(
            "expected {} source files, got {}",
            spec.files.len(),
            files.len()
        )));
    }
    for sf in &spec.files {
        let Some((_, text)) = files.iter().find(|(p, _)| *p == sf.path) else {
            return Err(RustFacultyError::InvalidSpec(format!(
                "missing source text for {:?}",
                sf.path
            )));
        };
        if source_handle(text) != sf.blob_handle {
            return Err(RustFacultyError::InvalidSpec(format!(
                "source text for {:?} does not match its blob handle",
                sf.path
            )));
        }
    }

    fs::create_dir_all(scratch_dir)?;
    // Canonicalize so `--remap-path-prefix` matches what rustc sees (e.g.
    // macOS `/var` -> `/private/var`) and embedded paths stay host-independent.
    let scratch = fs::canonicalize(scratch_dir)?;
    let src_dir = scratch.join("src");
    let out_dir = scratch.join("out");
    fs::create_dir(&src_dir)?;
    fs::create_dir(&out_dir)?;

    for (path, text) in files {
        let dest = src_dir.join(path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&dest, text)?;
    }

    let mut remap = std::ffi::OsString::from(scratch.as_os_str());
    remap.push(format!("={REMAP_TARGET}"));

    let mut cmd = Command::new(&toolchain.rustc_bin);
    cmd.current_dir(&scratch)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTC_WRAPPER")
        .args(RUSTC_PORTABLE_ARGS)
        .args(RUSTC_PLATFORM_ARGS);

    let mut staged_kit_paths: HashSet<PathBuf> = HashSet::new();
    if let Some(kit) = spec.kit {
        let deps_dir = scratch.join("deps");
        fs::create_dir(&deps_dir)?;
        for kf in &kit.files {
            let bytes = kf.read_verified_bytes()?;
            let dest = deps_dir.join(&kf.file_name);
            fs::write(&dest, &bytes)?;
            #[cfg(unix)]
            if kf.file_name.ends_with(".dylib") || kf.file_name.ends_with(".so") {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&dest, fs::Permissions::from_mode(0o755))?;
            }
            staged_kit_paths.insert(dest);
        }
        let mut dep_arg = std::ffi::OsString::from("dependency=");
        dep_arg.push(deps_dir.as_os_str());
        cmd.arg("-L").arg(&dep_arg);
        for (crate_name, file_name) in &kit.direct {
            let mut ext_arg = std::ffi::OsString::from(crate_name);
            ext_arg.push("=");
            ext_arg.push(deps_dir.join(file_name).as_os_str());
            cmd.arg("--extern").arg(&ext_arg);
        }
    }

    let out = cmd
        .arg("--remap-path-prefix")
        .arg(&remap)
        .arg("--out-dir")
        .arg(&out_dir)
        .arg(src_dir.join(spec.crate_root))
        .output()?;
    if !out.status.success() {
        let diagnostics = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        )
        .trim()
        .to_owned();
        return Err(RustFacultyError::RustcFailed { diagnostics });
    }

    // The digest must describe everything the build read. rustc's dep-info
    // lists every file it opened (include_str!, #[path], mod files) and every
    // env! / option_env! lookup; anything outside the spec (and staged kit) is refused.
    // This post-compile check protects artifact provenance, not rustc sandboxing.
    let dep_info = fs::read_to_string(out_dir.join(format!("{RUST_FACULTY_CRATE_NAME}.d")))?;
    check_dep_info(&dep_info, &scratch, &src_dir, spec, &staged_kit_paths)?;

    let bytes = fs::read(out_dir.join(artifact_file_name()))?;
    let artifact_blake3 = *blake3::hash(&bytes).as_bytes();
    Ok(CompiledArtifact {
        build_inputs,
        artifact_resource: artifact_resource(build_inputs, &bytes),
        artifact_blake3,
        bytes,
    })
}

/// Refuse a build whose dep-info names a file outside the spec or an
/// environment lookup, because neither is bound into `build_inputs`.
///
/// `allowed` keeps the exact pre-compile canonical paths as staged (`src_dir`
/// and `staged_kit_paths` live under canonical `scratch` with fresh ordinary
/// files) and is never re-canonicalized after compilation, so redirecting a
/// declared leaf via a symlink cannot bless both sides. Only reported dep
/// paths are resolved relative to `scratch` (rustc's cwd) and canonicalized
/// before exact membership testing, so parent-relative `#[path = "../..."]`
/// links between declared files work verbatim while escapes, undeclared
/// siblings, and missing paths all fail closed.
fn check_dep_info(
    dep_info: &str,
    scratch: &Path,
    src_dir: &Path,
    spec: &RustBuildSpec<'_>,
    staged_kit_paths: &HashSet<PathBuf>,
) -> Result<(), RustFacultyError> {
    let mut allowed: HashSet<PathBuf> = spec.files.iter().map(|f| src_dir.join(f.path)).collect();
    allowed.extend(staged_kit_paths.iter().cloned());
    for line in dep_info.lines() {
        if let Some(env) = line.strip_prefix("# env-dep:") {
            let name = env.split('=').next().unwrap_or(env);
            return Err(RustFacultyError::InvalidSpec(format!(
                "guest reads environment variable {name:?}, which build inputs do not bind"
            )));
        }
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let Some((_, deps)) = line.split_once(": ").or_else(|| line.split_once(':')) else {
            continue;
        };
        // Make-style escaping: `\ ` is a space inside a path.
        let mut current = String::new();
        let mut paths = Vec::new();
        let mut chars = deps.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\\' if chars.peek() == Some(&' ') => {
                    current.push(' ');
                    chars.next();
                }
                ' ' => {
                    if !current.is_empty() {
                        paths.push(std::mem::take(&mut current));
                    }
                }
                _ => current.push(c),
            }
        }
        if !current.is_empty() {
            paths.push(current);
        }
        for p in paths {
            let raw = Path::new(&p);
            let candidate = if raw.is_absolute() {
                raw.to_path_buf()
            } else {
                scratch.join(raw)
            };
            let Ok(canonical) = fs::canonicalize(&candidate) else {
                return Err(RustFacultyError::InvalidSpec(format!(
                    "guest reads {p:?}, which is not one of the spec's source files"
                )));
            };
            if !allowed.contains(&canonical) {
                return Err(RustFacultyError::InvalidSpec(format!(
                    "guest reads {p:?}, which is not one of the spec's source files"
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use std::ffi::CString;
    use triblespace::core::capability::{
        CapabilityHandle, CapabilityProof, capability_action, capability_delegate_action,
    };
    use triblespace::core::repo::CapabilityProofStore;
    use triblespace::core::repo::pile::PileFile;
    use triblespace::prelude::blobencodings::SimpleArchive;
    use triblespace::prelude::{BlobStorePut, Id, TribleSet, entity};

    #[test]
    fn a_rustc_for_another_target_is_refused_by_both_triples() {
        let tc = RustToolchain {
            rustc_bin: PathBuf::from("/opt/x86/bin/rustc"),
            sysroot: PathBuf::from("/opt/x86"),
            version: "rustc 0.0.0".into(),
            target_triple: "x86_64-apple-darwin".into(),
        };
        assert!(tc.require_target("x86_64-apple-darwin").is_ok());
        let refused = tc
            .require_target("aarch64-apple-darwin")
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("builds for x86_64-apple-darwin")
                && refused.contains("this host is aarch64-apple-darwin"),
            "{refused}"
        );
    }

    const LIB_RS: &str = r#"mod ops;

#[no_mangle]
pub extern "C" fn erlkonig_faculty_abi_version() -> u32 {
    2
}

#[no_mangle]
pub extern "C" fn erlkonig_test_mix(a: u32, b: u32) -> u32 {
    ops::mix(a, b)
}
"#;

    const OPS_RS: &str = r#"pub fn mix(a: u32, b: u32) -> u32 {
    a.wrapping_mul(31).wrapping_add(b)
}
"#;

    const LIB_RS_TYPE_ERROR: &str = r#"#[no_mangle]
pub extern "C" fn erlkonig_faculty_abi_version() -> u32 {
    let x: u32 = "not a number";
    x
}
"#;

    fn h(seed: u8) -> Inline<Handle<UTF8String>> {
        Inline::new([seed; 32])
    }

    fn spec_with<'a>(
        crate_root: &'a str,
        files: Vec<(&'a str, Inline<Handle<UTF8String>>)>,
        exports: &[&str],
    ) -> RustBuildSpec<'a> {
        RustBuildSpec {
            crate_root,
            files: files
                .into_iter()
                .map(|(path, blob_handle)| RustSourceFile { path, blob_handle })
                .collect(),
            exports: exports
                .iter()
                .map(|s| FacultyExportSpec::bytes(*s))
                .collect(),
            kit: None,
        }
    }

    fn two_file_spec<'a>() -> RustBuildSpec<'a> {
        spec_with(
            "lib.rs",
            vec![
                ("lib.rs", source_handle(LIB_RS)),
                ("ops.rs", source_handle(OPS_RS)),
            ],
            &["erlkonig_faculty_abi_version", "erlkonig_test_mix"],
        )
    }

    fn two_file_sources() -> Vec<(&'static str, String)> {
        vec![("lib.rs", LIB_RS.to_owned()), ("ops.rs", OPS_RS.to_owned())]
    }

    fn toolchain_or_skip(test: &str) -> Option<RustToolchain> {
        match RustToolchain::discover() {
            Ok(tc) => Some(tc),
            Err(e) => {
                println!("SKIP {test}: no rustc found ({e})");
                None
            }
        }
    }

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn put_cap(pile: &mut PileFile, invoke: &[Id]) -> CapabilityHandle {
        let delegate: &[Id] = &[];
        let frag = entity! {
            capability_action*: invoke.iter().copied(),
            capability_delegate_action*: delegate.iter().copied(),
        };
        let set: TribleSet = frag.into();
        let h: Inline<Handle<SimpleArchive>> = pile.put(set).expect("put capability");
        h.transmute()
    }

    #[test]
    fn codegen_flags_constant_matches_rustc_args() {
        let mut all_fixed = Vec::new();
        all_fixed.extend_from_slice(RUSTC_PORTABLE_ARGS);
        all_fixed.extend_from_slice(RUSTC_PLATFORM_ARGS);
        let fixed = all_fixed.join(" ");
        let expected = format!(
            "{fixed} --remap-path-prefix <scratch>={REMAP_TARGET} --out-dir <scratch>/out <scratch>/src/<crate_root>"
        );
        assert_eq!(CODEGEN_FLAGS, expected);
    }

    #[test]
    fn validation_rejects_bad_paths_duplicates_missing_root_and_empty_exports() {
        let ok = spec_with(
            "lib.rs",
            vec![("lib.rs", h(1)), ("ops/mod.rs", h(2))],
            &["f"],
        );
        assert!(validate_build_spec(&ok).is_ok());

        for bad in [
            "../x.rs", "/abs.rs", "a\\b.rs", "x.txt", "./x.rs", "a//b.rs", "a-b.rs", "x\0.rs",
            ".rs", "a/.rs",
        ] {
            let spec = spec_with(bad, vec![(bad, h(1))], &["f"]);
            assert!(
                matches!(
                    build_input_resource("v", "t", &spec),
                    Err(RustFacultyError::InvalidSpec(_))
                ),
                "path {bad:?} must be rejected"
            );
        }

        let dup = spec_with("lib.rs", vec![("lib.rs", h(1)), ("lib.rs", h(2))], &["f"]);
        assert!(matches!(
            validate_build_spec(&dup),
            Err(RustFacultyError::InvalidSpec(_))
        ));

        let missing_root = spec_with("main.rs", vec![("lib.rs", h(1))], &["f"]);
        assert!(matches!(
            validate_build_spec(&missing_root),
            Err(RustFacultyError::InvalidSpec(_))
        ));

        let no_exports = spec_with("lib.rs", vec![("lib.rs", h(1))], &[]);
        assert!(matches!(
            validate_build_spec(&no_exports),
            Err(RustFacultyError::InvalidSpec(_))
        ));

        let bad_sym = spec_with("lib.rs", vec![("lib.rs", h(1))], &["bad;system(0)"]);
        assert!(matches!(
            validate_build_spec(&bad_sym),
            Err(RustFacultyError::InvalidSpec(_))
        ));

        let dup_sym = spec_with("lib.rs", vec![("lib.rs", h(1))], &["f", "f"]);
        assert!(matches!(
            validate_build_spec(&dup_sym),
            Err(RustFacultyError::InvalidSpec(_))
        ));
    }

    #[test]
    fn build_input_resource_binds_every_input() {
        let base_spec = spec_with("lib.rs", vec![("lib.rs", h(1)), ("ops.rs", h(2))], &["f"]);
        let base = build_input_resource("v1", "t1", &base_spec).unwrap();
        assert_eq!(base, build_input_resource("v1", "t1", &base_spec).unwrap());

        assert_ne!(base, build_input_resource("v2", "t1", &base_spec).unwrap());
        assert_ne!(base, build_input_resource("v1", "t2", &base_spec).unwrap());

        let other_handle = spec_with("lib.rs", vec![("lib.rs", h(1)), ("ops.rs", h(3))], &["f"]);
        assert_ne!(
            base,
            build_input_resource("v1", "t1", &other_handle).unwrap()
        );

        let other_path = spec_with("lib.rs", vec![("lib.rs", h(1)), ("opz.rs", h(2))], &["f"]);
        assert_ne!(base, build_input_resource("v1", "t1", &other_path).unwrap());

        let other_root = spec_with("ops.rs", vec![("lib.rs", h(1)), ("ops.rs", h(2))], &["f"]);
        assert_ne!(base, build_input_resource("v1", "t1", &other_root).unwrap());

        let other_export = spec_with("lib.rs", vec![("lib.rs", h(1)), ("ops.rs", h(2))], &["g"]);
        assert_ne!(
            base,
            build_input_resource("v1", "t1", &other_export).unwrap()
        );

        let mut other_kind = base_spec.clone();
        other_kind.exports = vec![FacultyExportSpec::utf8("f")];
        assert_ne!(base, build_input_resource("v1", "t1", &other_kind).unwrap());
    }

    #[test]
    fn compile_two_file_crate_dlopen_and_call() {
        let Some(tc) = toolchain_or_skip("compile_two_file_crate_dlopen_and_call") else {
            return;
        };
        println!("rustc: {}", tc.rustc_bin.display());
        let tmp = tempfile::tempdir().unwrap();
        let spec = two_file_spec();
        let sources = two_file_sources();
        let inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();

        let art1 = compile_verified_sources(&tc, inputs, &spec, &sources, &tmp.path().join("b1"))
            .expect("compile must succeed");
        assert_eq!(art1.build_inputs, inputs);
        assert_eq!(
            art1.artifact_resource,
            artifact_resource(inputs, &art1.bytes)
        );
        assert_eq!(art1.artifact_blake3, *blake3::hash(&art1.bytes).as_bytes());
        if cfg!(target_os = "macos") {
            assert_eq!(&art1.bytes[..4], &[0xcf, 0xfa, 0xed, 0xfe]);
        } else {
            assert_eq!(&art1.bytes[..4], b"\x7fELF");
        }
        println!("artifact size: {} bytes", art1.bytes.len());

        // Stale scratch dirs are refused rather than silently reused.
        assert!(matches!(
            compile_verified_sources(&tc, inputs, &spec, &sources, &tmp.path().join("b1")),
            Err(RustFacultyError::Io(_))
        ));

        let art2 = compile_verified_sources(&tc, inputs, &spec, &sources, &tmp.path().join("b2"))
            .expect("second compile must succeed");
        assert_eq!(art1.build_inputs, art2.build_inputs);
        println!(
            "byte-identical artifacts across two compiles: {}",
            art1.bytes == art2.bytes
        );

        let lib_path = tmp.path().join("b1/out").join(artifact_file_name());
        let c_path = CString::new(lib_path.to_str().unwrap()).unwrap();
        unsafe {
            let handle = libc::dlopen(c_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            assert!(!handle.is_null(), "dlopen failed");
            let sym = libc::dlsym(handle, c"erlkonig_faculty_abi_version".as_ptr());
            assert!(!sym.is_null(), "missing erlkonig_faculty_abi_version");
            let abi: extern "C" fn() -> u32 = std::mem::transmute(sym);
            assert_eq!(abi(), 2);
            let sym = libc::dlsym(handle, c"erlkonig_test_mix".as_ptr());
            assert!(!sym.is_null(), "missing erlkonig_test_mix");
            let mix: extern "C" fn(u32, u32) -> u32 = std::mem::transmute(sym);
            assert_eq!(mix(2, 5), 67);
            // Intentionally not dlclose'd: unloading Rust cdylibs with std
            // thread-local destructors is unsound on some platforms.
        }
    }

    #[test]
    fn compile_type_error_reports_rustc_diagnostics() {
        let Some(tc) = toolchain_or_skip("compile_type_error_reports_rustc_diagnostics") else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let spec = spec_with(
            "lib.rs",
            vec![("lib.rs", source_handle(LIB_RS_TYPE_ERROR))],
            &["erlkonig_faculty_abi_version"],
        );
        let inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();
        let err = compile_verified_sources(
            &tc,
            inputs,
            &spec,
            &[("lib.rs", LIB_RS_TYPE_ERROR.to_owned())],
            tmp.path(),
        )
        .expect_err("type error must fail");
        match err {
            RustFacultyError::RustcFailed { diagnostics } => {
                assert!(diagnostics.contains("error["), "diagnostics: {diagnostics}")
            }
            other => panic!("expected RustcFailed, got {other}"),
        }
    }

    fn compile_single(tc: &RustToolchain, src: &str) -> Result<CompiledArtifact, RustFacultyError> {
        let tmp = tempfile::tempdir().unwrap();
        let spec = spec_with(
            "lib.rs",
            vec![("lib.rs", source_handle(src))],
            &["erlkonig_faculty_abi_version"],
        );
        let inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();
        compile_verified_sources(tc, inputs, &spec, &[("lib.rs", src.to_owned())], tmp.path())
    }

    #[test]
    fn identical_inputs_compile_to_identical_bytes() {
        let Some(tc) = toolchain_or_skip("identical_inputs_compile_to_identical_bytes") else {
            return;
        };
        let spec = two_file_spec();
        let inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let x =
            compile_verified_sources(&tc, inputs, &spec, &two_file_sources(), a.path()).unwrap();
        let y =
            compile_verified_sources(&tc, inputs, &spec, &two_file_sources(), b.path()).unwrap();
        assert_eq!(
            x.artifact_blake3, y.artifact_blake3,
            "two scratch dirs, same inputs"
        );
        assert_eq!(x.artifact_resource, y.artifact_resource);
    }

    #[test]
    fn guest_reading_a_host_file_or_env_is_refused() {
        let Some(tc) = toolchain_or_skip("guest_reading_a_host_file_or_env_is_refused") else {
            return;
        };
        let outside = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(outside.path(), "secret").unwrap();
        let reads_file = format!(
            "const S: &str = include_str!({:?});\n\
             #[no_mangle] pub extern \"C\" fn erlkonig_faculty_abi_version() -> u32 {{ S.len() as u32 }}\n",
            outside.path()
        );
        match compile_single(&tc, &reads_file) {
            Err(RustFacultyError::InvalidSpec(msg)) => assert!(msg.contains("not one of"), "{msg}"),
            other => panic!("expected InvalidSpec for include_str!, got {other:?}"),
        }
        let reads_env = "const S: &str = env!(\"HOME\");\n\
             #[no_mangle] pub extern \"C\" fn erlkonig_faculty_abi_version() -> u32 { S.len() as u32 }\n";
        match compile_single(&tc, reads_env) {
            Err(RustFacultyError::InvalidSpec(msg)) => {
                assert!(msg.contains("environment variable \"HOME\""), "{msg}")
            }
            other => panic!("expected InvalidSpec for env!, got {other:?}"),
        }
    }

    #[test]
    fn compile_verified_sources_rejects_mismatched_source_text() {
        let tc = RustToolchain {
            rustc_bin: PathBuf::from("/nonexistent/rustc"),
            sysroot: PathBuf::from("/nonexistent"),
            version: "fake".into(),
            target_triple: "fake-target".into(),
        };
        let tmp = tempfile::tempdir().unwrap();
        let spec = two_file_spec();
        let inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();
        let tampered = vec![
            ("lib.rs", LIB_RS.to_owned()),
            (
                "ops.rs",
                "pub fn mix(_: u32, _: u32) -> u32 { 0 }".to_owned(),
            ),
        ];
        assert!(matches!(
            compile_verified_sources(&tc, inputs, &spec, &tampered, tmp.path()),
            Err(RustFacultyError::InvalidSpec(_))
        ));
        assert!(!tmp.path().join("src").exists());
    }

    #[test]
    fn compile_authorized_refuses_without_proof_and_builds_with_exact_grant() {
        let tmp = tempfile::tempdir().unwrap();
        let pile_path = tmp.path().join("rust_faculty.pile");
        fs::File::create(&pile_path).unwrap();
        let k_root = key(21);
        let k_builder = key(22);
        let trust = [k_root.verifying_key()];
        let one = NonZeroUsize::new(1).unwrap();

        {
            let mut pile = PileFile::open(&pile_path).unwrap();
            let h_lib: Inline<Handle<UTF8String>> = pile.put(LIB_RS.to_owned()).unwrap();
            let h_ops: Inline<Handle<UTF8String>> = pile.put(OPS_RS.to_owned()).unwrap();
            assert_eq!(h_lib, source_handle(LIB_RS));
            assert_eq!(h_ops, source_handle(OPS_RS));
            pile.flush().unwrap();
            pile.close().unwrap();
        }
        let spec = two_file_spec();

        // Refusal needs no compiler: the quorum check runs before rustc.
        let real_tc = RustToolchain::discover().ok();
        let tc = real_tc.clone().unwrap_or_else(|| RustToolchain {
            rustc_bin: PathBuf::from("/nonexistent/rustc"),
            sysroot: PathBuf::from("/nonexistent"),
            version: "fake".into(),
            target_triple: "fake-target".into(),
        });
        {
            let mut pile = PileFile::open(&pile_path).unwrap();
            pile.refresh().unwrap();
            let reader = pile.snapshot_replayed();
            let denied = tmp.path().join("build_denied");
            let r = compile_authorized(
                &reader,
                &tc,
                &trust,
                k_builder.verifying_key(),
                one,
                &spec,
                &denied,
            );
            assert!(matches!(
                r,
                Err(RustFacultyError::CompileRefused(QuorumOutcome::Unmet))
            ));
            assert!(!denied.exists());
            drop(reader);
            pile.close().unwrap();
        }

        let Some(tc) = real_tc else {
            println!("SKIP granted compile_authorized half: no rustc found");
            return;
        };
        let inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();
        {
            let mut pile = PileFile::open(&pile_path).unwrap();
            let cap = put_cap(&mut pile, &[ACTION_FACULTY_COMPILE]);
            pile.insert_proof(CapabilityProof::new(
                inputs,
                &k_root,
                cap,
                k_builder.verifying_key(),
            ))
            .unwrap();
            pile.flush().unwrap();
            pile.close().unwrap();
        }
        let mut pile = PileFile::open(&pile_path).unwrap();
        pile.refresh().unwrap();
        let reader = pile.snapshot_replayed();
        let art = compile_authorized(
            &reader,
            &tc,
            &trust,
            k_builder.verifying_key(),
            one,
            &spec,
            &tmp.path().join("build_granted"),
        )
        .expect("granted compile must succeed");
        assert_eq!(art.build_inputs, inputs);
        assert_eq!(art.artifact_resource, artifact_resource(inputs, &art.bytes));
        drop(reader);
        pile.close().unwrap();
    }

    fn fake_kit() -> RustDepKit {
        RustDepKit {
            source_digest: [0x55; 32],
            direct: BTreeMap::from([("foo".into(), "libfoo-1.rlib".into())]),
            files: vec![RustKitFile {
                file_name: "libfoo-1.rlib".into(),
                source: RustKitSource::Disk(PathBuf::from("/nonexistent/libfoo-1.rlib")),
                blake3: [7; 32],
            }],
        }
    }

    #[test]
    fn source_bundle_round_trips_and_links_only_the_kit_it_names() {
        let mut spec = spec_with("lib.rs", vec![("ops.rs", h(2)), ("lib.rs", h(1))], &["f"]);
        spec.exports.push(FacultyExportSpec::host_bytes("g"));
        spec.exports.push(FacultyExportSpec::utf8("u"));

        let plain = OwnedRustSourceBundle::from_spec(&spec, None).unwrap();
        let bytes = plain.encode();
        assert_eq!(&bytes[..5], b"ERSB\x01");
        let decoded = OwnedRustSourceBundle::decode(&bytes).unwrap();
        assert_eq!(decoded, plain);
        assert_eq!(decoded.encode(), bytes, "encoding is canonical");
        assert_eq!(
            build_input_resource("v", "t", &decoded.as_spec(None).unwrap()).unwrap(),
            build_input_resource("v", "t", &spec).unwrap(),
            "the decoded bundle rebuilds the same inputs, file order included"
        );

        let kit = fake_kit();
        assert_ne!(kit.source_digest, kit.digest().unwrap());
        let mut kit_spec = spec.clone();
        kit_spec.kit = Some(&kit);
        let with_kit = OwnedRustSourceBundle::from_spec(&kit_spec, Some("guest-kit")).unwrap();
        assert_eq!(
            with_kit.kit,
            Some(RustKitIdentity {
                name: "guest-kit".into(),
                digest: kit.source_digest().unwrap(),
            })
        );
        let decoded = OwnedRustSourceBundle::decode(&with_kit.encode()).unwrap();
        assert_eq!(decoded, with_kit);
        assert_eq!(
            build_input_resource("v", "t", &decoded.as_spec(Some(&kit)).unwrap()).unwrap(),
            build_input_resource("v", "t", &kit_spec).unwrap()
        );

        // Another host's compiled build of the SAME kit (same source_digest,
        // different compiled .rlib bytes/filename) links cleanly and produces
        // a distinct build_input_resource and local_cache_key.
        let mut other_host_kit = fake_kit();
        other_host_kit.files[0].blake3 = [8; 32];
        assert_ne!(other_host_kit.digest().unwrap(), kit.digest().unwrap());
        let linked_other = decoded.as_spec(Some(&other_host_kit)).unwrap();
        assert_ne!(
            build_input_resource("v", "t", &linked_other).unwrap(),
            build_input_resource("v", "t", &kit_spec).unwrap()
        );
        let bundle_digest = *blake3::hash(&with_kit.encode()).as_bytes();
        assert_ne!(
            local_cache_key(bundle_digest, "v", "t", Some(&kit.digest().unwrap())),
            local_cache_key(
                bundle_digest,
                "v",
                "t",
                Some(&other_host_kit.digest().unwrap())
            )
        );
        assert_ne!(
            local_cache_key(bundle_digest, "v", "t", None),
            local_cache_key(bundle_digest, "v", "t", Some(&kit.digest().unwrap()))
        );

        // A kit with a different source_digest is refused by name.
        let mut diff_source_kit = fake_kit();
        diff_source_kit.source_digest = [0x66; 32];
        let err = decoded
            .as_spec(Some(&diff_source_kit))
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"guest-kit\""), "{err}");
        assert!(decoded.as_spec(None).is_err());
        assert!(plain.as_spec(Some(&kit)).is_err());
        assert!(OwnedRustSourceBundle::from_spec(&kit_spec, None).is_err());
        assert!(OwnedRustSourceBundle::from_spec(&spec, Some("guest-kit")).is_err());
    }

    #[test]
    fn source_bundle_decode_rejects_truncation_wrong_magic_and_malformed_fields() {
        let kit = fake_kit();
        let mut spec = spec_with("lib.rs", vec![("lib.rs", h(1))], &["f"]);
        spec.kit = Some(&kit);
        let bytes = OwnedRustSourceBundle::from_spec(&spec, Some("k"))
            .unwrap()
            .encode();
        for len in 0..bytes.len() {
            assert!(
                OwnedRustSourceBundle::decode(&bytes[..len]).is_err(),
                "truncated to {len} bytes must be rejected"
            );
        }

        let mut lean_magic = bytes.clone();
        lean_magic[..5].copy_from_slice(b"ELSB\x01");
        let err = OwnedRustSourceBundle::decode(&lean_magic).unwrap_err();
        assert!(err.to_string().contains("magic"), "{err}");
        let mut next_version = bytes.clone();
        next_version[4] = 2;
        assert!(OwnedRustSourceBundle::decode(&next_version).is_err());

        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(OwnedRustSourceBundle::decode(&trailing).is_err());

        let mut bad_kit_flag = bytes.clone();
        let flag_at = bytes.len() - 32 - 4 - 1 - 1;
        assert_eq!(bad_kit_flag[flag_at], 1);
        bad_kit_flag[flag_at] = 2;
        assert!(OwnedRustSourceBundle::decode(&bad_kit_flag).is_err());

        // Well-formed bytes that describe an invalid spec are rejected too.
        let traversal = OwnedRustSourceBundle {
            crate_root: "../lib.rs".into(),
            files: vec![OwnedRustSourceFile {
                path: "../lib.rs".into(),
                blob_handle: h(1),
            }],
            exports: vec![FacultyExportSpec::bytes("f")],
            kit: None,
        };
        assert!(OwnedRustSourceBundle::decode(&traversal.encode()).is_err());
    }

    #[test]
    fn dep_kit_validation_rejects_bad_filenames_duplicates_and_dangling_direct() {
        let valid_file = RustKitFile {
            file_name: "libfoo-1234.rlib".into(),
            source: RustKitSource::Disk(PathBuf::from("/tmp/libfoo-1234.rlib")),
            blake3: [1; 32],
        };
        let ok = RustDepKit {
            source_digest: [0x11; 32],
            direct: BTreeMap::from([("foo".into(), "libfoo-1234.rlib".into())]),
            files: vec![valid_file.clone()],
        };
        assert!(validate_dep_kit(&ok).is_ok());

        for bad in [
            "",
            "../libfoo.rlib",
            "sub/libfoo.rlib",
            "a\\libfoo.rlib",
            "libfoo.txt",
            "libfoo\0.rlib",
            ".",
            "..",
        ] {
            let kit = RustDepKit {
                source_digest: [0x11; 32],
                direct: BTreeMap::from([("foo".into(), bad.into())]),
                files: vec![RustKitFile {
                    file_name: bad.into(),
                    source: RustKitSource::Disk(PathBuf::from("/tmp/x")),
                    blake3: [1; 32],
                }],
            };
            assert!(
                matches!(
                    validate_dep_kit(&kit),
                    Err(RustFacultyError::InvalidSpec(_))
                ),
                "bad kit filename {bad:?} must be rejected"
            );
        }

        let dup = RustDepKit {
            source_digest: [0x11; 32],
            direct: BTreeMap::from([("foo".into(), "libfoo-1234.rlib".into())]),
            files: vec![valid_file.clone(), valid_file.clone()],
        };
        assert!(matches!(
            validate_dep_kit(&dup),
            Err(RustFacultyError::InvalidSpec(_))
        ));

        let dangling = RustDepKit {
            source_digest: [0x11; 32],
            direct: BTreeMap::from([("foo".into(), "libmissing.rlib".into())]),
            files: vec![valid_file.clone()],
        };
        assert!(matches!(
            validate_dep_kit(&dangling),
            Err(RustFacultyError::InvalidSpec(_))
        ));

        let empty_direct = RustDepKit {
            source_digest: [0x11; 32],
            direct: BTreeMap::new(),
            files: vec![valid_file.clone()],
        };
        assert!(matches!(
            validate_dep_kit(&empty_direct),
            Err(RustFacultyError::InvalidSpec(_))
        ));

        let bad_crate = RustDepKit {
            source_digest: [0x11; 32],
            direct: BTreeMap::from([("bad-crate".into(), "libfoo-1234.rlib".into())]),
            files: vec![valid_file],
        };
        assert!(matches!(
            validate_dep_kit(&bad_crate),
            Err(RustFacultyError::InvalidSpec(_))
        ));
    }

    #[test]
    fn dep_kit_digest_binds_every_direct_and_file_independently_of_order() {
        let f_a = RustKitFile {
            file_name: "liba-1.rlib".into(),
            source: RustKitSource::Disk(PathBuf::from("/host-one/liba-1.rlib")),
            blake3: [10; 32],
        };
        let f_b = RustKitFile {
            file_name: "libb-2.rlib".into(),
            source: RustKitSource::Disk(PathBuf::from("/host-one/libb-2.rlib")),
            blake3: [20; 32],
        };
        let kit1 = RustDepKit {
            source_digest: [0x22; 32],
            direct: BTreeMap::from([("a".into(), "liba-1.rlib".into())]),
            files: vec![f_a.clone(), f_b.clone()],
        };
        // Reversed file order and different host paths must yield the exact same digest.
        let kit1_reordered = RustDepKit {
            source_digest: [0x22; 32],
            direct: BTreeMap::from([("a".into(), "liba-1.rlib".into())]),
            files: vec![
                RustKitFile {
                    source: RustKitSource::Disk(PathBuf::from("/host-two/libb-2.rlib")),
                    ..f_b.clone()
                },
                RustKitFile {
                    source: RustKitSource::Disk(PathBuf::from("/host-two/liba-1.rlib")),
                    ..f_a.clone()
                },
            ],
        };
        assert_eq!(kit1.digest().unwrap(), kit1_reordered.digest().unwrap());

        // Changing a transitive file's hash changes both kit.digest() and build_input_resource.
        let kit_diff_hash = RustDepKit {
            source_digest: [0x22; 32],
            direct: kit1.direct.clone(),
            files: vec![
                f_a.clone(),
                RustKitFile {
                    blake3: [21; 32],
                    ..f_b.clone()
                },
            ],
        };
        assert_ne!(kit1.digest().unwrap(), kit_diff_hash.digest().unwrap());

        // Changing direct bindings changes kit.digest().
        let kit_diff_direct = RustDepKit {
            source_digest: [0x22; 32],
            direct: BTreeMap::from([
                ("a".into(), "liba-1.rlib".into()),
                ("b".into(), "libb-2.rlib".into()),
            ]),
            files: vec![f_a, f_b],
        };
        assert_ne!(kit1.digest().unwrap(), kit_diff_direct.digest().unwrap());

        let mut spec_none = two_file_spec();
        let mut spec_kit1 = two_file_spec();
        spec_kit1.kit = Some(&kit1);
        let mut spec_kit2 = two_file_spec();
        spec_kit2.kit = Some(&kit_diff_hash);
        spec_none.kit = None;
        let r_none = build_input_resource("v1", "t1", &spec_none).unwrap();
        let r_kit1 = build_input_resource("v1", "t1", &spec_kit1).unwrap();
        let r_kit2 = build_input_resource("v1", "t1", &spec_kit2).unwrap();
        assert_ne!(r_none, r_kit1);
        assert_ne!(r_kit1, r_kit2);
    }

    #[test]
    fn dep_kit_from_cargo_json_filters_build_scripts_and_resolves_direct_crates() {
        let tmp = tempfile::tempdir().unwrap();
        let p_host = tmp.path().join("libcc-host.rlib");
        let p_dep = tmp.path().join("libhelper-aaa.rlib");
        let p_macro = tmp.path().join("libmac-bbb.dylib");
        let p_self = tmp.path().join("libguest_pkg.dylib");
        fs::write(&p_host, b"host-build-script-dep").unwrap();
        fs::write(&p_dep, b"target-rlib-bytes").unwrap();
        fs::write(&p_macro, b"proc-macro-bytes").unwrap();
        fs::write(&p_self, b"self-cdylib-bytes").unwrap();

        let json_lines = [
            serde_json::json!({
                "reason": "compiler-artifact",
                "target": {"name": "cc", "kind": ["lib"]},
                "profile": {"opt_level": "0"},
                "filenames": [p_host],
            })
            .to_string(),
            serde_json::json!({
                "reason": "compiler-artifact",
                "target": {"name": "helper-crate", "kind": ["lib"]},
                "profile": {"opt_level": "3"},
                "filenames": [p_dep, tmp.path().join("libhelper-aaa.rmeta")],
            })
            .to_string(),
            serde_json::json!({
                "reason": "compiler-artifact",
                "target": {"name": "mac", "kind": ["proc-macro"]},
                "profile": {"opt_level": "0"},
                "filenames": [p_macro],
            })
            .to_string(),
            serde_json::json!({
                "reason": "compiler-artifact",
                "target": {"name": "guest_pkg", "kind": ["cdylib"]},
                "profile": {"opt_level": "3"},
                "filenames": [p_self],
            })
            .to_string(),
        ]
        .join("\n");

        let kit = RustDepKit::from_cargo_json(&json_lines, "guest-pkg", &["helper-crate"]).unwrap();
        let names: BTreeSet<&str> = kit.files.iter().map(|f| f.file_name.as_str()).collect();
        assert_eq!(
            names,
            BTreeSet::from(["libhelper-aaa.rlib", "libmac-bbb.dylib"])
        );
        assert_eq!(
            kit.direct,
            BTreeMap::from([("helper_crate".into(), "libhelper-aaa.rlib".into())])
        );
        let helper = kit
            .files
            .iter()
            .find(|f| f.file_name == "libhelper-aaa.rlib")
            .unwrap();
        assert_eq!(
            helper.blake3,
            *blake3::hash(b"target-rlib-bytes").as_bytes()
        );
    }

    #[test]
    fn compile_with_dep_kit_is_deterministic_refuses_tampered_kit_and_rebinds_capability() {
        let Some(tc) = toolchain_or_skip("compile_with_dep_kit") else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        // Build a tiny standalone rlib dependency directly with rustc (no Cargo).
        let dep_src = tmp.path().join("kit_math.rs");
        let dep_out = tmp.path().join("kit_out");
        fs::create_dir(&dep_out).unwrap();
        fs::write(
            &dep_src,
            "pub fn scale(x: u32) -> u32 { x.wrapping_mul(7).wrapping_add(3) }\n",
        )
        .unwrap();
        let built = Command::new(&tc.rustc_bin)
            .args([
                "--edition",
                "2021",
                "--crate-type",
                "rlib",
                "--crate-name",
                "kit_math",
                "-C",
                "opt-level=2",
                "-C",
                "metadata=kit-v1",
                "--out-dir",
            ])
            .arg(&dep_out)
            .arg(&dep_src)
            .output()
            .unwrap();
        assert!(
            built.status.success(),
            "rlib build failed: {}",
            String::from_utf8_lossy(&built.stderr)
        );
        let rlib_path = dep_out.join("libkit_math.rlib");
        let rlib_bytes = fs::read(&rlib_path).unwrap();
        let rlib_hash = *blake3::hash(&rlib_bytes).as_bytes();

        let kit = RustDepKit {
            source_digest: [0x33; 32],
            direct: BTreeMap::from([("kit_math".into(), "libkit_math.rlib".into())]),
            files: vec![RustKitFile {
                file_name: "libkit_math.rlib".into(),
                source: RustKitSource::Disk(rlib_path.clone()),
                blake3: rlib_hash,
            }],
        };

        let guest_src = r#"#[no_mangle]
pub extern "C" fn erlkonig_faculty_abi_version() -> u32 { 2 }
#[no_mangle]
pub extern "C" fn erlkonig_kit_scale(x: u32) -> u32 { kit_math::scale(x) }
"#;
        let spec = RustBuildSpec {
            crate_root: "lib.rs",
            files: vec![RustSourceFile {
                path: "lib.rs",
                blob_handle: source_handle(guest_src),
            }],
            exports: vec![
                FacultyExportSpec::bytes("erlkonig_faculty_abi_version"),
                FacultyExportSpec::bytes("erlkonig_kit_scale"),
            ],
            kit: Some(&kit),
        };
        let inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();

        // 1. Two independent scratch builds produce byte-identical artifacts and call through the kit.
        let sources = vec![("lib.rs", guest_src.to_owned())];
        let a1 = compile_verified_sources(&tc, inputs, &spec, &sources, &tmp.path().join("run1"))
            .expect("kit compile 1");
        let a2 = compile_verified_sources(&tc, inputs, &spec, &sources, &tmp.path().join("run2"))
            .expect("kit compile 2");
        assert_eq!(
            a1.bytes, a2.bytes,
            "kit-backed builds must be byte-identical"
        );

        let lib_path = tmp.path().join("run1/out").join(artifact_file_name());
        let c_path = CString::new(lib_path.to_str().unwrap()).unwrap();
        unsafe {
            let handle = libc::dlopen(c_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            assert!(!handle.is_null(), "dlopen failed");
            let sym = libc::dlsym(handle, c"erlkonig_kit_scale".as_ptr());
            assert!(!sym.is_null(), "missing erlkonig_kit_scale");
            let scale: extern "C" fn(u32) -> u32 = std::mem::transmute(sym);
            assert_eq!(scale(6), 45);
        }

        // 2. Flipping 1 byte of the kit file on disk is refused BEFORE rustc runs.
        let mut tampered = rlib_bytes.clone();
        tampered[0] ^= 0xff;
        fs::write(&rlib_path, &tampered).unwrap();
        let err = compile_verified_sources(
            &tc,
            inputs,
            &spec,
            &sources,
            &tmp.path().join("run_tampered"),
        )
        .expect_err("tampered kit file must be refused");
        assert!(
            matches!(err, RustFacultyError::KitDigestMismatch { ref file_name } if file_name == "libkit_math.rlib"),
            "expected KitDigestMismatch, got {err}"
        );
        assert!(
            !tmp.path()
                .join("run_tampered/out")
                .join(artifact_file_name())
                .exists(),
            "rustc must not run after kit mismatch"
        );

        // 3. A compile grant issued for kit v1 does not authorize a spec with a modified kit digest.
        let pile_path = tmp.path().join("kit_cap.pile");
        fs::File::create(&pile_path).unwrap();
        let k_root = key(31);
        let k_builder = key(32);
        {
            let mut pile = PileFile::open(&pile_path).unwrap();
            let _: Inline<Handle<UTF8String>> = pile.put(guest_src.to_owned()).unwrap();
            let cap = put_cap(&mut pile, &[ACTION_FACULTY_COMPILE]);
            pile.insert_proof(CapabilityProof::new(
                inputs,
                &k_root,
                cap,
                k_builder.verifying_key(),
            ))
            .unwrap();
            pile.flush().unwrap();
            pile.close().unwrap();
        }
        let kit_v2 = RustDepKit {
            source_digest: [0x33; 32],
            direct: kit.direct.clone(),
            files: vec![RustKitFile {
                file_name: "libkit_math.rlib".into(),
                source: RustKitSource::Disk(rlib_path),
                blake3: *blake3::hash(&tampered).as_bytes(),
            }],
        };
        let spec_v2 = RustBuildSpec {
            kit: Some(&kit_v2),
            ..spec
        };
        let mut pile = PileFile::open(&pile_path).unwrap();
        pile.refresh().unwrap();
        let reader = pile.snapshot_replayed();
        let denied = compile_authorized(
            &reader,
            &tc,
            &[k_root.verifying_key()],
            k_builder.verifying_key(),
            NonZeroUsize::new(1).unwrap(),
            &spec_v2,
            &tmp.path().join("run_v2_denied"),
        );
        assert!(matches!(
            denied,
            Err(RustFacultyError::CompileRefused(QuorumOutcome::Unmet))
        ));
        drop(reader);
        pile.close().unwrap();
    }

    #[test]
    fn dep_kit_source_digest_is_path_independent_and_sensitive_to_sources_and_config() {
        let write_workspace = |root: &Path,
                               ws_profile: &str,
                               guest_dep_line: &str,
                               guest_src: &str,
                               helper_src: &str,
                               cargo_cfg: Option<&str>| {
            fs::create_dir_all(root.join("helper/src")).unwrap();
            fs::create_dir_all(root.join("guest/src")).unwrap();
            fs::write(
                root.join("Cargo.toml"),
                format!(
                    "[workspace]\nresolver = \"2\"\nmembers = [\"helper\", \"guest\"]\n\n{ws_profile}\n"
                ),
            )
            .unwrap();
            fs::write(
                root.join("helper/Cargo.toml"),
                "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\nextra = []\n",
            )
            .unwrap();
            fs::write(root.join("helper/src/lib.rs"), helper_src).unwrap();
            fs::write(
                root.join("guest/Cargo.toml"),
                format!(
                    "[package]\nname = \"guest\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n\n[dependencies]\n{guest_dep_line}\n"
                ),
            )
            .unwrap();
            fs::write(root.join("guest/src/lib.rs"), guest_src).unwrap();
            if let Some(cfg) = cargo_cfg {
                fs::create_dir_all(root.join(".cargo")).unwrap();
                fs::write(root.join(".cargo/config.toml"), cfg).unwrap();
            }
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let lock = Command::new(cargo)
                .args(["generate-lockfile", "--offline"])
                .current_dir(root)
                .output()
                .unwrap();
            assert!(
                lock.status.success(),
                "generate-lockfile failed: {}",
                String::from_utf8_lossy(&lock.stderr)
            );
        };

        let tmp = tempfile::tempdir().unwrap();
        let base_profile = "[profile.release]\npanic = \"unwind\"\ncodegen-units = 1";
        let base_dep = "helper = { path = \"../helper\" }";
        let base_guest = "pub fn entry() -> u32 { helper::value() }\n";
        let base_helper = "pub fn value() -> u32 { 41 }\n";

        let ws_a = tmp.path().join("host-alpha/kit-ws");
        let ws_b = tmp.path().join("host-beta/nested/kit-ws");
        write_workspace(&ws_a, base_profile, base_dep, base_guest, base_helper, None);
        write_workspace(&ws_b, base_profile, base_dep, base_guest, base_helper, None);
        // Dotfiles inside src/ (like macOS .DS_Store) must not diverge across hosts.
        fs::write(ws_a.join("helper/src/.DS_Store"), b"finder-junk").unwrap();

        let kit_a =
            RustDepKit::from_cargo_build(&ws_a, "guest", &["helper"], &tmp.path().join("target-a"))
                .unwrap();
        let kit_b =
            RustDepKit::from_cargo_build(&ws_b, "guest", &["helper"], &tmp.path().join("target-b"))
                .unwrap();
        assert_eq!(
            kit_a.source_digest, kit_b.source_digest,
            "identical kit built at different host paths must share source_digest"
        );
        assert_ne!(
            kit_a.source_digest,
            kit_a.digest().unwrap(),
            "source_digest must be distinct from compiled artifact digest"
        );

        // Editing ONLY the excluded guest's src/lib.rs keeps the kit's source_digest unchanged.
        fs::write(
            ws_b.join("guest/src/lib.rs"),
            "pub fn entry() -> u32 { helper::value() + 1 }\n",
        )
        .unwrap();
        let kit_guest_edit =
            RustDepKit::from_cargo_build(&ws_b, "guest", &["helper"], &tmp.path().join("target-b"))
                .unwrap();
        assert_eq!(kit_a.source_digest, kit_guest_edit.source_digest);

        // Editing a path dependency source changes source_digest.
        let ws_src = tmp.path().join("changed-src/kit-ws");
        write_workspace(
            &ws_src,
            base_profile,
            base_dep,
            base_guest,
            "pub fn value() -> u32 { 42 }\n",
            None,
        );
        let kit_src = RustDepKit::from_cargo_build(
            &ws_src,
            "guest",
            &["helper"],
            &tmp.path().join("target-src"),
        )
        .unwrap();
        assert_ne!(kit_a.source_digest, kit_src.source_digest);

        // Enabling a Cargo feature on a dependency changes source_digest.
        let ws_feat = tmp.path().join("changed-feat/kit-ws");
        write_workspace(
            &ws_feat,
            base_profile,
            "helper = { path = \"../helper\", features = [\"extra\"] }",
            base_guest,
            base_helper,
            None,
        );
        let kit_feat = RustDepKit::from_cargo_build(
            &ws_feat,
            "guest",
            &["helper"],
            &tmp.path().join("target-feat"),
        )
        .unwrap();
        assert_ne!(kit_a.source_digest, kit_feat.source_digest);

        // Changing [profile.release] changes source_digest.
        let ws_prof = tmp.path().join("changed-prof/kit-ws");
        write_workspace(
            &ws_prof,
            "[profile.release]\nopt-level = 2\npanic = \"unwind\"\ncodegen-units = 1",
            base_dep,
            base_guest,
            base_helper,
            None,
        );
        let kit_prof = RustDepKit::from_cargo_build(
            &ws_prof,
            "guest",
            &["helper"],
            &tmp.path().join("target-prof"),
        )
        .unwrap();
        assert_ne!(kit_a.source_digest, kit_prof.source_digest);

        // Adding a workspace .cargo/config.toml changes source_digest.
        let ws_cfg = tmp.path().join("changed-cfg/kit-ws");
        write_workspace(
            &ws_cfg,
            base_profile,
            base_dep,
            base_guest,
            base_helper,
            Some("[build]\njobs = 2\n"),
        );
        let kit_cfg = RustDepKit::from_cargo_build(
            &ws_cfg,
            "guest",
            &["helper"],
            &tmp.path().join("target-cfg"),
        )
        .unwrap();
        assert_ne!(kit_a.source_digest, kit_cfg.source_digest);

        // Ambient `[build]` and `[target.'cfg(all())']` rustflags in a parent
        // `.cargo/config.toml` are neutralized by `CARGO_ENCODED_RUSTFLAGS=""`.
        let ambient_parent = tmp.path().join("ambient-parent");
        fs::create_dir_all(ambient_parent.join(".cargo")).unwrap();
        fs::write(
            ambient_parent.join(".cargo/config.toml"),
            "[build]\nrustflags = [\"--cfg\", \"ambient_probe\"]\n\n[target.'cfg(all())']\nrustflags = [\"--cfg\", \"ambient_target_probe\"]\n",
        )
        .unwrap();
        let ws_ambient = ambient_parent.join("kit-ws");
        let probe_helper = concat!(
            "#[cfg(any(ambient_probe, ambient_target_probe))]\n",
            "compile_error!(\"ambient rustflags leaked into kit build\");\n",
            "pub fn value() -> u32 { 41 }\n",
        );
        write_workspace(
            &ws_ambient,
            base_profile,
            base_dep,
            base_guest,
            probe_helper,
            None,
        );
        // Positive control: raw Cargo without `CARGO_ENCODED_RUSTFLAGS=""` picks up
        // the parent config and trips `compile_error!`.
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let raw_fail = Command::new(&cargo)
            .args(["build", "--release", "--locked", "-p", "guest"])
            .arg("--target-dir")
            .arg(tmp.path().join("target-ambient-raw"))
            .current_dir(&ws_ambient)
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .output()
            .unwrap();
        assert!(
            !raw_fail.status.success(),
            "positive control must trip parent ambient rustflags"
        );
        assert!(
            String::from_utf8_lossy(&raw_fail.stderr)
                .contains("ambient rustflags leaked into kit build"),
            "{}",
            String::from_utf8_lossy(&raw_fail.stderr)
        );
        // `from_cargo_build` neutralizes both `[build]` and `[target.'cfg(all())']` rustflags.
        let kit_ambient = RustDepKit::from_cargo_build(
            &ws_ambient,
            "guest",
            &["helper"],
            &tmp.path().join("target-ambient-clean"),
        )
        .expect("from_cargo_build must neutralize parent ambient rustflags");
        let ws_clean_probe = tmp.path().join("clean-probe/kit-ws");
        write_workspace(
            &ws_clean_probe,
            base_profile,
            base_dep,
            base_guest,
            probe_helper,
            None,
        );
        let kit_clean_probe = RustDepKit::from_cargo_build(
            &ws_clean_probe,
            "guest",
            &["helper"],
            &tmp.path().join("target-clean-probe"),
        )
        .unwrap();
        assert_eq!(kit_ambient.source_digest, kit_clean_probe.source_digest);
    }

    #[test]
    fn dep_kit_save_and_load_round_trip_verifies_target_digests_and_rejects_tampering() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src-artifacts");
        fs::create_dir_all(&src_dir).unwrap();
        let rlib_path = src_dir.join("libhelper-abc.rlib");
        fs::write(&rlib_path, b"synthetic-rlib-bytes").unwrap();
        let blake3 = *blake3::hash(b"synthetic-rlib-bytes").as_bytes();
        let kit = RustDepKit {
            source_digest: [0x42; 32],
            direct: BTreeMap::from([("helper".to_owned(), "libhelper-abc.rlib".to_owned())]),
            files: vec![RustKitFile {
                file_name: "libhelper-abc.rlib".to_owned(),
                source: RustKitSource::Disk(rlib_path),
                blake3,
            }],
        };

        let kits_root = tmp.path().join("rust-kits");
        let kit_dir = kits_root.join("sample-kit");
        kit.save_to_dir(&kit_dir, "sample-kit", crate::HOST_TARGET)
            .unwrap();

        // Clean round-trip via load_rust_dep_kits_dir preserves both digests.
        let loaded = load_rust_dep_kits_dir(&kits_root).unwrap();
        assert_eq!(loaded.len(), 1);
        let reloaded = loaded.get("sample-kit").expect("sample-kit loaded");
        assert_eq!(reloaded.source_digest, [0x42; 32]);
        assert_eq!(reloaded.digest().unwrap(), kit.digest().unwrap());
        assert_eq!(
            reloaded.files[0].disk_path(),
            Some(kit_dir.join("libhelper-abc.rlib").as_path())
        );

        // Wrong target triple is refused naming both triples.
        let wrong_target_dir = tmp.path().join("wrong-target");
        kit.save_to_dir(
            &wrong_target_dir,
            "sample-kit",
            "riscv64gc-unknown-linux-musl",
        )
        .unwrap();
        let err = RustDepKit::load_from_dir(&wrong_target_dir).unwrap_err();
        assert!(
            err.to_string().contains("riscv64gc-unknown-linux-musl"),
            "{err}"
        );
        assert!(err.to_string().contains(crate::HOST_TARGET), "{err}");

        // Tampered artifact byte is refused with KitDigestMismatch.
        let tampered_dir = tmp.path().join("tampered-bytes");
        kit.save_to_dir(&tampered_dir, "sample-kit", crate::HOST_TARGET)
            .unwrap();
        fs::write(tampered_dir.join("libhelper-abc.rlib"), b"tampered-bytes").unwrap();
        let err = RustDepKit::load_from_dir(&tampered_dir).unwrap_err();
        assert!(
            matches!(err, RustFacultyError::KitDigestMismatch { .. }),
            "{err}"
        );

        // Symlinked artifact is refused (cannot escape kit dir).
        #[cfg(unix)]
        {
            let symlink_dir = tmp.path().join("symlink-kit");
            kit.save_to_dir(&symlink_dir, "sample-kit", crate::HOST_TARGET)
                .unwrap();
            let outside = tmp.path().join("outside.rlib");
            fs::write(&outside, b"synthetic-rlib-bytes").unwrap();
            fs::remove_file(symlink_dir.join("libhelper-abc.rlib")).unwrap();
            std::os::unix::fs::symlink(&outside, symlink_dir.join("libhelper-abc.rlib")).unwrap();
            let err = RustDepKit::load_from_dir(&symlink_dir).unwrap_err();
            assert!(err.to_string().contains("not a symlink"), "{err}");
        }

        // Subdirectory name mismatch with manifest name is refused.
        let mismatch_root = tmp.path().join("mismatch-root");
        kit.save_to_dir(
            &mismatch_root.join("other-name"),
            "sample-kit",
            crate::HOST_TARGET,
        )
        .unwrap();
        let err = load_rust_dep_kits_dir(&mismatch_root).unwrap_err();
        assert!(err.to_string().contains("contains manifest for"), "{err}");

        // Bundled discovery finds both Linux `<exe_dir>/rust-kits` and macOS
        // `<exe_dir>/../Resources/rust-kits`.
        let linux_dir = tmp.path().join("linux-stage");
        fs::create_dir_all(linux_dir.join("rust-kits")).unwrap();
        assert_eq!(
            discover_bundled_rust_kits_dir_from(&linux_dir.join("erlkonig")),
            Some(linux_dir.join("rust-kits"))
        );

        let mac_app = tmp.path().join("Erlkonig.app/Contents");
        fs::create_dir_all(mac_app.join("MacOS")).unwrap();
        fs::create_dir_all(mac_app.join("Resources/rust-kits")).unwrap();
        assert_eq!(
            discover_bundled_rust_kits_dir_from(&mac_app.join("MacOS/erlkonig")),
            Some(mac_app.join("Resources/rust-kits"))
        );

        // Linux FHS user install (~/.local/bin/erlkonig) and AppImage
        // (AppDir/usr/bin/erlkonig) resolve ../lib/erlkonig/rust-kits.
        let linux_fhs = tmp.path().join("linux-fhs/usr");
        fs::create_dir_all(linux_fhs.join("bin")).unwrap();
        fs::create_dir_all(linux_fhs.join("lib/erlkonig/rust-kits")).unwrap();
        assert_eq!(
            discover_bundled_rust_kits_dir_from(&linux_fhs.join("bin/erlkonig")),
            Some(linux_fhs.join("lib/erlkonig/rust-kits"))
        );
        // Adjacent <exe_dir>/rust-kits takes precedence over ../lib/erlkonig/rust-kits.
        fs::create_dir_all(linux_fhs.join("bin/rust-kits")).unwrap();
        assert_eq!(
            discover_bundled_rust_kits_dir_from(&linux_fhs.join("bin/erlkonig")),
            Some(linux_fhs.join("bin/rust-kits"))
        );

        assert_eq!(
            discover_bundled_rust_kits_dir_from(&tmp.path().join("no-kits/bin/erlkonig")),
            None
        );

        // Strict inventory checks: empty kits root, extra files, dotfiles, stray
        // root files, and symlinked root directories are all refused loudly.
        let empty_root = tmp.path().join("empty-root");
        fs::create_dir_all(&empty_root).unwrap();
        let err = verify_rust_dep_kits_dir(&empty_root).unwrap_err();
        assert!(err.to_string().contains("contains no kits"), "{err}");

        let extra_file_root = tmp.path().join("extra-file-root");
        kit.save_to_dir(
            &extra_file_root.join("sample-kit"),
            "sample-kit",
            crate::HOST_TARGET,
        )
        .unwrap();
        fs::write(extra_file_root.join("sample-kit/stray.txt"), b"stray").unwrap();
        let err = verify_rust_dep_kits_dir(&extra_file_root).unwrap_err();
        assert!(err.to_string().contains("unexpected extra file"), "{err}");
        fs::remove_file(extra_file_root.join("sample-kit/stray.txt")).unwrap();
        fs::write(extra_file_root.join("sample-kit/.hidden"), b"dot").unwrap();
        let err = verify_rust_dep_kits_dir(&extra_file_root).unwrap_err();
        assert!(err.to_string().contains("unexpected extra file"), "{err}");
        fs::remove_file(extra_file_root.join("sample-kit/.hidden")).unwrap();
        fs::write(extra_file_root.join(".DS_Store"), b"junk").unwrap();
        let err = verify_rust_dep_kits_dir(&extra_file_root).unwrap_err();
        assert!(
            err.to_string().contains("unexpected non-directory entry"),
            "{err}"
        );
        fs::remove_file(extra_file_root.join(".DS_Store")).unwrap();
        assert_eq!(verify_rust_dep_kits_dir(&extra_file_root).unwrap().len(), 1);

        #[cfg(unix)]
        {
            let symlink_root = tmp.path().join("symlink-root");
            std::os::unix::fs::symlink(&extra_file_root, &symlink_root).unwrap();
            let err = verify_rust_dep_kits_dir(&symlink_root).unwrap_err();
            assert!(
                err.to_string().contains("must be a real directory"),
                "{err}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_rust_kit_sign_refreshes_dylib_digests_keeps_source_digest_and_compiles_proc_macro_guest()
     {
        let tc = RustToolchain::discover_for_host().expect("Rust toolchain for host");
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let guests_dir = manifest_dir.join("../../guests");
        let kit_target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
            .map_or_else(|| guests_dir.join("target"), PathBuf::from)
            .join("macos-sign-kit");

        let tmp = tempfile::tempdir().unwrap();
        let unsigned_root = tmp.path().join("unsigned-kits");
        let signed_root = tmp.path().join("signed-kits");

        let unsigned_kit = stage_rust_guest_kit(&guests_dir, &kit_target, &unsigned_root)
            .expect("stage unsigned default guest kit");
        let pre_source = unsigned_kit.source_digest().unwrap();
        let pre_digest = unsigned_kit.digest().unwrap();

        // Sign every proc-macro .dylib with ad-hoc + hardened runtime into a fresh dir.
        let signed_map = sign_rust_dep_kits_dir(&unsigned_root, &signed_root, "-", true, false)
            .expect("sign rust kit into fresh destination");
        let (signed_kit, signed_dylibs) = signed_map
            .get(DEFAULT_RUST_GUEST_KIT_NAME)
            .expect("default kit present after signing");
        assert!(
            *signed_dylibs >= 1,
            "expected at least one proc-macro .dylib to be signed"
        );
        assert_eq!(
            signed_kit.source_digest().unwrap(),
            pre_source,
            "signing must preserve target-independent source_digest"
        );
        assert_ne!(
            signed_kit.digest().unwrap(),
            pre_digest,
            "signing .dylibs must refresh compiled kit digest"
        );

        // Every staged .dylib passes `codesign --verify --strict`.
        let mut first_dylib = None;
        for kf in &signed_kit.files {
            if kf.file_name.ends_with(".dylib") {
                let dylib_path = kf.disk_path().expect("signed kit dylib is disk-backed");
                if first_dylib.is_none() {
                    first_dylib = Some(dylib_path.to_path_buf());
                }
                let status = Command::new("/usr/bin/codesign")
                    .args(["--verify", "--strict"])
                    .arg(dylib_path)
                    .status()
                    .unwrap();
                assert!(
                    status.success(),
                    "codesign --verify failed for {:?}",
                    dylib_path
                );
            }
        }
        let first_dylib = first_dylib.expect("signed kit has at least one .dylib");

        // Real `rustc` compile check: compile a guest invoking `triblespace`
        // proc-macros (`id_hex!`, `entity!`, `find!`, `pattern!`) against the
        // signed kit, proving macOS `rustc` loads the signed proc-macro .dylibs.
        let guest_src = r#"
use triblespace::core::metadata;
use triblespace::macros::{entity, find, id_hex, pattern};
use triblespace::prelude::{ExclusiveId, Fragment, Id};

erlkonig_guest::export_faculty! {
    "erlkonig_signed_macro_probe" => probe,
}

fn probe(_host: &erlkonig_guest::Host) -> Result<String, String> {
    let tag: Id = id_hex!("11111111111111111111111111111111");
    let ent: Id = id_hex!("22222222222222222222222222222222");
    let frag: Fragment = entity! { ExclusiveId::force_ref(&ent) @ metadata::tag: &tag };
    let count = find!(x: Id, pattern!(frag.facts(), [{ ?x @ metadata::tag: tag }])).count();
    Ok(format!("macro-ok:{count}"))
}
"#
        .to_owned();
        let h_src =
            Inline::<Handle<UTF8String>>::new(*blake3::hash(guest_src.as_bytes()).as_bytes());
        let spec = RustBuildSpec {
            crate_root: "lib.rs",
            files: vec![RustSourceFile {
                path: "lib.rs",
                blob_handle: h_src,
            }],
            exports: vec![FacultyExportSpec::host_bytes("erlkonig_signed_macro_probe")],
            kit: Some(signed_kit),
        };
        let inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();
        let compile_dir = tempfile::tempdir().unwrap();
        let compiled = compile_verified_sources(
            &tc,
            inputs,
            &spec,
            &[("lib.rs", guest_src)],
            compile_dir.path(),
        )
        .expect("compile proc-macro guest against signed macOS RustDepKit");
        let loaded = crate::faculty_artifact::LoadedFaculty::load_verified_bytes(
            inputs,
            compiled.artifact_resource,
            &compiled.bytes,
        )
        .unwrap();
        let out = loaded
            .call_host("erlkonig_signed_macro_probe", &[], |_, _| {
                Err("unused".into())
            })
            .unwrap();
        assert_eq!(out, b"macro-ok:1");

        // Negative control: re-signing one .dylib after `rust-kit sign` (without
        // refreshing `kit.json`) must fail `verify_rust_dep_kits_dir` with
        // `KitDigestMismatch`.
        let status = Command::new("/usr/bin/codesign")
            .args([
                "--force",
                "--sign",
                "-",
                "--timestamp=none",
                "--identifier",
                "ai.erlkonig.test.post-sign-tamper",
            ])
            .arg(&first_dylib)
            .status()
            .unwrap();
        assert!(status.success());
        let err = verify_rust_dep_kits_dir(&signed_root).unwrap_err();
        assert!(
            matches!(err, RustFacultyError::KitDigestMismatch { .. }),
            "expected KitDigestMismatch after post-sign dylib mutation, got: {err}"
        );
    }

    #[test]
    fn check_dep_info_canonicalizes_relative_deps_and_rejects_escapes_and_undeclared_files() {
        let base = tempfile::tempdir().unwrap();
        let scratch_raw = base.path().join("scratch with space");
        fs::create_dir_all(&scratch_raw).unwrap();
        let scratch = fs::canonicalize(&scratch_raw).unwrap();
        let src_dir = scratch.join("src");
        let deps_dir = scratch.join("deps");
        fs::create_dir_all(src_dir.join("erlkonig_app/guests/voice/src")).unwrap();
        fs::create_dir_all(src_dir.join("faculties/src/schemas")).unwrap();
        fs::create_dir_all(&deps_dir).unwrap();

        let root_file = src_dir.join("erlkonig_app/guests/voice/src/lib.rs");
        let schema_file = src_dir.join("faculties/src/schemas/voice.rs");
        let undeclared_sibling = src_dir.join("faculties/src/schemas/undeclared.rs");
        let kit_file = deps_dir.join("liberlkonig_guest.rlib");
        let outside_file = base.path().join("outside.rs");
        fs::write(&root_file, "// root").unwrap();
        fs::write(&schema_file, "// schema").unwrap();
        fs::write(&undeclared_sibling, "// undeclared").unwrap();
        fs::write(&kit_file, b"rlib").unwrap();
        fs::write(&outside_file, "// outside").unwrap();

        let spec = RustBuildSpec {
            crate_root: "erlkonig_app/guests/voice/src/lib.rs",
            files: vec![
                RustSourceFile {
                    path: "erlkonig_app/guests/voice/src/lib.rs",
                    blob_handle: h(1),
                },
                RustSourceFile {
                    path: "faculties/src/schemas/voice.rs",
                    blob_handle: h(2),
                },
            ],
            exports: vec![FacultyExportSpec::host_bytes("erlkonig_probe")],
            kit: None,
        };
        let staged_kit_paths = HashSet::from([kit_file.clone()]);
        let esc = |p: &Path| p.to_str().unwrap().replace(' ', "\\ ");

        // 1. Accepts exact staged paths, un-normalized `../../../../` within
        //    declared `src_dir`, scratch-relative paths, and declared kit files
        //    inside a spaced scratch directory.
        let unnormalized_schema = src_dir
            .join("erlkonig_app/guests/voice/src")
            .join("../../../../faculties/src/schemas/voice.rs");
        let ok_dep = format!(
            "out/liberlkonig_faculty.so: {} {} {} src/faculties/src/schemas/voice.rs\n",
            esc(&root_file),
            esc(&unnormalized_schema),
            esc(&kit_file),
        );
        check_dep_info(&ok_dep, &scratch, &src_dir, &spec, &staged_kit_paths)
            .expect("declared parent-relative, scratch-relative, and kit deps must pass");

        // 2. Rejects an existing undeclared regular sibling inside `src/` (exact
        //    membership, never a prefix check).
        let undeclared_dep = format!("out/lib: {}\n", esc(&undeclared_sibling));
        assert!(matches!(
            check_dep_info(
                &undeclared_dep,
                &scratch,
                &src_dir,
                &spec,
                &staged_kit_paths
            ),
            Err(RustFacultyError::InvalidSpec(_))
        ));

        // 3. Rejects a missing/nonexistent dep path (fail closed).
        let missing_dep = format!(
            "out/lib: {}\n",
            esc(&src_dir.join("faculties/src/schemas/does_not_exist.rs"))
        );
        assert!(matches!(
            check_dep_info(&missing_dep, &scratch, &src_dir, &spec, &staged_kit_paths),
            Err(RustFacultyError::InvalidSpec(_))
        ));

        // 4. Rejects `# env-dep:` lookups.
        assert!(matches!(
            check_dep_info(
                "# env-dep:SECRET_TOKEN=1\n",
                &scratch,
                &src_dir,
                &spec,
                &staged_kit_paths
            ),
            Err(RustFacultyError::InvalidSpec(_))
        ));

        // 5. Rejects an outside symlink inside `src/` AND a declared leaf
        //    replaced by a symlink pointing to an outside fixture (proving
        //    `allowed` stays fixed as staged rather than re-canonicalized).
        #[cfg(unix)]
        {
            let link_in_src = src_dir.join("faculties/src/schemas/link_outside.rs");
            std::os::unix::fs::symlink(&outside_file, &link_in_src).unwrap();
            let link_dep = format!("out/lib: {}\n", esc(&link_in_src));
            assert!(matches!(
                check_dep_info(&link_dep, &scratch, &src_dir, &spec, &staged_kit_paths),
                Err(RustFacultyError::InvalidSpec(_))
            ));

            fs::remove_file(&schema_file).unwrap();
            std::os::unix::fs::symlink(&outside_file, &schema_file).unwrap();
            let replaced_leaf_dep = format!("out/lib: {}\n", esc(&schema_file));
            assert!(matches!(
                check_dep_info(
                    &replaced_leaf_dep,
                    &scratch,
                    &src_dir,
                    &spec,
                    &staged_kit_paths
                ),
                Err(RustFacultyError::InvalidSpec(_))
            ));
        }
    }

    #[test]
    fn compile_verbatim_guest_with_parent_relative_path_and_spaced_scratch() {
        let Some(tc) = toolchain_or_skip("compile_verbatim_guest_with_parent_relative_path") else {
            return;
        };
        let guests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
        let schemas_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../faculties/src/schemas");
        let target_dir = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
            .map_or_else(|| guests_dir.join("target"), PathBuf::from)
            .join("depinfo-verbatim-kit");
        let kit = RustDepKit::from_cargo_build(
            &guests_dir,
            DEFAULT_RUST_GUEST_PACKAGE,
            DEFAULT_RUST_GUEST_DIRECT_CRATES,
            &target_dir,
        )
        .expect("build default erlkonig-guest RustDepKit");

        // Verbatim unmodified `guests/voice/src/lib.rs` (keeping its real
        // `#[path = "../../../../faculties/src/schemas/voice.rs"]` line!) plus
        // `faculties/src/schemas/voice.rs` inside a spaced scratch directory.
        let lib_src = fs::read_to_string(guests_dir.join("voice/src/lib.rs")).unwrap();
        assert!(
            lib_src.contains(r#"#[path = "../../../../faculties/src/schemas/voice.rs"]"#),
            "expected verbatim parent-relative #[path] in guests/voice/src/lib.rs"
        );
        let voice_schema_src = fs::read_to_string(schemas_dir.join("voice.rs")).unwrap();

        let relations_src = fs::read_to_string(schemas_dir.join("relations.rs")).unwrap();
        let spec = RustBuildSpec {
            crate_root: "erlkonig_app/guests/voice/src/lib.rs",
            files: vec![
                RustSourceFile {
                    path: "erlkonig_app/guests/voice/src/lib.rs",
                    blob_handle: source_handle(&lib_src),
                },
                RustSourceFile {
                    path: "faculties/src/schemas/voice.rs",
                    blob_handle: source_handle(&voice_schema_src),
                },
                RustSourceFile {
                    path: "faculties/src/schemas/relations.rs",
                    blob_handle: source_handle(&relations_src),
                },
            ],
            exports: vec![
                FacultyExportSpec::host_bytes("erlkonig_voice_route"),
                FacultyExportSpec::host_bytes("erlkonig_voice_route_set"),
            ],
            kit: Some(&kit),
        };
        let inputs = build_input_resource(&tc.version, &tc.target_triple, &spec).unwrap();
        let parent = tempfile::tempdir().unwrap();
        let spaced_scratch = parent.path().join("scratch with space");
        let compiled = compile_verified_sources(
            &tc,
            inputs,
            &spec,
            &[
                ("erlkonig_app/guests/voice/src/lib.rs", lib_src),
                ("faculties/src/schemas/voice.rs", voice_schema_src),
                ("faculties/src/schemas/relations.rs", relations_src),
            ],
            &spaced_scratch,
        )
        .expect("compile verbatim guests/voice via parent-relative #[path] in spaced scratch");
        let loaded = crate::faculty_artifact::LoadedFaculty::load_verified_bytes(
            inputs,
            compiled.artifact_resource,
            &compiled.bytes,
        )
        .unwrap();
        assert_eq!(
            loaded.export_kind("erlkonig_voice_route"),
            Some(crate::faculty_artifact::FacultyExportKind::HostBytes)
        );
        assert_eq!(
            loaded.export_kind("erlkonig_voice_route_set"),
            Some(crate::faculty_artifact::FacultyExportKind::HostBytes)
        );

        // Negative control: a nested crate attempting `#[path = "../../../../../../outside.rs"]`
        // to read a real file outside `<scratch>/src/` must be refused by `check_dep_info`.
        let outside_parent = tempfile::tempdir().unwrap();
        let nested_scratch = outside_parent.path().join("nested scratch");
        fs::create_dir_all(&nested_scratch).unwrap();
        let outside_rs = outside_parent.path().join("outside.rs");
        fs::write(&outside_rs, "pub const SECRET: u32 = 7;\n").unwrap();
        let escape_src = concat!(
            "#[path = \"../../../../../../outside.rs\"]\n",
            "mod outside;\n",
            "#[no_mangle] pub extern \"C\" fn erlkonig_faculty_abi_version() -> u32 { outside::SECRET }\n",
        )
        .to_owned();
        let escape_spec = RustBuildSpec {
            crate_root: "erlkonig_app/guests/voice/src/lib.rs",
            files: vec![RustSourceFile {
                path: "erlkonig_app/guests/voice/src/lib.rs",
                blob_handle: source_handle(&escape_src),
            }],
            exports: vec![FacultyExportSpec::host_bytes(
                "erlkonig_faculty_abi_version",
            )],
            kit: None,
        };
        let escape_inputs =
            build_input_resource(&tc.version, &tc.target_triple, &escape_spec).unwrap();
        let err = compile_verified_sources(
            &tc,
            escape_inputs,
            &escape_spec,
            &[("erlkonig_app/guests/voice/src/lib.rs", escape_src)],
            &nested_scratch,
        )
        .unwrap_err();
        assert!(
            matches!(err, RustFacultyError::InvalidSpec(ref msg) if msg.contains("not one of")),
            "expected InvalidSpec refusing outside #[path], got: {err:?}"
        );
    }
}
