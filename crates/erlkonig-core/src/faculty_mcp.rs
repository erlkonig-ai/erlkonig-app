//! Host-owned workspace substrate MCP tools for inspecting, compiling,
//! publishing, pinning, rolling back, and withdrawing loaded Lean 4 and native
//! Rust faculties over live Streamable HTTP MCP (`b246c8b1`).
//!
//! These tools belong strictly to the host substrate (never overridable by
//! loaded faculties) and enforce host trust consent (`trusted_faculty_collections`)
//! and collection WRITE admission BEFORE invoking `lean`, `rustc`, or `cc`.

#[cfg(test)]
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use faculties::mcp::{self, Bytes, Tool};
use faculties::out::Out;
use faculties::storage::Storage;
use serde::Deserialize;
use serde_json::{Value, json};
use triblespace::core::blob::IntoBlob;
use triblespace::core::collection::{
    Collection, CollectionHandle, CollectionSnapshotExt,
};
use triblespace::core::metadata;
use triblespace::core::query::register::{ObservationOrder, maximal};
use triblespace::core::repo::{BlobStoreGet, SnapshotSource, StorageFlush};
use triblespace::prelude::*;

use crate::faculty_artifact::FacultyExportSpec;
use crate::lean_faculty::{
    LeanBuildSpec, LeanModuleSource, LeanToolchain, OwnedLeanSourceBundle, build_input_resource,
    compile_verified_sources, source_bundle_digest,
};
use crate::loaded_faculty::{
    self, ArtifactPublish, FACULTY_SCOPE_ID, FACULTY_SELECTION_SCOPE_ID, FacultyToolRevision,
    SourceBundlePublish, TOOL_REVISION_TAG, TOOL_SELECTION_TAG, active_workspace_tools,
    publish_tool_revision_with_bundle, select_workspace_tool,
    select_workspace_tool_pinned_with_source,
};
use crate::rust_faculty::{
    self, OwnedRustSourceBundle, RustBuildSpec, RustDepKit, RustSourceFile, RustToolchain,
};
use crate::workspace;

