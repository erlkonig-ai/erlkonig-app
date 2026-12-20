//! Cross-platform (macOS `.dylib` and Linux `.so`) Lean 4 faculty compiler and
//! content-addressed, capability-gated, immutable artifact loader (Goal `b246c8b1`).
//!
//! # Architecture
//!
//! The Erlkönig host binary deliberately has **zero** compile-time or link-time
//! dependency on `libleanshared` or `<lean/lean.h>`. Instead, when an authorized
//! build compiles a Lean 4 module graph into a shared library, it compiles a
//! small version-matched C ABI trampoline (`erlkonig_lean_abi.c`) directly into
//! the `.dylib`/`.so` against that toolchain's own `<lean/lean.h>` and links
//! `-lleanshared` with an rpath to that toolchain's `lib/lean`.
//!
//! Every compiled faculty artifact therefore exposes the same plain C ABI:
//! - `erlkonig_faculty_abi_version() -> u32` (`1`)
//! - `erlkonig_faculty_init(init_runtime: i32) -> i32`
//! - `erlkonig_faculty_thread_init()` / `erlkonig_faculty_thread_finalize()`
//! - `erlkonig_faculty_call_utf8(name, in_ptr, in_len, out_ptr, out_len) -> i32`
//! - `erlkonig_faculty_call_bytes(name, in_ptr, in_len, out_ptr, out_len) -> i32`
//! - `erlkonig_faculty_free(ptr)`
//!
//! At load time, `LoadedLeanFaculty` verifies the exact `CapabilityResource`
//! bound to both the canonical build inputs and the artifact bytes, stages the
//! bytes into a kernel-enforced immutable artifact (`memfd_create` +
//! `F_SEAL_WRITE` on Linux; private `0700` dir + `O_EXCL` + `0500` +
//! `UF_IMMUTABLE` on macOS APFS), re-verifies the digest through the sealed file
//! descriptor, and loads it with `dlopen(RTLD_NOW | RTLD_LOCAL)` so multiple
//! revisions of the same Lean module can coexist safely during live hot-swap.

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::num::NonZeroUsize;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ed25519_dalek::VerifyingKey;
use triblespace::core::capability::{
    CapabilityProof, CapabilityRequest, CapabilityResource, QuorumOutcome, capability_quorum_decide,
};
use triblespace::core::repo::CapabilityProofRead;
use triblespace::macros::id_hex;
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::{BlobStoreGet, Id, Inline, View};

/// Capability action authorizing compilation of exact Lean source inputs.
/// Minted with `trible genid` on 2026-12-17: `56A68D72D9BDAFC75C16EC1BF6E29146`.
pub const ACTION_FACULTY_COMPILE: Id = id_hex!("56A68D72D9BDAFC75C16EC1BF6E29146");

/// Capability action authorizing loading an exact compiled faculty artifact.
/// Minted with `trible genid` on 2026-12-17: `2948C2F3DC9A820EFF29094D0EB79F4D`.
pub const ACTION_FACULTY_LOAD: Id = id_hex!("2948C2F3DC9A820EFF29094D0EB79F4D");

/// Current ABI version exported by newly compiled faculties (`erlkonig_faculty_abi_version`).
///
/// - Version `1`: pure `utf8` / `bytes` exports.
/// - Version `2`: adds zero-JSON host-callback `erlkonig_faculty_call_host` +
///   `erlkonig_host_op` for native Lean `Constraint`/leaf/blob/write invocations.
pub const LEAN_FACULTY_ABI_VERSION: u32 = 2;

const BUILD_INPUT_DOMAIN: &[u8] = b"lean-faculty-build-inputs-v3\0";
const ARTIFACT_DOMAIN: &[u8] = b"lean-faculty-artifact-v1\0";
const SOURCE_BUNDLE_MAGIC: &[u8; 5] = b"ELSB\x01";
const LOCAL_CACHE_KEY_DOMAIN: &[u8] = b"erlkonig-lean-local-cache-v1\0";

/// Lets a test watch the host operations a guest asks for on this thread, and
/// refuse one.
#[cfg(test)]
pub(crate) mod host_op_probe {
    use std::cell::RefCell;

    type Probe = Box<dyn FnMut(u32) -> Result<(), String>>;
    thread_local! {
        static PROBE: RefCell<Option<Probe>> = const { RefCell::new(None) };
    }

    pub(super) fn before(op: u32) -> Result<(), String> {
        PROBE.with_borrow_mut(|probe| probe.as_mut().map_or(Ok(()), |probe| probe(op)))
    }

    pub(crate) fn during<T>(
        probe: impl FnMut(u32) -> Result<(), String> + 'static,
        body: impl FnOnce() -> T,
    ) -> T {
        PROBE.set(Some(Box::new(probe)));
        let result = body();
        PROBE.set(None);
        result
    }
}

type AbiVersionFn = unsafe extern "C" fn() -> u32;
type InitFn = unsafe extern "C" fn(c_int) -> c_int;
type ThreadVoidFn = unsafe extern "C" fn();
type CallFn =
    unsafe extern "C" fn(*const c_char, *const u8, usize, *mut *mut u8, *mut usize) -> c_int;
type HostOpCb =
    unsafe extern "C" fn(*mut c_void, u32, *const u8, usize, *mut *mut u8, *mut usize) -> c_int;
type HostFreeCb = unsafe extern "C" fn(*mut u8);
type CallHostFn = unsafe extern "C" fn(
    *const c_char,
    HostOpCb,
    HostFreeCb,
    *mut c_void,
    *const u8,
    usize,
    *mut *mut u8,
    *mut usize,
) -> c_int;
type ExportKindFn = unsafe extern "C" fn(*const c_char) -> c_int;
type FreeFn = unsafe extern "C" fn(*mut u8);

static RUNTIME_INIT_LOCK: Mutex<bool> = Mutex::new(false);
#[cfg(target_os = "macos")]
static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static PINNED_LINUX_MEMFDS: Mutex<Vec<File>> = Mutex::new(Vec::new());

struct LeanThreadGuard {
    finalize: Option<ThreadVoidFn>,
}

impl Drop for LeanThreadGuard {
    fn drop(&mut self) {
        if let Some(finalize) = self.finalize.take() {
            unsafe { finalize() };
        }
    }
}

thread_local! {
    static LEAN_THREAD_GUARD: RefCell<Option<LeanThreadGuard>> = const { RefCell::new(None) };
}

/// Whether the current OS thread has run a Lean guest's
/// `erlkonig_faculty_thread_init` (i.e. `lean_initialize_thread`).
#[cfg(test)]
pub(crate) fn lean_thread_initialized_on_current_thread() -> bool {
    LEAN_THREAD_GUARD.with(|slot| slot.borrow().is_some())
}

/// Must only be called with the thread hooks of a [`FacultyGuestRuntime::Lean`]
/// guest: the guard is shared by every Lean guest on this thread (they all
/// share one `libleanshared`), so a native guest's hooks must never fill it.
fn ensure_lean_thread(init: ThreadVoidFn, finalize: ThreadVoidFn) {
    LEAN_THREAD_GUARD.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.is_none() {
            unsafe { init() };
            *guard = Some(LeanThreadGuard {
                finalize: Some(finalize),
            });
        }
    });
}

/// Runtime a loaded faculty image runs on, decided from the image itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FacultyGuestRuntime {
    /// Links `libleanshared`: shares the process-global Lean runtime, needs
    /// `lean_initialize()` exactly once per process and
    /// `lean_initialize_thread()` on every calling thread.
    Lean,
    /// Any other image exporting the faculty ABI (e.g. a Rust `cdylib`). Owns
    /// its runtime state; never touches the shared Lean runtime init.
    Native,
}

/// A guest is Lean iff `lean_initialize` resolves through its own `dlopen`
/// handle. Handle-scoped `dlsym` searches only the image and its dependency
/// tree, so this is true exactly when the image links `libleanshared` (every
/// artifact from `compile_verified_sources` does, via `-lleanshared`), even if
/// another guest already brought `libleanshared` into the process.
fn guest_runtime_of(handle: *mut c_void) -> FacultyGuestRuntime {
    let ptr = unsafe { libc::dlsym(handle, c"lean_initialize".as_ptr()) };
    if ptr.is_null() {
        FacultyGuestRuntime::Native
    } else {
        FacultyGuestRuntime::Lean
    }
}

/// Errors produced while discovering Lean, verifying capabilities, compiling,
/// staging, loading, or invoking a Lean faculty artifact.
#[derive(Debug)]
pub enum LeanFacultyError {
    ToolchainUnavailable(String),
    InvalidSpec(String),
    CapabilityRead(String),
    CompileRefused(QuorumOutcome),
    LoadRefused(QuorumOutcome),
    SourceRead {
        module: String,
        detail: String,
    },
    LeanCompileFailed {
        module: String,
        diagnostics: String,
    },
    CcLinkFailed(String),
    ArtifactMismatch {
        expected: CapabilityResource,
        actual: CapabilityResource,
    },
    ImmutableStageFailed(String),
    DlopenFailed(String),
    MissingSymbol(&'static str),
    AbiVersionMismatch {
        expected: u32,
        actual: u32,
    },
    ModuleInitFailed(i32),
    InvalidExportName(String),
    UnknownExport(String),
    InvokeFailed {
        symbol: String,
        code: i32,
    },
    HostError {
        symbol: String,
        message: String,
    },
    InvalidUtf8Output(std::string::FromUtf8Error),
    JsonCodec(serde_json::Error),
    Io(std::io::Error),
}

impl fmt::Display for LeanFacultyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ToolchainUnavailable(msg) => write!(f, "lean toolchain unavailable: {msg}"),
            Self::InvalidSpec(msg) => write!(f, "invalid lean faculty spec: {msg}"),
            Self::CapabilityRead(msg) => write!(f, "capability proof read failed: {msg}"),
            Self::CompileRefused(outcome) => write!(f, "COMPILE_REFUSED({outcome:?})"),
            Self::LoadRefused(outcome) => write!(f, "LOAD_REFUSED({outcome:?})"),
            Self::SourceRead { module, detail } => {
                write!(
                    f,
                    "failed to read source blob for module {module}: {detail}"
                )
            }
            Self::LeanCompileFailed {
                module,
                diagnostics,
            } => write!(f, "LEAN_PROOF_REJECTED({module}): {diagnostics}"),
            Self::CcLinkFailed(stderr) => write!(f, "CC_LINK_FAILED: {stderr}"),
            Self::ArtifactMismatch { expected, actual } => write!(
                f,
                "artifact resource mismatch: expected {}, got {}",
                hex::encode(expected.as_bytes()),
                hex::encode(actual.as_bytes())
            ),
            Self::ImmutableStageFailed(msg) => {
                write!(f, "immutable artifact staging failed: {msg}")
            }
            Self::DlopenFailed(msg) => write!(f, "dlopen failed: {msg}"),
            Self::MissingSymbol(sym) => write!(f, "missing required ABI symbol: {sym}"),
            Self::AbiVersionMismatch { expected, actual } => {
                write!(
                    f,
                    "faculty ABI version mismatch: expected {expected}, got {actual}"
                )
            }
            Self::ModuleInitFailed(code) => write!(f, "lean module initialization failed ({code})"),
            Self::InvalidExportName(name) => write!(f, "invalid export name: {name}"),
            Self::UnknownExport(name) => write!(f, "unknown exported faculty symbol: {name}"),
            Self::InvokeFailed { symbol, code } => {
                write!(f, "lean export {symbol} invocation failed (code {code})")
            }
            Self::HostError { symbol, message } => {
                write!(f, "lean host export {symbol} error: {message}")
            }
            Self::InvalidUtf8Output(err) => {
                write!(f, "lean utf8 export returned invalid UTF-8: {err}")
            }
            Self::JsonCodec(err) => write!(f, "lean JSON codec error: {err}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
        }
    }
}

impl std::error::Error for LeanFacultyError {}

impl From<std::io::Error> for LeanFacultyError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// Calling convention of a Lean `@[export <symbol>]` entrypoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LeanExportKind {
    /// `def f (input : String) : String`
    Utf8,
    /// `def f (input : ByteArray) : ByteArray`
    Bytes,
    /// `def f (input : ByteArray) : IO ByteArray` (with zero-JSON host callback vtable)
    HostBytes,
}

