//! Cross-platform (macOS `.dylib` and Linux `.so`) capability-gated Lean 4
//! faculty compiler (Goal `b246c8b1`).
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
//! The resulting artifact exposes the language-neutral faculty C ABI and is
//! loaded by [`crate::faculty_artifact`].

use std::fs;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::Command;

use ed25519_dalek::VerifyingKey;
use triblespace::core::capability::{CapabilityResource, QuorumOutcome};
use triblespace::core::repo::CapabilityProofRead;
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::{BlobStoreGet, Inline, View};

use crate::faculty_artifact::{
    ACTION_FACULTY_COMPILE, LeanExportKind, LeanExportSpec, LeanFacultyError, artifact_resource,
    decide_capability_quorum,
};

const BUILD_INPUT_DOMAIN: &[u8] = b"lean-faculty-build-inputs-v3\0";
const SOURCE_BUNDLE_MAGIC: &[u8; 5] = b"ELSB\x01";
const LOCAL_CACHE_KEY_DOMAIN: &[u8] = b"erlkonig-lean-local-cache-v1\0";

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
        Ok(Self {
            lean_bin,
            prefix,
            version,
            target_triple: crate::HOST_TARGET.to_owned(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::faculty_artifact::{ACTION_FACULTY_LOAD, LoadedLeanFaculty};
    use ed25519_dalek::SigningKey;
    use std::sync::Arc;
    use triblespace::core::blob::Bytes;
    use triblespace::core::capability::CapabilityProof;
    use triblespace::core::capability::{
        CapabilityHandle, capability_action, capability_delegate_action,
    };
    use triblespace::core::repo::CapabilityProofStore;
    use triblespace::core::repo::pile::PileFile;
    use triblespace::macros::id_hex;
    use triblespace::prelude::Id;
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