#[cfg(test)]
thread_local! {
    static COMPILE_PUBLISH_INVOCATIONS: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_compile_publish_invocations() {
    COMPILE_PUBLISH_INVOCATIONS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn compile_publish_invocations() -> usize {
    COMPILE_PUBLISH_INVOCATIONS.with(Cell::get)
}

#[cfg(test)]
fn record_compile_publish_invocation() {
    COMPILE_PUBLISH_INVOCATIONS.with(|c| c.set(c.get() + 1));
}

pub(crate) const FACULTY_LIST: Tool = Tool {
    name: "faculty_list",
    description: "Inspect loaded workspace faculty tools, host trust consent, available host-registered Rust dependency kits, active revisions, and all stored tool revisions (including historical revisions available for rollback) in this workspace's routed faculty collections. Pass optional revision (32-hex) to inspect one exact revision including its full input_schema and stored source ('view source'). Read-only; works on shared read-only faculty collections without executing any native code.",
    input_schema: r#"{"type":"object","properties":{"revision":{"type":"string","pattern":"^[0-9A-Fa-f]{32}$"}},"additionalProperties":false}"#,
};

pub(crate) const FACULTY_COMPILE_PUBLISH: Tool = Tool {
    name: "faculty_compile_publish",
    description: "Compile one or more Lean 4 modules (language='lean', default when modules/entry_module are given) OR a native Rust guest crate (either inline/Code crate_root+files+tools, OR manifest={repo,path}+revisions reading [package.metadata.erlkonig] from Code and resolving standard tool schemas from the running host's NativeFaculties) and publish the resulting content-addressed native faculty tool revision(s) into this workspace's faculty collection. Requires the workspace's faculty collection to be BOTH host-trusted (via config_set_trusted_faculty_collection) AND WRITE-admitted before reading Code or invoking Lean, rustc, or the C compiler. Failed proofs or compilation errors publish nothing and leave active revisions serving undisturbed. Omitted activate defaults to false in manifest mode (so optional/write roles are never silently pinned) and true in inline Lean/Rust mode. Publishing with activate=false requires a workspace faculty-selection role (without one, maximal published revisions in faculty are immediately active; add faculty-selection or pass activate=true explicitly); when activate=true and the workspace also routes a host-trusted writable faculty-selection collection, updates the workspace selection pin atomically after publication.",
    input_schema: r#"{"type":"object","properties":{"language":{"type":"string","enum":["lean","rust"]},"entry_module":{"type":"string","minLength":1},"modules":{"type":"array","minItems":1,"items":{"type":"object","properties":{"module_name":{"type":"string","minLength":1},"source":{"type":"string","minLength":1},"code":{"type":"object","properties":{"repo":{"type":"string","minLength":1},"revision":{"type":"string","minLength":1},"path":{"type":"string","minLength":1}},"required":["repo","revision","path"],"additionalProperties":false}},"required":["module_name"],"additionalProperties":false}},"crate_root":{"type":"string","minLength":1},"files":{"type":"array","minItems":1,"items":{"type":"object","properties":{"path":{"type":"string","minLength":1},"source":{"type":"string","minLength":1},"code":{"type":"object","properties":{"repo":{"type":"string","minLength":1},"revision":{"type":"string","minLength":1},"path":{"type":"string","minLength":1}},"required":["repo","revision","path"],"additionalProperties":false}},"required":["path"],"additionalProperties":false}},"kit":{"type":"string","minLength":1},"manifest":{"type":"object","properties":{"repo":{"type":"string","minLength":1},"path":{"type":"string","minLength":1}},"required":["repo","path"],"additionalProperties":false},"revisions":{"type":"object","minProperties":1,"additionalProperties":{"type":"string","minLength":1}},"repo_names":{"type":"object","additionalProperties":{"type":"string","minLength":1}},"supersedes":{"type":"object","additionalProperties":{"type":"array","items":{"type":"string"}}},"tools":{"type":"array","minItems":1,"items":{"type":"object","properties":{"name":{"type":"string","minLength":1},"description":{"type":"string","minLength":1},"input_schema":{"type":"string","minLength":1},"entry_symbol":{"type":"string","minLength":1},"required_roles":{"type":"array","items":{"type":"string"},"default":[]},"optional_roles":{"type":"array","items":{"type":"string"},"default":[]},"write_roles":{"type":"array","items":{"type":"string"},"default":[]},"supersedes":{"type":"array","items":{"type":"string"}}},"required":["name","description","input_schema","entry_symbol"],"additionalProperties":false}},"activate":{"type":"boolean"}},"additionalProperties":false}"#,
};

pub(crate) const FACULTY_SELECT: Tool = Tool {
    name: "faculty_select",
    description: "Activate, roll back, pin, or withdraw one loaded faculty tool in this workspace without restarting Erlkonig. With active=true, pins one exact revision ID from the workspace's faculty collection inside faculty-selection (requiring either exact build_input_digest+artifact_digest OR platform-independent source_digest when the faculty collection itself is untrusted/shared) with explicit allowed_optional_roles and allowed_write_roles (default read-only). With active=false, withdraws the tool immediately from tools/list and tools/call.",
    input_schema: r#"{"type":"object","properties":{"tool":{"type":"string","minLength":1},"active":{"type":"boolean"},"revision":{"type":"string","pattern":"^[0-9A-Fa-f]{32}$"},"build_input_digest":{"type":"string","pattern":"^[0-9A-Fa-f]{64}$"},"artifact_digest":{"type":"string","pattern":"^[0-9A-Fa-f]{64}$"},"source_digest":{"type":"string","pattern":"^[0-9A-Fa-f]{64}$"},"allowed_optional_roles":{"type":"array","items":{"type":"string"},"default":[]},"allowed_write_roles":{"type":"array","items":{"type":"string"},"default":[]}},"required":["tool","active"],"additionalProperties":false}"#,
};

pub(crate) const FACULTY_PUBLISH_RUST_KIT: Tool = Tool {
    name: "faculty_publish_rust_kit",
    description: "Publish one host-registered compiled Rust dependency kit (e.g. `erlkonig-guest`) and its verified `.rlib`/`.rmeta`/`.so`/`.dylib` blobs into this workspace's `faculty` collection as a canonical zero-JSON `ERDK\x01` manifest so synced hosts on the same target and toolchain can compile and load kit-linked Rust faculties without a local `rust-kits/` disk directory. Requires the workspace's `faculty` collection to be BOTH host-trusted (via config_set_trusted_faculty_collection) AND WRITE-admitted. Idempotent when the exact kit digest is already present in the collection.",
    input_schema: r#"{"type":"object","properties":{"kit":{"type":"string","minLength":1,"description":"Name of the host-registered Rust dependency kit to publish (check faculty_list rust_kits)."}},"required":["kit"],"additionalProperties":false}"#,
};

pub(crate) fn is_reserved_faculty_tool(name: &str) -> bool {
    name == FACULTY_LIST.name
        || name == FACULTY_COMPILE_PUBLISH.name
        || name == FACULTY_SELECT.name
        || name == FACULTY_PUBLISH_RUST_KIT.name
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CodeSourceRef {
    repo: String,
    revision: String,
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModuleArg {
    module_name: String,
    source: Option<String>,
    code: Option<CodeSourceRef>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RustFileArg {
    path: String,
    source: Option<String>,
    code: Option<CodeSourceRef>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolArg {
    name: String,
    description: String,
    input_schema: String,
    entry_symbol: String,
    #[serde(default)]
    required_roles: Vec<String>,
    #[serde(default)]
    optional_roles: Vec<String>,
    #[serde(default)]
    write_roles: Vec<String>,
    supersedes: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestArg {
    repo: String,
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompilePublishArgs {
    language: Option<String>,
    entry_module: Option<String>,
    modules: Option<Vec<ModuleArg>>,
    crate_root: Option<String>,
    files: Option<Vec<RustFileArg>>,
    kit: Option<String>,
    manifest: Option<ManifestArg>,
    revisions: Option<BTreeMap<String, String>>,
    repo_names: Option<BTreeMap<String, String>>,
    supersedes: Option<BTreeMap<String, Vec<String>>>,
    tools: Option<Vec<ToolArg>>,
    activate: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CompileLanguage {
    Lean,
    Rust,
}

fn select_compile_language(args: &CompilePublishArgs) -> Result<CompileLanguage> {
    let has_lean = args.entry_module.is_some() || args.modules.is_some();
    let has_rust_inline = args.crate_root.is_some() || args.files.is_some() || args.kit.is_some();
    let has_manifest = args.manifest.is_some();
    let has_manifest_only =
        args.revisions.is_some() || args.repo_names.is_some() || args.supersedes.is_some();

    if has_manifest {
        if let Some(lang) = args.language.as_deref()
            && lang != "rust"
        {
            return Err(mcp::invalid_arguments(format!(
                "manifest compile request requires language \"rust\" (got {lang:?})"
            )));
        }
        if has_lean || has_rust_inline || args.tools.is_some() {
            return Err(mcp::invalid_arguments(
                "manifest compile request cannot be combined with inline Lean/Rust fields (entry_module, modules, crate_root, files, kit, tools)",
            ));
        }
        if args.revisions.as_ref().is_none_or(BTreeMap::is_empty) {
            return Err(mcp::invalid_arguments(
                "manifest compile request requires non-empty revisions map",
            ));
        }
        let m = args.manifest.as_ref().expect("checked above");
        if m.repo.trim().is_empty() || m.path.trim().is_empty() {
            return Err(mcp::invalid_arguments(
                "manifest.repo and manifest.path must be non-empty",
            ));
        }
        if !args
            .revisions
            .as_ref()
            .is_some_and(|r| r.get(&m.repo).is_some_and(|v| !v.trim().is_empty()))
        {
            return Err(mcp::invalid_arguments(format!(
                "manifest compile request requires a non-empty revisions entry for manifest.repo {:?}",
                m.repo
            )));
        }
        return Ok(CompileLanguage::Rust);
    }

    if has_manifest_only {
        return Err(mcp::invalid_arguments(
            "revisions, repo_names, and supersedes are only valid with manifest",
        ));
    }
    if args.tools.as_ref().is_none_or(Vec::is_empty) {
        return Err(mcp::invalid_arguments(
            "inline compile request requires a non-empty tools list",
        ));
    }

    let lang = match args.language.as_deref() {
        Some("lean") => CompileLanguage::Lean,
        Some("rust") => CompileLanguage::Rust,
        Some(other) => {
            return Err(mcp::invalid_arguments(format!(
                "unsupported faculty language {other:?} (expected \"lean\" or \"rust\")"
            )));
        }
        None => {
            if has_rust_inline && !has_lean {
                CompileLanguage::Rust
            } else {
                CompileLanguage::Lean
            }
        }
    };
    match lang {
        CompileLanguage::Lean => {
            if has_rust_inline {
                return Err(mcp::invalid_arguments(
                    "Lean compile request cannot include Rust fields (crate_root, files, kit)",
                ));
            }
            if args.entry_module.is_none() || args.modules.is_none() {
                return Err(mcp::invalid_arguments(
                    "Lean compile request requires both entry_module and modules",
                ));
            }
        }
        CompileLanguage::Rust => {
            if has_lean {
                return Err(mcp::invalid_arguments(
                    "Rust compile request cannot include Lean fields (entry_module, modules)",
                ));
            }
            if args.crate_root.is_none() || args.files.is_none() {
                return Err(mcp::invalid_arguments(
                    "Rust compile request requires both crate_root and files",
                ));
            }
        }
    }
    Ok(lang)
}

fn resolve_inline_or_code(
    storage: &Storage,
    kind: &str,
    label: &str,
    source: &Option<String>,
    code: &Option<CodeSourceRef>,
) -> Result<String> {
    match (source, code) {
        (Some(inline), None) => Ok(inline.clone()),
        (None, Some(code_ref)) => read_code_unit_source(storage, code_ref),
        (Some(_), Some(_)) => Err(mcp::invalid_arguments(format!(
            "{kind} {label:?} must specify either inline source or code, not both"
        ))),
        (None, None) => Err(mcp::invalid_arguments(format!(
            "{kind} {label:?} must specify either inline source or code"
        ))),
    }
}

struct ScratchBuildDir(PathBuf);
impl ScratchBuildDir {
    fn create(prefix: &str) -> Result<Self> {
        let path = std::env::temp_dir().join(format!("{prefix}-{:X}", genid().id));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .context("create temporary faculty build directory")?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir(&path).context("create temporary faculty build directory")?;
        Ok(Self(path))
    }
}
impl Drop for ScratchBuildDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishRustKitArgs {
    kit: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectArgs {
    tool: String,
    active: bool,
    revision: Option<String>,
    build_input_digest: Option<String>,
    artifact_digest: Option<String>,
    source_digest: Option<String>,
    #[serde(default)]
    allowed_optional_roles: Vec<String>,
    #[serde(default)]
    allowed_write_roles: Vec<String>,
}

fn format_handle(handle: CollectionHandle) -> String {
    format!("blake3:{}", hex::encode(handle.raw))
}

fn format_role(role: Id) -> Value {
    json!({
        "role": workspace::role_name(role),
        "role_id": format!("{role:X}"),
    })
}

fn parse_role_list(specs: &[String]) -> Result<Vec<Id>> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        let (id, _) = workspace::parse_role(spec)?;
        if seen.insert(id) {
            out.push(id);
        }
    }
    Ok(out)
}

fn parse_id_hex(hex_str: &str, label: &str) -> Result<Id> {
    if hex_str.len() != 32 || !hex_str.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(mcp::invalid_arguments(format!(
            "{label} must be an exact 32-hex ID"
        )));
    }
    Id::from_hex(hex_str).with_context(|| format!("invalid {label}"))
}

fn is_consented(revision: &FacultyToolRevision, trusted: &BTreeSet<CollectionHandle>) -> bool {
    match &revision.pinned_selection {
        Some(pin) => {
            trusted.contains(&pin.selection_collection)
                && (trusted.contains(&revision.faculty_collection)
                    || (pin.build_input_digest.is_some() && pin.artifact_digest.is_some())
                    || pin.source_digest.is_some())
        }
        None => trusted.contains(&revision.faculty_collection),
    }
}

fn read_text(
    snapshot: &impl BlobStoreGet,
    handle: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
) -> Result<String> {
    let text: View<str> = snapshot
        .get(handle)
        .map_err(|error| anyhow!("read UTF-8 text blob: {error:?}"))?;
    Ok(text.to_string())
}

fn read_raw_bytes(
    snapshot: &impl BlobStoreGet,
    handle: Inline<inlineencodings::Handle<blobencodings::RawBytes>>,
) -> Result<Bytes> {
    snapshot
        .get(handle)
        .map_err(|error| anyhow!("read raw bytes blob: {error:?}"))
}

fn read_fact_collection(
    collection: Collection<blobencodings::SimpleArchive>,
    snapshot: &triblespace::core::repo::pile::PileSnapshot,
) -> Result<TribleSet> {
    let observed = snapshot
        .collection(collection)
        .map_err(|error| anyhow!("observe collection: {error:?}"))?;
    observed
        .view::<TribleSet>()
        .map_err(|error| anyhow!("materialize collection facts: {error:?}"))
}

struct RevisionSummary {
    revision_id: Id,
    tool_name: String,
    description: String,
    entry_symbol: String,
    enabled: bool,
    source_digest: Option<String>,
    artifact_target: Option<String>,
    artifact_toolchain: Option<String>,
    build_input_digest: Option<String>,
    artifact_digest: Option<String>,
    required_roles: Vec<Id>,
    optional_roles: Vec<Id>,
    write_roles: Vec<Id>,
    is_maximal: bool,
}

fn list_all_revisions(storage: &Storage) -> Result<Vec<RevisionSummary>> {
    let Some(_) = storage
        .collection_routes()
        .and_then(|routes| routes.get(&FACULTY_SCOPE_ID).copied())
    else {
        return Ok(Vec::new());
    };
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let faculty_col =
            storage.open_collection_read_as(writer.store(), FACULTY_SCOPE_ID, &node, runtime)?;
        let snapshot = writer.store().snapshot()?;
        let facts = read_fact_collection(faculty_col, &snapshot)?;
        let order = ObservationOrder::new(&facts, metadata::supersedes.id());
        let maximal_ids: BTreeSet<Id> = find!(
            rev_id: Id,
            and!(
                pattern!(&facts, [{ ?rev_id @ metadata::tag: TOOL_REVISION_TAG }]),
                maximal(rev_id, &order),
            )
        )
        .collect();
        let all_ids: BTreeSet<Id> = find!(
            rev_id: Id,
            pattern!(&facts, [{ ?rev_id @ metadata::tag: TOOL_REVISION_TAG }])
        )
        .collect();

        let mut rows = Vec::new();
        for rev_id in all_ids {
            let Some(name_h) = find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(&facts, [{ rev_id @ loaded_faculty::schema::tool_name: ?h }])
            )
            .next() else {
                continue;
            };
            let tool_name = read_text(&snapshot, name_h)?;
            let enabled = find!(
                flag: bool,
                pattern!(&facts, [{ rev_id @ loaded_faculty::schema::enabled: ?flag }])
            )
            .next()
            .unwrap_or(false);
            let description = match find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(&facts, [{ rev_id @ loaded_faculty::schema::description: ?h }])
            )
            .next()
            {
                Some(h) => read_text(&snapshot, h)?,
                None => String::new(),
            };
            let entry_symbol = match find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(&facts, [{ rev_id @ loaded_faculty::schema::entry_symbol: ?h }])
            )
            .next()
            {
                Some(h) => read_text(&snapshot, h)?,
                None => String::new(),
            };
            let source_digest = match find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(&facts, [{ rev_id @ loaded_faculty::schema::source_digest: ?h }])
            )
            .next()
            {
                Some(h) => Some(read_text(&snapshot, h)?),
                None => None,
            };
            let artifact_target = match find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(&facts, [{ rev_id @ loaded_faculty::schema::artifact_target: ?h }])
            )
            .next()
            {
                Some(h) => Some(read_text(&snapshot, h)?),
                None => None,
            };
            let artifact_toolchain = match find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(&facts, [{ rev_id @ loaded_faculty::schema::artifact_toolchain: ?h }])
            )
            .next()
            {
                Some(h) => Some(read_text(&snapshot, h)?),
                None => None,
            };
            let build_input_digest = match find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(&facts, [{ rev_id @ loaded_faculty::schema::build_input_digest: ?h }])
            )
            .next()
            {
                Some(h) => Some(read_text(&snapshot, h)?),
                None => None,
            };
            let artifact_digest = match find!(
                h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                pattern!(&facts, [{ rev_id @ loaded_faculty::schema::artifact_digest: ?h }])
            )
            .next()
            {
                Some(h) => Some(read_text(&snapshot, h)?),
                None => None,
            };
            let required_roles: Vec<Id> = find!(
                role: Id,
                pattern!(&facts, [{ rev_id @ loaded_faculty::schema::required_role: ?role }])
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
            let optional_roles: Vec<Id> = find!(
                role: Id,
                pattern!(&facts, [{ rev_id @ loaded_faculty::schema::optional_role: ?role }])
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
            let write_roles: Vec<Id> = find!(
                role: Id,
                pattern!(&facts, [{ rev_id @ loaded_faculty::schema::write_role: ?role }])
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
            rows.push(RevisionSummary {
                revision_id: rev_id,
                tool_name,
                description,
                entry_symbol,
                enabled,
                source_digest,
                artifact_target,
                artifact_toolchain,
                build_input_digest,
                artifact_digest,
                required_roles,
                optional_roles,
                write_roles,
                is_maximal: maximal_ids.contains(&rev_id),
            });
        }
        Ok(rows)
    })
}

fn maximal_revision_heads_for_tool(storage: &Storage, tool_name: &str) -> Result<Vec<Id>> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let faculty_col =
            storage.open_collection_read_as(writer.store(), FACULTY_SCOPE_ID, &node, runtime)?;
        let snapshot = writer.store().snapshot()?;
        let facts = read_fact_collection(faculty_col, &snapshot)?;
        let order = ObservationOrder::new(&facts, metadata::supersedes.id());
        let mut heads = Vec::new();
        for (rev_id, name_h) in find!(
            (rev_id: Id, name_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>),
            and!(
                pattern!(&facts, [{ ?rev_id @
                    metadata::tag: TOOL_REVISION_TAG,
                    loaded_faculty::schema::tool_name: ?name_h,
                }]),
                maximal(rev_id, &order),
            )
        ) {
            if read_text(&snapshot, name_h)? == tool_name {
                heads.push(rev_id);
            }
        }
        heads.sort_unstable();
        heads.dedup();
        Ok(heads)
    })
}