impl LeanExportKind {
    fn tag(self) -> &'static [u8] {
        match self {
            Self::Utf8 => b"utf8",
            Self::Bytes => b"bytes",
            Self::HostBytes => b"host_bytes",
        }
    }
}

/// One exported symbol included in the compiled faculty's static dispatch table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeanExportSpec {
    pub symbol: String,
    pub kind: LeanExportKind,
}

impl LeanExportSpec {
    pub fn utf8(symbol: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            kind: LeanExportKind::Utf8,
        }
    }

    pub fn bytes(symbol: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            kind: LeanExportKind::Bytes,
        }
    }

    pub fn host_bytes(symbol: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            kind: LeanExportKind::HostBytes,
        }
    }
}

/// One Lean source module stored in a pile as a `UTF8String` blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeanModuleSource<'a> {
    pub module_name: &'a str,
    pub blob_handle: Inline<Handle<UTF8String>>,
}

/// Canonical specification of a Lean faculty build from content-addressed source blobs.
///
/// `modules` must be ordered topologically (dependencies before dependents),
/// and `entry_module` must appear in `modules`.
#[derive(Debug, Clone)]
pub struct LeanBuildSpec<'a> {
    pub entry_module: &'a str,
    pub modules: Vec<LeanModuleSource<'a>>,
    pub exports: Vec<LeanExportSpec>,
}

/// Owned entry in a canonical, platform-independent [`OwnedLeanSourceBundle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedLeanModuleSource {
    pub module_name: String,
    pub blob_handle: Inline<Handle<UTF8String>>,
}

/// Platform-independent multi-module Lean source bundle replicated in the pile.
///
/// Encodes topological module order, content-addressed `UTF8String` blob
/// handles for every module, and the exact export table in a canonical
/// zero-JSON binary format (`ELSB\x01`), so any host (macOS or Linux) can
/// verify `blake3(bundle_bytes)` and compile locally for its own toolchain
/// and target triple.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedLeanSourceBundle {
    pub entry_module: String,
    pub modules: Vec<OwnedLeanModuleSource>,
    pub exports: Vec<LeanExportSpec>,
}

impl OwnedLeanSourceBundle {
    pub fn from_spec(spec: &LeanBuildSpec<'_>) -> Result<Self, LeanFacultyError> {
        validate_build_spec(spec)?;
        Ok(Self {
            entry_module: spec.entry_module.to_owned(),
            modules: spec
                .modules
                .iter()
                .map(|m| OwnedLeanModuleSource {
                    module_name: m.module_name.to_owned(),
                    blob_handle: m.blob_handle,
                })
                .collect(),
            exports: spec.exports.clone(),
        })
    }

    pub fn as_spec(&self) -> LeanBuildSpec<'_> {
        LeanBuildSpec {
            entry_module: self.entry_module.as_str(),
            modules: self
                .modules
                .iter()
                .map(|m| LeanModuleSource {
                    module_name: m.module_name.as_str(),
                    blob_handle: m.blob_handle,
                })
                .collect(),
            exports: self.exports.clone(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        fn push_str(out: &mut Vec<u8>, s: &str) {
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        let mut out = Vec::new();
        out.extend_from_slice(SOURCE_BUNDLE_MAGIC);
        push_str(&mut out, &self.entry_module);
        out.extend_from_slice(&(self.modules.len() as u32).to_le_bytes());
        for m in &self.modules {
            push_str(&mut out, &m.module_name);
            out.extend_from_slice(&m.blob_handle.raw);
        }
        out.extend_from_slice(&(self.exports.len() as u32).to_le_bytes());
        for e in &self.exports {
            push_str(&mut out, &e.symbol);
            let kind_byte: u8 = match e.kind {
                LeanExportKind::Utf8 => 1,
                LeanExportKind::Bytes => 2,
                LeanExportKind::HostBytes => 3,
            };
            out.push(kind_byte);
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, LeanFacultyError> {
        let mut pos = 0usize;
        let read_exact = |pos: &mut usize, n: usize| -> Result<&[u8], LeanFacultyError> {
            let end = pos
                .checked_add(n)
                .ok_or_else(|| LeanFacultyError::InvalidSpec("source bundle overflow".into()))?;
            if end > bytes.len() {
                return Err(LeanFacultyError::InvalidSpec(
                    "truncated Lean source bundle".into(),
                ));
            }
            let slice = &bytes[*pos..end];
            *pos = end;
            Ok(slice)
        };
        let read_u32 = |pos: &mut usize| -> Result<u32, LeanFacultyError> {
            let raw = read_exact(pos, 4)?;
            Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
        };
        let read_str = |pos: &mut usize| -> Result<String, LeanFacultyError> {
            let len = read_u32(pos)? as usize;
            let raw = read_exact(pos, len)?;
            std::str::from_utf8(raw)
                .map(str::to_owned)
                .map_err(|_| LeanFacultyError::InvalidSpec("invalid UTF-8 in source bundle".into()))
        };

        let magic = read_exact(&mut pos, SOURCE_BUNDLE_MAGIC.len())?;
        if magic != SOURCE_BUNDLE_MAGIC {
            return Err(LeanFacultyError::InvalidSpec(
                "invalid Lean source bundle magic or version".into(),
            ));
        }
        let entry_module = read_str(&mut pos)?;
        let mod_count = read_u32(&mut pos)? as usize;
        if mod_count == 0 || mod_count > 1024 {
            return Err(LeanFacultyError::InvalidSpec(format!(
                "invalid Lean source bundle module count {mod_count}"
            )));
        }
        let mut modules = Vec::with_capacity(mod_count);
        for _ in 0..mod_count {
            let module_name = read_str(&mut pos)?;
            let raw_handle = read_exact(&mut pos, 32)?;
            let mut arr = [0u8; 32];
            arr.copy_from_slice(raw_handle);
            modules.push(OwnedLeanModuleSource {
                module_name,
                blob_handle: Inline::new(arr),
            });
        }
        let exp_count = read_u32(&mut pos)? as usize;
        if exp_count == 0 || exp_count > 1024 {
            return Err(LeanFacultyError::InvalidSpec(format!(
                "invalid Lean source bundle export count {exp_count}"
            )));
        }
        let mut exports = Vec::with_capacity(exp_count);
        for _ in 0..exp_count {
            let symbol = read_str(&mut pos)?;
            let kind_byte = read_exact(&mut pos, 1)?[0];
            let kind = match kind_byte {
                1 => LeanExportKind::Utf8,
                2 => LeanExportKind::Bytes,
                3 => LeanExportKind::HostBytes,
                other => {
                    return Err(LeanFacultyError::InvalidSpec(format!(
                        "unknown Lean source bundle export kind tag {other}"
                    )));
                }
            };
            exports.push(LeanExportSpec { symbol, kind });
        }
        if pos != bytes.len() {
            return Err(LeanFacultyError::InvalidSpec(
                "trailing bytes after Lean source bundle".into(),
            ));
        }
        let bundle = Self {
            entry_module,
            modules,
            exports,
        };
        validate_build_spec(&bundle.as_spec())?;
        Ok(bundle)
    }
}

/// Platform-independent BLAKE3 digest of a canonical [`OwnedLeanSourceBundle`],
/// identical to its TribleSpace `RawBytes` blob handle.
pub fn source_bundle_digest(bundle_bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bundle_bytes).as_bytes()
}

/// Host-local cache key binding a canonical source bundle digest to this host's
/// exact Lean toolchain version and target triple.
pub fn local_cache_key(
    source_bundle_digest: [u8; 32],
    toolchain_version: &str,
    target_triple: &str,
) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(LOCAL_CACHE_KEY_DOMAIN);
    hasher.update(&source_bundle_digest);
    hasher.update(&(toolchain_version.len() as u64).to_le_bytes());
    hasher.update(toolchain_version.as_bytes());
    hasher.update(&(target_triple.len() as u64).to_le_bytes());
    hasher.update(target_triple.as_bytes());
    *hasher.finalize().as_bytes()
}

/// Discovered host Lean 4 toolchain used to typecheck, prove, and compile faculties.
#[derive(Debug, Clone)]
pub struct LeanToolchain {
    pub lean_bin: PathBuf,
    pub prefix: PathBuf,
    pub version: String,
    pub target_triple: String,
}

impl LeanToolchain {
    /// Discover a Lean 4 toolchain from `LEAN_BIN`, `PATH`, or `$HOME/.elan/bin/lean`.
    pub fn discover() -> Result<Self, LeanFacultyError> {
        let mut candidates = Vec::new();
        if let Ok(explicit) = std::env::var("LEAN_BIN") {
            if !explicit.trim().is_empty() {
                candidates.push(PathBuf::from(explicit));
            }
        }
        candidates.push(PathBuf::from("lean"));
        if let Ok(home) = std::env::var("HOME") {
            candidates.push(PathBuf::from(home).join(".elan/bin/lean"));
        }

        let mut last_err = String::from("no lean executable found");
        for bin in candidates {
            match Self::from_lean_bin(bin) {
                Ok(tc) => return Ok(tc),
                Err(err) => last_err = err.to_string(),
            }
        }
        Err(LeanFacultyError::ToolchainUnavailable(last_err))
    }

    pub fn from_lean_bin(lean_bin: PathBuf) -> Result<Self, LeanFacultyError> {
        let prefix_out = Command::new(&lean_bin)
            .arg("--print-prefix")
            .output()
            .map_err(|e| {
                LeanFacultyError::ToolchainUnavailable(format!(
                    "failed to run {}: {e}",
                    lean_bin.display()
                ))
            })?;
        if !prefix_out.status.success() {
            return Err(LeanFacultyError::ToolchainUnavailable(format!(
                "{} --print-prefix exited {}: {}",
                lean_bin.display(),
                prefix_out.status,
                String::from_utf8_lossy(&prefix_out.stderr).trim()
            )));
        }
        let version_out = Command::new(&lean_bin)
            .arg("--version")
            .output()
            .map_err(|e| {
                LeanFacultyError::ToolchainUnavailable(format!(
                    "failed to run {} --version: {e}",
                    lean_bin.display()
                ))
            })?;
        if !version_out.status.success() {
            return Err(LeanFacultyError::ToolchainUnavailable(format!(
                "{} --version exited {}: {}",
                lean_bin.display(),
                version_out.status,
                String::from_utf8_lossy(&version_out.stderr).trim()
            )));
        }

        let prefix = PathBuf::from(String::from_utf8_lossy(&prefix_out.stdout).trim());
        let version = String::from_utf8_lossy(&version_out.stdout)
            .trim()
            .to_owned();
        let target_triple = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
        Ok(Self {
            lean_bin,
            prefix,
            version,
            target_triple,
        })
    }
}

/// Output of an authorized Lean compilation, ready to be persisted as a blob in a pile.
#[derive(Debug, Clone)]
pub struct CompiledLeanArtifact {
    pub build_inputs: CapabilityResource,
    pub artifact_resource: CapabilityResource,
    pub artifact_blake3: [u8; 32],
    pub bytes: Vec<u8>,
}

fn validate_module_name(name: &str) -> Result<(), LeanFacultyError> {
    if name.is_empty() {
        return Err(LeanFacultyError::InvalidSpec(
            "empty Lean module name".into(),
        ));
    }
    for segment in name.split('.') {
        let mut chars = segment.chars();
        let Some(first) = chars.next() else {
            return Err(LeanFacultyError::InvalidSpec(format!(
                "invalid Lean module name '{name}': empty segment"
            )));
        };
        if !(first.is_ascii_alphabetic() || first == '_')
            || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(LeanFacultyError::InvalidSpec(format!(
                "invalid Lean module name '{name}': segment '{segment}' must be ASCII identifier"
            )));
        }
    }
    Ok(())
}

fn validate_c_identifier(sym: &str) -> Result<(), LeanFacultyError> {
    let mut chars = sym.chars();
    let Some(first) = chars.next() else {
        return Err(LeanFacultyError::InvalidSpec("empty export symbol".into()));
    };
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(LeanFacultyError::InvalidSpec(format!(
            "invalid C export symbol '{sym}'"
        )));
    }
    Ok(())
}

