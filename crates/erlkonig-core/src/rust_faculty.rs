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
//! itself bound into the build-input digest, no `--extern`, no `-L`, and with
//! `RUSTFLAGS` / `CARGO_ENCODED_RUSTFLAGS` / `RUSTC_WRAPPER` cleared.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::Command;

use ed25519_dalek::VerifyingKey;
use triblespace::core::blob::IntoBlob;
use triblespace::core::capability::{CapabilityResource, QuorumOutcome};
use triblespace::core::repo::CapabilityProofRead;
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::{BlobStoreGet, Inline, View};

use crate::lean_faculty::{
    ACTION_FACULTY_COMPILE, CompiledLeanArtifact, LeanExportKind, LeanExportSpec, LeanFacultyError,
    artifact_resource, decide_capability_quorum,
};

const BUILD_INPUT_DOMAIN: &[u8] = b"rust-faculty-build-inputs-v1\0";

/// Rust edition every guest faculty is compiled with.
pub const RUST_FACULTY_EDITION: &str = "2021";

/// Crate name of every guest faculty (output `liberlkonig_faculty.{dylib,so}`).
pub const RUST_FACULTY_CRATE_NAME: &str = "erlkonig_faculty";

/// Prefix that `<scratch>` is remapped to in any path embedded in the artifact.
const REMAP_TARGET: &str = "/erlkonig-faculty";

/// Fixed (scratch-independent) rustc arguments, in order.
const RUSTC_FIXED_ARGS: &[&str] = &[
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
    // macOS ld writes the output path into the install name (and from there
    // into the UUID and ad-hoc signature); a fixed name makes identical build
    // inputs give identical bytes.
    #[cfg(target_os = "macos")]
    "-C",
    #[cfg(target_os = "macos")]
    "link-arg=-Wl,-install_name,@rpath/liberlkonig_faculty.dylib",
];

/// Canonical description of the exact rustc command line. Hashed into every
/// build-input digest, so any flag change rebinds (and re-requires
/// authorization for) every build. Must stay in sync with
/// [`RUSTC_FIXED_ARGS`] and [`compile_verified_sources`] (checked by a test).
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

/// Errors produced while discovering rustc, verifying capabilities, or
/// compiling a Rust guest faculty.
#[derive(Debug)]
pub enum RustFacultyError {
    ToolchainUnavailable(String),
    InvalidSpec(String),
    CapabilityRead(String),
    CompileRefused(QuorumOutcome),
    SourceRead { path: String, detail: String },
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

/// Canonical specification of a Rust guest faculty build from content-addressed
/// source blobs. `crate_root` must be one of `files`.
#[derive(Debug, Clone)]
pub struct RustBuildSpec<'a> {
    pub crate_root: &'a str,
    pub files: Vec<RustSourceFile<'a>>,
    pub exports: Vec<LeanExportSpec>,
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

fn export_kind_tag(kind: LeanExportKind) -> &'static [u8] {
    match kind {
        LeanExportKind::Utf8 => b"utf8",
        LeanExportKind::Bytes => b"bytes",
        LeanExportKind::HostBytes => b"host_bytes",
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
) -> Result<CompiledLeanArtifact, RustFacultyError>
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
        LeanFacultyError::CapabilityRead(msg) => RustFacultyError::CapabilityRead(msg),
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
) -> Result<CompiledLeanArtifact, RustFacultyError> {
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

    let out = Command::new(&toolchain.rustc_bin)
        .current_dir(&scratch)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTC_WRAPPER")
        .args(RUSTC_FIXED_ARGS)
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
    // env! / option_env! lookup; anything outside the spec is refused.
    let dep_info = fs::read_to_string(out_dir.join(format!("{RUST_FACULTY_CRATE_NAME}.d")))?;
    check_dep_info(&dep_info, &src_dir, spec)?;

    let bytes = fs::read(out_dir.join(artifact_file_name()))?;
    let artifact_blake3 = *blake3::hash(&bytes).as_bytes();
    Ok(CompiledLeanArtifact {
        build_inputs,
        artifact_resource: artifact_resource(build_inputs, &bytes),
        artifact_blake3,
        bytes,
    })
}

/// Refuse a build whose dep-info names a file outside the spec or an
/// environment lookup, because neither is bound into `build_inputs`.
fn check_dep_info(
    dep_info: &str,
    src_dir: &Path,
    spec: &RustBuildSpec<'_>,
) -> Result<(), RustFacultyError> {
    let allowed: std::collections::HashSet<PathBuf> =
        spec.files.iter().map(|f| src_dir.join(f.path)).collect();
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
            if !allowed.contains(Path::new(&p)) {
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
            exports: exports.iter().map(|s| LeanExportSpec::bytes(*s)).collect(),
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
        let fixed = RUSTC_FIXED_ARGS.join(" ");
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
        other_kind.exports = vec![LeanExportSpec::utf8("f")];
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

    fn compile_single(
        tc: &RustToolchain,
        src: &str,
    ) -> Result<CompiledLeanArtifact, RustFacultyError> {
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
}