fn maximal_selection_heads_for_tool(storage: &Storage, tool_name: &str) -> Result<Vec<Id>> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let sel_col = storage.open_collection_read_as(
            writer.store(),
            FACULTY_SELECTION_SCOPE_ID,
            &node,
            runtime,
        )?;
        let snapshot = writer.store().snapshot()?;
        let facts = read_fact_collection(sel_col, &snapshot)?;
        let order = ObservationOrder::new(&facts, metadata::supersedes.id());
        let mut heads = Vec::new();
        for (sel_id, name_h) in find!(
            (sel_id: Id, name_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>),
            and!(
                pattern!(&facts, [{ ?sel_id @
                    metadata::tag: TOOL_SELECTION_TAG,
                    loaded_faculty::schema::tool_name: ?name_h,
                }]),
                maximal(sel_id, &order),
            )
        ) {
            if read_text(&snapshot, name_h)? == tool_name {
                heads.push(sel_id);
            }
        }
        heads.sort_unstable();
        heads.dedup();
        Ok(heads)
    })
}

pub(crate) fn read_code_unit_source_by_parts(
    storage: &Storage,
    repo: &str,
    revision: &str,
    path: &str,
) -> Result<String> {
    read_code_unit_source(
        storage,
        &CodeSourceRef {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            path: path.to_owned(),
        },
    )
}