fn validate_build_spec(spec: &LeanBuildSpec<'_>) -> Result<(), LeanFacultyError> {
    validate_module_name(spec.entry_module)?;
    if spec.modules.is_empty() {
        return Err(LeanFacultyError::InvalidSpec(
            "build spec must contain at least one module".into(),
        ));
    }
    let mut seen_mods = std::collections::BTreeSet::new();
    for m in &spec.modules {
        validate_module_name(m.module_name)?;
        if !seen_mods.insert(m.module_name) {
            return Err(LeanFacultyError::InvalidSpec(format!(
                "duplicate module '{}' in build spec",
                m.module_name
            )));
        }
    }
    if !seen_mods.contains(spec.entry_module) {
        return Err(LeanFacultyError::InvalidSpec(format!(
            "entry module '{}' not listed in build spec modules",
            spec.entry_module
        )));
    }
    if spec.exports.is_empty() {
        return Err(LeanFacultyError::InvalidSpec(
            "build spec must declare at least one export".into(),
        ));
    }
    let mut seen_exports = std::collections::BTreeSet::new();
    for e in &spec.exports {
        validate_c_identifier(&e.symbol)?;
        if !seen_exports.insert(e.symbol.as_str()) {
            return Err(LeanFacultyError::InvalidSpec(format!(
                "duplicate export symbol '{}'",
                e.symbol
            )));
        }
    }
    Ok(())
}

/// Compute the content-addressed `CapabilityResource` binding the exact Lean
/// toolchain, host target, entry module, every module's source blob handle,
/// and every declared export.
pub fn build_input_resource(
    toolchain_version: &str,
    target_triple: &str,
    spec: &LeanBuildSpec<'_>,
) -> Result<CapabilityResource, LeanFacultyError> {
    validate_build_spec(spec)?;
    let mut h = blake3::Hasher::new();
    h.update(BUILD_INPUT_DOMAIN);
    h.update(toolchain_version.as_bytes());
    h.update(b"\0");
    h.update(target_triple.as_bytes());
    h.update(b"\0");
    h.update(spec.entry_module.as_bytes());
    h.update(b"\0");
    for m in &spec.modules {
        h.update(b"M\0");
        h.update(m.module_name.as_bytes());
        h.update(b"\0");
        h.update(&m.blob_handle.raw);
    }
    for e in &spec.exports {
        h.update(b"E\0");
        h.update(e.symbol.as_bytes());
        h.update(b"\0");
        h.update(e.kind.tag());
        h.update(b"\0");
    }
    Ok(CapabilityResource::new(*h.finalize().as_bytes()))
}

/// Compute the content-addressed `CapabilityResource` binding the exact build
/// inputs and the exact compiled shared-library bytes.
pub fn artifact_resource(
    build_inputs: CapabilityResource,
    artifact_bytes: &[u8],
) -> CapabilityResource {
    let mut h = blake3::Hasher::new();
    h.update(ARTIFACT_DOMAIN);
    h.update(build_inputs.as_bytes());
    h.update(blake3::hash(artifact_bytes).as_bytes());
    CapabilityResource::new(*h.finalize().as_bytes())
}

/// Evaluate a capability quorum against any proof-bearing pile reader.
pub fn decide_capability_quorum<R>(
    reader: &R,
    trust_roots: &[VerifyingKey],
    subject: VerifyingKey,
    resource: CapabilityResource,
    action: Id,
    threshold: NonZeroUsize,
) -> Result<QuorumOutcome, LeanFacultyError>
where
    R: CapabilityProofRead + BlobStoreGet,
{
    let proofs: Vec<CapabilityProof> = reader
        .proofs()
        .map_err(|e| LeanFacultyError::CapabilityRead(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| LeanFacultyError::CapabilityRead(e.to_string()))?;
    Ok(capability_quorum_decide(
        reader,
        proofs.iter(),
        trust_roots.iter().copied(),
        subject,
        CapabilityRequest::new(resource, action),
        threshold,
    ))
}

fn module_rel_path(module_name: &str, ext: &str) -> PathBuf {
    let mut p = PathBuf::new();
    let parts: Vec<&str> = module_name.split('.').collect();
    for dir in &parts[..parts.len() - 1] {
        p.push(dir);
    }
    p.push(format!("{}.{ext}", parts[parts.len() - 1]));
    p
}

fn lean_init_symbol(module_name: &str) -> String {
    format!("initialize_{}", module_name.replace('.', "_"))
}

/// Inspect the emitted entry module C file to determine whether Lean emitted a
/// 1-argument `initialize_<Mod>(uint8_t builtin)` (Lean >= 4.26 / 4.37.1) or
/// 2-argument `initialize_<Mod>(uint8_t builtin, lean_object* w)` (Lean 4.15).
fn detect_init_takes_world(entry_c_source: &str, init_sym: &str) -> bool {
    let needle = format!("{init_sym}(");
    if let Some(idx) = entry_c_source.find(&needle) {
        let rest = &entry_c_source[idx + needle.len()..];
        if let Some(end) = rest.find(')') {
            let params = &rest[..end];
            return params.contains(',');
        }
    }
    false
}

fn generate_abi_trampoline_c(
    init_sym: &str,
    init_takes_world: bool,
    exports: &[LeanExportSpec],
) -> String {
    let mut c = String::new();
    c.push_str("#include <lean/lean.h>\n");
    c.push_str("#include <stdint.h>\n");
    c.push_str("#include <stdlib.h>\n");
    c.push_str("#include <string.h>\n\n");
    c.push_str("extern void lean_initialize(void);\n");
    c.push_str("extern void lean_initialize_thread(void);\n");
    c.push_str("extern void lean_finalize_thread(void);\n");
    if init_takes_world {
        c.push_str(&format!(
            "extern lean_object* {init_sym}(uint8_t builtin, lean_object* w);\n"
        ));
    } else {
        c.push_str(&format!(
            "extern lean_object* {init_sym}(uint8_t builtin);\n"
        ));
    }
    for e in exports {
        if e.kind == LeanExportKind::HostBytes && init_takes_world {
            c.push_str(&format!(
                "extern lean_object* {}(lean_object*, lean_object*);\n",
                e.symbol
            ));
        } else {
            c.push_str(&format!(
                "extern lean_object* {}(lean_object*);\n",
                e.symbol
            ));
        }
    }
    c.push_str("\ntypedef int32_t (*erlkonig_host_op_cb)(void*, uint32_t, const uint8_t*, size_t, uint8_t**, size_t*);\n");
    c.push_str("typedef void (*erlkonig_host_free_cb)(uint8_t*);\n");
    c.push_str("static _Thread_local erlkonig_host_op_cb g_host_op = NULL;\n");
    c.push_str("static _Thread_local erlkonig_host_free_cb g_host_free = NULL;\n");
    c.push_str("static _Thread_local void* g_host_ctx = NULL;\n\n");
    if init_takes_world {
        c.push_str("LEAN_EXPORT lean_object* erlkonig_host_op(uint32_t op, b_lean_obj_arg req, lean_object* w) {\n    (void)w;\n");
    } else {
        c.push_str(
            "LEAN_EXPORT lean_object* erlkonig_host_op(uint32_t op, b_lean_obj_arg req) {\n",
        );
    }
    c.push_str(
        "    if (!g_host_op || !g_host_free) {\n\
         \x20       lean_object* msg = lean_mk_string(\"erlkonig host vtable not bound\");\n\
         \x20       return lean_io_result_mk_error(lean_mk_io_user_error(msg));\n\
         \x20   }\n\
         \x20   const uint8_t* req_ptr = lean_sarray_cptr(req);\n\
         \x20   size_t req_len = lean_sarray_size(req);\n\
         \x20   uint8_t* resp_ptr = NULL;\n\
         \x20   size_t resp_len = 0;\n\
         \x20   int32_t rc = g_host_op(g_host_ctx, op, req_ptr, req_len, &resp_ptr, &resp_len);\n\
         \x20   if (rc != 0) {\n\
         \x20       lean_object* msg = (resp_ptr && resp_len > 0)\n\
         \x20           ? lean_mk_string_from_bytes((const char*)resp_ptr, resp_len)\n\
         \x20           : lean_mk_string(\"host op failed\");\n\
         \x20       if (resp_ptr) g_host_free(resp_ptr);\n\
         \x20       return lean_io_result_mk_error(lean_mk_io_user_error(msg));\n\
         \x20   }\n\
         \x20   lean_object* out = lean_alloc_sarray(1, resp_len, resp_len);\n\
         \x20   if (resp_len > 0 && resp_ptr) memcpy(lean_sarray_cptr(out), resp_ptr, resp_len);\n\
         \x20   if (resp_ptr) g_host_free(resp_ptr);\n\
         \x20   return lean_io_result_mk_ok(out);\n\
         }\n\n",
    );
    c.push_str("\nLEAN_EXPORT uint32_t erlkonig_faculty_abi_version(void) { return 2u; }\n");
    c.push_str("LEAN_EXPORT int32_t erlkonig_faculty_export_kind(const char* name) {\n");
    c.push_str("    if (!name) return 0;\n");
    for e in exports {
        let code = match e.kind {
            LeanExportKind::Utf8 => 1,
            LeanExportKind::Bytes => 2,
            LeanExportKind::HostBytes => 3,
        };
        c.push_str(&format!(
            "    if (strcmp(name, \"{}\") == 0) return {code};\n",
            e.symbol
        ));
    }
    c.push_str("    return 0;\n}\n");
    c.push_str(
        "LEAN_EXPORT void erlkonig_faculty_thread_init(void) { lean_initialize_thread(); }\n",
    );
    c.push_str(
        "LEAN_EXPORT void erlkonig_faculty_thread_finalize(void) { lean_finalize_thread(); }\n\n",
    );
    c.push_str("LEAN_EXPORT int32_t erlkonig_faculty_init(int32_t init_runtime) {\n");
    c.push_str("    if (init_runtime) {\n");
    c.push_str("        lean_initialize();\n");
    c.push_str("    }\n");
    if init_takes_world {
        c.push_str(&format!(
            "    lean_object* res = {init_sym}(1, lean_io_mk_world());\n"
        ));
    } else {
        c.push_str(&format!("    lean_object* res = {init_sym}(1);\n"));
    }
    c.push_str("    if (lean_io_result_is_error(res)) {\n");
    c.push_str("        lean_io_result_show_error(res);\n");
    c.push_str("        lean_dec_ref(res);\n");
    c.push_str("        return 1;\n");
    c.push_str("    }\n");
    c.push_str("    lean_dec_ref(res);\n");
    c.push_str("    return 0;\n");
    c.push_str("}\n\n");

    c.push_str(
        "LEAN_EXPORT int32_t erlkonig_faculty_call_utf8(\n\
         \x20   const char* name,\n\
         \x20   const uint8_t* in_ptr,\n\
         \x20   size_t in_len,\n\
         \x20   uint8_t** out_ptr,\n\
         \x20   size_t* out_len\n\
         ) {\n\
         \x20   if (!name || !out_ptr || !out_len) return -1;\n\
         \x20   *out_ptr = NULL;\n\
         \x20   *out_len = 0;\n\
         \x20   lean_object* (*fn)(lean_object*) = NULL;\n",
    );
    for e in exports.iter().filter(|e| e.kind == LeanExportKind::Utf8) {
        c.push_str(&format!(
            "    if (strcmp(name, \"{}\") == 0) fn = {};\n",
            e.symbol, e.symbol
        ));
    }
    c.push_str(
        "    if (!fn) return -2;\n\
         \x20   lean_object* arg = lean_mk_string_from_bytes((const char*)(in_ptr ? in_ptr : (const uint8_t*)\"\"), in_len);\n\
         \x20   lean_object* ret = fn(arg);\n\
         \x20   size_t sz = lean_string_size(ret);\n\
         \x20   size_t bytes = sz > 0 ? sz - 1 : 0;\n\
         \x20   uint8_t* buf = (uint8_t*)malloc(bytes > 0 ? bytes : 1);\n\
         \x20   if (!buf) { lean_dec_ref(ret); return -3; }\n\
         \x20   if (bytes > 0) memcpy(buf, lean_string_cstr(ret), bytes);\n\
         \x20   lean_dec_ref(ret);\n\
         \x20   *out_ptr = buf;\n\
         \x20   *out_len = bytes;\n\
         \x20   return 0;\n\
         }\n\n",
    );

    c.push_str(
        "LEAN_EXPORT int32_t erlkonig_faculty_call_bytes(\n\
         \x20   const char* name,\n\
         \x20   const uint8_t* in_ptr,\n\
         \x20   size_t in_len,\n\
         \x20   uint8_t** out_ptr,\n\
         \x20   size_t* out_len\n\
         ) {\n\
         \x20   if (!name || !out_ptr || !out_len) return -1;\n\
         \x20   *out_ptr = NULL;\n\
         \x20   *out_len = 0;\n\
         \x20   lean_object* (*fn)(lean_object*) = NULL;\n",
    );
    for e in exports.iter().filter(|e| e.kind == LeanExportKind::Bytes) {
        c.push_str(&format!(
            "    if (strcmp(name, \"{}\") == 0) fn = {};\n",
            e.symbol, e.symbol
        ));
    }
    c.push_str(
        "    if (!fn) return -2;\n\
         \x20   lean_object* arg = lean_alloc_sarray(1, in_len, in_len);\n\
         \x20   if (in_len > 0 && in_ptr) memcpy(lean_sarray_cptr(arg), in_ptr, in_len);\n\
         \x20   lean_object* ret = fn(arg);\n\
         \x20   size_t bytes = lean_sarray_size(ret);\n\
         \x20   uint8_t* buf = (uint8_t*)malloc(bytes > 0 ? bytes : 1);\n\
         \x20   if (!buf) { lean_dec_ref(ret); return -3; }\n\
         \x20   if (bytes > 0) memcpy(buf, lean_sarray_cptr(ret), bytes);\n\
         \x20   lean_dec_ref(ret);\n\
         \x20   *out_ptr = buf;\n\
         \x20   *out_len = bytes;\n\
         \x20   return 0;\n\
         }\n\n",
    );

    c.push_str(
        "LEAN_EXPORT int32_t erlkonig_faculty_call_host(\n\
         \x20   const char* name,\n\
         \x20   erlkonig_host_op_cb op_cb,\n\
         \x20   erlkonig_host_free_cb free_cb,\n\
         \x20   void* ctx,\n\
         \x20   const uint8_t* in_ptr,\n\
         \x20   size_t in_len,\n\
         \x20   uint8_t** out_ptr,\n\
         \x20   size_t* out_len\n\
         ) {\n\
         \x20   if (!name || !op_cb || !free_cb || !out_ptr || !out_len) return -1;\n\
         \x20   *out_ptr = NULL;\n\
         \x20   *out_len = 0;\n",
    );
    if init_takes_world {
        c.push_str("    lean_object* (*fn)(lean_object*, lean_object*) = NULL;\n");
    } else {
        c.push_str("    lean_object* (*fn)(lean_object*) = NULL;\n");
    }
    for e in exports
        .iter()
        .filter(|e| e.kind == LeanExportKind::HostBytes)
    {
        c.push_str(&format!(
            "    if (strcmp(name, \"{}\") == 0) fn = {};\n",
            e.symbol, e.symbol
        ));
    }
    c.push_str(
        "    if (!fn) return -2;\n\
         \x20   erlkonig_host_op_cb prev_op = g_host_op;\n\
         \x20   erlkonig_host_free_cb prev_free = g_host_free;\n\
         \x20   void* prev_ctx = g_host_ctx;\n\
         \x20   g_host_op = op_cb;\n\
         \x20   g_host_free = free_cb;\n\
         \x20   g_host_ctx = ctx;\n\
         \x20   lean_object* arg = lean_alloc_sarray(1, in_len, in_len);\n\
         \x20   if (in_len > 0 && in_ptr) memcpy(lean_sarray_cptr(arg), in_ptr, in_len);\n",
    );
    if init_takes_world {
        c.push_str("    lean_object* res = fn(arg, lean_io_mk_world());\n");
    } else {
        c.push_str("    lean_object* res = fn(arg);\n");
    }
    c.push_str(
        "    g_host_op = prev_op;\n\
         \x20   g_host_free = prev_free;\n\
         \x20   g_host_ctx = prev_ctx;\n\
         \x20   if (lean_io_result_is_error(res)) {\n\
         \x20       lean_object* err = lean_io_result_get_error(res);\n\
         \x20       lean_object* s = NULL;\n\
         \x20       if (lean_is_ctor(err)) {\n\
         \x20           unsigned n = lean_ctor_num_objs(err);\n\
         \x20           for (unsigned i = 0; i < n; ++i) {\n\
         \x20               lean_object* f = lean_ctor_get(err, i);\n\
         \x20               if (lean_is_string(f)) { s = f; break; }\n\
         \x20           }\n\
         \x20       }\n\
         \x20       const char* cstr = s ? lean_string_cstr(s) : \"lean IO error\";\n\
         \x20       size_t bytes = s ? (lean_string_size(s) > 0 ? lean_string_size(s) - 1 : 0) : strlen(cstr);\n\
         \x20       uint8_t* buf = (uint8_t*)malloc(bytes > 0 ? bytes : 1);\n\
         \x20       if (buf && bytes > 0) memcpy(buf, cstr, bytes);\n\
         \x20       lean_dec_ref(res);\n\
         \x20       *out_ptr = buf;\n\
         \x20       *out_len = buf ? bytes : 0;\n\
         \x20       return -4;\n\
         \x20   }\n\
         \x20   lean_object* val = lean_io_result_get_value(res);\n\
         \x20   size_t bytes = lean_sarray_size(val);\n\
         \x20   uint8_t* buf = (uint8_t*)malloc(bytes > 0 ? bytes : 1);\n\
         \x20   if (!buf) { lean_dec_ref(res); return -3; }\n\
         \x20   if (bytes > 0) memcpy(buf, lean_sarray_cptr(val), bytes);\n\
         \x20   lean_dec_ref(res);\n\
         \x20   *out_ptr = buf;\n\
         \x20   *out_len = bytes;\n\
         \x20   return 0;\n\
         }\n\n",
    );

    c.push_str("LEAN_EXPORT void erlkonig_faculty_free(uint8_t* ptr) { free(ptr); }\n");
    c
}

/// Capability-gated compilation of a Lean 4 module graph read straight from a pile.
///
/// Verifies `ACTION_FACULTY_COMPILE` against the exact `build_input_resource`
/// before invoking `lean` or `cc`. Returns the compiled `.dylib` (macOS) or
/// `.so` (Linux) bytes together with their exact `build_inputs` and
/// `artifact_resource` digests.
#[allow(clippy::too_many_arguments)]
pub fn compile_authorized<R>(
    reader: &R,
    toolchain: &LeanToolchain,
    trust_roots: &[VerifyingKey],
    builder: VerifyingKey,
    threshold: NonZeroUsize,
    spec: &LeanBuildSpec<'_>,
    scratch_build_dir: &Path,
) -> Result<CompiledLeanArtifact, LeanFacultyError>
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
    )?;
    if decision != QuorumOutcome::Met {
        return Err(LeanFacultyError::CompileRefused(decision));
    }

    let mut module_sources: Vec<(&str, String)> = Vec::with_capacity(spec.modules.len());
    for m in &spec.modules {
        let view: View<str> =
            reader
                .get(m.blob_handle)
                .map_err(|e| LeanFacultyError::SourceRead {
                    module: m.module_name.to_owned(),
                    detail: e.to_string(),
                })?;
        module_sources.push((m.module_name, (*view).to_owned()));
    }

    compile_verified_sources(
        toolchain,
        build_inputs,
        spec,
        &module_sources,
        scratch_build_dir,
    )
}

