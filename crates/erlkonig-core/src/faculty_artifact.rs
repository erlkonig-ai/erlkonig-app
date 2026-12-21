//! Language-neutral faculty artifact ABI and content-addressed,
//! capability-gated, immutable artifact loader (Goal `b246c8b1`).
//!
//! Faculty guests are compiled elsewhere (Lean 4 module graphs in
//! [`crate::lean_faculty`], Rust `cdylib`s in [`crate::rust_faculty`]); this
//! module loads any of them. Every faculty artifact exposes the same plain C ABI:
//! - `erlkonig_faculty_abi_version() -> u32` (`1`)
//! - `erlkonig_faculty_init(init_runtime: i32) -> i32`
//! - `erlkonig_faculty_thread_init()` / `erlkonig_faculty_thread_finalize()`
//! - `erlkonig_faculty_call_utf8(name, in_ptr, in_len, out_ptr, out_len) -> i32`
//! - `erlkonig_faculty_call_bytes(name, in_ptr, in_len, out_ptr, out_len) -> i32`
//! - `erlkonig_faculty_free(ptr)`
//!
//! At load time, `LoadedFaculty` verifies the exact `CapabilityResource`
//! bound to both the canonical build inputs and the artifact bytes, stages the
//! bytes into a kernel-enforced immutable artifact (`memfd_create` +
//! `F_SEAL_WRITE` on Linux; private `0700` dir + `O_EXCL` + `0500` +
//! `UF_IMMUTABLE` on macOS APFS), re-verifies the digest through the sealed file
//! descriptor, and loads it with `dlopen(RTLD_NOW | RTLD_LOCAL)` so multiple
//! revisions of the same faculty can coexist safely during live hot-swap.
//!
//! Guests that link `libleanshared` ([`FacultyGuestRuntime::Lean`]) additionally
//! get the shared Lean runtime support kept here: process-global runtime init
//! under `RUNTIME_INIT_LOCK` and per-thread init via `LeanThreadGuard`.

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fmt;
#[cfg(target_os = "macos")]
use std::fs;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::num::NonZeroUsize;
use std::os::fd::AsRawFd;
#[cfg(target_os = "macos")]
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ed25519_dalek::VerifyingKey;
use triblespace::core::capability::{
    CapabilityProof, CapabilityRequest, CapabilityResource, QuorumOutcome, capability_quorum_decide,
};
use triblespace::core::repo::CapabilityProofRead;
use triblespace::macros::id_hex;
use triblespace::prelude::{BlobStoreGet, Id};

/// Capability action authorizing compilation of exact faculty source inputs
/// (Lean module graphs and Rust guest crates alike).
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
pub const FACULTY_ABI_VERSION: u32 = 2;

// The "lean-" bytes are kept for identity: published artifact digests depend on them.
const ARTIFACT_DOMAIN: &[u8] = b"lean-faculty-artifact-v1\0";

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

/// Errors produced while discovering Lean, verifying capabilities, compiling
/// Lean sources, or staging, loading, or invoking any faculty artifact.
#[derive(Debug)]
pub enum FacultyError {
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

impl fmt::Display for FacultyError {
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
            Self::ModuleInitFailed(code) => {
                write!(f, "faculty module initialization failed ({code})")
            }
            Self::InvalidExportName(name) => write!(f, "invalid export name: {name}"),
            Self::UnknownExport(name) => write!(f, "unknown exported faculty symbol: {name}"),
            Self::InvokeFailed { symbol, code } => {
                write!(f, "faculty export {symbol} invocation failed (code {code})")
            }
            Self::HostError { symbol, message } => {
                write!(f, "faculty host export {symbol} error: {message}")
            }
            Self::InvalidUtf8Output(err) => {
                write!(f, "faculty utf8 export returned invalid UTF-8: {err}")
            }
            Self::JsonCodec(err) => write!(f, "faculty JSON codec error: {err}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
        }
    }
}

impl std::error::Error for FacultyError {}

impl From<std::io::Error> for FacultyError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// Calling convention of an exported faculty entrypoint (for Lean guests, an
/// `@[export <symbol>]` def).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FacultyExportKind {
    /// `def f (input : String) : String`
    Utf8,
    /// `def f (input : ByteArray) : ByteArray`
    Bytes,
    /// `def f (input : ByteArray) : IO ByteArray` (with zero-JSON host callback vtable)
    HostBytes,
}

impl FacultyExportKind {
    pub(crate) fn tag(self) -> &'static [u8] {
        match self {
            Self::Utf8 => b"utf8",
            Self::Bytes => b"bytes",
            Self::HostBytes => b"host_bytes",
        }
    }
}