fn read_code_unit_source(storage: &Storage, code_ref: &CodeSourceRef) -> Result<String> {
    use faculties::schemas::code::{
        DEFAULT_SCOPE_ID as CODE_SCOPE, KIND_SCAN, KIND_UNIT, attrs as code_attrs,
    };
    use faculties::schemas::files::file as file_attrs;

    let Some(_) = storage
        .collection_routes()
        .and_then(|routes| routes.get(&CODE_SCOPE).copied())
    else {
        return Err(mcp::invalid_arguments(
            "workspace has no code role; add or route a Code collection before compiling from code_ref",
        ));
    };

    let repo_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        IntoBlob::<blobencodings::UTF8String>::to_blob(code_ref.repo.clone())
            .get_handle()
            .into();
    let commit_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        IntoBlob::<blobencodings::UTF8String>::to_blob(code_ref.revision.clone())
            .get_handle()
            .into();
    let path_h: Inline<inlineencodings::Handle<blobencodings::UTF8String>> =
        IntoBlob::<blobencodings::UTF8String>::to_blob(code_ref.path.clone())
            .get_handle()
            .into();

    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let code_col =
            storage.open_collection_read_as(writer.store(), CODE_SCOPE, &node, runtime)?;
        let snapshot = writer.store().snapshot()?;
        let facts = read_fact_collection(code_col, &snapshot)?;
        let mut content_handles = BTreeSet::new();
        for content_h in find!(
            content_h: Inline<inlineencodings::Handle<blobencodings::RawBytes>>,
            pattern!(&facts, [
                { _?scan @
                    metadata::tag: KIND_SCAN,
                    code_attrs::repo: repo_h,
                    code_attrs::commit: commit_h,
                    code_attrs::holds: _?unit,
                },
                { _?unit @
                    metadata::tag: KIND_UNIT,
                    code_attrs::repo: repo_h,
                    code_attrs::path: path_h,
                    file_attrs::content: ?content_h,
                },
            ])
        ) {
            content_handles.insert(content_h);
        }
        if content_handles.is_empty() {
            bail!(
                "no unit found in workspace Code collection for repo={:?} revision={:?} path={:?}",
                code_ref.repo,
                code_ref.revision,
                code_ref.path
            );
        }
        if content_handles.len() > 1 {
            bail!(
                "conflicting unit content handles ({} distinct) in workspace Code collection for repo={:?} revision={:?} path={:?}",
                content_handles.len(),
                code_ref.repo,
                code_ref.revision,
                code_ref.path
            );
        }
        let content_h = content_handles.into_iter().next().unwrap();
        let raw = read_raw_bytes(&snapshot, content_h)
            .context("read Code unit content blob")?;
        let text = std::str::from_utf8(raw.as_ref())
            .with_context(|| {
                format!(
                    "Code unit {:?} at {} in {:?} is not valid UTF-8",
                    code_ref.path, code_ref.revision, code_ref.repo
                )
            })?
            .to_owned();
        Ok(text)
    })
}

fn read_revision_detail(storage: &Storage, rev_id: Id) -> Result<(Option<String>, Option<String>)> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let faculty_col =
            storage.open_collection_read_as(writer.store(), FACULTY_SCOPE_ID, &node, runtime)?;
        let snapshot = writer.store().snapshot()?;
        let facts = read_fact_collection(faculty_col, &snapshot)?;
        let schema_text = match find!(
            h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
            pattern!(&facts, [{ rev_id @ loaded_faculty::schema::input_schema: ?h }])
        )
        .next()
        {
            Some(h) => Some(read_text(&snapshot, h)?),
            None => None,
        };
        let source_text = match find!(
            h: Inline<inlineencodings::Handle<blobencodings::RawBytes>>,
            pattern!(&facts, [{ rev_id @ loaded_faculty::schema::source_blob: ?h }])
        )
        .next()
        {
            Some(h) => {
                let raw = read_raw_bytes(&snapshot, h).context("read revision source blob")?;
                Some(
                    std::str::from_utf8(raw.as_ref())
                        .context("stored faculty source_blob is not valid UTF-8")?
                        .to_owned(),
                )
            }
            None => None,
        };
        Ok((schema_text, source_text))
    })
}