/// Compile pre-verified Lean sources into a shared library containing the
/// in-dylib C ABI trampoline. Callers using pile-backed capabilities should
/// prefer [`compile_authorized`].
pub fn compile_verified_sources(
    toolchain: &LeanToolchain,
    build_inputs: CapabilityResource,
    spec: &LeanBuildSpec<'_>,
    module_sources: &[(&str, String)],
    scratch_build_dir: &Path,
) -> Result<CompiledLeanArtifact, LeanFacultyError> {
    validate_build_spec(spec)?;
    fs::create_dir_all(scratch_build_dir)?;

    let mut c_files: Vec<PathBuf> = Vec::with_capacity(module_sources.len() + 1);
    let mut entry_c_path: Option<PathBuf> = None;

    for (module_name, source_text) in module_sources {
        let lean_path = scratch_build_dir.join(module_rel_path(module_name, "lean"));
        let olean_path = scratch_build_dir.join(module_rel_path(module_name, "olean"));
        let c_path = scratch_build_dir.join(module_rel_path(module_name, "c"));
        if let Some(parent) = lean_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&lean_path, source_text)?;

        let out = Command::new(&toolchain.lean_bin)
            .env("LEAN_PATH", scratch_build_dir)
            .arg(format!("--root={}", scratch_build_dir.display()))
            .arg("-o")
            .arg(&olean_path)
            .arg("-c")
            .arg(&c_path)
            .arg(&lean_path)
            .output()?;
        if !out.status.success() {
            let diagnostics = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
            .trim()
            .to_owned();
            return Err(LeanFacultyError::LeanCompileFailed {
                module: (*module_name).to_owned(),
                diagnostics,
            });
        }
        if *module_name == spec.entry_module {
            entry_c_path = Some(c_path.clone());
        }
        c_files.push(c_path);
    }

    let entry_c_path = entry_c_path.ok_or_else(|| {
        LeanFacultyError::InvalidSpec(format!(
            "entry module '{}' missing from compiled sources",
            spec.entry_module
        ))
    })?;
    let entry_c_text = fs::read_to_string(&entry_c_path)?;
    let init_sym = lean_init_symbol(spec.entry_module);
    let takes_world = detect_init_takes_world(&entry_c_text, &init_sym);
    let shim_c = generate_abi_trampoline_c(&init_sym, takes_world, &spec.exports);
    let shim_path = scratch_build_dir.join("erlkonig_lean_abi.c");
    fs::write(&shim_path, shim_c)?;
    c_files.push(shim_path);

    let artifact_ext = if cfg!(target_os = "macos") {
        "dylib"
    } else {
        "so"
    };
    let artifact_path = scratch_build_dir.join(format!("liberlkonig_faculty.{artifact_ext}"));

    let include_dir = toolchain.prefix.join("include");
    let lib_lean_dir = toolchain.prefix.join("lib/lean");

    let mut cc = Command::new("cc");
    cc.args(["-shared", "-fPIC", "-O2"])
        .arg(format!("-I{}", include_dir.display()))
        .arg("-o")
        .arg(&artifact_path);
    for c_file in &c_files {
        cc.arg(c_file);
    }
    if cfg!(target_os = "linux") {
        cc.arg("-Wl,-Bsymbolic");
    }
    cc.arg(format!("-L{}", lib_lean_dir.display()))
        .arg(format!("-Wl,-rpath,{}", lib_lean_dir.display()))
        .arg("-lleanshared");

    let link_out = cc.output()?;
    if !link_out.status.success() {
        return Err(LeanFacultyError::CcLinkFailed(
            String::from_utf8_lossy(&link_out.stderr).trim().to_owned(),
        ));
    }

    let bytes = fs::read(&artifact_path)?;
    let artifact_blake3 = *blake3::hash(&bytes).as_bytes();
    let art_res = artifact_resource(build_inputs, &bytes);
    Ok(CompiledLeanArtifact {
        build_inputs,
        artifact_resource: art_res,
        artifact_blake3,
        bytes,
    })
}

struct StagedArtifact {
    dlopen_path: CString,
    #[cfg(target_os = "linux")]
    fd: Option<File>,
    #[cfg(target_os = "linux")]
    raw_fd: std::os::fd::RawFd,
    #[cfg(target_os = "macos")]
    fd: File,
    #[cfg(target_os = "macos")]
    staged_path: PathBuf,
    #[cfg(target_os = "macos")]
    stage_dir: PathBuf,
}

#[cfg(target_os = "macos")]
impl Drop for StagedArtifact {
    fn drop(&mut self) {
        let _ = unsafe { libc::fchflags(self.fd.as_raw_fd(), 0) };
        let _ = fs::remove_file(&self.staged_path);
        let _ = fs::remove_dir(&self.stage_dir);
    }
}