/// One exported symbol included in the compiled faculty's static dispatch table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FacultyExportSpec {
    pub symbol: String,
    pub kind: FacultyExportKind,
}

impl FacultyExportSpec {
    pub fn utf8(symbol: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            kind: FacultyExportKind::Utf8,
        }
    }

    pub fn bytes(symbol: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            kind: FacultyExportKind::Bytes,
        }
    }

    pub fn host_bytes(symbol: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            kind: FacultyExportKind::HostBytes,
        }
    }
}

/// Output of an authorized compilation (Lean or Rust), ready to be persisted as
/// a blob in a pile.
#[derive(Debug, Clone)]
pub struct CompiledArtifact {
    pub build_inputs: CapabilityResource,
    pub artifact_resource: CapabilityResource,
    pub artifact_blake3: [u8; 32],
    pub bytes: Vec<u8>,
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
) -> Result<QuorumOutcome, FacultyError>
where
    R: CapabilityProofRead + BlobStoreGet,
{
    let proofs: Vec<CapabilityProof> = reader
        .proofs()
        .map_err(|e| FacultyError::CapabilityRead(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| FacultyError::CapabilityRead(e.to_string()))?;
    Ok(capability_quorum_decide(
        reader,
        proofs.iter(),
        trust_roots.iter().copied(),
        subject,
        CapabilityRequest::new(resource, action),
        threshold,
    ))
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
) -> Result<StagedArtifact, FacultyError> {
    use std::os::fd::FromRawFd;

    let name = CString::new("erlkonig-lean-faculty").unwrap();
    let raw_fd =
        unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if raw_fd < 0 {
        return Err(FacultyError::ImmutableStageFailed(format!(
            "memfd_create failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let mut file = unsafe { File::from_raw_fd(raw_fd) };
    file.write_all(bytes)?;
    file.flush()?;

    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
        return Err(FacultyError::ImmutableStageFailed(format!(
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
        return Err(FacultyError::ArtifactMismatch {
            expected: expected_artifact,
            actual,
        });
    }

    let raw_fd = file.as_raw_fd();
    let dlopen_path = CString::new(format!("/proc/self/fd/{raw_fd}"))
        .map_err(|e| FacultyError::ImmutableStageFailed(e.to_string()))?;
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
) -> Result<StagedArtifact, FacultyError> {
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
                FacultyError::ImmutableStageFailed(format!(
                    "failed to create 0700 staging dir {}: {e}",
                    stage_dir.display()
                ))
            })?;
    }

    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let art_hex = hex::encode(&expected_artifact.as_bytes()[..8]);
    let staged_path = stage_dir.join(format!("faculty-{art_hex}-{seq}.dylib"));
    let c_path = CString::new(staged_path.as_os_str().as_bytes())
        .map_err(|e| FacultyError::ImmutableStageFailed(e.to_string()))?;

    let raw_fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_CREAT | libc::O_EXCL | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if raw_fd < 0 {
        return Err(FacultyError::ImmutableStageFailed(format!(
            "open(O_EXCL) {} failed: {}",
            staged_path.display(),
            std::io::Error::last_os_error()
        )));
    }
    let mut file = unsafe { File::from_raw_fd(raw_fd) };
    file.write_all(bytes)?;
    file.sync_all()?;

    if unsafe { libc::fchmod(file.as_raw_fd(), 0o500) } != 0 {
        return Err(FacultyError::ImmutableStageFailed(format!(
            "fchmod(0500) failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    if unsafe { libc::fchflags(file.as_raw_fd(), libc::UF_IMMUTABLE) } != 0 {
        return Err(FacultyError::ImmutableStageFailed(format!(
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
        return Err(FacultyError::ArtifactMismatch {
            expected: expected_artifact,
            actual,
        });
    }

    // Confirm path still refers to the exact immutable inode we verified.
    let fd_meta = file.metadata()?;
    let path_meta = fs::symlink_metadata(&staged_path)?;
    if fd_meta.dev() != path_meta.dev() || fd_meta.ino() != path_meta.ino() {
        return Err(FacultyError::ImmutableStageFailed(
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

unsafe fn load_symbol<T>(handle: *mut c_void, name: &'static str) -> Result<T, FacultyError> {
    let c_name = CString::new(name).unwrap();
    let ptr = unsafe { libc::dlsym(handle, c_name.as_ptr()) };
    if ptr.is_null() {
        return Err(FacultyError::MissingSymbol(name));
    }
    Ok(unsafe { std::mem::transmute_copy(&ptr) })
}

/// A live, verified faculty revision (Lean or native) loaded into the current
/// host process with `RTLD_NOW | RTLD_LOCAL`.
///
/// Wrap in `Arc<LoadedFaculty>` so in-flight tool calls pin their revision
/// while the workspace's active slot hot-swaps to a newer revision.
///
/// Note: `dlclose` is intentionally omitted because Lean module initializers
/// register persistent static constants inside `libleanshared`.
pub struct LoadedFaculty {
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
unsafe impl Send for LoadedFaculty {}
unsafe impl Sync for LoadedFaculty {}

impl fmt::Debug for LoadedFaculty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoadedFaculty")
            .field("build_inputs", &hex::encode(self.build_inputs.as_bytes()))
            .field(
                "artifact_resource",
                &hex::encode(self.artifact_resource.as_bytes()),
            )
            .field("artifact_blake3", &hex::encode(self.artifact_blake3))
            .finish()
    }
}

impl LoadedFaculty {
    /// Capability-gated load of a compiled faculty artifact from bytes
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
    ) -> Result<Arc<Self>, FacultyError>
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
            return Err(FacultyError::LoadRefused(decision));
        }
        Self::load_verified_bytes(build_inputs, art_res, artifact_bytes)
    }

    /// Stage and load bytes whose `artifact_resource` has already been authorized.
    pub fn load_verified_bytes(
        build_inputs: CapabilityResource,
        expected_artifact_resource: CapabilityResource,
        artifact_bytes: &[u8],
    ) -> Result<Arc<Self>, FacultyError> {
        let actual = artifact_resource(build_inputs, artifact_bytes);
        if actual != expected_artifact_resource {
            return Err(FacultyError::ArtifactMismatch {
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
            return Err(FacultyError::DlopenFailed(dlerror_string()));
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
        if abi_ver != 1 && abi_ver != FACULTY_ABI_VERSION {
            return Err(FacultyError::AbiVersionMismatch {
                expected: FACULTY_ABI_VERSION,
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
                    return Err(FacultyError::ModuleInitFailed(rc));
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
                    return Err(FacultyError::ModuleInitFailed(rc));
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
    pub fn export_kind(&self, export_name: &str) -> Option<FacultyExportKind> {
        let kind_fn = self.export_kind_fn?;
        let c_name = CString::new(export_name).ok()?;
        match unsafe { kind_fn(c_name.as_ptr()) } {
            1 => Some(FacultyExportKind::Utf8),
            2 => Some(FacultyExportKind::Bytes),
            3 => Some(FacultyExportKind::HostBytes),
            _ => None,
        }
    }

    /// Invoke an exported UTF-8 entrypoint (`String -> String` in a Lean guest).
    pub fn call_utf8(&self, export_name: &str, input: &str) -> Result<String, FacultyError> {
        let out_bytes = self.invoke_raw(self.call_utf8_fn, export_name, input.as_bytes())?;
        String::from_utf8(out_bytes).map_err(FacultyError::InvalidUtf8Output)
    }

    /// Invoke an exported UTF-8 entrypoint with JSON input and output.
    pub fn call_json(
        &self,
        export_name: &str,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, FacultyError> {
        let encoded = serde_json::to_string(input).map_err(FacultyError::JsonCodec)?;
        let raw = self.call_utf8(export_name, &encoded)?;
        serde_json::from_str(&raw).map_err(FacultyError::JsonCodec)
    }

    /// Invoke an exported bytes entrypoint (`ByteArray -> ByteArray` in a Lean guest).
    pub fn call_bytes(&self, export_name: &str, input: &[u8]) -> Result<Vec<u8>, FacultyError> {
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
    ///   caller's `Arc<LoadedFaculty>` pin, and the image is never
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
    ) -> Result<Vec<u8>, FacultyError>
    where
        F: FnMut(u32, &[u8]) -> Result<Vec<u8>, String>,
    {
        let call_host_fn = self.call_host_fn.ok_or(FacultyError::AbiVersionMismatch {
            expected: FACULTY_ABI_VERSION,
            actual: 1,
        })?;
        let c_name = CString::new(export_name)
            .map_err(|_| FacultyError::InvalidExportName(export_name.to_owned()))?;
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
            return Err(FacultyError::UnknownExport(export_name.to_owned()));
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
            return Err(FacultyError::HostError {
                symbol: export_name.to_owned(),
                message,
            });
        }
        if rc != 0 {
            return Err(FacultyError::InvokeFailed {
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
    ) -> Result<Vec<u8>, FacultyError> {
        let c_name = CString::new(export_name)
            .map_err(|_| FacultyError::InvalidExportName(export_name.to_owned()))?;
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
            return Err(FacultyError::UnknownExport(export_name.to_owned()));
        }
        if rc != 0 {
            if !out_ptr.is_null() {
                unsafe { (self.free_fn)(out_ptr) };
            }
            return Err(FacultyError::InvokeFailed {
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