pub(crate) fn call_faculty_tool(
    name: &str,
    arguments: Bytes,
    storage: &Storage,
    trusted_collections: &BTreeSet<CollectionHandle>,
    reserved_names: &BTreeSet<&str>,
    rust_dep_kits: &BTreeMap<String, RustDepKit>,
    out: &mut Out<'_>,
) -> Result<bool> {
    let mut tools_changed = false;
    let result = match name {
        "faculty_list" => {
            let args: ListArgs = mcp::decode_arguments(arguments)?;
            let faculty_handle = storage
                .collection_routes()
                .and_then(|routes| routes.get(&FACULTY_SCOPE_ID).copied());
            let selection_handle = storage
                .collection_routes()
                .and_then(|routes| routes.get(&FACULTY_SELECTION_SCOPE_ID).copied());
            let active = active_workspace_tools(storage)?;
            let revisions = list_all_revisions(storage)?;
            if let Some(rev_hex) = args.revision.as_deref() {
                let rev_id = parse_id_hex(rev_hex, "revision")?;
                let target = revisions
                    .into_iter()
                    .find(|r| r.revision_id == rev_id)
                    .ok_or_else(|| {
                        mcp::invalid_arguments(format!(
                            "revision {rev_id:X} not found in workspace faculty collection"
                        ))
                    })?;
                let (input_schema, source) = read_revision_detail(storage, rev_id)?;
                let active_match = active
                    .get(&target.tool_name)
                    .filter(|r| r.revision_id == rev_id);
                let consented = active_match.is_some_and(|r| is_consented(r, trusted_collections));
                json!({
                    "faculty_collection": faculty_handle.map(format_handle),
                    "faculty_collection_trusted": faculty_handle.is_some_and(|h| trusted_collections.contains(&h)),
                    "revision": format!("{:X}", target.revision_id),
                    "tool": target.tool_name,
                    "enabled": target.enabled,
                    "maximal": target.is_maximal,
                    "active": active_match.is_some(),
                    "consented": consented,
                    "description": target.description,
                    "entry_symbol": target.entry_symbol,
                    "input_schema": input_schema,
                    "source_digest": target.source_digest,
                    "artifact_target": target.artifact_target,
                    "artifact_toolchain": target.artifact_toolchain,
                    "build_input_digest": target.build_input_digest,
                    "artifact_digest": target.artifact_digest,
                    "required_roles": target.required_roles.into_iter().map(format_role).collect::<Vec<_>>(),
                    "optional_roles": target.optional_roles.into_iter().map(format_role).collect::<Vec<_>>(),
                    "write_roles": target.write_roles.into_iter().map(format_role).collect::<Vec<_>>(),
                    "source": source,
                })
            } else {
                let active_json: Vec<Value> = active
                    .values()
                    .map(|rev| {
                        json!({
                            "tool": rev.tool_name,
                            "revision": format!("{:X}", rev.revision_id),
                            "description": rev.description,
                            "entry_symbol": rev.entry_symbol,
                            "source_digest": rev.source_digest,
                            "artifact_target": rev.artifact_target,
                            "artifact_toolchain": rev.artifact_toolchain,
                            "build_input_digest": rev.build_input_digest,
                            "artifact_digest": rev.artifact_digest,
                            "required_roles": rev.required_roles.iter().copied().map(format_role).collect::<Vec<_>>(),
                            "optional_roles": rev.optional_roles.iter().copied().map(format_role).collect::<Vec<_>>(),
                            "write_roles": rev.write_roles.iter().copied().map(format_role).collect::<Vec<_>>(),
                            "consented": is_consented(rev, trusted_collections),
                            "pinned_selection": rev.pinned_selection.as_ref().map(|pin| json!({
                                "selection_collection": format_handle(pin.selection_collection),
                                "build_input_digest": pin.build_input_digest,
                                "artifact_digest": pin.artifact_digest,
                                "source_digest": pin.source_digest,
                                "allowed_optional_roles": pin.allowed_optional_roles.iter().copied().map(format_role).collect::<Vec<_>>(),
                                "allowed_write_roles": pin.allowed_write_roles.iter().copied().map(format_role).collect::<Vec<_>>(),
                            })),
                        })
                    })
                    .collect();
                let revisions_json: Vec<Value> = revisions
                    .into_iter()
                    .map(|rev| {
                        json!({
                            "revision": format!("{:X}", rev.revision_id),
                            "tool": rev.tool_name,
                            "enabled": rev.enabled,
                            "maximal": rev.is_maximal,
                            "description": rev.description,
                            "entry_symbol": rev.entry_symbol,
                            "source_digest": rev.source_digest,
                            "artifact_target": rev.artifact_target,
                            "artifact_toolchain": rev.artifact_toolchain,
                            "build_input_digest": rev.build_input_digest,
                            "artifact_digest": rev.artifact_digest,
                            "required_roles": rev.required_roles.into_iter().map(format_role).collect::<Vec<_>>(),
                            "optional_roles": rev.optional_roles.into_iter().map(format_role).collect::<Vec<_>>(),
                            "write_roles": rev.write_roles.into_iter().map(format_role).collect::<Vec<_>>(),
                        })
                    })
                    .collect();
                let rust_kits_json: Vec<Value> = rust_dep_kits
                    .iter()
                    .map(|(kit_name, kit)| {
                        let digest = kit.digest().ok().map(hex::encode);
                        let source_digest = kit.source_digest().ok().map(hex::encode);
                        json!({
                            "name": kit_name,
                            "digest": digest,
                            "source_digest": source_digest,
                            "direct_crates": kit.direct.keys().cloned().collect::<Vec<_>>(),
                            "file_count": kit.files.len(),
                        })
                    })
                    .collect();
                let pile_rust_kits_json: Vec<Value> =
                    loaded_faculty::list_pile_rust_dep_kits(storage)?
                        .into_iter()
                        .map(|k| {
                            json!({
                                "entity": format!("{:X}", k.entity_id),
                                "name": k.name,
                                "target_triple": k.target_triple,
                                "toolchain": k.toolchain_version,
                                "digest": k.kit_digest,
                                "source_digest": k.source_digest,
                                "direct_crates": k.direct_crates,
                                "file_count": k.file_count,
                            })
                        })
                        .collect();
                json!({
                    "faculty_collection": faculty_handle.map(format_handle),
                    "faculty_collection_trusted": faculty_handle.is_some_and(|h| trusted_collections.contains(&h)),
                    "selection_collection": selection_handle.map(format_handle),
                    "selection_collection_trusted": selection_handle.is_some_and(|h| trusted_collections.contains(&h)),
                    "rust_kits": rust_kits_json,
                    "pile_rust_kits": pile_rust_kits_json,
                    "active_tools": active_json,
                    "revisions": revisions_json,
                })
            }
        }
        "faculty_compile_publish" => {
            let args: CompilePublishArgs = mcp::decode_arguments(arguments)?;
            let language = select_compile_language(&args)?;
            let activate = args.activate.unwrap_or(args.manifest.is_none());
            let faculty_handle = storage
                .collection_routes()
                .and_then(|routes| routes.get(&FACULTY_SCOPE_ID).copied())
                .ok_or_else(|| {
                    mcp::invalid_arguments(
                        "workspace has no faculty role; add one via config_edit_workspace(add_private_role: \"faculty\")",
                    )
                })?;

            // Host consent gate BEFORE reading Code or invoking Lean, rustc, or C compiler (`c4bffb47`).
            if !trusted_collections.contains(&faculty_handle) {
                bail!(
                    "host has not consented to compile or publish native faculties into untrusted collection {}; trust it first via config_set_trusted_faculty_collection",
                    format_handle(faculty_handle)
                );
            }

            // Verify WRITE admission on `faculty` (and on `faculty-selection` if activating there)
            // BEFORE reading Code or touching the toolchain or filesystem.
            let selection_handle = storage
                .collection_routes()
                .and_then(|routes| routes.get(&FACULTY_SELECTION_SCOPE_ID).copied());
            let (faculty_col, selection_col) = storage.with_authored(|writer, runtime| {
                let node = writer.key().id();
                let fac = storage.open_collection_write_as(
                    writer.store(),
                    FACULTY_SCOPE_ID,
                    &node,
                    runtime,
                )?;
                let sel = if activate && selection_handle.is_some() {
                    let sel_h = selection_handle.unwrap();
                    if !trusted_collections.contains(&sel_h) {
                        bail!(
                            "host has not consented to activate native faculties in untrusted faculty-selection collection {}; trust it via config_set_trusted_faculty_collection or pass activate=false",
                            format_handle(sel_h)
                        );
                    }
                    Some(storage.open_collection_write_as(
                        writer.store(),
                        FACULTY_SELECTION_SCOPE_ID,
                        &node,
                        runtime,
                    )?)
                } else {
                    None
                };
                Ok((fac, sel))
            })?;

            if !activate && selection_handle.is_none() {
                return Err(mcp::invalid_arguments(
                    "cannot publish with activate=false in a workspace without a faculty-selection role (without faculty-selection, maximal published revisions in faculty are immediately active); add a faculty-selection role via config_edit_workspace(add_private_role: \"faculty-selection\") or pass activate=true explicitly",
                ));
            }

            let (effective_crate_root, effective_files, effective_kit, effective_tools, manifest_meta) =
                if let Some(manifest_arg) = &args.manifest {
                    let revisions = args.revisions.as_ref().expect("validated above");
                    let empty_repo_names = BTreeMap::new();
                    let repo_names = args.repo_names.as_ref().unwrap_or(&empty_repo_names);
                    let resolved = loaded_faculty::guest_manifest::resolve_manifest_publish_from_code(
                        storage,
                        &manifest_arg.repo,
                        &manifest_arg.path,
                        revisions,
                        repo_names,
                    )?;
                    if let Some(sup_map) = &args.supersedes {
                        let known_tools: BTreeSet<&str> =
                            resolved.tools.iter().map(|t| t.name.as_str()).collect();
                        for key in sup_map.keys() {
                            if !known_tools.contains(key.as_str()) {
                                return Err(mcp::invalid_arguments(format!(
                                    "supersedes names unknown tool {key:?} not declared in manifest {:?}",
                                    manifest_arg.path
                                )));
                            }
                        }
                    }
                    let files = resolved
                        .files
                        .into_iter()
                        .map(|f| RustFileArg {
                            path: f.path,
                            source: None,
                            code: Some(CodeSourceRef {
                                repo: f.code_repo,
                                revision: f.revision,
                                path: f.source_path,
                            }),
                        })
                        .collect::<Vec<_>>();
                    let tools = resolved
                        .tools
                        .into_iter()
                        .map(|t| {
                            let supersedes = args
                                .supersedes
                                .as_ref()
                                .and_then(|m| m.get(&t.name).cloned());
                            ToolArg {
                                name: t.name,
                                description: t.description,
                                input_schema: t.input_schema,
                                entry_symbol: t.entry_symbol,
                                required_roles: t.required_roles,
                                optional_roles: t.optional_roles,
                                write_roles: t.write_roles,
                                supersedes,
                            }
                        })
                        .collect::<Vec<_>>();
                    (
                        Some(resolved.crate_root),
                        Some(files),
                        Some(resolved.kit),
                        tools,
                        Some((resolved.manifest_code_ref, resolved.schema_source)),
                    )
                } else {
                    (
                        args.crate_root,
                        args.files,
                        args.kit,
                        args.tools.expect("validated above"),
                        None,
                    )
                };

            // Validate tool definitions, JSON schemas, roles, and unique names/exports.
            let mut seen_tools = BTreeSet::new();
            let mut seen_exports: BTreeSet<String> = BTreeSet::new();
            struct PreparedTool {
                name: String,
                description: String,
                input_schema: String,
                entry_symbol: String,
                required_roles: Vec<Id>,
                optional_roles: Vec<Id>,
                write_roles: Vec<Id>,
                explicit_supersedes: Option<Vec<Id>>,
            }
            let mut prepared_tools = Vec::with_capacity(effective_tools.len());
            for tool in &effective_tools {
                if reserved_names.contains(tool.name.as_str()) {
                    return Err(mcp::invalid_arguments(format!(
                        "loaded faculty tool {:?} cannot collide with reserved host tool",
                        tool.name
                    )));
                }
                if !seen_tools.insert(tool.name.clone()) {
                    return Err(mcp::invalid_arguments(format!(
                        "duplicate tool name {:?} in compile request",
                        tool.name
                    )));
                }
                let schema_val: Value = serde_json::from_str(&tool.input_schema).map_err(|e| {
                    mcp::invalid_arguments(format!(
                        "invalid input_schema JSON for {:?}: {e}",
                        tool.name
                    ))
                })?;
                if !schema_val.is_object() {
                    return Err(mcp::invalid_arguments(format!(
                        "input_schema for {:?} must be a JSON object",
                        tool.name
                    )));
                }
                seen_exports.insert(tool.entry_symbol.clone());
                let required_roles = parse_role_list(&tool.required_roles)?;
                let optional_roles = parse_role_list(&tool.optional_roles)?;
                let write_roles = parse_role_list(&tool.write_roles)?;
                let explicit_supersedes = match &tool.supersedes {
                    Some(list) => Some(
                        list.iter()
                            .map(|id| parse_id_hex(id, "supersedes"))
                            .collect::<Result<Vec<_>>>()?,
                    ),
                    None => None,
                };
                prepared_tools.push(PreparedTool {
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                    entry_symbol: tool.entry_symbol.clone(),
                    required_roles,
                    optional_roles,
                    write_roles,
                    explicit_supersedes,
                });
            }

            match language {
                CompileLanguage::Lean => {
                    let entry_module = args.entry_module.as_deref().expect("validated above");
                    let modules = args.modules.as_deref().expect("validated above");
                    let mut resolved_modules: Vec<(String, String)> =
                        Vec::with_capacity(modules.len());
                    for m in modules {
                        let source_text = resolve_inline_or_code(
                            storage,
                            "module",
                            &m.module_name,
                            &m.source,
                            &m.code,
                        )?;
                        resolved_modules.push((m.module_name.clone(), source_text));
                    }
                    let tc = LeanToolchain::discover()
                        .map_err(|e| anyhow!("discover Lean 4 toolchain: {e}"))?;
                    let mut module_specs = Vec::with_capacity(resolved_modules.len());
                    let mut module_sources = Vec::with_capacity(resolved_modules.len());
                    for (module_name, source_text) in &resolved_modules {
                        let blob_handle: Inline<
                            inlineencodings::Handle<blobencodings::UTF8String>,
                        > = IntoBlob::<blobencodings::UTF8String>::to_blob(source_text.clone())
                            .get_handle()
                            .into();
                        module_specs.push(LeanModuleSource {
                            module_name: module_name.as_str(),
                            blob_handle,
                        });
                        module_sources.push((module_name.as_str(), source_text.clone()));
                    }
                    let exports: Vec<FacultyExportSpec> = seen_exports
                        .iter()
                        .map(|sym| FacultyExportSpec::host_bytes(sym.as_str()))
                        .collect();
                    let spec = LeanBuildSpec {
                        entry_module,
                        modules: module_specs,
                        exports,
                    };
                    let build_inputs = build_input_resource(&tc.version, &tc.target_triple, &spec)
                        .map_err(|e| anyhow!("compute Lean build input digest: {e}"))?;

                    let (compiled, reused_artifact) = if let Some(reused) =
                        loaded_faculty::find_reusable_compiled_artifact(
                            storage,
                            faculty_col,
                            build_inputs,
                            &tc.target_triple,
                            &tc.version,
                        )? {
                        (reused, true)
                    } else {
                        #[cfg(test)]
                        record_compile_publish_invocation();
                        let temp_dir = ScratchBuildDir::create("erlkonig-lean-build")?;
                        let compiled = compile_verified_sources(
                            &tc,
                            build_inputs,
                            &spec,
                            &module_sources,
                            &temp_dir.0,
                        )
                        .map_err(|e| anyhow!("Lean compile/proof failed (nothing published): {e}"))?;
                        drop(temp_dir);
                        (compiled, false)
                    };

                    let build_input_hex = hex::encode(compiled.build_inputs.as_bytes());
                    let artifact_hex = hex::encode(compiled.artifact_resource.as_bytes());
                    let owned_bundle = OwnedLeanSourceBundle::from_spec(&spec)
                        .map_err(|e| anyhow!("encode Lean source bundle: {e}"))?;
                    let bundle_bytes = owned_bundle.encode();
                    let source_digest_hex = hex::encode(source_bundle_digest(&bundle_bytes));
                    let module_source_refs: Vec<&str> = resolved_modules
                        .iter()
                        .map(|(_, src)| src.as_str())
                        .collect();
                    let source_bundle_publish = SourceBundlePublish {
                        bundle_bytes: &bundle_bytes,
                        module_sources: &module_source_refs,
                        source_digest: &source_digest_hex,
                    };
                    let entry_source = resolved_modules
                        .iter()
                        .find(|(name, _)| name == entry_module)
                        .map(|(_, src)| src.as_bytes())
                        .unwrap_or_else(|| resolved_modules[0].1.as_bytes());

                    let mut published = Vec::with_capacity(prepared_tools.len());
                    for tool in prepared_tools {
                        let supersedes = match tool.explicit_supersedes {
                            Some(ids) => ids,
                            None => maximal_revision_heads_for_tool(storage, &tool.name)?,
                        };
                        let rev_id = publish_tool_revision_with_bundle(
                            storage,
                            faculty_col,
                            &tool.name,
                            &tool.description,
                            &tool.input_schema,
                            &tool.required_roles,
                            &tool.optional_roles,
                            &tool.write_roles,
                            &tool.entry_symbol,
                            Some(entry_source),
                            Some(&source_bundle_publish),
                            Some(&ArtifactPublish {
                                bytes: &compiled.bytes,
                                build_input_digest: &build_input_hex,
                                artifact_digest: &artifact_hex,
                                target: &tc.target_triple,
                                toolchain: Some(&tc.version),
                            }),
                            &supersedes,
                        )?;
                        let selection_id = if let Some(sel_col) = selection_col {
                            let prev_sel = maximal_selection_heads_for_tool(storage, &tool.name)?;
                            let sel = select_workspace_tool_pinned_with_source(
                                storage,
                                sel_col,
                                &tool.name,
                                rev_id,
                                Some(&build_input_hex),
                                Some(&artifact_hex),
                                Some(&source_digest_hex),
                                &tool.optional_roles,
                                &tool.write_roles,
                                &prev_sel,
                            )?;
                            Some(format!("{sel:X}"))
                        } else {
                            None
                        };
                        published.push(json!({
                            "tool": tool.name,
                            "revision": format!("{rev_id:X}"),
                            "superseded": supersedes.iter().map(|id| format!("{id:X}")).collect::<Vec<_>>(),
                            "selection": selection_id,
                        }));
                    }

                    tools_changed = activate && !published.is_empty();
                    json!({
                        "language": "lean",
                        "toolchain": tc.version,
                        "target_triple": tc.target_triple,
                        "source_digest": source_digest_hex,
                        "module_count": resolved_modules.len(),
                        "build_input_digest": build_input_hex,
                        "artifact_digest": artifact_hex,
                        "artifact_bytes": compiled.bytes.len(),
                        "reused_artifact": reused_artifact,
                        "activated": activate,
                        "published": published,
                    })
                }
                CompileLanguage::Rust => {
                    let crate_root = effective_crate_root.as_deref().expect("validated above");
                    let files = effective_files.as_deref().expect("validated above");
                    let tc = RustToolchain::discover_for_host()
                        .map_err(|e| anyhow!("discover Rust toolchain: {e}"))?;
                    let selected_kit: Option<(&str, RustDepKit, String, String, &'static str)> =
                        match effective_kit.as_deref() {
                            Some(kit_name) => {
                                let (kit, kit_source) = if let Some(host_kit) =
                                    rust_dep_kits.get(kit_name)
                                {
                                    (host_kit.clone(), "host")
                                } else if let Some((_, pile_kit)) =
                                    loaded_faculty::find_pile_rust_dep_kit(
                                        storage,
                                        faculty_col,
                                        &tc.target_triple,
                                        &tc.version,
                                        Some(kit_name),
                                        None,
                                    )?
                                {
                                    (pile_kit, "pile")
                                } else {
                                    bail!(
                                        "unknown Rust dependency kit {kit_name:?}; check faculty_list for host-registered rust_kits or pile_rust_kits"
                                    );
                                };
                                let digest = kit.digest().map_err(|e| {
                                    anyhow!("validate Rust dependency kit {kit_name:?}: {e}")
                                })?;
                                let source_digest = kit.source_digest().map_err(|e| {
                                    anyhow!("validate Rust dependency kit {kit_name:?}: {e}")
                                })?;
                                Some((
                                    kit_name,
                                    kit,
                                    hex::encode(digest),
                                    hex::encode(source_digest),
                                    kit_source,
                                ))
                            }
                            None => None,
                        };

                    let mut resolved_files: Vec<(String, String)> = Vec::with_capacity(files.len());
                    for f in files {
                        let source_text =
                            resolve_inline_or_code(storage, "file", &f.path, &f.source, &f.code)?;
                        resolved_files.push((f.path.clone(), source_text));
                    }

                    let mut file_specs = Vec::with_capacity(resolved_files.len());
                    let mut file_sources = Vec::with_capacity(resolved_files.len());
                    for (path, source_text) in &resolved_files {
                        let blob_handle: Inline<
                            inlineencodings::Handle<blobencodings::UTF8String>,
                        > = IntoBlob::<blobencodings::UTF8String>::to_blob(source_text.clone())
                            .get_handle()
                            .into();
                        file_specs.push(RustSourceFile {
                            path: path.as_str(),
                            blob_handle,
                        });
                        file_sources.push((path.as_str(), source_text.clone()));
                    }
                    let exports: Vec<FacultyExportSpec> = seen_exports
                        .iter()
                        .map(|sym| FacultyExportSpec::host_bytes(sym.as_str()))
                        .collect();
                    let spec = RustBuildSpec {
                        crate_root,
                        files: file_specs,
                        exports,
                        kit: selected_kit.as_ref().map(|(_, kit, _, _, _)| kit),
                    };
                    let build_inputs =
                        rust_faculty::build_input_resource(&tc.version, &tc.target_triple, &spec)
                            .map_err(|e| anyhow!("compute Rust build input digest: {e}"))?;

                    let (compiled, reused_artifact) = if let Some(reused) =
                        loaded_faculty::find_reusable_compiled_artifact(
                            storage,
                            faculty_col,
                            build_inputs,
                            &tc.target_triple,
                            &tc.version,
                        )? {
                        (reused, true)
                    } else {
                        #[cfg(test)]
                        record_compile_publish_invocation();
                        let temp_dir = ScratchBuildDir::create("erlkonig-rust-build")?;
                        let compiled = rust_faculty::compile_verified_sources(
                            &tc,
                            build_inputs,
                            &spec,
                            &file_sources,
                            &temp_dir.0,
                        )
                        .map_err(|e| anyhow!("Rust compile failed (nothing published): {e}"))?;
                        drop(temp_dir);
                        (compiled, false)
                    };

                    let build_input_hex = hex::encode(compiled.build_inputs.as_bytes());
                    let artifact_hex = hex::encode(compiled.artifact_resource.as_bytes());
                    let bundle_bytes = OwnedRustSourceBundle::from_spec(
                        &spec,
                        selected_kit.as_ref().map(|(name, _, _, _, _)| *name),
                    )
                    .map_err(|e| anyhow!("encode Rust source bundle: {e}"))?
                    .encode();
                    let source_digest_hex = hex::encode(source_bundle_digest(&bundle_bytes));
                    let file_source_refs: Vec<&str> =
                        resolved_files.iter().map(|(_, src)| src.as_str()).collect();
                    let source_bundle_publish = SourceBundlePublish {
                        bundle_bytes: &bundle_bytes,
                        module_sources: &file_source_refs,
                        source_digest: &source_digest_hex,
                    };
                    let root_source = resolved_files
                        .iter()
                        .find(|(path, _)| path == crate_root)
                        .map(|(_, src)| src.as_bytes())
                        .unwrap_or_else(|| resolved_files[0].1.as_bytes());

                    let mut published = Vec::with_capacity(prepared_tools.len());
                    for tool in prepared_tools {
                        let supersedes = match tool.explicit_supersedes {
                            Some(ids) => ids,
                            None => maximal_revision_heads_for_tool(storage, &tool.name)?,
                        };
                        let rev_id = publish_tool_revision_with_bundle(
                            storage,
                            faculty_col,
                            &tool.name,
                            &tool.description,
                            &tool.input_schema,
                            &tool.required_roles,
                            &tool.optional_roles,
                            &tool.write_roles,
                            &tool.entry_symbol,
                            Some(root_source),
                            Some(&source_bundle_publish),
                            Some(&ArtifactPublish {
                                bytes: &compiled.bytes,
                                build_input_digest: &build_input_hex,
                                artifact_digest: &artifact_hex,
                                target: &tc.target_triple,
                                toolchain: Some(&tc.version),
                            }),
                            &supersedes,
                        )?;
                        let selection_id = if let Some(sel_col) = selection_col {
                            let prev_sel = maximal_selection_heads_for_tool(storage, &tool.name)?;
                            let sel = select_workspace_tool_pinned_with_source(
                                storage,
                                sel_col,
                                &tool.name,
                                rev_id,
                                Some(&build_input_hex),
                                Some(&artifact_hex),
                                Some(&source_digest_hex),
                                &tool.optional_roles,
                                &tool.write_roles,
                                &prev_sel,
                            )?;
                            Some(format!("{sel:X}"))
                        } else {
                            None
                        };
                        published.push(json!({
                            "tool": tool.name,
                            "revision": format!("{rev_id:X}"),
                            "superseded": supersedes.iter().map(|id| format!("{id:X}")).collect::<Vec<_>>(),
                            "selection": selection_id,
                        }));
                    }

                    tools_changed = activate && !published.is_empty();
                    let mut resp = json!({
                        "language": "rust",
                        "toolchain": tc.version,
                        "target_triple": tc.target_triple,
                        "source_digest": source_digest_hex,
                        "file_count": resolved_files.len(),
                        "kit": selected_kit.as_ref().map(|(name, _, _, _, _)| *name),
                        "kit_source": selected_kit.as_ref().map(|(_, _, _, _, src)| *src),
                        "kit_digest": selected_kit.as_ref().map(|(_, _, digest, _, _)| digest.as_str()),
                        "kit_source_digest": selected_kit
                            .as_ref()
                            .map(|(_, _, _, source_digest, _)| source_digest.as_str()),
                        "build_input_digest": build_input_hex,
                        "artifact_digest": artifact_hex,
                        "artifact_bytes": compiled.bytes.len(),
                        "reused_artifact": reused_artifact,
                        "activated": activate,
                        "published": published,
                    });
                    if let Some(((m_repo, m_rev, m_path), schema_source)) = manifest_meta {
                        resp["manifest_code_ref"] = json!({
                            "repo": m_repo,
                            "revision": m_rev,
                            "path": m_path,
                        });
                        resp["schema_source"] = Value::String(schema_source);
                    }
                    resp
                }
            }
        }
        "faculty_publish_rust_kit" => {
            let args: PublishRustKitArgs = mcp::decode_arguments(arguments)?;
            let faculty_handle = storage
                .collection_routes()
                .and_then(|routes| routes.get(&FACULTY_SCOPE_ID).copied())
                .ok_or_else(|| {
                    mcp::invalid_arguments(
                        "workspace has no faculty role; add one via config_edit_workspace(add_private_role: \"faculty\")",
                    )
                })?;

            // Host consent gate BEFORE reading host kit bytes or discovering rustc.
            if !trusted_collections.contains(&faculty_handle) {
                bail!(
                    "host has not consented to publish native Rust dependency kits into untrusted collection {}; trust it first via config_set_trusted_faculty_collection",
                    format_handle(faculty_handle)
                );
            }

            let faculty_col = storage.with_authored(|writer, runtime| {
                let node = writer.key().id();
                storage.open_collection_write_as(
                    writer.store(),
                    FACULTY_SCOPE_ID,
                    &node,
                    runtime,
                )
            })?;

            let kit = rust_dep_kits.get(&args.kit).ok_or_else(|| {
                anyhow!(
                    "unknown host-registered Rust dependency kit {:?}; check faculty_list for host-registered rust_kits",
                    args.kit
                )
            })?;
            let compiled_digest = kit
                .digest()
                .map_err(|e| anyhow!("validate Rust dependency kit {:?}: {e}", args.kit))?;
            let source_digest = kit
                .source_digest()
                .map_err(|e| anyhow!("validate Rust dependency kit {:?}: {e}", args.kit))?;
            let tc = RustToolchain::discover_for_host()
                .map_err(|e| anyhow!("discover Rust toolchain: {e}"))?;

            let existing = loaded_faculty::find_pile_rust_dep_kit(
                storage,
                faculty_col,
                &tc.target_triple,
                &tc.version,
                Some(&args.kit),
                Some(source_digest),
            )?;
            let (entity_id, already_present) = if let Some((_, pile_kit)) = existing
                && pile_kit.digest().ok() == Some(compiled_digest)
            {
                let matching_entity = loaded_faculty::list_pile_rust_dep_kits(storage)?
                    .into_iter()
                    .find(|k| {
                        k.name == args.kit
                            && k.target_triple == tc.target_triple
                            && k.toolchain_version == tc.version
                            && k.kit_digest == hex::encode(compiled_digest)
                    })
                    .map(|k| k.entity_id);
                if let Some(id) = matching_entity {
                    (id, true)
                } else {
                    let id = loaded_faculty::publish_rust_dep_kit(
                        storage,
                        faculty_col,
                        &args.kit,
                        &tc.target_triple,
                        &tc.version,
                        kit,
                    )?;
                    (id, false)
                }
            } else {
                let id = loaded_faculty::publish_rust_dep_kit(
                    storage,
                    faculty_col,
                    &args.kit,
                    &tc.target_triple,
                    &tc.version,
                    kit,
                )?;
                (id, false)
            };

            json!({
                "entity": format!("{entity_id:X}"),
                "kit": args.kit,
                "target_triple": tc.target_triple,
                "toolchain": tc.version,
                "digest": hex::encode(compiled_digest),
                "source_digest": hex::encode(source_digest),
                "direct_crates": kit.direct.keys().cloned().collect::<Vec<_>>(),
                "file_count": kit.files.len(),
                "already_present": already_present,
            })
        }
        "faculty_select" => {
            let args: SelectArgs = mcp::decode_arguments(arguments)?;
            if reserved_names.contains(args.tool.as_str()) {
                return Err(mcp::invalid_arguments(format!(
                    "cannot select or withdraw reserved host tool {:?}",
                    args.tool
                )));
            }
            let faculty_handle = storage
                .collection_routes()
                .and_then(|routes| routes.get(&FACULTY_SCOPE_ID).copied())
                .ok_or_else(|| {
                    mcp::invalid_arguments(
                        "workspace has no faculty role; add one via config_edit_workspace(add_private_role: \"faculty\")",
                    )
                })?;
            let selection_handle = storage
                .collection_routes()
                .and_then(|routes| routes.get(&FACULTY_SELECTION_SCOPE_ID).copied());

            let sel_result = if args.active {
                let Some(_) = selection_handle else {
                    return Err(mcp::invalid_arguments(
                        "pinning or rolling back a specific revision requires a workspace faculty-selection role; add one via config_edit_workspace(add_private_role: \"faculty-selection\")",
                    ));
                };
                let rev_hex = args.revision.as_deref().ok_or_else(|| {
                    mcp::invalid_arguments("revision (32-hex) is required when active=true")
                })?;
                let rev_id = parse_id_hex(rev_hex, "revision")?;
                let revisions = list_all_revisions(storage)?;
                let target = revisions
                    .into_iter()
                    .find(|r| r.revision_id == rev_id)
                    .ok_or_else(|| {
                        mcp::invalid_arguments(format!(
                            "revision {rev_id:X} not found in workspace faculty collection"
                        ))
                    })?;
                if target.tool_name != args.tool {
                    return Err(mcp::invalid_arguments(format!(
                        "revision {rev_id:X} belongs to tool {:?}, not {:?}",
                        target.tool_name, args.tool
                    )));
                }
                let faculty_is_trusted = trusted_collections.contains(&faculty_handle);
                let source_digest: Option<String> = match (
                    &args.source_digest,
                    &target.source_digest,
                ) {
                    (Some(given), Some(actual)) => {
                        if !given.eq_ignore_ascii_case(actual) {
                            bail!(
                                "source_digest mismatch for revision {rev_id:X}: supplied {given}, revision carries {actual}"
                            );
                        }
                        Some(actual.clone())
                    }
                    (Some(_), None) => {
                        bail!("revision {rev_id:X} carries no source_digest")
                    }
                    (None, Some(actual)) if faculty_is_trusted => Some(actual.clone()),
                    (None, _) => None,
                };
                let build_digest: Option<String> = match (
                    &args.build_input_digest,
                    &target.build_input_digest,
                ) {
                    (Some(given), Some(actual)) => {
                        if !given.eq_ignore_ascii_case(actual) {
                            bail!(
                                "build_input_digest mismatch for revision {rev_id:X}: supplied {given}, revision carries {actual}"
                            );
                        }
                        Some(actual.clone())
                    }
                    (Some(_), None) => {
                        bail!("revision {rev_id:X} carries no build_input_digest")
                    }
                    (None, Some(actual)) if faculty_is_trusted => Some(actual.clone()),
                    (None, _) => None,
                };
                let artifact_digest: Option<String> = match (
                    &args.artifact_digest,
                    &target.artifact_digest,
                ) {
                    (Some(given), Some(actual)) => {
                        if !given.eq_ignore_ascii_case(actual) {
                            bail!(
                                "artifact_digest mismatch for revision {rev_id:X}: supplied {given}, revision carries {actual}"
                            );
                        }
                        Some(actual.clone())
                    }
                    (Some(_), None) => {
                        bail!("revision {rev_id:X} carries no artifact_digest")
                    }
                    (None, Some(actual)) if faculty_is_trusted => Some(actual.clone()),
                    (None, _) => None,
                };
                let has_binary_pin = build_digest.is_some() && artifact_digest.is_some();
                if !faculty_is_trusted && !has_binary_pin && source_digest.is_none() {
                    return Err(mcp::invalid_arguments(
                        "pinning a revision from an untrusted/shared faculty collection requires either build_input_digest+artifact_digest OR source_digest",
                    ));
                }
                let allowed_optional = parse_role_list(&args.allowed_optional_roles)?;
                let allowed_write = parse_role_list(&args.allowed_write_roles)?;
                let sel_col = storage.with_authored(|writer, runtime| {
                    let node = writer.key().id();
                    storage.open_collection_write_as(
                        writer.store(),
                        FACULTY_SELECTION_SCOPE_ID,
                        &node,
                        runtime,
                    )
                })?;
                let prev_sel = maximal_selection_heads_for_tool(storage, &args.tool)?;
                let sel_id = select_workspace_tool_pinned_with_source(
                    storage,
                    sel_col,
                    &args.tool,
                    rev_id,
                    build_digest.as_deref(),
                    artifact_digest.as_deref(),
                    source_digest.as_deref(),
                    &allowed_optional,
                    &allowed_write,
                    &prev_sel,
                )?;
                json!({
                    "tool": args.tool,
                    "active": true,
                    "selection": format!("{sel_id:X}"),
                    "revision": format!("{rev_id:X}"),
                    "source_digest": source_digest,
                    "build_input_digest": build_digest,
                    "artifact_digest": artifact_digest,
                    "allowed_optional_roles": allowed_optional.into_iter().map(format_role).collect::<Vec<_>>(),
                    "allowed_write_roles": allowed_write.into_iter().map(format_role).collect::<Vec<_>>(),
                    "superseded": prev_sel.iter().map(|id| format!("{id:X}")).collect::<Vec<_>>(),
                })
            } else if selection_handle.is_some() {
                let sel_col = storage.with_authored(|writer, runtime| {
                    let node = writer.key().id();
                    storage.open_collection_write_as(
                        writer.store(),
                        FACULTY_SELECTION_SCOPE_ID,
                        &node,
                        runtime,
                    )
                })?;
                let prev_sel = maximal_selection_heads_for_tool(storage, &args.tool)?;
                let sel_id = select_workspace_tool(storage, sel_col, &args.tool, None, &prev_sel)?;
                json!({
                    "tool": args.tool,
                    "active": false,
                    "selection": format!("{sel_id:X}"),
                    "superseded": prev_sel.iter().map(|id| format!("{id:X}")).collect::<Vec<_>>(),
                })
            } else {
                // Single-collection private workspace: withdraw by superseding
                // maximal revisions of `tool` with a disabled tombstone revision.
                let prev_revs = maximal_revision_heads_for_tool(storage, &args.tool)?;
                let rev_id = genid();
                let rev_raw = *rev_id;
                storage.with_authored(|writer, runtime| {
                    let node = writer.key().id();
                    let fac_col = storage.open_collection_write_as(
                        writer.store(),
                        FACULTY_SCOPE_ID,
                        &node,
                        runtime,
                    )?;
                    let frag = entity! { &rev_id @
                        metadata::tag: TOOL_REVISION_TAG,
                        loaded_faculty::schema::tool_name: args.tool.as_str(),
                        loaded_faculty::schema::enabled: false,
                        metadata::supersedes*: prev_revs.iter().copied(),
                    };
                    writer
                        .commit(fac_col, frag)
                        .map_err(|e| anyhow!("commit faculty tool withdrawal: {e:?}"))?;
                    writer
                        .store()
                        .flush()
                        .map_err(|e| anyhow!("flush faculty tool withdrawal: {e:?}"))?;
                    Ok(())
                })?;
                json!({
                    "tool": args.tool,
                    "active": false,
                    "withdrawal": format!("{rev_raw:X}"),
                    "superseded": prev_revs.iter().map(|id| format!("{id:X}")).collect::<Vec<_>>(),
                })
            };
            tools_changed = true;
            sel_result
        }
        _ => bail!("unknown faculty substrate tool {name:?}"),
    };
    out.text(serde_json::to_string(&result)?)?;
    Ok(tools_changed)
}