#[cfg(target_os = "linux")]
fn stage_immutable_artifact(
    build_inputs: CapabilityResource,
    expected_artifact: CapabilityResource,
    bytes: &[u8],
) -> Result<StagedArtifact, LeanFacultyError> {
    use std::os::fd::FromRawFd;

    let name = CString::new("erlkonig-lean-faculty").unwrap();
    let raw_fd =
        unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if raw_fd < 0 {
        return Err(LeanFacultyError::ImmutableStageFailed(format!(
            "memfd_create failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let mut file = unsafe { File::from_raw_fd(raw_fd) };
    file.write_all(bytes)?;
    file.flush()?;

    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
        return Err(LeanFacultyError::ImmutableStageFailed(format!(
            "fcntl(F_ADD_SEALS) failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    // Re-read and verify exact artifact resource through the sealed fd.
    file.seek(SeekFrom::Start(0))?;
    let mut verified = Vec::with_capacity(bytes.len());
    file.read_to_end(&mut verified)?;
    let actual = artifact_resource(build_inputs, &verified);
    if actual != expected_artifact {
        return Err(LeanFacultyError::ArtifactMismatch {
            expected: expected_artifact,
            actual,
        });
    }

    let raw_fd = file.as_raw_fd();
    let dlopen_path = CString::new(format!("/proc/self/fd/{raw_fd}"))
        .map_err(|e| LeanFacultyError::ImmutableStageFailed(e.to_string()))?;
    Ok(StagedArtifact {
        dlopen_path,
        fd: Some(file),
        raw_fd,
    })
}

#[cfg(target_os = "macos")]
fn stage_immutable_artifact(
    build_inputs: CapabilityResource,
    expected_artifact: CapabilityResource,
    bytes: &[u8],
) -> Result<StagedArtifact, LeanFacultyError> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    let stage_dir =
        std::env::temp_dir().join(format!("erlkonig-lean-artifacts-{}", std::process::id()));
    if !stage_dir.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&stage_dir)
            .map_err(|e| {
                LeanFacultyError::ImmutableStageFailed(format!(
                    "failed to create 0700 staging dir {}: {e}",
                    stage_dir.display()
                ))
            })?;
    }

    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let art_hex = hex::encode(&expected_artifact.as_bytes()[..8]);
    let staged_path = stage_dir.join(format!("faculty-{art_hex}-{seq}.dylib"));
    let c_path = CString::new(staged_path.as_os_str().as_bytes())
        .map_err(|e| LeanFacultyError::ImmutableStageFailed(e.to_string()))?;

    let raw_fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_CREAT | libc::O_EXCL | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if raw_fd < 0 {
        return Err(LeanFacultyError::ImmutableStageFailed(format!(
            "open(O_EXCL) {} failed: {}",
            staged_path.display(),
            std::io::Error::last_os_error()
        )));
    }
    let mut file = unsafe { File::from_raw_fd(raw_fd) };
    file.write_all(bytes)?;
    file.sync_all()?;

    if unsafe { libc::fchmod(file.as_raw_fd(), 0o500) } != 0 {
        return Err(LeanFacultyError::ImmutableStageFailed(format!(
            "fchmod(0500) failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    if unsafe { libc::fchflags(file.as_raw_fd(), libc::UF_IMMUTABLE) } != 0 {
        return Err(LeanFacultyError::ImmutableStageFailed(format!(
            "fchflags(UF_IMMUTABLE) failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    // Re-read and verify exact artifact resource AFTER the kernel marked the file immutable.
    file.seek(SeekFrom::Start(0))?;
    let mut verified = Vec::with_capacity(bytes.len());
    file.read_to_end(&mut verified)?;
    let actual = artifact_resource(build_inputs, &verified);
    if actual != expected_artifact {
        let _ = unsafe { libc::fchflags(file.as_raw_fd(), 0) };
        let _ = fs::remove_file(&staged_path);
        return Err(LeanFacultyError::ArtifactMismatch {
            expected: expected_artifact,
            actual,
        });
    }

    // Confirm path still refers to the exact immutable inode we verified.
    let fd_meta = file.metadata()?;
    let path_meta = fs::symlink_metadata(&staged_path)?;
    if fd_meta.dev() != path_meta.dev() || fd_meta.ino() != path_meta.ino() {
        return Err(LeanFacultyError::ImmutableStageFailed(
            "staged path inode diverged before dlopen".into(),
        ));
    }

    Ok(StagedArtifact {
        dlopen_path: c_path,
        fd: file,
        staged_path,
        stage_dir,
    })
}

fn dlerror_string() -> String {
    let err = unsafe { libc::dlerror() };
    if err.is_null() {
        "unknown dlopen error".to_owned()
    } else {
        unsafe { CStr::from_ptr(err) }
            .to_string_lossy()
            .into_owned()
    }
}

unsafe fn load_symbol<T>(handle: *mut c_void, name: &'static str) -> Result<T, LeanFacultyError> {
    let c_name = CString::new(name).unwrap();
    let ptr = unsafe { libc::dlsym(handle, c_name.as_ptr()) };
    if ptr.is_null() {
        return Err(LeanFacultyError::MissingSymbol(name));
    }
    Ok(unsafe { std::mem::transmute_copy(&ptr) })
}

/// A live, verified Lean 4 faculty revision loaded into the current host process
/// with `RTLD_NOW | RTLD_LOCAL`.
///
/// Wrap in `Arc<LoadedLeanFaculty>` so in-flight tool calls pin their revision
/// while the workspace's active slot hot-swaps to a newer revision.
///
/// Note: `dlclose` is intentionally omitted because Lean module initializers
/// register persistent static constants inside `libleanshared`.
pub struct LoadedLeanFaculty {
    build_inputs: CapabilityResource,
    artifact_resource: CapabilityResource,
    artifact_blake3: [u8; 32],
    _handle: *mut c_void,
    _staged: StagedArtifact,
    thread_init: ThreadVoidFn,
    thread_finalize: ThreadVoidFn,
    call_utf8_fn: CallFn,
    call_bytes_fn: CallFn,
    call_host_fn: Option<CallHostFn>,
    export_kind_fn: Option<ExportKindFn>,
    free_fn: FreeFn,
    guest_runtime: FacultyGuestRuntime,
    initialized_lean_runtime: bool,
}

// SAFETY: Every exported Lean entrypoint is pure or uses Lean's thread-safe
// runtime once `lean_initialize_thread()` has been called on the invoking OS
// thread (enforced by `ensure_lean_thread` for `FacultyGuestRuntime::Lean`).
// Native guests must be callable from any thread under the v1 guest contract
// documented on `call_host`. The loaded image + function pointers are
// immutable for the lifetime of the process.
unsafe impl Send for LoadedLeanFaculty {}
unsafe impl Sync for LoadedLeanFaculty {}

impl fmt::Debug for LoadedLeanFaculty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoadedLeanFaculty")
            .field("build_inputs", &hex::encode(self.build_inputs.as_bytes()))
            .field(
                "artifact_resource",
                &hex::encode(self.artifact_resource.as_bytes()),
            )
            .field("artifact_blake3", &hex::encode(self.artifact_blake3))
            .finish()
    }
}

impl LoadedLeanFaculty {
    /// Capability-gated load of a compiled Lean faculty artifact from bytes
    /// (typically read straight from a pile blob).
    ///
    /// Computes `artifact_resource(build_inputs, artifact_bytes)` and requires
    /// `ACTION_FACULTY_LOAD` quorum before staging or calling `dlopen`.
    pub fn load_authorized<R>(
        reader: &R,
        trust_roots: &[VerifyingKey],
        host: VerifyingKey,
        threshold: NonZeroUsize,
        build_inputs: CapabilityResource,
        artifact_bytes: &[u8],
    ) -> Result<Arc<Self>, LeanFacultyError>
    where
        R: CapabilityProofRead + BlobStoreGet,
    {
        let art_res = artifact_resource(build_inputs, artifact_bytes);
        let decision = decide_capability_quorum(
            reader,
            trust_roots,
            host,
            art_res,
            ACTION_FACULTY_LOAD,
            threshold,
        )?;
        if decision != QuorumOutcome::Met {
            return Err(LeanFacultyError::LoadRefused(decision));
        }
        Self::load_verified_bytes(build_inputs, art_res, artifact_bytes)
    }

    /// Stage and load bytes whose `artifact_resource` has already been authorized.
    pub fn load_verified_bytes(
        build_inputs: CapabilityResource,
        expected_artifact_resource: CapabilityResource,
        artifact_bytes: &[u8],
    ) -> Result<Arc<Self>, LeanFacultyError> {
        let actual = artifact_resource(build_inputs, artifact_bytes);
        if actual != expected_artifact_resource {
            return Err(LeanFacultyError::ArtifactMismatch {
                expected: expected_artifact_resource,
                actual,
            });
        }
        let artifact_blake3 = *blake3::hash(artifact_bytes).as_bytes();
        #[cfg(target_os = "linux")]
        let mut staged =
            stage_immutable_artifact(build_inputs, expected_artifact_resource, artifact_bytes)?;
        #[cfg(not(target_os = "linux"))]
        let staged =
            stage_immutable_artifact(build_inputs, expected_artifact_resource, artifact_bytes)?;

        let handle = unsafe {
            libc::dlopen(
                staged.dlopen_path.as_ptr(),
                libc::RTLD_NOW | libc::RTLD_LOCAL,
            )
        };
        if handle.is_null() {
            return Err(LeanFacultyError::DlopenFailed(dlerror_string()));
        }

        // On Linux, `dlclose` is intentionally omitted, so glibc retains the
        // loaded `link_map` with `l_name = "/proc/self/fd/<fd>"` for the
        // lifetime of the process. Keep the sealed memfd open for the same
        // lifetime so the kernel never reassigns `<fd>` to a later memfd (which
        // would cause glibc's `dlopen` to match `l_name` and silently return
        // the previously loaded revision's handle).
        #[cfg(target_os = "linux")]
        if let Some(fd) = staged.fd.take() {
            PINNED_LINUX_MEMFDS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(fd);
        }

        let abi_version_fn: AbiVersionFn =
            unsafe { load_symbol(handle, "erlkonig_faculty_abi_version")? };
        let abi_ver = unsafe { abi_version_fn() };
        if abi_ver != 1 && abi_ver != LEAN_FACULTY_ABI_VERSION {
            return Err(LeanFacultyError::AbiVersionMismatch {
                expected: LEAN_FACULTY_ABI_VERSION,
                actual: abi_ver,
            });
        }

        let init_fn: InitFn = unsafe { load_symbol(handle, "erlkonig_faculty_init")? };
        let thread_init: ThreadVoidFn =
            unsafe { load_symbol(handle, "erlkonig_faculty_thread_init")? };
        let thread_finalize: ThreadVoidFn =
            unsafe { load_symbol(handle, "erlkonig_faculty_thread_finalize")? };
        let call_utf8_fn: CallFn = unsafe { load_symbol(handle, "erlkonig_faculty_call_utf8")? };
        let call_bytes_fn: CallFn = unsafe { load_symbol(handle, "erlkonig_faculty_call_bytes")? };
        let call_host_fn: Option<CallHostFn> = if abi_ver >= 2 {
            Some(unsafe { load_symbol(handle, "erlkonig_faculty_call_host")? })
        } else {
            None
        };
        let export_kind_fn: Option<ExportKindFn> = unsafe {
            let cname = CString::new("erlkonig_faculty_export_kind").unwrap();
            let ptr = libc::dlsym(handle, cname.as_ptr());
            if ptr.is_null() {
                None
            } else {
                Some(std::mem::transmute_copy(&ptr))
            }
        };
        let free_fn: FreeFn = unsafe { load_symbol(handle, "erlkonig_faculty_free")? };

        let guest_runtime = guest_runtime_of(handle);
        let initialized_lean_runtime = match guest_runtime {
            FacultyGuestRuntime::Lean => {
                let mut runtime_initialized =
                    RUNTIME_INIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                let init_runtime = if *runtime_initialized { 0 } else { 1 };
                if init_runtime == 0 {
                    // Any OS thread other than the one initializing the Lean runtime
                    // must initialize its thread-local Lean heap before running
                    // `initialize_<Mod>`, which allocates Lean objects.
                    ensure_lean_thread(thread_init, thread_finalize);
                }
                let rc = unsafe { init_fn(init_runtime) };
                if rc != 0 {
                    return Err(LeanFacultyError::ModuleInitFailed(rc));
                }
                *runtime_initialized = true;
                init_runtime == 1
            }
            FacultyGuestRuntime::Native => {
                // A native guest has no part in the shared Lean runtime: leave
                // `RUNTIME_INIT_LOCK` and its flag untouched (so the first Lean
                // guest still runs `lean_initialize()`), and never run its thread
                // hooks through the shared Lean thread guard. `init_runtime = 0`
                // tells it the host is not asking for shared-runtime init; a
                // native guest initializes its own per-image state in `_init`
                // regardless of the flag.
                let rc = unsafe { init_fn(0) };
                if rc != 0 {
                    return Err(LeanFacultyError::ModuleInitFailed(rc));
                }
                false
            }
        };

        Ok(Arc::new(Self {
            build_inputs,
            artifact_resource: expected_artifact_resource,
            artifact_blake3,
            _handle: handle,
            _staged: staged,
            thread_init,
            thread_finalize,
            call_utf8_fn,
            call_bytes_fn,
            call_host_fn,
            export_kind_fn,
            free_fn,
            guest_runtime,
            initialized_lean_runtime,
        }))
    }

    pub fn build_inputs(&self) -> CapabilityResource {
        self.build_inputs
    }

    pub fn artifact_resource(&self) -> CapabilityResource {
        self.artifact_resource
    }

    pub fn artifact_blake3(&self) -> [u8; 32] {
        self.artifact_blake3
    }

    /// Runtime of this image (`Lean` iff it links `libleanshared`).
    pub fn guest_runtime(&self) -> FacultyGuestRuntime {
        self.guest_runtime
    }

    /// Re-probe `dlsym(handle, "lean_initialize")` now (e.g. after other
    /// guests loaded `libleanshared` into the process).
    pub fn resolves_lean_initialize(&self) -> bool {
        guest_runtime_of(self._handle) == FacultyGuestRuntime::Lean
    }

    /// Run Lean per-thread init on the calling thread for Lean guests only.
    fn enter_guest_thread(&self) {
        if self.guest_runtime == FacultyGuestRuntime::Lean {
            ensure_lean_thread(self.thread_init, self.thread_finalize);
        }
    }

    /// Whether loading this revision performed the process-global Lean runtime
    /// initialization (`erlkonig_faculty_init(1)` -> `lean_initialize()`).
    /// Exactly one Lean guest per process does this.
    pub fn initialized_lean_runtime(&self) -> bool {
        self.initialized_lean_runtime
    }

    #[cfg(target_os = "macos")]
    pub fn staged_path(&self) -> &Path {
        &self._staged.staged_path
    }

    #[cfg(target_os = "linux")]
    pub fn staged_fd(&self) -> std::os::fd::RawFd {
        self._staged.raw_fd
    }

    /// Inspect the declared calling convention of an exported symbol in this
    /// loaded artifact (`None` if unknown or if the artifact predates
    /// `erlkonig_faculty_export_kind`).
    pub fn export_kind(&self, export_name: &str) -> Option<LeanExportKind> {
        let kind_fn = self.export_kind_fn?;
        let c_name = CString::new(export_name).ok()?;
        match unsafe { kind_fn(c_name.as_ptr()) } {
            1 => Some(LeanExportKind::Utf8),
            2 => Some(LeanExportKind::Bytes),
            3 => Some(LeanExportKind::HostBytes),
            _ => None,
        }
    }

    /// Invoke an exported `String -> String` Lean function.
    pub fn call_utf8(&self, export_name: &str, input: &str) -> Result<String, LeanFacultyError> {
        let out_bytes = self.invoke_raw(self.call_utf8_fn, export_name, input.as_bytes())?;
        String::from_utf8(out_bytes).map_err(LeanFacultyError::InvalidUtf8Output)
    }

    /// Invoke an exported `String -> String` Lean function with JSON input and output.
    pub fn call_json(
        &self,
        export_name: &str,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, LeanFacultyError> {
        let encoded = serde_json::to_string(input).map_err(LeanFacultyError::JsonCodec)?;
        let raw = self.call_utf8(export_name, &encoded)?;
        serde_json::from_str(&raw).map_err(LeanFacultyError::JsonCodec)
    }

    /// Invoke an exported `ByteArray -> ByteArray` Lean function.
    pub fn call_bytes(&self, export_name: &str, input: &[u8]) -> Result<Vec<u8>, LeanFacultyError> {
        self.invoke_raw(self.call_bytes_fn, export_name, input)
    }

    /// Invoke an exported `ByteArray -> IO ByteArray` Lean function with a
    /// zero-JSON binary host-operation callback vtable (ABI v2).
    ///
    /// # Guest contract (v1), for Lean and native guests alike
    ///
    /// `erlkonig_faculty_call_host(name, op_cb, free_cb, ctx, in, in_len, out, out_len)`:
    /// - **Synchronous, same thread.** `op_cb(ctx, ...)` may only be called on
    ///   the thread that entered `_call_host`, and only before `_call_host`
    ///   returns. `ctx` is a `&mut` to the host's handler for this one call; it
    ///   is invalid afterwards and must not be stored.
    /// - **Serial and non-reentrant per `ctx`.** At most one `op_cb` call per
    ///   `ctx` is in progress at a time; the guest must not call `op_cb` from
    ///   inside another `op_cb` (the host never calls back into the guest from
    ///   `op_cb`).
    /// - **Callback buffers.** Each `op_cb` response (`*resp_ptr`, also set on
    ///   error with a UTF-8 message) is host-allocated and owned by the guest
    ///   until it releases it with `free_cb`, exactly once, before `_call_host`
    ///   returns.
    /// - **Guest finishes its own work first.** Before `_call_host` returns, the
    ///   guest must have completed everything it started for this call: freed
    ///   or retained (in its own state) every buffer it owns, finished any
    ///   callbacks into itself, and joined or detached-and-quiesced any thread
    ///   it spawned, none of which may touch `op_cb`/`free_cb`/`ctx` again.
    /// - **Output.** On `0` (success) or `-4` (guest error, UTF-8 message),
    ///   `*out_ptr`/`*out_len` is a guest-allocated buffer (or null) that the
    ///   host copies and then releases with this image's `erlkonig_faculty_free`.
    ///   `-2` means unknown export; any other non-zero code is a failure with
    ///   no meaningful output. Panics/exceptions must not unwind across the ABI.
    /// - **Pinning.** The host holds this revision (`&self`, itself behind the
    ///   caller's `Arc<LoadedLeanFaculty>` pin, and the image is never
    ///   `dlclose`d) from before `_call_host` until after `erlkonig_faculty_free`
    ///   of the output returns, so a concurrent hot-swap never unloads code or
    ///   data the in-flight call is using.
    /// - **Threads.** Native guests (see [`FacultyGuestRuntime`]) may be called
    ///   from any host thread, concurrently on different threads with
    ///   different `ctx`s; their `_thread_init`/`_thread_finalize` are not
    ///   called by the host. Lean guests get `lean_initialize_thread()` on each
    ///   calling thread first.
    pub fn call_host<F>(
        &self,
        export_name: &str,
        input: &[u8],
        mut handler: F,
    ) -> Result<Vec<u8>, LeanFacultyError>
    where
        F: FnMut(u32, &[u8]) -> Result<Vec<u8>, String>,
    {
        let call_host_fn = self
            .call_host_fn
            .ok_or(LeanFacultyError::AbiVersionMismatch {
                expected: LEAN_FACULTY_ABI_VERSION,
                actual: 1,
            })?;
        let c_name = CString::new(export_name)
            .map_err(|_| LeanFacultyError::InvalidExportName(export_name.to_owned()))?;
        self.enter_guest_thread();

        unsafe extern "C" fn host_free_cb(ptr: *mut u8) {
            if !ptr.is_null() {
                unsafe { libc::free(ptr.cast::<c_void>()) };
            }
        }

        unsafe extern "C" fn host_op_trampoline<F>(
            ctx: *mut c_void,
            op: u32,
            req_ptr: *const u8,
            req_len: usize,
            resp_ptr: *mut *mut u8,
            resp_len: *mut usize,
        ) -> c_int
        where
            F: FnMut(u32, &[u8]) -> Result<Vec<u8>, String>,
        {
            if ctx.is_null() || resp_ptr.is_null() || resp_len.is_null() {
                return -1;
            }
            unsafe {
                *resp_ptr = std::ptr::null_mut();
                *resp_len = 0;
            }
            let req = if req_len == 0 || req_ptr.is_null() {
                &[][..]
            } else {
                unsafe { std::slice::from_raw_parts(req_ptr, req_len) }
            };
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let handler = unsafe { &mut *(ctx as *mut F) };
                #[cfg(test)]
                host_op_probe::before(op)?;
                handler(op, req)
            }));
            let (rc, bytes) = match res {
                Ok(Ok(b)) => (0, b),
                Ok(Err(msg)) => (-1, msg.into_bytes()),
                Err(_) => (-2, b"host callback panicked".to_vec()),
            };
            let alloc_len = bytes.len().max(1);
            let buf = unsafe { libc::malloc(alloc_len) } as *mut u8;
            if buf.is_null() {
                return -3;
            }
            if !bytes.is_empty() {
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len());
                }
            }
            unsafe {
                *resp_ptr = buf;
                *resp_len = bytes.len();
            }
            rc
        }

        let mut out_ptr: *mut u8 = std::ptr::null_mut();
        let mut out_len: usize = 0;
        let rc = unsafe {
            call_host_fn(
                c_name.as_ptr(),
                host_op_trampoline::<F>,
                host_free_cb,
                (&mut handler as *mut F).cast::<c_void>(),
                input.as_ptr(),
                input.len(),
                &mut out_ptr,
                &mut out_len,
            )
        };
        if rc == -2 {
            return Err(LeanFacultyError::UnknownExport(export_name.to_owned()));
        }
        let result = if out_len == 0 || out_ptr.is_null() {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(out_ptr, out_len) }.to_vec()
        };
        if !out_ptr.is_null() {
            unsafe { (self.free_fn)(out_ptr) };
        }
        if rc == -4 {
            let message = String::from_utf8_lossy(&result).into_owned();
            return Err(LeanFacultyError::HostError {
                symbol: export_name.to_owned(),
                message,
            });
        }
        if rc != 0 {
            return Err(LeanFacultyError::InvokeFailed {
                symbol: export_name.to_owned(),
                code: rc,
            });
        }
        Ok(result)
    }

    fn invoke_raw(
        &self,
        call_fn: CallFn,
        export_name: &str,
        input: &[u8],
    ) -> Result<Vec<u8>, LeanFacultyError> {
        let c_name = CString::new(export_name)
            .map_err(|_| LeanFacultyError::InvalidExportName(export_name.to_owned()))?;
        self.enter_guest_thread();

        let mut out_ptr: *mut u8 = std::ptr::null_mut();
        let mut out_len: usize = 0;
        let rc = unsafe {
            call_fn(
                c_name.as_ptr(),
                input.as_ptr(),
                input.len(),
                &mut out_ptr,
                &mut out_len,
            )
        };
        if rc == -2 {
            return Err(LeanFacultyError::UnknownExport(export_name.to_owned()));
        }
        if rc != 0 {
            if !out_ptr.is_null() {
                unsafe { (self.free_fn)(out_ptr) };
            }
            return Err(LeanFacultyError::InvokeFailed {
                symbol: export_name.to_owned(),
                code: rc,
            });
        }
        let result = if out_len == 0 || out_ptr.is_null() {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(out_ptr, out_len) }.to_vec()
        };
        if !out_ptr.is_null() {
            unsafe { (self.free_fn)(out_ptr) };
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use triblespace::core::blob::Bytes;
    use triblespace::core::capability::{
        CapabilityHandle, capability_action, capability_delegate_action,
    };
    use triblespace::core::repo::CapabilityProofStore;
    use triblespace::core::repo::pile::PileFile;
    use triblespace::prelude::blobencodings::{SimpleArchive, UnknownBlob};
    use triblespace::prelude::{BlobStorePut, TribleSet, entity};

    const ACTION_CODE_WRITE: Id = id_hex!("C8A91071BC18D437C642AA20B443B9DC");

    const HELPER_ASC: &str = r#"namespace GoalsHelper

structure GoalRow where
  id : Nat
  score : Nat

def tieOrder (a b : GoalRow) : Bool :=
  a.score < b.score || (a.score == b.score && a.id <= b.id)

def orderMode : String := "asc"

end GoalsHelper
"#;

    const HELPER_DESC: &str = r#"namespace GoalsHelper

structure GoalRow where
  id : Nat
  score : Nat

def tieOrder (a b : GoalRow) : Bool :=
  a.score < b.score || (a.score == b.score && a.id >= b.id)

def orderMode : String := "desc"

end GoalsHelper
"#;

    const ORDER_GOOD: &str = r#"import Helper

open GoalsHelper

namespace GoalsOrder

def insertBy (before : GoalRow → GoalRow → Bool) (x : GoalRow) : List GoalRow → List GoalRow
  | [] => [x]
  | y :: ys => if before x y then x :: y :: ys else y :: insertBy before x ys

def sortBy (before : GoalRow → GoalRow → Bool) : List GoalRow → List GoalRow
  | [] => []
  | x :: xs => insertBy before x (sortBy before xs)

theorem insertBy_length (before : GoalRow → GoalRow → Bool) (x : GoalRow) :
    ∀ xs, (insertBy before x xs).length = xs.length + 1
  | [] => rfl
  | y :: ys => by
    unfold insertBy
    cases before x y <;> simp [insertBy_length before x ys]

theorem sortBy_length (before : GoalRow → GoalRow → Bool) :
    ∀ xs, (sortBy before xs).length = xs.length
  | [] => rfl
  | x :: xs => by
    simp [sortBy, insertBy_length, sortBy_length before xs]

def orderGoals (xs : List GoalRow) : List GoalRow :=
  sortBy tieOrder xs

theorem orderGoals_preserves_length (xs : List GoalRow) :
    (orderGoals xs).length = xs.length :=
  sortBy_length tieOrder xs

@[export erlkonig_order_json]
def orderJson (input : String) : String :=
  let rows := [GoalRow.mk 10 2, GoalRow.mk 20 1, GoalRow.mk 30 1]
  match orderGoals rows with
  | [a, b, c] =>
      "{\"mode\":\"" ++ orderMode ++ "\",\"order\":[" ++
      toString a.id ++ "," ++ toString b.id ++ "," ++ toString c.id ++
      "],\"echo\":" ++ input ++ "}"
  | _ => "{\"error\":\"unexpected\"}"

@[export erlkonig_tag_bytes]
def tagBytes (input : ByteArray) : ByteArray :=
  let tag : UInt8 := if orderMode == "asc" then 0x41 else 0x44
  (input.push (UInt8.ofNat (input.size % 256))).push tag

end GoalsOrder
"#;

    const ORDER_BROKEN_PROOF: &str = r#"import Helper

open GoalsHelper

namespace GoalsOrder

def insertBy (before : GoalRow → GoalRow → Bool) (x : GoalRow) : List GoalRow → List GoalRow
  | [] => [x]
  | y :: ys => if before x y then x :: y :: ys else y :: insertBy before x ys

def sortBy (before : GoalRow → GoalRow → Bool) : List GoalRow → List GoalRow
  | [] => []
  | x :: xs => insertBy before x (sortBy before xs)

theorem insertBy_length (before : GoalRow → GoalRow → Bool) (x : GoalRow) :
    ∀ xs, (insertBy before x xs).length = xs.length + 1
  | [] => rfl
  | y :: ys => by
    unfold insertBy
    cases before x y <;> simp [insertBy_length before x ys]

theorem sortBy_length (before : GoalRow → GoalRow → Bool) :
    ∀ xs, (sortBy before xs).length = xs.length
  | [] => rfl
  | x :: xs => by
    simp [sortBy, insertBy_length, sortBy_length before xs]

def orderGoals (xs : List GoalRow) : List GoalRow :=
  match sortBy tieOrder xs with
  | [] => []
  | _ :: rest => rest

theorem orderGoals_preserves_length (xs : List GoalRow) :
    (orderGoals xs).length = xs.length :=
  sortBy_length tieOrder xs

@[export erlkonig_order_json]
def orderJson (_input : String) : String := "{}"

@[export erlkonig_tag_bytes]
def tagBytes (input : ByteArray) : ByteArray := input

end GoalsOrder
"#;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn put_cap(pile: &mut PileFile, invoke: &[Id], delegate: &[Id]) -> CapabilityHandle {
        let frag = entity! {
            capability_action*: invoke.iter().copied(),
            capability_delegate_action*: delegate.iter().copied(),
        };
        let set: TribleSet = frag.into();
        let h: Inline<Handle<SimpleArchive>> = pile.put(set).expect("put capability");
        h.transmute()
    }

    fn spec_for<'a>(
        helper_handle: Inline<Handle<UTF8String>>,
        order_handle: Inline<Handle<UTF8String>>,
    ) -> LeanBuildSpec<'a> {
        LeanBuildSpec {
            entry_module: "Order",
            modules: vec![
                LeanModuleSource {
                    module_name: "Helper",
                    blob_handle: helper_handle,
                },
                LeanModuleSource {
                    module_name: "Order",
                    blob_handle: order_handle,
                },
            ],
            exports: vec![
                LeanExportSpec::utf8("erlkonig_order_json"),
                LeanExportSpec::bytes("erlkonig_tag_bytes"),
            ],
        }
    }

    #[test]
    fn detect_init_signature_handles_lean_415_and_437() {
        let lean_415 =
            "LEAN_EXPORT lean_object* initialize_Order(uint8_t builtin, lean_object* w) {";
        let lean_437 = "LEAN_EXPORT lean_object* initialize_Order(uint8_t builtin) {";
        assert!(detect_init_takes_world(lean_415, "initialize_Order"));
        assert!(!detect_init_takes_world(lean_437, "initialize_Order"));
    }

    #[test]
    fn load_verified_bytes_rejects_mismatched_digest_before_staging() {
        let inputs = CapabilityResource::new([7u8; 32]);
        let wrong = CapabilityResource::new([8u8; 32]);
        let err = LoadedLeanFaculty::load_verified_bytes(inputs, wrong, b"not-a-dylib");
        assert!(matches!(
            err,
            Err(LeanFacultyError::ArtifactMismatch { .. })
        ));
    }

    #[test]
    fn spec_validation_rejects_traversal_and_bad_identifiers() {
        let dummy = Inline::<Handle<UTF8String>>::new([0u8; 32]);
        let bad_mod = LeanBuildSpec {
            entry_module: "../Escape",
            modules: vec![LeanModuleSource {
                module_name: "../Escape",
                blob_handle: dummy,
            }],
            exports: vec![LeanExportSpec::utf8("ok_sym")],
        };
        assert!(matches!(
            build_input_resource("4.37.1", "aarch64-macos", &bad_mod),
            Err(LeanFacultyError::InvalidSpec(_))
        ));

        let bad_sym = LeanBuildSpec {
            entry_module: "Order",
            modules: vec![LeanModuleSource {
                module_name: "Order",
                blob_handle: dummy,
            }],
            exports: vec![LeanExportSpec::utf8("bad;system(0)")],
        };
        assert!(matches!(
            build_input_resource("4.37.1", "aarch64-macos", &bad_sym),
            Err(LeanFacultyError::InvalidSpec(_))
        ));
    }

    #[test]
    fn lean_capability_compile_immutable_load_hotswap_and_cold_reload() {
        let tc = LeanToolchain::discover()
            .expect("Lean 4 toolchain must be installed to run native Lean faculty loader test");
        let tmp = tempfile::tempdir().expect("tempdir");
        let pile_path = tmp.path().join("lean_faculty.pile");
        fs::File::create(&pile_path).unwrap();

        let k_root = key(11);
        let k_release = key(12);
        let k_author = key(13);
        let k_builder = key(14);
        let k_host = key(15);
        let trust = [k_root.verifying_key()];
        let one = NonZeroUsize::new(1).unwrap();

        let (h_ha, h_hd, h_og, h_ob) = {
            let mut pile = PileFile::open(&pile_path).unwrap();
            let h_ha: Inline<Handle<UTF8String>> = pile.put(HELPER_ASC.to_owned()).unwrap();
            let h_hd: Inline<Handle<UTF8String>> = pile.put(HELPER_DESC.to_owned()).unwrap();
            let h_og: Inline<Handle<UTF8String>> = pile.put(ORDER_GOOD.to_owned()).unwrap();
            let h_ob: Inline<Handle<UTF8String>> = pile.put(ORDER_BROKEN_PROOF.to_owned()).unwrap();
            let col_res = CapabilityResource::new(*blake3::hash(b"code-col").as_bytes());
            let cap_write = put_cap(&mut pile, &[ACTION_CODE_WRITE], &[]);
            pile.insert_proof(CapabilityProof::new(
                col_res,
                &k_root,
                cap_write,
                k_author.verifying_key(),
            ))
            .unwrap();
            pile.flush().unwrap();
            pile.close().unwrap();
            (h_ha, h_hd, h_og, h_ob)
        };

        // 1. Collection WRITE alone refuses COMPILE before running lean.
        let spec_a = spec_for(h_ha, h_og);
        {
            let mut pile = PileFile::open(&pile_path).unwrap();
            pile.refresh().unwrap();
            let reader = pile.snapshot_replayed();
            let r1 = compile_authorized(
                &reader,
                &tc,
                &trust,
                k_author.verifying_key(),
                one,
                &spec_a,
                &tmp.path().join("build_denied"),
            );
            assert!(matches!(
                r1,
                Err(LeanFacultyError::CompileRefused(QuorumOutcome::Unmet))
            ));
            assert!(!tmp.path().join("build_denied").exists());
            drop(reader);
            pile.close().unwrap();
        }

        // 2. Exact-input COMPILE builds & proves Rev A; missing LOAD refuses dlopen.
        let inputs_a = build_input_resource(&tc.version, &tc.target_triple, &spec_a).unwrap();
        {
            let mut pile = PileFile::open(&pile_path).unwrap();
            let cap_c = put_cap(&mut pile, &[ACTION_FACULTY_COMPILE], &[]);
            pile.insert_proof(CapabilityProof::new(
                inputs_a,
                &k_root,
                cap_c,
                k_builder.verifying_key(),
            ))
            .unwrap();
            pile.flush().unwrap();
            pile.close().unwrap();
        }
        let build_dir_a = tmp.path().join("build_revA");
        let art_a = {
            let mut pile = PileFile::open(&pile_path).unwrap();
            pile.refresh().unwrap();
            let reader = pile.snapshot_replayed();
            let compiled = compile_authorized(
                &reader,
                &tc,
                &trust,
                k_builder.verifying_key(),
                one,
                &spec_a,
                &build_dir_a,
            )
            .expect("Rev A compile must succeed");
            drop(reader);
            pile.close().unwrap();
            compiled
        };
        assert_eq!(art_a.build_inputs, inputs_a);

        // Persist Rev A artifact bytes into the pile and DELETE the entire build directory.
        let blob_a: Inline<Handle<UnknownBlob>> = {
            let mut pile = PileFile::open(&pile_path).unwrap();
            let h = pile.put(Bytes::from(art_a.bytes.clone())).unwrap();
            pile.flush().unwrap();
            pile.close().unwrap();
            h
        };
        fs::remove_dir_all(&build_dir_a).unwrap();

        // Missing LOAD grant must refuse.
        {
            let mut pile = PileFile::open(&pile_path).unwrap();
            pile.refresh().unwrap();
            let reader = pile.snapshot_replayed();
            let raw_a: Bytes = reader.get(blob_a).unwrap();
            let load_err = LoadedLeanFaculty::load_authorized(
                &reader,
                &trust,
                k_host.verifying_key(),
                one,
                inputs_a,
                &raw_a,
            );
            assert!(matches!(
                load_err,
                Err(LeanFacultyError::LoadRefused(QuorumOutcome::Unmet))
            ));
            drop(reader);
            pile.close().unwrap();
        }

        // 3. 1-hop delegated LOAD (K_root -> K_release -> K_host) loads Rev A from pile bytes alone.
        {
            let mut pile = PileFile::open(&pile_path).unwrap();
            let cap_del = put_cap(&mut pile, &[], &[ACTION_FACULTY_LOAD]);
            let cap_inv = put_cap(&mut pile, &[ACTION_FACULTY_LOAD], &[]);
            let p1 = CapabilityProof::new(
                art_a.artifact_resource,
                &k_root,
                cap_del,
                k_release.verifying_key(),
            );
            let p2 = p1
                .delegate(&k_release, cap_inv, k_host.verifying_key())
                .unwrap();
            pile.insert_proof(p2).unwrap();
            pile.flush().unwrap();
            pile.close().unwrap();
        }
        let rev_a = {
            let mut pile = PileFile::open(&pile_path).unwrap();
            pile.refresh().unwrap();
            let reader = pile.snapshot_replayed();
            let raw_a: Bytes = reader.get(blob_a).unwrap();
            let loaded = LoadedLeanFaculty::load_authorized(
                &reader,
                &trust,
                k_host.verifying_key(),
                one,
                inputs_a,
                &raw_a,
            )
            .expect("delegated LOAD of Rev A from pile must succeed");
            drop(reader);
            pile.close().unwrap();
            loaded
        };

        // On macOS, verify the staged .dylib is genuinely immutable (write attempt fails with EPERM/PermissionDenied).
        #[cfg(target_os = "macos")]
        {
            let write_attempt = fs::OpenOptions::new().write(true).open(rev_a.staged_path());
            assert!(
                write_attempt.is_err(),
                "staged macOS .dylib must reject writable opens"
            );
        }

        // On Linux, verify the staged memfd carries all four seals and rejects writes with EPERM.
        #[cfg(target_os = "linux")]
        {
            let fd = rev_a.staged_fd();
            let expected_seals =
                libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
            let actual_seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
            assert!(
                actual_seals >= 0 && (actual_seals & expected_seals) == expected_seals,
                "staged Linux memfd missing expected seals: got {actual_seals:#x}, expected {expected_seals:#x}"
            );
            let byte = [0u8; 1];
            let wr = unsafe { libc::write(fd, byte.as_ptr().cast::<c_void>(), byte.len()) };
            assert_eq!(wr, -1, "write to sealed Linux memfd must fail");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM),
                "write to sealed Linux memfd must fail with EPERM"
            );
        }

        let json_a = rev_a
            .call_json("erlkonig_order_json", &serde_json::json!({"ws": "A"}))
            .expect("call_json Rev A");
        assert_eq!(json_a["mode"], "asc");
        assert_eq!(json_a["order"], serde_json::json!([20, 30, 10]));
        assert_eq!(json_a["echo"]["ws"], "A");

        let bytes_a = rev_a
            .call_bytes("erlkonig_tag_bytes", &[1, 2, 3])
            .expect("call_bytes Rev A");
        assert_eq!(bytes_a, vec![1, 2, 3, 3, 0x41]);

        assert!(matches!(
            rev_a.call_utf8("nonexistent_export", "{}"),
            Err(LeanFacultyError::UnknownExport(_))
        ));

        // 4. Transitive dependency mutation (Helper.lean changed, Order.lean identical) invalidates Rev A COMPILE grant.
        let spec_c = spec_for(h_hd, h_og);
        {
            let mut pile = PileFile::open(&pile_path).unwrap();
            pile.refresh().unwrap();
            let reader = pile.snapshot_replayed();
            let r4 = compile_authorized(
                &reader,
                &tc,
                &trust,
                k_builder.verifying_key(),
                one,
                &spec_c,
                &tmp.path().join("build_dep_mut"),
            );
            assert!(matches!(
                r4,
                Err(LeanFacultyError::CompileRefused(QuorumOutcome::Unmet))
            ));
            drop(reader);
            pile.close().unwrap();
        }

        // 4b. Unauthorized self-delegation from an invoke-only COMPILE grant is refused.
        {
            let mut pile = PileFile::open(&pile_path).unwrap();
            pile.refresh().unwrap();
            let builder_proof = {
                let reader = pile.snapshot_replayed();
                reader
                    .proofs()
                    .unwrap()
                    .map(Result::unwrap)
                    .find(|p| p.resource() == inputs_a && p.leaf_key() == k_builder.verifying_key())
                    .expect("builder proof")
            };
            let cap_c_inv = put_cap(&mut pile, &[ACTION_FACULTY_COMPILE], &[]);
            let bad_del = builder_proof
                .delegate(&k_builder, cap_c_inv, k_author.verifying_key())
                .unwrap();
            pile.insert_proof(bad_del).unwrap();
            pile.flush().unwrap();
            let reader = pile.snapshot_replayed();
            let outcome = decide_capability_quorum(
                &reader,
                &trust,
                k_author.verifying_key(),
                inputs_a,
                ACTION_FACULTY_COMPILE,
                one,
            )
            .unwrap();
            assert_eq!(outcome, QuorumOutcome::Unmet);
            drop(reader);
            pile.close().unwrap();
        }

        // 5. Authorized Rev B with broken proof is rejected by Lean before any artifact exists.
        let spec_b = spec_for(h_ha, h_ob);
        let inputs_b = build_input_resource(&tc.version, &tc.target_triple, &spec_b).unwrap();
        {
            let mut pile = PileFile::open(&pile_path).unwrap();
            let cap_c = put_cap(&mut pile, &[ACTION_FACULTY_COMPILE], &[]);
            pile.insert_proof(CapabilityProof::new(
                inputs_b,
                &k_root,
                cap_c,
                k_builder.verifying_key(),
            ))
            .unwrap();
            pile.flush().unwrap();
            pile.close().unwrap();
        }
        {
            let mut pile = PileFile::open(&pile_path).unwrap();
            pile.refresh().unwrap();
            let reader = pile.snapshot_replayed();
            let r5 = compile_authorized(
                &reader,
                &tc,
                &trust,
                k_builder.verifying_key(),
                one,
                &spec_b,
                &tmp.path().join("build_revB"),
            );
            assert!(matches!(
                r5,
                Err(LeanFacultyError::LeanCompileFailed { .. })
            ));
            drop(reader);
            pile.close().unwrap();
        }

        // 6. Authorize Rev C (Helper_desc + unchanged Order_good), hot-swap concurrently with pinned Rev A across OS threads!
        let inputs_c = build_input_resource(&tc.version, &tc.target_triple, &spec_c).unwrap();
        {
            let mut pile = PileFile::open(&pile_path).unwrap();
            let cap_c = put_cap(&mut pile, &[ACTION_FACULTY_COMPILE], &[]);
            pile.insert_proof(CapabilityProof::new(
                inputs_c,
                &k_root,
                cap_c,
                k_builder.verifying_key(),
            ))
            .unwrap();
            pile.flush().unwrap();
            pile.close().unwrap();
        }
        let art_c = {
            let mut pile = PileFile::open(&pile_path).unwrap();
            pile.refresh().unwrap();
            let reader = pile.snapshot_replayed();
            let compiled = compile_authorized(
                &reader,
                &tc,
                &trust,
                k_builder.verifying_key(),
                one,
                &spec_c,
                &tmp.path().join("build_revC"),
            )
            .expect("Rev C compile must succeed");
            drop(reader);
            pile.close().unwrap();
            compiled
        };
        {
            let mut pile = PileFile::open(&pile_path).unwrap();
            let cap_l = put_cap(&mut pile, &[ACTION_FACULTY_LOAD], &[]);
            pile.insert_proof(CapabilityProof::new(
                art_c.artifact_resource,
                &k_root,
                cap_l,
                k_host.verifying_key(),
            ))
            .unwrap();
            pile.flush().unwrap();
            pile.close().unwrap();
        }

        // 7. Tampered 1-byte negative control refused before dlopen.
        let mut bad_bytes = art_c.bytes.clone();
        bad_bytes[0] ^= 0xFF;
        {
            let mut pile = PileFile::open(&pile_path).unwrap();
            pile.refresh().unwrap();
            let reader = pile.snapshot_replayed();
            let tampered_err = LoadedLeanFaculty::load_authorized(
                &reader,
                &trust,
                k_host.verifying_key(),
                one,
                inputs_c,
                &bad_bytes,
            );
            assert!(matches!(
                tampered_err,
                Err(LeanFacultyError::LoadRefused(QuorumOutcome::Unmet))
            ));
            drop(reader);
            pile.close().unwrap();
        }

        // Load Rev C and run Rev A + Rev C concurrently across 4 freshly spawned OS threads.
        let rev_c = {
            let mut pile = PileFile::open(&pile_path).unwrap();
            pile.refresh().unwrap();
            let reader = pile.snapshot_replayed();
            let loaded = LoadedLeanFaculty::load_authorized(
                &reader,
                &trust,
                k_host.verifying_key(),
                one,
                inputs_c,
                &art_c.bytes,
            )
            .expect("Rev C load must succeed");
            drop(reader);
            pile.close().unwrap();
            loaded
        };

        let mut joins = Vec::new();
        for tid in 0..4usize {
            let a = Arc::clone(&rev_a);
            let c = Arc::clone(&rev_c);
            joins.push(std::thread::spawn(move || {
                let ja = a
                    .call_json("erlkonig_order_json", &serde_json::json!({"t": tid}))
                    .unwrap();
                let jc = c
                    .call_json("erlkonig_order_json", &serde_json::json!({"t": tid}))
                    .unwrap();
                assert_eq!(ja["mode"], "asc");
                assert_eq!(ja["order"], serde_json::json!([20, 30, 10]));
                assert_eq!(jc["mode"], "desc");
                assert_eq!(jc["order"], serde_json::json!([30, 20, 10]));
                assert_eq!(
                    a.call_bytes("erlkonig_tag_bytes", &[tid as u8]).unwrap(),
                    vec![tid as u8, 1, 0x41]
                );
                assert_eq!(
                    c.call_bytes("erlkonig_tag_bytes", &[tid as u8]).unwrap(),
                    vec![tid as u8, 1, 0x44]
                );
            }));
        }
        for j in joins {
            j.join().expect("worker thread must succeed");
        }

        // Drop Rev A and load Rev C again on a freshly spawned OS thread:
        // - verifies non-initial OS threads initialize Lean's thread-local heap
        //   before running `initialize_<Mod>` (no SIGSEGV across threads);
        // - on Linux, verifies dropping Rev A does not let the kernel reuse
        //   Rev A's memfd fd number and trick glibc `dlopen("/proc/self/fd/N")`
        //   into silently returning Rev A's stale handle.
        #[cfg(target_os = "linux")]
        let fd_a = rev_a.staged_fd();
        #[cfg(target_os = "macos")]
        let path_a = rev_a.staged_path().to_path_buf();
        #[cfg(target_os = "macos")]
        let path_c = rev_c.staged_path().to_path_buf();

        drop(rev_a);
        #[cfg(target_os = "macos")]
        assert!(
            !path_a.exists(),
            "Drop must clear UF_IMMUTABLE and remove staged Rev A dylib"
        );

        let art_c_bytes = art_c.bytes.clone();
        let art_c_res = art_c.artifact_resource;
        let rev_c_fresh_thread = std::thread::spawn(move || {
            let loaded = LoadedLeanFaculty::load_verified_bytes(inputs_c, art_c_res, &art_c_bytes)
                .expect("load Rev C on fresh OS thread after dropping Rev A must succeed");
            #[cfg(target_os = "linux")]
            assert_ne!(
                loaded.staged_fd(),
                fd_a,
                "pinned Linux memfd must prevent fd reuse after dropping Rev A"
            );
            let jc = loaded
                .call_json("erlkonig_order_json", &serde_json::json!({"fresh": true}))
                .expect("call_json on fresh-thread Rev C");
            assert_eq!(jc["mode"], "desc");
            assert_eq!(jc["order"], serde_json::json!([30, 20, 10]));
            loaded
        })
        .join()
        .expect("fresh-thread load + call must succeed");

        drop(rev_c);
        drop(rev_c_fresh_thread);
        #[cfg(target_os = "macos")]
        assert!(
            !path_c.exists(),
            "Drop must clear UF_IMMUTABLE and remove staged Rev C dylib"
        );
    }
}
